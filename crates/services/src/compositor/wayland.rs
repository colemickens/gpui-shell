//! Generic Wayland compositor backend using standard extension protocols.
//!
//! Opportunistically binds whichever globals the running compositor advertises:
//! - `wl_output` + `zxdg_output_manager_v1` for monitor names and logical geometry
//! - `ext_workspace_manager_v1` for workspaces and workspace switching
//! - `zwlr_foreign_toplevel_manager_v1` (or read-only `ext_foreign_toplevel_list_v1`)
//!   for window listing, active window tracking, focus, and close
//!
//! Missing globals degrade gracefully: their part of `CompositorState` stays empty
//! and unsupported commands log without failing the rest of the shell.

use std::{
    collections::HashMap,
    env,
    io::{Read as _, Write as _},
    os::fd::AsRawFd,
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, anyhow};
use futures_signals::signal::Mutable;
use tracing::{debug, info, warn};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::{ObjectId, WaylandError},
    protocol::{
        wl_output::{self, WlOutput},
        wl_registry::{self, WlRegistry},
        wl_seat::{self, WlSeat},
    },
};
use wayland_protocols::{
    ext::{
        foreign_toplevel_list::v1::client::{
            ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
            ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
        },
        workspace::v1::client::{
            ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1},
            ext_workspace_handle_v1::{self, ExtWorkspaceHandleV1},
            ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
        },
    },
    xdg::xdg_output::zv1::client::{
        zxdg_output_manager_v1::ZxdgOutputManagerV1,
        zxdg_output_v1::{self, ZxdgOutputV1},
    },
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

use crate::jobs::{JobQueue, JobReceiver};
use crate::lifecycle::RunToken;

use super::types::{ActiveWindow, CompositorCommand, CompositorState, Monitor, Window, Workspace};

/// Check if a Wayland display is advertised in the environment.
pub fn is_available() -> bool {
    env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Handle to wake the Wayland listener for an explicit state refresh.
#[derive(Debug, Clone)]
pub(super) struct RefreshHandle {
    wake: Arc<Mutex<UnixStream>>,
    requested: Arc<AtomicBool>,
}

impl RefreshHandle {
    fn wake(&self) {
        if let Ok(mut stream) = self.wake.lock() {
            let _ = stream.write_all(&[1]);
        }
    }

    pub(super) fn trigger(&self) {
        self.requested.store(true, Ordering::Release);
        self.wake();
    }
}

struct WakePipe {
    rx: UnixStream,
    tx: Arc<Mutex<UnixStream>>,
}

impl WakePipe {
    fn new() -> Result<Self> {
        let (rx, tx) = UnixStream::pair().context("Creating Wayland wake pipe")?;
        rx.set_nonblocking(true)?;
        tx.set_nonblocking(true)?;
        Ok(Self {
            rx,
            tx: Arc::new(Mutex::new(tx)),
        })
    }

    fn waker(&self) -> impl Fn() + Send + Sync + 'static {
        let tx = self.tx.clone();
        move || {
            if let Ok(mut stream) = tx.lock() {
                let _ = stream.write_all(&[1]);
            }
        }
    }

    fn drain(&mut self) {
        let mut buf = [0u8; 64];
        while matches!(self.rx.read(&mut buf), Ok(n) if n > 0) {}
    }
}

/// An established Wayland connection with its initial protocol snapshot.
pub(super) struct Bootstrap {
    conn: Connection,
    event_queue: EventQueue<WaylandState>,
    state: WaylandState,
}

impl Bootstrap {
    pub(super) fn snapshot(&self) -> CompositorState {
        self.state.snapshot()
    }
}

/// Connect to Wayland, bind supported globals, and collect initial state.
pub(super) fn bootstrap() -> Result<Bootstrap> {
    let conn = Connection::connect_to_env().context("Failed to connect to Wayland display")?;
    let display = conn.display();
    let mut event_queue = conn.new_event_queue();
    let qh = event_queue.handle();

    let mut state = WaylandState::default();
    let _registry = display.get_registry(&qh, ());

    // Roundtrip 1: receive all initial registry globals and bind preferred managers.
    event_queue
        .roundtrip(&mut state)
        .context("Initial Wayland registry roundtrip failed")?;

    // Bind read-only ext-foreign-toplevel-list only if wlr-foreign-toplevel wasn't advertised.
    if state.wlr_toplevel_manager.is_none()
        && let Some((name, version)) = state.pending_ext_toplevel_list.take()
        && let Some(registry) = state.registry.clone()
    {
        let mgr = registry.bind::<ExtForeignToplevelListV1, _, _>(name, version.min(1), &qh, ());
        state.ext_toplevel_list = Some(mgr);
    }

    // Roundtrip 2: receive initial outputs, workspaces, and toplevel handles.
    event_queue
        .roundtrip(&mut state)
        .context("Wayland protocol discovery roundtrip failed")?;

    // Roundtrip 3: collect properties/done events for handles created during roundtrip 2.
    event_queue
        .roundtrip(&mut state)
        .context("Wayland initial state roundtrip failed")?;

    info!(
        "Wayland backend bound: outputs={}, ext_workspace={}, wlr_toplevel={}, ext_toplevel_list={}",
        state.outputs.len(),
        state.workspace_manager.is_some(),
        state.wlr_toplevel_manager.is_some(),
        state.ext_toplevel_list.is_some(),
    );

    Ok(Bootstrap {
        conn,
        event_queue,
        state,
    })
}

