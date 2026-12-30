//! Pure-safe platform contract for external foreground focus capture/restoration, target elevation
//! verification, caret geometry queries, fullscreen detection, and auxiliary popup coordination.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use cbx_domain::{
    ActiveWindowInfo, ForegroundWindowToken, HoverPopupPlacement, PlatformCapabilities,
    PlatformError, ScreenRect, WindowRole,
};

use crate::window_identity::NativeWindowHandle;

/// Default foreground verification timing budget before emitting synthetic paste keystrokes.
#[derive(Debug, Clone, Copy)]
pub struct FocusVerifyTiming {
    pub max_wait: Duration,
    pub poll_interval: Duration,
    pub settle_delay: Duration,
}

impl FocusVerifyTiming {
    pub const DEFAULT: Self = Self {
        max_wait: Duration::from_millis(180),
        poll_interval: Duration::from_millis(15),
        settle_delay: Duration::from_millis(25),
    };
}

/// A foreground-window change observed by the platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForegroundChange {
    /// When the change happened (not when it was delivered), so a consumer can drop changes
    /// that predate what it is waiting for.
    pub occurred_at: Instant,
    /// Window now in front; `None` when the platform reports none.
    pub window: Option<ForegroundWindowToken>,
    /// The new foreground window belongs to this process.
    pub own_process: bool,
}

/// Receives [`ForegroundChange`]s on a platform thread; must return without blocking.
pub type ForegroundChangeSink = Arc<dyn Fn(ForegroundChange) + Send + Sync + 'static>;

/// Fullscreen state transition reported by [`WindowFocusBackend::watch_fullscreen`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FullscreenChange {
    pub occurred_at: Instant,
    pub fullscreen: bool,
}

/// Receives [`FullscreenChange`]s on a platform thread; must return without blocking.
pub type FullscreenChangeSink = Arc<dyn Fn(FullscreenChange) + Send + Sync + 'static>;

/// Foreground ownership and paste target observed during an explicit summon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForegroundObservation {
    Own,
    External(ForegroundWindowToken),
    Unavailable,
}

/// Platform backend contract for foreground application tracking and auxiliary popup windows.
pub trait WindowFocusBackend: Send + Sync {
    /// Starts (`Some`) or stops (`None`) reporting foreground-window changes to `sink`, replacing
    /// any previous sink. Returns `false` when the platform cannot observe them (Wayland).
    fn watch_foreground_changes(&self, _sink: Option<ForegroundChangeSink>) -> bool {
        false
    }

    /// Starts (`Some`) or stops (`None`) reporting OS fullscreen state transitions (including
    /// same-window F11 fullscreen without a foreground switch).
    fn watch_fullscreen(&self, _sink: Option<FullscreenChangeSink>) -> bool {
        false
    }

    /// Queries metadata about the currently focused foreground desktop application.
    fn query_active_window_info(&self) -> ActiveWindowInfo {
        ActiveWindowInfo::default()
    }

    /// Return metadata only while it still belongs to the observed foreground.
    fn observed_app_name(&self, observed: ForegroundObservation) -> Option<String> {
        if observed == ForegroundObservation::Own {
            return None;
        }
        let name = self.query_active_window_info().app_name?;
        (self.observe_foreground() == observed).then_some(name)
    }

