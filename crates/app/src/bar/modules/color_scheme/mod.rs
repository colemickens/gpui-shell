//! Shows the desktop's light/dark preference; a click switches it.

use gpui::{AnyElement, Context, Window, prelude::*};
use services::{ColorScheme, ColorSchemeCommand};
use ui::{ButtonCommon, ButtonLike, ButtonStyle, Clickable, IconName};

use super::{BarCtx, BarWidget, BarWidgetDescriptor, BarWidgetMeta, boxed, style};
use crate::state::{AppState, watch};

pub const fn descriptor() -> BarWidgetDescriptor {
    BarWidgetDescriptor::new(
        BarWidgetMeta {
            name: "ColorScheme",
            aliases: &["DarkMode"],
            label: "Light/dark mode",
            description: "Shows and switches the light/dark preference applications follow.",
            icon: IconName::Moon,
        },
        |cx| boxed(cx, ColorSchemeWidget::new),
    )
}

pub struct ColorSchemeWidget {
    scheme: ColorScheme,
}

impl ColorSchemeWidget {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let service = AppState::color_scheme(cx).clone();
        watch(cx, service.subscribe(), |this, scheme, cx| {
            this.scheme = scheme;
            cx.notify();
        });
        Self {
            scheme: service.get(),
        }
    }

    fn render(&self, ctx: &BarCtx) -> AnyElement {
        let icon = if self.scheme.is_dark() {
            IconName::Moon
        } else {
            IconName::Sun
        };
        ButtonLike::new("color-scheme")
            .style(ButtonStyle::Transparent)
            .on_click(|_, _, cx| AppState::color_scheme(cx).dispatch(ColorSchemeCommand::Toggle))
            .child(style::icon(ctx, icon))
            .into_any_element()
    }
}

impl BarWidget for ColorSchemeWidget {
    fn is_interactive(&self) -> bool {
        true
    }

    fn render_vertical(
        &mut self,
        ctx: &BarCtx,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        self.render(ctx)
    }

    fn render_horizontal(
        &mut self,
        ctx: &BarCtx,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        self.render(ctx)
    }
}
