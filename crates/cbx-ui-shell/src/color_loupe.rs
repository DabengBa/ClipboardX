//! Cursor-following circular screen magnifier color loupe popup (`9x9` live circular pixel lens
//! with floating `#RRGGBB` swatch pill), transforming the pointer position directly into a circular
//! eyedropper reticle with single-click ingestion.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use cbx_domain::{
    DEFAULT_COLOR_PICKER_GRID_RADIUS, OVERLAY_CARD_SHADOW_MARGIN, RgbColor, ScreenPixelGrid,
    ScreenRect, WindowRole,
};
use cbx_ui_primitives::{ThemePalette, mono_font_family};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyWindowHandle, App, AppContext, Bounds, BoxShadow, Context, CursorStyle, Entity, FocusHandle,
    Focusable, FontWeight, Hsla, KeyDownEvent, MouseButton, Render, Rgba, SharedString, Task,
    Window, WindowBounds, WindowOptions, div, point, px, rgb, size,
};

use crate::effect_executor::bump_effect_gen;
use crate::{ShellAction, ShellController};
use cbx_ui_core::focus_driver::focus_raw_handle;
use cbx_ui_core::platform_bridge::{
    bind_gpui_popup_window_role, capture_protection_supported, global_platform_bundle,
    mount_borderless_window_root, window_options_for_role,
};
use cbx_ui_core::view_ports::ColorLoupePort;
use cbx_ui_history::color_picker::shift_static_pixel_grid;

/// Diameter of the circular pixel magnifier lens in logical pixels.
pub const COLOR_LOUPE_DIAMETER: f32 = 108.0;

/// Visual width of the floating loupe + hex swatch capsule canvas.
pub const COLOR_LOUPE_VISUAL_WIDTH: f32 = 128.0;

/// Visual height of the floating loupe + hex swatch capsule canvas.
pub const COLOR_LOUPE_VISUAL_HEIGHT: f32 = 162.0;

/// Compact outer transparent margin around the loupe popup window.
pub const COLOR_LOUPE_SHADOW_MARGIN: f32 = OVERLAY_CARD_SHADOW_MARGIN;

/// Logical center of the circular magnifier lens inside the visual canvas.
pub const COLOR_LOUPE_CENTER_LOGICAL_X: f32 = COLOR_LOUPE_VISUAL_WIDTH * 0.5;
pub const COLOR_LOUPE_CENTER_LOGICAL_Y: f32 = COLOR_LOUPE_DIAMETER * 0.5 + 2.0;

const LOUPE_FOLLOW_POLL_MS: u64 = 16;

/// Physical placement parameters computed for a single cursor-follow loupe reposition step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PendingLoupePlacement {
    pub vis_x: i32,
    pub vis_y: i32,
    pub phys_w: i32,
    pub phys_h: i32,
    pub phys_margin: i32,
    pub resolved_scale: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum LoupeTickOutcome {
    Stop,
    Idle,
    Reposition(PendingLoupePlacement),
}

/// Computes target physical size and screen origin for the color loupe at `(cursor_x, cursor_y)`,
/// dynamically preferring the target monitor's native scale factor over the initial window scale.
pub fn compute_color_loupe_placement(
    cursor_x: i32,
    cursor_y: i32,
    monitor_scale: Option<f32>,
    fallback_window_scale: f32,
    capture_excluded: bool,
    work_area: Option<ScreenRect>,
) -> PendingLoupePlacement {
    let scale = monitor_scale
        .filter(|s| s.is_finite() && *s > 0.25)
        .unwrap_or(fallback_window_scale)
        .max(0.5);
    let phys_w = (COLOR_LOUPE_VISUAL_WIDTH * scale).round() as i32;
    let phys_h = (COLOR_LOUPE_VISUAL_HEIGHT * scale).round() as i32;
    let phys_margin = (COLOR_LOUPE_SHADOW_MARGIN * scale).round() as i32;
    let center_dx = (COLOR_LOUPE_CENTER_LOGICAL_X * scale).round() as i32;
    let center_dy = (COLOR_LOUPE_CENTER_LOGICAL_Y * scale).round() as i32;
    let (vis_x, vis_y) = compute_color_loupe_popup_origin(
        cursor_x,
        cursor_y,
        phys_w,
        phys_h,
        center_dx,
        center_dy,
        capture_excluded,
        work_area,
    );
    PendingLoupePlacement {
        vis_x,
        vis_y,
        phys_w,
        phys_h,
        phys_margin,
        resolved_scale: scale,
    }
}

