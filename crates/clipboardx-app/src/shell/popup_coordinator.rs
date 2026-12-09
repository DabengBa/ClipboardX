//! Hover preview popup, custom GPUI tray context menu, tray recovery retries, fullscreen
//! docked-capsule auto-hide, and pinned desktop sticker coordination for `ShellController`.

use std::rc::Rc;
use std::time::{Duration, Instant};

use clipboardx_model::{AppConfig, ClipItemId, ClipKind, SmartSubtype, WindowBlurBehavior};
use clipboardx_platform::{
    HoverPopupPlacement, TrayAction, configure_transient_popup_window, cursor_monitor_work_area,
    cursor_screen_pos, cursor_screen_y, hide_hover_preview_popup, is_any_mouse_button_down,
    is_cursor_over_hover_preview, is_cursor_over_own_window, is_fullscreen_app_active,
    is_left_mouse_button_down, own_window_monitor_work_area, own_window_visual_rect,
    position_hover_preview_popup, register_hover_preview_hwnd, register_tray_popup_hwnd,
    reset_hover_preview_popup_hwnd, reset_transient_popup_hwnd,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    App, AppContext, Bounds, Entity, WindowBounds, WindowKind, WindowOptions, point, px, size,
};
use rust_i18n::t;

use crate::history::preview::PreparedPreview;
use crate::history::{HoverPreviewRequest, load_data_uri_image};
use crate::icons::is_blind_dragging;
use crate::shell::hover_aim::HoverCardRect;
use crate::shell::hover_preview_popup::{
    HOVER_CARD_GAP, HOVER_CARD_RADIUS, HOVER_POPUP_CANVAS_HEIGHT, HOVER_POPUP_CANVAS_WIDTH,
    HoverPreviewPopupView, HoverPreviewSpec, compute_spec_geometry_with_height,
};
use crate::shell::pin_sticker::{
    PinStickerPayload, PinStickerView, compute_pin_base_size, next_cascade_offset,
    pin_window_total_size,
};
use crate::shell::policy::hover_popup_canvas_size;
use crate::shell::tray_menu::{TRAY_MENU_HEIGHT, TRAY_MENU_WIDTH, TrayMenuCommand, TrayMenuView};
use crate::shell::window_geometry::compute_logical_popup_bounds;
use crate::shell::{
    FloatingStage, HOVER_BRIDGE_GRACE_MS, HOVER_OPEN_DEBOUNCE_MS, HOVER_SCRUB_COALESCE_MS,
    ShellController, window_shadow_margin,
};
use crate::state::UiEvent;

/// Progressive retry schedule (seconds) when `TrayService::create` fails at early OS login
/// before the desktop shell/notification area finishes initializing (`max 6 retries`).
const TRAY_RETRY_BACKOFF_SECS: &[u64] = &[1, 2, 5, 10, 10, 10];
/// Minimum interval between `is_fullscreen_app_active()` probes to keep idle polling cheap.
const FULLSCREEN_CHECK_INTERVAL_MS: u64 = 500;

/// Bounded exponential-backoff state machine for self-healing tray icon registration.
#[derive(Debug, Clone)]
pub(super) struct TrayRetryState {
    attempts: usize,
    next_attempt_at: Option<Instant>,
}

impl TrayRetryState {
    pub(super) fn new() -> Self {
        Self {
            attempts: 0,
            next_attempt_at: None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.attempts = 0;
        self.next_attempt_at = None;
    }

    /// Returns `true` when another retry attempt is permitted and its backoff window has elapsed.
    pub(super) fn should_retry(&mut self, now: Instant) -> bool {
        if self.attempts >= TRAY_RETRY_BACKOFF_SECS.len() {
            return false;
        }
        match self.next_attempt_at {
            None => {
                // Schedule first backoff delay relative to when absence was first observed.
                let delay = Duration::from_secs(TRAY_RETRY_BACKOFF_SECS[0]);
                self.next_attempt_at = Some(now + delay);
                false
            }
            Some(due) => now >= due,
        }
    }

    /// Records the outcome of a retry attempt and advances the backoff schedule on failure.
    pub(super) fn record_attempt(&mut self, now: Instant, succeeded: bool) {
        if succeeded {
            self.reset();
            return;
        }
        self.attempts = self.attempts.saturating_add(1);
        if let Some(&delay_secs) = TRAY_RETRY_BACKOFF_SECS.get(self.attempts) {
            self.next_attempt_at = Some(now + Duration::from_secs(delay_secs));
        } else {
            self.next_attempt_at = None;
        }
    }
}

/// Decision emitted by the fullscreen docked-capsule visibility coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FullscreenCapsuleAction {
    None,
    HideCapsule,
    RestoreCapsule,
}

