//! One-shot timers for the shell's housekeeping and interactive deadlines: standby memory
//! reclamation, tray icon registration retries, post-launch storage trim, respawning failed
//! background workers, mouse-hold summon, hover preview open/leave grace, capsule hover dwell,
//! and context-menu aim corridor expiry. Each timer exists only while its condition holds and
//! is re-derived from shell state after every event the shell handles.

use std::rc::Rc;
use std::time::{Duration, Instant};

use cbx_domain::CapsuleExpandTrigger;
use cbx_shell_fsm::{
    IDLE_DEEP_RECLAIM_SECS, IDLE_LIGHT_RECLAIM_SECS, IdleReclaimTier,
    STANDBY_BACKGROUND_TRIM_COOLDOWN_SECS, StandbyReclaim,
};
use cbx_ui_primitives::MotionSpec;
use gpui_kit::{App, Task};

use crate::{FloatingStage, ShellAction, ShellController};

/// Interval between respawn attempts for a background worker whose thread failed to start.
const SUPERVISOR_RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// Housekeeping and gesture deadline kinds; each owns at most one pending timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShellDeadline {
    IdleReclaim,
    TrayRetry,
    StartupTrim,
    SupervisorRetry,
    MouseHold,
    HoverPreviewPending,
    HoverPreviewLeave,
    CapsuleHoverDwell,
    ContextMenuCorridor,
}

impl ShellDeadline {
    const ALL: [Self; 9] = [
        Self::IdleReclaim,
        Self::TrayRetry,
        Self::StartupTrim,
        Self::SupervisorRetry,
        Self::MouseHold,
        Self::HoverPreviewPending,
        Self::HoverPreviewLeave,
        Self::CapsuleHoverDwell,
        Self::ContextMenuCorridor,
    ];

    const fn slot(self) -> usize {
        match self {
            Self::IdleReclaim => 0,
            Self::TrayRetry => 1,
            Self::StartupTrim => 2,
            Self::SupervisorRetry => 3,
            Self::MouseHold => 4,
            Self::HoverPreviewPending => 5,
            Self::HoverPreviewLeave => 6,
            Self::CapsuleHoverDwell => 7,
            Self::ContextMenuCorridor => 8,
        }
    }
}

/// Pending housekeeping timers and the instant each was armed for.
#[derive(Default)]
pub(crate) struct DeadlineTimers {
    slots: [Option<Instant>; 9],
    host: Option<cbx_host::resident_timers::ResidentTimers<9>>,
    fallback: [Option<Task<()>>; 9],
}

impl DeadlineTimers {
    fn armed_for(&self, kind: ShellDeadline) -> Option<Instant> {
        self.slots[kind.slot()]
    }

    pub(crate) fn clear_all(&mut self) {
        *self = Self::default();
    }
}

/// When the next idle reclamation step is due, given the quiet-standby start and current tier.
pub(crate) fn idle_reclaim_due(
    quiet_since: Option<Instant>,
    tier: IdleReclaimTier,
    background_dirty_since: Option<Instant>,
    reclaim_allowed: bool,
    now: Instant,
) -> Option<Instant> {
    let since = quiet_since?;
    let delay = match tier {
        IdleReclaimTier::Active => IDLE_LIGHT_RECLAIM_SECS,
        IdleReclaimTier::LightReclaimed => IDLE_DEEP_RECLAIM_SECS,
        IdleReclaimTier::DeepReclaimed => {
            return background_dirty_since
                .map(|dirty| dirty + Duration::from_secs(STANDBY_BACKGROUND_TRIM_COOLDOWN_SECS));
        }
    };
    let at = since + Duration::from_secs(delay);
    // Reconciliation already checks due work. A blocker or transient window
    // borrow must not keep scheduling an immediate timer.
    (reclaim_allowed && at > now).then_some(at)
}

