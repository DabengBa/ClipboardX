//! Event-driven focus and dismissal policy for the floating panel, the tray menu and the
//! standalone context menu.
//!
//! The policy keeps the latest facts (OS foreground, toolkit window activation, pointer coverage,
//! panel stage, exemptions, menu lifetimes) and re-evaluates the dismissal rules whenever one of
//! them changes. Rules that depend on elapsed time (opening grace periods, the blur debounce, the
//! post-activation blur suppression, the hover-leave collapse delay) need no polling: after each
//! input the policy simulates forward to the earliest instant at which an effect would occur if
//! nothing else happened and asks the shell for a single wake-up at that instant. Deadlines that
//! only move internal bookkeeping (arming the blur debounce, the end of a context menu's opening
//! pointer grace) are replayed at their exact instants before a later input is applied, so a
//! decision never depends on when the shell happens to deliver an input.
//!
//! A pointer press goes to exactly one consumer: the open tray menu, else the open context menu,
//! else the panel. Presses that happened before the consumer opened are dropped, so an event left
//! over from a previous summon never closes the new one.

use std::time::{Duration, Instant};

use crate::fsm::{BLUR_DEBOUNCE_MS, FOREGROUND_LOCK_CLICK_GRACE_MS};
use crate::policy::{
    ACTIVE_INPUT_PROMOTION_BLUR_SUPPRESS_MS, PASSIVE_OVERLAY_ANCHOR_SWITCH_GRACE_MS,
    PASSIVE_OVERLAY_OUTSIDE_CLICK_GRACE_MS, PanelFocusMode,
};

/// Grace period (milliseconds) before an outside press closes a freshly opened menu, so the
/// press or release that opened it never closes it.
pub const TRAY_MENU_OUTSIDE_CLICK_GRACE_MS: u64 = 80;

/// Grace period (milliseconds) before losing activation closes a freshly opened menu, while the
/// OS settles foreground activation.
pub const TRAY_MENU_FOCUS_BLUR_GRACE_MS: u64 = 220;

/// Upper bound on deadlines replayed or simulated for one input. Every step strictly advances
/// time and a session holds only a handful of deadlines, so the bound is never reached in
/// practice; it only guarantees termination.
const MAX_DEADLINE_STEPS: usize = 32;

const fn millis(value: u64) -> Duration {
    Duration::from_millis(value)
}

/// Platform facts that select between the strict and the toolkit focus model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusPolicyCaps {
    /// Panel focus follows the OS foreground process only; toolkit activation flags are ignored.
    pub strict_os_foreground_focus: bool,
    /// The platform routes keys to a visible, non-activated panel through a low-level hook.
    pub passive_key_hook: bool,
}

/// Toolkit windows whose activation state the policy tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FocusSurface {
    MainPanel,
    HoverPreview,
    ContextMenu,
    TrayMenu,
}

/// Presentation stage of the main window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PanelStage {
    /// Parked as the docked mini-capsule.
    pub in_capsule: bool,
    /// The collapse-to-capsule morph is running.
    pub closing_to_idle: bool,
    /// An expand or collapse geometry transition has not finished yet.
    pub transition_pending: bool,
    /// Expanded from the capsule by pointer hover and not yet committed to by the user.
    pub hover_expanded: bool,
    /// Pointer-leave delay before a hover-expanded panel collapses back into the capsule.
    pub hover_collapse_delay: Duration,
}

/// Conditions that keep the panel open regardless of focus loss or outside activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PanelExemptions {
    pub on_settings: bool,
    /// The user pinned the panel; a passive panel yields to the external app instead of closing.
    pub window_pinned: bool,
    pub modal_dialog: bool,
    pub resizing: bool,
    pub blind_dragging: bool,
    /// The summon hotkey is still physically held.
    pub hotkey_held: bool,
    /// The history view holds a transient interaction (inline dialog, drag-out, open dropdown).
    pub transient_hold: bool,
    /// The search box or an inline editor owns the panel, locking a hover expansion open.
    pub hover_locked: bool,
    /// A color loupe is open or a context menu is still being created; panel decisions wait.
    pub companion_overlay: bool,
}

/// Where a desktop pointer press landed. `None` means the platform cannot tell, which never
/// counts as outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PointerPress {
    /// The main panel, the hover preview or the context-menu corridor.
    pub over_panel: Option<bool>,
    pub over_tray_menu: Option<bool>,
    pub over_context_menu: Option<bool>,
}

