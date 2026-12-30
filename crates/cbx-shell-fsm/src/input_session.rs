//! Single owner of keyboard input for the floating panel: summon, passive capture, activation,
//! the text-input hand-off, IME composition, hide, and the paste hand-off back to the external
//! target.
//!
//! In the passive phase the platform hook routes navigation keys and literal search text into
//! the panel while the external app keeps OS focus. When a typed key needs the system input
//! method the platform holds it (and every later key) and reports a hand-off; the session then
//! focuses the search box and activates the window, and enters editing only once the platform
//! reports that every held key reached the focused panel. The platform owns key order; the
//! session never stores keys for replay.
//!
//! Every summon starts a new session with a fresh monotonic id. Effects carry the id of the session
//! that produced them and the executor runs an effect only while [`InputSession::admits`] still
//! accepts that id; platform results stamped with an older id are ignored. The session keeps no clock and
//! no modifier state: it reacts to confirmed platform facts and never retries on a timer.

use cbx_domain::{ForegroundWindowToken, PassivePanelKeyEvent};

use crate::policy::PanelFocusMode;

/// Monotonic summon session id (`0` = no summon yet).
pub type SessionId = u64;

/// Maximum number of captured keystrokes buffered while the window is still appearing.
pub const PRE_SHOW_QUEUE_CAP: usize = 64;

/// Platform facts the session needs to choose between passive capture, activation, and paste
/// hand-off confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionPolicy {
    /// The platform can capture keys for a visible, non-activated panel through a low-level hook.
    /// Without it a passive summon still shows the panel without forcing activation, and the
    /// window receives keys only once the platform gives it focus.
    pub passive_capture: bool,
    /// The platform can capture a foreground window token before summoning. On tokenless
    /// platforms (such as pure Wayland) regular pastes proceed without an anchor token while
    /// sensitive credential pastes remain fail-closed.
    pub foreground_window_capture: bool,
}

/// How a summon wants to take input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummonKind {
    /// Keep the external app focused and capture navigation keys where the platform can.
    Passive,
    /// Pointer hover expanded the docked capsule: like [`Self::Passive`], but a click on the
    /// panel never activates it until the user commits to it.
    Hover,
    /// Activate the panel right away (settings, explicit text entry).
    Active,
}

/// Paste flavor; sensitive pastes never fall back to an unconfirmed target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteKind {
    Regular,
    Sensitive,
}

/// Why a session ended outside the normal hide path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    SessionLocked,
    SystemSleep,
    WindowLost,
}

/// A captured keystroke with the receipt order assigned by the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyStroke {
    pub seq: u64,
    pub key: PassivePanelKeyEvent,
}

/// Observable input phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputPhase {
    /// No panel input: hidden, parked capsule, or never summoned.
    Dormant,
    /// Show requested; waiting for the platform to confirm the window is visible.
    Summoning {
        session: SessionId,
        kind: SummonKind,
    },
    /// Visible without activation; where capture is armed the passive hook routes keys to the
    /// panel.
    Passive { session: SessionId },
    /// Activation requested; during a text-input hand-off the platform holds the typed keys.
    Activating { session: SessionId },
    /// The panel holds OS keyboard focus.
    Editing { session: SessionId },
    /// An IME composition is open inside the panel.
    Composing { session: SessionId },
    /// Visible but the external app keeps all input (pinned panel, lost focus).
    Bystander { session: SessionId },
    /// Focus is going back to the external target ahead of a paste.
    Restoring {
        session: SessionId,
        kind: PasteKind,
        keep_visible: bool,
    },
}

