//! Lightweight borderless hover tooltip view styled from `ThemePalette` and `UiScale`.

use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::{AnyView, App, Context, FontWeight, Render, SharedString, Window, div, px};

use crate::{KeycapTone, ThemePalette, keycap_pill, spx, ui_font_family};

/// Hover dwell delay before compact toolbar tooltips appear.
pub const COMPACT_TOOLTIP_SHOW_DELAY: Duration = Duration::from_millis(280);

/// Compact floating tooltip label with an optional keyboard shortcut keycap pill.
pub struct CompactTooltipView {
    label: SharedString,
    shortcut: Option<SharedString>,
    ui_scale: f32,
    palette: ThemePalette,
}

impl Render for CompactTooltipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<'_, Self>) -> impl IntoElement {
        let s = self.ui_scale;
        div()
            // Offset downward below the OS pointer arrow so the cursor never obscures the text.
            .pt(px(spx(s, 14.0)))
            .pl(px(spx(s, 4.0)))
            .child(
                div()
                    .debug_selector(|| "compact-tooltip-popup".to_owned())
                    .px(px(spx(s, 8.5)))
                    .py(px(spx(s, 4.5)))
                    .rounded(px(spx(s, 7.0)))
                    .bg(self.palette.bg_elevated)
                    .shadow(self.palette.popover_shadows())
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 6.0)))
                    .child(
                        div()
                            .font_family(ui_font_family())
                            .text_size(px(spx(s, 10.5)))
                            .line_height(px(spx(s, 14.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(self.palette.text_primary)
                            .whitespace_nowrap()
                            .child(self.label.clone()),
                    )
                    .when_some(self.shortcut.clone(), |el, sc| {
                        el.child(keycap_pill(
                            sc.as_ref(),
                            KeycapTone::Default,
                            9.0,
                            s,
                            &self.palette,
                        ))
                    }),
            )
    }
}

/// Builds a lightweight GPUI tooltip view matching ClipboardX's tonal Bento theme.
pub fn build_compact_tooltip(
    label: impl Into<SharedString>,
    shortcut: Option<SharedString>,
    ui_scale: f32,
    palette: ThemePalette,
    cx: &mut App,
) -> AnyView {
    let label = label.into();
    cx.new(move |_| CompactTooltipView {
        label,
        shortcut,
        ui_scale,
        palette,
    })
    .into()
}
