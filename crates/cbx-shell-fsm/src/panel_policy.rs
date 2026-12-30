//! Immutable presentation and input facts shared by a shell and its windows.

use crate::{FocusPolicyCaps, PanelFocusMode, SessionPolicy, SummonKind};
use cbx_domain::PlatformCapabilities;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorFocus {
    Confirmed,
    AwaitToolkit,
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PanelPolicy {
    focus: FocusPolicyCaps,
    capture_target: bool,
    non_activating: bool,
    atomic_transition: bool,
}

impl PanelPolicy {
    pub const fn from_capabilities(caps: &PlatformCapabilities) -> Self {
        Self {
            focus: FocusPolicyCaps {
                strict_os_foreground_focus: caps.strict_os_foreground_focus,
                passive_key_hook: caps.supports_passive_overlay_key_hook(),
            },
            capture_target: caps.foreground_window_capture,
            non_activating: caps.supports_non_activating_panel_summon(),
            atomic_transition: caps.atomic_window_transition,
        }
    }

    pub const fn focus(self) -> FocusPolicyCaps {
        self.focus
    }

    pub const fn session(self) -> SessionPolicy {
        SessionPolicy {
            passive_capture: self.focus.passive_key_hook,
            foreground_window_capture: self.capture_target,
        }
    }

    pub const fn summon(self, opening_settings: bool, from_hover: bool) -> SummonKind {
        if opening_settings {
            SummonKind::Active
        } else if from_hover {
            SummonKind::Hover
        } else if self.non_activating {
            SummonKind::Passive
        } else {
            SummonKind::Active
        }
    }

    pub fn focus_on_open(
        self,
        mode: PanelFocusMode,
        hook_armed: bool,
        is_foreground: impl FnOnce() -> bool,
    ) -> bool {
        !hook_armed
            && ((mode == PanelFocusMode::PassiveOverlay && self.non_activating) || is_foreground())
    }

    /// Native foreground may precede toolkit activation during text handoff.
    /// Both decisions must use the same foreground observation.
    pub fn editor_focus(
        self,
        active: bool,
        handoff: bool,
        foreground: impl FnOnce() -> bool,
    ) -> EditorFocus {
        if !active && !handoff {
            return EditorFocus::Refused;
        }
        if self.focus.strict_os_foreground_focus {
            if !foreground() {
                return EditorFocus::Refused;
            }
            if !active {
                return EditorFocus::AwaitToolkit;
            }
        }
        if active {
            EditorFocus::Confirmed
        } else {
            EditorFocus::Refused
        }
    }

    pub const fn uses_atomic_transition(self) -> bool {
        self.atomic_transition
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_decision_samples_once_and_only_defers_an_unsettled_handoff() {
        for strict in [false, true] {
            let mut caps = PlatformCapabilities::windows_desktop();
            caps.strict_os_foreground_focus = strict;
            let policy = PanelPolicy::from_capabilities(&caps);
            for active in [false, true] {
                for pending in [false, true] {
                    for own in [false, true] {
                        let mut probes = 0;
                        let status = policy.editor_focus(active, pending, || {
                            probes += 1;
                            own
                        });
                        assert_eq!(probes, usize::from(strict && (active || pending)));
                        let expected = match (strict, active, pending, own) {
                            (true, _, _, false) => EditorFocus::Refused,
                            (_, true, _, _) => EditorFocus::Confirmed,
                            (true, false, true, true) => EditorFocus::AwaitToolkit,
                            _ => EditorFocus::Refused,
                        };
                        assert_eq!(status, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn session_and_focus_share_capture_without_assuming_nonactivating_means_hooked() {
        let mac = PanelPolicy::from_capabilities(&PlatformCapabilities::macos_cocoa(false));
        assert_eq!(mac.summon(false, false), SummonKind::Passive);
        assert!(!mac.focus().passive_key_hook);
        assert!(!mac.uses_atomic_transition());
        for policy in [
            mac,
            PanelPolicy::from_capabilities(&PlatformCapabilities::windows_desktop()),
        ] {
            assert_eq!(
                policy.session().passive_capture,
                policy.focus().passive_key_hook
            );
            assert_eq!(policy.summon(true, true), SummonKind::Active);
            assert_eq!(policy.summon(false, true), SummonKind::Hover);
        }
    }
}