/// Inputs fed to [`InputSession::step`]. Results carry the session id of the effect they answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// Hotkey, tray, CLI toggle or relocation: start a new summon. `anchor` is the external
    /// window that was in front when the summon was triggered.
    Summon {
        kind: SummonKind,
        anchor: Option<ForegroundWindowToken>,
    },
    /// The window became visible.
    Shown { session: SessionId },
    /// The window could not be shown.
    ShowFailed { session: SessionId },
    /// Explicit dismiss, blur dismiss or toggle-off.
    Hide,
    /// The panel window gained or lost OS keyboard focus.
    OwnFocus { session: SessionId, gained: bool },
    /// A key event routed by the passive hook, including text-input hand-off progress.
    PassiveKey {
        session: SessionId,
        key: PassivePanelKeyEvent,
    },
    /// Something inside the panel needs real keyboard focus (click into a field, settings).
    Promote,
    /// The OS refused to activate the panel.
    ActivationFailed { session: SessionId },
    /// IME composition opened inside the panel during `session`.
    ImeStarted { session: SessionId },
    /// IME composition committed or cancelled during `session`.
    ImeEnded { session: SessionId },
    /// Leave the panel visible but hand all input to the external app.
    Yield,
    /// Paste the selected entry into the external target.
    Paste { kind: PasteKind, keep_visible: bool },
    /// Result of restoring the external target; `confirmed` means the target is in front.
    ForegroundRestored { session: SessionId, confirmed: bool },
    /// The session must end now.
    Cancel(CancelReason),
}

/// Side effects for the executor, in the order they must run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEffect {
    Show {
        session: SessionId,
        activate: bool,
    },
    ArmPassiveCapture {
        session: SessionId,
    },
    /// Stop intercepting keys; the platform drops anything still queued.
    DisarmPassiveCapture,
    /// Whether a click on the panel activates it.
    ClickActivation {
        activates: bool,
    },
    /// Deliver a navigation action, or insert a search character literally.
    RouteToPanel {
        session: SessionId,
        stroke: KeyStroke,
    },
    /// Move panel focus to the search box ahead of a text-input hand-off.
    FocusSearch {
        session: SessionId,
    },
    RequestActivation {
        session: SessionId,
    },
    /// Restore external focus and optionally confirm the target for a sensitive paste.
    ReleaseFocus {
        session: SessionId,
        target: Option<ForegroundWindowToken>,
    },
    Hide {
        session: SessionId,
    },
    /// Inject the paste; the platform computes the key chord from its own modifier snapshot.
    /// `target` is `None` only for regular pastes on platforms without foreground window capture.
    RequestPaste {
        session: SessionId,
        target: Option<ForegroundWindowToken>,
        kind: PasteKind,
    },
    AbortPaste {
        session: SessionId,
        kind: PasteKind,
    },
}

/// A native handoff is a focus request and a level, not a buffered user command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PresentationHandoff {
    before_key: usize,
    settled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PresentationInput {
    keys: Vec<KeyStroke>,
    handoff: Option<PresentationHandoff>,
}

impl PresentationInput {
    fn push(&mut self, stroke: KeyStroke) {
        match stroke.key {
            PassivePanelKeyEvent::TextInputHandoff => {
                self.handoff
                    .get_or_insert(PresentationHandoff {
                        before_key: self.keys.len(),
                        settled: false,
                    })
                    .settled = false;
            }
            PassivePanelKeyEvent::TextInputSettled => {
                if let Some(handoff) = self.handoff.as_mut() {
                    handoff.settled = true;
                }
            }
            PassivePanelKeyEvent::Action(_) | PassivePanelKeyEvent::TypeToSearch(_) => {
                if self.keys.len() < PRE_SHOW_QUEUE_CAP {
                    self.keys.push(stroke);
                }
            }
        }
    }

    fn discard_commands(&mut self) {
        self.keys.clear();
        if let Some(handoff) = self.handoff.as_mut() {
            handoff.before_key = 0;
        }
    }

    fn clear(&mut self) {
        self.keys.clear();
        self.handoff = None;
    }
}

