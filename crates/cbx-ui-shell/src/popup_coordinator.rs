//! Pooled hover-preview popup positioning, Safe Hover Triangle corridor coordination,
//! custom GPUI tray menu lifecycle, tray backoff recovery, fullscreen capsule auto-hide,
//! and independent desktop pin-sticker windows.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cbx_domain::{
    AppConfig, ClipItem, ClipItemId, ClipKind, SmartSubtype, TrayAction, WindowBlurBehavior,
    WindowRole,
};
use cbx_platform_shared::{FullscreenChange, NativeWindowHandle};
use cbx_shell_fsm::{
    FullscreenCapsuleAction, HOVER_BRIDGE_GRACE_MS, HoverBridgeAction, HoverPopupLayoutInput,
    evaluate_fullscreen_capsule_action, next_hover_bridge_action,
};
use cbx_ui_primitives::{UiScale, is_blind_dragging};
use gpui_kit::{AnyWindowHandle, App, AppContext, Bounds, Entity, WindowBounds, point, px, size};

use crate::effect_executor::{
    MainWindowShowAction, PlacementSettled, bump_effect_gen, compute_initial_tray_menu_bounds,
    schedule_hover_popup_hide, schedule_main_window_placement, schedule_pin_sticker_window_bind,
    schedule_transient_tray_popup_config,
};
use crate::hover_preview::{
    HOVER_POPUP_CANVAS_HEIGHT, HOVER_POPUP_CANVAS_WIDTH, compute_spec_geometry_for_scale,
    hover_popup_placement, resolve_hover_zoom_steps_for_content,
};
use crate::pin_sticker::{
    PinStickerAdmission, PinStickerLoad, PinStickerPayload, PinStickerView, compute_pin_base_size,
    decode_sticker_data_uri_image, next_cascade_offset, pin_window_total_size,
    scale_pin_base_size_for_ui_scale,
};
use crate::popup_hover_open::HoverPreviewOpenCtx;
use crate::tray_menu::{TrayMenuCommand, TrayMenuView, tray_menu_scaled_size};
use crate::{
    FloatingStage, HOVER_OPEN_DEBOUNCE_MS, HOVER_SCRUB_COALESCE_MS, ShellAction, ShellController,
};
use cbx_config::t;
use cbx_ipc::host::UiEvent;
use cbx_ui_core::image_decode::load_image_for_tier_from_item_off_thread;
use cbx_ui_core::image_registry::{CachedGpuImage, ImagePreviewLoadTier, release_gpu_image};
use cbx_ui_core::platform_bridge::{
    bind_gpui_frame_window_role, bind_gpui_popup_window_role, extract_native_window_handle,
    hover_popup_canvas_size, hover_popup_shadow_margin, mount_borderless_window_root,
    window_options_for_role, window_shadow_margin,
};
use cbx_ui_history::HoverPreviewRequest;
use cbx_ui_history::preview::PreparedPreview;

