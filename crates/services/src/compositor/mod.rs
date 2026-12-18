//! Compositor service for workspace and monitor management.
//!
//! This module provides an event-driven subscriber for monitoring compositor state
//! (workspaces, monitors, active window, keyboard layout) and executing commands.
//! It supports dedicated IPC backends (Hyprland, Niri, Mango), a generic Wayland
//! protocol backend (`ext-workspace-v1`, `zwlr-foreign-toplevel`, `xdg-output`),
//! and a no-op fallback when no compositor interface is available.
//!
//! Uses incremental updates with direct Mutable mutation for efficiency.

pub mod hyprland;
pub mod mango;
pub mod niri;
pub mod types;
pub mod wayland;

use anyhow::Result;
use futures_signals::signal::{Mutable, MutableSignalCloned};
use tracing::{debug, info, warn};

use crate::jobs::JobQueue;
use crate::lifecycle::{Lifecycle, ManagedService, ServiceMode};
pub use types::{
    ActiveWindow, CompositorBackend, CompositorCommand, CompositorState, Monitor, Window,
    WindowGeometry, Workspace,
};

/// Event-driven compositor subscriber.
///
/// This subscriber monitors compositor state (workspaces, monitors, windows)
/// and provides reactive state updates through `futures_signals`.
///
/// Uses incremental updates - only the changed fields are updated on each event,
/// rather than refetching the entire state.
#[derive(Debug, Clone)]
pub struct CompositorSubscriber {
    data: Mutable<CompositorState>,
    backend: CompositorBackend,
    lifecycle: Lifecycle,
    jobs: JobQueue<CompositorCommand>,
    wayland_refresh: Option<wayland::RefreshHandle>,
}

impl CompositorSubscriber {
    /// Create a new compositor subscriber and start monitoring.
    ///
    /// Automatically detects the running compositor backend, falling back to
    /// standard Wayland extension protocols and finally to a no-op backend.
    pub async fn new() -> Result<Self> {
        let mut backend = detect_backend();
        let mut niri_stream = None;
        let mut wayland_boot = None;

        let initial_state = match backend {
            CompositorBackend::Hyprland => hyprland::fetch_full_state()?,
            CompositorBackend::Niri => {
                let stream = niri::bootstrap()?;
                let snapshot = stream.snapshot();
                niri_stream = Some(stream);
                snapshot
            }
            CompositorBackend::Mango => mango::fetch_full_state()?,
            CompositorBackend::Wayland => match wayland::bootstrap() {
                Ok(boot) => {
                    let snapshot = boot.snapshot();
                    wayland_boot = Some(boot);
                    snapshot
                }
                Err(err) => {
                    warn!(
                        "Generic Wayland compositor backend failed to initialize ({err:#}); falling back to no-op"
                    );
                    backend = CompositorBackend::None;
                    CompositorState::default()
                }
            },
            CompositorBackend::None => CompositorState::default(),
        };

        info!("Detected compositor backend: {}", backend.name());

        let data = Mutable::new(initial_state);
        let lifecycle = Lifecycle::new(ServiceMode::Eager);
        let jobs = JobQueue::new("Compositor");

        if backend == CompositorBackend::None {
            return Ok(Self::unavailable());
        }

        let token = lifecycle.begin();
        let mut wayland_refresh = None;

        // Blocking listeners, each on its own thread and retried on disconnect.
        match backend {
            CompositorBackend::Hyprland => hyprland::start_listener(data.clone(), token.clone()),
            CompositorBackend::Niri => {
                if let Some(stream) = niri_stream {
                    niri::start_listener(data.clone(), token.clone(), stream);
                }
            }
            CompositorBackend::Mango => mango::start_listener(data.clone(), token.clone()),
            CompositorBackend::Wayland => {
                if let Some(boot) = wayland_boot {
                    wayland_refresh = Some(wayland::start_listener(
                        data.clone(),
                        token.clone(),
                        &jobs,
                        boot,
                    )?);
                }
            }
            CompositorBackend::None => unreachable!(),
        }

        // IPC backends use blocking socket round trips on the blocking pool;
        // the Wayland backend drains `jobs` directly on its event-loop thread.
        if backend != CompositorBackend::Wayland {
            jobs.run(token.clone(), move |command| async move {
                tokio::task::spawn_blocking(move || execute(backend, command)).await?
            });
        }
        token.active();

        Ok(Self {
            data,
            backend,
            lifecycle,
            jobs,
            wayland_refresh,
        })
    }

    /// Build a read-only no-op subscriber when no compositor backend is available.
    fn unavailable() -> Self {
        let lifecycle = Lifecycle::new(ServiceMode::Eager);
        lifecycle.set_unavailable();
        Self {
            data: Mutable::new(CompositorState::default()),
            backend: CompositorBackend::None,
            lifecycle,
            jobs: JobQueue::new("Compositor"),
            wayland_refresh: None,
        }
    }