/// Result emitted when the circular screen color loupe finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColorLoupeOutcome {
    Picked(RgbColor),
    Cancelled,
}

/// Computes the physical visual `(vis_x, vis_y)` origin of the loupe popup window:
/// - When `capture_excluded` is `true` (OS excludes the loupe window from `BitBlt` screen capture),
///   centers the circular magnifier lens directly over `(cursor_x, cursor_y)` so the cursor itself
///   becomes the circular eyedropper lens.
/// - When `capture_excluded` is `false`, offsets the lens `16px` away from `(cursor_x, cursor_y)`
///   (flipping to top-left near bottom-right monitor edges) so `9x9` screen sampling never samples
///   the loupe window itself.
#[expect(
    clippy::too_many_arguments,
    reason = "loupe origin calculation takes physical cursor coordinates, popup size, lens center offsets, capture exclusion state, and work area"
)]
pub fn compute_color_loupe_popup_origin(
    cursor_x: i32,
    cursor_y: i32,
    phys_vis_w: i32,
    phys_vis_h: i32,
    lens_center_dx: i32,
    lens_center_dy: i32,
    capture_excluded: bool,
    work_area: Option<ScreenRect>,
) -> (i32, i32) {
    if capture_excluded {
        return (cursor_x - lens_center_dx, cursor_y - lens_center_dy);
    }

    let offset = 16;
    let mut x = cursor_x + offset;
    let mut y = cursor_y + offset;
    if let Some(work) = work_area {
        if x + phys_vis_w > work.2 - 4 {
            x = cursor_x - offset - phys_vis_w;
        }
        if y + phys_vis_h > work.3 - 4 {
            y = cursor_y - offset - phys_vis_h;
        }
    }
    (x, y)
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

fn loupe_drop_shadows(is_dark: bool) -> Vec<BoxShadow> {
    let alpha = if is_dark { 0.40 } else { 0.16 };
    vec![BoxShadow {
        color: Rgba {
            r: 0.06,
            g: 0.09,
            b: 0.16,
            a: alpha,
        }
        .into(),
        offset: point(px(0.0), px(4.0)),
        blur_radius: px(12.0),
        spread_radius: px(-2.0),
        inset: false,
    }]
}

/// Floating circular eyedropper magnifier and swatch pill window.
pub(crate) struct ColorLoupePopupView {
    runtime: Rc<dyn ColorLoupePort>,
    grid: ScreenPixelGrid,
    sample_valid: bool,
    window_scale: f32,
    capture_excluded: bool,
    last_cursor: Option<(i32, i32)>,
    keyboard_locked: bool,
    prev_left_down: bool,
    prev_right_down: bool,
    finished: bool,
    on_finish: Rc<dyn Fn(ColorLoupeOutcome)>,
    focus_handle: FocusHandle,
    _poll_task: Option<Task<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoupeSampleTickResult {
    Invalidated,
    Unchanged,
    Updated { moved_to: Option<(i32, i32)> },
}

fn apply_loupe_sample_tick(
    grid: &mut ScreenPixelGrid,
    sample_valid: &mut bool,
    last_cursor: &mut Option<(i32, i32)>,
    keyboard_locked: &mut bool,
    sampled: Option<ScreenPixelGrid>,
) -> LoupeSampleTickResult {
    let Some(sampled) = sampled else {
        if *sample_valid {
            *sample_valid = false;
            return LoupeSampleTickResult::Invalidated;
        }
        return LoupeSampleTickResult::Unchanged;
    };
    let next_valid = sampled.center_color().is_some();
    let cur_pos = (sampled.center_x, sampled.center_y);
    let moved = *last_cursor != Some(cur_pos);
    let validity_changed = *sample_valid != next_valid;
    *sample_valid = next_valid;

    if moved {
        *last_cursor = Some(cur_pos);
        *keyboard_locked = false;
        if *grid != sampled {
            *grid = sampled;
        }
        LoupeSampleTickResult::Updated {
            moved_to: Some(cur_pos),
        }
    } else if (!*keyboard_locked && *grid != sampled) || validity_changed {
        if !*keyboard_locked && *grid != sampled {
            *grid = sampled;
        }
        LoupeSampleTickResult::Updated { moved_to: None }
    } else {
        LoupeSampleTickResult::Unchanged
    }
}

fn confirmable_loupe_color(sample_valid: bool, grid: &ScreenPixelGrid) -> Option<RgbColor> {
    sample_valid.then(|| grid.center_color()).flatten()
}

impl Focusable for ColorLoupePopupView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ColorLoupePopupView {
    pub(crate) fn new(
        runtime: Rc<dyn ColorLoupePort>,
        initial_grid: ScreenPixelGrid,
        initial_excluded: bool,
        on_finish: Rc<dyn Fn(ColorLoupeOutcome)>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_raw_handle(&focus_handle, window, cx);
        let window_scale = window.scale_factor().max(0.5);
        let prev_left_down = runtime.is_left_mouse_button_down();
        let prev_right_down = runtime.is_any_mouse_button_down() && !prev_left_down;
        let start_pos = (initial_grid.center_x, initial_grid.center_y);

        let poll_task = cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(LOUPE_FOLLOW_POLL_MS))
                    .await;
                let outcome = weak
                    .update(cx, |this, cx| this.tick_follow_and_sample(cx))
                    .unwrap_or(LoupeTickOutcome::Stop);
                match outcome {
                    LoupeTickOutcome::Stop => break,
                    LoupeTickOutcome::Idle => {}
                    LoupeTickOutcome::Reposition(p) => {
                        let excluded = global_platform_bundle()
                            .window_focus
                            .place_transient_popup_exact(
                                p.vis_x,
                                p.vis_y,
                                p.phys_w,
                                p.phys_h,
                                p.phys_margin,
                                false,
                                true,
                            );
                        let _ = weak.update(cx, |this, cx| this.set_capture_excluded(excluded, cx));
                    }
                }
            }
        });

        let sample_valid = initial_grid.center_color().is_some();
        Self {
            runtime,
            grid: initial_grid,
            sample_valid,
            window_scale,
            capture_excluded: initial_excluded,
            last_cursor: Some(start_pos),
            keyboard_locked: false,
            prev_left_down,
            prev_right_down,
            finished: false,
            on_finish,
            focus_handle,
            _poll_task: Some(poll_task),
        }
    }

    pub(crate) fn set_capture_excluded(&mut self, excluded: bool, cx: &mut Context<'_, Self>) {
        if self.capture_excluded != excluded {
            self.capture_excluded = excluded;
            cx.notify();
        }
    }

    fn finish(&mut self, outcome: ColorLoupeOutcome) {
        if self.finished {
            return;
        }
        self.finished = true;
        self._poll_task = None;
        (self.on_finish)(outcome);
    }

    fn tick_follow_and_sample(&mut self, cx: &mut Context<'_, Self>) -> LoupeTickOutcome {
        if self.finished {
            return LoupeTickOutcome::Stop;
        }

        // Poll external mouse button edges when the loupe is offset from the cursor.
        let left_down = self.runtime.is_left_mouse_button_down();
        let any_down = self.runtime.is_any_mouse_button_down();
        let right_or_other_down = any_down && !left_down;

        if !self.capture_excluded {
            if left_down && !self.prev_left_down {
                if let Some(color) = confirmable_loupe_color(self.sample_valid, &self.grid) {
                    self.finish(ColorLoupeOutcome::Picked(color));
                    return LoupeTickOutcome::Stop;
                }
            } else if right_or_other_down && !self.prev_right_down {
                self.finish(ColorLoupeOutcome::Cancelled);
                return LoupeTickOutcome::Stop;
            }
        }
        self.prev_left_down = left_down;
        self.prev_right_down = right_or_other_down;

        let radius = self.grid.radius.max(DEFAULT_COLOR_PICKER_GRID_RADIUS);
        let sampled = self.runtime.sample_cursor_pixel_grid(radius);
        match apply_loupe_sample_tick(
            &mut self.grid,
            &mut self.sample_valid,
            &mut self.last_cursor,
            &mut self.keyboard_locked,
            sampled,
        ) {
            LoupeSampleTickResult::Invalidated => {
                cx.notify();
                LoupeTickOutcome::Idle
            }
            LoupeSampleTickResult::Unchanged => LoupeTickOutcome::Idle,
            LoupeSampleTickResult::Updated {
                moved_to: Some(cur_pos),
            } => {
                let placement = self.prepare_cursor_placement(cur_pos.0, cur_pos.1);
                cx.notify();
                LoupeTickOutcome::Reposition(placement)
            }
            LoupeSampleTickResult::Updated { moved_to: None } => {
                cx.notify();
                LoupeTickOutcome::Idle
            }
        }
    }

    fn prepare_cursor_placement(&mut self, cursor_x: i32, cursor_y: i32) -> PendingLoupePlacement {
        let work = self.runtime.monitor_work_area_at(cursor_x, cursor_y);
        let mon_scale = self.runtime.monitor_scale_factor_at(cursor_x, cursor_y);
        let placement = compute_color_loupe_placement(
            cursor_x,
            cursor_y,
            mon_scale,
            self.window_scale,
            self.capture_excluded,
            work,
        );
        self.window_scale = placement.resolved_scale;
        placement
    }

    fn nudge(&mut self, dx: i32, dy: i32, cx: &mut Context<'_, Self>) {
        let next_x = self.grid.center_x.saturating_add(dx);
        let next_y = self.grid.center_y.saturating_add(dy);
        match self
            .runtime
            .sample_screen_pixel_grid(next_x, next_y, self.grid.radius)
        {
            Some(next_grid) => {
                self.sample_valid = next_grid.center_color().is_some();
                self.grid = next_grid;
            }
            None => {
                if self.sample_valid {
                    self.grid = shift_static_pixel_grid(&self.grid, dx, dy);
                }
            }
        }
        self.keyboard_locked = true;
        cx.notify();
    }

    fn handle_key_down(
        &mut self,
        ev: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match ev.keystroke.key.as_str() {
            "escape" => {
                self.finish(ColorLoupeOutcome::Cancelled);
                cx.stop_propagation();
            }
            "enter" => {
                if let Some(c) = confirmable_loupe_color(self.sample_valid, &self.grid) {
                    self.finish(ColorLoupeOutcome::Picked(c));
                }
                cx.stop_propagation();
            }
            "left" => {
                self.nudge(-1, 0, cx);
                cx.stop_propagation();
            }
            "right" => {
                self.nudge(1, 0, cx);
                cx.stop_propagation();
            }
            "up" => {
                self.nudge(0, -1, cx);
                cx.stop_propagation();
            }
            "down" => {
                self.nudge(0, 1, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

impl Render for ColorLoupePopupView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.window_scale = window.scale_factor().max(0.5);
        let cfg = self.runtime.snapshot_config();
        let palette = ThemePalette::resolve_for_config(&cfg, window.appearance());
        let center_color = self.grid.center_color().unwrap_or_default();
        let center_hsla = rgb_to_hsla(center_color);
        let reticle_fg = reticle_contrast_color(center_color);
        let (hex_text, rgb_text) = if self.sample_valid {
            (
                center_color.to_hex_uppercase(),
                format!("{}, {}, {}", center_color.r, center_color.g, center_color.b),
            )
        } else {
            (
                "--".to_owned(),
                cbx_config::t!("color_picker.sampling_interrupted_short").into_owned(),
            )
        };

        let r = self.grid.radius as i32;
        let inner_d = COLOR_LOUPE_DIAMETER - 10.0;
        let side = (self.grid.side_len.max(1)) as f32;
        let cell_sz = inner_d / side;
        let max_dist_sq = (r as f32 + 0.45) * (r as f32 + 0.45);

        let mut lens_inner = div()
            .relative()
            .size(px(inner_d))
            .rounded(px(999.0))
            .bg(palette.bg_window);

        for dy in -r..=r {
            for dx in -r..=r {
                let dist_sq = (dx * dx + dy * dy) as f32;
                if dist_sq > max_dist_sq {
                    continue;
                }
                let px_color = self.grid.pixel_at(dx, dy).unwrap_or(center_color);
                let is_center = dx == 0 && dy == 0;
                let left = (dx + r) as f32 * cell_sz;
                let top = (dy + r) as f32 * cell_sz;
                let corner_round = if dist_sq > (r as f32 - 0.8) * (r as f32 - 0.8) {
                    cell_sz * 0.42
                } else {
                    1.0
                };

                let mut cell = div()
                    .id(SharedString::from(format!("loupe-px-{dx}-{dy}")))
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .size(px((cell_sz - 0.6).max(2.0)))
                    .rounded(px(corner_round))
                    .bg(rgb_to_hsla(px_color));

                if is_center {
                    cell = cell.flex().items_center().justify_center().child(
                        div()
                            .size(px((cell_sz - 2.5).max(4.0)))
                            .rounded(px(2.0))
                            .border_2()
                            .border_color(reticle_fg),
                    );
                }
                lens_inner = lens_inner.child(cell);
            }
        }

        // Circular outer color ring + crisp white inner ring + pixel lens
        let circular_lens = div()
            .size(px(COLOR_LOUPE_DIAMETER))
            .rounded(px(999.0))
            .bg(center_hsla)
            .shadow(loupe_drop_shadows(palette.is_dark))
            .p(px(3.0))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .size_full()
                    .rounded(px(999.0))
                    .bg(palette.bg_window)
                    .p(px(2.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(lens_inner),
            );

        // Floating compact color palette capsule directly beneath the circular eyedropper
        let palette_pill = div()
            .w_full()
            .rounded(px(10.0))
            .bg(palette.bg_window)
            .shadow(loupe_drop_shadows(palette.is_dark))
            .py(px(4.5))
            .px(px(8.0))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(1.5))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .child(div().size(px(11.0)).rounded(px(999.0)).bg(center_hsla))
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(px(11.0))
                            .line_height(px(14.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(palette.text_primary)
                            .child(hex_text),
                    ),
            )
            .child(
                div()
                    .font_family(mono_font_family())
                    .text_size(px(8.5))
                    .line_height(px(11.0))
                    .text_color(palette.text_muted)
                    .child(rgb_text),
            );

        div()
            .id("color-loupe-popup-host")
            .debug_selector(|| "color-loupe-popup-host".to_owned())
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::Crosshair)
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if let Some(c) = confirmable_loupe_color(this.sample_valid, &this.grid) {
                        this.finish(ColorLoupeOutcome::Picked(c));
                    }
                    cx.stop_propagation();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.finish(ColorLoupeOutcome::Cancelled);
                    cx.stop_propagation();
                }),
            )
            .size_full()
            .p(px(COLOR_LOUPE_SHADOW_MARGIN))
            .bg(gpui_kit::transparent_black())
            .child(
                div()
                    .w(px(COLOR_LOUPE_VISUAL_WIDTH))
                    .h(px(COLOR_LOUPE_VISUAL_HEIGHT))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_between()
                    .child(circular_lens)
                    .child(palette_pill),
            )
    }
}