struct LoadedPinSticker {
    item: ClipItem,
    prepared: PreparedPreview,
    image: Option<CachedGpuImage>,
    image_dims: (u32, u32),
    reusable_image: bool,
}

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
            if self.ports.control.has_tray() {
                self.close_tray_menu(cx);
                self.ports.control.destroy_tray();
            }
            self.tray_retry.reset();
            return;
        }

        if self.ports.control.has_tray() {
            self.tray_retry.reset();
            let ignore_armed = self.ports.capture().is_ignore_next_copy_armed();
            if ignore_armed != self.last_tray_ignore_next_armed {
                self.last_tray_ignore_next_armed = ignore_armed;
                self.ports.control.sync_tray_labels();
            }
            return;
        }

        if self.tray_retry.should_retry(now) {
            let ok = self.ports.control.ensure_tray_created();
            if ok {
                self.last_tray_ignore_next_armed = self.ports.capture().is_ignore_next_copy_armed();
            }
            self.tray_retry.record_attempt(now, ok);
        }
    }

    /// Subscribes to OS fullscreen notifications only when `hide_capsule_in_fullscreen` is enabled
    /// with the docked mini-capsule standby mode, and reconciles capsule visibility on state edges.
    pub(crate) fn sync_fullscreen_watch(&mut self, cfg: &AppConfig, cx: &mut App) {
        let effective_blur = cbx_ui_core::platform_bridge::effective_blur_behavior(cfg);
        let wanted = cfg.portable.hide_capsule_in_fullscreen
            && effective_blur == WindowBlurBehavior::DockRightCapsule;

        if !wanted {
            if self.fullscreen_watch_armed {
                let _ = self.ports.platform.window_focus.watch_fullscreen(None);
                self.fullscreen_watch_armed = false;
            }
            self.last_fullscreen_active = false;
            if self.capsule_hidden_for_fullscreen {
                self.apply_fullscreen_capsule_state(false, cfg, cx);
            }
            return;
        }

        if !self.fullscreen_watch_armed
            && let Some(remote_wake) = self.remote_wake.clone()
        {
            let tx = self.action_tx.clone();
            let installed = self
                .ports
                .platform
                .window_focus
                .watch_fullscreen(Some(Arc::new(move |change| {
                    if tx.send(ShellAction::FullscreenChanged(change)).is_ok() {
                        remote_wake();
                    }
                })));
            self.fullscreen_watch_armed = installed;
            self.last_fullscreen_active =
                self.ports.platform.window_focus.is_fullscreen_app_active();
        }

        self.apply_fullscreen_capsule_state(self.last_fullscreen_active, cfg, cx);
    }

    /// Handles an OS fullscreen transition event reported by the platform window-focus backend.
    pub(crate) fn on_fullscreen_changed(&mut self, change: FullscreenChange, cx: &mut App) {
        self.last_fullscreen_active = change.fullscreen;
        let cfg = self.ports.config().snapshot_config();
        self.apply_fullscreen_capsule_state(change.fullscreen, &cfg, cx);
    }

    /// Applies the pure fullscreen capsule visibility transition without periodic polling.
    pub(super) fn apply_fullscreen_capsule_state(
        &mut self,
        fullscreen_active: bool,
        cfg: &AppConfig,
        cx: &mut App,
    ) {
        let is_capsule_idle = !self.main_window_hidden
            && self
                .active_window
                .as_ref()
                .is_some_and(|(_, view)| view.read(cx).is_quiet_capsule_idle());
        let effective_blur = cbx_ui_core::platform_bridge::effective_blur_behavior(cfg);
        match evaluate_fullscreen_capsule_action(
            cfg.portable.hide_capsule_in_fullscreen,
            effective_blur,
            is_capsule_idle,
            self.capsule_hidden_for_fullscreen,
            fullscreen_active,
        ) {
            FullscreenCapsuleAction::None => {}
            FullscreenCapsuleAction::HideCapsule => {
                self.transition_machine(cbx_shell_fsm::ShellInput::FullscreenHidden);
                self.hide_panel(cx);
            }
            FullscreenCapsuleAction::RestoreCapsule => {
                self.restore_capsule_from_fullscreen(cx);
            }
        }
    }

    /// Silently restores the docked mini-capsule in-place without expanding to `FullPanel` or
    /// stealing OS foreground focus after a fullscreen session or screen-capture overlay exits.
    pub(super) fn restore_capsule_from_fullscreen(&mut self, cx: &mut App) {
        self.transition_machine(cbx_shell_fsm::ShellInput::FullscreenRestored);
        self.close_hover_preview(cx);
        self.close_external_context_menu(cx);
        self.run_input(cbx_shell_fsm::InputEvent::Hide, cx);
        self.awaiting_initial_focus = false;
        self.queue_focus(cbx_shell_fsm::FocusInput::PanelParked);
        self.suppress_focus_expand_until = Some(Instant::now() + Duration::from_millis(600));

        if let Some((handle, view)) = self.active_window.as_ref().cloned() {
            let cursor_pos = self.ports.platform.display.cursor_screen_pos();
            let hide_capture = self
                .ports
                .config()
                .snapshot_config()
                .portable
                .hide_from_screen_capture;
            let platform = Arc::clone(&self.ports.platform);
            let mut capsule_bounds = None;
            let mut refreshed_native = self.main_native_handle;
            let alive = handle
                .update(cx, |_, window, cx| {
                    if let Some(h) =
                        bind_gpui_frame_window_role(&platform, WindowRole::Main, window)
                    {
                        refreshed_native = Some(h);
                    }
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
                self.main_native_handle = refreshed_native;
                self.main_window_hidden = false;
                self.pending_open_standby = false;
                let settled_view = view.clone();
                let on_settled: Option<PlacementSettled> = view
                    .read(cx)
                    .capsule_placement_token()
                    .map(|token| -> PlacementSettled {
                        Box::new(move |cx: &mut App| {
                            settled_view.update(cx, |ws, cx| {
                                ws.finish_capsule_placement(token, cx);
                            });
                        })
                    });
                schedule_main_window_placement(
                    &self.window_bounds_gen,
                    &self.window_focus_gen,
                    capsule_bounds,
                    Some(MainWindowShowAction::ShowNoActivate {
                        keep_topmost: true,
                        passive_epoch: 0,
                        main_native_handle: self.main_native_handle,
                    }),
                    on_settled,
                    cx,
                );
                return;
            }
            self.active_window = None;
            self.main_window_hidden = false;
            self.unbind_main_window_handle();
        }

        self.park_initial_capsule_standby(cx);
    }

    pub(super) fn close_tray_menu(&mut self, cx: &mut App) {
        self.mark_focus_dirty();
        self.release_transient_popup_slot(cbx_shell_fsm::TransientPopupSlotKind::TrayMenu);
        let _ = bump_effect_gen(&self.tray_menu_gen);
        self.tray_menu_opening = false;
        if let Some((handle, _)) = self.tray_menu_window.take() {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        }
        self.unbind_tray_menu_handle();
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
                    && (self.focus.had_focus() || self.awaiting_initial_focus)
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
                let _ = self.ports.capture().toggle_pause();
                self.ports.shell().notify_ui(UiEvent::HistoryUpdated);
            }
            TrayAction::IgnoreNextCopy => {
                self.close_tray_menu(cx);
                self.ports.capture().ignore_next_copy();
                self.last_tray_ignore_next_armed = true;
                self.ports
                    .shell()
                    .push_toast(t!("toast.ignore_next_copy_armed").into_owned());
                self.ports.shell().notify_ui(UiEvent::HistoryUpdated);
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
        if self
            .hover_preview_window
            .as_ref()
            .is_some_and(|(_, view)| view.read(cx).is_resize_guard_active())
        {
            return true;
        }
        if let Some(over) = self
            .ports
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
            let _ = handle.update(cx, |_, window, cx| {
                if let Some(image) =
                    view.update(cx, |v, cx| v.clear_for_standby_or_lock(window, cx))
                {
                    release_gpu_image(image, Some(window), cx);
                }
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
            .ports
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
            self.unbind_hover_preview_handle();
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
        self.unbind_hover_preview_handle();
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
                let cursor_pos = self.ports.platform.display.cursor_screen_pos();
                let over_popup = self
                    .ports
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
                    let cursor = self.ports.platform.display.cursor_screen_pos();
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

    /// Returns the next one-shot deadline for opening or switching a pending hover preview card.
    pub(crate) fn hover_preview_pending_due(&self) -> Option<Instant> {
        let (_, queued_at) = self.hover_preview_pending?;
        if self.hover_preview_aim_deferred {
            return self.hover_aim.corridor_timeout_at();
        }
        let delay_ms = if self.hover_preview_visible {
            HOVER_SCRUB_COALESCE_MS
        } else {
            HOVER_OPEN_DEBOUNCE_MS
        };
        Some(queued_at + Duration::from_millis(delay_ms))
    }

    /// Returns the one-shot cross-gap leave grace deadline for the visible hover preview card.
    pub(crate) fn hover_preview_leave_due(&self) -> Option<Instant> {
        if !self.hover_preview_visible || self.hover_preview_keyboard_pinned {
            return None;
        }
        self.hover_preview_leave_at
            .map(|left| left + Duration::from_millis(HOVER_BRIDGE_GRACE_MS))
    }

    /// Handles pointer enter/leave notifications emitted directly by the hover preview popup view.
    pub(crate) fn on_hover_preview_pointer_changed(&mut self, inside: bool, cx: &mut App) {
        let now = Instant::now();
        if inside {
            self.hover_preview_leave_at = None;
            self.hover_preview_keyboard_pinned = false;
            if self.hover_preview_aim_deferred {
                self.hover_preview_pending = None;
                self.hover_preview_aim_deferred = false;
            }
        } else {
            self.evaluate_hover_preview_lifecycle(None, now, cx);
        }
    }

    /// Event- and deadline-driven lifecycle evaluator for hover preview open debounce, safe aim
    /// corridor protection, and cross-gap leave dismissal.
    pub(crate) fn evaluate_hover_preview_lifecycle(
        &mut self,
        cursor_override: Option<(i32, i32)>,
        now: Instant,
        cx: &mut App,
    ) {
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
            } else if let Some(cur_pos) =
                cursor_override.or_else(|| self.ports.platform.display.cursor_screen_pos())
            {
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
            .ports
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
            HoverBridgeAction::KeepOpen => {
                if over_main {
                    // Returning to the main panel cancels the pending leave deadline.
                    self.hover_preview_leave_at = None;
                }
            }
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
                        || !ws.workspace_is_slim(cx)
                    {
                        blocked = true;
                        return;
                    }
                    content_opt = ws
                        .update_history(cx, |h, cx| h.resolve_hover_preview_content(req.target, cx))
                        .flatten();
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

        let cfg = self.ports.config().snapshot_config();
        let active_zoom_steps = resolve_hover_zoom_steps_for_content(
            &content,
            cfg.window.hover_image_zoom_steps,
            cfg.window.hover_text_zoom_steps,
        );
        let global_ui_scale = UiScale::from_config(&cfg).factor();
        let geom = compute_spec_geometry_for_scale(&content, global_ui_scale, active_zoom_steps);
        let platform = Arc::clone(&self.ports.platform);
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
        let placement = hover_popup_placement(
            geom,
            (canvas_w, canvas_h),
            hover_shadow,
            row_center_y,
            scale,
        );
        let layout_input = HoverPopupLayoutInput::from(placement);

        let pad = hover_shadow * 2.0;
        let ctx = HoverPreviewOpenCtx {
            content,
            geom,
            placement,
            layout_input,
            row_center_y,
            scale,
            main_bounds_opt,
            main_rect_opt,
            work_area_opt,
            canvas_w,
            canvas_h,
            hover_shadow,
            total_w: canvas_w + pad,
            total_h: canvas_h + pad,
        };
        if self.try_update_existing_hover_preview(req, &ctx, cx) {
            return;
        }
        self.open_hover_preview_window(req, ctx, cx);
    }

    pub(super) fn open_tray_menu(&mut self, anchor_x: i32, anchor_y: i32, cx: &mut App) {
        self.close_hover_preview(cx);
        self.close_tray_menu(cx);
        self.claim_transient_popup_slot(cbx_shell_fsm::TransientPopupSlotKind::TrayMenu, cx);
        self.tray_menu_opening = true;

        let pad = window_shadow_margin() * 2.0;
        let ui_scale = self.ports.config().snapshot_config().ui_scale_factor();
        let (menu_w, menu_h) = tray_menu_scaled_size(ui_scale);
        let platform = Arc::clone(&self.ports.platform);
        let work_area = platform
            .display
            .cursor_monitor_work_area()
            .or_else(|| platform.display.main_window_monitor_work_area());
        let scale_est = self.estimated_target_scale(work_area, cx);
        let bounds =
            compute_initial_tray_menu_bounds(anchor_x, anchor_y, work_area, scale_est, ui_scale)
                .map(WindowBounds::Windowed)
                .unwrap_or_else(|| {
                    WindowBounds::centered(None, size(px(menu_w + pad), px(menu_h + pad)), cx)
                });
        let compositor = cx.compositor_name();
        let options = window_options_for_role(WindowRole::TrayMenu, bounds, true, compositor);

        let (tray_gen, tray_token) = bump_effect_gen(&self.tray_menu_gen);
        let tray_port: Rc<dyn cbx_ui_core::view_ports::TrayMenuPort> =
            Rc::clone(&self.ports.view_ports) as Rc<dyn cbx_ui_core::view_ports::TrayMenuPort>;
        let tx = self.tray_menu_tx.clone();
        let dismiss_tx = self.action_tx.clone();
        let act_tx = self.action_tx.clone();
        let wake_tray = Rc::clone(&self.wake_drain);
        let wake_dismiss = Rc::clone(&self.wake_drain);
        let wake_act = Rc::clone(&self.wake_drain);
        let plat_register = Arc::clone(&platform);
        let opened_native_slot: Rc<Cell<Option<NativeWindowHandle>>> = Rc::new(Cell::new(None));
        let opened_native_writer = Rc::clone(&opened_native_slot);
        cbx_ui_primitives::ensure_embedded_fonts_registered(cx);
        let open_task = crate::window_session::open_window(cx, options, move |window, cx| {
            opened_native_writer.set(bind_gpui_popup_window_role(
                &plat_register,
                WindowRole::TrayMenu,
                window,
            ));
            let scale = window.scale_factor();
            let phys_w = (menu_w * scale).round() as i32;
            let phys_h = (menu_h * scale).round() as i32;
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
                    tray_port,
                    Rc::new(move |act| {
                        let _ = tx.send(act);
                        wake_tray();
                    }),
                    Rc::new(move || {
                        let _ = dismiss_tx.send(crate::ShellAction::TrayMenuDismissed);
                        wake_dismiss();
                    }),
                    Rc::new(move || {
                        let _ = act_tx.send(crate::ShellAction::FocusFactsChanged);
                        wake_act();
                    }),
                    window,
                    cx,
                )
            });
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
                        let _ = any.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                    }
                    if let Some(h) = opened_native {
                        platform
                            .window_focus
                            .unbind_popup_window_role(WindowRole::TrayMenu, Some(h));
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
                    if let Some(h) = opened_native {
                        platform
                            .window_focus
                            .unbind_popup_window_role(WindowRole::TrayMenu, Some(h));
                    }
                    return;
                }
                shell.tray_menu_opening = false;
                match opened {
                    Ok(handle) => {
                        if let Some(h) = opened_native {
                            platform
                                .window_focus
                                .bind_popup_window_role(WindowRole::TrayMenu, h);
                        }
                        shell.tray_menu_native_handle = opened_native;
                        shell.tray_menu_window = Some((handle.into(), Instant::now()));
                        shell.mark_focus_dirty();
                    }
                    Err(err) => {
                        if let Some(h) = opened_native {
                            platform
                                .window_focus
                                .unbind_popup_window_role(WindowRole::TrayMenu, Some(h));
                        }
                        tracing::warn!(error = %err, "failed to open custom tray context menu");
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn open_pin_sticker(&mut self, item_id: ClipItemId, cx: &mut App) {
        self.close_hover_preview(cx);
        let (data, _, privacy) = self.ports.query().live_epochs();
        match self.pin_sticker_loads.enqueue(item_id, (data, privacy)) {
            PinStickerAdmission::Start(load) => self.spawn_pin_sticker_load(load, cx),
            PinStickerAdmission::Queued | PinStickerAdmission::Duplicate => {}
            PinStickerAdmission::Full => {
                self.ports
                    .shell()
                    .push_toast(t!("toast.pin_sticker_queue_full").into_owned());
                self.ports.shell().notify_ui(UiEvent::HistoryUpdated);
            }
        }
    }

    fn finish_pin_sticker_load(&mut self, load: PinStickerLoad, cx: &mut App) -> bool {
        let current = self.pin_sticker_loads.finish(load);
        if let Some(next) = self.pin_sticker_loads.start_next() {
            self.spawn_pin_sticker_load(next, cx);
        }
        current
    }

    fn spawn_pin_sticker_load(&self, load: PinStickerLoad, cx: &mut App) {
        let item_id = load.item;
        let (data_epoch, privacy_epoch) = load.epochs;
        let history = self.ports.query();
        let desktop = self.ports.desktop();
        let workspace = self.workspace_history(cx).map(|view| view.downgrade());
        let weak_ctrl = self.weak_self.clone();
        cx.spawn(async move |cx| {
            let query = Arc::clone(&history);
            let Some((item, prepared)) = cx
                .background_executor()
                .spawn(async move {
                    if !query.authorize_clip_access(item_id, data_epoch, privacy_epoch) {
                        return None;
                    }
                    let item = query.load_cold_clip(item_id).ok()?;
                    let prepared = PreparedPreview::from_item(&item);
                    Some((item, prepared))
                })
                .await
            else {
                if let Some(ctrl) = weak_ctrl.upgrade() {
                    cx.update(|cx| ctrl.borrow_mut().finish_pin_sticker_load(load, cx));
                }
                return;
            };
            let Some(ctrl) = weak_ctrl.upgrade() else {
                return;
            };
            if !ctrl.borrow().pin_sticker_loads.is_current(load)
                || !history.authorize_clip_access(item_id, data_epoch, privacy_epoch)
            {
                cx.update(|cx| ctrl.borrow_mut().finish_pin_sticker_load(load, cx));
                return;
            }
            let cached = cx.update(|cx| {
                let windows = cx.windows();
                let existing =
                    ctrl.borrow()
                        .pin_stickers
                        .iter()
                        .find_map(|(_, handle, _, view)| {
                            if windows.contains(handle) {
                                view.read(cx).reusable_image_for(&item, load.epochs)
                            } else {
                                None
                            }
                        });
                existing.or_else(|| {
                    workspace
                        .and_then(|view| view.upgrade())
                        .and_then(|view| view.read(cx).cached_full_image(&item))
                })
            });
            drop(ctrl);
            let query = Arc::clone(&history);
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let dims = (prepared.image_dims.0 as u32, prepared.image_dims.1 as u32);
                    let (image, image_dims, reusable_image) = if let Some((image, dims)) = cached {
                        (Some(image), dims, true)
                    } else if item.summary.kind == ClipKind::Image {
                        let full = load_image_for_tier_from_item_off_thread(
                            query.as_ref(),
                            desktop.as_ref(),
                            &item,
                            ImagePreviewLoadTier::FullResolutionOnDemand,
                        )
                        .map(|ready| {
                            let entry = ready.entry;
                            (entry.image, (entry.orig_w, entry.orig_h), entry.is_full_res)
                        });
                        match full {
                            Some((image, decoded_dims, reusable)) => {
                                let resolved = if dims.0 > 0 && dims.1 > 0 {
                                    dims
                                } else {
                                    decoded_dims
                                };
                                (Some(image), resolved, reusable)
                            }
                            None => (None, dims, false),
                        }
                    } else if item.summary.subtype == SmartSubtype::Base64 {
                        decode_sticker_data_uri_image(&item)
                            .map_or((None, (0, 0), false), |(image, w, h)| {
                                (Some(image), (w, h), true)
                            })
                    } else {
                        (None, (0, 0), false)
                    };
                    LoadedPinSticker {
                        item,
                        prepared,
                        image,
                        image_dims,
                        reusable_image,
                    }
                })
                .await;
            cx.update(|cx| {
                if let Some(ctrl) = weak_ctrl.upgrade() {
                    let mut shell = ctrl.borrow_mut();
                    if shell.pin_sticker_loads.is_current(load)
                        && history.authorize_clip_access(item_id, data_epoch, privacy_epoch)
                    {
                        shell.mount_pin_sticker(loaded, load, cx);
                    } else {
                        shell.finish_pin_sticker_load(load, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn mount_pin_sticker(&mut self, loaded: LoadedPinSticker, load: PinStickerLoad, cx: &mut App) {
        let LoadedPinSticker {
            item,
            prepared,
            image,
            image_dims,
            reusable_image,
        } = loaded;
        let epochs = load.epochs;
        let item_id = item.summary.id;
        let (raw_w, raw_h) = compute_pin_base_size(&item, &prepared, image_dims);
        let ui_scale = self.ports.config().snapshot_config().ui_scale_factor();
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
        let options =
            window_options_for_role(WindowRole::PinSticker, cascaded_bounds, true, compositor);

        let payload = PinStickerPayload {
            sticker_id,
            item: Rc::new(item),
            prepared: Rc::new(prepared),
            image,
            base_w,
            base_h,
        };

        let sticker_port: Rc<dyn cbx_ui_core::view_ports::PinStickerPort> =
            Rc::clone(&self.ports.view_ports) as Rc<dyn cbx_ui_core::view_ports::PinStickerPort>;
        let platform = Arc::clone(&self.ports.platform);
        let close_tx = self.pin_close_tx.clone();
        let wake = Rc::clone(&self.wake_drain);
        let built_view_slot: Rc<RefCell<Option<Entity<PinStickerView>>>> =
            Rc::new(RefCell::new(None));
        let built_view_capture = Rc::clone(&built_view_slot);
        let opened_native_slot: Rc<Cell<Option<NativeWindowHandle>>> = Rc::new(Cell::new(None));
        let opened_native_writer = Rc::clone(&opened_native_slot);
        let query = self.ports.query();
        let build_query = Arc::clone(&query);
        let weak_build_ctrl = self.weak_self.clone();

        cbx_ui_primitives::ensure_embedded_fonts_registered(cx);
        let open_task = crate::window_session::open_window(cx, options, move |window, cx| {
            let native = extract_native_window_handle(window);
            opened_native_writer.set(native);
            if !weak_build_ctrl.upgrade().is_some_and(|ctrl| {
                ctrl.try_borrow()
                    .is_ok_and(|shell| shell.pin_sticker_loads.is_current(load))
            }) || !build_query.authorize_clip_access(item_id, epochs.0, epochs.1)
            {
                struct EmptySticker;
                impl gpui_kit::Render for EmptySticker {
                    fn render(
                        &mut self,
                        _: &mut gpui_kit::Window,
                        _: &mut gpui_kit::Context<'_, Self>,
                    ) -> impl gpui_kit::IntoElement {
                        gpui_kit::div()
                    }
                }
                return mount_borderless_window_root(cx.new(|_| EmptySticker), 0.0, window, cx);
            }
            let on_close = Rc::new(move |sid: u64, _cx: &mut App| {
                let _ = close_tx.send(sid);
                wake();
            });
            let view = cx.new(|cx| {
                let mut view = PinStickerView::new(sticker_port, payload, on_close, window, cx);
                if reusable_image {
                    view.mark_reusable_image(epochs, image_dims);
                }
                view
            });
            *built_view_capture.borrow_mut() = Some(view.clone());
            mount_borderless_window_root(view, cbx_domain::LayoutSpec::WINDOW_RADIUS, window, cx)
        });

        let weak_ctrl = self.weak_self.clone();
        cx.spawn(async move |cx| {
            let opened = open_task.await;
            let built_view = built_view_slot.borrow_mut().take();
            let opened_native = opened_native_slot.get();
            cx.update(|cx| {
                let Some(ctrl) = weak_ctrl.upgrade() else {
                    if let Ok(handle) = opened {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, cx| {
                            if let Some(view) = built_view {
                                view.update(cx, |v, cx| v.release_gpu_resources(Some(window), cx));
                            }
                            window.remove_window();
                        });
                    }
                    if let Some(h) = opened_native {
                        platform
                            .window_frame
                            .unbind_window_role(WindowRole::PinSticker, Some(h));
                    }
                    return;
                };
                let mut shell = ctrl.borrow_mut();
                let allowed = shell.finish_pin_sticker_load(load, cx)
                    && query.authorize_clip_access(item_id, epochs.0, epochs.1);
                match (opened, built_view) {
                    (Ok(handle), Some(view)) if allowed => {
                        shell
                            .pin_stickers
                            .push((sticker_id, handle.into(), opened_native, view));
                        schedule_pin_sticker_window_bind(opened_native, cx);
                        if shell.ports.config().snapshot_config().portable.pin_hide_panel_after_pin {
                            shell.handle_after_paste(cx);
                        }
                    }
                    (Err(err), _) => {
                        if let Some(h) = opened_native {
                            platform
                                .window_frame
                                .unbind_window_role(WindowRole::PinSticker, Some(h));
                        }
                        tracing::warn!(error = %err, "failed to open pinned desktop sticker window");
                    }
                    (Ok(handle), view) => {
                        let _ = handle.update(cx, |_, window, cx| {
                            if let Some(view) = view {
                                view.update(cx, |v, cx| v.release_gpu_resources(Some(window), cx));
                            }
                            window.remove_window();
                        });
                        if let Some(h) = opened_native {
                            platform
                                .window_frame
                                .unbind_window_role(WindowRole::PinSticker, Some(h));
                        }
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn sync_pin_stickers_theme(&mut self, cx: &mut App) {
        let platform = Arc::clone(&self.ports.platform);
        self.pin_stickers.retain(|(_, handle, native, view)| {
            let view = view.clone();
            let alive = handle
                .update(cx, |_, window, cx| {
                    view.update(cx, |v, cx| v.sync_theme(window, cx));
                })
                .is_ok()
                || cx.windows().contains(handle);
            if !alive {
                view.update(cx, |v, cx| v.release_gpu_resources(None, cx));
                if let Some(h) = *native {
                    platform
                        .window_frame
                        .unbind_window_role(WindowRole::PinSticker, Some(h));
                }
            }
            alive
        });
    }

    /// Re-syncs all open desktop pin stickers from storage when history or background OCR updates.
    pub(super) fn refresh_pin_stickers_from_storage(&mut self, cx: &mut App) {
        if self.pin_stickers.is_empty() {
            return;
        }
        let query = self.ports.query();
        let platform = Arc::clone(&self.ports.platform);
        self.pin_stickers.retain(|(_, handle, native, view)| {
            let item_id = view.read(cx).item_id();
            let alive = if let Ok(latest) = query.load_cold_clip(item_id) {
                let view = view.clone();
                handle
                    .update(cx, |_, window, cx| {
                        view.update(cx, |v, cx| {
                            let _ = v.refresh_from_item(latest, window, cx);
                        });
                    })
                    .is_ok()
            } else {
                handle.update(cx, |_, _, _| {}).is_ok()
            };
            let alive = alive || cx.windows().contains(handle);
            if !alive {
                view.update(cx, |v, cx| v.release_gpu_resources(None, cx));
                if let Some(h) = *native {
                    platform
                        .window_frame
                        .unbind_window_role(WindowRole::PinSticker, Some(h));
                }
            }
            alive
        });
    }

    pub(super) fn close_all_pin_stickers(&mut self, cx: &mut App) {
        self.pin_sticker_loads.invalidate();
        for (_, handle, native, view) in self.pin_stickers.drain(..) {
            let _ = handle.update(cx, |_, window, cx| {
                view.update(cx, |v, cx| v.release_gpu_resources(Some(window), cx));
                window.remove_window();
            });
            if let Some(h) = native {
                self.ports
                    .platform
                    .window_frame
                    .unbind_window_role(WindowRole::PinSticker, Some(h));
            }
        }
    }
}
