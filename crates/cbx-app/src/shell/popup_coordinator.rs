//! Pooled hover-preview popup positioning, Safe Hover Triangle corridor coordination,
//! custom GPUI tray menu lifecycle, tray backoff recovery, fullscreen capsule auto-hide,
//! and independent desktop pin-sticker windows.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cbx_model::{
    AppConfig, AppWindowRole, ClipItemId, ClipKind, HoverPopupPlacement, SmartSubtype, TrayAction,
    WindowBlurBehavior,
};
use cbx_shell_fsm::{
    FullscreenCapsuleAction, HoverBridgeAction, HoverPopupLayoutInput, PanelFocusMode,
    compute_hover_card_screen_rect, estimate_hover_popup_on_left,
    evaluate_fullscreen_capsule_action, next_hover_bridge_action,
};
use cbx_ui_primitives::is_blind_dragging;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyWindowHandle, App, AppContext, Bounds, Entity, WindowBounds, WindowKind, WindowOptions,
    point, px, size,
};

use crate::history::HoverPreviewRequest;
use crate::history::preview::PreparedPreview;
use crate::image_registry::release_gpu_image;
use crate::platform_bridge::{
    apply_borderless_window_chrome, hover_popup_canvas_size, hover_popup_shadow_margin,
    resolve_window_role_app_id, restore_borderless_window_decorations, window_shadow_margin,
};
use crate::runtime::UiEvent;
use crate::shell::effect_executor::{
    MainWindowShowAction, bump_effect_gen, compute_initial_tray_menu_bounds,
    compute_logical_popup_bounds, schedule_hover_popup_hide, schedule_main_window_placement,
    schedule_pin_sticker_window_config, schedule_transient_tray_popup_config,
};
use crate::shell::hover_preview::{
    HOVER_CARD_GAP, HOVER_POPUP_CANVAS_HEIGHT, HOVER_POPUP_CANVAS_WIDTH, HoverPreviewPopupView,
    HoverPreviewSpec, compute_spec_geometry_for_scale,
};
use crate::shell::pin_sticker::{
    PinStickerPayload, PinStickerView, compute_pin_base_size, decode_sticker_data_uri_image,
    next_cascade_offset, pin_window_total_size, scale_pin_base_size_for_ui_scale,
};
use crate::shell::tray_menu::{TRAY_MENU_HEIGHT, TRAY_MENU_WIDTH, TrayMenuCommand, TrayMenuView};
use crate::shell::{
    FloatingStage, HOVER_OPEN_DEBOUNCE_MS, HOVER_SCRUB_COALESCE_MS, ShellController,
};
use crate::t;

/// Minimum interval between `is_fullscreen_app_active()` probes to keep standby polling cheap.
const FULLSCREEN_CHECK_INTERVAL_MS: u64 = 500;

impl ShellController {
    /// Reconciles `cfg.show_tray_icon` and runs bounded exponential-backoff recovery when startup
    /// tray registration failed while the OS desktop notification area was still initializing.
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

    /// Automatically hides the docked mini-capsule while a fullscreen game or video owns the
    /// screen and restores it once the fullscreen session ends.
    pub(super) fn sync_fullscreen_capsule_visibility(
        &mut self,
        cfg: &AppConfig,
        now: Instant,
        cx: &mut App,
    ) {
        let is_capsule_idle = !self.main_window_hidden
            && self
                .active_window
                .as_ref()
                .is_some_and(|(_, view)| view.read(cx).is_quiet_capsule_idle());

        let effective_blur = crate::platform_bridge::effective_blur_behavior(cfg);
        if !self.capsule_hidden_for_fullscreen
            && (!cfg.hide_capsule_in_fullscreen
                || effective_blur != WindowBlurBehavior::DockRightCapsule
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
            && effective_blur == WindowBlurBehavior::DockRightCapsule
        {
            self.runtime
                .platform
                .window_focus
                .is_fullscreen_app_active()
        } else {
            false
        };

        match evaluate_fullscreen_capsule_action(
            cfg.hide_capsule_in_fullscreen,
            effective_blur,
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
                self.restore_capsule_from_fullscreen(cx);
            }
        }
    }