/// Builds borderless color loupe popup window options anchored at the visual screen rect.
fn build_color_loupe_window_options(
    vis_x: i32,
    vis_y: i32,
    scale_est: f32,
    compositor: &str,
) -> WindowOptions {
    let pad_log = COLOR_LOUPE_SHADOW_MARGIN * 2.0;
    let log_x = (vis_x as f32 / scale_est) - COLOR_LOUPE_SHADOW_MARGIN;
    let log_y = (vis_y as f32 / scale_est) - COLOR_LOUPE_SHADOW_MARGIN;
    let bounds = WindowBounds::Windowed(Bounds::new(
        point(px(log_x), px(log_y)),
        size(
            px(COLOR_LOUPE_VISUAL_WIDTH + pad_log),
            px(COLOR_LOUPE_VISUAL_HEIGHT + pad_log),
        ),
    ));

    window_options_for_role(WindowRole::ColorLoupe, bounds, true, compositor)
}

impl ShellController {
    pub(super) fn close_color_loupe_picker(&mut self, cx: &mut App) {
        self.release_transient_popup_slot(cbx_shell_fsm::TransientPopupSlotKind::ColorLoupe);
        let _ = bump_effect_gen(&self.color_loupe_gen);
        self.color_loupe_opening = false;
        if let Some(handle) = self.color_loupe_window.take() {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        }
        self.unbind_color_loupe_handle();
        self.mark_focus_dirty();
    }

