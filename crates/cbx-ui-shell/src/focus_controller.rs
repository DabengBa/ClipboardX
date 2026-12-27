//! Focus arbitration, caret-follow screen probing, blur-to-standby lifecycle, and
//! progressive two-tier standby memory reclamation (`10s` light / `60s` deep).

use std::time::{Duration, Instant};

use cbx_shell_fsm::InputEvent;

use cbx_domain::{ScreenRect, WindowBlurBehavior, WindowPopupPosition};
use cbx_platform::{PlatformBundle, cleanup_stale_temp_drag_pngs};
use cbx_shell_fsm::{
    DEEP_IDLE_POST_TEARDOWN_TRIM_DELAY_MS, FocusInput, IdleReclaimTier, MouseHoldOutcome,
    StandbyPanel, StandbyReclaim, next_idle_reclaim_tier,
    should_reset_idle_reclaim_on_history_change, should_run_standby_background_trim,
    standby_reclaim,
};
use cbx_ui_primitives::{is_blind_dragging, is_hotkey_held, reset_window_input_arbiter};
use gpui_kit::App;

use crate::ShellController;
use crate::effect_executor::bump_effect_gen;
use cbx_ui_core::image_registry::release_gpu_image;
use cbx_ui_core::platform_bridge::effective_blur_behavior;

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
        if self.main_window_opening {
            return false;
        }
        if self.main_window_hidden {
            return true;
        }
        match &self.active_window {
            None => true,
            Some((_, view)) => view.read(cx).is_capsule_standby_for_reclaim(),
        }
    }

    pub(super) fn standby_reclaim_plan(&self, cx: &App) -> StandbyReclaim {
        if !self.is_quiet_standby_for_reclaim(cx) || self.ports.shell().has_active_modal_dialog() {
            return StandbyReclaim::Defer;
        }
        let Some((_, view)) = &self.active_window else {
            return standby_reclaim(StandbyPanel::Absent, false);
        };
        let view = view.read(cx);
        let panel = if self.main_window_hidden
            && effective_blur_behavior(&self.ports.config().snapshot_config())
                == WindowBlurBehavior::AutoHide
        {
            StandbyPanel::HiddenAutoHide
        } else {
            StandbyPanel::RetainedCapsule
        };
        standby_reclaim(panel, view.is_blur_exempt(cx))
    }

    pub(super) fn enter_standby_for_config(&mut self, cx: &mut App) {
        reset_window_input_arbiter();
        self.disarm_hotkey_release_watch();
        self.run_input(InputEvent::Hide, cx);
        self.close_hover_preview(cx);
        self.scrub_pooled_hover_preview_for_standby_or_lock(cx);
        self.close_external_context_menu(cx);
        if self.ports.platform.window_focus.is_own_process_foreground() {
            self.ports.paste().restore_foreground_now();
        }
        self.ports
            .platform
            .window_frame
            .set_main_window_no_activate_click(true);
        self.awaiting_initial_focus = false;
        self.queue_focus(FocusInput::PanelParked);
        self.ports.control.trigger_mark_hidden();
        if self.main_window_opening && self.active_window.is_none() {
            self.pending_open_standby = true;
            return;
        }
        let cfg = self.ports.config().snapshot_config();
        match effective_blur_behavior(&cfg) {
            WindowBlurBehavior::DockRightCapsule => {
                self.main_window_hidden = false;
                let mut full_images = self.images.drain_full_image_cache();
                full_images.extend(self.images.take_evicted_gpu_images());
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
        cbx_host::perf_trace::mark("dismiss_panel");
        if effective_blur_behavior(&self.ports.config().snapshot_config())
            == WindowBlurBehavior::DockRightCapsule
        {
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
        if self.standby_reclaim_plan(cx) == StandbyReclaim::Defer {
            return;
        }
        cbx_host::perf_trace::mark("idle_reclaim_light");
        if !self.hover_preview_visible {
            self.scrub_pooled_hover_preview_for_standby_or_lock(cx);
        }
        let mut full_images = self.images.drain_full_image_cache();
        full_images.extend(self.images.take_evicted_gpu_images());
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
                self.images.flush_evicted_gpu_images(Some(window), cx);
            });
        } else {
            for image in full_images.drain(..) {
                release_gpu_image(image, None, cx);
            }
            self.images.flush_evicted_gpu_images(None, cx);
        }
        for image in full_images {
            release_gpu_image(image, None, cx);
        }
        self.ports.data().reclaim_storage_memory();
        self.ports.platform.system.trim_allocator_caches();
    }

    /// Releases standby caches and submits eligible hidden-window teardown to GPUI.
    fn perform_deep_idle_reclaim(&mut self, plan: StandbyReclaim, cx: &mut App) -> bool {
        let close_panel = plan == StandbyReclaim::CloseHiddenPanel;
        let mut reclaimed_in_window = false;
        if let Some((handle, view)) = self.active_window.clone() {
            if handle
                .update(cx, |_, window, cx| {
                    let mut images = self.images.drain_image_cache();
                    if let Some(extra) =
                        view.update(cx, |ws, cx| ws.reclaim_deep_idle_caches(window, cx))
                    {
                        images.push(extra);
                    }
                    for image in images {
                        release_gpu_image(image, Some(window), cx);
                    }
                    if close_panel {
                        window.remove_window();
                    }
                })
                .is_ok()
            {
                reclaimed_in_window = true;
            } else if cx.windows().contains(&handle) {
                // The window is temporarily borrowed by another update. Retry after that
                // outer update releases it, without arming an overdue timer.
                let wake = self.wake_drain.clone();
                cx.defer(move |_| wake());
                return false;
            } else {
                self.forget_reclaimed_main_window(cx);
            }
        }
        if !reclaimed_in_window {
            for image in self.images.drain_image_cache() {
                release_gpu_image(image, None, cx);
            }
        }
        if close_panel && reclaimed_in_window {
            self.forget_reclaimed_main_window(cx);
        }
        self.destroy_hover_preview(cx);
        self.standby_background_dirty_since = None;
        self.ports.data().reclaim_storage_memory();
        let _ = cleanup_stale_temp_drag_pngs(Duration::from_secs(300));
        cbx_host::perf_trace::mark("idle_reclaim_deep");
        true
    }

    /// Invalidates callbacks for the removed logical window. Native renderer shutdown
    /// is acknowledged independently by the windowing session owner.
    fn forget_reclaimed_main_window(&mut self, cx: &mut App) {
        let (guard_cell, token) = bump_effect_gen(&self.window_bounds_gen);
        let _ = bump_effect_gen(&self.window_focus_gen);
        self.active_window = None;
        self.main_window_hidden = false;
        self.last_applied_topmost = None;
        self.unbind_main_window_handle();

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
                        shell.ports.data().reclaim_storage_memory();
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
            while let Some(next_tier) = next_idle_reclaim_tier(self.idle_reclaim_tier, elapsed) {
                let plan = self.standby_reclaim_plan(cx);
                if plan == StandbyReclaim::Defer {
                    return;
                }
                match next_tier {
                    IdleReclaimTier::LightReclaimed => self.perform_light_idle_reclaim(cx),
                    IdleReclaimTier::DeepReclaimed => {
                        if !self.perform_deep_idle_reclaim(plan, cx) {
                            return;
                        }
                    }
                    IdleReclaimTier::Active => return,
                }
                self.idle_reclaim_tier = next_tier;
            }
            let dirty_elapsed = self
                .standby_background_dirty_since
                .map(|dirty_since| now.saturating_duration_since(dirty_since));
            if should_run_standby_background_trim(self.idle_reclaim_tier, dirty_elapsed) {
                self.standby_background_dirty_since = None;
                self.ports.data().reclaim_storage_memory();
            }
        } else {
            self.quiet_idle_since = None;
            self.standby_background_dirty_since = None;
            self.idle_reclaim_tier = IdleReclaimTier::Active;
        }
    }

    pub(super) fn handle_after_paste(&mut self, cx: &mut App) {
        self.close_hover_preview(cx);
        let is_favorite = !self.main_window_hidden
            && self
                .active_window
                .as_ref()
                .is_some_and(|(_, view)| view.read(cx).is_window_pinned());
        self.hand_off_paste(is_favorite, cx);
    }

    /// Keeps an explicitly pinned panel visible while every keystroke goes to the external
    /// foreground app; clicking back onto the panel activates it again.
    pub(super) fn enter_pinned_bystander(&mut self, cx: &mut App) {
        self.run_input(InputEvent::Yield, cx);
    }

    /// Asks the input session to give the visible panel real keyboard focus.
    pub(super) fn promote_to_active_input(&mut self, cx: &mut App) {
        self.run_input(InputEvent::Promote, cx);
    }

    /// Pastes 1-based history slot `1..=9` directly into the active external application without
    /// opening the main panel; if the panel happens to be visible, dismisses it first and restores
    /// the previously focused external target before pasting.
    pub(super) fn trigger_quick_paste_slot(&mut self, slot: u8, cx: &mut App) {
        let target_override = if !self.main_window_hidden && self.is_full_panel_visible(cx) {
            let ov = cbx_domain::QuickPasteTargetOverride {
                window: self.ports.capture().current_foreground_target(),
                app_name: self.ports.capture().last_foreground_app_name(),
            };
            self.dismiss_panel_explicitly(0, cx);
            Some(ov)
        } else {
            None
        };
        self.ports
            .paste()
            .execute_quick_paste_slot(slot, target_override);
    }

    /// Feeds desktop pointer button press/release events into [`MouseHoldTriggerFsm`] so mouse-hold
    /// summon runs purely on platform events + one-shot deadline timers without 60ms idle polling.
    pub(crate) fn handle_mouse_hold_pointer_event(
        &mut self,
        event: cbx_platform_shared::PointerButtonEvent,
        cx: &App,
    ) {
        let cfg = self.ports.config().snapshot_config();
        let Some(trigger_button) =
            cbx_platform_shared::PointerButton::for_trigger(cfg.portable.mouse_trigger_button)
        else {
            self.mouse_hold_fsm.reset();
            return;
        };
        if event.button != trigger_button {
            if event.pressed {
                self.mouse_hold_fsm.cancel();
            }
            return;
        }
        if !event.pressed {
            self.mouse_hold_fsm.released();
            return;
        }
        let other_or_panel_active = self.is_full_panel_visible(cx)
            || self.tray_menu_window.is_some()
            || self.ports.platform.input.is_left_mouse_button_down();
        let scale =
            self.estimated_target_scale(self.ports.platform.display.cursor_monitor_work_area(), cx);
        if self
            .mouse_hold_fsm
            .pressed(
                event.position,
                event.occurred_at,
                cfg.portable.mouse_hold_threshold_ms,
                scale,
                other_or_panel_active,
            )
            .is_some()
        {
            self.quiet_idle_since = None;
        }
    }

    /// Evaluates the armed mouse-hold deadline when its one-shot timer fires.
    pub(crate) fn on_mouse_hold_deadline(&mut self, now: Instant, cx: &mut App) {
        let cfg = self.ports.config().snapshot_config();
        if !cfg.portable.mouse_trigger_button.is_enabled() {
            self.mouse_hold_fsm.reset();
            return;
        }
        let other_or_panel_active = self.is_full_panel_visible(cx)
            || self.tray_menu_window.is_some()
            || self.ports.platform.input.is_left_mouse_button_down();
        let cursor_pos = self.ports.platform.display.cursor_screen_pos();
        if let MouseHoldOutcome::SummonAtCursor { cursor_x, cursor_y } = self
            .mouse_hold_fsm
            .deadline(now, cursor_pos, other_or_panel_active)
        {
            self.summon_panel_at_cursor((cursor_x, cursor_y), cx);
        }
    }
}