/// Inputs fed to [`ShellFocusPolicy::step`] together with the instant they occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusInput {
    /// The full panel was summoned or expanded. `focused` says whether it starts out owning
    /// focus; `has_anchor` whether the session knows the external window it was summoned over.
    PanelOpened {
        mode: PanelFocusMode,
        has_anchor: bool,
        focused: bool,
    },
    /// The panel is parking as the docked capsule; the window stays on screen.
    PanelParked,
    /// The parked panel expanded again on its own (capsule hover or click, reopening while
    /// the collapse ran).
    PanelExpanded,
    /// The main window is hidden.
    PanelHidden,
    Stage(PanelStage),
    /// The input session changed its focus mode or anchor.
    Mode {
        mode: PanelFocusMode,
        has_anchor: bool,
    },
    Exemptions(PanelExemptions),
    /// The shell asked the OS to activate the panel; the blur that may precede the activation
    /// is ignored for [`ACTIVE_INPUT_PROMOTION_BLUR_SUPPRESS_MS`].
    ActivationRequested,
    /// Ignore focus loss until the given instant (window presentation in progress).
    BlurSuppressedUntil(Instant),
    SurfaceActivation {
        surface: FocusSurface,
        active: bool,
    },
    /// The OS foreground changed. `anchor_in_front` says whether the summon anchor, or a popup it
    /// owns, is the foreground window now.
    Foreground {
        own_process: bool,
        anchor_in_front: bool,
    },
    PointerPressed(PointerPress),
    /// Whether the pointer is over the main panel, the hover preview or the context-menu corridor.
    PointerOverSurfaces(bool),
    TrayMenuOpened,
    TrayMenuClosed,
    ContextMenuOpened {
        non_activating: bool,
    },
    ContextMenuClosed,
    /// The wake-up requested through [`FocusEffect::WakeAt`] fired.
    Tick,
}

