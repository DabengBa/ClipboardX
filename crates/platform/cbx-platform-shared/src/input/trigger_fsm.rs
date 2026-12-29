//! Pure state machine driving `Toggle`, `HoldToPeek`, and `SmartHybrid` window visibility.

use std::time::Instant;

use cbx_domain::HotkeyTriggerMode;

/// Monotonic identity assigned to each visible hotkey-triggered panel session.
///
/// Release observers bind to the active [`TriggerSessionId`] when registered so a delayed
/// key-up delivered after hide, rebind, or a fresh summon with the same shortcut cannot affect
/// a newer session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TriggerSessionId(u64);

impl TriggerSessionId {
    /// Returns the raw non-zero session number.
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// Pure state machine driving `Toggle`, `HoldToPeek`, and `SmartHybrid` window visibility.
#[derive(Debug, Clone)]
pub struct HotkeyTriggerStateMachine {
    visible: bool,
    pressed_at: Option<Instant>,
    hold_session_active: bool,
    next_session_seq: u64,
    active_session: Option<TriggerSessionId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerOutcome {
    None,
    Show,
    Hide,
}

impl Default for HotkeyTriggerStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl HotkeyTriggerStateMachine {
    pub const fn new() -> Self {
        Self {
            visible: false,
            pressed_at: None,
            hold_session_active: false,
            next_session_seq: 1,
            active_session: None,
        }
    }

    pub const fn is_visible(&self) -> bool {
        self.visible
    }

    pub const fn needs_modifier_polling(&self) -> bool {
        self.visible && self.hold_session_active
    }

    /// Returns the active hotkey-triggered session identity when a hold/toggle session is live.
    pub const fn active_session(&self) -> Option<TriggerSessionId> {
        if self.visible {
            self.active_session
        } else {
            None
        }
    }

    /// Timestamp of the current physical press, independent of presentation latency.
    pub const fn active_press_started_at(&self) -> Option<Instant> {
        if self.visible { self.pressed_at } else { None }
    }

    fn allocate_session(&mut self) -> TriggerSessionId {
        let raw = self.next_session_seq.max(1);
        let next = raw.wrapping_add(1);
        self.next_session_seq = if next == 0 { 1 } else { next };
        TriggerSessionId(raw)
    }

    pub fn on_hotkey_pressed(&mut self, mode: HotkeyTriggerMode, now: Instant) -> TriggerOutcome {
        if self.visible {
            if self.hold_session_active {
                return TriggerOutcome::None;
            }
            self.visible = false;
            self.pressed_at = None;
            self.hold_session_active = false;
            self.active_session = None;
            return TriggerOutcome::Hide;
        }

        let session = self.allocate_session();
        self.visible = true;
        self.pressed_at = Some(now);
        self.active_session = Some(session);
        self.hold_session_active = matches!(
            mode,
            HotkeyTriggerMode::HoldToPeek | HotkeyTriggerMode::SmartHybrid
        );
        TriggerOutcome::Show
    }

    /// Evaluates a key-up transition scoped to `session`.
    ///
    /// Events belonging to a superseded or hidden session, or stamped earlier than the current
    /// session's press instant, are rejected with zero state mutation.
    pub fn on_hotkey_release_event(
        &mut self,
        session: TriggerSessionId,
        mode: HotkeyTriggerMode,
        main_key_held: bool,
        modifier_held: bool,
        hold_threshold_ms: u64,
        now: Instant,
    ) -> TriggerOutcome {
        if !self.visible || self.active_session != Some(session) {
            return TriggerOutcome::None;
        }
        if self.pressed_at.is_some_and(|pressed| now < pressed) {
            return TriggerOutcome::None;
        }
        self.on_modifier_tick(mode, main_key_held || modifier_held, hold_threshold_ms, now)
    }

