//! Native desktop screen magnifier color picker overlay (`9x9` live pixel grid, `1px` arrow-key
//! precision nudging, negative multi-monitor coordinate display, and one-step `#RRGGBB` ingestion).

use cbx_model::{
    ClipboardPayload, DEFAULT_COLOR_PICKER_GRID_RADIUS, FilterTab, RgbColor, ScreenPixelGrid,
};
use cbx_ui_primitives::{
    AppIcon, ThemePalette, app_icon, is_blind_dragging, mono_font_family,
    reset_blind_drag_click_guard, settings_close_button, spx, was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, MouseButton, SharedString, Window, div, px, rgb,
};

use crate::platform_bridge::ui_weight_bold;

use super::HistoryPanel;
use super::topbar_tooltips::{
    TopbarIconButton, TopbarTooltipContext, attach_topbar_tooltip, resolve_topbar_tooltip_spec,
};

/// Transient state for the active screen magnifier color picker modal.
pub(crate) struct ColorPickerOverlayState {
    pub(super) grid: ScreenPixelGrid,
    live_sampling: bool,
}

fn rgb_to_hsla(c: RgbColor) -> Hsla {
    let hex = (u32::from(c.r) << 16) | (u32::from(c.g) << 8) | u32::from(c.b);
    rgb(hex).into()
}

fn reticle_contrast_color(c: RgbColor) -> Hsla {
    if c.luma_u8() > 145 {
        rgb(0x0F172A).into()
    } else {
        rgb(0xFFFFFF).into()
    }
}

/// Shifts a static pixel grid by `(dx, dy)` clamping out-of-range neighbors to the nearest edge,
/// allowing deterministic `1px` arrow-key nudging when running inside headless test sandboxes.
pub(crate) fn shift_static_pixel_grid(grid: &ScreenPixelGrid, dx: i32, dy: i32) -> ScreenPixelGrid {
    let r = grid.radius as i32;
    let mut next_pixels = Vec::with_capacity(grid.pixels.len());
    for row_dy in -r..=r {
        for col_dx in -r..=r {
            let src_dx = (col_dx + dx).clamp(-r, r);
            let src_dy = (row_dy + dy).clamp(-r, r);
            let color = grid
                .pixel_at(src_dx, src_dy)
                .or_else(|| grid.center_color())
                .unwrap_or_default();
            next_pixels.push(color);
        }
    }
    ScreenPixelGrid::new(
        grid.center_x.saturating_add(dx),
        grid.center_y.saturating_add(dy),
        grid.radius,
        next_pixels,
    )
    .unwrap_or_else(|| grid.clone())
}

impl HistoryPanel {
    pub(super) fn is_color_picker_open(&self) -> bool {
        self.color_picker.is_some()
    }

    pub(crate) fn notify_color_picker_unavailable(&mut self, cx: &mut Context<'_, Self>) {
        self.show_toast(crate::t!("color_picker.unavailable_toast").to_string(), cx);
    }

    pub(crate) fn ingest_picked_screen_color(
        &mut self,
        color: RgbColor,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.commit_picked_screen_color(color, window, cx);
    }

    pub(super) fn refresh_color_picker_at_cursor(&mut self, cx: &mut Context<'_, Self>) {
        let radius = self
            .color_picker
            .as_ref()
            .map_or(DEFAULT_COLOR_PICKER_GRID_RADIUS, |s| s.grid.radius);
        if let Some(sampled) = self.runtime.platform.sample_cursor_pixel_grid(radius)
            && let Some(st) = self.color_picker.as_mut()
        {
            st.grid = sampled;
            cx.notify();
        }
    }

    /// Nudges the active sampling reticle by `(dx, dy)` physical pixels for single-pixel alignment.
    pub(super) fn nudge_color_picker(&mut self, dx: i32, dy: i32, cx: &mut Context<'_, Self>) {
        let Some((cur_grid, live)) = self
            .color_picker
            .as_ref()
            .map(|s| (s.grid.clone(), s.live_sampling))
        else {
            return;
        };
        let next_x = cur_grid.center_x.saturating_add(dx);
        let next_y = cur_grid.center_y.saturating_add(dy);
        let next_grid = if live
            && let Some(sampled) =
                self.runtime
                    .platform
                    .sample_screen_pixel_grid(next_x, next_y, cur_grid.radius)
        {
            sampled
        } else {
            shift_static_pixel_grid(&cur_grid, dx, dy)
        };

        if let Some(st) = self.color_picker.as_mut() {
            st.grid = next_grid;
            cx.notify();
        }
    }