    /// Captures an opaque token representing the currently focused external OS window.
    fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
        None
    }

    /// Backends with separate active and keyboard windows can sample both together.
    fn observe_foreground(&self) -> ForegroundObservation {
        if self.is_own_process_foreground() {
            ForegroundObservation::Own
        } else {
            self.capture_foreground_window().map_or(
                ForegroundObservation::Unavailable,
                ForegroundObservation::External,
            )
        }
    }

    /// Restores keyboard input focus back to a previously captured OS window token.
    fn restore_foreground_window(
        &self,
        _token: ForegroundWindowToken,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::unsupported(
            "compositor forbids external window focus restoration".to_owned(),
        ))
    }

    /// Verifies whether `token` is genuinely the current OS foreground window prior to pasting.
    fn is_foreground_window(&self, _token: ForegroundWindowToken) -> bool {
        false
    }

    /// Evaluates whether the external application context represented by `anchor` still owns the
    /// active desktop session for passive-overlay lifetime tracking (tolerating same-process
    /// browser omnibox child popups, same root-owner windows, and transient OS IME candidate hosts).
    fn is_anchor_context_foreground(&self, anchor: ForegroundWindowToken) -> bool {
        self.is_foreground_window(anchor)
    }

    /// Returns `true` when `token` belongs to a higher-privilege (UAC-elevated) process.
    fn is_foreground_target_elevated(&self, _token: ForegroundWindowToken) -> bool {
        false
    }

    /// Immediately relinquishes any key-window or foreground activation held by ClipboardX's own
    /// windows prior to restoring focus and emitting synthetic paste keystrokes into an external target.
    fn relinquish_own_window_focus(&self) {}

    /// Returns `true` when the currently focused OS foreground window belongs to this process.
    fn is_own_process_foreground(&self) -> bool {
        false
    }

    /// Lists deduplicated display/executable names of currently running desktop applications.
    fn list_running_desktop_apps(&self) -> Vec<String> {
        Vec::new()
    }

    /// Queries the foreground native text caret rectangle in physical screen pixels, if available.
    fn foreground_caret_screen_rect(&self) -> Option<ScreenRect> {
        None
    }

    /// Returns `true` when another process currently owns a fullscreen window.
    fn is_fullscreen_app_active(&self) -> bool {
        false
    }

    /// Deterministically binds an auxiliary popup handle (`HoverPreview`, `TrayMenu`,
    /// `ContextPopup`, or `ColorLoupe`) without `EnumWindows` or toolkit active-window guessing.
    fn bind_popup_window_role(&self, _role: WindowRole, _handle: NativeWindowHandle) {}

    /// Conditionally unbinds an auxiliary popup handle (matching `expected` when provided) and
    /// clears associated popup hit-test state only when the active handle was removed.
    fn unbind_popup_window_role(&self, _role: WindowRole, _expected: Option<NativeWindowHandle>) {}

    /// Configures and positions a transient popup window (e.g. tray menu) beside an anchor point.
    fn configure_transient_popup_window(
        &self,
        _phys_anchor_x: i32,
        _phys_anchor_y: i32,
        _phys_visual_w: i32,
        _phys_visual_h: i32,
        _phys_shadow_margin: i32,
    ) {
    }

    /// Positions the registered transient popup window at an exact physical visual origin,
    /// optionally promoting it to the foreground and excluding it from OS screen capture.
    /// Returns `true` when OS screen-capture exclusion is confirmed active for the popup.
    #[expect(
        clippy::too_many_arguments,
        reason = "exact transient popup placement specifies physical bounds, shadow margin, activation, and capture affinity"
    )]
    fn place_transient_popup_exact(
        &self,
        _phys_vis_x: i32,
        _phys_vis_y: i32,
        _phys_vis_w: i32,
        _phys_vis_h: i32,
        _phys_shadow_margin: i32,
        _activate: bool,
        _exclude_from_capture: bool,
    ) -> bool {
        false
    }

    /// Configures and positions the non-activating hover preview popup beside the main panel.
    /// Returns `true` if placed on the left, `false` if placed on the right.
    fn position_hover_preview_popup(&self, _placement: HoverPopupPlacement) -> bool {
        false
    }

    /// Hides the cached hover preview popup immediately without destroying its OS window.
    fn hide_hover_preview_popup(&self) {}

    /// Activates the visible hover preview popup in-place when this process is foreground.
    fn activate_hover_preview_popup(&self) {}

    /// Smoothly restores OS foreground focus from the hover preview popup back to the main panel.
    fn restore_main_window_focus_from_hover_preview(&self) {}

    /// Returns whether the OS cursor currently lies inside the main floating window bounds.
    fn is_cursor_over_main_window(&self) -> Option<bool> {
        None
    }

    /// Returns whether the OS cursor currently lies inside the interactive hover preview card.
    fn is_cursor_over_hover_preview(&self) -> Option<bool> {
        None
    }

    /// Returns whether the OS cursor currently lies inside the visible custom tray menu card.
    fn is_cursor_over_tray_menu(&self) -> Option<bool> {
        None
    }
}

/// Verifies that an already-restored target window genuinely holds foreground focus and is not
/// UAC-elevated before synthetic input is dispatched.
pub fn verify_foreground_active(
    focus: &dyn WindowFocusBackend,
    caps: &PlatformCapabilities,
    target: ForegroundWindowToken,
    timing: FocusVerifyTiming,
) -> Result<(), PlatformError> {
    if caps.foreground_window_capture {
        let deadline = Instant::now() + timing.max_wait;
        let mut active = focus.is_foreground_window(target);
        while !active && Instant::now() < deadline {
            if !timing.poll_interval.is_zero() {
                thread::sleep(timing.poll_interval);
            }
            active = focus.is_foreground_window(target);
        }
        if !active {
            return Err(PlatformError::window(
                "target foreground window did not become active".to_owned(),
            ));
        }
        if !timing.settle_delay.is_zero() {
            thread::sleep(timing.settle_delay);
        }
        if !focus.is_foreground_window(target) {
            return Err(PlatformError::window(
                "target foreground window changed before paste".to_owned(),
            ));
        }
    } else if !timing.settle_delay.is_zero() {
        thread::sleep(timing.settle_delay);
    }

    if focus.is_foreground_target_elevated(target) {
        return Err(PlatformError::ElevatedTargetBlocked);
    }
    Ok(())
}

