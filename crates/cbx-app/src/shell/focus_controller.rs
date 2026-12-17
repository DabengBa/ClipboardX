//! Focus arbitration, caret-follow screen probing, blur-to-standby lifecycle, and
//! progressive two-tier standby memory reclamation (`10s` light / `60s` deep).

use std::time::{Duration, Instant};

use cbx_model::{
    PassivePanelKeyEvent, ScreenRect, ShortcutAction, WindowBlurBehavior, WindowPopupPosition,
};
use cbx_platform::{PlatformBundle, cleanup_stale_temp_drag_pngs};
use cbx_shell_fsm::{
    ACTIVE_INPUT_PROMOTION_BLUR_SUPPRESS_MS, BLUR_DEBOUNCE_MS,
    DEEP_IDLE_POST_TEARDOWN_TRIM_DELAY_MS, DeepIdleWindowTeardownInput,
    FOREGROUND_LOCK_CLICK_GRACE_MS, IdleReclaimTier, MouseHoldOutcome,
    PASSIVE_OVERLAY_ANCHOR_SWITCH_GRACE_MS, PASSIVE_OVERLAY_OUTSIDE_CLICK_GRACE_MS, PanelFocusMode,
    PassiveOverlayDismissInput, TransientPopoverPollInput, UnfocusedDismissDecision,
    UnfocusedPanelDismissInput, compute_standby_poll_interval, evaluate_unfocused_panel_dismiss,
    merge_panel_cursor_coverage, next_idle_reclaim_tier, resolve_visible_panel_topmost,
    should_close_tray_menu, should_dismiss_passive_overlay,
    should_dismiss_transient_popovers_on_poll, should_promote_hover_expanded_to_focused,
    should_release_passive_overlay_key_on_external_activity,
    should_reset_idle_reclaim_on_history_change, should_restore_main_focus_from_hover_preview,
    should_run_standby_background_trim, should_teardown_hidden_main_window_on_deep_idle,
};
use cbx_ui_primitives::{
    is_blind_dragging, is_hotkey_held, reset_window_input_arbiter,
    take_active_input_promotion_request,
};
use gpui_kit::App;

use crate::image_registry::release_gpu_image;
use crate::platform_bridge::{
    effective_blur_behavior, needs_window_active_poll, resolve_panel_focus,
    should_poll_hover_preview_activation, static_capabilities, uses_strict_os_foreground_focus,
};
use crate::shell::effect_executor::{
    MainWindowShowAction, bump_effect_gen, schedule_hover_popup_restore_main_focus,
    schedule_main_window_placement,
};
use crate::shell::{FloatingStage, ShellController};

/// Resolves live caret screen rectangle and its containing monitor work area when `FollowCaret`
/// popup positioning is configured.
pub(super) fn capture_caret_context(
    platform: &PlatformBundle,
    mode: WindowPopupPosition,
) -> (Option<ScreenRect>, Option<ScreenRect>) {
    if mode != WindowPopupPosition::FollowCaret {
        return (None, None);
    }
    let caret = platform.window_focus.foreground_caret_screen_rect();
    let work = caret.and_then(|(cl, ct, cr, cb)| {
        let cx = cl.saturating_add(cr.saturating_sub(cl) / 2);
        let cy = ct.saturating_add(cb.saturating_sub(ct) / 2);
        platform.display.monitor_work_area_at(cx, cy)
    });
    (caret, work)
}

impl ShellController {
    pub(super) fn is_quiet_standby(&self, cx: &App) -> bool {
        if self.tray_menu_window.is_some()
            || self.context_popup_window.is_some()
            || self.color_loupe_window.is_some()
            || self.hover_preview_visible
            || self.hover_preview_pending.is_some()
            || is_blind_dragging()
            || is_hotkey_held()
        {
            return false;
        }
        let needs_hotkey_poll = self
            .runtime
            .trigger_sm
            .lock()
            .map(|sm| sm.needs_modifier_polling())
            .unwrap_or(false);
        if needs_hotkey_poll {
            return false;
        }
        if self.main_window_hidden {
            return true;
        }
        if self.main_window_opening {
            return false;
        }
        match &self.active_window {
            None => true,
            Some((_, view)) => view.read(cx).is_quiet_capsule_idle(),
        }
    }

    /// Standby check used by idle memory reclamation timers, ignoring passive capture-pulse
    /// feedback so background copies cannot starve 10s light / 60s deep standby reclamation.
    pub(super) fn is_quiet_standby_for_reclaim(&self, cx: &App) -> bool {
        if self.tray_menu_window.is_some()
            || self.context_popup_window.is_some()
            || self.color_loupe_window.is_some()
            || self.hover_preview_visible
            || self.hover_preview_pending.is_some()
            || is_blind_dragging()
            || is_hotkey_held()
        {
            return false;
        }
        if self.main_window_hidden {
            return true;
        }
        if self.main_window_opening {
            return false;
        }
        match &self.active_window {
            None => true,
            Some((_, view)) => view.read(cx).is_capsule_standby_for_reclaim(),
        }
    }