/// Start the Wayland event & command loop on a dedicated supervised thread.
pub(super) fn start_listener(
    data: Mutable<CompositorState>,
    token: RunToken,
    jobs: &JobQueue<CompositorCommand>,
    first: Bootstrap,
) -> Result<RefreshHandle> {
    let mut wake = WakePipe::new()?;
    let refresh_requested = Arc::new(AtomicBool::new(false));
    let refresh = RefreshHandle {
        wake: wake.tx.clone(),
        requested: refresh_requested.clone(),
    };
    let mut job_rx = jobs.attach(wake.waker());

    // Wake poll() immediately if this run is cancelled.
    let cancel_wake = wake.waker();
    let cancel_token = token.clone();
    tokio::spawn(async move {
        cancel_token.cancelled().await;
        cancel_wake();
    });

    let mut first = Some(first);
    token.supervise_blocking("Wayland", move |token| {
        let mut session = match first.take() {
            Some(boot) => boot,
            None => bootstrap()?,
        };
        publish(&session.state, &data, token);
        run_loop(
            &mut session,
            &mut wake,
            &mut job_rx,
            &refresh_requested,
            &data,
            token,
        )
    });

    Ok(refresh)
}

fn publish(state: &WaylandState, data: &Mutable<CompositorState>, token: &RunToken) {
    let snapshot = state.snapshot();
    token.write(data, |current| {
        if *current != snapshot {
            *current = snapshot;
        }
    });
}

fn run_loop(
    session: &mut Bootstrap,
    wake: &mut WakePipe,
    job_rx: &mut JobReceiver<CompositorCommand>,
    refresh_requested: &AtomicBool,
    data: &Mutable<CompositorState>,
    token: &RunToken,
) -> Result<()> {
    token.active();

    loop {
        if !token.alive() {
            return Ok(());
        }

        session
            .event_queue
            .dispatch_pending(&mut session.state)
            .context("Dispatching pending Wayland events")?;

        job_rx.drain(|cmd| {
            session.state.execute_command(cmd)?;
            session.conn.flush().context("Flushing Wayland command")
        });

        if refresh_requested.swap(false, Ordering::AcqRel) {
            session
                .event_queue
                .roundtrip(&mut session.state)
                .context("Refreshing Wayland state")?;
            session.state.dirty = true;
        }

        if session.state.take_dirty() {
            publish(&session.state, data, token);
        }

        if !token.alive() {
            return Ok(());
        }

        session
            .conn
            .flush()
            .context("Flushing Wayland connection")?;

        let Some(guard) = session.event_queue.prepare_read() else {
            continue;
        };

        let wl_fd = guard.connection_fd().as_raw_fd();
        let wake_fd = wake.rx.as_raw_fd();
        let mut fds = [
            libc::pollfd {
                fd: wl_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        // SAFETY: `fds` points to two valid pollfd structs whose fds live for this call.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("Polling Wayland connection");
        }

        if (fds[1].revents & libc::POLLIN) != 0 {
            wake.drain();
        }

        if (fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            anyhow::bail!("Wayland display connection closed");
        }

        if (fds[0].revents & libc::POLLIN) != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(err).context("Reading Wayland events"),
            }
        } else {
            drop(guard);
        }
    }
}

// ============================================================================
// Internal Wayland protocol state
// ============================================================================

#[derive(Debug, Default)]
struct OutputEntry {
    registry_name: u32,
    proxy: Option<WlOutput>,
    xdg_output: Option<ZxdgOutputV1>,
    name: String,
    mode_size: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
    geometry_pos: (i32, i32),
    logical_pos: Option<(i32, i32)>,
    scale: i32,
}

