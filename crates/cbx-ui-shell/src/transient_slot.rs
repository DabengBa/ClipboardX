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

    pub(super) fn trigger_advance_paste_queue(&mut self, cx: &mut App) {
        self.queue_release = None;
        let snapshot = self.ports.paste().paste_queue_snapshot();
        let pending = snapshot.has_pending_items();
        if pending
            && self.ports.config().snapshot_config().portable.paste_mode
                == cbx_domain::PasteActionMode::AutoPaste
            && self.ports.platform.input.are_any_modifiers_held()
        {
            // A hotkey fires on key-down. Wait only for this chord, off the UI call stack.
            let weak = self.weak_self.clone();
            let input = self.ports.platform.input.clone();
            let target = self.ports.platform.window_focus.capture_foreground_window();
            let handoff = self.ports.paste().pending_paste_handoff();
            let timing = cbx_platform::PasteTiming::DEFAULT;
            let deadline = Instant::now() + timing.modifier_max_wait;
            self.queue_release = Some(cx.spawn(async move |cx| {
                while input.are_any_modifiers_held() && Instant::now() < deadline {
                    cx.background_executor()
                        .timer(timing.modifier_poll_interval)
                        .await;
                }
                cx.update(|cx| {
                    let Some(ctrl) = weak.upgrade() else {
                        return;
                    };
                    let mut shell = ctrl.borrow_mut();
                    let current = shell.ports.paste().paste_queue_snapshot();
                    if handoff != shell.ports.paste().pending_paste_handoff()
                        || current.head_generation != snapshot.head_generation
                        || !current.has_pending_items()
                        || target
                            != shell
                                .ports
                                .platform
                                .window_focus
                                .capture_foreground_window()
                        || Instant::now() >= deadline
                        || input.are_any_modifiers_held()
                    {
                        shell
                            .ports
                            .shell()
                            .push_toast(cbx_config::t!("queue.cancelled_toast").into_owned());
                        shell
                            .ports
                            .shell()
                            .notify_ui(cbx_ipc::host::UiEvent::HistoryUpdated);
                        return;
                    }
                    shell.advance_ready_queue(true, cx);
                });
            }));
            return;
        }
        self.advance_ready_queue(pending, cx);
    }

    fn advance_ready_queue(&mut self, pending: bool, cx: &mut App) {
        if pending && self.is_full_panel_visible(cx) {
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
        match self.ports.paste().advance_sequential_paste_queue() {
            Ok(cbx_shell_fsm::QueueAdvanceOutcome::Empty) if !self.is_full_panel_visible(cx) => {
                self.show_panel(cx)
            }
            Ok(_) => {}
            Err(_) => tracing::debug!("sequential paste did not confirm progress"),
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