/// Decisions for the shell, in the order they must run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusEffect {
    /// Close the panel into standby; the shell picks capsule or hide from the blur behavior.
    DismissPanel,
    /// Keep the pinned panel visible and give all input back to the external app.
    YieldToBystander,
    /// Close in-panel popovers (context menu, group dropdown, batch controls).
    DismissTransientPopovers,
    /// Settings needs real keyboard focus.
    PromoteToActiveInput,
    /// The focused hover-expanded panel was committed to by the user: restore it as a full panel
    /// and promote it to active input.
    PromoteHoverExpanded,
    /// The panel gained focus after not having it: restore the full panel.
    PanelFocused,
    CollapseHoverExpanded,
    CloseTrayMenu,
    CloseContextMenu,
    /// Deliver [`FocusInput::Tick`] at this instant; replaces any earlier wake-up.
    WakeAt(Instant),
    /// No wake-up is needed any more.
    CancelWake,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Activation {
    main: bool,
    preview: bool,
    context: bool,
    tray: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Visible {
    /// Start of the current presentation; presses before it are stale.
    epoch: Instant,
    /// A dismissal was issued; the panel stays silent until it is presented again.
    dismissed: bool,
    /// Parking as the capsule; until it expands again, the collapse geometry is not a panel
    /// the user can dismiss.
    parked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Menu {
    opened_at: Instant,
    non_activating: bool,
    /// A close was issued; waiting for the shell to report the menu closed.
    closing: bool,
}

/// Focus and dismissal policy. See the module documentation for the evaluation model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellFocusPolicy {
    caps: FocusPolicyCaps,
    now: Instant,
    own_foreground: bool,
    anchor_in_front: bool,
    pointer_over: bool,
    activation: Activation,
    mode: PanelFocusMode,
    has_anchor: bool,
    stage: PanelStage,
    exemptions: PanelExemptions,
    visible: Option<Visible>,
    opened_at: Option<Instant>,
    last_window_focused: bool,
    blur_started_at: Option<Instant>,
    suppress_blur_until: Option<Instant>,
    /// Pointer coverage as last observed by the hover tracker.
    hover_over: bool,
    hover_left_at: Option<Instant>,
    /// A collapse was requested; the shell has not yet reported the hover stage transition.
    hover_collapse_pending: bool,
    /// The level-triggered popover rule held at the previous evaluation.
    popover_latch: bool,
    tray: Option<Menu>,
    context: Option<Menu>,
    wake: Option<Instant>,
}

impl ShellFocusPolicy {
    pub const fn new(caps: FocusPolicyCaps, now: Instant) -> Self {
        Self {
            caps,
            now,
            own_foreground: false,
            anchor_in_front: true,
            pointer_over: false,
            activation: Activation {
                main: false,
                preview: false,
                context: false,
                tray: false,
            },
            mode: PanelFocusMode::PassiveOverlay,
            has_anchor: false,
            stage: PanelStage {
                in_capsule: false,
                closing_to_idle: false,
                transition_pending: false,
                hover_expanded: false,
                hover_collapse_delay: Duration::ZERO,
            },
            exemptions: PanelExemptions {
                on_settings: false,
                window_pinned: false,
                modal_dialog: false,
                resizing: false,
                blind_dragging: false,
                hotkey_held: false,
                transient_hold: false,
                hover_locked: false,
                companion_overlay: false,
            },
            visible: None,
            opened_at: None,
            last_window_focused: false,
            blur_started_at: None,
            suppress_blur_until: None,
            hover_over: false,
            hover_left_at: None,
            hover_collapse_pending: false,
            popover_latch: false,
            tray: None,
            context: None,
            wake: None,
        }
    }

    /// Whether the panel held focus at the latest evaluation (a blur is still within its
    /// debounce, or focus has not been lost since).
    pub const fn had_focus(&self) -> bool {
        self.last_window_focused
    }

    /// Instant of the wake-up the shell should currently have armed.
    pub const fn pending_wake(&self) -> Option<Instant> {
        self.wake
    }

    /// Applies `input`, which occurred at `at`, and returns the resulting effects.
    ///
    /// The policy clock never runs backwards: an input stamped earlier than the latest one is
    /// evaluated at the latest instant, and only its staleness check uses its own timestamp.
    pub fn step(&mut self, at: Instant, input: FocusInput) -> Vec<FocusEffect> {
        self.step_batch(at, &[input])
    }

    /// Applies inputs that describe one shell change (for example the mode and stage updates
    /// of a single promotion) and evaluates once, so no decision sees half of the change.
    pub fn step_batch(&mut self, at: Instant, inputs: &[FocusInput]) -> Vec<FocusEffect> {
        let mut out = Vec::new();
        let eval_at = at.max(self.now);
        if self.wake.is_some_and(|wake| wake <= eval_at) {
            self.wake = None;
        }
        self.replay_deadlines_before(eval_at, &mut out);
        self.now = eval_at;
        let mut press = None;
        for input in inputs {
            if let Some(routed) = self.apply(at, eval_at, *input) {
                press = Some(routed);
            }
        }
        self.evaluate(eval_at, press, &mut out);
        self.reschedule(&mut out);
        out
    }

    /// Records `input` and returns a pointer press that still needs routing.
    fn apply(
        &mut self,
        at: Instant,
        eval_at: Instant,
        input: FocusInput,
    ) -> Option<(Instant, PointerPress)> {
        match input {
            FocusInput::PanelOpened {
                mode,
                has_anchor,
                focused,
            } => {
                self.mode = mode;
                self.has_anchor = has_anchor;
                self.last_window_focused = focused;
                self.opened_at = Some(eval_at);
                self.hover_collapse_pending = false;
                self.present(Some(Visible {
                    epoch: eval_at,
                    dismissed: false,
                    parked: false,
                }));
            }
            FocusInput::PanelParked => {
                self.clear_focus_bookkeeping();
                self.present(Some(Visible {
                    epoch: eval_at,
                    dismissed: false,
                    parked: true,
                }));
            }
            FocusInput::PanelExpanded => {
                if self.visible.is_some() {
                    self.hover_collapse_pending = false;
                    self.present(Some(Visible {
                        epoch: eval_at,
                        dismissed: false,
                        parked: false,
                    }));
                }
            }
            FocusInput::PanelHidden => {
                self.clear_focus_bookkeeping();
                self.hover_collapse_pending = false;
                self.present(None);
            }
            FocusInput::Stage(stage) => {
                let expanded_by_hover = stage.hover_expanded && !self.stage.hover_expanded;
                let parked = stage.in_capsule && !self.stage.in_capsule;
                if expanded_by_hover || parked {
                    self.hover_left_at = None;
                }
                if expanded_by_hover
                    || stage.in_capsule
                    || stage.closing_to_idle
                    || !stage.hover_expanded
                {
                    self.hover_collapse_pending = false;
                }
                self.stage = stage;
            }
            FocusInput::Mode { mode, has_anchor } => {
                self.mode = mode;
                self.has_anchor = has_anchor;
            }
            FocusInput::Exemptions(exemptions) => self.exemptions = exemptions,
            FocusInput::ActivationRequested => {
                self.blur_started_at = None;
                self.last_window_focused = true;
                let until = eval_at + millis(ACTIVE_INPUT_PROMOTION_BLUR_SUPPRESS_MS);
                self.suppress_blur_until = Some(
                    self.suppress_blur_until
                        .map_or(until, |prev| prev.max(until)),
                );
            }
            FocusInput::BlurSuppressedUntil(until) => {
                self.blur_started_at = None;
                self.suppress_blur_until = Some(
                    self.suppress_blur_until
                        .map_or(until, |prev| prev.max(until)),
                );
            }
            FocusInput::SurfaceActivation { surface, active } => match surface {
                FocusSurface::MainPanel => self.activation.main = active,
                FocusSurface::HoverPreview => self.activation.preview = active,
                FocusSurface::ContextMenu => self.activation.context = active,
                FocusSurface::TrayMenu => self.activation.tray = active,
            },
            FocusInput::Foreground {
                own_process,
                anchor_in_front,
            } => {
                self.own_foreground = own_process;
                self.anchor_in_front = anchor_in_front;
            }
            FocusInput::PointerPressed(press) => return Some((at, press)),
            FocusInput::PointerOverSurfaces(over) => self.pointer_over = over,
            FocusInput::TrayMenuOpened => {
                self.tray = Some(Menu {
                    opened_at: eval_at,
                    non_activating: false,
                    closing: false,
                });
            }
            FocusInput::TrayMenuClosed => self.tray = None,
            FocusInput::ContextMenuOpened { non_activating } => {
                self.context = Some(Menu {
                    opened_at: eval_at,
                    non_activating,
                    closing: false,
                });
            }
            FocusInput::ContextMenuClosed => self.context = None,
            FocusInput::Tick => {}
        }
        None
    }

    const fn clear_focus_bookkeeping(&mut self) {
        self.last_window_focused = false;
        self.opened_at = None;
        self.blur_started_at = None;
    }

    /// A new presentation (or none) starts with fresh focus history.
    const fn present(&mut self, visible: Option<Visible>) {
        self.visible = visible;
        self.popover_latch = false;
    }

    /// Evaluates every rule at `at`. A press reaches only its first open consumer.
    fn evaluate(
        &mut self,
        at: Instant,
        press: Option<(Instant, PointerPress)>,
        out: &mut Vec<FocusEffect>,
    ) {
        let mut press = press;
        if let Some(menu) = self.tray {
            let menu_press = press
                .take()
                .filter(|(pressed_at, _)| *pressed_at >= menu.opened_at);
            if !menu.closing && self.tray_menu_should_close(at, menu, menu_press.map(|(_, p)| p)) {
                out.push(FocusEffect::CloseTrayMenu);
                self.tray = Some(Menu {
                    closing: true,
                    ..menu
                });
            }
        }
        if let Some(menu) = self.context {
            let menu_press = press
                .take()
                .filter(|(pressed_at, _)| *pressed_at >= menu.opened_at);
            if !menu.closing && self.context_menu_should_close(at, menu, menu_press.map(|(_, p)| p))
            {
                self.close_context_menu(out);
            }
        }
        let panel_press = press
            .filter(|(pressed_at, _)| self.visible.is_some_and(|v| *pressed_at >= v.epoch))
            .map(|(_, p)| p);
        self.evaluate_panel(at, panel_press, out);
    }

    fn close_context_menu(&mut self, out: &mut Vec<FocusEffect>) {
        if let Some(menu) = self.context
            && !menu.closing
        {
            out.push(FocusEffect::CloseContextMenu);
            self.context = Some(Menu {
                closing: true,
                ..menu
            });
        }
    }

    fn menu_own_foreground(&self) -> bool {
        !self.caps.strict_os_foreground_focus || self.own_foreground
    }

    fn tray_menu_should_close(&self, at: Instant, menu: Menu, press: Option<PointerPress>) -> bool {
        let elapsed = at.saturating_duration_since(menu.opened_at);
        let outside = press.and_then(|p| p.over_tray_menu) == Some(false);
        menu_blur_or_outside(
            elapsed,
            outside,
            self.menu_own_foreground(),
            self.activation.tray,
        )
    }

    fn context_menu_should_close(
        &self,
        at: Instant,
        menu: Menu,
        press: Option<PointerPress>,
    ) -> bool {
        let elapsed = at.saturating_duration_since(menu.opened_at);
        let outside = press.and_then(|p| p.over_context_menu) == Some(false);
        if menu.non_activating {
            let target_alive = !self.has_anchor || self.anchor_in_front;
            return outside_press_counts(elapsed, outside)
                || (elapsed >= millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS)
                    && !self.menu_own_foreground()
                    && !target_alive);
        }
        menu_blur_or_outside(
            elapsed,
            outside,
            self.menu_own_foreground(),
            self.activation.context || self.activation.main,
        )
    }

    /// The panel runs passive and the platform routes its keys through the hook.
    fn passive_hooked(&self) -> bool {
        self.mode == PanelFocusMode::PassiveOverlay && self.caps.passive_key_hook
    }

    fn panel_focused(&self) -> bool {
        if self.caps.strict_os_foreground_focus {
            self.own_foreground
        } else {
            self.own_foreground
                || self.activation.main
                || self.activation.preview
                || self.activation.context
        }
    }

    /// Tracks pointer coverage and requests a collapse once until the shell acknowledges it.
    fn request_hover_collapse(&mut self, at: Instant, over: bool) -> bool {
        let ex = self.exemptions;
        if ex.blind_dragging || ex.resizing {
            return false;
        }
        if over != self.hover_over {
            self.hover_over = over;
            self.hover_collapse_pending = false;
            self.hover_left_at = if over { None } else { Some(at) };
        }
        let stage = self.stage;
        if stage.transition_pending || stage.in_capsule || !stage.hover_expanded {
            return false;
        }
        let locked = ex.hover_locked || ex.on_settings || ex.window_pinned;
        let due = !locked
            && !self.hover_collapse_pending
            && !stage.closing_to_idle
            && !over
            && self.hover_left_at.is_some_and(|left| {
                at.saturating_duration_since(left) >= stage.hover_collapse_delay
            });
        if due {
            self.hover_collapse_pending = true;
        }
        due
    }

    fn evaluate_panel(
        &mut self,
        at: Instant,
        press: Option<PointerPress>,
        out: &mut Vec<FocusEffect>,
    ) {
        let Some(visible) = self.visible else {
            return;
        };
        let ex = self.exemptions;
        if visible.dismissed || self.tray.is_some() || ex.companion_overlay {
            return;
        }
        if let Some(menu) = self.context {
            if self.stage.hover_expanded {
                let just_opened = at < menu.opened_at + millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS);
                if self.request_hover_collapse(at, self.pointer_over || just_opened) {
                    out.push(FocusEffect::CollapseHoverExpanded);
                    self.close_context_menu(out);
                }
            }
            return;
        }
        if ex.blind_dragging {
            return;
        }
        // Between the collapse morph and the capsule geometry settling, the panel is on its way
        // into standby; a decision here would restart the collapse.
        if visible.parked && self.stage.transition_pending && !self.stage.in_capsule {
            return;
        }
        if self.request_hover_collapse(at, self.pointer_over) {
            out.push(FocusEffect::CollapseHoverExpanded);
            return;
        }
        if ex.resizing {
            self.blur_started_at = None;
        }

        let stage = self.stage;
        let focused = self.panel_focused();
        let clicked_outside = !ex.resizing && press.is_some_and(|p| p.over_panel == Some(false));
        let in_suppress = self.suppress_blur_until.is_some_and(|until| at < until);
        let passive_hooked = self.passive_hooked();
        let anchor_switched = self.has_anchor
            && !focused
            && passive_hooked
            && !self.anchor_in_front
            && self.opened_for_at_least(at, PASSIVE_OVERLAY_ANCHOR_SWITCH_GRACE_MS);

        // Level part of the popover rule; only `last_window_focused` can change below.
        let popover_level = |last_window_focused: bool| {
            !stage.in_capsule
                && !stage.closing_to_idle
                && !focused
                && !in_suppress
                && !stage.hover_expanded
                && if passive_hooked {
                    anchor_switched
                } else {
                    last_window_focused
                }
        };
        let popover_due = popover_level(self.last_window_focused)
            || (clicked_outside && !stage.in_capsule && !stage.closing_to_idle);
        if popover_due && (clicked_outside || !self.popover_latch) {
            out.push(FocusEffect::DismissTransientPopovers);
        }
        self.decide_panel(
            at,
            focused,
            clicked_outside,
            anchor_switched,
            in_suppress,
            out,
        );
        // Latch the level as it stands after this decision, so a later input does not re-fire
        // the popover rule for a condition that already held here.
        self.popover_latch = popover_level(self.last_window_focused);
    }

    fn decide_panel(
        &mut self,
        at: Instant,
        focused: bool,
        clicked_outside: bool,
        anchor_switched: bool,
        in_suppress: bool,
        out: &mut Vec<FocusEffect>,
    ) {
        let ex = self.exemptions;
        let stage = self.stage;
        let passive_hooked = self.passive_hooked();
        if !stage.in_capsule && ex.on_settings && self.mode == PanelFocusMode::PassiveOverlay {
            out.push(FocusEffect::PromoteToActiveInput);
            return;
        }

        if focused {
            self.blur_started_at = None;
            if stage.hover_expanded && !stage.in_capsule {
                if ex.hover_locked || ex.on_settings || ex.window_pinned {
                    out.push(FocusEffect::PromoteHoverExpanded);
                } else {
                    self.last_window_focused = true;
                }
            } else if !self.last_window_focused {
                self.last_window_focused = true;
                out.push(FocusEffect::PanelFocused);
            }
        } else if passive_hooked && !stage.in_capsule {
            self.evaluate_passive_unfocused(at, clicked_outside, anchor_switched, in_suppress, out);
        } else {
            self.evaluate_unfocused(at, clicked_outside, in_suppress, out);
        }
    }

    /// A passive panel never owns focus; only outside activity ends it.
    fn evaluate_passive_unfocused(
        &mut self,
        at: Instant,
        clicked_outside: bool,
        anchor_switched: bool,
        in_suppress: bool,
        out: &mut Vec<FocusEffect>,
    ) {
        let ex = self.exemptions;
        let stage = self.stage;
        let transient_exempt =
            ex.modal_dialog || ex.resizing || ex.transient_hold || ex.hotkey_held;
        if ex.on_settings || stage.closing_to_idle || in_suppress || transient_exempt {
            return;
        }
        let outside_click = clicked_outside
            && (stage.hover_expanded
                || self.opened_for_at_least(at, PASSIVE_OVERLAY_OUTSIDE_CLICK_GRACE_MS));
        let external_activity = outside_click || (!stage.hover_expanded && anchor_switched);
        if !external_activity {
            return;
        }
        if ex.window_pinned {
            self.last_window_focused = false;
            self.blur_started_at = None;
            out.push(FocusEffect::YieldToBystander);
        } else {
            self.dismiss_panel(out);
        }
    }

    /// An activating panel closes on outside clicks and, once it had focus, after the blur
    /// debounce.
    fn evaluate_unfocused(
        &mut self,
        at: Instant,
        clicked_outside: bool,
        in_suppress: bool,
        out: &mut Vec<FocusEffect>,
    ) {
        let ex = self.exemptions;
        let stage = self.stage;
        let blur_exempt = ex.on_settings
            || ex.window_pinned
            || ex.modal_dialog
            || ex.resizing
            || ex.transient_hold;
        if blur_exempt {
            self.blur_started_at = None;
            self.last_window_focused = false;
            return;
        }
        if stage.in_capsule || stage.closing_to_idle || in_suppress {
            return;
        }
        if stage.hover_expanded {
            if clicked_outside {
                self.dismiss_panel(out);
            }
            return;
        }
        if self.last_window_focused {
            let debounce_elapsed = self.blur_started_at.is_some_and(|since| {
                at.saturating_duration_since(since) >= millis(BLUR_DEBOUNCE_MS)
            });
            if clicked_outside || debounce_elapsed {
                self.dismiss_panel(out);
            } else if self.blur_started_at.is_none() {
                self.blur_started_at = Some(at);
            }
        } else if clicked_outside && self.opened_for_at_least(at, FOREGROUND_LOCK_CLICK_GRACE_MS) {
            self.dismiss_panel(out);
        }
    }

    fn dismiss_panel(&mut self, out: &mut Vec<FocusEffect>) {
        if let Some(visible) = self.visible.as_mut() {
            visible.dismissed = true;
        }
        self.clear_focus_bookkeeping();
        out.push(FocusEffect::DismissPanel);
    }

    /// Whether the panel opened at least `grace_ms` ago; a panel with no opening instant (parked
    /// capsule, after a dismissal) has no grace left.
    fn opened_for_at_least(&self, at: Instant, grace_ms: u64) -> bool {
        self.opened_at
            .is_none_or(|opened| at.saturating_duration_since(opened) >= millis(grace_ms))
    }

    /// Earliest deadline after `after` at which a rule may change its outcome with the current
    /// facts. Press-only grace periods are not deadlines: a press is judged when it happens.
    fn next_deadline(&self, after: Instant) -> Option<Instant> {
        let mut candidates: [Option<Instant>; 7] = [None; 7];
        if self.visible.is_some_and(|v| !v.dismissed) {
            candidates[0] = self
                .opened_at
                .map(|opened| opened + millis(PASSIVE_OVERLAY_ANCHOR_SWITCH_GRACE_MS));
            candidates[1] = self.suppress_blur_until;
            candidates[2] = self
                .blur_started_at
                .map(|since| since + millis(BLUR_DEBOUNCE_MS));
            if !self.hover_over && !self.hover_collapse_pending {
                candidates[3] = self
                    .hover_left_at
                    .map(|left| left + self.stage.hover_collapse_delay);
            }
            candidates[4] = self
                .context
                .map(|menu| menu.opened_at + millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS));
        }
        candidates[5] = self
            .tray
            .filter(|menu| !menu.closing)
            .map(|menu| menu.opened_at + millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS));
        candidates[6] = self
            .context
            .filter(|menu| !menu.closing)
            .map(|menu| menu.opened_at + millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS));
        candidates
            .into_iter()
            .flatten()
            .filter(|deadline| *deadline > after)
            .min()
    }

    /// Evaluates every deadline strictly before `until` at its own instant.
    fn replay_deadlines_before(&mut self, until: Instant, out: &mut Vec<FocusEffect>) {
        for _ in 0..MAX_DEADLINE_STEPS {
            let Some(deadline) = self.next_deadline(self.now).filter(|d| *d < until) else {
                return;
            };
            self.now = deadline;
            self.evaluate(deadline, None, out);
        }
    }

    /// Earliest future instant at which an effect occurs if no further input arrives.
    fn next_effect_instant(&self) -> Option<Instant> {
        let mut sim = *self;
        let mut scratch = Vec::new();
        for _ in 0..MAX_DEADLINE_STEPS {
            let deadline = sim.next_deadline(sim.now)?;
            sim.now = deadline;
            sim.evaluate(deadline, None, &mut scratch);
            if !scratch.is_empty() {
                return Some(deadline);
            }
        }
        None
    }

    fn reschedule(&mut self, out: &mut Vec<FocusEffect>) {
        match self.next_effect_instant() {
            Some(wake) if self.wake != Some(wake) => {
                self.wake = Some(wake);
                out.push(FocusEffect::WakeAt(wake));
            }
            Some(_) => {}
            None => {
                if self.wake.take().is_some() {
                    out.push(FocusEffect::CancelWake);
                }
            }
        }
    }
}

/// An outside press closes a menu once its opening click can no longer be the cause.
fn outside_press_counts(elapsed: Duration, outside: bool) -> bool {
    outside && elapsed >= millis(TRAY_MENU_OUTSIDE_CLICK_GRACE_MS)
}

/// Tray-menu rule, shared by the activating context menu: an outside press after the click
/// grace, or losing activation (and, on strict platforms, the process foreground) after the
/// focus grace.
fn menu_blur_or_outside(
    elapsed: Duration,
    outside: bool,
    own_foreground: bool,
    active: bool,
) -> bool {
    outside_press_counts(elapsed, outside)
        || (elapsed >= millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS) && (!own_foreground || !active))
}

#[cfg(test)]
#[path = "focus_policy_tests.rs"]
mod tests;