impl ShellController {
    /// Brings every one-shot timer and on-demand platform event watch in line with current shell state.
    pub(crate) fn sync_deadlines(&mut self, cx: &mut App) {
        let now = Instant::now();
        let cfg = self.ports.config().snapshot_config();
        let show_tray = cfg.portable.show_tray_icon;
        if !cfg.portable.mouse_trigger_button.is_enabled() {
            self.mouse_hold_fsm.reset();
        }
        self.sync_fullscreen_watch(&cfg, cx);
        self.sync_pointer_watch();
        self.sync_pointer_motion_watch(cx);
        self.sync_tray_visibility_and_retry(show_tray, now, cx);
        self.advance_idle_reclaim_state(now, cx);
        for kind in ShellDeadline::ALL {
            let due = self.deadline_due(kind, now, cx);
            if due == self.deadlines.armed_for(kind) {
                continue;
            }
            let index = kind.slot();
            if due.is_some()
                && self.deadlines.host.is_none()
                && let Some(wake) = self.remote_wake.clone()
            {
                match cbx_host::resident_timers::ResidentTimers::start(wake) {
                    Ok(clock) => self.deadlines.host = Some(clock),
                    Err(err) => tracing::warn!(%err,"using UI deadline fallback"),
                }
            }
            self.deadlines.slots[index] = due;
            self.deadlines.fallback[index] = None;
            if let Some(clock) = &self.deadlines.host {
                clock.replace(index, due);
            } else if let Some(at) = due {
                self.deadlines.fallback[index] = Some(self.spawn_deadline(kind, at, cx));
            }
        }
    }

    pub(crate) fn drain_host_deadlines(&mut self, cx: &mut App) {
        let Some(clock) = &self.deadlines.host else {
            return;
        };
        for (kind, at) in ShellDeadline::ALL.into_iter().zip(clock.take_ready()) {
            if let Some(at) = at {
                self.focus_dirty = true;
                self.on_deadline(kind, at, cx);
            }
        }
    }

    fn deadline_due(&self, kind: ShellDeadline, now: Instant, cx: &App) -> Option<Instant> {
        match kind {
            ShellDeadline::IdleReclaim => idle_reclaim_due(
                self.quiet_idle_since,
                self.idle_reclaim_tier,
                self.standby_background_dirty_since,
                self.standby_reclaim_plan(cx) != StandbyReclaim::Defer,
                now,
            ),
            ShellDeadline::TrayRetry => self.tray_retry.next_attempt_at(),
            ShellDeadline::StartupTrim => self.startup_trim_at,
            ShellDeadline::SupervisorRetry => self
                .ports
                .control
                .has_degraded_background_supervisors()
                .then(|| {
                    self.deadlines
                        .armed_for(kind)
                        .unwrap_or(now + SUPERVISOR_RETRY_INTERVAL)
                }),
            ShellDeadline::MouseHold => self.mouse_hold_fsm.pending_deadline(),
            ShellDeadline::HoverPreviewPending => self.hover_preview_pending_due(),
            ShellDeadline::HoverPreviewLeave => self.hover_preview_leave_due(),
            ShellDeadline::CapsuleHoverDwell => self.capsule_hover_dwell_due(cx),
            ShellDeadline::ContextMenuCorridor => self.context_menu_corridor_due(),
        }
    }

    fn capsule_hover_dwell_due(&self, cx: &App) -> Option<Instant> {
        if self.main_window_hidden {
            return None;
        }
        let (_, view) = self.active_window.as_ref()?;
        let ws = view.read(cx);
        if ws.stage == FloatingStage::MiniCapsuleIdle
            && ws.capsule_expand_trigger == CapsuleExpandTrigger::Hover
            && ws.is_pointer_over
            && !ws.suppress_hover_until_leave
            && !ws.pending_stage_transition
        {
            ws.hover_entered_at
                .map(|entered| entered + Duration::from_millis(MotionSpec::CAPSULE_HOVER_OPEN_MS))
        } else {
            None
        }
    }