/// Pure input-ownership state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputSession {
    policy: SessionPolicy,
    phase: InputPhase,
    session: SessionId,
    anchor: Option<ForegroundWindowToken>,
    capture_armed: bool,
    next_seq: u64,
    /// Keys captured before the window was confirmed visible.
    pre_show: PresentationInput,
    /// A text-input hand-off is in progress: the platform still holds typed keys.
    handoff_pending: bool,
    /// OS focus arrived before presentation or before the held keys finished draining.
    focus_confirmed: bool,
    /// Tracks whether an IME composition is active even if it started before `TextInputSettled`.
    ime_composing: bool,
}

impl InputSession {
    pub const fn new(policy: SessionPolicy) -> Self {
        Self {
            policy,
            phase: InputPhase::Dormant,
            session: 0,
            anchor: None,
            capture_armed: false,
            next_seq: 0,
            pre_show: PresentationInput {
                keys: Vec::new(),
                handoff: None,
            },
            handoff_pending: false,
            focus_confirmed: false,
            ime_composing: false,
        }
    }

    pub const fn phase(&self) -> InputPhase {
        self.phase
    }

    pub const fn current_session(&self) -> SessionId {
        self.session
    }

    /// External window that was in front when the current session was summoned.
    pub const fn anchor(&self) -> Option<ForegroundWindowToken> {
        self.anchor
    }

    pub const fn is_capture_armed(&self) -> bool {
        self.capture_armed
    }

    /// Native input may be waiting for the first toolkit focus notification.
    pub const fn awaiting_editor_focus(&self) -> bool {
        matches!(self.phase, InputPhase::Activating { .. })
            && self.capture_armed
            && self.handoff_pending
            && !self.focus_confirmed
    }

    /// Whether an effect minted under `session` may still run.
    pub const fn admits(&self, session: SessionId) -> bool {
        session != 0 && session == self.session
    }

    /// Whether the panel is (or is about to be) on screen.
    pub const fn is_visible(&self) -> bool {
        match self.phase {
            InputPhase::Dormant => false,
            InputPhase::Restoring { keep_visible, .. } => keep_visible,
            _ => true,
        }
    }

    /// Whether ClipboardX currently takes keyboard input, through the hook or OS focus.
    pub const fn panel_owns_input(&self) -> bool {
        match self.phase {
            InputPhase::Summoning { .. }
            | InputPhase::Passive { .. }
            | InputPhase::Activating { .. }
            | InputPhase::Editing { .. }
            | InputPhase::Composing { .. } => true,
            InputPhase::Dormant | InputPhase::Bystander { .. } | InputPhase::Restoring { .. } => {
                false
            }
        }
    }

    /// Focus mode the window chrome and dismissal policies apply for the current phase.
    pub const fn panel_focus_mode(&self) -> PanelFocusMode {
        match self.phase {
            InputPhase::Summoning {
                kind: SummonKind::Active,
                ..
            }
            | InputPhase::Activating { .. }
            | InputPhase::Editing { .. }
            | InputPhase::Composing { .. } => PanelFocusMode::ActiveInput,
            InputPhase::Bystander { .. }
            | InputPhase::Restoring {
                keep_visible: true, ..
            } => PanelFocusMode::PinnedBystander,
            InputPhase::Dormant
            | InputPhase::Summoning {
                kind: SummonKind::Passive | SummonKind::Hover,
                ..
            }
            | InputPhase::Passive { .. }
            | InputPhase::Restoring {
                keep_visible: false,
                ..
            } => PanelFocusMode::PassiveOverlay,
        }
    }

    /// Whether the panel holds (or has requested) OS keyboard focus.
    const fn holds_os_focus(&self) -> bool {
        self.focus_confirmed
            || matches!(
                self.phase,
                InputPhase::Activating { .. }
                    | InputPhase::Editing { .. }
                    | InputPhase::Composing { .. }
            )
            || matches!(
                self.phase,
                InputPhase::Summoning {
                    kind: SummonKind::Active,
                    ..
                }
            )
    }