    /// Get a signal that emits when compositor state changes.
    pub fn subscribe(&self) -> MutableSignalCloned<CompositorState> {
        self.data.signal_cloned()
    }

    /// Get the current state snapshot.
    pub fn get(&self) -> CompositorState {
        self.data.get_cloned()
    }

    /// Get the detected compositor backend.
    pub fn backend(&self) -> CompositorBackend {
        self.backend
    }

    /// Queue a compositor command. Failures are logged.
    pub fn dispatch(&self, command: CompositorCommand) {
        if self.backend == CompositorBackend::None {
            debug!("Compositor unavailable, ignoring command: {:?}", command);
            return;
        }
        self.jobs.send(command);
    }

    /// Force a full state refresh.
    ///
    /// Normally not needed as incremental updates keep state in sync,
    /// but can be useful if state gets out of sync for some reason.
    pub fn refresh(&self) -> Result<()> {
        let new_state = match self.backend {
            CompositorBackend::Hyprland => hyprland::fetch_full_state()?,
            CompositorBackend::Niri => return niri::refresh(&self.data),
            CompositorBackend::Mango => mango::fetch_full_state()?,
            CompositorBackend::Wayland => {
                if let Some(refresh) = &self.wayland_refresh {
                    refresh.trigger();
                }
                return Ok(());
            }
            CompositorBackend::None => return Ok(()),
        };
        self.data.set_neq(new_state);
        Ok(())
    }
}

impl ManagedService for CompositorSubscriber {
    fn name(&self) -> &'static str {
        "Compositor"
    }

    fn lifecycle(&self) -> &Lifecycle {
        &self.lifecycle
    }

    fn memory_bytes(&self) -> usize {
        let data = self.data.lock_ref();
        size_of::<CompositorState>()
            + data.keyboard_layout.len()
            + data.submap.as_ref().map_or(0, String::len)
            + data
                .workspaces
                .iter()
                .map(|ws| size_of::<Workspace>() + ws.name.len() + ws.monitor.len())
                .sum::<usize>()
            + data
                .monitors
                .iter()
                .map(|monitor| size_of::<Monitor>() + monitor.name.len())
                .sum::<usize>()
            + data
                .windows
                .iter()
                .map(|window| {
                    size_of::<Window>()
                        + window.id.len()
                        + window.app_id.len()
                        + window.title.len()
                        + window.monitor.len()
                })
                .sum::<usize>()
            + data.active_window.as_ref().map_or(0, |window| {
                size_of::<ActiveWindow>()
                    + window.title.len()
                    + window.class.len()
                    + window.address.len()
            })
    }

    /// The shell has no meaning without a compositor connection, so this one
    /// is brought up by [`CompositorSubscriber::new`] and shown read-only.
    fn start(&self) {}

    fn controllable(&self) -> bool {
        false
    }
}

/// Run one command against an IPC backend (blocking).
fn execute(backend: CompositorBackend, command: CompositorCommand) -> Result<()> {
    match backend {
        CompositorBackend::Hyprland => hyprland::execute_command(command),
        CompositorBackend::Niri => niri::execute_command(command),
        CompositorBackend::Mango => mango::execute_command(command),
        CompositorBackend::Wayland | CompositorBackend::None => Ok(()),
    }
}

/// Detect which compositor backend is available.
fn detect_backend() -> CompositorBackend {
    detect_backend_from(
        hyprland::is_available(),
        niri::is_available(),
        mango::is_available(),
        wayland::is_available(),
    )
}

fn detect_backend_from(
    hyprland: bool,
    niri: bool,
    mango: bool,
    wayland: bool,
) -> CompositorBackend {
    if hyprland {
        CompositorBackend::Hyprland
    } else if niri {
        CompositorBackend::Niri
    } else if mango {
        CompositorBackend::Mango
    } else if wayland {
        CompositorBackend::Wayland
    } else {
        CompositorBackend::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServiceStatus;

    #[test]
    fn backend_detection_prefers_dedicated_ipc_then_wayland_then_none() {
        assert_eq!(
            detect_backend_from(true, true, true, true),
            CompositorBackend::Hyprland
        );
        assert_eq!(
            detect_backend_from(false, true, true, true),
            CompositorBackend::Niri
        );
        assert_eq!(
            detect_backend_from(false, false, true, true),
            CompositorBackend::Mango
        );
        assert_eq!(
            detect_backend_from(false, false, false, true),
            CompositorBackend::Wayland
        );
        assert_eq!(
            detect_backend_from(false, false, false, false),
            CompositorBackend::None
        );
    }

    #[test]
    fn unavailable_backend_is_inert_and_does_not_fail() {
        let sub = CompositorSubscriber::unavailable();
        assert_eq!(sub.backend(), CompositorBackend::None);
        assert_eq!(sub.status(), ServiceStatus::Unavailable);
        assert_eq!(sub.get(), CompositorState::default());
        sub.dispatch(CompositorCommand::FocusWorkspace(1));
        assert!(sub.refresh().is_ok());
    }
}
