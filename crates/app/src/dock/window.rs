use gpui::{
    App, AsyncApp, Bounds, DisplayId, WindowBackgroundAppearance, WindowBounds, WindowKind,
    WindowOptions, layer_shell::*, point, prelude::*, px,
};

use futures::StreamExt;
use futures_signals::signal::SignalExt;

use crate::config::{ActiveConfig, ConfigSignals, State};
use crate::state::{AppState, record_window_display};

use super::{
    Dock, DockMonitors, dock_extent, dock_item_count, dock_thickness, monitor_name_for_display,
};

fn window_options(display_id: Option<DisplayId>, cx: &App) -> WindowOptions {
    let config = &cx.config().dock;
    let compositor_state = AppState::compositor(cx).get();
    let item_count = dock_item_count(
        &compositor_state.windows,
        AppState::applications(cx).all(),
        State::pinned(cx),
        monitor_name_for_display(display_id, &compositor_state, cx).as_deref(),
    );
    let window_size = dock_extent(
        config,
        item_count,
        crate::state::display_extent(display_id, cx),
    );

    // A stretched dock is anchored at both ends too, like the bar; a fitted
    // one at the end it is aligned to, the margin keeping it off that end.
    let (edge, start, end) = match config.position {
        crate::bar::config::BarPosition::Left => (Anchor::LEFT, Anchor::TOP, Anchor::BOTTOM),
        crate::bar::config::BarPosition::Right => (Anchor::RIGHT, Anchor::TOP, Anchor::BOTTOM),
        crate::bar::config::BarPosition::Top => (Anchor::TOP, Anchor::LEFT, Anchor::RIGHT),
        crate::bar::config::BarPosition::Bottom => (Anchor::BOTTOM, Anchor::LEFT, Anchor::RIGHT),
    };
    let anchor = if config.stretch {
        edge | start | end
    } else {
        match config.align {
            super::config::DockAlign::Start => edge | start,
            super::config::DockAlign::Center => edge,
            super::config::DockAlign::End => edge | end,
        }
    };
    let gap = px(config.edge_gap());

    WindowOptions {
        display_id,
        titlebar: None,
        window_bounds: Some(WindowBounds::Windowed(Bounds {
            origin: point(px(0.), px(0.)),
            size: window_size,
        })),
        app_id: Some("gpuishell-dock".to_string()),
        window_background: WindowBackgroundAppearance::Transparent,
        kind: WindowKind::LayerShell(LayerShellOptions {
            namespace: "dock".to_string(),
            layer: Layer::Top,
            anchor,
            // Compositors add the margin on the anchored edge to this zone,
            // so it is the thickness alone, as for the bar.
            exclusive_zone: config
                .reserve_space
                .then(|| dock_thickness(config, window_size)),
            margin: (gap > px(0.)).then_some((gap, gap, gap, gap)),
            keyboard_interactivity: KeyboardInteractivity::None,
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn open_with_config(display_id: Option<DisplayId>, cx: &mut AsyncApp) -> bool {
    let options = cx.update(|cx| window_options(display_id, cx));
    let window = cx.open_window(options, move |window, cx| {
        record_window_display(window.window_handle(), display_id, cx);
        cx.new(|cx| Dock::new(display_id, cx))
    });
    match window.await {
        Ok(_) => true,
        Err(err) => {
            tracing::warn!("Failed to open dock window: {err}");
            false
        }
    }
}

async fn open_all(cx: &mut AsyncApp) -> usize {
    let mut opened = 0;
    let (monitors, displays) = cx.update(|cx| (cx.config().dock.monitors, cx.displays()));

    match monitors {
        DockMonitors::PrimaryOnly => {
            let primary = cx.update(|cx| cx.primary_display().map(|display| display.id()));
            if open_with_config(primary, cx).await {
                opened += 1;
            }
        }
        DockMonitors::All if displays.is_empty() => {
            if open_with_config(None, cx).await {
                opened += 1;
            }
        }
        DockMonitors::All => {
            for display in displays {
                if open_with_config(Some(display.id()), cx).await {
                    opened += 1;
                }
            }
        }
    }

    opened
}

async fn reload(cx: &mut AsyncApp) {
    let _reopening = crate::bar::REOPENING.lock().await;
    reopen(cx).await;
}

/// Reopen the dock windows, with [`crate::bar::REOPENING`] already held.
pub async fn reopen(cx: &mut AsyncApp) {
    let old_windows: Vec<_> = cx.update(|cx| {
        cx.windows()
            .into_iter()
            .filter(|handle| handle.downcast::<Dock>().is_some())
            .collect()
    });

    if open_all(cx).await == 0 {
        tracing::warn!("Dock reload skipped closing old windows because no new dock window opened");
        return;
    }

    for handle in old_windows {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
    }
}

pub fn init(cx: &mut App) {
    // Only the layer-shell anchor, margins, exclusive zone and the monitor
    // set need new windows; size, pins and the rest are applied by
    // `Dock::render`. The zone is the dock's thickness, so while it is
    // reserved the keys that thickness derives from reopen it too.
    let layout = ConfigSignals::global(cx)
        .dock
        .signal_ref(|dock| {
            let thickness = dock
                .reserve_space
                .then(|| (dock.icon_size.to_bits(), dock.hover_effect));
            (
                dock.position,
                dock.monitors,
                dock.style,
                dock.stretch,
                dock.align,
                dock.reserve_space,
                thickness,
            )
        })
        .dedupe()
        .to_stream();

    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(std::time::Duration::from_millis(100))
            .await;

        let mut layout = layout.skip(1);
        tracing::info!("Dock opened");
        // The bar may have opened the dock already, to put it after itself.
        reload(cx).await;
        while layout.next().await.is_some() {
            tracing::info!("Dock layout changed; reopening dock windows");
            reload(cx).await;
        }
    })
    .detach();
}
