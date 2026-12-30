//! Causal pointer-displacement deadzone guard protecting programmatic list focus (such as
//! timeline jump) from passive row hover events fired under an unmoved cursor.

use std::time::{Duration, Instant};

/// Pointer travel distance (in logical points or physical pixels) required to release a
/// post-timeline-jump hover guard causally: a stationary pointer under a scrolled list never
/// steals `active_index`, while deliberate pointer movement unlocks immediately with zero delay.
pub(crate) const POINTER_DEADZONE_DISTANCE: f32 = 6.0;

/// Fallback duration used strictly when neither global OS cursor coordinates nor in-window mouse
/// movement coordinates are available (for example under headless test runners or Wayland
/// compositors that withhold global cursor coordinates).
const POINTER_DEADZONE_FALLBACK_TTL: Duration = Duration::from_millis(650);

/// Causal pointer-displacement guard protecting programmatic list focus (such as timeline jump)
/// against spurious passive hover events delivered under an unmoved cursor.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PointerDeadzoneGuard {
    armed_at: Option<Instant>,
    screen_anchor: Option<(i32, i32)>,
    window_anchor: Option<(f32, f32)>,
}

impl PointerDeadzoneGuard {
    pub(crate) const fn new() -> Self {
        Self {
            armed_at: None,
            screen_anchor: None,
            window_anchor: None,
        }
    }

    pub(crate) fn is_armed(&self) -> bool {
        self.armed_at.is_some()
    }

    /// Arms the guard at `now`, capturing the current global screen cursor position when known.
    pub(crate) fn arm(&mut self, screen_cursor: Option<(i32, i32)>, now: Instant) {
        self.armed_at = Some(now);
        self.screen_anchor = screen_cursor;
        self.window_anchor = None;
    }

    /// Explicitly disarms the guard (for example on keyboard navigation or click selection).
    pub(crate) fn clear(&mut self) {
        self.armed_at = None;
        self.screen_anchor = None;
        self.window_anchor = None;
    }

    /// Observes an in-window mouse move event and unlocks immediately once pointer displacement
    /// reaches [`POINTER_DEADZONE_DISTANCE`].
    pub(crate) fn observe_window_pointer(&mut self, pos: (f32, f32)) -> bool {
        if self.armed_at.is_none() {
            return false;
        }
        match self.window_anchor {
            None => {
                self.window_anchor = Some(pos);
                false
            }
            Some((ax, ay)) => {
                let dist = (pos.0 - ax).hypot(pos.1 - ay);
                if dist >= POINTER_DEADZONE_DISTANCE {
                    self.clear();
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Evaluates whether a passive row hover event at `now` should remain blocked, automatically
    /// unlocking as soon as global cursor displacement reaches [`POINTER_DEADZONE_DISTANCE`] (or
    /// when no cursor coordinates exist and the fallback TTL elapses).
    pub(crate) fn check_and_update(
        &mut self,
        screen_cursor: Option<(i32, i32)>,
        now: Instant,
    ) -> bool {
        let Some(armed_at) = self.armed_at else {
            return false;
        };
        if let (Some((ax, ay)), Some((cx, cy))) = (self.screen_anchor, screen_cursor) {
            let dist = ((cx - ax) as f32).hypot((cy - ay) as f32);
            if dist >= POINTER_DEADZONE_DISTANCE {
                self.clear();
                return false;
            }
            return true;
        }
        if self.window_anchor.is_some() {
            return true;
        }
        if now.saturating_duration_since(armed_at) < POINTER_DEADZONE_FALLBACK_TTL {
            true
        } else {
            self.clear();
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_stationary_cursor_never_steals_timeline_jump_after_long_wait() {
        let t0 = Instant::now();
        let mut guard = PointerDeadzoneGuard::new();
        guard.arm(Some((400, 300)), t0);

        // Even 10 seconds later, an unmoved cursor (or sub-6px jitter) never steals focus.
        assert!(guard.check_and_update(Some((400, 300)), t0 + Duration::from_secs(10)));
        assert!(guard.check_and_update(Some((403, 304)), t0 + Duration::from_secs(10)));

        // Deliberate movement >= 6px unlocks immediately at t0 (0ms latency).
        assert!(!guard.check_and_update(Some((406, 300)), t0));
        // Once unlocked, subsequent stationary checks stay unlocked.
        assert!(!guard.check_and_update(Some((400, 300)), t0));
    }

    #[test]
    fn property_pointer_deadzone_guard_blocks_within_threshold_and_unlocks_beyond() {
        let t0 = Instant::now();
        for dx in -10_i32..=10 {
            for dy in -10_i32..=10 {
                let mut guard = PointerDeadzoneGuard::new();
                guard.arm(Some((500, 500)), t0);
                let dist = (dx as f32).hypot(dy as f32);
                let blocked = guard.check_and_update(Some((500 + dx, 500 + dy)), t0);
                assert_eq!(
                    blocked,
                    dist < POINTER_DEADZONE_DISTANCE,
                    "dx={dx}, dy={dy}, dist={dist}"
                );
            }
        }
    }

    #[test]
    fn counterexample_headless_fallback_deadzone_unlocks_when_no_cursor_coords_available() {
        let t0 = Instant::now();
        let mut guard = PointerDeadzoneGuard::new();
        guard.arm(None, t0);
        assert!(guard.check_and_update(None, t0));
        assert!(guard.check_and_update(None, t0 + Duration::from_millis(649)));
        assert!(!guard.check_and_update(None, t0 + Duration::from_millis(650)));

        // In-window mouse moves also unlock causally without waiting for fallback TTL.
        guard.arm(None, t0);
        assert!(!guard.observe_window_pointer((100.0, 100.0)));
        assert!(guard.check_and_update(None, t0 + Duration::from_secs(5)));
        assert!(guard.observe_window_pointer((107.0, 100.0)));
        assert!(!guard.check_and_update(None, t0));
    }
}