    /// Advances the session and returns the effects to run, in order.
    pub fn step(&mut self, event: InputEvent) -> Vec<InputEffect> {
        let mut fx = Vec::new();
        match event {
            InputEvent::Summon { kind, anchor } => self.on_summon(kind, anchor, &mut fx),
            InputEvent::Shown { session } if self.admits(session) => self.on_shown(&mut fx),
            InputEvent::ShowFailed { session } if self.admits(session) => {
                if matches!(self.phase, InputPhase::Summoning { .. }) {
                    self.end_session(false, &mut fx);
                }
            }
            InputEvent::Hide => {
                if self.is_visible() {
                    self.end_session(true, &mut fx);
                }
            }
            InputEvent::OwnFocus { session, gained } if self.admits(session) => {
                self.on_own_focus(gained, &mut fx);
            }
            InputEvent::PassiveKey { session, key } if self.admits(session) => {
                let stroke = self.mint_stroke(key);
                self.on_key(stroke, &mut fx);
            }
            InputEvent::Promote => {
                if matches!(
                    self.phase,
                    InputPhase::Passive { .. } | InputPhase::Bystander { .. }
                ) {
                    self.begin_activation(&mut fx);
                }
            }
            InputEvent::ActivationFailed { session } if self.admits(session) => {
                if matches!(self.phase, InputPhase::Activating { .. }) && self.focus_confirmed {
                    // The final ownership probe observed focus leave during the drain.
                    self.on_own_focus(false, &mut fx);
                } else if matches!(self.phase, InputPhase::Activating { .. }) {
                    self.clear_handoff();
                    self.ime_composing = false;
                    if self.capture_armed {
                        fx.push(InputEffect::ClickActivation { activates: false });
                        self.phase = InputPhase::Passive { session };
                    } else if self.policy.passive_capture {
                        self.enter_passive(&mut fx);
                    } else {
                        self.enter_bystander(&mut fx);
                    }
                }
            }
            InputEvent::ImeStarted { session } if self.admits(session) && self.is_visible() => {
                // A completed composition must not resurrect queued panel commands.
                self.pre_show.discard_commands();
                self.ime_composing = true;
                if let InputPhase::Editing { session } = self.phase {
                    self.phase = InputPhase::Composing { session };
                }
            }
            InputEvent::ImeEnded { session } if self.admits(session) => {
                self.ime_composing = false;
                if let InputPhase::Composing { session } = self.phase {
                    self.phase = InputPhase::Editing { session };
                }
            }
            InputEvent::Yield => {
                if self.is_visible() && !matches!(self.phase, InputPhase::Restoring { .. }) {
                    self.enter_bystander(&mut fx);
                }
            }
            InputEvent::Paste { kind, keep_visible } => self.on_paste(kind, keep_visible, &mut fx),
            InputEvent::ForegroundRestored { session, confirmed } if self.admits(session) => {
                self.on_foreground_restored(confirmed, &mut fx);
            }
            InputEvent::Cancel(_) => {
                if let InputPhase::Restoring { kind, .. } = self.phase {
                    fx.push(InputEffect::AbortPaste {
                        session: self.session,
                        kind,
                    });
                }
                self.end_session(true, &mut fx);
                self.phase = InputPhase::Dormant;
            }
            InputEvent::Shown { .. }
            | InputEvent::ShowFailed { .. }
            | InputEvent::OwnFocus { .. }
            | InputEvent::PassiveKey { .. }
            | InputEvent::ActivationFailed { .. }
            | InputEvent::ImeStarted { .. }
            | InputEvent::ImeEnded { .. }
            | InputEvent::ForegroundRestored { .. } => {}
        }
        fx
    }

    fn mint_stroke(&mut self, key: PassivePanelKeyEvent) -> KeyStroke {
        self.next_seq = self.next_seq.wrapping_add(1);
        KeyStroke {
            seq: self.next_seq,
            key,
        }
    }

    const fn clear_handoff(&mut self) {
        self.handoff_pending = false;
        self.focus_confirmed = false;
    }