    pub fn on_modifier_tick(
        &mut self,
        mode: HotkeyTriggerMode,
        modifier_still_held: bool,
        hold_threshold_ms: u64,
        now: Instant,
    ) -> TriggerOutcome {
        if !self.visible || !self.hold_session_active || modifier_still_held {
            return TriggerOutcome::None;
        }
        if self.pressed_at.is_some_and(|pressed| now < pressed) {
            return TriggerOutcome::None;
        }

        match mode {
            HotkeyTriggerMode::Toggle => {
                self.hold_session_active = false;
                TriggerOutcome::None
            }
            HotkeyTriggerMode::HoldToPeek => {
                self.visible = false;
                self.hold_session_active = false;
                self.pressed_at = None;
                self.active_session = None;
                TriggerOutcome::Hide
            }
            HotkeyTriggerMode::SmartHybrid => {
                let held_ms = self
                    .pressed_at
                    .map(|t| now.saturating_duration_since(t).as_millis() as u64)
                    .unwrap_or(0);
                self.hold_session_active = false;
                if held_ms >= hold_threshold_ms {
                    self.visible = false;
                    self.pressed_at = None;
                    self.active_session = None;
                    TriggerOutcome::Hide
                } else {
                    TriggerOutcome::None
                }
            }
        }
    }

    pub fn mark_hidden(&mut self) {
        self.visible = false;
        self.pressed_at = None;
        self.hold_session_active = false;
        self.active_session = None;
    }

    pub fn mark_shown(&mut self) {
        self.visible = true;
    }

    /// Disarms any active `HoldToPeek` / `SmartHybrid` modifier-release auto-hide session once the
    /// user explicitly interacts with the summoned panel via keyboard or pointer.
    pub fn mark_interacted(&mut self) {
        self.hold_session_active = false;
    }

