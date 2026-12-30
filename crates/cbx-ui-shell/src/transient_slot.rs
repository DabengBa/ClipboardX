//! Production bridge binding [`ShellController`] to [`ShellMachine`], explicit per-role
//! [`NativeWindowHandle`] CAS teardown helpers, mutually exclusive transient popup slot
//! ownership, and the unified geometry pipeline.

use std::time::{Duration, Instant};

use cbx_domain::{SettingsTab, WindowRole};
use cbx_shell_fsm::{IdleReclaimTier, ShellInput, ShellLifecycle, TransientPopupSlotKind};
use cbx_ui_primitives::reset_window_input_arbiter;
use gpui_kit::App;

use crate::effect_executor::bump_effect_gen;

use super::ShellController;
use cbx_ipc::host::QueuePasteGuard;
use cbx_shell_fsm::QueueAdvanceOutcome;

#[derive(Clone, Copy)]
pub(super) struct QueueRelease {
    guard: QueuePasteGuard,
    remaining: usize,
    deadline: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingsOpenTarget {
    Default,
    Tab(SettingsTab),
    ReleaseNotesExpanded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActivePage {
    History,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FloatingStage {
    FullPanel,
    MiniCapsuleIdle,
}

/// Single entry point encapsulating geometry guard decisions shared between `AppWorkspaceView`
/// and `ShellController`.
pub(super) struct WindowGeometryPipeline;

impl WindowGeometryPipeline {
    /// Returns `true` when an idle capsule frame renders against a full-panel viewport and must
    /// reconcile back to `FullPanel` without erasing an active user resize.
    pub(super) fn should_heal_oversized_capsule(
        stage: FloatingStage,
        morph_active: bool,
        locked_shell_rect: bool,
        pending_stage_transition: bool,
        user_resizing_now: bool,
        live_visual_size: (f32, f32),
        os_visual_size: Option<(f32, f32)>,
    ) -> bool {
        super::should_guard_oversized_capsule_render(
            stage,
            morph_active,
            locked_shell_rect,
            pending_stage_transition,
            user_resizing_now,
            live_visual_size,
            os_visual_size,
        )
    }
}

impl ShellController {
    /// Advances the authoritative [`cbx_shell_fsm::ShellMachine`] and mirrors its derived lifecycle
    /// flags back onto `ShellController`.
    pub(super) fn transition_machine(&mut self, input: ShellInput) {
        self.machine.step(input);
        self.capsule_hidden_for_fullscreen = matches!(
            self.machine.lifecycle(),
            ShellLifecycle::DockedCapsuleIdle {
                hidden_for_fullscreen: true
            }
        );
        if input == ShellInput::PanelShown {
            self.quiet_idle_since = None;
            self.standby_background_dirty_since = None;
            self.idle_reclaim_tier = IdleReclaimTier::Active;
        }
    }

    /// CAS-unbinds the tracked main window [`NativeWindowHandle`] without disturbing any newer
    /// successor window handle.
    pub(super) fn unbind_main_window_handle(&mut self) {
        if let Some(expected) = self.main_native_handle.take() {
            self.ports
                .platform
                .window_frame
                .unbind_window_role(WindowRole::Main, Some(expected));
        }
    }

    /// CAS-unbinds the tracked pooled hover-preview [`NativeWindowHandle`].
    pub(super) fn unbind_hover_preview_handle(&mut self) {
        if let Some(expected) = self.hover_preview_native_handle.take() {
            self.ports
                .platform
                .window_focus
                .unbind_popup_window_role(WindowRole::HoverPreview, Some(expected));
        }
    }

    /// CAS-unbinds the tracked custom tray-menu [`NativeWindowHandle`].
    pub(super) fn unbind_tray_menu_handle(&mut self) {
        if let Some(expected) = self.tray_menu_native_handle.take() {
            self.ports
                .platform
                .window_focus
                .unbind_popup_window_role(WindowRole::TrayMenu, Some(expected));
        }
    }

    /// CAS-unbinds the tracked external context-popup [`NativeWindowHandle`].
    pub(super) fn unbind_context_popup_handle(&mut self) {
        if let Some(expected) = self.context_popup_native_handle.take() {
            self.ports
                .platform
                .window_focus
                .unbind_popup_window_role(WindowRole::ContextPopup, Some(expected));
        }
    }

    /// CAS-unbinds the tracked screen color-loupe [`NativeWindowHandle`].
    pub(super) fn unbind_color_loupe_handle(&mut self) {
        if let Some(expected) = self.color_loupe_native_handle.take() {
            self.ports
                .platform
                .window_focus
                .unbind_popup_window_role(WindowRole::ColorLoupe, Some(expected));
        }
    }

    /// Claims the single shared native transient popup slot for `kind`, closing any different
    /// transient popup that previously occupied it.
    pub(super) fn claim_transient_popup_slot(
        &mut self,
        kind: TransientPopupSlotKind,
        cx: &mut App,
    ) {
        if let Some(evicted) = self.machine.claim_transient_popup(kind) {
            match evicted {
                TransientPopupSlotKind::TrayMenu => self.close_tray_menu(cx),
                TransientPopupSlotKind::ContextMenu => self.close_external_context_menu(cx),
                TransientPopupSlotKind::ColorLoupe => self.close_color_loupe_picker(cx),
            }
        }
    }

    /// Releases `kind`'s ownership of the shared native transient popup slot when it closes.
    pub(super) fn release_transient_popup_slot(&mut self, kind: TransientPopupSlotKind) {
        self.machine.release_transient_popup(kind);
    }

    /// Creates the resident floating window directly parked in non-activating `MiniCapsuleIdle`
    /// standby (used for `--minimized` login autostart and Wayland fullscreen capsule remapping).
    pub(super) fn park_initial_capsule_standby(&mut self, cx: &mut App) {
        self.last_applied_topmost = None;
        self.awaiting_initial_focus = false;
        self.queue_focus(cbx_shell_fsm::FocusInput::PanelParked);
        self.suppress_focus_expand_until = Some(Instant::now() + Duration::from_millis(800));
        if self.active_window.is_some() {
            self.restore_capsule_from_fullscreen(cx);
            return;
        }
        self.ensure_window_mode(None, None, true, cx);
        self.transition_machine(ShellInput::CapsuleParked);
    }

    fn queue_destination(&self) -> Option<cbx_domain::ForegroundWindowToken> {
        let focus = &self.ports.platform.window_focus;
        if focus.is_own_process_foreground() {
            self.ports.capture().current_foreground_target()
        } else {
            focus.capture_foreground_window()
        }
    }

    pub(super) fn trigger_advance_paste_queue(&mut self, cx: &mut App) {
        if self.input.has_ime_composition() {
            return;
        }
        let snapshot = self.ports.paste().paste_queue_snapshot();
        if !snapshot.has_pending_items() {
            self.queue_release = None;
            self.advance_ready_queue(None, cx);
            return;
        }

        let mode = self.ports.config().snapshot_config().portable.paste_mode;
        let copy = mode == cbx_domain::PasteActionMode::CopyOnly;
        let immediate = copy
            || (self.queue_release.is_none()
                && !self.ports.platform.input.are_any_modifiers_held());
        let guard = QueuePasteGuard {
            mode,
            immediate,
            target: if copy { None } else { self.queue_destination() },
            head_generation: snapshot.head_generation,
            handoff: self.ports.paste().pending_paste_handoff(),
        };
        if immediate {
            self.queue_release = None;
            self.advance_ready_queue(Some(guard), cx);
            return;
        }
        let timing = cbx_platform::PasteTiming::DEFAULT;
        let now = Instant::now();
        let deadline = now + timing.modifier_max_wait;
        if let Some((burst, _)) = self.queue_release.as_mut()
            && burst.guard == guard
            && now < burst.deadline
        {
            // Only distinct presses for existing slots can extend the chord.
            if burst.remaining < snapshot.total.saturating_sub(snapshot.cursor) {
                burst.remaining += 1;
                burst.deadline = deadline;
            }
            return;
        }
        let weak = self.weak_self.clone();
        let task = cx.spawn(async move |cx| {
            loop {
                let delay = cx.update(|cx| {
                    let ctrl = weak.upgrade()?;
                    ctrl.borrow_mut().poll_queue_release(Instant::now(), cx)
                });
                let Some(delay) = delay else { break };
                cx.background_executor().timer(delay).await;
            }
        });
        self.queue_release = Some((
            QueueRelease {
                guard,
                remaining: 1,
                deadline,
            },
            task,
        ));
    }

    pub(super) fn poll_queue_release(&mut self, now: Instant, cx: &mut App) -> Option<Duration> {
        if self.input.has_ime_composition() {
            self.queue_release = None;
            return None;
        }
        let burst = self.queue_release.as_ref()?.0;
        let timing = cbx_platform::PasteTiming::DEFAULT;
        if now < burst.deadline && self.ports.platform.input.are_any_modifiers_held() {
            return Some(timing.modifier_poll_interval);
        }
        let current = self.ports.paste().paste_queue_snapshot();
        if now >= burst.deadline
            || !current.has_pending_items()
            || current.head_generation != burst.guard.head_generation
            || self.ports.paste().pending_paste_handoff() != burst.guard.handoff
            || self.queue_destination() != burst.guard.target
            || self.ports.config().snapshot_config().portable.paste_mode
                != cbx_domain::PasteActionMode::AutoPaste
        {
            self.queue_release = None;
            self.ports
                .shell()
                .push_toast(cbx_config::t!("queue.cancelled_toast").into_owned());
            self.ports
                .shell()
                .notify_ui(cbx_ipc::host::UiEvent::HistoryUpdated);
            return None;
        }
        let outcome = self.advance_ready_queue(Some(burst.guard), cx);
        if let Some(QueueAdvanceOutcome::Advanced { snapshot_after, .. }) = outcome
            && burst.remaining > 1
            && snapshot_after.has_pending_items()
        {
            let next = &mut self.queue_release.as_mut()?.0;
            next.guard.head_generation = snapshot_after.head_generation;
            next.guard.handoff = burst.guard.handoff.next_write();
            next.remaining -= 1;
            next.deadline = Instant::now() + timing.modifier_max_wait;
            // Yield the event loop between clipboard replacements.
            return Some(timing.focus_settle_delay);
        }
        self.queue_release = None;
        None
    }

    fn advance_ready_queue(
        &mut self,
        expected: Option<QueuePasteGuard>,
        cx: &mut App,
    ) -> Option<QueueAdvanceOutcome> {
        if expected.is_some() && self.is_full_panel_visible(cx) {
            self.close_hover_preview(cx);
            self.ports.paste().restore_foreground_now();
            let is_favorite = !self.main_window_hidden
                && self
                    .active_window
                    .as_ref()
                    .is_some_and(|(_, view)| view.read(cx).is_window_pinned());
            if !is_favorite {
                self.dismiss_panel_explicitly(420, cx);
            } else {
                self.enter_pinned_bystander(cx);
            }
        }
        // The host owns all feedback. Only an actual empty receipt should open the panel.
        match self.ports.paste().advance_sequential_paste_queue(expected) {
            Ok(outcome) => {
                if outcome == QueueAdvanceOutcome::Empty && !self.is_full_panel_visible(cx) {
                    self.show_panel(cx)
                }
                Some(outcome)
            }
            Err(_) => {
                tracing::debug!("sequential paste did not confirm progress");
                None
            }
        }
    }
    /// Permanently tears down the resident main window on application exit.
    pub(super) fn destroy_main_window(&mut self, cx: &mut App) {
        let _ = bump_effect_gen(&self.window_bounds_gen);
        let _ = bump_effect_gen(&self.window_focus_gen);
        self.main_window_opening = false;
        self.pending_open_standby = false;
        self.main_window_hidden = false;
        reset_window_input_arbiter();
        if let Some((handle, view)) = self.active_window.take() {
            let _ = handle.update(cx, |_, window, cx| {
                view.update(cx, |ws, cx| ws.retire_workspace(window, cx));
                window.remove_window();
            });
        }
        self.disarm_hotkey_release_watch();
        self.unbind_main_window_handle();
        self.run_input(
            cbx_shell_fsm::InputEvent::Cancel(cbx_shell_fsm::CancelReason::WindowLost),
            cx,
        );
        self.ports
            .platform
            .window_frame
            .set_main_window_no_activate_click(false);
        self.last_applied_topmost = None;
        self.awaiting_initial_focus = false;
        self.queue_focus(cbx_shell_fsm::FocusInput::PanelHidden);
        self.ports.control.trigger_mark_hidden();
    }

    /// Gracefully closes all auxiliary windows, unregisters platform event watches, cancels
    /// pending shell timers, flushes pending config writes, checkpoints both SQLite WAL journals,
    /// releases OS hotkey and tray handles, and exits the GPUI application.
    pub(super) fn shutdown_and_quit(&mut self, cx: &mut App) {
        self.capability_changes = None;
        self.ports.platform.input.set_passive_overlay_wakeup(None);
        self.ports
            .platform
            .window_focus
            .watch_foreground_changes(None);
        let _ = self.ports.platform.window_focus.watch_fullscreen(None);
        self.fullscreen_watch_armed = false;
        let _ = self.ports.platform.input.watch_pointer_buttons(None);
        self.pointer_watch_armed = false;
        let _ = self.ports.platform.input.watch_pointer_motion(None);
        self.pointer_motion_watch_armed = false;
        self.disarm_hotkey_release_watch();
        cbx_platform_shared::global_window_chrome().set_size_move_end_sink(None);
        self.focus_wake = None;
        self.deadlines.clear_all();
        self.remote_wake = None;
        self.close_all_pin_stickers(cx);
        self.destroy_hover_preview(cx);
        self.close_tray_menu(cx);
        self.close_external_context_menu(cx);
        self.close_color_loupe_picker(cx);
        self.destroy_main_window(cx);
        self.ports.shell().shutdown_gracefully();
        cx.quit();
    }
}