impl OutputEntry {
    fn logical_geometry(&self) -> (i32, i32, u32, u32, f32) {
        let (x, y) = self.logical_pos.unwrap_or(self.geometry_pos);
        if let Some((w, h)) = self.logical_size
            && w > 0
            && h > 0
        {
            // xdg-output logical size already accounts for fractional scale and transform.
            return (x, y, w as u32, h as u32, 1.0);
        }
        if let Some((w, h)) = self.mode_size
            && w > 0
            && h > 0
        {
            return (x, y, w as u32, h as u32, self.scale.max(1) as f32);
        }
        (x, y, 0, 0, 1.0)
    }
}

#[derive(Debug, Default)]
struct WorkspaceGroupEntry {
    outputs: Vec<ObjectId>,
    workspaces: Vec<ObjectId>,
}

#[derive(Debug)]
struct WorkspaceEntry {
    stable_id: i32,
    insertion_order: u64,
    handle: Option<ExtWorkspaceHandleV1>,
    name: String,
    coordinates: Vec<u32>,
    is_active: bool,
    is_urgent: bool,
    is_hidden: bool,
}

#[derive(Debug)]
struct ToplevelEntry {
    stable_id: u64,
    insertion_order: u64,
    wlr_handle: Option<ZwlrForeignToplevelHandleV1>,
    ext_identifier: Option<String>,
    title: String,
    app_id: String,
    outputs: Vec<ObjectId>,
    is_activated: bool,
    is_minimized: bool,
}

#[derive(Default)]
struct WaylandState {
    registry: Option<WlRegistry>,
    seat: Option<WlSeat>,
    xdg_output_manager: Option<ZxdgOutputManagerV1>,
    workspace_manager: Option<ExtWorkspaceManagerV1>,
    wlr_toplevel_manager: Option<ZwlrForeignToplevelManagerV1>,
    ext_toplevel_list: Option<ExtForeignToplevelListV1>,
    pending_ext_toplevel_list: Option<(u32, u32)>,

    outputs: HashMap<ObjectId, OutputEntry>,
    output_by_registry: HashMap<u32, ObjectId>,
    workspace_groups: HashMap<ObjectId, WorkspaceGroupEntry>,
    workspaces: HashMap<ObjectId, WorkspaceEntry>,
    toplevels: HashMap<ObjectId, ToplevelEntry>,

    next_workspace_id: i32,
    next_toplevel_id: u64,
    next_order: u64,
    dirty: bool,
}