    pub(super) fn close_color_picker(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.color_picker.take().is_some() {
            self.focus_for_trigger(
                cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
                window,
                cx,
            );
            cx.notify();
        }
    }

    pub(super) fn commit_active_color_picker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(color) = self
            .color_picker
            .as_ref()
            .and_then(|s| s.grid.center_color())
        else {
            return;
        };
        self.commit_picked_screen_color(color, window, cx);
    }

    /// Copies the picked `#RRGGBB` value to the system clipboard, persists it into history,
    /// closes the magnifier overlay, selects the new color entry, and displays a toast.
    pub(super) fn commit_picked_screen_color(
        &mut self,
        color: RgbColor,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.color_picker = None;
        let hex = color.to_hex_uppercase();
        let _ = self
            .runtime
            .write_clipboard_with_copy_cue(&ClipboardPayload::Text { plain: hex.clone() });
        let created_id = self
            .runtime
            .engine
            .create_text_item(hex.clone(), String::new(), self.active_group)
            .ok();

        if self.active_tab != FilterTab::All && self.active_tab != FilterTab::Color {
            self.active_tab = FilterTab::All;
            self.retarget_tab_spring(FilterTab::All);
        }
        self.item_cache.clear();
        self.focus_for_trigger(
            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
            window,
            cx,
        );
        self.refresh_items_with_scroll(cx, true);
        if let Some(id) = created_id {
            self.select_clip_by_id(id, cx);
        }
        self.show_toast(
            crate::t!("color_picker.picked_toast", hex = hex).to_string(),
            cx,
        );
    }

    /// Renders the capability-gated screen color picker button inside the main panel top toolbar.
    pub(super) fn render_topbar_color_picker_btn(
        &self,
        box_sz: f32,
        _slim_visual: bool,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        if !self.runtime.platform.supports_screen_color_picker() {
            return None;
        }
        let active = self.color_picker.is_some();
        let (bg, fg) = if active {
            (palette.accent_blue_soft, palette.accent_blue)
        } else {
            (palette.bg_recessed, palette.text_secondary)
        };
        let ic_sz = spx(ui_scale, 13.0);

        Some(
            attach_topbar_tooltip(
                div()
                    .id("topbar-color-picker-btn")
                    .debug_selector(|| "topbar-color-picker-btn".to_owned())
                    .cursor_pointer()
                    .size(px(box_sz))
                    .flex_shrink_0()
                    .rounded(px(spx(ui_scale, 7.0)))
                    .bg(bg)
                    .hover(|s| {
                        if active {
                            s.opacity(0.90)
                        } else {
                            s.bg(palette.bg_control_secondary)
                        }
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(MouseButton::Left, |_, _, _| {
                        reset_blind_drag_click_guard();
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !was_blind_drag_consumed() {
                            this.group_popover_open = false;
                            this.confirm_clear_open = false;
                            this.context_menu = None;
                            (this.on_request)(super::PanelRequest::StartScreenColorPick);
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .relative()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(app_icon(AppIcon::Palette, ic_sz, fg))
                            .child(
                                div()
                                    .absolute()
                                    .top(px(spx(ui_scale, -1.5)))
                                    .right(px(spx(ui_scale, -2.0)))
                                    .size(px(spx(ui_scale, 4.5)))
                                    .rounded(px(999.0))
                                    .bg(palette.accent_blue),
                            ),
                    ),
                resolve_topbar_tooltip_spec(
                    TopbarIconButton::ScreenColorPicker,
                    TopbarTooltipContext::default(),
                ),
                ui_scale,
                palette,
            )
            .into_any_element(),
        )
    }

    /// Renders the borderless Bento screen magnifier floating modal (`9x9` clickable grid + live swatch).
    pub(super) fn render_color_picker_modal(
        &self,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let state = self.color_picker.as_ref()?;
        let grid = &state.grid;
        let center_color = grid.center_color().unwrap_or_default();
        let center_hsla = rgb_to_hsla(center_color);
        let center_contrast = reticle_contrast_color(center_color);
        let hex_str = center_color.to_hex_uppercase();
        let rgb_str = center_color.to_rgb_css();
        let coords_str = crate::t!(
            "color_picker.coords_label",
            x = grid.center_x,
            y = grid.center_y
        )
        .to_string();

        let radius_i = grid.radius as i32;
        let cell_px = spx(ui_scale, 17.0);
        let cell_gap = spx(ui_scale, 1.5);

        let mut grid_rows = div()
            .id("color-picker-pixel-grid")
            .debug_selector(|| "color-picker-pixel-grid".to_owned())
            .rounded(px(spx(ui_scale, 10.0)))
            .bg(palette.bg_recessed)
            .p(px(spx(ui_scale, 8.0)))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(cell_gap));

        for (row_idx, dy) in (-radius_i..=radius_i).enumerate() {
            let mut row_el = div().flex().items_center().gap(px(cell_gap));
            for (col_idx, dx) in (-radius_i..=radius_i).enumerate() {
                let cell_color = grid.pixel_at(dx, dy).unwrap_or(center_color);
                let is_center = dx == 0 && dy == 0;
                let cell_id = format!("color-grid-cell-{row_idx}_{col_idx}");
                let cell_sel = cell_id.clone();
                let reticle_fg = reticle_contrast_color(cell_color);

                row_el = row_el.child(
                    div()
                        .id(SharedString::from(cell_id))
                        .debug_selector(move || cell_sel.clone())
                        .cursor_pointer()
                        .size(px(cell_px))
                        .rounded(px(spx(ui_scale, 2.5)))
                        .bg(rgb_to_hsla(cell_color))
                        .hover(|s| s.opacity(0.86))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            reset_blind_drag_click_guard();
                            cx.stop_propagation();
                        })
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(move |this, _, win, cx| {
                                cx.stop_propagation();
                                if !is_blind_dragging() && !was_blind_drag_consumed() {
                                    this.commit_picked_screen_color(cell_color, win, cx);
                                }
                            }),
                        )
                        .when(is_center, |el| {
                            el.child(
                                div()
                                    .size(px(spx(ui_scale, 7.0)))
                                    .rounded(px(999.0))
                                    .bg(reticle_fg)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        div()
                                            .size(px(spx(ui_scale, 3.5)))
                                            .rounded(px(999.0))
                                            .bg(rgb_to_hsla(cell_color)),
                                    ),
                            )
                        }),
                );
            }
            grid_rows = grid_rows.child(row_el);
        }

        let info_panel = div()
            .flex_1()
            .min_w_0()
            .rounded(px(spx(ui_scale, 10.0)))
            .bg(palette.bg_surface)
            .p(px(spx(ui_scale, 10.0)))
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(spx(ui_scale, 7.0)))
            .child(
                div()
                    .w_full()
                    .h(px(spx(ui_scale, 46.0)))
                    .rounded(px(spx(ui_scale, 8.0)))
                    .bg(center_hsla)
                    .px(px(spx(ui_scale, 10.0)))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(px(spx(ui_scale, 13.0)))
                            .line_height(px(spx(ui_scale, 17.0)))
                            .font_weight(FontWeight::BOLD)
                            .text_color(center_contrast)
                            .child(hex_str.clone()),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(spx(ui_scale, 3.5)))
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(px(spx(ui_scale, 10.5)))
                            .line_height(px(spx(ui_scale, 14.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_primary)
                            .truncate()
                            .child(rgb_str),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(px(spx(ui_scale, 10.0)))
                            .line_height(px(spx(ui_scale, 13.5)))
                            .text_color(palette.text_muted)
                            .truncate()
                            .child(coords_str),
                    ),
            )
            .child(
                div()
                    .id("color-picker-refresh-btn")
                    .debug_selector(|| "color-picker-refresh-btn".to_owned())
                    .cursor_pointer()
                    .w_full()
                    .h(px(spx(ui_scale, 25.0)))
                    .rounded(px(spx(ui_scale, 7.0)))
                    .bg(palette.bg_subcard)
                    .hover(|s| s.bg(palette.bg_hover))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(spx(ui_scale, 9.5)))
                    .line_height(px(spx(ui_scale, 13.0)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.text_secondary)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !was_blind_drag_consumed() {
                            this.refresh_color_picker_at_cursor(cx);
                        }
                    }))
                    .child(crate::t!("color_picker.refresh_btn").to_string()),
            );

        let card = div()
            .id("screen-color-picker-modal")
            .debug_selector(|| "screen-color-picker-modal".to_owned())
            .occlude()
            .w(px(spx(ui_scale, 386.0)))
            .max_w_full()
            .rounded(px(spx(ui_scale, 14.0)))
            .bg(palette.bg_window)
            .shadow(palette.modal_menu_shadows())
            .py(px(spx(ui_scale, 14.0)))
            .px(px(spx(ui_scale, 16.0)))
            .flex()
            .flex_col()
            .gap(px(spx(ui_scale, 10.0)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spx(ui_scale, 8.0)))
                    .child(
                        div()
                            .text_size(px(spx(ui_scale, 13.0)))
                            .line_height(px(spx(ui_scale, 18.0)))
                            .font_weight(ui_weight_bold())
                            .text_color(palette.text_primary)
                            .child(crate::t!("color_picker.title").to_string()),
                    )
                    .child(settings_close_button(
                        "color-picker-close-btn",
                        ui_scale,
                        false,
                        palette,
                        cx.listener(|this, _, win, cx| {
                            this.close_color_picker(win, cx);
                        }),
                    )),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_stretch()
                    .gap(px(spx(ui_scale, 10.0)))
                    .child(grid_rows)
                    .child(info_panel),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(spx(ui_scale, 9.5)))
                    .line_height(px(spx(ui_scale, 13.5)))
                    .text_color(palette.text_muted)
                    .child(crate::t!("color_picker.hint").to_string()),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(spx(ui_scale, 7.0)))
                    .child(
                        div()
                            .id("color-picker-cancel-btn")
                            .debug_selector(|| "color-picker-cancel-btn".to_owned())
                            .cursor_pointer()
                            .h(px(spx(ui_scale, 27.0)))
                            .px(px(spx(ui_scale, 12.0)))
                            .rounded(px(spx(ui_scale, 8.0)))
                            .bg(palette.bg_surface)
                            .hover(|s| s.bg(palette.bg_hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(spx(ui_scale, 10.5)))
                            .line_height(px(spx(ui_scale, 14.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_secondary)
                            .on_click(cx.listener(|this, _, win, cx| {
                                if !was_blind_drag_consumed() {
                                    this.close_color_picker(win, cx);
                                }
                            }))
                            .child(crate::t!("color_picker.cancel_btn").to_string()),
                    )
                    .child(
                        div()
                            .id("color-picker-commit-btn")
                            .debug_selector(|| "color-picker-commit-btn".to_owned())
                            .cursor_pointer()
                            .h(px(spx(ui_scale, 27.0)))
                            .px(px(spx(ui_scale, 13.0)))
                            .rounded(px(spx(ui_scale, 8.0)))
                            .bg(palette.accent_blue)
                            .hover(|s| s.opacity(0.92))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(spx(ui_scale, 10.5)))
                            .line_height(px(spx(ui_scale, 14.0)))
                            .font_weight(ui_weight_bold())
                            .text_color(palette.accent_on_primary)
                            .on_click(cx.listener(|this, _, win, cx| {
                                if !was_blind_drag_consumed() {
                                    this.commit_active_color_picker(win, cx);
                                }
                            }))
                            .child(crate::t!("color_picker.sample_btn").to_string()),
                    ),
            );

        Some(
            div()
                .id("screen-color-picker-backdrop")
                .occlude()
                .absolute()
                .inset_0()
                .px(px(spx(ui_scale, 12.0)))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, win, cx| {
                        this.close_color_picker(win, cx);
                    }),
                )
                .child(card)
                .into_any_element(),
        )
    }

    #[cfg(test)]
    pub(crate) fn test_inject_color_picker_grid(
        &mut self,
        grid: ScreenPixelGrid,
        cx: &mut Context<'_, Self>,
    ) {
        self.color_picker = Some(ColorPickerOverlayState {
            grid,
            live_sampling: false,
        });
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn test_color_picker_center(&self) -> Option<(i32, i32, RgbColor)> {
        let st = self.color_picker.as_ref()?;
        Some((st.grid.center_x, st.grid.center_y, st.grid.center_color()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_grid_shift_moves_neighbor_pixel_into_center_reticle() {
        let mut pixels = vec![RgbColor::new(16, 24, 32); 81];
        // Center is `(row = 4, col = 4)` => index `40`; `(dx = 1, dy = -1)` is `(row = 3, col = 5)` => index `32`.
        pixels[40] = RgbColor::new(10, 20, 30);
        pixels[32] = RgbColor::new(0x10, 0xB9, 0x81);
        let Some(grid) = ScreenPixelGrid::new(-640, -120, 4, pixels) else {
            return;
        };
        let shifted = shift_static_pixel_grid(&grid, 1, -1);
        assert_eq!(shifted.center_x, -639);
        assert_eq!(shifted.center_y, -121);
        assert_eq!(
            shifted.center_color(),
            Some(RgbColor::new(0x10, 0xB9, 0x81))
        );
    }
}