    /// The panel owns OS focus and no held key is still on its way: stop capturing.
    fn enter_editing(&mut self, fx: &mut Vec<InputEffect>) {
        self.clear_handoff();
        self.phase = if self.ime_composing {
            InputPhase::Composing {
                session: self.session,
            }
        } else {
            InputPhase::Editing {
                session: self.session,
            }
        };
        self.disarm(fx);
    }

    fn disarm(&mut self, fx: &mut Vec<InputEffect>) {
        if self.capture_armed {
            self.capture_armed = false;
            fx.push(InputEffect::DisarmPassiveCapture);
        }
    }

    fn on_summon(
        &mut self,
        kind: SummonKind,
        anchor: Option<ForegroundWindowToken>,
        fx: &mut Vec<InputEffect>,
    ) {
        // Only confirmed ownership protects preedit from a superseding summon.
        if matches!(self.phase, InputPhase::Composing { .. })
            || (self.ime_composing && self.focus_confirmed)
        {
            return;
        }
        if let InputPhase::Restoring { kind: paste, .. } = self.phase {
            fx.push(InputEffect::AbortPaste {
                session: self.session,
                kind: paste,
            });
        }
        self.disarm(fx);
        self.pre_show.clear();
        self.clear_handoff();
        self.ime_composing = false;
        self.session = self.session.wrapping_add(1).max(1);
        self.anchor = anchor;
        let passive = kind != SummonKind::Active;
        let capture = passive && self.policy.passive_capture;
        if capture {
            self.capture_armed = true;
            fx.push(InputEffect::ArmPassiveCapture {
                session: self.session,
            });
        }
        fx.push(InputEffect::ClickActivation {
            activates: !capture && kind != SummonKind::Hover,
        });
        fx.push(InputEffect::Show {
            session: self.session,
            activate: !passive,
        });
        self.phase = InputPhase::Summoning {
            session: self.session,
            kind,
        };
    }

    fn on_shown(&mut self, fx: &mut Vec<InputEffect>) {
        let InputPhase::Summoning { session, kind } = self.phase else {
            return;
        };
        // Focus can precede presentation. Replay captured keys before deciding whether
        // ownership has transferred, since a buffered key may open a native hand-off.
        let focused = std::mem::take(&mut self.focus_confirmed);
        match kind {
            SummonKind::Active => self.phase = InputPhase::Activating { session },
            SummonKind::Passive | SummonKind::Hover => {
                self.phase = InputPhase::Passive { session };
                let buffered = std::mem::take(&mut self.pre_show);
                let mut keys = buffered.keys.into_iter();
                if let Some(handoff) = buffered.handoff {
                    for stroke in keys.by_ref().take(handoff.before_key) {
                        self.on_key(stroke, fx);
                    }
                    self.begin_handoff(fx);
                    self.handoff_pending = !handoff.settled;
                }
                for stroke in keys {
                    self.on_key(stroke, fx);
                }
            }
        }
        if focused {
            self.on_own_focus(true, fx);
        }
    }

    fn on_own_focus(&mut self, gained: bool, fx: &mut Vec<InputEffect>) {
        let session = self.session;
        match (self.phase, gained) {
            (InputPhase::Summoning { .. }, _) => {
                if self.focus_confirmed && !gained && self.ime_composing {
                    // Presentation must not reactivate an editor that already lost preedit.
                    self.ime_composing = false;
                    self.pre_show.clear();
                }
                self.focus_confirmed = gained;
            }
            // Capture stays armed until the platform has delivered every held key: disarming
            // earlier would drop keys the user typed while the window was switching.
            (InputPhase::Activating { .. }, true) if self.handoff_pending => {
                self.focus_confirmed = true;
            }
            (InputPhase::Activating { .. }, true) => self.enter_editing(fx),
            (InputPhase::Activating { .. }, false) if self.focus_confirmed => {
                self.clear_handoff();
                self.ime_composing = false;
                self.enter_bystander(fx);
            }
            (InputPhase::Passive { .. }, true) if self.capture_armed => {
                self.enter_editing(fx);
                fx.push(InputEffect::ClickActivation { activates: true });
            }
            (InputPhase::Bystander { .. }, true) => {
                self.phase = if self.ime_composing {
                    InputPhase::Composing { session }
                } else {
                    InputPhase::Editing { session }
                };
            }
            (InputPhase::Editing { .. } | InputPhase::Composing { .. }, false) => {
                self.ime_composing = false;
                self.phase = InputPhase::Bystander { session };
            }
            _ => {}
        }
    }