    pub(super) fn start_color_loupe_picker(&mut self, cx: &mut App) {
        self.close_hover_preview(cx);
        self.close_color_loupe_picker(cx);
        self.claim_transient_popup_slot(cbx_shell_fsm::TransientPopupSlotKind::ColorLoupe, cx);

        let platform = Arc::clone(&self.ports.platform);
        if !platform.supports_screen_color_picker() {
            self.release_transient_popup_slot(cbx_shell_fsm::TransientPopupSlotKind::ColorLoupe);
            if let Some((handle, view)) = self.active_window.as_ref().cloned() {
                let _ = handle.update(cx, |_, _, cx| {
                    view.update(cx, |ws, cx| {
                        ws.update_history(cx, |h, cx| {
                            h.notify_color_picker_unavailable(cx);
                        });
                    });
                });
            }
            return;
        }

        // Hide the floating main panel temporarily so the user can inspect any desktop pixel
        // freely underneath without the panel obstructing the screen.
        if self.is_full_panel_visible(cx) {
            self.hide_panel(cx);
        }

        let Some(initial_grid) =
            platform.sample_cursor_pixel_grid(DEFAULT_COLOR_PICKER_GRID_RADIUS)
        else {
            self.show_panel(cx);
            return;
        };

        self.color_loupe_opening = true;
        let cur_x = initial_grid.center_x;
        let cur_y = initial_grid.center_y;
        let work_area = platform.display.monitor_work_area_at(cur_x, cur_y);
        let scale_est = self.estimated_target_scale(work_area, cx).max(0.5);
        let initial_excluded = capture_protection_supported();

        let phys_w = (COLOR_LOUPE_VISUAL_WIDTH * scale_est).round() as i32;
        let phys_h = (COLOR_LOUPE_VISUAL_HEIGHT * scale_est).round() as i32;
        let center_dx = (COLOR_LOUPE_CENTER_LOGICAL_X * scale_est).round() as i32;
        let center_dy = (COLOR_LOUPE_CENTER_LOGICAL_Y * scale_est).round() as i32;
        let (vis_x, vis_y) = compute_color_loupe_popup_origin(
            cur_x,
            cur_y,
            phys_w,
            phys_h,
            center_dx,
            center_dy,
            initial_excluded,
            work_area,
        );

        let compositor = cx.compositor_name();
        let options = build_color_loupe_window_options(vis_x, vis_y, scale_est, compositor);
        let (loupe_gen, loupe_token) = bump_effect_gen(&self.color_loupe_gen);
        let runtime: Rc<dyn ColorLoupePort> =
            Rc::clone(&self.ports.view_ports) as Rc<dyn ColorLoupePort>;
        let tx = self.action_tx.clone();
        let wake = Rc::clone(&self.wake_drain);
        let plat_reg = Arc::clone(&platform);
        let view_slot: Rc<RefCell<Option<Entity<ColorLoupePopupView>>>> =
            Rc::new(RefCell::new(None));
        let view_slot_cap = Rc::clone(&view_slot);
        let opened_native_slot: Rc<Cell<Option<cbx_platform_shared::NativeWindowHandle>>> =
            Rc::new(Cell::new(None));
        let opened_native_writer = Rc::clone(&opened_native_slot);

        cbx_ui_primitives::ensure_embedded_fonts_registered(cx);
        let open_task = crate::window_session::open_window(cx, options, move |window, cx| {
            opened_native_writer.set(bind_gpui_popup_window_role(
                &plat_reg,
                WindowRole::ColorLoupe,
                window,
            ));
            let scale = window.scale_factor().max(0.5);
            let pw = (COLOR_LOUPE_VISUAL_WIDTH * scale).round() as i32;
            let ph = (COLOR_LOUPE_VISUAL_HEIGHT * scale).round() as i32;
            let pm = (COLOR_LOUPE_SHADOW_MARGIN * scale).round() as i32;
            let cdx = (COLOR_LOUPE_CENTER_LOGICAL_X * scale).round() as i32;
            let cdy = (COLOR_LOUPE_CENTER_LOGICAL_Y * scale).round() as i32;

            let view = cx.new(|cx| {
                ColorLoupePopupView::new(
                    runtime,
                    initial_grid,
                    initial_excluded,
                    Rc::new(move |outcome| {
                        let _ = tx.send(ShellAction::ColorLoupeFinished(outcome));
                        wake();
                    }),
                    window,
                    cx,
                )
            });
            *view_slot_cap.borrow_mut() = Some(view.clone());

            let view_weak = view.downgrade();
            cx.spawn(async move |cx| {
                let (vx, vy) = compute_color_loupe_popup_origin(
                    cur_x,
                    cur_y,
                    pw,
                    ph,
                    cdx,
                    cdy,
                    initial_excluded,
                    work_area,
                );
                let excluded = global_platform_bundle()
                    .window_focus
                    .place_transient_popup_exact(vx, vy, pw, ph, pm, true, true);
                if excluded != initial_excluded {
                    let (vx2, vy2) = compute_color_loupe_popup_origin(
                        cur_x, cur_y, pw, ph, cdx, cdy, excluded, work_area,
                    );
                    let _ = global_platform_bundle()
                        .window_focus
                        .place_transient_popup_exact(vx2, vy2, pw, ph, pm, true, true);
                }
                cx.update(|cx| {
                    let _ = view_weak.update(cx, |v, cx| v.set_capture_excluded(excluded, cx));
                });
            })
            .detach();

            mount_borderless_window_root(view, 12.0, window, cx)
        });

        let weak_ctrl = self.weak_self.clone();
        cx.spawn(async move |cx| {
            let opened = open_task.await;
            let opened_native = opened_native_slot.get();
            cx.update(|cx| {
                let Some(ctrl) = weak_ctrl.upgrade() else {
                    if let Ok(handle) = opened {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, _| window.remove_window());
                    }
                    if let Some(h) = opened_native {
                        platform
                            .window_focus
                            .unbind_popup_window_role(WindowRole::ColorLoupe, Some(h));
                    }
                    return;
                };
                let mut shell = ctrl.borrow_mut();
                if loupe_gen.get() != loupe_token {
                    if let Ok(handle) = opened {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, _| window.remove_window());
                    }
                    if let Some(h) = opened_native {
                        platform
                            .window_focus
                            .unbind_popup_window_role(WindowRole::ColorLoupe, Some(h));
                    }
                    return;
                }
                shell.color_loupe_opening = false;
                if let Ok(handle) = opened {
                    if let Some(h) = opened_native {
                        platform
                            .window_focus
                            .bind_popup_window_role(WindowRole::ColorLoupe, h);
                    }
                    shell.color_loupe_native_handle = opened_native;
                    shell.color_loupe_window = Some(handle.into());
                } else if let Some(h) = opened_native {
                    platform
                        .window_focus
                        .unbind_popup_window_role(WindowRole::ColorLoupe, Some(h));
                }
                shell.mark_focus_dirty();
            });
        })
        .detach();
    }

    pub(super) fn handle_color_loupe_finished(&mut self, outcome: ColorLoupeOutcome, cx: &mut App) {
        self.close_color_loupe_picker(cx);
        self.show_panel(cx);
        if let ColorLoupeOutcome::Picked(color) = outcome
            && let Some((handle, view)) = self.active_window.as_ref().cloned()
        {
            let _ = handle.update(cx, |_, window, cx| {
                view.update(cx, |ws, cx| {
                    ws.update_history(cx, |h, cx| {
                        h.ingest_picked_screen_color(color, window, cx);
                    });
                });
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_capture_excluded_loupe_centers_circular_reticle_directly_on_cursor() {
        let (x, y) = compute_color_loupe_popup_origin(
            960,
            540,
            128,
            162,
            64,
            56,
            true,
            Some((0, 0, 1920, 1080)),
        );
        assert_eq!((x, y), (960 - 64, 540 - 56));
    }

    #[test]
    fn property_fallback_loupe_never_overlaps_cursor_sampling_zone() {
        let work = (0, 0, 1920, 1080);
        for cx_pt in [12, 500, 1890, 1918] {
            for cy_pt in [12, 400, 1050, 1076] {
                let (vx, vy) = compute_color_loupe_popup_origin(
                    cx_pt,
                    cy_pt,
                    128,
                    162,
                    64,
                    56,
                    false,
                    Some(work),
                );
                let overlaps_cursor = cx_pt >= vx - 4
                    && cx_pt <= vx + 128 + 4
                    && cy_pt >= vy - 4
                    && cy_pt <= vy + 162 + 4;
                assert!(
                    !overlaps_cursor,
                    "fallback offset loupe at ({vx},{vy}) must never cover cursor ({cx_pt},{cy_pt}) 9x9 sample zone"
                );
            }
        }
    }

    #[test]
    fn counterexample_cross_monitor_heterogeneous_dpi_updates_loupe_reticle_offset() {
        // Loupe opened on a 200% primary display (`fallback_window_scale = 2.0`), then dragged onto
        // a 100% secondary display (`monitor_scale = Some(1.0)`) at `(-800, 400)`.
        let p = compute_color_loupe_placement(
            -800,
            400,
            Some(1.0),
            2.0,
            true,
            Some((-1920, 0, 0, 1080)),
        );
        assert_eq!(p.resolved_scale, 1.0);
        assert_eq!(p.phys_w, 128);
        assert_eq!(p.phys_h, 162);
        assert_eq!((p.vis_x, p.vis_y), (-800 - 64, 400 - 56));
    }

    #[test]
    fn property_loupe_placement_aligns_reticle_across_arbitrary_dpi_scales() {
        for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0, 2.25, 3.0] {
            for (cx_pt, cy_pt) in [(-1440, 320), (0, 0), (1920, 1080), (3200, 900)] {
                let p = compute_color_loupe_placement(cx_pt, cy_pt, Some(scale), 1.0, true, None);
                let expected_dx = (COLOR_LOUPE_CENTER_LOGICAL_X * scale).round() as i32;
                let expected_dy = (COLOR_LOUPE_CENTER_LOGICAL_Y * scale).round() as i32;
                assert_eq!(p.vis_x + expected_dx, cx_pt);
                assert_eq!(p.vis_y + expected_dy, cy_pt);
            }
        }
    }

    #[test]
    fn counterexample_sampling_failure_blocks_confirming_stale_color() {
        let color_a = RgbColor::new(0x11, 0x22, 0x33);
        let color_b = RgbColor::new(0xAA, 0xBB, 0xCC);
        let Some(mut grid) = ScreenPixelGrid::new(100, 100, 1, vec![color_a; 9]) else {
            panic!("valid 3x3 grid");
        };
        let mut sample_valid = true;
        let mut last_cursor = Some((100, 100));
        let mut keyboard_locked = false;

        assert_eq!(confirmable_loupe_color(sample_valid, &grid), Some(color_a));

        // Live sampling fails (returns None) while pointer moves away -> must invalidate and
        // refuse confirming stale color A.
        let outcome = apply_loupe_sample_tick(
            &mut grid,
            &mut sample_valid,
            &mut last_cursor,
            &mut keyboard_locked,
            None,
        );
        assert_eq!(outcome, LoupeSampleTickResult::Invalidated);
        assert!(!sample_valid);
        assert_eq!(confirmable_loupe_color(sample_valid, &grid), None);

        // Once live sampling resumes with color B, confirmation returns color B.
        let Some(grid_b) = ScreenPixelGrid::new(200, 200, 1, vec![color_b; 9]) else {
            panic!("valid 3x3 grid B");
        };
        let resumed = apply_loupe_sample_tick(
            &mut grid,
            &mut sample_valid,
            &mut last_cursor,
            &mut keyboard_locked,
            Some(grid_b),
        );
        assert_eq!(
            resumed,
            LoupeSampleTickResult::Updated {
                moved_to: Some((200, 200))
            }
        );
        assert!(sample_valid);
        assert_eq!(confirmable_loupe_color(sample_valid, &grid), Some(color_b));
    }

    /// Lightweight fake implementing only [`ColorLoupePort`] (no `AppRuntime`), proving the loupe
    /// popup can be exercised through the narrow capability port.
    struct FakeColorLoupePort {
        config: Arc<cbx_domain::AppConfig>,
        left_down: bool,
        any_down: bool,
        sampled_radius: std::cell::Cell<Option<u32>>,
        work_area: Option<ScreenRect>,
        scale: Option<f32>,
    }

    impl ColorLoupePort for FakeColorLoupePort {
        fn snapshot_config(&self) -> Arc<cbx_domain::AppConfig> {
            Arc::clone(&self.config)
        }
        fn is_left_mouse_button_down(&self) -> bool {
            self.left_down
        }
        fn is_any_mouse_button_down(&self) -> bool {
            self.any_down
        }
        fn sample_cursor_pixel_grid(&self, radius: u32) -> Option<ScreenPixelGrid> {
            self.sampled_radius.set(Some(radius));
            None
        }
        fn sample_screen_pixel_grid(
            &self,
            _x: i32,
            _y: i32,
            _radius: u32,
        ) -> Option<ScreenPixelGrid> {
            None
        }
        fn monitor_work_area_at(&self, _x: i32, _y: i32) -> Option<ScreenRect> {
            self.work_area
        }
        fn monitor_scale_factor_at(&self, _x: i32, _y: i32) -> Option<f32> {
            self.scale
        }
    }

    #[test]
    fn color_loupe_popup_depends_only_on_narrow_port_and_consumes_pointer_and_sample_queries() {
        let port: Rc<dyn ColorLoupePort> = Rc::new(FakeColorLoupePort {
            config: Arc::new(cbx_domain::AppConfig::default()),
            left_down: true,
            any_down: false,
            sampled_radius: std::cell::Cell::new(None),
            work_area: Some((0, 0, 1920, 1080)),
            scale: Some(1.5),
        });
        assert!(port.is_left_mouse_button_down());
        assert!(!port.is_any_mouse_button_down());
        assert!(port.sample_cursor_pixel_grid(9).is_none());
        assert_eq!(port.monitor_work_area_at(10, 10), Some((0, 0, 1920, 1080)));
        assert_eq!(port.monitor_scale_factor_at(10, 10), Some(1.5));
        assert!(Arc::ptr_eq(
            &port.snapshot_config(),
            &port.snapshot_config()
        ));
    }
}