impl WaylandState {
    fn take_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.dirty, false)
    }

    fn alloc_workspace_id(&mut self) -> i32 {
        self.next_workspace_id += 1;
        self.next_workspace_id
    }

    fn alloc_toplevel_id(&mut self) -> u64 {
        self.next_toplevel_id += 1;
        self.next_toplevel_id
    }

    fn alloc_order(&mut self) -> u64 {
        self.next_order += 1;
        self.next_order
    }

    fn output_name(&self, output_id: &ObjectId) -> Option<&str> {
        self.outputs
            .get(output_id)
            .map(|o| o.name.as_str())
            .filter(|name| !name.is_empty())
    }

    fn workspace_monitor(&self, ws_id: &ObjectId) -> Option<String> {
        self.workspace_groups
            .values()
            .find(|group| group.workspaces.contains(ws_id))
            .and_then(|group| {
                group
                    .outputs
                    .iter()
                    .find_map(|out_id| self.output_name(out_id))
            })
            .map(str::to_string)
    }

    fn snapshot(&self) -> CompositorState {
        // Stable monitor ordering by output name.
        let mut named_outputs: Vec<(&ObjectId, &OutputEntry)> = self
            .outputs
            .iter()
            .filter(|(_, o)| !o.name.is_empty())
            .collect();
        named_outputs.sort_by(|a, b| {
            a.1.name
                .cmp(&b.1.name)
                .then_with(|| a.1.registry_name.cmp(&b.1.registry_name))
        });

        let monitor_index: HashMap<&str, i128> = named_outputs
            .iter()
            .enumerate()
            .map(|(idx, (_, o))| (o.name.as_str(), idx as i128))
            .collect();

        let single_monitor_name =
            (named_outputs.len() == 1).then(|| named_outputs[0].1.name.clone());

        // Build sorted workspaces and track each monitor's active workspace.
        let mut raw_workspaces: Vec<(&ObjectId, &WorkspaceEntry, String)> = self
            .workspaces
            .iter()
            .map(|(id, ws)| {
                let monitor = self
                    .workspace_monitor(id)
                    .or_else(|| single_monitor_name.clone())
                    .unwrap_or_default();
                (id, ws, monitor)
            })
            .collect();
        raw_workspaces.sort_by_key(|a| workspace_sort_key(a.1));

        let mut monitor_active_ws: HashMap<String, i32> = HashMap::new();
        let mut first_active_ws: Option<i32> = None;

        let workspaces: Vec<Workspace> = raw_workspaces
            .iter()
            .map(|(_, ws, monitor)| {
                if ws.is_active && !ws.is_hidden {
                    if !monitor.is_empty() {
                        monitor_active_ws
                            .entry(monitor.clone())
                            .or_insert(ws.stable_id);
                    }
                    first_active_ws.get_or_insert(ws.stable_id);
                }
                let index = ws
                    .coordinates
                    .first()
                    .and_then(|&c| i32::try_from(c).ok())
                    .or_else(|| ws.name.trim().parse::<i32>().ok())
                    .unwrap_or(ws.stable_id);
                let name = if ws.name.is_empty() {
                    index.to_string()
                } else {
                    ws.name.clone()
                };
                Workspace {
                    id: ws.stable_id,
                    index,
                    name,
                    monitor: monitor.clone(),
                    monitor_id: monitor_index.get(monitor.as_str()).copied(),
                    windows: 0,
                    is_special: ws.is_hidden,
                    has_urgent: ws.is_urgent,
                }
            })
            .collect();

        let monitors: Vec<Monitor> = named_outputs
            .iter()
            .enumerate()
            .map(|(idx, (_, output))| {
                let (x, y, width, height, scale) = output.logical_geometry();
                Monitor {
                    id: idx as i128,
                    name: output.name.clone(),
                    active_workspace_id: monitor_active_ws.get(&output.name).copied().unwrap_or(-1),
                    special_workspace_id: -1,
                    width,
                    height,
                    x,
                    y,
                    scale,
                }
            })
            .collect();

        let mut sorted_toplevels: Vec<&ToplevelEntry> = self.toplevels.values().collect();
        sorted_toplevels.sort_by_key(|t| t.insertion_order);

        let mut active_window: Option<ActiveWindow> = None;
        let mut active_window_monitor: Option<String> = None;

        let windows: Vec<Window> = sorted_toplevels
            .into_iter()
            .map(|t| {
                let id = t
                    .ext_identifier
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| t.stable_id.to_string());
                let monitor = t
                    .outputs
                    .iter()
                    .find_map(|out_id| self.output_name(out_id).map(str::to_string))
                    .or_else(|| single_monitor_name.clone())
                    .unwrap_or_default();
                if t.is_activated && active_window.is_none() {
                    active_window = Some(ActiveWindow {
                        title: t.title.clone(),
                        class: t.app_id.clone(),
                        address: id.clone(),
                    });
                    if !monitor.is_empty() {
                        active_window_monitor = Some(monitor.clone());
                    }
                }
                Window {
                    id,
                    app_id: t.app_id.clone(),
                    title: t.title.clone(),
                    monitor,
                    workspace_id: 0,
                    is_focused: t.is_activated,
                    is_minimized: t.is_minimized,
                    is_urgent: false,
                    pid: None,
                    geometry: None,
                }
            })
            .collect();

        let active_workspace_id = active_window_monitor
            .as_deref()
            .and_then(|mon| monitor_active_ws.get(mon).copied())
            .or(first_active_ws);

        CompositorState {
            workspaces,
            monitors,
            active_workspace_id,
            active_window,
            windows,
            keyboard_layout: String::new(),
            submap: None,
        }
    }

    fn execute_command(&self, cmd: CompositorCommand) -> Result<()> {
        match cmd {
            CompositorCommand::FocusWorkspace(id) => {
                let Some(manager) = &self.workspace_manager else {
                    debug!(
                        "FocusWorkspace ignored: compositor does not advertise ext-workspace-v1"
                    );
                    return Ok(());
                };
                let ws = self
                    .workspaces
                    .values()
                    .find(|w| w.stable_id == id)
                    .and_then(|w| w.handle.as_ref())
                    .ok_or_else(|| anyhow!("Workspace {} not found in Wayland backend", id))?;
                ws.activate();
                manager.commit();
                Ok(())
            }
            CompositorCommand::ScrollWorkspace(dir) => {
                let Some(manager) = &self.workspace_manager else {
                    debug!(
                        "ScrollWorkspace ignored: compositor does not advertise ext-workspace-v1"
                    );
                    return Ok(());
                };
                let snapshot = self.snapshot();
                let Some(target_id) = scroll_target_workspace(&snapshot, dir) else {
                    return Ok(());
                };
                if let Some(handle) = self
                    .workspaces
                    .values()
                    .find(|w| w.stable_id == target_id)
                    .and_then(|w| w.handle.as_ref())
                {
                    handle.activate();
                    manager.commit();
                }
                Ok(())
            }
            CompositorCommand::FocusWindow(id) => {
                let Some(toplevel) = self.find_wlr_toplevel(&id) else {
                    debug!(
                        "FocusWindow({}) ignored: toplevel not found or read-only protocol",
                        id
                    );
                    return Ok(());
                };
                let Some(seat) = &self.seat else {
                    anyhow::bail!("Cannot focus window: no wl_seat advertised by compositor");
                };
                toplevel.activate(seat);
                Ok(())
            }
            CompositorCommand::CloseWindow(id) => {
                let Some(toplevel) = self.find_wlr_toplevel(&id) else {
                    debug!(
                        "CloseWindow({}) ignored: toplevel not found or read-only protocol",
                        id
                    );
                    return Ok(());
                };
                toplevel.close();
                Ok(())
            }
            CompositorCommand::FocusSpecialWorkspace(_)
            | CompositorCommand::ToggleSpecialWorkspace(_)
            | CompositorCommand::FocusMonitor(_)
            | CompositorCommand::NextKeyboardLayout
            | CompositorCommand::Custom(_, _) => {
                debug!(
                    "Command {:?} is not supported by generic Wayland backend",
                    cmd
                );
                Ok(())
            }
        }
    }

    fn find_wlr_toplevel(&self, id: &str) -> Option<&ZwlrForeignToplevelHandleV1> {
        self.toplevels.values().find_map(|t| {
            let entry_id = t
                .ext_identifier
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| t.stable_id.to_string());
            (entry_id == id).then_some(t.wlr_handle.as_ref()).flatten()
        })
    }
}

