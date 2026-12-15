//! Pure-safe platform contract for external foreground focus capture/restoration, target elevation
//! verification, caret geometry queries, fullscreen detection, and auxiliary popup coordination.

use std::thread;
use std::time::{Duration, Instant};

use cbx_model::{
    ActiveWindowInfo, ForegroundWindowToken, HoverPopupPlacement, PlatformCapabilities,
    PlatformError, ScreenRect,
};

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

/// Platform backend contract for foreground application tracking and auxiliary popup windows.
pub trait WindowFocusBackend: Send + Sync {
    /// Queries metadata about the currently focused foreground desktop application.
    fn query_active_window_info(&self) -> ActiveWindowInfo;

    /// Captures an opaque token representing the currently focused external OS window.
    fn capture_foreground_window(&self) -> Option<ForegroundWindowToken>;

    /// Restores keyboard input focus back to a previously captured OS window token.
    fn restore_foreground_window(&self, token: ForegroundWindowToken) -> Result<(), PlatformError>;

    /// Verifies whether `token` is genuinely the current OS foreground window prior to pasting.
    fn is_foreground_window(&self, token: ForegroundWindowToken) -> bool;

    /// Returns `true` when `token` belongs to a higher-privilege (UAC-elevated) process.
    fn is_foreground_target_elevated(&self, _token: ForegroundWindowToken) -> bool {
        false
    }

    /// Immediately relinquishes any key-window or foreground activation held by ClipboardX's own
    /// windows prior to restoring focus and emitting synthetic paste keystrokes into an external target.
    fn relinquish_own_window_focus(&self) {}

    /// Returns `true` when the currently focused OS foreground window belongs to this process.
    fn is_own_process_foreground(&self) -> bool;

    /// Records the PID of a companion dual-process UI worker (or `None` when exited) so the thin
    /// resident daemon treats its spawned UI worker as part of ClipboardX during foreground focus,
    /// paste-target readiness, and fullscreen checks.
    fn set_companion_ui_pid(&self, _pid: Option<u32>) {}

    /// Lists deduplicated display/executable names of currently running desktop applications.
    fn list_running_desktop_apps(&self) -> Vec<String>;

    /// Queries the foreground native text caret rectangle in physical screen pixels, if available.
    fn foreground_caret_screen_rect(&self) -> Option<ScreenRect>;

    /// Returns `true` when another process currently owns a fullscreen window.
    fn is_fullscreen_app_active(&self) -> bool {
        false
    }

    /// Registers the active native window handle under `WindowRole::HoverPreview`.
    fn register_hover_preview_window(&self);

    /// Clears the cached hover preview popup handle when the preview window is destroyed.
    fn reset_hover_preview_window(&self);

    /// Registers the active native window handle under `WindowRole::TrayMenu`.
    fn register_tray_popup_window(&self);

    /// Clears the cached transient tray popup handle when the tray menu closes.
    fn reset_tray_popup_window(&self);

    /// Configures and positions a transient popup window (e.g. tray menu) beside an anchor point.
    fn configure_transient_popup_window(
        &self,
        phys_anchor_x: i32,
        phys_anchor_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
    );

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
    fn position_hover_preview_popup(&self, placement: HoverPopupPlacement) -> bool;

    /// Hides the cached hover preview popup immediately without destroying its OS window.
    fn hide_hover_preview_popup(&self);

    /// Activates the visible hover preview popup in-place when this process is foreground.
    fn activate_hover_preview_popup(&self);

    /// Smoothly restores OS foreground focus from the hover preview popup back to the main panel.
    fn restore_main_window_focus_from_hover_preview(&self);

    /// Returns whether the OS cursor currently lies inside the main floating window bounds.
    fn is_cursor_over_main_window(&self) -> Option<bool>;

    /// Returns whether the OS cursor currently lies inside the interactive hover preview card.
    fn is_cursor_over_hover_preview(&self) -> Option<bool>;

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
            return Err(PlatformError::Window(
                "target foreground window did not become active".to_owned(),
            ));
        }
        if !timing.settle_delay.is_zero() {
            thread::sleep(timing.settle_delay);
        }
        if !focus.is_foreground_window(target) {
            return Err(PlatformError::Window(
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

    struct MockFocus {
        checks: Mutex<VecDeque<bool>>,
        elevated: bool,
    }

    impl WindowFocusBackend for MockFocus {
        fn query_active_window_info(&self) -> ActiveWindowInfo {
            ActiveWindowInfo::default()
        }
        fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
            None
        }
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
        fn is_own_process_foreground(&self) -> bool {
            false
        }
        fn list_running_desktop_apps(&self) -> Vec<String> {
            Vec::new()
        }
        fn foreground_caret_screen_rect(&self) -> Option<ScreenRect> {
            None
        }
        fn register_hover_preview_window(&self) {}
        fn reset_hover_preview_window(&self) {}
        fn register_tray_popup_window(&self) {}
        fn reset_tray_popup_window(&self) {}
        fn configure_transient_popup_window(&self, _: i32, _: i32, _: i32, _: i32, _: i32) {}
        fn position_hover_preview_popup(&self, _: HoverPopupPlacement) -> bool {
            false
        }
        fn hide_hover_preview_popup(&self) {}
        fn activate_hover_preview_popup(&self) {}
        fn restore_main_window_focus_from_hover_preview(&self) {}
        fn is_cursor_over_main_window(&self) -> Option<bool> {
            None
        }
        fn is_cursor_over_hover_preview(&self) -> Option<bool> {
            None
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