    pub(super) fn recommended_poll_interval(&self, cx: &App) -> Duration {
        let active_gesture = self.hover_preview_pending.is_some()
            || self.hover_preview_leave_at.is_some()
            || self.context_popup_window.is_some()
            || self.context_popup_opening
            || self.mouse_hold_active
            || is_blind_dragging()
            || is_hotkey_held();
        let quiet = self.is_quiet_standby(cx);
        let base = compute_standby_poll_interval(active_gesture, quiet, self.idle_reclaim_tier);
        if !active_gesture
            && self
                .runtime
                .snapshot_config()
                .mouse_trigger_button
                .is_enabled()
            && !self.is_full_panel_visible(cx)
        {
            base.min(Duration::from_millis(60))
        } else {
            base
        }
    }

    pub(super) fn enter_standby_for_config(&mut self, cx: &mut App) {
        reset_window_input_arbiter();
        self.close_hover_preview(cx);
        self.scrub_pooled_hover_preview_for_standby_or_lock(cx);
        self.close_external_context_menu(cx);
        if self
            .runtime
            .platform
            .window_focus
            .is_own_process_foreground()
        {
            self.runtime.restore_foreground_now();
        }
        self.runtime
            .platform
            .input
            .set_passive_overlay_key_capture(false);
        self.panel_focus_mode = PanelFocusMode::PassiveOverlay;
        self.passive_anchor_target = None;
        self.runtime
            .platform
            .window_frame
            .set_main_window_no_activate_click(true);
        self.last_window_focused = false;
        self.awaiting_initial_focus = false;
        self.panel_opened_at = None;
        self.blur_started_at = None;
        if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
            sm.mark_hidden();
        }
        if self.main_window_opening && self.active_window.is_none() {
            self.pending_open_standby = true;
            return;
        }
        let cfg = self.runtime.snapshot_config();
        match effective_blur_behavior(&cfg) {
            WindowBlurBehavior::DockRightCapsule => {
                self.main_window_hidden = false;
                let mut full_images = self.runtime.drain_full_image_cache();
                full_images.extend(self.runtime.take_evicted_gpu_images());
                if let Some((handle, view)) = &self.active_window {
                    let view = view.clone();
                    let _ = handle.update(cx, |_, window, cx| {
                        view.update(cx, |ws, cx| {
                            ws.dismiss_transient_popovers(cx);
                        });
                        if let Some(extra) =
                            view.update(cx, |ws, cx| ws.release_full_preview_image(cx))
                        {
                            full_images.push(extra);
                        }
                        for image in full_images.drain(..) {
                            release_gpu_image(image, Some(window), cx);
                        }
                        view.update(cx, |ws, cx| ws.enter_mini_capsule_idle(window, cx));
                    });
                }
                for image in full_images {
                    release_gpu_image(image, None, cx);
                }
                self.quiet_idle_since = None;
                self.standby_background_dirty_since = None;
                self.idle_reclaim_tier = IdleReclaimTier::Active;
            }
            WindowBlurBehavior::AutoHide => {
                self.hide_panel(cx);
            }
        }
    }

    /// Explicitly dismisses the visible full panel (via `Esc`, global toggle hotkey, tray toggle,
    /// or CLI `--toggle`), clearing any temporary window pin first so the brand icon resets cleanly
    /// and then parking into the docked mini-capsule or hiding to the tray per user config.
    pub(super) fn dismiss_panel_explicitly(&mut self, suppress_ms: u64, cx: &mut App) {
        if let Some((handle, view)) = self.active_window.as_ref().cloned() {
            let _ = handle.update(cx, |_, _, cx| {
                view.update(cx, |ws, cx| {
                    if ws.is_window_pinned() {
                        ws.set_window_pinned(false, cx);
                    }
                });
            });
        }
        if effective_blur_behavior(&self.runtime.snapshot_config())
            == WindowBlurBehavior::DockRightCapsule
        {
            self.last_window_focused = false;
            self.blur_started_at = None;
            self.suppress_focus_expand_until =
                Some(Instant::now() + Duration::from_millis(suppress_ms));
            self.enter_standby_for_config(cx);
        } else {
            self.hide_panel(cx);
        }
    }

    /// Light standby reclamation (`10s` quiet capsule/tray): clears lazy `SettingsView`,
    /// parsed `HistoryPanel` preview cache, full-resolution preview images, and editor buffers
    /// while retaining warm thumbnails and the pooled hover popup window for instant re-open.
    pub(super) fn perform_light_idle_reclaim(&mut self, cx: &mut App) {
        let can_reclaim = self.main_window_hidden
            || match &self.active_window {
                None => true,
                Some((_, view)) => view.read(cx).is_capsule_standby_for_reclaim(),
            };
        if !can_reclaim {
            return;
        }
        if !self.hover_preview_visible {
            self.scrub_pooled_hover_preview_for_standby_or_lock(cx);
        }
        let mut full_images = self.runtime.drain_full_image_cache();
        full_images.extend(self.runtime.take_evicted_gpu_images());
        if let Some((handle, view)) = &self.active_window {
            let view = view.clone();
            let _ = handle.update(cx, |_, window, cx| {
                if let Some(extra) =
                    view.update(cx, |ws, cx| ws.reclaim_light_idle_caches(window, cx))
                {
                    full_images.push(extra);
                }
                for image in full_images.drain(..) {
                    release_gpu_image(image, Some(window), cx);
                }
                self.runtime.flush_evicted_gpu_images(Some(window), cx);
            });
        } else {
            for image in full_images.drain(..) {
                release_gpu_image(image, None, cx);
            }
            self.runtime.flush_evicted_gpu_images(None, cx);
        }
        for image in full_images {
            release_gpu_image(image, None, cx);
        }
        self.runtime.reclaim_storage_memory();
        self.runtime.platform.system.trim_allocator_caches();
    }

    /// Deep standby reclamation (`60s` quiet capsule/tray): destroys the hidden hover preview
    /// OS window, drops all cached GPU thumbnail textures, tears down an already-hidden `AutoHide`
    /// main window on platforms preferring unified-memory GPU release, shrinks engine caches,
    /// cleans stale drag temp files, and trims the OS process working set.
    pub(super) fn perform_deep_idle_reclaim(&mut self, cx: &mut App) {
        let can_reclaim = self.main_window_hidden
            || match &self.active_window {
                None => true,
                Some((_, view)) => view.read(cx).is_capsule_standby_for_reclaim(),
            };
        if !can_reclaim {
            return;
        }
        self.destroy_hover_preview(cx);

        let mut images = self.runtime.drain_image_cache();
        if let Some((handle, view)) = &self.active_window {
            let view = view.clone();
            let _ = handle.update(cx, |_, window, cx| {
                if let Some(extra) =
                    view.update(cx, |ws, cx| ws.reclaim_deep_idle_caches(window, cx))
                {
                    images.push(extra);
                }
                for image in images.drain(..) {
                    release_gpu_image(image, Some(window), cx);
                }
            });
        }
        for image in images {
            release_gpu_image(image, None, cx);
        }

        let blur_behavior = effective_blur_behavior(&self.runtime.snapshot_config());
        let (on_settings, blur_exempt) = self
            .active_window
            .as_ref()
            .map(|(_, view)| {
                let ws = view.read(cx);
                (ws.is_on_settings(), ws.is_blur_exempt(cx))
            })
            .unwrap_or((false, false));
        let teardown_hidden_window =
            should_teardown_hidden_main_window_on_deep_idle(DeepIdleWindowTeardownInput {
                prefers_deep_idle_hidden_window_teardown: static_capabilities()
                    .prefers_deep_idle_hidden_window_teardown(),
                blur_behavior,
                main_window_exists: self.active_window.is_some(),
                main_window_hidden: self.main_window_hidden,
                main_window_opening: self.main_window_opening,
                on_settings,
                blur_exempt,
                has_active_modal_dialog: self.runtime.has_active_modal_dialog(),
            });
        if teardown_hidden_window {
            self.teardown_hidden_main_window_for_deep_idle(cx);
        }

        self.standby_background_dirty_since = None;
        self.runtime.reclaim_storage_memory();
        let _ = cleanup_stale_temp_drag_pngs(Duration::from_secs(300));
        self.runtime.platform.system.trim_process_working_set();
    }

    /// Tears down an already-hidden `AutoHide` main window so the OS reclaims its `CAMetalLayer`
    /// drawables, `MetalAtlas`, and view hierarchy, then schedules a post-deallocation allocator
    /// trim once asynchronous native `close` / `autorelease` cleanup finishes.
    fn teardown_hidden_main_window_for_deep_idle(&mut self, cx: &mut App) {
        let (guard_cell, token) = bump_effect_gen(&self.window_bounds_gen);
        let _ = bump_effect_gen(&self.window_focus_gen);
        self.main_window_hidden = false;
        self.last_applied_topmost = None;
        if let Some((handle, _)) = self.active_window.take() {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        }
        self.runtime.platform.window_frame.reset_main_window();

        let weak_ctrl = self.weak_self.clone();
        cx.spawn(async move |cx| {
            cx.background_executor()
                .timer(Duration::from_millis(DEEP_IDLE_POST_TEARDOWN_TRIM_DELAY_MS))
                .await;
            if guard_cell.get() != token {
                return;
            }
            cx.update(|_| {
                if let Some(ctrl) = weak_ctrl.upgrade() {
                    let shell = ctrl.borrow();
                    if shell.active_window.is_none() && !shell.main_window_opening {
                        shell.runtime.reclaim_storage_memory();
                        shell.runtime.platform.system.trim_process_working_set();
                    }
                }
            });
        })
        .detach();
    }

    /// Updates idle reclamation state after a clipboard history event without starving standby
    /// reclamation timers while the panel rests quietly in hidden or docked-capsule standby.
    pub(super) fn on_history_changed_for_idle_reclaim(&mut self, cx: &App) {
        if should_reset_idle_reclaim_on_history_change(self.is_quiet_standby_for_reclaim(cx)) {
            self.quiet_idle_since = None;
            self.standby_background_dirty_since = None;
        } else if self.idle_reclaim_tier == IdleReclaimTier::DeepReclaimed {
            self.standby_background_dirty_since
                .get_or_insert_with(Instant::now);
        }
    }

    /// Advances the two-tier quiet standby reclamation state machine (`10s` light / `60s` deep)
    /// and runs periodic incremental trims if background clipboard captures accumulate during
    /// extended deep standby.
    pub(super) fn advance_idle_reclaim_state(&mut self, now: Instant, cx: &mut App) {
        if self.is_quiet_standby_for_reclaim(cx) {
            let since = *self.quiet_idle_since.get_or_insert(now);
            let elapsed = now.duration_since(since);
            if let Some(next_tier) = next_idle_reclaim_tier(self.idle_reclaim_tier, elapsed) {
                self.idle_reclaim_tier = next_tier;
                match next_tier {
                    IdleReclaimTier::LightReclaimed => self.perform_light_idle_reclaim(cx),
                    IdleReclaimTier::DeepReclaimed => self.perform_deep_idle_reclaim(cx),
                    IdleReclaimTier::Active => {}
                }
            } else {
                let dirty_elapsed = self
                    .standby_background_dirty_since
                    .map(|dirty_since| now.duration_since(dirty_since));
                if should_run_standby_background_trim(self.idle_reclaim_tier, dirty_elapsed) {
                    self.standby_background_dirty_since = None;
                    self.runtime.reclaim_storage_memory();
                    self.runtime.platform.system.trim_allocator_caches();
                }
            }
        } else {
            self.quiet_idle_since = None;
            self.standby_background_dirty_since = None;
            self.idle_reclaim_tier = IdleReclaimTier::Active;
        }
    }

    pub(super) fn handle_after_paste(&mut self, cx: &mut App) {
        self.close_hover_preview(cx);
        // Stage 1: Restore OS foreground focus to the last captured external target on the UI
        // thread BEFORE hiding the resident panel so ClipboardX still holds Win32 foreground rights.
        self.runtime.restore_foreground_now();
        let is_pinned = !self.main_window_hidden
            && self
                .active_window
                .as_ref()
                .is_some_and(|(_, view)| view.read(cx).is_window_pinned());
        if !is_pinned {
            self.dismiss_panel_explicitly(420, cx);
        } else {
            self.runtime
                .platform
                .input
                .set_passive_overlay_key_capture(false);
            self.runtime
                .platform
                .window_frame
                .set_main_window_no_activate_click(false);
            self.last_window_focused = false;
            self.passive_anchor_target = None;
        }
        // Stage 2: Launch background foreground verification and synthetic paste injection if queued.
        self.runtime.dispatch_pending_auto_paste();
    }

    /// Promotes the visible history panel from [`PanelFocusMode::PassiveOverlay`] into
    /// [`PanelFocusMode::ActiveInput`], disabling passive key interception and activating the
    /// native window so OS text input and IME composition attach cleanly.
    pub(super) fn promote_to_active_input(&mut self, cx: &mut App) {
        if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
            sm.mark_interacted();
        }
        self.runtime
            .platform
            .input
            .set_passive_overlay_key_capture(false);
        self.runtime
            .platform
            .window_frame
            .set_main_window_no_activate_click(false);
        self.passive_anchor_target = None;
        if self.panel_focus_mode == PanelFocusMode::ActiveInput && self.last_window_focused {
            return;
        }
        self.panel_focus_mode = PanelFocusMode::ActiveInput;
        self.blur_started_at = None;
        self.awaiting_initial_focus = false;
        self.last_window_focused = true;
        self.suppress_blur_until =
            Some(Instant::now() + Duration::from_millis(ACTIVE_INPUT_PROMOTION_BLUR_SUPPRESS_MS));

        let mut is_pinned = false;
        let mut on_settings = false;
        if let Some((handle, view)) = self.active_window.as_ref().cloned() {
            let _ = handle.update(cx, |_, _, cx| {
                view.update(cx, |ws, cx| {
                    is_pinned = ws.is_window_pinned();
                    on_settings = ws.is_on_settings();
                    ws.hover_expanded_panel = false;
                    ws.is_focused = true;
                    cx.notify();
                });
            });
        }
        let keep_topmost = resolve_visible_panel_topmost(
            on_settings,
            self.runtime.has_active_modal_dialog(),
            is_pinned,
        );
        self.last_applied_topmost = Some(keep_topmost);
        schedule_main_window_placement(
            &self.window_bounds_gen,
            &self.window_focus_gen,
            None,
            Some(MainWindowShowAction::Activate { keep_topmost }),
            cx,
        );
    }

    /// Drains any pending active-input promotion requests (triggered by pointer clicks or shortcut
    /// focus transfers into text inputs) and routes queued passive-overlay keystrokes into
    /// [`crate::history::HistoryPanel`].
    pub(super) fn drain_passive_overlay_keys(&mut self, cx: &mut App) {
        if take_active_input_promotion_request()
            && !self.main_window_hidden
            && self.is_full_panel_visible(cx)
        {
            self.promote_to_active_input(cx);
        }

        while let Some(pev) = self.runtime.platform.input.poll_passive_overlay_key() {
            if self.main_window_hidden || !self.is_full_panel_visible(cx) {
                self.runtime
                    .platform
                    .input
                    .set_passive_overlay_key_capture(false);
                break;
            }
            if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
                sm.mark_interacted();
            }
            match pev {
                PassivePanelKeyEvent::Action(action) => {
                    if self.context_popup_window.is_some()
                        && action == ShortcutAction::HideOrClearSearch
                    {
                        self.close_external_context_menu(cx);
                        continue;
                    }
                    if action.promotes_to_active_input() {
                        self.promote_to_active_input(cx);
                    }
                    if let Some((handle, view)) = self.active_window.as_ref().cloned() {
                        let _ = handle.update(cx, |_, window, cx| {
                            view.update(cx, |ws, cx| {
                                if !ws.is_on_settings() {
                                    ws.history.update(cx, |h, cx| {
                                        if action == ShortcutAction::HideOrClearSearch
                                            && h.handle_escape_cascade(window, cx)
                                        {
                                            return;
                                        }
                                        if matches!(
                                            action,
                                            ShortcutAction::NextFilterTab
                                                | ShortcutAction::PrevFilterTab
                                        ) && h.is_subform_focused(window, cx)
                                        {
                                            return;
                                        }
                                        let search_empty = h.search_query.is_empty();
                                        let _ = h.dispatch_shortcut_action(
                                            action,
                                            false,
                                            search_empty,
                                            window,
                                            cx,
                                        );
                                    });
                                }
                            });
                        });
                    }
                }
                PassivePanelKeyEvent::TypeToSearch(ch) => {
                    // Defer `promote_to_active_input` until `promote_and_type_into_search`
                    // confirms `ch` is not a residual summon-hotkey main-key auto-repeat
                    // (`SwallowRepeat`), which sets the promotion request via `focus_for_trigger`.
                    if let Some((handle, view)) = self.active_window.as_ref().cloned() {
                        let _ = handle.update(cx, |_, window, cx| {
                            view.update(cx, |ws, cx| {
                                if !ws.is_on_settings() {
                                    ws.history.update(cx, |h, cx| {
                                        h.promote_and_type_into_search(ch, window, cx);
                                    });
                                }
                            });
                        });
                    }
                }
            }
        }

        if take_active_input_promotion_request()
            && !self.main_window_hidden
            && self.is_full_panel_visible(cx)
        {
            self.promote_to_active_input(cx);
        }
    }

    pub(super) fn poll_mouse_hold_trigger(
        &mut self,
        cfg: &cbx_model::AppConfig,
        now: Instant,
        cx: &mut App,
    ) {
        if !cfg.mouse_trigger_button.is_enabled() {
            if self.mouse_hold_active {
                self.mouse_hold_active = false;
            }
            self.mouse_hold_fsm.reset();
            return;
        }

        let button_down = self
            .runtime
            .platform
            .input
            .is_mouse_trigger_button_down(cfg.mouse_trigger_button);
        if !button_down && !self.mouse_hold_active {
            self.mouse_hold_fsm.reset();
            return;
        }

        let other_or_panel_active = self.is_full_panel_visible(cx)
            || self.tray_menu_window.is_some()
            || self.runtime.platform.input.is_left_mouse_button_down();
        let cursor_pos = if button_down {
            self.runtime.platform.display.cursor_screen_pos()
        } else {
            None
        };
        let scale = if button_down {
            self.estimated_target_scale(
                self.runtime.platform.display.cursor_monitor_work_area(),
                cx,
            )
        } else {
            1.0
        };
        let now_ms = now
            .saturating_duration_since(self.mouse_hold_epoch)
            .as_millis() as u64;

        match self.mouse_hold_fsm.tick(
            button_down,
            other_or_panel_active,
            cursor_pos,
            now_ms,
            cfg.mouse_hold_threshold_ms,
            scale,
        ) {
            MouseHoldOutcome::Idle => {
                self.mouse_hold_active = false;
            }
            MouseHoldOutcome::Holding => {
                self.mouse_hold_active = true;
                self.quiet_idle_since = None;
            }
            MouseHoldOutcome::SummonAtCursor { cursor_x, cursor_y } => {
                self.mouse_hold_active = false;
                self.summon_panel_at_cursor((cursor_x, cursor_y), cx);
            }
        }
    }

    pub(super) fn poll_tray_menu_focus(&mut self, cx: &mut App) {
        let Some((handle, opened_at)) = self.tray_menu_window else {
            return;
        };
        let platform = &self.runtime.platform;
        let any_mouse_down = platform.input.is_any_mouse_button_down();
        let mouse_just_pressed = any_mouse_down && !self.last_any_mouse_down;
        self.last_any_mouse_down = any_mouse_down;

        let mut still_active = false;
        let ok = handle
            .update(cx, |_, window, _| {
                still_active = window.is_window_active();
            })
            .is_ok();
        if !ok {
            self.tray_menu_window = None;
            platform.window_focus.reset_tray_popup_window();
            return;
        }

        let elapsed = opened_at.elapsed();
        let strict_os_fg = uses_strict_os_foreground_focus();
        let os_fg = if strict_os_fg {
            platform.window_focus.is_own_process_foreground()
        } else {
            true
        };
        let cursor_over_tray = if mouse_just_pressed {
            platform.window_focus.is_cursor_over_tray_menu()
        } else {
            None
        };

        if should_close_tray_menu(
            elapsed,
            strict_os_fg,
            os_fg,
            still_active,
            mouse_just_pressed,
            cursor_over_tray,
        ) {
            self.close_tray_menu(cx);
        }
    }

    pub(super) fn poll_focus_and_docking(&mut self, cx: &mut App) {
        if self.tray_menu_window.is_some()
            || self.color_loupe_window.is_some()
            || self.color_loupe_opening
        {
            return;
        }
        if self.context_popup_window.is_some() || self.context_popup_opening {
            let hover_expanded = !self.main_window_hidden
                && self
                    .active_window
                    .as_ref()
                    .is_some_and(|(_, view)| view.read(cx).hover_expanded_panel);
            if !hover_expanded || self.context_popup_opening {
                return;
            }
            if let Some((handle, view)) = self.active_window.as_ref().cloned() {
                let now = Instant::now();
                let just_opened = self.context_popup_window.is_some_and(|(_, opened_at)| {
                    opened_at.elapsed()
                        < Duration::from_millis(cbx_shell_fsm::TRAY_MENU_FOCUS_BLUR_GRACE_MS)
                });
                let cursor_pos = self.runtime.platform.display.cursor_screen_pos();
                let over_preview = self.is_pointer_over_hover_preview(cx);
                let over_context = just_opened
                    || self
                        .runtime
                        .platform
                        .window_focus
                        .is_cursor_over_tray_menu()
                        .unwrap_or(false)
                    || self
                        .context_hover_tracker
                        .is_cursor_over_menu_or_bridge(cursor_pos, 24.0);
                let cursor_over_any = merge_panel_cursor_coverage(
                    self.runtime
                        .platform
                        .window_focus
                        .is_cursor_over_main_window(),
                    over_preview,
                    over_context,
                );
                let mut started_collapse = false;
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |ws, cx| {
                        let _ = ws.tick_capsule_hover(now, cursor_over_any, window, cx);
                        started_collapse = ws.shell_morph.is_some_and(|m| m.is_closing_to_idle());
                    });
                });
                if started_collapse {
                    self.close_external_context_menu(cx);
                }
            }
            return;
        }
        if is_blind_dragging() {
            if !self.runtime.platform.input.is_left_mouse_button_down()
                && let Some((handle, view)) = self.active_window.as_ref().cloned()
            {
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |ws, cx| {
                        ws.finish_blind_drag(window, cx);
                        cx.notify();
                    });
                });
            } else {
                return;
            }
        }

        let os_fg = self
            .runtime
            .platform
            .window_focus
            .is_own_process_foreground();

        if !os_fg {
            self.runtime.remember_foreground_window();
        }
        if self.main_window_hidden {
            return;
        }

        let Some((handle, view)) = self.active_window.as_ref().cloned() else {
            return;
        };

        let now = Instant::now();
        let cfg = self.runtime.snapshot_config();

        let (
            ws_stage,
            ws_pointer_over,
            ws_hover_entered,
            ws_hover_left,
            ws_hover_expanded,
            ws_closing_to_idle,
            on_settings,
            window_pinned,
        ) = {
            let ws = view.read(cx);
            (
                ws.stage,
                ws.is_pointer_over,
                ws.hover_entered_at,
                ws.hover_left_at,
                ws.hover_expanded_panel,
                ws.shell_morph.is_some_and(|m| m.is_closing_to_idle()),
                ws.is_on_settings(),
                ws.is_window_pinned(),
            )
        };

        let in_capsule = ws_stage == FloatingStage::MiniCapsuleIdle;
        let context_popup_present =
            self.context_popup_window.is_some() || self.context_popup_opening;
        let over_preview = self.is_pointer_over_hover_preview(cx);
        let over_context = context_popup_present
            && (self
                .runtime
                .platform
                .window_focus
                .is_cursor_over_tray_menu()
                .unwrap_or(false)
                || self.context_hover_tracker.is_cursor_over_menu_or_bridge(
                    self.runtime.platform.display.cursor_screen_pos(),
                    24.0,
                ));
        let cursor_over_main = self
            .runtime
            .platform
            .window_focus
            .is_cursor_over_main_window();
        let cursor_over_opt =
            merge_panel_cursor_coverage(cursor_over_main, over_preview, over_context);
        let hover_state_changed = cursor_over_opt.is_some_and(|over| over != ws_pointer_over);
        let capsule_timer_pending = (in_capsule && ws_pointer_over && ws_hover_entered.is_some())
            || (ws_stage == FloatingStage::FullPanel
                && ws_hover_expanded
                && !window_pinned
                && !ws_pointer_over
                && ws_hover_left.is_some());

        let mut left_window = false;
        let has_modal = self.runtime.has_active_modal_dialog();
        let user_resizing = crate::shell::is_main_window_user_resizing();
        if user_resizing {
            self.blur_started_at = None;
        }
        let mut blur_exempt =
            on_settings || window_pinned || has_modal || context_popup_present || user_resizing;
        let desired_topmost = resolve_visible_panel_topmost(on_settings, has_modal, window_pinned);
        if self.last_applied_topmost != Some(desired_topmost) {
            self.last_applied_topmost = Some(desired_topmost);
            let plat_top = self.runtime.platform.clone();
            cx.spawn(async move |_| {
                plat_top
                    .window_frame
                    .set_main_window_topmost(desired_topmost);
            })
            .detach();
        }
        if os_fg {
            self.runtime.platform.window_frame.remember_main_window();
        }
        let now_focused = {
            let need_window_update =
                needs_window_active_poll(hover_state_changed, capsule_timer_pending, os_fg);
            let mut main_active = false;
            if need_window_update {
                let ok = handle
                    .update(cx, |_, window, cx| {
                        main_active = window.is_window_active();
                        blur_exempt = view.read(cx).is_blur_exempt(cx) || context_popup_present;
                        if hover_state_changed || capsule_timer_pending {
                            view.update(cx, |ws, cx| {
                                left_window =
                                    ws.tick_capsule_hover(now, cursor_over_opt, window, cx);
                            });
                        }
                    })
                    .is_ok();
                if !ok {
                    self.active_window = None;
                    self.main_window_hidden = false;
                    if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
                        sm.mark_hidden();
                    }
                    self.close_hover_preview(cx);
                    return;
                }
            }
            let mut preview_active = false;
            if should_poll_hover_preview_activation()
                && self.hover_preview_visible
                && let Some((preview_handle, _)) = self.hover_preview_window.as_ref().cloned()
            {
                let _ = preview_handle.update(cx, |_, window, _| {
                    preview_active = window.is_window_active();
                });
            }
            let mut context_active = self.context_popup_opening;
            if !context_active && let Some((ctx_handle, _)) = self.context_popup_window {
                let _ = ctx_handle.update(cx, |_, window, _| {
                    context_active = window.is_window_active();
                });
            }
            resolve_panel_focus(os_fg, main_active, preview_active || context_active)
        };

        if left_window && self.hover_preview_visible && !over_preview {
            self.hover_preview_keyboard_pinned = false;
            self.hover_preview_leave_at.get_or_insert(now);
        }

        let any_mouse_down = self.runtime.platform.input.is_any_mouse_button_down();
        let mouse_just_pressed = any_mouse_down && !self.last_any_mouse_down;
        self.last_any_mouse_down = any_mouse_down;
        if !in_capsule
            && mouse_just_pressed
            && cursor_over_opt == Some(true)
            && let Ok(mut sm) = self.runtime.trigger_sm.lock()
        {
            sm.mark_interacted();
        }

        if should_restore_main_focus_from_hover_preview(
            in_capsule,
            os_fg,
            self.hover_preview_visible,
            over_preview,
            context_popup_present,
            any_mouse_down,
            cursor_over_main,
        ) {
            schedule_hover_popup_restore_main_focus(&self.hover_op_gen, cx);
        }

        let in_open_blur_suppress_window =
            self.suppress_blur_until.is_some_and(|until| now < until);
        let resize_armed = crate::shell::is_main_window_user_resizing();
        let clicked_outside =
            !resize_armed && cursor_over_opt == Some(false) && !over_preview && mouse_just_pressed;
        let passive_hook_supported = static_capabilities().supports_passive_overlay_key_hook();
        let anchor_switch_grace_elapsed = self.panel_opened_at.is_none_or(|opened| {
            now.duration_since(opened)
                >= Duration::from_millis(PASSIVE_OVERLAY_ANCHOR_SWITCH_GRACE_MS)
        });
        let (has_anchor_target, anchor_still_foreground) = match self.passive_anchor_target {
            Some(tok)
                if !now_focused
                    && self.panel_focus_mode == PanelFocusMode::PassiveOverlay
                    && passive_hook_supported =>
            {
                (
                    true,
                    self.runtime.platform.window_focus.is_foreground_window(tok),
                )
            }
            Some(_) => (true, true),
            None => (false, true),
        };

        if should_dismiss_transient_popovers_on_poll(TransientPopoverPollInput {
            in_capsule,
            closing_to_idle: ws_closing_to_idle,
            hover_expanded: ws_hover_expanded,
            focus_mode: self.panel_focus_mode,
            passive_hook_supported,
            now_focused,
            last_window_focused: self.last_window_focused,
            in_open_blur_suppress_window,
            clicked_outside,
            has_anchor_target,
            anchor_still_foreground,
            anchor_switch_grace_elapsed,
        }) {
            let _ = handle.update(cx, |_, _, cx| {
                view.update(cx, |ws, cx| {
                    ws.dismiss_transient_popovers(cx);
                });
            });
        }

        if !any_mouse_down && !cbx_model::global_window_chrome().is_main_os_size_move_active() {
            let _ = handle.update(cx, |_, window, cx| {
                view.update(cx, |ws, cx| {
                    ws.commit_user_resize_if_armed(window, cx);
                });
            });
            let pending_h = view.update(cx, |ws, _| ws.take_pending_height_persist());
            if let Some(h) = pending_h {
                self.runtime.persist_window_height(Some(h));
            }
            let pending_w = view.update(cx, |ws, _| ws.take_pending_width_persist());
            if let Some((is_slim, w)) = pending_w {
                self.runtime.persist_window_width(is_slim, Some(w));
            }
        }

        if !in_capsule && on_settings && self.panel_focus_mode == PanelFocusMode::PassiveOverlay {
            self.promote_to_active_input(cx);
        }

        if now_focused {
            self.blur_started_at = None;
            self.awaiting_initial_focus = false;
            if ws_hover_expanded && !in_capsule {
                let mut should_promote = false;
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |ws, cx| {
                        if should_promote_hover_expanded_to_focused(
                            ws.hover_expand_lock_state(window, cx),
                        ) {
                            should_promote = true;
                            let allow_expand = self
                                .suppress_focus_expand_until
                                .is_none_or(|until| now >= until);
                            ws.restore_full_panel(allow_expand, false, window, cx);
                        }
                    });
                });
                if should_promote {
                    self.promote_to_active_input(cx);
                } else {
                    self.runtime
                        .platform
                        .window_frame
                        .set_main_window_no_activate_click(true);
                    self.last_window_focused = true;
                }
            } else {
                if !self.last_window_focused {
                    self.last_window_focused = true;
                    let allow_expand = !in_capsule
                        && self
                            .suppress_focus_expand_until
                            .is_none_or(|until| now >= until);
                    let _ = handle.update(cx, |_, window, cx| {
                        view.update(cx, |ws, cx| {
                            ws.restore_full_panel(allow_expand, false, window, cx);
                        });
                    });
                }
            }
        } else {
            if self.panel_focus_mode == PanelFocusMode::PassiveOverlay
                && !in_capsule
                && passive_hook_supported
            {
                self.runtime
                    .platform
                    .window_frame
                    .set_main_window_no_activate_click(true);
                let outside_click_grace_elapsed = self.panel_opened_at.is_none_or(|opened| {
                    now.duration_since(opened)
                        >= Duration::from_millis(PASSIVE_OVERLAY_OUTSIDE_CLICK_GRACE_MS)
                });
                let dismiss_input = PassiveOverlayDismissInput {
                    in_capsule,
                    closing_to_idle: ws_closing_to_idle,
                    hover_expanded: ws_hover_expanded,
                    blur_exempt,
                    on_settings,
                    in_open_blur_suppress_window,
                    clicked_outside,
                    outside_click_grace_elapsed,
                    has_anchor_target,
                    anchor_still_foreground,
                    anchor_switch_grace_elapsed,
                };
                if should_dismiss_passive_overlay(dismiss_input) {
                    self.runtime
                        .platform
                        .input
                        .set_passive_overlay_key_capture(false);
                    self.passive_anchor_target = None;
                    if effective_blur_behavior(&cfg) == WindowBlurBehavior::DockRightCapsule {
                        self.enter_standby_for_config(cx);
                    } else {
                        self.hide_panel(cx);
                    }
                } else if should_release_passive_overlay_key_on_external_activity(dismiss_input) {
                    self.runtime
                        .platform
                        .input
                        .set_passive_overlay_key_capture(false);
                    self.runtime
                        .platform
                        .window_frame
                        .set_main_window_no_activate_click(false);
                    self.panel_focus_mode = PanelFocusMode::ActiveInput;
                    self.passive_anchor_target = None;
                    self.last_window_focused = false;
                }
                return;
            }

            self.runtime
                .platform
                .window_frame
                .set_main_window_no_activate_click(!in_capsule && ws_hover_expanded);

            let outside_click_grace_elapsed = self.panel_opened_at.is_none_or(|opened| {
                now.duration_since(opened) >= Duration::from_millis(FOREGROUND_LOCK_CLICK_GRACE_MS)
            });
            let blur_debounce_elapsed = self.blur_started_at.is_some_and(|since| {
                now.duration_since(since) >= Duration::from_millis(BLUR_DEBOUNCE_MS)
            });

            match evaluate_unfocused_panel_dismiss(UnfocusedPanelDismissInput {
                in_capsule,
                closing_to_idle: ws_closing_to_idle,
                hover_expanded: ws_hover_expanded,
                blur_exempt,
                on_settings,
                in_open_blur_suppress_window,
                last_window_focused: self.last_window_focused,
                blur_debounce_elapsed,
                clicked_outside,
                outside_click_grace_elapsed,
            }) {
                UnfocusedDismissDecision::ExemptResetFocus => {
                    self.blur_started_at = None;
                    self.last_window_focused = false;
                }
                UnfocusedDismissDecision::KeepOpen => {}
                UnfocusedDismissDecision::ArmOrWaitBlurDebounce => {
                    let _ = self.blur_started_at.get_or_insert(now);
                }
                UnfocusedDismissDecision::DismissNow => {
                    self.last_window_focused = false;
                    self.awaiting_initial_focus = false;
                    self.panel_opened_at = None;
                    self.blur_started_at = None;
                    if effective_blur_behavior(&cfg) == WindowBlurBehavior::DockRightCapsule {
                        self.enter_standby_for_config(cx);
                    } else {
                        self.hide_panel(cx);
                    }
                }
            }
        }
    }
}