    /// Silently restores the docked mini-capsule in-place without expanding to `FullPanel` or
    /// stealing OS foreground focus after a fullscreen session or screen-capture overlay exits.
    pub(super) fn restore_capsule_from_fullscreen(&mut self, cx: &mut App) {
        self.capsule_hidden_for_fullscreen = false;
        self.close_hover_preview(cx);
        self.close_external_context_menu(cx);
        self.runtime
            .platform
            .input
            .set_passive_overlay_key_capture(false);
        self.panel_focus_mode = PanelFocusMode::PassiveOverlay;
        self.passive_anchor_target = None;
        self.last_window_focused = false;
        self.awaiting_initial_focus = false;
        self.panel_opened_at = None;
        self.blur_started_at = None;
        self.suppress_focus_expand_until = Some(Instant::now() + Duration::from_millis(600));

        if let Some((handle, view)) = self.active_window.as_ref().cloned() {
            let cursor_pos = self.runtime.platform.display.cursor_screen_pos();
            let hide_capture = self.runtime.snapshot_config().hide_from_screen_capture;
            let platform = Arc::clone(&self.runtime.platform);
            let mut capsule_bounds = None;
            let alive = handle
                .update(cx, |_, window, cx| {
                    platform.window_frame.remember_main_window();
                    let _ = platform
                        .window_frame
                        .set_main_window_capture_protection(hide_capture);
                    let was_hidden = self.main_window_hidden;
                    capsule_bounds = view.update(cx, |ws, cx| {
                        if was_hidden {
                            ws.history_snapshot_dirty = true;
                        }
                        ws.prepare_silent_capsule_restore(cursor_pos, window, cx)
                    });
                })
                .is_ok();
            if alive {
                self.main_window_hidden = false;
                self.pending_open_standby = false;
                schedule_main_window_placement(
                    &self.window_bounds_gen,
                    &self.window_focus_gen,
                    capsule_bounds,
                    Some(MainWindowShowAction::ShowNoActivate { keep_topmost: true }),
                    cx,
                );
                return;
            }
            self.active_window = None;
            self.main_window_hidden = false;
            self.runtime.platform.window_frame.reset_main_window();
        }

        self.park_initial_capsule_standby(cx);
    }

