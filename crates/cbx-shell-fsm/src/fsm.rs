//! Lean, pure-functional shell lifecycle state machine and transient popup slot coordination
//! driven directly by the production `ShellController`.

/// Initial post-open guard window (milliseconds) suppressing transient OS activation jitter.
pub const OPEN_BLUR_SUPPRESS_MS: u64 = 380;

/// Debounce window (milliseconds) before an unfocused active panel collapses into standby.
pub const BLUR_DEBOUNCE_MS: u64 = 120;

/// Minimum elapsed time (milliseconds) after opening behind an OS foreground lock before an
/// outside mouse click is allowed to dismiss the awaiting panel.
pub const FOREGROUND_LOCK_CLICK_GRACE_MS: u64 = 600;

/// Guard window (milliseconds) suppressing unintended focus re-expansion right after paste standby.
pub const PASTE_SUPPRESS_FOCUS_EXPAND_MS: u64 = 420;

/// Guard window (milliseconds) suppressing unintended focus re-expansion after toggling standby.
pub const TOGGLE_HIDE_SUPPRESS_FOCUS_EXPAND_MS: u64 = 360;

/// Guard window (milliseconds) suppressing unintended focus re-expansion after fullscreen exit.
pub const FULLSCREEN_RESTORE_SUPPRESS_FOCUS_EXPAND_MS: u64 = 600;

/// Coarse lifecycle stage of the resident floating ClipboardX shell window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShellLifecycle {
    /// Window is hidden or not yet created.
    #[default]
    Hidden,
    /// Full floating workspace panel (history, vault, or settings) is open.
    Visible,
    /// Window is parked as the compact mini-capsule, optionally hidden behind a fullscreen app.
    DockedCapsuleIdle { hidden_for_fullscreen: bool },
}

impl ShellLifecycle {
    /// Returns `true` when the capsule was suppressed specifically due to an active fullscreen app.
    pub const fn is_hidden_for_fullscreen(self) -> bool {
        matches!(
            self,
            Self::DockedCapsuleIdle {
                hidden_for_fullscreen: true
            }
        )
    }
}

/// Mutually exclusive transient popup surfaces that share the native `WindowRole::TrayMenu` slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransientPopupSlotKind {
    TrayMenu,
    ContextMenu,
    ColorLoupe,
}

/// Deterministic input events fed into [`ShellMachine::step`] by `ShellController`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellInput {
    PanelShown,
    PanelHidden,
    CapsuleParked,
    FullscreenHidden,
    FullscreenRestored,
}

/// Single authoritative pure state machine tracking the shell lifecycle and transient popup ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShellMachine {
    lifecycle: ShellLifecycle,
    active_transient_popup: Option<TransientPopupSlotKind>,
}

impl ShellMachine {
    /// Creates a new machine anchored in the hidden state.
    pub const fn new() -> Self {
        Self {
            lifecycle: ShellLifecycle::Hidden,
            active_transient_popup: None,
        }
    }

    /// Returns the current lifecycle stage.
    pub const fn lifecycle(&self) -> ShellLifecycle {
        self.lifecycle
    }

    /// Returns the currently occupying transient popup slot, if any.
    pub const fn active_transient_popup(&self) -> Option<TransientPopupSlotKind> {
        self.active_transient_popup
    }

    /// Claims the shared transient popup slot for `kind`, returning the evicted occupant if any.
    pub fn claim_transient_popup(
        &mut self,
        kind: TransientPopupSlotKind,
    ) -> Option<TransientPopupSlotKind> {
        let prev = self.active_transient_popup.replace(kind);
        prev.filter(|&old| old != kind)
    }

    /// Releases the shared transient popup slot if `kind` currently owns it.
    pub fn release_transient_popup(&mut self, kind: TransientPopupSlotKind) {
        if self.active_transient_popup == Some(kind) {
            self.active_transient_popup = None;
        }
    }

    /// Advances the shell lifecycle on a window event.
    pub fn step(&mut self, input: ShellInput) {
        match input {
            ShellInput::PanelShown => {
                self.lifecycle = ShellLifecycle::Visible;
            }
            ShellInput::PanelHidden => {
                if !self.lifecycle.is_hidden_for_fullscreen() {
                    self.lifecycle = ShellLifecycle::Hidden;
                }
            }
            ShellInput::CapsuleParked => {
                self.lifecycle = ShellLifecycle::DockedCapsuleIdle {
                    hidden_for_fullscreen: false,
                };
            }
            ShellInput::FullscreenHidden => {
                self.lifecycle = ShellLifecycle::DockedCapsuleIdle {
                    hidden_for_fullscreen: true,
                };
            }
            ShellInput::FullscreenRestored => {
                self.lifecycle = ShellLifecycle::DockedCapsuleIdle {
                    hidden_for_fullscreen: false,
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_machine_enforces_standby_fullscreen_and_popup_exclusion() {
        let mut m = ShellMachine::new();
        assert_eq!(m.lifecycle(), ShellLifecycle::Hidden);

        m.step(ShellInput::CapsuleParked);
        assert_eq!(
            m.lifecycle(),
            ShellLifecycle::DockedCapsuleIdle {
                hidden_for_fullscreen: false
            }
        );

        m.step(ShellInput::FullscreenHidden);
        assert!(m.lifecycle().is_hidden_for_fullscreen());
        // Follow-up PanelHidden while suppressed for fullscreen preserves the fullscreen flag.
        m.step(ShellInput::PanelHidden);
        assert!(m.lifecycle().is_hidden_for_fullscreen());

        m.step(ShellInput::FullscreenRestored);
        assert!(!m.lifecycle().is_hidden_for_fullscreen());

        m.step(ShellInput::PanelShown);
        assert_eq!(m.lifecycle(), ShellLifecycle::Visible);

        assert_eq!(
            m.claim_transient_popup(TransientPopupSlotKind::TrayMenu),
            None
        );
        assert_eq!(
            m.claim_transient_popup(TransientPopupSlotKind::ContextMenu),
            Some(TransientPopupSlotKind::TrayMenu)
        );
        m.release_transient_popup(TransientPopupSlotKind::TrayMenu);
        assert_eq!(
            m.active_transient_popup(),
            Some(TransientPopupSlotKind::ContextMenu)
        );
        m.release_transient_popup(TransientPopupSlotKind::ContextMenu);
        assert_eq!(m.active_transient_popup(), None);
    }
}