    fn on_key(&mut self, stroke: KeyStroke, fx: &mut Vec<InputEffect>) {
        // Buffered strokes bypass step when the window is shown. Apply the same
        // composition guard here while allowing native hand-off receipts to drain.
        if self.ime_composing
            && matches!(
                stroke.key,
                PassivePanelKeyEvent::Action(_) | PassivePanelKeyEvent::TypeToSearch(_)
            )
        {
            return;
        }
        let session = self.session;
        match self.phase {
            InputPhase::Summoning {
                kind: SummonKind::Passive | SummonKind::Hover,
                ..
            } => {
                self.pre_show.push(stroke);
            }
            InputPhase::Passive { .. } => match stroke.key {
                PassivePanelKeyEvent::Action(action) => {
                    fx.push(InputEffect::RouteToPanel { session, stroke });
                    if action.promotes_to_active_input() {
                        self.begin_activation(fx);
                    }
                }
                // Literal text keeps the panel passive: the external app stays in front.
                PassivePanelKeyEvent::TypeToSearch(_) => {
                    fx.push(InputEffect::RouteToPanel { session, stroke });
                }
                PassivePanelKeyEvent::TextInputHandoff => self.begin_handoff(fx),
                PassivePanelKeyEvent::TextInputSettled => {}
            },
            InputPhase::Activating { .. } => match stroke.key {
                // Keys routed before the hand-off started, or released back as literal text
                // after a refused activation, still belong to the panel.
                PassivePanelKeyEvent::Action(_) | PassivePanelKeyEvent::TypeToSearch(_) => {
                    fx.push(InputEffect::RouteToPanel { session, stroke });
                }
                PassivePanelKeyEvent::TextInputHandoff => self.begin_handoff(fx),
                PassivePanelKeyEvent::TextInputSettled => {
                    if self.handoff_pending {
                        self.handoff_pending = false;
                        if self.focus_confirmed {
                            self.enter_editing(fx);
                        }
                    }
                }
            },
            // Capture is off here; anything still draining belongs to nobody and is dropped.
            InputPhase::Dormant
            | InputPhase::Summoning {
                kind: SummonKind::Active,
                ..
            }
            | InputPhase::Editing { .. }
            | InputPhase::Composing { .. }
            | InputPhase::Bystander { .. }
            | InputPhase::Restoring { .. } => {}
        }
    }

    /// The platform holds a typed key that needs the system input method: focus the search box
    /// and activate.
    fn begin_handoff(&mut self, fx: &mut Vec<InputEffect>) {
        if self.handoff_pending {
            return;
        }
        self.handoff_pending = true;
        fx.push(InputEffect::FocusSearch {
            session: self.session,
        });
        if matches!(self.phase, InputPhase::Passive { .. }) {
            self.focus_confirmed = false;
            self.begin_activation(fx);
        }
    }

    /// Requests activation. Passive capture stays armed until the window reports focus (and, for
    /// a hand-off, until every held key arrived), so keys typed while the OS is still switching
    /// windows never reach the external app.
    fn begin_activation(&mut self, fx: &mut Vec<InputEffect>) {
        let session = self.session;
        fx.push(InputEffect::ClickActivation { activates: true });
        fx.push(InputEffect::RequestActivation { session });
        self.phase = InputPhase::Activating { session };
    }