    pub(super) fn close_tray_menu(&mut self, cx: &mut App) {
        let _ = bump_effect_gen(&self.tray_menu_gen);
        self.tray_menu_opening = false;
        if let Some((handle, _)) = self.tray_menu_window.take() {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        }
        self.runtime.platform.window_focus.reset_tray_popup_window();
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
                let is_full_visible_and_active = !self.main_window_hidden
                    && (self.last_window_focused || self.awaiting_initial_focus)
                    && self
                        .active_window
                        .as_ref()
                        .is_some_and(|(_, view)| view.read(cx).stage == FloatingStage::FullPanel);
                if is_full_visible_and_active {
                    self.dismiss_panel_explicitly(360, cx);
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
                    .push_toast(t!("toast.ignore_next_copy_armed").into_owned());
                self.runtime.notify_ui(UiEvent::HistoryUpdated);
            }
            TrayAction::OpenSettings => {
                self.show_settings_inline(cx);
            }
            TrayAction::Quit => {
                self.runtime.request_daemon_quit();
                self.shutdown_and_quit(cx);
            }
        }
    }

    pub(super) fn is_pointer_over_hover_preview(&self, cx: &App) -> bool {
        if !self.hover_preview_visible {
            return false;
        }
        if self
            .hover_preview_window
            .as_ref()
            .is_some_and(|(_, view)| view.read(cx).is_resize_guard_active())
        {
            return true;
        }
        if let Some(over) = self
            .runtime
            .platform
            .window_focus
            .is_cursor_over_hover_preview()
        {
            return over;
        }
        self.hover_preview_window
            .as_ref()
            .is_some_and(|(_, view)| view.read(cx).is_pointer_inside())
    }

    /// Hides the pooled hover preview popup without destroying its OS window or GPU swapchain
    /// when native visual bounds are active so hovering the next row displays instantaneously.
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
            if self.hover_preview_opening {
                let _ = bump_effect_gen(&self.hover_op_gen);
            }
            return;
        }
        self.hover_preview_visible = false;
        if self
            .runtime
            .platform
            .window_frame
            .main_window_visual_rect()
            .is_some()
        {
            schedule_hover_popup_hide(&self.hover_op_gen, cx);
        } else {
            let _ = bump_effect_gen(&self.hover_op_gen);
            if let Some((handle, _)) = self.hover_preview_window.take() {
                let _ = handle.update(cx, |_, window, _| {
                    window.remove_window();
                });
            }
            self.runtime
                .platform
                .window_focus
                .reset_hover_preview_window();
        }
    }

    /// Scrubs cached preview text, vault metadata, and GPU image textures held by the pooled
    /// hidden hover preview window without destroying its OS window handle.
    pub(super) fn scrub_pooled_hover_preview_for_standby_or_lock(&mut self, cx: &mut App) {
        if let Some((handle, view)) = &self.hover_preview_window {
            let view = view.clone();
            let _ = handle.update(cx, |_, window, cx| {
                if let Some(img) = view.update(cx, |v, cx| v.clear_for_standby_or_lock(window, cx))
                {
                    release_gpu_image(img, Some(window), cx);
                }
                self.runtime.flush_evicted_gpu_images(Some(window), cx);
            });
        }
    }

    /// Immediately hides and scrubs all auxiliary popups (hover preview and external context
    /// menu) whenever the vault locks so no decrypted metadata or preview stays resident.
    pub(super) fn on_vault_locked_cleanup(&mut self, cx: &mut App) {
        self.last_vault_unlocked = false;
        self.close_hover_preview(cx);
        self.scrub_pooled_hover_preview_for_standby_or_lock(cx);
        self.close_external_context_menu(cx);
    }

    /// Triggers vault popup cleanup on unlock->lock edge transitions or whenever a pooled hover
    /// preview still retains vault metadata while the vault is locked, without disturbing ordinary
    /// clipboard previews during normal locked-vault browsing.
    pub(super) fn sync_vault_lock_transition(&mut self, currently_unlocked: bool, cx: &mut App) {
        let locked_edge = self.last_vault_unlocked && !currently_unlocked;
        let stale_vault_hover = !currently_unlocked
            && self
                .hover_preview_window
                .as_ref()
                .is_some_and(|(_, view)| view.read(cx).holds_vault_content());
        if locked_edge || stale_vault_hover {
            self.on_vault_locked_cleanup(cx);
        } else {
            self.last_vault_unlocked = currently_unlocked;
        }
    }

    /// Permanently tears down the cached hover preview popup window on exit or deep standby.
    pub(super) fn destroy_hover_preview(&mut self, cx: &mut App) {
        let _ = bump_effect_gen(&self.hover_op_gen);
        self.hover_preview_opening = false;
        self.hover_preview_active_target = None;
        self.hover_preview_last_req = None;
        self.hover_preview_pending = None;
        self.hover_preview_aim_deferred = false;
        self.hover_preview_leave_at = None;
        self.hover_preview_keyboard_pinned = false;
        self.hover_preview_visible = false;
        self.hover_aim.clear();
        if let Some((handle, view)) = self.hover_preview_window.take() {
            let _ = handle.update(cx, |_, window, cx| {
                if let Some(img) = view.update(cx, |v, cx| v.clear_for_standby_or_lock(window, cx))
                {
                    release_gpu_image(img, Some(window), cx);
                }
                window.remove_window();
            });
        }
        self.runtime
            .platform
            .window_focus
            .reset_hover_preview_window();
    }

    pub(super) fn request_hover_preview(
        &mut self,
        req_opt: Option<HoverPreviewRequest>,
        cx: &mut App,
    ) {
        if self.context_popup_window.is_some()
            || self.context_popup_opening
            || self.context_hover_tracker.is_active()
        {
            self.hover_preview_pending = None;
            self.hover_preview_aim_deferred = false;
            let next_hover = req_opt.filter(|r| !r.immediate);
            self.context_hovered_preview_req = next_hover;
            if let Some(req) = next_hover
                && !self.context_popup_opening
            {
                let cursor_pos = self.runtime.platform.display.cursor_screen_pos();
                let over_popup = self
                    .runtime
                    .platform
                    .window_focus
                    .is_cursor_over_tray_menu()
                    .or_else(|| {
                        self.context_hover_tracker
                            .is_cursor_over_menu_card(cursor_pos)
                    })
                    .unwrap_or(false);
                if let Some(cbx_shell_fsm::ExternalContextHoverAction::DismissAndPreviewRow {
                    target_row,
                }) = self.context_hover_tracker.observe_and_decide(
                    Some(req.row_index),
                    over_popup,
                    cursor_pos,
                    Instant::now(),
                ) {
                    self.dismiss_context_menu_and_switch_hover(target_row, cx);
                }
            }
            return;
        }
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
                    let cursor = self.runtime.platform.display.cursor_screen_pos();
                    // Safe Hover Triangle corridor: defer switching rows while the pointer travels
                    // diagonally toward the active preview card.
                    if self.hover_preview_active_target != Some(req.target)
                        && self.hover_aim.should_defer_row_switch(cursor, now)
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
                if self.hover_preview_aim_deferred {
                    self.hover_preview_pending = None;
                    self.hover_preview_aim_deferred = false;
                }
            } else if let Some(cur_pos) = self.runtime.platform.display.cursor_screen_pos() {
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
            if self.hover_preview_opening {
                let _ = bump_effect_gen(&self.hover_op_gen);
            }
            return;
        }
        let over_preview = self.is_pointer_over_hover_preview(cx);
        if over_preview {
            self.hover_preview_leave_at = None;
            self.hover_preview_keyboard_pinned = false;
            return;
        }
        let over_main = self
            .runtime
            .platform
            .window_focus
            .is_cursor_over_main_window()
            .unwrap_or(true);
        let action = next_hover_bridge_action(
            self.hover_preview_leave_at,
            self.hover_preview_keyboard_pinned,
            over_preview,
            over_main,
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
        if self.tray_menu_window.is_some()
            || self.context_popup_window.is_some()
            || self.context_popup_opening
        {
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

        let active_zoom_steps = if self.hover_preview_visible {
            self.hover_preview_window
                .as_ref()
                .map_or(0, |(_, view)| view.read(cx).current_zoom_steps())
        } else {
            0
        };
        let global_ui_scale = self.runtime.snapshot_config().ui_scale_factor();
        let geom = compute_spec_geometry_for_scale(&content, global_ui_scale, active_zoom_steps);
        let platform = Arc::clone(&self.runtime.platform);
        let main_rect_opt = platform.window_frame.main_window_visual_rect();
        let work_area_opt = platform.display.main_window_monitor_work_area();

        let row_center_y = if let Some((_, main_t, _, main_b)) = main_rect_opt {
            let computed = main_t + (req.row_visual_center_y * scale).round() as i32;
            computed.clamp(main_t + 20, (main_b - 20).max(main_t + 20))
        } else {
            platform.display.cursor_screen_y().unwrap_or(300)
        };

        let (canvas_w, canvas_h) = hover_popup_canvas_size(
            geom.card_w,
            geom.card_h,
            HOVER_POPUP_CANVAS_WIDTH,
            HOVER_POPUP_CANVAS_HEIGHT,
        );
        let hover_shadow = hover_popup_shadow_margin();
        let placement = HoverPopupPlacement {
            phys_canvas_w: (canvas_w * scale).round() as i32,
            phys_canvas_h: (canvas_h * scale).round() as i32,
            phys_card_w: (geom.card_w * scale).round() as i32,
            phys_card_h: (geom.card_h * scale).round() as i32,
            phys_card_radius: (geom.card_radius * scale).round() as i32,
            phys_shadow_margin: (hover_shadow * scale).round() as i32,
            phys_row_center_y: row_center_y,
            gap_phys: (HOVER_CARD_GAP * scale).round() as i32,
        };
        let layout_input = HoverPopupLayoutInput::from(placement);

        let pad = hover_shadow * 2.0;
        let total_w = canvas_w + pad;
        let total_h = canvas_h + pad;

        if let Some((handle, view)) = self.hover_preview_window.as_ref().cloned() {
            let animate_entrance = !self.hover_preview_visible;
            let on_left = if let Some(main_rect) = main_rect_opt {
                estimate_hover_popup_on_left(main_rect, work_area_opt, layout_input)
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
                    let (gen_cell, token) = bump_effect_gen(&self.hover_op_gen);
                    let handle_async = handle;
                    let view_async = view;
                    let plat_async = Arc::clone(&platform);
                    cx.spawn(async move |cx| {
                        if gen_cell.get() != token {
                            return;
                        }
                        let actual_on_left = plat_async
                            .window_focus
                            .position_hover_preview_popup(placement);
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
                        work_area_opt,
                        layout_input,
                        on_left,
                    );
                    self.hover_aim.set_target_card(
                        card_rect,
                        platform.display.cursor_screen_pos(),
                        now,
                    );
                }
                return;
            }
            self.hover_preview_window = None;
            self.hover_preview_visible = false;
            platform.window_focus.reset_hover_preview_window();
        }

        if self.hover_preview_opening {
            self.hover_preview_pending = Some((req, Instant::now()));
            return;
        }
        self.hover_preview_opening = true;

        let (bounds, initial_on_left) =
            if let Some((main_l, main_t, main_r, main_b)) = main_rect_opt {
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
                        point(px(vis_x - hover_shadow), px(vis_y - hover_shadow)),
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
                    WindowBounds::centered(None, size(px(total_w), px(total_h)), cx),
                    true,
                )
            };

        let compositor = cx.compositor_name();
        let options = apply_borderless_window_chrome(
            WindowOptions {
                window_bounds: Some(bounds),
                app_id: resolve_window_role_app_id(compositor, AppWindowRole::HoverPreview),
                focus: false,
                show: true,
                kind: WindowKind::PopUp,
                is_movable: false,
                is_resizable: false,
                is_minimizable: false,
                inactive_frame_interval: None,
                ..Default::default()
            },
            compositor,
        );

        let (gen_cell, open_token) = bump_effect_gen(&self.hover_op_gen);
        let runtime = Rc::clone(&self.runtime);
        let hover_op_gen = Rc::clone(&self.hover_op_gen);
        let plat_register = Arc::clone(&platform);
        let built_view_slot: Rc<RefCell<Option<Entity<HoverPreviewPopupView>>>> =
            Rc::new(RefCell::new(None));
        let built_view_capture = Rc::clone(&built_view_slot);
        let initial_spec = HoverPreviewSpec {
            content,
            geometry: geom,
            opened_on_left: initial_on_left,
            anchor_row_center_y: row_center_y,
        };
        cbx_ui_primitives::ensure_embedded_fonts_registered(cx);
        let open_task = cx.open_window(options, move |window, cx| {
            restore_borderless_window_decorations(window, cx.compositor_name());
            plat_register.window_focus.register_hover_preview_window();
            let view = cx.new(|cx| {
                HoverPreviewPopupView::new(runtime, initial_spec, hover_op_gen, window, cx)
            });
            *built_view_capture.borrow_mut() = Some(view.clone());
            cx.new(|cx| {
                gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
            })
        });

        let weak_ctrl = self.weak_self.clone();
        cx.spawn(async move |cx| {
            let opened = open_task.await;
            let built_view = built_view_slot.borrow_mut().take();
            cx.update(|cx| {
                let Some(ctrl) = weak_ctrl.upgrade() else {
                    if let Ok(handle) = opened {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                    }
                    return;
                };
                let mut shell = ctrl.borrow_mut();
                shell.hover_preview_opening = false;
                if let (Ok(handle), Some(view)) = (opened, built_view) {
                    let any_handle: AnyWindowHandle = handle.into();
                    if gen_cell.get() != open_token
                        || shell.main_window_hidden
                        || shell.context_popup_window.is_some()
                        || shell.context_popup_opening
                        || shell.tray_menu_window.is_some()
                    {
                        let _ = any_handle.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                        platform.window_focus.reset_hover_preview_window();
                        return;
                    }
                    let live_main_rect = platform.window_frame.main_window_visual_rect();
                    let live_work_area = platform.display.main_window_monitor_work_area();
                    let effective_on_left = if let Some(main_rect) = live_main_rect {
                        let predicted_on_left =
                            estimate_hover_popup_on_left(main_rect, live_work_area, layout_input);
                        if predicted_on_left != initial_on_left {
                            let _ = any_handle.update(cx, |_, _, cx| {
                                view.update(cx, |v, cx| {
                                    v.set_opened_on_left(predicted_on_left, cx)
                                });
                            });
                        }
                        let (pos_gen, pos_token) = bump_effect_gen(&shell.hover_op_gen);
                        let handle_async = any_handle;
                        let view_async = view.clone();
                        let plat_async = Arc::clone(&platform);
                        cx.spawn(async move |cx| {
                            if pos_gen.get() != pos_token {
                                return;
                            }
                            let actual_on_left = plat_async
                                .window_focus
                                .position_hover_preview_popup(placement);
                            if actual_on_left != predicted_on_left {
                                let _ = handle_async.update(cx, |_, _, cx| {
                                    view_async.update(cx, |v, cx| {
                                        v.set_opened_on_left(actual_on_left, cx)
                                    });
                                });
                            }
                        })
                        .detach();
                        predicted_on_left
                    } else {
                        initial_on_left
                    };
                    let now = Instant::now();
                    shell.hover_preview_window = Some((any_handle, view));
                    shell.hover_preview_visible = true;
                    shell.hover_preview_active_target = Some(req.target);
                    shell.hover_preview_last_req = Some(req);
                    shell.hover_preview_last_shown_at = Some(now);
                    shell.hover_preview_aim_deferred = false;
                    if let Some(main_rect) = live_main_rect {
                        let card_rect = compute_hover_card_screen_rect(
                            main_rect,
                            live_work_area,
                            layout_input,
                            effective_on_left,
                        );
                        shell.hover_aim.set_target_card(
                            card_rect,
                            platform.display.cursor_screen_pos(),
                            now,
                        );
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn open_tray_menu(&mut self, anchor_x: i32, anchor_y: i32, cx: &mut App) {
        self.close_hover_preview(cx);
        self.close_tray_menu(cx);
        self.tray_menu_opening = true;

        let pad = window_shadow_margin() * 2.0;
        let platform = Arc::clone(&self.runtime.platform);
        let work_area = platform
            .display
            .cursor_monitor_work_area()
            .or_else(|| platform.display.main_window_monitor_work_area());
        let scale_est = self.estimated_target_scale(work_area, cx);
        let bounds = compute_initial_tray_menu_bounds(anchor_x, anchor_y, work_area, scale_est)
            .map(WindowBounds::Windowed)
            .unwrap_or_else(|| {
                WindowBounds::centered(
                    None,
                    size(px(TRAY_MENU_WIDTH + pad), px(TRAY_MENU_HEIGHT + pad)),
                    cx,
                )
            });
        let compositor = cx.compositor_name();
        let options = apply_borderless_window_chrome(
            WindowOptions {
                window_bounds: Some(bounds),
                app_id: resolve_window_role_app_id(compositor, AppWindowRole::TrayMenu),
                focus: true,
                show: true,
                kind: WindowKind::PopUp,
                is_movable: false,
                is_resizable: false,
                is_minimizable: false,
                ..Default::default()
            },
            compositor,
        );

        let (tray_gen, tray_token) = bump_effect_gen(&self.tray_menu_gen);
        let runtime = Rc::clone(&self.runtime);
        let tx = self.tray_menu_tx.clone();
        let wake_tray = Rc::clone(&self.wake_drain);
        let plat_register = Arc::clone(&platform);
        cbx_ui_primitives::ensure_embedded_fonts_registered(cx);
        let open_task = cx.open_window(options, move |window, cx| {
            restore_borderless_window_decorations(window, cx.compositor_name());
            plat_register.window_focus.register_tray_popup_window();
            let scale = window.scale_factor();
            let phys_w = (TRAY_MENU_WIDTH * scale).round() as i32;
            let phys_h = (TRAY_MENU_HEIGHT * scale).round() as i32;
            let phys_margin = (window_shadow_margin() * scale).round() as i32;
            schedule_transient_tray_popup_config(
                anchor_x,
                anchor_y,
                phys_w,
                phys_h,
                phys_margin,
                cx,
            );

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

        let weak_ctrl = self.weak_self.clone();
        cx.spawn(async move |cx| {
            let opened = open_task.await;
            cx.update(|cx| {
                let Some(ctrl) = weak_ctrl.upgrade() else {
                    if let Ok(handle) = opened {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                    }
                    return;
                };
                let mut shell = ctrl.borrow_mut();
                if tray_gen.get() != tray_token {
                    if let Ok(handle) = opened {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                    }
                    return;
                }
                shell.tray_menu_opening = false;
                match opened {
                    Ok(handle) => {
                        shell.last_any_mouse_down = platform.input.is_any_mouse_button_down();
                        shell.tray_menu_window = Some((handle.into(), Instant::now()));
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to open custom tray context menu");
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn open_pin_sticker(&mut self, item_id: ClipItemId, cx: &mut App) {
        self.close_hover_preview(cx);
        let Ok(item) = self.runtime.engine.load_cold_clip(item_id) else {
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
            match decode_sticker_data_uri_image(&item) {
                Some((img, w, h)) => (Some(img), (w, h)),
                None => (None, (0, 0)),
            }
        } else {
            (None, (0, 0))
        };

        let (raw_w, raw_h) = compute_pin_base_size(&item, &prepared, image_dims);
        let ui_scale = self.runtime.snapshot_config().ui_scale_factor();
        let (base_w, base_h) = scale_pin_base_size_for_ui_scale(raw_w, raw_h, ui_scale);
        let (total_w, total_h) = pin_window_total_size(base_w, base_h);

        let sticker_id = self.pin_sticker_seq;
        self.pin_sticker_seq = self.pin_sticker_seq.wrapping_add(1);
        let (dx, dy) = next_cascade_offset(sticker_id);

        let active_display_id = self.active_window.as_ref().and_then(|(handle, _)| {
            handle
                .update(cx, |_, window, cx| window.display(cx).map(|d| d.id()))
                .ok()
                .flatten()
        });
        let base_bounds = WindowBounds::centered(active_display_id, size(total_w, total_h), cx);
        let cascaded_bounds = match base_bounds {
            WindowBounds::Windowed(b) => WindowBounds::Windowed(Bounds::new(
                point(b.origin.x + px(dx), b.origin.y + px(dy)),
                b.size,
            )),
            other => other,
        };

        let compositor = cx.compositor_name();
        let options = apply_borderless_window_chrome(
            WindowOptions {
                window_bounds: Some(cascaded_bounds),
                app_id: resolve_window_role_app_id(compositor, AppWindowRole::PinSticker),
                focus: true,
                show: true,
                kind: WindowKind::PopUp,
                is_movable: true,
                is_resizable: false,
                is_minimizable: false,
                ..Default::default()
            },
            compositor,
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
        let built_view_slot: Rc<RefCell<Option<Entity<PinStickerView>>>> =
            Rc::new(RefCell::new(None));
        let built_view_capture = Rc::clone(&built_view_slot);

        cbx_ui_primitives::ensure_embedded_fonts_registered(cx);
        let open_task = cx.open_window(options, move |window, cx| {
            restore_borderless_window_decorations(window, cx.compositor_name());
            schedule_pin_sticker_window_config(cx);
            let on_close = Rc::new(move |sid: u64, _cx: &mut App| {
                let _ = close_tx.send(sid);
                wake();
            });
            let view = cx.new(|cx| PinStickerView::new(runtime, payload, on_close, window, cx));
            *built_view_capture.borrow_mut() = Some(view.clone());
            cx.new(|cx| {
                gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
            })
        });

        let weak_ctrl = self.weak_self.clone();
        cx.spawn(async move |cx| {
            let opened = open_task.await;
            let built_view = built_view_slot.borrow_mut().take();
            cx.update(|cx| {
                let Some(ctrl) = weak_ctrl.upgrade() else {
                    if let Ok(handle) = opened {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                    }
                    return;
                };
                let mut shell = ctrl.borrow_mut();
                match (opened, built_view) {
                    (Ok(handle), Some(view)) => {
                        shell.pin_stickers.push((sticker_id, handle.into(), view));
                        schedule_pin_sticker_window_config(cx);
                        if shell.runtime.snapshot_config().pin_hide_panel_after_pin {
                            shell.handle_after_paste(cx);
                        }
                    }
                    (Err(err), _) => {
                        tracing::warn!(error = %err, "failed to open pinned desktop sticker window");
                    }
                    (Ok(_), None) => {}
                }
            });
        })
        .detach();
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

    /// Re-syncs all open desktop pin stickers from storage when history or background OCR updates.
    pub(super) fn refresh_pin_stickers_from_storage(&mut self, cx: &mut App) {
        if self.pin_stickers.is_empty() {
            return;
        }
        let runtime = Rc::clone(&self.runtime);
        self.pin_stickers.retain(|(_, handle, view)| {
            let item_id = view.read(cx).item_id();
            let Ok(latest) = runtime.engine.load_cold_clip(item_id) else {
                return handle.update(cx, |_, _, _| {}).is_ok();
            };
            let view = view.clone();
            handle
                .update(cx, |_, window, cx| {
                    view.update(cx, |v, cx| {
                        let _ = v.refresh_from_item(latest, window, cx);
                    });
                })
                .is_ok()
        });
    }

    pub(super) fn close_all_pin_stickers(&mut self, cx: &mut App) {
        for (_, handle, view) in self.pin_stickers.drain(..) {
            let _ = handle.update(cx, |_, window, cx| {
                view.update(cx, |v, cx| v.release_gpu_resources(Some(window), cx));
                window.remove_window();
            });
        }
    }
}