/// Ordering key for workspaces: coordinates first, then numeric name, then creation order.
fn workspace_sort_key(ws: &WorkspaceEntry) -> (u8, i64, u64) {
    if let Some(&coord) = ws.coordinates.first() {
        (0, coord as i64, ws.insertion_order)
    } else if let Ok(num) = ws.name.trim().parse::<i64>() {
        (1, num, ws.insertion_order)
    } else {
        (2, 0, ws.insertion_order)
    }
}

/// Pick the next or previous visible workspace on the active monitor.
fn scroll_target_workspace(state: &CompositorState, dir: i32) -> Option<i32> {
    if dir == 0 {
        return None;
    }
    let current = state.active_workspace()?;
    let siblings: Vec<&Workspace> = state
        .workspaces
        .iter()
        .filter(|w| !w.is_special && w.monitor == current.monitor)
        .collect();
    let pos = siblings.iter().position(|w| w.id == current.id)?;
    let next_pos = if dir > 0 {
        (pos + 1).min(siblings.len() - 1)
    } else {
        pos.saturating_sub(1)
    };
    (next_pos != pos).then(|| siblings[next_pos].id)
}

/// Decode `ext_workspace_handle_v1::Coordinates` native-endian u32 array.
fn decode_u32_array(bytes: &[u8]) -> Vec<u32> {
    bytes
        .chunks_exact(4)
        .map(|chunk| u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect()
}

/// Decode `zwlr_foreign_toplevel_handle_v1::State` native-endian u32 state flags.
fn decode_wlr_toplevel_states(bytes: &[u8]) -> (bool, bool) {
    let mut activated = false;
    let mut minimized = false;
    for raw in decode_u32_array(bytes) {
        if raw == zwlr_foreign_toplevel_handle_v1::State::Activated as u32 {
            activated = true;
        } else if raw == zwlr_foreign_toplevel_handle_v1::State::Minimized as u32 {
            minimized = true;
        }
    }
    (activated, minimized)
}

// ============================================================================
// wayland-client Dispatch implementations
// ============================================================================

impl Dispatch<WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if state.registry.is_none() {
            state.registry = Some(registry.clone());
        }
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    let seat = registry.bind::<WlSeat, _, _>(name, version.min(9), qh, ());
                    state.seat = Some(seat);
                }
                "wl_output" => {
                    let output = registry.bind::<WlOutput, _, _>(name, version.min(4), qh, ());
                    let out_id = output.id();
                    let xdg_output = state
                        .xdg_output_manager
                        .as_ref()
                        .map(|mgr| mgr.get_xdg_output(&output, qh, out_id.clone()));
                    state.output_by_registry.insert(name, out_id.clone());
                    state.outputs.insert(
                        out_id,
                        OutputEntry {
                            registry_name: name,
                            proxy: Some(output),
                            xdg_output,
                            scale: 1,
                            ..Default::default()
                        },
                    );
                    state.dirty = true;
                }
                "zxdg_output_manager_v1" if state.xdg_output_manager.is_none() => {
                    let mgr =
                        registry.bind::<ZxdgOutputManagerV1, _, _>(name, version.min(3), qh, ());
                    for (out_id, entry) in state.outputs.iter_mut() {
                        if entry.xdg_output.is_none()
                            && let Some(output) = &entry.proxy
                        {
                            entry.xdg_output = Some(mgr.get_xdg_output(output, qh, out_id.clone()));
                        }
                    }
                    state.xdg_output_manager = Some(mgr);
                }
                "ext_workspace_manager_v1" if state.workspace_manager.is_none() => {
                    let mgr =
                        registry.bind::<ExtWorkspaceManagerV1, _, _>(name, version.min(1), qh, ());
                    state.workspace_manager = Some(mgr);
                }
                "zwlr_foreign_toplevel_manager_v1" if state.wlr_toplevel_manager.is_none() => {
                    let mgr = registry.bind::<ZwlrForeignToplevelManagerV1, _, _>(
                        name,
                        version.min(3),
                        qh,
                        (),
                    );
                    state.wlr_toplevel_manager = Some(mgr);
                }
                "ext_foreign_toplevel_list_v1" => {
                    state.pending_ext_toplevel_list = Some((name, version));
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(out_id) = state.output_by_registry.remove(&name) {
                    if let Some(entry) = state.outputs.remove(&out_id)
                        && let Some(xdg) = entry.xdg_output
                    {
                        xdg.destroy();
                    }
                    state.dirty = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, ()> for WaylandState {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.outputs.get_mut(&output.id()) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } if entry.name.is_empty() => {
                entry.name = name;
            }
            wl_output::Event::Geometry { x, y, .. } => {
                entry.geometry_pos = (x, y);
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                let bits = match flags {
                    WEnum::Value(bits) => bits,
                    WEnum::Unknown(raw) => wl_output::Mode::from_bits_truncate(raw),
                };
                if bits.contains(wl_output::Mode::Current) {
                    entry.mode_size = Some((width, height));
                }
            }
            wl_output::Event::Scale { factor } => {
                entry.scale = factor;
            }
            wl_output::Event::Done => {
                state.dirty = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputManagerV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &ZxdgOutputManagerV1,
        _: <ZxdgOutputManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZxdgOutputV1, ObjectId> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        output_id: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.outputs.get_mut(output_id) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::Name { name } => {
                entry.name = name;
                state.dirty = true;
            }
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                entry.logical_pos = Some((x, y));
                state.dirty = true;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                entry.logical_size = Some((width, height));
                state.dirty = true;
            }
            zxdg_output_v1::Event::Done => {
                state.dirty = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtWorkspaceManagerV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ExtWorkspaceManagerV1,
        event: ext_workspace_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_workspace_manager_v1::Event::WorkspaceGroup { workspace_group } => {
                state
                    .workspace_groups
                    .insert(workspace_group.id(), WorkspaceGroupEntry::default());
            }
            ext_workspace_manager_v1::Event::Workspace { workspace } => {
                let stable_id = state.alloc_workspace_id();
                let insertion_order = state.alloc_order();
                let id = workspace.id();
                state.workspaces.insert(
                    id,
                    WorkspaceEntry {
                        stable_id,
                        insertion_order,
                        handle: Some(workspace),
                        name: String::new(),
                        coordinates: Vec::new(),
                        is_active: false,
                        is_urgent: false,
                        is_hidden: false,
                    },
                );
            }
            ext_workspace_manager_v1::Event::Done => {
                state.dirty = true;
            }
            ext_workspace_manager_v1::Event::Finished => {
                warn!("Compositor finished ext_workspace_manager_v1");
                state.workspace_manager = None;
                state.workspace_groups.clear();
                state.workspaces.clear();
                state.dirty = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WaylandState, ExtWorkspaceManagerV1, [
        ext_workspace_manager_v1::EVT_WORKSPACE_GROUP_OPCODE => (ExtWorkspaceGroupHandleV1, ()),
        ext_workspace_manager_v1::EVT_WORKSPACE_OPCODE => (ExtWorkspaceHandleV1, ()),
    ]);
}

impl Dispatch<ExtWorkspaceGroupHandleV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        group: &ExtWorkspaceGroupHandleV1,
        event: ext_workspace_group_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let group_id = group.id();
        match event {
            ext_workspace_group_handle_v1::Event::OutputEnter { output } => {
                if let Some(entry) = state.workspace_groups.get_mut(&group_id)
                    && !entry.outputs.contains(&output.id())
                {
                    entry.outputs.push(output.id());
                }
            }
            ext_workspace_group_handle_v1::Event::OutputLeave { output } => {
                if let Some(entry) = state.workspace_groups.get_mut(&group_id) {
                    entry.outputs.retain(|id| id != &output.id());
                }
            }
            ext_workspace_group_handle_v1::Event::WorkspaceEnter { workspace } => {
                if let Some(entry) = state.workspace_groups.get_mut(&group_id)
                    && !entry.workspaces.contains(&workspace.id())
                {
                    entry.workspaces.push(workspace.id());
                }
            }
            ext_workspace_group_handle_v1::Event::WorkspaceLeave { workspace } => {
                if let Some(entry) = state.workspace_groups.get_mut(&group_id) {
                    entry.workspaces.retain(|id| id != &workspace.id());
                }
            }
            ext_workspace_group_handle_v1::Event::Removed => {
                state.workspace_groups.remove(&group_id);
                group.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtWorkspaceHandleV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        workspace: &ExtWorkspaceHandleV1,
        event: ext_workspace_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let ws_id = workspace.id();
        match event {
            ext_workspace_handle_v1::Event::Name { name } => {
                if let Some(entry) = state.workspaces.get_mut(&ws_id) {
                    entry.name = name;
                }
            }
            ext_workspace_handle_v1::Event::Coordinates { coordinates } => {
                if let Some(entry) = state.workspaces.get_mut(&ws_id) {
                    entry.coordinates = decode_u32_array(&coordinates);
                }
            }
            ext_workspace_handle_v1::Event::State { state: flags } => {
                if let Some(entry) = state.workspaces.get_mut(&ws_id) {
                    let bits = match flags {
                        WEnum::Value(bits) => bits,
                        WEnum::Unknown(raw) => {
                            ext_workspace_handle_v1::State::from_bits_truncate(raw)
                        }
                    };
                    entry.is_active = bits.contains(ext_workspace_handle_v1::State::Active);
                    entry.is_urgent = bits.contains(ext_workspace_handle_v1::State::Urgent);
                    entry.is_hidden = bits.contains(ext_workspace_handle_v1::State::Hidden);
                }
            }
            ext_workspace_handle_v1::Event::Removed => {
                state.workspaces.remove(&ws_id);
                for group in state.workspace_groups.values_mut() {
                    group.workspaces.retain(|id| id != &ws_id);
                }
                workspace.destroy();
                state.dirty = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => {
                let stable_id = state.alloc_toplevel_id();
                let insertion_order = state.alloc_order();
                let id = toplevel.id();
                state.toplevels.insert(
                    id,
                    ToplevelEntry {
                        stable_id,
                        insertion_order,
                        wlr_handle: Some(toplevel),
                        ext_identifier: None,
                        title: String::new(),
                        app_id: String::new(),
                        outputs: Vec::new(),
                        is_activated: false,
                        is_minimized: false,
                    },
                );
            }
            zwlr_foreign_toplevel_manager_v1::Event::Finished => {
                warn!("Compositor finished zwlr_foreign_toplevel_manager_v1");
                state.wlr_toplevel_manager = None;
                state.toplevels.clear();
                state.dirty = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WaylandState, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        toplevel: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = toplevel.id();
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::Title { title } => {
                if let Some(entry) = state.toplevels.get_mut(&id) {
                    entry.title = title;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                if let Some(entry) = state.toplevels.get_mut(&id) {
                    entry.app_id = app_id;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::OutputEnter { output } => {
                if let Some(entry) = state.toplevels.get_mut(&id)
                    && !entry.outputs.contains(&output.id())
                {
                    entry.outputs.push(output.id());
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::OutputLeave { output } => {
                if let Some(entry) = state.toplevels.get_mut(&id) {
                    entry.outputs.retain(|o| o != &output.id());
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::State { state: raw } => {
                if let Some(entry) = state.toplevels.get_mut(&id) {
                    let (activated, minimized) = decode_wlr_toplevel_states(&raw);
                    entry.is_activated = activated;
                    entry.is_minimized = minimized;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::Done => {
                state.dirty = true;
            }
            zwlr_foreign_toplevel_handle_v1::Event::Closed => {
                state.toplevels.remove(&id);
                toplevel.destroy();
                state.dirty = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } => {
                let stable_id = state.alloc_toplevel_id();
                let insertion_order = state.alloc_order();
                let id = toplevel.id();
                state.toplevels.insert(
                    id,
                    ToplevelEntry {
                        stable_id,
                        insertion_order,
                        wlr_handle: None,
                        ext_identifier: None,
                        title: String::new(),
                        app_id: String::new(),
                        outputs: Vec::new(),
                        is_activated: false,
                        is_minimized: false,
                    },
                );
            }
            ext_foreign_toplevel_list_v1::Event::Finished => {
                state.ext_toplevel_list = None;
                state.toplevels.clear();
                state.dirty = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WaylandState, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        toplevel: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = toplevel.id();
        match event {
            ext_foreign_toplevel_handle_v1::Event::Title { title } => {
                if let Some(entry) = state.toplevels.get_mut(&id) {
                    entry.title = title;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                if let Some(entry) = state.toplevels.get_mut(&id) {
                    entry.app_id = app_id;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                if let Some(entry) = state.toplevels.get_mut(&id) {
                    entry.ext_identifier = Some(identifier);
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Done => {
                state.dirty = true;
            }
            ext_foreign_toplevel_handle_v1::Event::Closed => {
                state.toplevels.remove(&id);
                toplevel.destroy();
                state.dirty = true;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace_entry(stable_id: i32, name: &str, coords: Vec<u32>, order: u64) -> WorkspaceEntry {
        WorkspaceEntry {
            stable_id,
            insertion_order: order,
            handle: None,
            name: name.to_string(),
            coordinates: coords,
            is_active: false,
            is_urgent: false,
            is_hidden: false,
        }
    }

    #[test]
    fn output_prefers_xdg_logical_geometry_over_wl_mode() {
        let mut output = OutputEntry {
            name: "DP-1".to_string(),
            mode_size: Some((3840, 2160)),
            geometry_pos: (0, 0),
            scale: 2,
            ..Default::default()
        };
        assert_eq!(output.logical_geometry(), (0, 0, 3840, 2160, 2.0));

        // Fractional scaling (1.5x) or rotated monitor: xdg logical size wins with scale 1.0.
        output.logical_pos = Some((1920, 0));
        output.logical_size = Some((2560, 1440));
        assert_eq!(output.logical_geometry(), (1920, 0, 2560, 1440, 1.0));
    }

    #[test]
    fn workspaces_sort_by_coordinates_then_numeric_name_then_order() {
        let mut entries = [
            workspace_entry(1, "10", vec![], 1),
            workspace_entry(2, "2", vec![], 2),
            workspace_entry(3, "web", vec![0], 3),
            workspace_entry(4, "notes", vec![], 4),
            workspace_entry(5, "code", vec![1], 5),
        ];
        entries.sort_by_key(workspace_sort_key);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["web", "code", "2", "10", "notes"]);
    }

    #[test]
    fn scroll_target_steps_within_active_monitor_and_skips_hidden() {
        let state = CompositorState {
            active_workspace_id: Some(2),
            workspaces: vec![
                Workspace {
                    id: 1,
                    monitor: "DP-1".into(),
                    ..Default::default()
                },
                Workspace {
                    id: 2,
                    monitor: "DP-1".into(),
                    ..Default::default()
                },
                Workspace {
                    id: 3,
                    monitor: "DP-1".into(),
                    is_special: true,
                    ..Default::default()
                },
                Workspace {
                    id: 4,
                    monitor: "DP-1".into(),
                    ..Default::default()
                },
                Workspace {
                    id: 5,
                    monitor: "HDMI-A-1".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        assert_eq!(scroll_target_workspace(&state, 1), Some(4));
        assert_eq!(scroll_target_workspace(&state, -1), Some(1));
        assert_eq!(scroll_target_workspace(&state, 0), None);
    }

    #[test]
    fn decodes_wlr_toplevel_state_flags() {
        let bytes: Vec<u8> = [
            zwlr_foreign_toplevel_handle_v1::State::Maximized as u32,
            zwlr_foreign_toplevel_handle_v1::State::Activated as u32,
        ]
        .into_iter()
        .flat_map(u32::to_ne_bytes)
        .collect();
        assert_eq!(decode_wlr_toplevel_states(&bytes), (true, false));

        let minimized: Vec<u8> = (zwlr_foreign_toplevel_handle_v1::State::Minimized as u32)
            .to_ne_bytes()
            .to_vec();
        assert_eq!(decode_wlr_toplevel_states(&minimized), (false, true));
    }
}