    fn spawn_deadline(&self, kind: ShellDeadline, at: Instant, cx: &mut App) -> Task<()> {
        let delay = at.saturating_duration_since(Instant::now());
        let tx = self.action_tx.clone();
        let wake = Rc::clone(&self.wake_drain);
        cx.spawn(async move |cx| {
            cx.background_executor().timer(delay).await;
            if tx.send(ShellAction::Deadline(kind, at)).is_ok() {
                wake();
            }
        })
    }

    /// A one-shot timer fired; stale messages from cancelled or rescheduled timers are
    /// ignored so backoff intervals, idle tiers, and gesture delays never jump ahead.
    pub(crate) fn on_deadline(&mut self, kind: ShellDeadline, armed_for: Instant, cx: &mut App) {
        if self.deadlines.armed_for(kind) != Some(armed_for) {
            return;
        }
        self.deadlines.slots[kind.slot()] = None;
        self.deadlines.fallback[kind.slot()] = None;
        let now = armed_for.max(Instant::now());
        match kind {
            ShellDeadline::IdleReclaim => self.advance_idle_reclaim_state(now, cx),
            ShellDeadline::TrayRetry => {
                let show = self
                    .ports
                    .config()
                    .snapshot_config()
                    .portable
                    .show_tray_icon;
                self.sync_tray_visibility_and_retry(show, now, cx);
            }
            ShellDeadline::StartupTrim => {
                if self.startup_trim_at.is_some_and(|due| now >= due) {
                    self.startup_trim_at = None;
                    self.ports.data().reclaim_storage_memory();
                }
            }
            ShellDeadline::SupervisorRetry => {
                self.ports.control.poll_background_supervisors();
            }
            ShellDeadline::MouseHold => {
                self.on_mouse_hold_deadline(now, cx);
            }
            ShellDeadline::HoverPreviewPending | ShellDeadline::HoverPreviewLeave => {
                self.evaluate_hover_preview_lifecycle(None, now, cx);
            }
            ShellDeadline::CapsuleHoverDwell => {
                self.evaluate_pointer_hover(None, now, cx);
            }
            ShellDeadline::ContextMenuCorridor => {
                self.evaluate_context_menu_hover(None, now, cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_reclaim_steps_follow_the_tier() {
        let since = Instant::now();
        assert_eq!(
            idle_reclaim_due(None, IdleReclaimTier::Active, None, true, since),
            None
        );
        assert_eq!(
            idle_reclaim_due(Some(since), IdleReclaimTier::Active, None, true, since),
            Some(since + Duration::from_secs(IDLE_LIGHT_RECLAIM_SECS))
        );
        assert_eq!(
            idle_reclaim_due(
                Some(since),
                IdleReclaimTier::LightReclaimed,
                None,
                true,
                since
            ),
            Some(since + Duration::from_secs(IDLE_DEEP_RECLAIM_SECS))
        );
        assert_eq!(
            idle_reclaim_due(
                Some(since),
                IdleReclaimTier::DeepReclaimed,
                None,
                true,
                since
            ),
            None,
            "deep standby only wakes again for background captures"
        );
        let dirty = since + Duration::from_secs(70);
        assert_eq!(
            idle_reclaim_due(
                Some(since),
                IdleReclaimTier::DeepReclaimed,
                Some(dirty),
                true,
                since
            ),
            Some(dirty + Duration::from_secs(STANDBY_BACKGROUND_TRIM_COOLDOWN_SECS))
        );
    }

    #[test]
    fn counterexample_blocked_or_already_due_reclaim_does_not_rearm_a_timer() {
        let since = Instant::now();
        let due = since + Duration::from_secs(IDLE_DEEP_RECLAIM_SECS);
        assert_eq!(
            idle_reclaim_due(
                Some(since),
                IdleReclaimTier::LightReclaimed,
                None,
                false,
                since
            ),
            None,
        );
        assert_eq!(
            idle_reclaim_due(
                Some(since),
                IdleReclaimTier::LightReclaimed,
                None,
                true,
                due
            ),
            None,
            "reconciliation handles an eligible due step without starting a zero-delay loop",
        );
    }

    #[gpui_kit::test]
    fn counterexample_modal_defers_deep_reclaim_and_close_resumes_without_polling(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use cbx_domain::{CapturedClipboardEvent, ClipboardPayload, WindowBlurBehavior};
        use cbx_host::test_support::{IsolatedTestDir, build_test_runtime};
        use cbx_ui_core::test_support::acquire_headless_ui_test_lock;

        let _serial = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("deep_idle_modal_resume");
        let Some(runtime) = build_test_runtime(&dir) else {
            return;
        };
        runtime.config().update_config(|config| {
            config.portable.blur_behavior = WindowBlurBehavior::AutoHide;
            config.portable.show_tray_icon = false;
            config.portable.pin_hide_panel_after_pin = false;
        });
        let pinned_item = runtime
            .history()
            .ingest_event(CapturedClipboardEvent {
                payload: ClipboardPayload::Image {
                    png_bytes: include_bytes!("../../../assets/brand/tray_icon_64.png").to_vec(),
                    width: 64,
                    height: 64,
                },
                native_formats: Vec::new(),
                source_app_name: None,
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 1_700_000_500_000,
            })
            .expect("ingest image fixture")
            .expect("image is eligible for a sticker");
        cx.update(gpui_kit::init);
        let controller = cx.update(|cx| ShellController::build(Rc::clone(&runtime), cx));
        cx.update(|cx| controller.borrow_mut().show_panel(cx));
        cx.run_until_parked();
        for _ in 0..2 {
            cx.update(|cx| controller.borrow_mut().open_pin_sticker(pinned_item, cx));
            cx.run_until_parked();
        }
        let old = cx.update(|cx| {
            let mut shell = controller.borrow_mut();
            assert_eq!(shell.pin_stickers.len(), 2);
            let first_view = shell.pin_stickers[0].3.read(cx);
            let first = first_view
                .payload
                .image
                .as_ref()
                .expect("first sticker image");
            let second = shell.pin_stickers[1]
                .3
                .read(cx)
                .payload
                .image
                .as_ref()
                .expect("second sticker image");
            assert!(first.ptr_eq(second));
            let (data, _, privacy) = shell.ports.query().live_epochs();
            assert!(
                first_view
                    .reusable_image_for(
                        &first_view.payload.item,
                        (data, cbx_domain::PrivacyEpoch(privacy.0.wrapping_add(1))),
                    )
                    .is_none(),
                "an open sticker must not lend pixels across authorization epochs",
            );
            let (old, _) = shell.active_window.as_ref().expect("history window");
            let old = *old;
            shell.main_window_hidden = true;
            shell.idle_reclaim_tier = IdleReclaimTier::Active;
            shell.quiet_idle_since = Some(Instant::now() - Duration::from_secs(120));
            assert!(cx.windows().contains(&old));
            old
        });

        let dialog = runtime.enter_modal_dialog();
        cx.update(|cx| {
            let mut shell = controller.borrow_mut();
            shell.sync_deadlines(cx);
            assert_eq!(shell.idle_reclaim_tier, IdleReclaimTier::Active);
            assert_eq!(shell.deadlines.armed_for(ShellDeadline::IdleReclaim), None);
            assert!(cx.windows().contains(&old));
        });

        drop(dialog);
        cx.update(|cx| {
            let mut shell = controller.borrow_mut();
            shell.sync_deadlines(cx);
            assert_eq!(shell.idle_reclaim_tier, IdleReclaimTier::DeepReclaimed);
            assert!(shell.active_window.is_none());
            assert!(!cx.windows().contains(&old));
            for (_, handle, _, view) in &shell.pin_stickers {
                assert!(cx.windows().contains(handle));
                assert!(view.read(cx).payload.image.is_some());
            }
        });

        cx.update(|cx| controller.borrow_mut().show_panel(cx));
        cx.run_until_parked();
        cx.update(|cx| {
            let shell = controller.borrow();
            let (new, _) = shell
                .active_window
                .as_ref()
                .expect("reopened history window");
            assert_ne!(*new, old);
            assert_eq!(shell.idle_reclaim_tier, IdleReclaimTier::Active);
            assert!(cx.windows().contains(new));
        });
        runtime.shell().shutdown_gracefully();
        runtime.history().shutdown();
    }

    #[gpui_kit::test]
    fn counterexample_event_driven_fullscreen_mouse_hold_and_quiet_standby_watch_lifecycle(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use cbx_config::AppPaths;
        use cbx_domain::{MouseTriggerButton, WindowBlurBehavior};
        use cbx_host::platform_bundle::resolve_headless_test_platform_bundle;
        use cbx_host::test_support::IsolatedTestDir;
        use cbx_platform::{
            GlobalHotkeySlots, HotkeyRegistrationIssueCallback, HotkeySubscription, InputBackend,
            PasteShortcut, PlatformBackends, PlatformBundle,
        };
        use cbx_platform_shared::{FullscreenChange, PointerButton, PointerButtonEvent};
        use cbx_ui_core::test_support::acquire_headless_ui_test_lock;

        struct PointerState {
            left_down: AtomicBool,
        }

        struct ControlledInput {
            state: Arc<PointerState>,
        }

        struct EmptyHotkeySubscription;

        impl HotkeySubscription for EmptyHotkeySubscription {
            fn poll_event(&self) -> Option<cbx_platform_shared::input::TimedHotkey> {
                None
            }
        }

        impl InputBackend for ControlledInput {
            fn is_hotkey_modifier_held(&self, _hotkey_spec: &str) -> bool {
                false
            }

            fn is_hotkey_main_key_held(&self, _hotkey_spec: &str) -> bool {
                false
            }

            fn are_any_modifiers_held(&self) -> bool {
                false
            }

            fn is_left_mouse_button_down(&self) -> bool {
                self.state.left_down.load(Ordering::Acquire)
            }

            fn is_any_mouse_button_down(&self) -> bool {
                self.is_left_mouse_button_down()
            }

            fn is_accessibility_trusted(&self) -> bool {
                true
            }

            fn send_native_paste_with_shortcut(
                &self,
                _shortcut: PasteShortcut,
                _target: Option<cbx_domain::ForegroundWindowToken>,
            ) -> Option<Result<(), cbx_domain::PlatformError>> {
                Some(Ok(()))
            }

            fn send_native_key_tap(
                &self,
                _key: cbx_domain::SimulatedKey,
            ) -> Option<Result<(), cbx_domain::PlatformError>> {
                Some(Ok(()))
            }

            fn register_global_hotkeys(
                &self,
                _slots: &GlobalHotkeySlots,
                _required_slot: Option<cbx_domain::HotkeyEventKind>,
                _on_issue: HotkeyRegistrationIssueCallback,
            ) -> Result<Box<dyn HotkeySubscription>, cbx_domain::PlatformError> {
                Ok(Box::new(EmptyHotkeySubscription))
            }
        }

        let _serial = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("event_driven_shell_watches");
        let base = resolve_headless_test_platform_bundle();
        let pointer_state = Arc::new(PointerState {
            left_down: AtomicBool::new(false),
        });
        let custom = PlatformBundle::from_backends(PlatformBackends {
            window_frame: Arc::clone(&base.window_frame),
            window_focus: Arc::clone(&base.window_focus),
            display: Arc::clone(&base.display),
            clipboard: Arc::clone(&base.clipboard),
            input: Arc::new(ControlledInput {
                state: Arc::clone(&pointer_state),
            }),
            drag: Arc::clone(&base.drag),
            desktop: Arc::clone(&base.desktop),
            system: Arc::clone(&base.system),
            suppressor: base.suppressor.clone(),
        });
        let runtime = cbx_host::runtime::AppRuntime::new_for_headless_ui_test_with_platform(
            AppPaths::from_root(dir.path()),
            Arc::new(custom),
        )
        .unwrap_or_else(|err| panic!("failed to bootstrap isolated shell test runtime: {err}"));
        runtime.config().update_config(|c| {
            c.portable.blur_behavior = WindowBlurBehavior::DockRightCapsule;
            c.portable.hide_capsule_in_fullscreen = true;
            c.portable.mouse_trigger_button = MouseTriggerButton::MiddleClickHold;
            c.portable.mouse_hold_threshold_ms = 250;
        });

        cx.update(gpui_kit::init);
        let controller = cx.update(|cx| ShellController::build(std::rc::Rc::clone(&runtime), cx));
        cx.update(|cx| {
            let mut shell = controller.borrow_mut();
            shell.remote_wake = Some(std::sync::Arc::new(|| {}));
            shell.main_window_hidden = true;
            shell.sync_deadlines(cx);
            assert!(
                !shell.pointer_motion_watch_armed,
                "quiet hidden standby must keep desktop pointer motion watch disarmed"
            );
            assert_eq!(shell.deadlines.armed_for(ShellDeadline::MouseHold), None);
            assert_eq!(
                shell
                    .deadlines
                    .armed_for(ShellDeadline::HoverPreviewPending),
                None
            );
            assert_eq!(
                shell.deadlines.armed_for(ShellDeadline::HoverPreviewLeave),
                None
            );

            // Isolate the platform left-button query used by the middle-hold path and exercise
            // both edges before starting the middle-button gesture.
            pointer_state.left_down.store(true, Ordering::Release);
            shell.on_pointer_button(
                PointerButtonEvent {
                    occurred_at: Instant::now(),
                    button: PointerButton::Left,
                    pressed: true,
                    position: (400, 400),
                    over_own_window: false,
                },
                cx,
            );
            shell.on_pointer_button(
                PointerButtonEvent {
                    occurred_at: Instant::now(),
                    button: PointerButton::Middle,
                    pressed: true,
                    position: (400, 400),
                    over_own_window: false,
                },
                cx,
            );
            shell.sync_deadlines(cx);
            assert!(!shell.mouse_hold_fsm.is_holding());
            assert_eq!(shell.deadlines.armed_for(ShellDeadline::MouseHold), None);
            shell.on_pointer_button(
                PointerButtonEvent {
                    occurred_at: Instant::now(),
                    button: PointerButton::Middle,
                    pressed: false,
                    position: (400, 400),
                    over_own_window: false,
                },
                cx,
            );
            pointer_state.left_down.store(false, Ordering::Release);
            shell.on_pointer_button(
                PointerButtonEvent {
                    occurred_at: Instant::now(),
                    button: PointerButton::Left,
                    pressed: false,
                    position: (400, 400),
                    over_own_window: false,
                },
                cx,
            );

            // Mouse-hold press arms the motion watch and one-shot deadline; drifting past
            // threshold and moving back to origin immediately cancels both without polling.
            let t0 = Instant::now();
            shell.on_pointer_button(
                PointerButtonEvent {
                    occurred_at: t0,
                    button: PointerButton::Middle,
                    pressed: true,
                    position: (400, 400),
                    over_own_window: false,
                },
                cx,
            );
            shell.sync_deadlines(cx);
            assert!(shell.mouse_hold_fsm.is_holding());
            assert!(
                shell
                    .deadlines
                    .armed_for(ShellDeadline::MouseHold)
                    .is_some()
            );

            shell.on_pointer_moved((430, 400), cx);
            shell.on_pointer_moved((400, 400), cx);
            shell.sync_deadlines(cx);
            assert!(!shell.mouse_hold_fsm.is_holding());
            assert_eq!(shell.deadlines.armed_for(ShellDeadline::MouseHold), None);
            assert!(
                !shell.pointer_motion_watch_armed,
                "cancelling mouse hold must disarm pointer motion watch immediately"
            );

            // Fullscreen enter/exit events transition state without any polling interval.
            shell.on_fullscreen_changed(
                FullscreenChange {
                    occurred_at: Instant::now(),
                    fullscreen: true,
                },
                cx,
            );
            assert!(shell.last_fullscreen_active);
            shell.on_fullscreen_changed(
                FullscreenChange {
                    occurred_at: Instant::now(),
                    fullscreen: false,
                },
                cx,
            );
            assert!(!shell.last_fullscreen_active);

            // Disabling hide_capsule_in_fullscreen disarms fullscreen watch cleanly.
            runtime.config().update_config(|c| {
                c.portable.hide_capsule_in_fullscreen = false;
            });
            shell.sync_deadlines(cx);
            assert!(!shell.fullscreen_watch_armed);
        });

        runtime.shell().shutdown_gracefully();
        runtime.history().shutdown();
    }

    #[gpui_kit::test]
    fn counterexample_quiet_standby_has_zero_periodic_scans_and_wakes_immediately_on_event(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use cbx_domain::WindowBlurBehavior;
        use cbx_host::test_support::{IsolatedTestDir, build_test_runtime};
        use cbx_ui_core::test_support::acquire_headless_ui_test_lock;

        let _serial = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("quiet_standby_zero_periodic_scans");
        let Some(runtime) = build_test_runtime(&dir) else {
            return;
        };
        runtime.config().update_config(|c| {
            c.portable.blur_behavior = WindowBlurBehavior::AutoHide;
            c.portable.show_tray_icon = false;
            c.portable.hide_capsule_in_fullscreen = false;
        });

        cx.update(gpui_kit::init);
        let controller = cx.update(|cx| ShellController::build(std::rc::Rc::clone(&runtime), cx));
        cx.update(|cx| {
            let mut shell = controller.borrow_mut();
            shell.main_window_hidden = true;
            shell.startup_trim_at = None;
            // Drain any initial bootstrap UI snapshot before entering steady deep standby.
            shell.drain_and_reconcile(cx);
            shell.quiet_idle_since = Some(Instant::now() - Duration::from_secs(120));
            shell.standby_background_dirty_since = None;
            shell.idle_reclaim_tier = IdleReclaimTier::DeepReclaimed;
            shell.drain_and_reconcile(cx);
        });
        // Settle the one-shot startup blur-suppression deadline (400ms) first so the shell enters
        // steady quiet standby with zero armed timers.
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();

        let count_before_quiet = cx.read(|_| {
            let shell = controller.borrow();
            assert!(
                shell.focus_wake.is_none(),
                "steady quiet standby must not keep focus wake timers armed"
            );
            for kind in ShellDeadline::ALL {
                assert_eq!(
                    shell.deadlines.armed_for(kind),
                    None,
                    "steady deep standby must not leave deadline {kind:?} armed"
                );
            }
            shell.reconcile_count
        });
        // Advance virtual clock across 5 full minutes of quiet standby: with the adaptive poll
        // pump removed, the shell must perform zero periodic scans.
        cx.executor().advance_clock(Duration::from_secs(300));
        cx.run_until_parked();
        let count_after_quiet = cx.read(|_| controller.borrow().reconcile_count);
        assert_eq!(
            count_after_quiet, count_before_quiet,
            "quiet standby must trigger zero periodic shell scans"
        );

        // Delivering an explicit event wakes the shell immediately.
        cx.update(|_| {
            let shell = controller.borrow();
            let _ = shell.action_tx.send(ShellAction::WakeStandby);
            (shell.wake_drain)();
        });
        cx.run_until_parked();
        let count_after_event = cx.read(|_| controller.borrow().reconcile_count);
        assert_eq!(
            count_after_event,
            count_before_quiet + 1,
            "explicit event must wake drain_and_reconcile immediately"
        );

        runtime.shell().shutdown_gracefully();
        runtime.history().shutdown();
    }
}