    fn enter_passive(&mut self, fx: &mut Vec<InputEffect>) {
        let session = self.session;
        self.capture_armed = true;
        fx.push(InputEffect::ArmPassiveCapture { session });
        fx.push(InputEffect::ClickActivation { activates: false });
        self.phase = InputPhase::Passive { session };
    }

    fn enter_bystander(&mut self, fx: &mut Vec<InputEffect>) {
        self.disarm(fx);
        self.pre_show.clear();
        self.clear_handoff();
        self.ime_composing = false;
        fx.push(InputEffect::ClickActivation { activates: true });
        self.phase = InputPhase::Bystander {
            session: self.session,
        };
    }

    /// Ends the session: capture off and focus returned before the window hides.
    fn end_session(&mut self, hide_window: bool, fx: &mut Vec<InputEffect>) {
        let session = self.session;
        let had_focus = self.holds_os_focus();
        let was_visible = self.is_visible();
        self.disarm(fx);
        self.pre_show.clear();
        self.clear_handoff();
        self.ime_composing = false;
        if had_focus {
            fx.push(InputEffect::ReleaseFocus {
                session,
                target: None,
            });
        }
        if hide_window && was_visible {
            fx.push(InputEffect::Hide { session });
        }
        // A hide during the paste hand-off only removes the window; the paste still completes.
        self.phase = match self.phase {
            InputPhase::Restoring { kind, .. } if hide_window => InputPhase::Restoring {
                session,
                kind,
                keep_visible: false,
            },
            _ => InputPhase::Dormant,
        };
    }

    /// Includes native preedit before the window confirms keyboard focus.
    pub const fn has_ime_composition(&self) -> bool {
        self.ime_composing
    }

    /// Composition can precede the focus and held-key acknowledgements.
    pub const fn admits_panel_paste(&self) -> bool {
        !self.ime_composing
            && matches!(
                self.phase,
                InputPhase::Passive { .. }
                    | InputPhase::Activating { .. }
                    | InputPhase::Editing { .. }
                    | InputPhase::Bystander { .. }
            )
    }

    fn on_paste(&mut self, kind: PasteKind, keep_visible: bool, fx: &mut Vec<InputEffect>) {
        if !self.admits_panel_paste() {
            return;
        }
        let session = self.session;
        if kind == PasteKind::Sensitive && self.anchor.is_none() {
            fx.push(InputEffect::AbortPaste { session, kind });
            return;
        }
        self.disarm(fx);
        self.clear_handoff();
        fx.push(InputEffect::ReleaseFocus {
            session,
            target: match kind {
                PasteKind::Sensitive => self.anchor,
                PasteKind::Regular => None,
            },
        });
        if !keep_visible {
            fx.push(InputEffect::Hide { session });
        }
        self.phase = InputPhase::Restoring {
            session,
            kind,
            keep_visible,
        };
    }

    fn on_foreground_restored(&mut self, confirmed: bool, fx: &mut Vec<InputEffect>) {
        let InputPhase::Restoring {
            session,
            kind,
            keep_visible,
        } = self.phase
        else {
            return;
        };
        let can_paste = match (self.anchor, kind) {
            (Some(_), PasteKind::Regular) => true,
            (Some(_), PasteKind::Sensitive) => confirmed,
            (None, PasteKind::Regular) => !self.policy.foreground_window_capture,
            (None, PasteKind::Sensitive) => false,
        };
        if can_paste {
            fx.push(InputEffect::RequestPaste {
                session,
                target: self.anchor,
                kind,
            });
        } else {
            fx.push(InputEffect::AbortPaste { session, kind });
        }
        if keep_visible {
            fx.push(InputEffect::ClickActivation { activates: true });
            self.phase = InputPhase::Bystander { session };
        } else {
            self.phase = InputPhase::Dormant;
        }
    }
}

#[cfg(test)]
#[path = "input_session_tests.rs"]
mod tests;