/// Restores focus to `target` and verifies foreground activation and elevation safety.
pub fn restore_and_verify_foreground(
    focus: &dyn WindowFocusBackend,
    caps: &PlatformCapabilities,
    target: ForegroundWindowToken,
    timing: FocusVerifyTiming,
) -> Result<(), PlatformError> {
    focus.restore_foreground_window(target)?;
    verify_foreground_active(focus, caps, target, timing)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;

    #[test]
    fn app_name_does_not_follow_a_foreground_switch_during_lookup() {
        struct Desktop;
        impl WindowFocusBackend for Desktop {
            fn query_active_window_info(&self) -> ActiveWindowInfo {
                ActiveWindowInfo {
                    app_name: Some("Editor".into()),
                    ..ActiveWindowInfo::default()
                }
            }
            fn observe_foreground(&self) -> ForegroundObservation {
                ForegroundObservation::External(ForegroundWindowToken(7))
            }
        }
        let observed = ForegroundObservation::External(ForegroundWindowToken(6));
        assert_eq!(Desktop.observed_app_name(observed), None);
        assert_eq!(Desktop.observed_app_name(ForegroundObservation::Own), None);
        assert_eq!(
            Desktop
                .observed_app_name(Desktop.observe_foreground())
                .as_deref(),
            Some("Editor")
        );
    }

    #[test]
    fn foreground_observation_never_captures_a_target_while_own_window_is_active() {
        struct Desktop(bool, Option<ForegroundWindowToken>);
        impl WindowFocusBackend for Desktop {
            fn is_own_process_foreground(&self) -> bool {
                self.0
            }
            fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
                assert!(!self.0);
                self.1
            }
        }
        let token = ForegroundWindowToken(42);
        assert_eq!(
            Desktop(true, Some(token)).observe_foreground(),
            ForegroundObservation::Own
        );
        assert_eq!(
            Desktop(false, None).observe_foreground(),
            ForegroundObservation::Unavailable
        );
        assert_eq!(
            Desktop(false, Some(token)).observe_foreground(),
            ForegroundObservation::External(token)
        );
    }

    struct MockFocus {
        checks: Mutex<VecDeque<bool>>,
        elevated: bool,
    }

    impl WindowFocusBackend for MockFocus {
        fn restore_foreground_window(&self, _: ForegroundWindowToken) -> Result<(), PlatformError> {
            Ok(())
        }
        fn is_foreground_window(&self, _: ForegroundWindowToken) -> bool {
            self.checks
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front())
                .unwrap_or(false)
        }
        fn is_foreground_target_elevated(&self, _: ForegroundWindowToken) -> bool {
            self.elevated
        }
    }

    fn fast_timing() -> FocusVerifyTiming {
        FocusVerifyTiming {
            max_wait: Duration::from_millis(20),
            poll_interval: Duration::from_millis(1),
            settle_delay: Duration::from_millis(1),
        }
    }

    #[test]
    fn restore_and_verify_blocks_elevated_or_switched_windows() {
        let caps = PlatformCapabilities::windows_desktop();
        let ok_focus = MockFocus {
            checks: Mutex::new(VecDeque::from([false, true, true])),
            elevated: false,
        };
        assert!(
            restore_and_verify_foreground(
                &ok_focus,
                &caps,
                ForegroundWindowToken(1),
                fast_timing()
            )
            .is_ok()
        );

        let elevated_focus = MockFocus {
            checks: Mutex::new(VecDeque::from([true, true])),
            elevated: true,
        };
        assert_eq!(
            restore_and_verify_foreground(
                &elevated_focus,
                &caps,
                ForegroundWindowToken(2),
                fast_timing()
            ),
            Err(PlatformError::ElevatedTargetBlocked)
        );

        let switched_focus = MockFocus {
            checks: Mutex::new(VecDeque::from([true, false])),
            elevated: false,
        };
        assert!(matches!(
            restore_and_verify_foreground(
                &switched_focus,
                &caps,
                ForegroundWindowToken(3),
                fast_timing()
            ),
            Err(PlatformError::Window(_))
        ));
    }
}