/// Pure policy evaluating whether the docked mini-capsule should hide for an active fullscreen
/// game/video or restore once fullscreen exits (or the user disables auto-hide).
pub(super) fn evaluate_fullscreen_capsule_action(
    hide_enabled: bool,
    blur_behavior: WindowBlurBehavior,
    is_capsule_idle: bool,
    hidden_for_fullscreen: bool,
    fullscreen_active: bool,
) -> FullscreenCapsuleAction {
    if !hide_enabled || blur_behavior != WindowBlurBehavior::DockRightCapsule {
        return if hidden_for_fullscreen && blur_behavior == WindowBlurBehavior::DockRightCapsule {
            FullscreenCapsuleAction::RestoreCapsule
        } else {
            FullscreenCapsuleAction::None
        };
    }

    if fullscreen_active {
        if is_capsule_idle && !hidden_for_fullscreen {
            FullscreenCapsuleAction::HideCapsule
        } else {
            FullscreenCapsuleAction::None
        }
    } else if hidden_for_fullscreen {
        FullscreenCapsuleAction::RestoreCapsule
    } else {
        FullscreenCapsuleAction::None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HoverBridgeAction {
    KeepOpen,
    ArmGraceTimer(Instant),
    CloseNow,
}

/// Evaluates the 140ms cross-gap bridge state machine between the slim list and the external
/// hover preview card so moving across the `8px` gap keeps the popup alive, while leaving both
/// windows dismisses it cleanly.
pub(super) fn next_hover_bridge_action(
    leave_at: Option<Instant>,
    keyboard_pinned: bool,
    over_preview: bool,
    over_main_window: bool,
    now: Instant,
) -> HoverBridgeAction {
    if over_preview || keyboard_pinned {
        return HoverBridgeAction::KeepOpen;
    }
    if let Some(left) = leave_at {
        if now.saturating_duration_since(left) >= Duration::from_millis(HOVER_BRIDGE_GRACE_MS) {
            HoverBridgeAction::CloseNow
        } else {
            HoverBridgeAction::KeepOpen
        }
    } else if !over_main_window {
        HoverBridgeAction::ArmGraceTimer(now)
    } else {
        HoverBridgeAction::KeepOpen
    }
}

/// Predicts whether the hover preview card opens on the left side of the main panel using the
/// exact work-area fit rule implemented by `position_hover_preview_popup`.
fn estimate_hover_popup_on_left(
    main_rect: (i32, i32, i32, i32),
    work_area: Option<(i32, i32, i32, i32)>,
    placement: HoverPopupPlacement,
) -> bool {
    let (main_l, _, main_r, _) = main_rect;
    let gap = placement.gap_phys.max(0);
    let canvas_w = placement.phys_canvas_w.max(24);
    let card_w = placement.phys_card_w.clamp(24, canvas_w);
    if let Some((wl, _, wr, _)) = work_area {
        let fits_left = main_l - gap - card_w >= wl + 4;
        let fits_right = main_r + gap + card_w <= wr - 4;
        fits_left || !fits_right
    } else {
        true
    }
}

/// Computes the physical screen rectangle of the hover preview card using the exact same layout
/// rules as `position_hover_preview_popup` so the Safe Hover Triangle matches the on-screen card.
pub(super) fn compute_hover_card_screen_rect(
    main_rect: (i32, i32, i32, i32),
    work_area: Option<(i32, i32, i32, i32)>,
    placement: HoverPopupPlacement,
    on_left: bool,
) -> HoverCardRect {
    let (main_l, main_t, main_r, main_b) = main_rect;
    let gap = placement.gap_phys.max(0);
    let canvas_h = placement.phys_canvas_h.max(24);
    let card_w = placement
        .phys_card_w
        .clamp(24, placement.phys_canvas_w.max(24));
    let card_h = placement.phys_card_h.clamp(24, canvas_h);
    let pad_y = (canvas_h - card_h).max(0) / 2;

    let card_left = if on_left {
        main_l - gap - card_w
    } else {
        main_r + gap
    };
    let anchor_y = placement.phys_row_center_y.clamp(main_t, main_b);
    let canvas_y = if let Some((_, wt, _, wb)) = work_area {
        let min_vis_y = wt + 6 - pad_y;
        let max_vis_y = (wb - 6 - pad_y - card_h).max(min_vis_y);
        (anchor_y - canvas_h / 2).clamp(min_vis_y, max_vis_y)
    } else {
        anchor_y - canvas_h / 2
    };
    let card_top = canvas_y + pad_y;
    HoverCardRect::from_i32(
        card_left,
        card_top,
        card_left + card_w,
        card_top + card_h,
        on_left,
    )
}

/// Pre-computes logical `Bounds<Pixels>` for opening the custom tray context menu directly beside
/// the tray anchor instead of flashing centered on screen before repositioning.
pub(super) fn compute_initial_tray_menu_bounds(
    anchor_x: i32,
    anchor_y: i32,
    work_area: Option<(i32, i32, i32, i32)>,
    scale: f32,
) -> Option<Bounds<gpui_kit::Pixels>> {
    let (wl, wt, wr, wb) = work_area?;
    let scale = if scale.is_finite() {
        scale.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let phys_w = (TRAY_MENU_WIDTH * scale).round() as i32;
    let phys_h = (TRAY_MENU_HEIGHT * scale).round() as i32;
    let margin = (8.0 * scale).round() as i32;
    let min_x = wl + margin;
    let max_x = (wr - phys_w - margin).max(min_x);
    let min_y = wt + margin;
    let max_y = (wb - phys_h - margin).max(min_y);
    let vis_x = (anchor_x - phys_w / 2).clamp(min_x, max_x);
    let vis_y = if anchor_y - phys_h - margin >= min_y {
        anchor_y - phys_h - margin
    } else {
        (anchor_y + margin).clamp(min_y, max_y)
    };
    let pad = window_shadow_margin() * 2.0;
    Some(Bounds::new(
        point(
            px(vis_x as f32 / scale - window_shadow_margin()),
            px(vis_y as f32 / scale - window_shadow_margin()),
        ),
        size(px(TRAY_MENU_WIDTH + pad), px(TRAY_MENU_HEIGHT + pad)),
    ))
}

impl ShellController {
    /// Reconciles `cfg.show_tray_icon` and performs bounded backoff recovery when startup tray
    /// registration failed while the OS shell was still initializing.
    pub(super) fn sync_tray_visibility_and_retry(
        &mut self,
        show_tray_icon: bool,
        now: Instant,
        cx: &mut App,
    ) {
        if !show_tray_icon {
            if self.runtime.has_tray() {
                self.close_tray_menu(cx);
                self.runtime.destroy_tray();
            }
            self.tray_retry.reset();
            return;
        }

        if self.runtime.has_tray() {
            self.tray_retry.reset();
            let ignore_armed = self.runtime.is_ignore_next_copy_armed();
            if ignore_armed != self.last_tray_ignore_next_armed {
                self.last_tray_ignore_next_armed = ignore_armed;
                self.runtime.sync_tray_labels();
            }
            return;
        }

        if self.tray_retry.should_retry(now) {
            let ok = self.runtime.ensure_tray_created();
            if ok {
                self.last_tray_ignore_next_armed = self.runtime.is_ignore_next_copy_armed();
            }
            self.tray_retry.record_attempt(now, ok);
        }
    }

    /// Automatically hides the docked mini-capsule while a fullscreen game/video owns the screen
    /// and restores it once the fullscreen session ends.
    pub(super) fn sync_fullscreen_capsule_visibility(
        &mut self,
        cfg: &AppConfig,
        now: Instant,
        cx: &mut App,
    ) {
        let is_capsule_idle = self
            .active_window
            .as_ref()
            .is_some_and(|(_, view)| view.read(cx).is_quiet_capsule_idle());

        if !self.capsule_hidden_for_fullscreen
            && (!cfg.hide_capsule_in_fullscreen
                || cfg.blur_behavior != WindowBlurBehavior::DockRightCapsule
                || !is_capsule_idle)
        {
            return;
        }

        if self.last_fullscreen_check_at.is_some_and(|last| {
            now.saturating_duration_since(last)
                < Duration::from_millis(FULLSCREEN_CHECK_INTERVAL_MS)
        }) {
            return;
        }
        self.last_fullscreen_check_at = Some(now);

        let fullscreen_active = if cfg.hide_capsule_in_fullscreen
            && cfg.blur_behavior == WindowBlurBehavior::DockRightCapsule
        {
            is_fullscreen_app_active()
        } else {
            false
        };

        match evaluate_fullscreen_capsule_action(
            cfg.hide_capsule_in_fullscreen,
            cfg.blur_behavior,
            is_capsule_idle,
            self.capsule_hidden_for_fullscreen,
            fullscreen_active,
        ) {
            FullscreenCapsuleAction::None => {}
            FullscreenCapsuleAction::HideCapsule => {
                self.hide_panel(cx);
                self.capsule_hidden_for_fullscreen = true;
            }
            FullscreenCapsuleAction::RestoreCapsule => {
                self.capsule_hidden_for_fullscreen = false;
                if self.active_window.is_none() {
                    self.show_panel(cx);
                    self.last_window_focused = false;
                    self.awaiting_initial_focus = false;
                    self.panel_opened_at = None;
                    self.suppress_focus_expand_until =
                        Some(Instant::now() + Duration::from_millis(600));
                    self.enter_standby_for_config(cx);
                }
            }
        }
    }

    pub(super) fn close_tray_menu(&mut self, cx: &mut App) {
        if let Some((handle, _)) = self.tray_menu_window.take() {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        }
        reset_transient_popup_hwnd();
    }

    pub(super) fn handle_tray_command(&mut self, command: TrayMenuCommand, cx: &mut App) {
        match command {
            TrayMenuCommand::Platform(action) => self.handle_tray_action(action, cx),
            TrayMenuCommand::IgnoreNextCopy => {
                self.handle_tray_action(TrayAction::IgnoreNextCopy, cx);
            }
        }
    }

    pub(super) fn handle_tray_action(&mut self, action: TrayAction, cx: &mut App) {
        match action {
            TrayAction::ShowOrHide => {
                self.close_tray_menu(cx);
                let is_full_visible_and_active =
                    (self.last_window_focused || self.awaiting_initial_focus)
                        && self.active_window.as_ref().is_some_and(|(_, view)| {
                            view.read(cx).stage == FloatingStage::FullPanel
                        });
                if is_full_visible_and_active {
                    let blur_mode = self.runtime.snapshot_config().blur_behavior;
                    if blur_mode == WindowBlurBehavior::AutoHide {
                        self.hide_panel(cx);
                    } else {
                        self.last_window_focused = false;
                        self.blur_started_at = None;
                        self.suppress_focus_expand_until =
                            Some(Instant::now() + Duration::from_millis(360));
                        self.enter_standby_for_config(cx);
                    }
                } else {
                    self.show_panel(cx);
                }
            }
            TrayAction::OpenMenu { x, y } => {
                self.open_tray_menu(x, y, cx);
            }
            TrayAction::TogglePause => {
                self.close_tray_menu(cx);
                let _ = self.runtime.toggle_pause();
                self.runtime.notify_ui(UiEvent::HistoryUpdated);
            }
            TrayAction::IgnoreNextCopy => {
                self.close_tray_menu(cx);
                self.runtime.ignore_next_copy();
                self.last_tray_ignore_next_armed = true;
                self.runtime
                    .push_toast(t!("toast.ignore_next_copy_armed").to_string());
                self.runtime.notify_ui(UiEvent::HistoryUpdated);
            }
            TrayAction::OpenSettings => {
                self.show_settings_inline(cx);
            }
            TrayAction::Quit => {
                self.shutdown_and_quit(cx);
            }
        }
    }

    pub(super) fn is_pointer_over_hover_preview(&self, cx: &App) -> bool {
        if !self.hover_preview_visible {
            return false;
        }
        // Keep the hover card pinned open while dragging its bottom resize handle (and briefly
        // after release) even if the cursor overshoots past the max/min height boundary.
        if self
            .hover_preview_window
            .as_ref()
            .is_some_and(|(_, view)| view.read(cx).is_resize_guard_active())
        {
            return true;
        }
        if let Some(over) = is_cursor_over_hover_preview() {
            return over;
        }
        self.hover_preview_window
            .as_ref()
            .is_some_and(|(_, view)| view.read(cx).is_pointer_inside())
    }

    /// Hides the hover preview popup without destroying its OS window or GPU swapchain
    /// on Windows so hovering the next item displays instantaneously (< 1ms).
    pub(super) fn close_hover_preview(&mut self, cx: &mut App) {
        self.hover_preview_active_target = None;
        self.hover_preview_last_req = None;
        self.hover_preview_pending = None;
        self.hover_preview_aim_deferred = false;
        self.hover_preview_leave_at = None;
        self.hover_preview_keyboard_pinned = false;
        self.hover_aim.clear();
        if let Some((handle, view)) = &self.hover_preview_window {
            let view = view.clone();
            let _ = handle.update(cx, |_, _, cx| {
                view.update(cx, |v, _| v.clear_pointer_inside());
            });
        }
        if !self.hover_preview_visible {
            return;
        }
        self.hover_preview_visible = false;
        let (gen_cell, token) = self.bump_hover_op_gen();
        if own_window_visual_rect().is_some() {
            cx.spawn(async move |_| {
                if gen_cell.get() == token {
                    hide_hover_preview_popup();
                }
            })
            .detach();
        } else {
            if let Some((handle, _)) = self.hover_preview_window.take() {
                let _ = handle.update(cx, |_, window, _| {
                    window.remove_window();
                });
            }
            reset_hover_preview_popup_hwnd();
        }
    }

    /// Permanently tears down the cached hover preview popup window on application quit or deep standby.
    pub(super) fn destroy_hover_preview(&mut self, cx: &mut App) {
        let _ = self.bump_hover_op_gen();
        self.hover_preview_active_target = None;
        self.hover_preview_last_req = None;
        self.hover_preview_pending = None;
        self.hover_preview_aim_deferred = false;
        self.hover_preview_leave_at = None;
        self.hover_preview_keyboard_pinned = false;
        self.hover_preview_visible = false;
        self.hover_aim.clear();
        if let Some((handle, _)) = self.hover_preview_window.take() {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        }
        reset_hover_preview_popup_hwnd();
    }

    pub(super) fn request_hover_preview(
        &mut self,
        req_opt: Option<HoverPreviewRequest>,
        cx: &mut App,
    ) {
        match req_opt {
            Some(req) => {
                self.hover_preview_leave_at = None;
                self.hover_preview_keyboard_pinned = req.immediate;
                if self.hover_preview_visible
                    && self.hover_preview_active_target == Some(req.target)
                    && self.hover_preview_last_req.is_some_and(|prev| {
                        (prev.row_visual_center_y - req.row_visual_center_y).abs() < 1.0
                    })
                {
                    return;
                }
                if req.immediate {
                    self.hover_preview_pending = None;
                    self.hover_preview_aim_deferred = false;
                    self.show_hover_preview_now(req, cx);
                } else if self.hover_preview_visible {
                    let now = Instant::now();
                    // Safe Hover Triangle corridor: if the pointer is moving diagonally toward
                    // the active floating preview card (e.g. to select text or click OCR), defer
                    // switching to crossed neighboring rows until the pointer leaves the corridor.
                    if self.hover_preview_active_target != Some(req.target)
                        && self
                            .hover_aim
                            .should_defer_row_switch(cursor_screen_pos(), now)
                    {
                        self.hover_preview_pending = Some((req, now));
                        self.hover_preview_aim_deferred = true;
                        return;
                    }
                    self.hover_preview_aim_deferred = false;
                    let cooled_down = self.hover_preview_last_shown_at.is_none_or(|last| {
                        now.saturating_duration_since(last)
                            >= Duration::from_millis(HOVER_SCRUB_COALESCE_MS)
                    });
                    if cooled_down {
                        self.hover_preview_pending = None;
                        self.show_hover_preview_now(req, cx);
                    } else {
                        self.hover_preview_pending = Some((req, now));
                    }
                } else {
                    self.hover_preview_aim_deferred = false;
                    self.hover_preview_pending = Some((req, Instant::now()));
                }
            }
            None => {
                self.hover_preview_pending = None;
                self.hover_preview_aim_deferred = false;
                if self.hover_preview_visible && !self.is_pointer_over_hover_preview(cx) {
                    self.hover_preview_keyboard_pinned = false;
                    self.hover_preview_leave_at = Some(Instant::now());
                }
            }
        }
    }

    pub(super) fn poll_hover_preview_lifecycle(&mut self, now: Instant, cx: &mut App) {
        if is_blind_dragging() {
            self.close_hover_preview(cx);
            return;
        }
        if self.hover_preview_visible {
            if self.is_pointer_over_hover_preview(cx) {
                // Pointer reached the preview card safely: cancel any neighbor-row switch that
                // was deferred while crossing the Safe Hover Triangle corridor.
                if self.hover_preview_aim_deferred {
                    self.hover_preview_pending = None;
                    self.hover_preview_aim_deferred = false;
                }
            } else if let Some(cur_pos) = cursor_screen_pos() {
                if self.hover_preview_aim_deferred {
                    if !self.hover_aim.should_defer_row_switch(Some(cur_pos), now)
                        && let Some((req, _)) = self.hover_preview_pending.take()
                    {
                        self.hover_preview_aim_deferred = false;
                        self.show_hover_preview_now(req, cx);
                        return;
                    }
                } else {
                    self.hover_aim.observe_pointer(cur_pos, now);
                }
            }
        }

        let pending_delay_ms = if self.hover_preview_visible {
            HOVER_SCRUB_COALESCE_MS
        } else {
            HOVER_OPEN_DEBOUNCE_MS
        };
        if !self.hover_preview_aim_deferred
            && let Some((req, queued_at)) = self.hover_preview_pending
            && now.saturating_duration_since(queued_at) >= Duration::from_millis(pending_delay_ms)
        {
            self.hover_preview_pending = None;
            self.show_hover_preview_now(req, cx);
            return;
        }
        if !self.hover_preview_visible {
            return;
        }
        if let Some((handle, view)) = self.hover_preview_window.as_ref().cloned()
            && view.read(cx).is_resizing_height()
        {
            let left_down = is_left_mouse_button_down();
            let _ = handle.update(cx, |_, win, cx| {
                view.update(cx, |v, cx| {
                    v.poll_height_resize(left_down, win, cx);
                });
            });
            self.hover_preview_leave_at = None;
            return;
        }
        let over_preview = self.is_pointer_over_hover_preview(cx);
        if over_preview {
            self.hover_preview_leave_at = None;
            self.hover_preview_keyboard_pinned = false;
            return;
        }
        let action = next_hover_bridge_action(
            self.hover_preview_leave_at,
            self.hover_preview_keyboard_pinned,
            over_preview,
            is_cursor_over_own_window().unwrap_or(true),
            now,
        );
        match action {
            HoverBridgeAction::KeepOpen => {}
            HoverBridgeAction::ArmGraceTimer(at) => {
                self.hover_preview_leave_at = Some(at);
            }
            HoverBridgeAction::CloseNow => {
                self.close_hover_preview(cx);
            }
        }
    }

    pub(super) fn show_hover_preview_now(&mut self, req: HoverPreviewRequest, cx: &mut App) {
        if self.tray_menu_window.is_some() {
            return;
        }
        let Some((main_handle, ws_entity)) = self.active_window.as_ref().cloned() else {
            self.close_hover_preview(cx);
            return;
        };

        let mut scale = 1.0_f32;
        let mut main_bounds_opt: Option<Bounds<gpui_kit::Pixels>> = None;
        let mut content_opt = None;
        let mut blocked = false;
        let ok = main_handle
            .update(cx, |_, win, cx| {
                scale = win.scale_factor();
                main_bounds_opt = Some(win.bounds());
                ws_entity.update(cx, |ws, cx| {
                    if ws.is_morphing_or_locked()
                        || ws.is_on_settings()
                        || ws.stage != FloatingStage::FullPanel
                        || !ws.history.read(cx).is_slim()
                    {
                        blocked = true;
                        return;
                    }
                    content_opt = ws
                        .history
                        .update(cx, |h, _| h.resolve_hover_preview_content(req.target));
                });
            })
            .is_ok();
        if !ok || blocked {
            self.close_hover_preview(cx);
            return;
        }
        let Some(content) = content_opt else {
            self.close_hover_preview(cx);
            return;
        };

        let custom_hover_h = self.runtime.snapshot_config().hover_preview_height;
        let geom = compute_spec_geometry_with_height(&content, custom_hover_h);
        let row_center_y = if let Some((_, main_t, _, main_b)) = own_window_visual_rect() {
            let computed = main_t + (req.row_visual_center_y * scale).round() as i32;
            computed.clamp(main_t + 20, (main_b - 20).max(main_t + 20))
        } else {
            cursor_screen_y().unwrap_or(300)
        };

        let (canvas_w, canvas_h) = hover_popup_canvas_size(
            geom.card_w,
            geom.card_h,
            HOVER_POPUP_CANVAS_WIDTH,
            HOVER_POPUP_CANVAS_HEIGHT,
        );
        let placement = HoverPopupPlacement {
            phys_canvas_w: (canvas_w * scale).round() as i32,
            phys_canvas_h: (canvas_h * scale).round() as i32,
            phys_card_w: (geom.card_w * scale).round() as i32,
            phys_card_h: (geom.card_h * scale).round() as i32,
            phys_card_radius: (HOVER_CARD_RADIUS * scale).round() as i32,
            phys_shadow_margin: (window_shadow_margin() * scale).round() as i32,
            phys_row_center_y: row_center_y,
            gap_phys: (HOVER_CARD_GAP * scale).round() as i32,
        };

        let pad = window_shadow_margin() * 2.0;
        let total_w = canvas_w + pad;
        let total_h = canvas_h + pad;

        if let Some((handle, view)) = self.hover_preview_window.as_ref().cloned() {
            let animate_entrance = !self.hover_preview_visible;
            let main_rect_opt = own_window_visual_rect();
            let on_left = if let Some(main_rect) = main_rect_opt {
                estimate_hover_popup_on_left(main_rect, own_window_monitor_work_area(), placement)
            } else {
                main_bounds_opt
                    .map(|mb| {
                        compute_logical_popup_bounds(
                            mb,
                            req.row_visual_center_y,
                            geom.card_w,
                            total_w,
                            total_h,
                        )
                        .1
                    })
                    .unwrap_or(true)
            };
            let spec = HoverPreviewSpec {
                content: content.clone(),
                geometry: geom,
                opened_on_left: on_left,
                anchor_row_center_y: row_center_y,
            };
            let ok = handle
                .update(cx, |_, win, cx| {
                    view.update(cx, |v, cx| v.update_spec(spec, animate_entrance, win, cx));
                })
                .is_ok();
            if ok {
                let now = Instant::now();
                self.hover_preview_visible = true;
                self.hover_preview_active_target = Some(req.target);
                self.hover_preview_last_req = Some(req);
                self.hover_preview_last_shown_at = Some(now);
                self.hover_preview_aim_deferred = false;
                if let Some(main_rect) = main_rect_opt {
                    let (gen_cell, token) = self.bump_hover_op_gen();
                    let handle_async = handle;
                    let view_async = view;
                    cx.spawn(async move |cx| {
                        if gen_cell.get() != token {
                            return;
                        }
                        let actual_on_left = position_hover_preview_popup(placement);
                        if actual_on_left != on_left {
                            let _ = handle_async.update(cx, |_, _, cx| {
                                view_async
                                    .update(cx, |v, cx| v.set_opened_on_left(actual_on_left, cx));
                            });
                        }
                    })
                    .detach();
                    let card_rect = compute_hover_card_screen_rect(
                        main_rect,
                        own_window_monitor_work_area(),
                        placement,
                        on_left,
                    );
                    self.hover_aim
                        .set_target_card(card_rect, cursor_screen_pos(), now);
                }
                return;
            }
            self.hover_preview_window = None;
            self.hover_preview_visible = false;
            reset_hover_preview_popup_hwnd();
        }

        let (bounds, initial_on_left) =
            if let Some((main_l, main_t, main_r, main_b)) = own_window_visual_rect() {
                let inv_scale = 1.0 / scale.max(0.5);
                let fits_left = main_l as f32 * inv_scale - HOVER_CARD_GAP - geom.card_w >= 4.0;
                let (vis_x, on_left) = if fits_left {
                    (main_l as f32 * inv_scale - HOVER_CARD_GAP - canvas_w, true)
                } else {
                    (main_r as f32 * inv_scale + HOVER_CARD_GAP, false)
                };
                let anchor_y = row_center_y.clamp(main_t, main_b) as f32 * inv_scale;
                let vis_y = (anchor_y - canvas_h * 0.5).max(4.0);
                (
                    WindowBounds::Windowed(Bounds::new(
                        point(
                            px(vis_x - window_shadow_margin()),
                            px(vis_y - window_shadow_margin()),
                        ),
                        size(px(total_w), px(total_h)),
                    )),
                    on_left,
                )
            } else if let Some(mb) = main_bounds_opt {
                let (b, on_left) = compute_logical_popup_bounds(
                    mb,
                    req.row_visual_center_y,
                    geom.card_w,
                    total_w,
                    total_h,
                );
                (WindowBounds::Windowed(b), on_left)
            } else {
                (
                    WindowBounds::centered(size(px(total_w), px(total_h)), cx),
                    true,
                )
            };

        let options = crate::shell::policy::apply_borderless_window_chrome(
            WindowOptions {
                window_bounds: Some(bounds),
                focus: false,
                show: true,
                kind: WindowKind::PopUp,
                is_movable: false,
                is_resizable: false,
                is_minimizable: false,
                inactive_frame_interval: None,
                ..Default::default()
            },
            cx.compositor_name(),
        );

        let runtime = Rc::clone(&self.runtime);
        let mut built_view: Option<Entity<HoverPreviewPopupView>> = None;
        let initial_spec = HoverPreviewSpec {
            content,
            geometry: geom,
            opened_on_left: initial_on_left,
            anchor_row_center_y: row_center_y,
        };
        let opened = cx.open_window(options, |window, cx| {
            crate::shell::policy::restore_borderless_window_decorations(
                window,
                cx.compositor_name(),
            );
            register_hover_preview_hwnd();
            let view = cx.new(|cx| HoverPreviewPopupView::new(runtime, initial_spec, window, cx));
            built_view = Some(view.clone());
            cx.new(|cx| {
                gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
            })
        });

        if let (Ok(handle), Some(view)) = (opened, built_view) {
            let any_handle: gpui_kit::AnyWindowHandle = handle.into();
            let main_rect_opt = own_window_visual_rect();
            let effective_on_left = if let Some(main_rect) = main_rect_opt {
                let predicted_on_left = estimate_hover_popup_on_left(
                    main_rect,
                    own_window_monitor_work_area(),
                    placement,
                );
                if predicted_on_left != initial_on_left {
                    let _ = any_handle.update(cx, |_, _, cx| {
                        view.update(cx, |v, cx| v.set_opened_on_left(predicted_on_left, cx));
                    });
                }
                let (gen_cell, token) = self.bump_hover_op_gen();
                let handle_async = any_handle;
                let view_async = view.clone();
                cx.spawn(async move |cx| {
                    if gen_cell.get() != token {
                        return;
                    }
                    let actual_on_left = position_hover_preview_popup(placement);
                    if actual_on_left != predicted_on_left {
                        let _ = handle_async.update(cx, |_, _, cx| {
                            view_async.update(cx, |v, cx| v.set_opened_on_left(actual_on_left, cx));
                        });
                    }
                })
                .detach();
                predicted_on_left
            } else {
                initial_on_left
            };
            let now = Instant::now();
            self.hover_preview_window = Some((any_handle, view));
            self.hover_preview_visible = true;
            self.hover_preview_active_target = Some(req.target);
            self.hover_preview_last_req = Some(req);
            self.hover_preview_last_shown_at = Some(now);
            self.hover_preview_aim_deferred = false;
            if let Some(main_rect) = main_rect_opt {
                let card_rect = compute_hover_card_screen_rect(
                    main_rect,
                    own_window_monitor_work_area(),
                    placement,
                    effective_on_left,
                );
                self.hover_aim
                    .set_target_card(card_rect, cursor_screen_pos(), now);
            }
        }
    }

    pub(super) fn open_tray_menu(&mut self, anchor_x: i32, anchor_y: i32, cx: &mut App) {
        self.close_hover_preview(cx);
        self.close_tray_menu(cx);

        let pad = window_shadow_margin() * 2.0;
        let work_area = cursor_monitor_work_area().or_else(own_window_monitor_work_area);
        let scale_est = self.estimated_target_scale(work_area, cx);
        let bounds = compute_initial_tray_menu_bounds(anchor_x, anchor_y, work_area, scale_est)
            .map(WindowBounds::Windowed)
            .unwrap_or_else(|| {
                WindowBounds::centered(
                    size(px(TRAY_MENU_WIDTH + pad), px(TRAY_MENU_HEIGHT + pad)),
                    cx,
                )
            });
        let options = crate::shell::policy::apply_borderless_window_chrome(
            WindowOptions {
                window_bounds: Some(bounds),
                focus: true,
                show: true,
                kind: WindowKind::PopUp,
                is_movable: false,
                is_resizable: false,
                is_minimizable: false,
                ..Default::default()
            },
            cx.compositor_name(),
        );

        let runtime = Rc::clone(&self.runtime);
        let tx = self.tray_menu_tx.clone();
        let wake_tray = Rc::clone(&self.wake_drain);
        let opened = cx.open_window(options, |window, cx| {
            crate::shell::policy::restore_borderless_window_decorations(
                window,
                cx.compositor_name(),
            );
            register_tray_popup_hwnd();
            let scale = window.scale_factor();
            let phys_w = (TRAY_MENU_WIDTH * scale).round() as i32;
            let phys_h = (TRAY_MENU_HEIGHT * scale).round() as i32;
            let phys_margin = (window_shadow_margin() * scale).round() as i32;
            cx.spawn(async move |_| {
                configure_transient_popup_window(anchor_x, anchor_y, phys_w, phys_h, phys_margin);
            })
            .detach();

            let view = cx.new(|cx| {
                TrayMenuView::new(
                    runtime,
                    Rc::new(move |act| {
                        let _ = tx.send(act);
                        wake_tray();
                    }),
                    window,
                    cx,
                )
            });
            cx.new(|cx| {
                gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
            })
        });

        match opened {
            Ok(handle) => {
                self.last_any_mouse_down = is_any_mouse_button_down();
                self.tray_menu_window = Some((handle.into(), Instant::now()));
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to open custom tray context menu");
            }
        }
    }

    pub(super) fn open_pin_sticker(&mut self, item_id: ClipItemId, cx: &mut App) {
        self.close_hover_preview(cx);
        let Ok(item) = self.runtime.service.get_item(item_id) else {
            return;
        };
        let prepared = PreparedPreview::from_item(&item);

        let (image, image_dims) = if item.summary.kind == ClipKind::Image {
            let dims = (prepared.image_dims.0 as u32, prepared.image_dims.1 as u32);
            if let Some(full) = self.runtime.get_or_load_image_full(item_id) {
                let resolved_dims = if dims.0 > 0 && dims.1 > 0 {
                    dims
                } else {
                    (full.orig_w, full.orig_h)
                };
                (Some(full.image), resolved_dims)
            } else {
                (None, dims)
            }
        } else if item.summary.subtype == SmartSubtype::Base64 {
            (load_data_uri_image(item.full_text.trim()), (0, 0))
        } else {
            (None, (0, 0))
        };

        let (base_w, base_h) = compute_pin_base_size(&item, &prepared, image_dims);
        let (total_w, total_h) = pin_window_total_size(base_w, base_h);

        let sticker_id = self.pin_sticker_seq;
        self.pin_sticker_seq = self.pin_sticker_seq.wrapping_add(1);
        let (dx, dy) = next_cascade_offset(sticker_id);

        let base_bounds = WindowBounds::centered(size(total_w, total_h), cx);
        let cascaded_bounds = match base_bounds {
            WindowBounds::Windowed(b) => WindowBounds::Windowed(Bounds::new(
                point(b.origin.x + px(dx), b.origin.y + px(dy)),
                b.size,
            )),
            other => other,
        };

        let options = crate::shell::policy::apply_borderless_window_chrome(
            WindowOptions {
                window_bounds: Some(cascaded_bounds),
                focus: true,
                show: true,
                kind: WindowKind::PopUp,
                is_movable: true,
                is_resizable: false,
                is_minimizable: false,
                ..Default::default()
            },
            cx.compositor_name(),
        );

        let payload = PinStickerPayload {
            sticker_id,
            item: Rc::new(item),
            prepared: Rc::new(prepared),
            image,
            base_w,
            base_h,
        };

        let runtime = Rc::clone(&self.runtime);
        let close_tx = self.pin_close_tx.clone();
        let wake = Rc::clone(&self.wake_drain);
        let mut built_view: Option<Entity<PinStickerView>> = None;

        let opened = cx.open_window(options, |window, cx| {
            crate::shell::policy::restore_borderless_window_decorations(
                window,
                cx.compositor_name(),
            );
            let on_close = Rc::new(move |sid: u64, _cx: &mut App| {
                let _ = close_tx.send(sid);
                wake();
            });
            let view = cx.new(|cx| PinStickerView::new(runtime, payload, on_close, window, cx));
            built_view = Some(view.clone());
            cx.new(|cx| {
                gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
            })
        });

        match (opened, built_view) {
            (Ok(handle), Some(view)) => {
                self.pin_stickers.push((sticker_id, handle.into(), view));
                clipboardx_platform::configure_pin_sticker_window();
                cx.spawn(async move |_| {
                    clipboardx_platform::configure_pin_sticker_window();
                })
                .detach();
                if self.runtime.snapshot_config().pin_hide_panel_after_pin {
                    self.handle_after_paste(cx);
                }
            }
            (Err(err), _) => {
                tracing::warn!(error = %err, "failed to open pinned desktop sticker window");
            }
            (Ok(_), None) => {}
        }
    }

    pub(super) fn sync_pin_stickers_theme(&mut self, cx: &mut App) {
        self.pin_stickers.retain(|(_, handle, view)| {
            let view = view.clone();
            handle
                .update(cx, |_, window, cx| {
                    view.update(cx, |v, cx| v.sync_theme(window, cx));
                })
                .is_ok()
        });
    }

    pub(super) fn close_all_pin_stickers(&mut self, cx: &mut App) {
        for (_, handle, _) in self.pin_stickers.drain(..) {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_bridge_keeps_popup_alive_across_gap_and_closes_after_grace() {
        let t0 = Instant::now();
        // Pointer leaves row: grace timer armed at t0 -> stays open at +80ms across the 8px gap
        assert_eq!(
            next_hover_bridge_action(
                Some(t0),
                false,
                false,
                false,
                t0 + Duration::from_millis(80)
            ),
            HoverBridgeAction::KeepOpen
        );
        // Pointer enters preview card -> stays open indefinitely
        assert_eq!(
            next_hover_bridge_action(
                Some(t0),
                false,
                true,
                false,
                t0 + Duration::from_millis(500)
            ),
            HoverBridgeAction::KeepOpen
        );
        // Grace timer expires without entering preview card -> closes
        assert_eq!(
            next_hover_bridge_action(
                Some(t0),
                false,
                false,
                false,
                t0 + Duration::from_millis(HOVER_BRIDGE_GRACE_MS + 5)
            ),
            HoverBridgeAction::CloseNow
        );
        // Keyboard-pinned preview stays open even when mouse rests outside both windows
        assert_eq!(
            next_hover_bridge_action(None, true, false, false, t0 + Duration::from_secs(5)),
            HoverBridgeAction::KeepOpen
        );
        // Leaving preview directly into desktop arms the grace timer
        let t_leave = t0 + Duration::from_secs(2);
        assert_eq!(
            next_hover_bridge_action(None, false, false, false, t_leave),
            HoverBridgeAction::ArmGraceTimer(t_leave)
        );
    }

    #[test]
    fn tray_retry_state_backs_off_up_to_six_attempts_and_resets_on_success() {
        let mut retry = TrayRetryState::new();
        let mut now = Instant::now();

        // First observation arms the initial 1s backoff.
        assert!(!retry.should_retry(now));
        for &delay_secs in TRAY_RETRY_BACKOFF_SECS {
            assert!(!retry.should_retry(now + Duration::from_millis(delay_secs * 1000 - 1)));
            now += Duration::from_secs(delay_secs);
            assert!(retry.should_retry(now));
            retry.record_attempt(now, false);
        }

        // After 6 failed retries, stops retrying automatically.
        assert!(!retry.should_retry(now + Duration::from_secs(3600)));

        // Reset restores full backoff budget.
        retry.reset();
        assert!(!retry.should_retry(now));
        now += Duration::from_secs(1);
        assert!(retry.should_retry(now));
        retry.record_attempt(now, true);
        assert_eq!(retry.attempts, 0);
    }

    #[test]
    fn fullscreen_capsule_action_hides_and_restores_docked_capsule_cleanly() {
        // Active fullscreen hides idle docked capsule.
        assert_eq!(
            evaluate_fullscreen_capsule_action(
                true,
                WindowBlurBehavior::DockRightCapsule,
                true,
                false,
                true,
            ),
            FullscreenCapsuleAction::HideCapsule
        );
        // Active fullscreen never hides an expanded non-capsule panel.
        assert_eq!(
            evaluate_fullscreen_capsule_action(
                true,
                WindowBlurBehavior::DockRightCapsule,
                false,
                false,
                true,
            ),
            FullscreenCapsuleAction::None
        );
        // Exiting fullscreen restores a previously hidden capsule.
        assert_eq!(
            evaluate_fullscreen_capsule_action(
                true,
                WindowBlurBehavior::DockRightCapsule,
                false,
                true,
                false,
            ),
            FullscreenCapsuleAction::RestoreCapsule
        );
        // Turning off the setting while hidden immediately restores the capsule.
        assert_eq!(
            evaluate_fullscreen_capsule_action(
                false,
                WindowBlurBehavior::DockRightCapsule,
                false,
                true,
                true,
            ),
            FullscreenCapsuleAction::RestoreCapsule
        );
        // AutoHide blur mode does not spawn a capsule.
        assert_eq!(
            evaluate_fullscreen_capsule_action(
                true,
                WindowBlurBehavior::AutoHide,
                false,
                true,
                false,
            ),
            FullscreenCapsuleAction::None
        );
    }
}