    /// Disarms the active hold-release expectation when the OS key-up observer is refused or loses
    /// permission so the visible panel degrades cleanly to toggle behavior instead of latching
    /// `hold_session_active` forever.
    pub fn disarm_hold_session(&mut self) {
        self.hold_session_active = false;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn counterexample_slow_380ms_win_v_chord_stays_open_and_user_interaction_disarms_hold_hide() {
        let default_threshold = cbx_domain::AppConfig::DEFAULT_HOLD_THRESHOLD_MS;
        let t0 = Instant::now();

        let mut slow_tap = HotkeyTriggerStateMachine::new();
        assert_eq!(
            slow_tap.on_hotkey_pressed(HotkeyTriggerMode::SmartHybrid, t0),
            TriggerOutcome::Show
        );
        assert_eq!(
            slow_tap.on_modifier_tick(
                HotkeyTriggerMode::SmartHybrid,
                false,
                default_threshold,
                t0 + Duration::from_millis(380),
            ),
            TriggerOutcome::None
        );
        assert!(slow_tap.is_visible());

        let mut interacted = HotkeyTriggerStateMachine::new();
        assert_eq!(
            interacted.on_hotkey_pressed(HotkeyTriggerMode::SmartHybrid, t0),
            TriggerOutcome::Show
        );
        interacted.mark_interacted();
        assert!(!interacted.needs_modifier_polling());
        assert_eq!(
            interacted.on_modifier_tick(
                HotkeyTriggerMode::SmartHybrid,
                false,
                default_threshold,
                t0 + Duration::from_millis(700),
            ),
            TriggerOutcome::None
        );
        assert!(interacted.is_visible());

        let mut peek = HotkeyTriggerStateMachine::new();
        assert_eq!(
            peek.on_hotkey_pressed(HotkeyTriggerMode::SmartHybrid, t0),
            TriggerOutcome::Show
        );
        assert_eq!(
            peek.on_modifier_tick(
                HotkeyTriggerMode::SmartHybrid,
                false,
                default_threshold,
                t0 + Duration::from_millis(620),
            ),
            TriggerOutcome::Hide
        );
        assert!(!peek.is_visible());
    }

    #[test]
    fn property_hotkey_trigger_fsm_smart_hybrid_monotonic_across_durations_and_interaction_states()
    {
        let t0 = Instant::now();
        for threshold_ms in [250_u64, 500, 800] {
            for interacted in [false, true] {
                for held_ms in (0_u64..=1100).step_by(50) {
                    let mut sm = HotkeyTriggerStateMachine::new();
                    assert_eq!(
                        sm.on_hotkey_pressed(HotkeyTriggerMode::SmartHybrid, t0),
                        TriggerOutcome::Show
                    );
                    if interacted {
                        sm.mark_interacted();
                    }
                    let outcome = sm.on_modifier_tick(
                        HotkeyTriggerMode::SmartHybrid,
                        false,
                        threshold_ms,
                        t0 + Duration::from_millis(held_ms),
                    );
                    let expected_hide = !interacted && held_ms >= threshold_ms;
                    assert_eq!(
                        outcome,
                        if expected_hide {
                            TriggerOutcome::Hide
                        } else {
                            TriggerOutcome::None
                        }
                    );
                    assert_eq!(sm.is_visible(), !expected_hide);
                }
            }
        }
    }

    #[test]
    fn property_hotkey_trigger_main_or_modifier_release_order_and_single_trigger_while_held() {
        let t0 = Instant::now();
        for mode in [
            HotkeyTriggerMode::HoldToPeek,
            HotkeyTriggerMode::SmartHybrid,
        ] {
            for main_released_first in [true, false] {
                let mut sm = HotkeyTriggerStateMachine::new();
                assert_eq!(sm.on_hotkey_pressed(mode, t0), TriggerOutcome::Show);
                let Some(session) = sm.active_session() else {
                    panic!("expected active trigger session after Show");
                };
                for repeat_ms in [50_u64, 150, 300] {
                    assert_eq!(
                        sm.on_hotkey_pressed(mode, t0 + Duration::from_millis(repeat_ms)),
                        TriggerOutcome::None
                    );
                }
                let (mid_main, mid_mod) = if main_released_first {
                    (false, true)
                } else {
                    (true, false)
                };
                assert_eq!(
                    sm.on_hotkey_release_event(
                        session,
                        mode,
                        mid_main,
                        mid_mod,
                        500,
                        t0 + Duration::from_millis(600),
                    ),
                    TriggerOutcome::None
                );
                assert!(sm.is_visible());
                assert!(sm.needs_modifier_polling());

                assert_eq!(
                    sm.on_hotkey_release_event(
                        session,
                        mode,
                        false,
                        false,
                        500,
                        t0 + Duration::from_millis(650),
                    ),
                    TriggerOutcome::Hide
                );
                assert!(!sm.is_visible());
                assert!(!sm.needs_modifier_polling());
                assert_eq!(sm.active_session(), None);
            }
        }
    }

    #[test]
    fn counterexample_stale_session_and_predated_release_never_affect_newer_session() {
        let t0 = Instant::now();
        for mode in [
            HotkeyTriggerMode::Toggle,
            HotkeyTriggerMode::HoldToPeek,
            HotkeyTriggerMode::SmartHybrid,
        ] {
            let mut sm = HotkeyTriggerStateMachine::new();
            assert_eq!(sm.on_hotkey_pressed(mode, t0), TriggerOutcome::Show);
            let Some(session_a) = sm.active_session() else {
                panic!("expected session A");
            };

            sm.mark_hidden();
            assert_eq!(sm.active_session(), None);

            let t_b = t0 + Duration::from_millis(1_000);
            assert_eq!(sm.on_hotkey_pressed(mode, t_b), TriggerOutcome::Show);
            let Some(session_b) = sm.active_session() else {
                panic!("expected session B");
            };
            assert_ne!(session_a, session_b);

            // Delayed release stamped for session A must be rejected with zero side effects.
            assert_eq!(
                sm.on_hotkey_release_event(
                    session_a,
                    mode,
                    false,
                    false,
                    300,
                    t_b + Duration::from_millis(600),
                ),
                TriggerOutcome::None
            );
            assert!(sm.is_visible());
            assert_eq!(sm.active_session(), Some(session_b));

            // A release carrying session B's ID but stamped earlier than session B's press is
            // also rejected so clock/queue reordering cannot prematurely end session B.
            assert_eq!(
                sm.on_hotkey_release_event(
                    session_b,
                    mode,
                    false,
                    false,
                    300,
                    t0 + Duration::from_millis(400),
                ),
                TriggerOutcome::None
            );
            assert!(sm.is_visible());
            assert_eq!(sm.active_session(), Some(session_b));

            // Session B's genuine release runs exactly once; a duplicate release is a no-op.
            let expected = match mode {
                HotkeyTriggerMode::Toggle => TriggerOutcome::None,
                HotkeyTriggerMode::HoldToPeek | HotkeyTriggerMode::SmartHybrid => {
                    TriggerOutcome::Hide
                }
            };
            assert_eq!(
                sm.on_hotkey_release_event(
                    session_b,
                    mode,
                    false,
                    false,
                    300,
                    t_b + Duration::from_millis(300),
                ),
                expected
            );
            assert_eq!(
                sm.on_hotkey_release_event(
                    session_b,
                    mode,
                    false,
                    false,
                    300,
                    t_b + Duration::from_millis(350),
                ),
                TriggerOutcome::None
            );
        }
    }

    #[test]
    fn counterexample_disarm_hold_session_restores_toggle_dismissal_without_release_watch() {
        let t0 = Instant::now();
        for mode in [
            HotkeyTriggerMode::HoldToPeek,
            HotkeyTriggerMode::SmartHybrid,
        ] {
            let mut sm = HotkeyTriggerStateMachine::new();
            assert_eq!(sm.on_hotkey_pressed(mode, t0), TriggerOutcome::Show);
            assert!(sm.needs_modifier_polling());
            sm.disarm_hold_session();
            assert!(!sm.needs_modifier_polling());
            assert!(sm.is_visible());
            assert_eq!(
                sm.on_hotkey_pressed(mode, t0 + Duration::from_millis(100)),
                TriggerOutcome::Hide
            );
            assert!(!sm.is_visible());
            assert_eq!(sm.active_session(), None);
        }
    }

    #[test]
    fn property_smart_hybrid_threshold_boundary_before_equal_and_after() {
        let t0 = Instant::now();
        for threshold_ms in [150_u64, 300, 500] {
            for (delta_ms, expect_hide) in [
                (threshold_ms.saturating_sub(1), false),
                (threshold_ms, true),
                (threshold_ms.saturating_add(1), true),
            ] {
                let mut sm = HotkeyTriggerStateMachine::new();
                assert_eq!(
                    sm.on_hotkey_pressed(HotkeyTriggerMode::SmartHybrid, t0),
                    TriggerOutcome::Show
                );
                let Some(session) = sm.active_session() else {
                    panic!("expected session");
                };
                let out = sm.on_hotkey_release_event(
                    session,
                    HotkeyTriggerMode::SmartHybrid,
                    false,
                    false,
                    threshold_ms,
                    t0 + Duration::from_millis(delta_ms),
                );
                assert_eq!(
                    out,
                    if expect_hide {
                        TriggerOutcome::Hide
                    } else {
                        TriggerOutcome::None
                    }
                );
                assert_eq!(sm.is_visible(), !expect_hide);
                // Duplicate release after threshold evaluation must never double-hide.
                assert_eq!(
                    sm.on_hotkey_release_event(
                        session,
                        HotkeyTriggerMode::SmartHybrid,
                        false,
                        false,
                        threshold_ms,
                        t0 + Duration::from_millis(delta_ms + 50),
                    ),
                    TriggerOutcome::None
                );
            }
        }
    }
}
