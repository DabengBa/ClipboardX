//! Pure macOS paste-target verification gates, captured window identity table, and restore
//! validation logic shared across host tests and the AppKit runtime.

use cbx_domain::{ForegroundWindowToken, PlatformError};

/// Returns `true` when `pid` is this ClipboardX process.
pub const fn is_own_pid(pid: i32, self_pid: i32) -> bool {
    pid > 0 && pid == self_pid
}

/// Pure gate deciding whether `target_pid` genuinely owns macOS keyboard routing prior to emitting
/// synthetic `Cmd+V` keystrokes.
///
/// Rejects false-positive readiness whenever ClipboardX's own `NonactivatingPanel` still holds
/// `[NSApp keyWindow]` (`own_holds_key == true`), when `NSWorkspace.frontmostApplication` does not
/// match `target_pid`, or when Accessibility explicitly reports a different application (including
/// ClipboardX itself or a third-party non-activating panel) as the focused keyboard receiver.
/// When `ax_focused_pid` is `None` (common for Electron/Chromium apps with lazy or unexposed
/// Accessibility trees), readiness defers to the verified frontmost PID, key-window release, and
/// `WindowTargets` window-level verification.
pub const fn is_macos_target_ready_for_paste(
    own_holds_key: bool,
    frontmost_pid: Option<i32>,
    ax_focused_pid: Option<i32>,
    self_pid: i32,
    target_pid: i32,
) -> bool {
    if target_pid <= 0 || own_holds_key || is_own_pid(target_pid, self_pid) {
        return false;
    }
    if !matches!(frontmost_pid, Some(fp) if fp == target_pid) {
        return false;
    }
    match ax_focused_pid {
        Some(ap) => ap == target_pid,
        None => true,
    }
}

/// A raw PID can keep a passive panel visible, never authorize keyboard delivery.
/// Opaque captured identities must still match the captured window, even within one app.
#[cfg(any(target_os = "macos", test))]
pub(super) fn panel_anchor_matches(
    token: ForegroundWindowToken,
    self_pid: i32,
    frontmost: impl FnOnce() -> Option<i32>,
    verify_window: impl FnOnce() -> bool,
) -> bool {
    if token.0 <= 0 {
        return false;
    }
    match i32::try_from(token.0) {
        Ok(pid) => pid != self_pid && frontmost() == Some(pid),
        Err(_) => verify_window(),
    }
}

/// Validates a macOS `restore_foreground_window` outcome so invalid PID tokens, exited target
/// processes, or refused AppKit activations fail fast with [`PlatformError::Window`] consistently
/// with Windows focus restoration instead of stalling downstream 180ms verification loops.
pub fn validate_macos_restore_outcome(
    token: ForegroundWindowToken,
    app_found: bool,
    activated: bool,
) -> Result<(), PlatformError> {
    let Ok(pid) = i32::try_from(token.0) else {
        return Err(PlatformError::window(
            "invalid macOS target process token".to_owned(),
        ));
    };
    if pid <= 0 {
        return Err(PlatformError::window(
            "invalid non-positive macOS target process token".to_owned(),
        ));
    }
    if !app_found {
        return Err(PlatformError::window(
            "target macOS application no longer exists".to_owned(),
        ));
    }
    if !activated {
        return Err(PlatformError::window(
            "NSRunningApplication activateWithOptions returned false".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
#[derive(PartialEq)]
enum WindowIdentity<T> {
    Accessibility(T, Option<u32>),
    WindowServer(u32),
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn eligible_window(alpha: f64, width: f64, height: f64) -> bool {
    alpha > 0.0 && alpha <= 1.0 && [width, height].iter().all(|n| n.is_finite() && *n > 1.0)
}

#[cfg(any(target_os = "macos", test))]
pub(super) struct CapturedTargetEntry<T> {
    pub(super) token: ForegroundWindowToken,
    pub(super) pid: i32,
    identity: WindowIdentity<T>,
}

#[cfg(any(target_os = "macos", test))]
pub(super) struct WindowTargets<T> {
    pub(super) next: isize,
    pub(super) entries: std::collections::VecDeque<CapturedTargetEntry<T>>,
}

#[cfg(any(target_os = "macos", test))]
impl<T: PartialEq> WindowTargets<T> {
    pub(super) const fn new() -> Self {
        Self {
            next: i32::MAX as isize,
            entries: std::collections::VecDeque::new(),
        }
    }

    pub(super) fn remember(
        &mut self,
        pid: i32,
        ax_window: Option<T>,
        cg_window: Option<u32>,
    ) -> Option<ForegroundWindowToken> {
        if pid <= 0 {
            return None;
        }
        let cg_window = cg_window.filter(|id| *id != 0);
        let identity = match ax_window {
            Some(ax) => WindowIdentity::Accessibility(ax, cg_window),
            None => WindowIdentity::WindowServer(cg_window?),
        };
        if let Some(i) = self
            .entries
            .iter()
            .position(|entry| entry.pid == pid && entry.identity == identity)
        {
            let entry = self.entries.remove(i)?;
            let token = entry.token;
            self.entries.push_back(entry);
            return Some(token);
        }
        self.next = self.next.checked_add(1)?;
        let token = ForegroundWindowToken(self.next);
        if self.entries.len() == 8 {
            self.entries.pop_front();
        }
        self.entries.push_back(CapturedTargetEntry {
            token,
            pid,
            identity,
        });
        Some(token)
    }

    pub(super) fn owner(&self, token: ForegroundWindowToken) -> Option<i32> {
        self.entries
            .iter()
            .find(|e| e.token == token)
            .map(|e| e.pid)
    }

    pub(super) fn lookup_owner_and_ax_requirement(
        &self,
        token: ForegroundWindowToken,
    ) -> Option<(i32, bool)> {
        self.entries.iter().find(|e| e.token == token).map(|e| {
            (
                e.pid,
                matches!(e.identity, WindowIdentity::Accessibility(..)),
            )
        })
    }

    pub(super) fn matches(
        &self,
        token: ForegroundWindowToken,
        pid: i32,
        current_ax: Option<&T>,
        current_cg: Option<u32>,
    ) -> bool {
        let Some(entry) = self
            .entries
            .iter()
            .find(|e| e.token == token && e.pid == pid)
        else {
            return false;
        };
        match &entry.identity {
            WindowIdentity::Accessibility(expected_ax, fallback_cg) => match current_ax {
                Some(cur_ax) => cur_ax == expected_ax,
                // Fall back to the captured WindowServer ID only when AX is momentarily
                // unavailable; sibling windows still fail with distinct CGWindowIDs.
                None => fallback_cg.is_some_and(|expected_cg| current_cg == Some(expected_cg)),
            },
            WindowIdentity::WindowServer(expected_cg) => current_cg == Some(*expected_cg),
        }
    }
}
