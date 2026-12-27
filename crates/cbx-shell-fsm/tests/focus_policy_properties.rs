//! Property tests for [`ShellFocusPolicy`] under random fact histories.
//!
//! The reference is the polling shell the policy replaces: the same rule functions evaluated
//! every millisecond. Both runs see the same history and the same shell reactions, and must
//! produce the same effects at the same instants (invariant 3). The policy run also checks:
//!
//! 1. Exemptions and open menus hold the panel open.
//! 2. A pinned passive panel yields and is never dismissed.
//! 4. A wake-up fires only when an effect is due, and none is pending once the panel is hidden
//!    and no menu is open.
//! 5. A hidden panel produces no panel effect.
//! 6. A press stamped before its consumer opened produces nothing.
//! 7. One dismissal per presentation and one close per menu.
use std::cell::RefCell;
use std::collections::HashSet;
use std::time::{Duration, Instant};

mod support;

use cbx_shell_fsm::{
    BLUR_DEBOUNCE_MS, FOREGROUND_LOCK_CLICK_GRACE_MS, FocusEffect, FocusInput, FocusPolicyCaps,
    FocusSurface, HoverExpandLockState, PASSIVE_OVERLAY_ANCHOR_SWITCH_GRACE_MS,
    PASSIVE_OVERLAY_OUTSIDE_CLICK_GRACE_MS, PanelExemptions, PanelFocusMode, PanelStage,
    PointerPress, ShellFocusPolicy, TRAY_MENU_FOCUS_BLUR_GRACE_MS,
    should_promote_hover_expanded_to_focused,
};
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngAlgorithm, TestRng, TestRunner};
use support::old_rules::{
    ExternalContextMenuCloseInput, HoverExpandedCollapseInput, PassiveOverlayPollDecision,
    PassiveOverlayPollInput, TransientPopoverPollInput, UnfocusedDismissDecision,
    UnfocusedPanelDismissInput, evaluate_passive_overlay_poll, evaluate_unfocused_panel_dismiss,
    should_close_external_context_menu, should_close_tray_menu,
    should_collapse_hover_expanded_panel, should_dismiss_transient_popovers_on_poll,
};

const ACTIVATION_SUPPRESS_MS: u64 = 260;
const SETTLE_LIMIT: usize = 8;
const TAIL_MS: u64 = 3_000;

#[derive(Debug, Clone, Copy)]
enum Op {
    Open(u8, bool, bool),
    Park,
    Expand,
    Hide,
    Stage(bool, bool, bool, bool, u8),
    Mode(u8, bool),
    Exempt(u16),
    Pin(bool),
    Activate,
    Suppress(u16),
    Surface(u8, bool),
    Foreground(bool, bool),
    Press(u8, u8, u8),
    StalePress,
    Over(bool),
    TrayOpen,
    TrayClose,
    CtxOpen(bool),
    CtxClose,
}

#[derive(Debug, Clone)]
struct Script {
    caps: FocusPolicyCaps,
    dock_on_dismiss: bool,
    ops: Vec<(u64, Op)>,
}

fn arb_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0u8..3, any::<bool>(), any::<bool>()).prop_map(|(m, a, f)| Op::Open(m, a, f)),
        1 => Just(Op::Park),
        1 => Just(Op::Expand),
        1 => Just(Op::Hide),
        2 => (
            prop::bool::weighted(0.15),
            prop::bool::weighted(0.1),
            prop::bool::weighted(0.1),
            prop::bool::weighted(0.4),
            0u8..3,
        )
            .prop_map(|(c, z, t, h, d)| Op::Stage(c, z, t, h, d)),
        2 => (0u8..3, any::<bool>()).prop_map(|(m, a)| Op::Mode(m, a)),
        3 => (any::<u16>(), any::<u16>(), any::<u16>(), prop::bool::weighted(0.25))
            .prop_map(|(a, b, c, pinned)| Op::Exempt((a & b & c & !2) | (u16::from(pinned) << 1))),
        2 => any::<bool>().prop_map(Op::Pin),
        1 => Just(Op::Activate),
        1 => (0u16..500).prop_map(Op::Suppress),
        4 => (0u8..4, any::<bool>()).prop_map(|(s, a)| Op::Surface(s, a)),
        5 => (any::<bool>(), any::<bool>()).prop_map(|(o, a)| Op::Foreground(o, a)),
        6 => (0u8..3, 0u8..3, 0u8..3).prop_map(|(p, t, c)| Op::Press(p, t, c)),
        1 => Just(Op::StalePress),
        4 => any::<bool>().prop_map(Op::Over),
        1 => Just(Op::TrayOpen),
        1 => Just(Op::TrayClose),
        1 => any::<bool>().prop_map(Op::CtxOpen),
        1 => Just(Op::CtxClose),
    ]
}

fn arb_script() -> impl Strategy<Value = Script> {
    (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        prop::collection::vec((1u64..180, arb_op()), 1..48),
    )
        .prop_map(|(strict, hook, dock_on_dismiss, steps)| {
            let mut t = 0;
            let ops = steps
                .into_iter()
                .map(|(gap, op)| {
                    t += gap;
                    (t, op)
                })
                .collect();
            Script {
                caps: FocusPolicyCaps {
                    strict_os_foreground_focus: strict,
                    passive_key_hook: hook,
                },
                dock_on_dismiss,
                ops,
            }
        })
}

const fn mode_of(m: u8) -> PanelFocusMode {
    match m {
        0 => PanelFocusMode::PassiveOverlay,
        1 => PanelFocusMode::ActiveInput,
        _ => PanelFocusMode::PinnedBystander,
    }
}

const fn tri(v: u8) -> Option<bool> {
    match v {
        0 => None,
        1 => Some(true),
        _ => Some(false),
    }
}

const fn exemptions_of(bits: u16) -> PanelExemptions {
    PanelExemptions {
        on_settings: bits & 1 != 0,
        window_pinned: bits & 2 != 0,
        modal_dialog: bits & 4 != 0,
        resizing: bits & 8 != 0,
        blind_dragging: bits & 16 != 0,
        hotkey_held: bits & 32 != 0,
        transient_hold: bits & 64 != 0,
        hover_locked: bits & 128 != 0,
        companion_overlay: bits & 256 != 0,
    }
}

const fn is_panel_effect(effect: FocusEffect) -> bool {
    matches!(
        effect,
        FocusEffect::DismissPanel
            | FocusEffect::YieldToBystander
            | FocusEffect::DismissTransientPopovers
            | FocusEffect::PromoteToActiveInput
            | FocusEffect::PromoteHoverExpanded
            | FocusEffect::PanelFocused
            | FocusEffect::CollapseHoverExpanded
    )
}

/// What the shell knows and how it reacts to effects; shared by both runs.
#[derive(Debug, Clone, Copy)]
struct Shell {
    base: Instant,
    dock_on_dismiss: bool,
    visible: bool,
    epoch: u64,
    mode: PanelFocusMode,
    has_anchor: bool,
    stage: PanelStage,
    exemptions: PanelExemptions,
    tray_opened: Option<u64>,
    ctx_opened: Option<u64>,
}

impl Shell {
    fn new(base: Instant, dock_on_dismiss: bool) -> Self {
        Self {
            base,
            dock_on_dismiss,
            visible: false,
            epoch: 0,
            mode: PanelFocusMode::PassiveOverlay,
            has_anchor: false,
            stage: PanelStage::default(),
            exemptions: PanelExemptions::default(),
            tray_opened: None,
            ctx_opened: None,
        }
    }

    fn at(&self, ms: u64) -> Instant {
        self.base + Duration::from_millis(ms)
    }

    /// Opening instant of whichever consumer a press would reach.
    fn press_consumer_opened(&self) -> Option<u64> {
        self.tray_opened
            .or(self.ctx_opened)
            .or(self.visible.then_some(self.epoch))
    }

    /// Inputs for `op` at `t`, plus the stamp they carry.
    fn translate(&mut self, t: u64, op: Op) -> (u64, Vec<FocusInput>) {
        let input = match op {
            Op::Open(m, a, f) => FocusInput::PanelOpened {
                mode: mode_of(m),
                has_anchor: a,
                focused: f,
            },
            Op::Park => FocusInput::PanelParked,
            Op::Expand => FocusInput::PanelExpanded,
            Op::Hide => FocusInput::PanelHidden,
            Op::Stage(c, z, tr, h, d) => FocusInput::Stage(PanelStage {
                in_capsule: c,
                closing_to_idle: z,
                transition_pending: tr,
                hover_expanded: h,
                hover_collapse_delay: Duration::from_millis([0, 150, 400][usize::from(d)]),
            }),
            Op::Mode(m, a) => FocusInput::Mode {
                mode: mode_of(m),
                has_anchor: a,
            },
            Op::Exempt(bits) => FocusInput::Exemptions(exemptions_of(bits)),
            Op::Pin(pinned) => FocusInput::Exemptions(PanelExemptions {
                window_pinned: pinned,
                ..self.exemptions
            }),
            Op::Activate => FocusInput::ActivationRequested,
            Op::Suppress(ms) => FocusInput::BlurSuppressedUntil(self.at(t + u64::from(ms))),
            Op::Surface(s, active) => FocusInput::SurfaceActivation {
                surface: match s {
                    0 => FocusSurface::MainPanel,
                    1 => FocusSurface::HoverPreview,
                    2 => FocusSurface::ContextMenu,
                    _ => FocusSurface::TrayMenu,
                },
                active,
            },
            Op::Foreground(own, anchor) => FocusInput::Foreground {
                own_process: own,
                anchor_in_front: anchor,
            },
            Op::Press(p, tr, c) => FocusInput::PointerPressed(PointerPress {
                over_panel: tri(p),
                over_tray_menu: tri(tr),
                over_context_menu: tri(c),
            }),
            Op::StalePress => {
                return match self.press_consumer_opened() {
                    Some(opened) if opened > 0 => (
                        opened - 1,
                        vec![FocusInput::PointerPressed(PointerPress {
                            over_panel: Some(false),
                            over_tray_menu: Some(false),
                            over_context_menu: Some(false),
                        })],
                    ),
                    _ => (t, vec![FocusInput::Tick]),
                };
            }
            Op::Over(over) => FocusInput::PointerOverSurfaces(over),
            Op::TrayOpen => FocusInput::TrayMenuOpened,
            Op::TrayClose => FocusInput::TrayMenuClosed,
            Op::CtxOpen(non_activating) => FocusInput::ContextMenuOpened { non_activating },
            Op::CtxClose => FocusInput::ContextMenuClosed,
        };
        self.observe(t, input);
        (t, vec![input])
    }

    fn observe(&mut self, t: u64, input: FocusInput) {
        match input {
            FocusInput::PanelOpened {
                mode, has_anchor, ..
            } => {
                self.visible = true;
                self.epoch = t;
                self.mode = mode;
                self.has_anchor = has_anchor;
            }
            FocusInput::PanelParked => {
                self.visible = true;
                self.epoch = t;
            }
            FocusInput::PanelExpanded => {
                if self.visible {
                    self.epoch = t;
                }
            }
            FocusInput::PanelHidden => self.visible = false,
            FocusInput::Stage(stage) => self.stage = stage,
            FocusInput::Mode { mode, has_anchor } => {
                self.mode = mode;
                self.has_anchor = has_anchor;
            }
            FocusInput::Exemptions(ex) => self.exemptions = ex,
            FocusInput::TrayMenuOpened => self.tray_opened = Some(t),
            FocusInput::TrayMenuClosed => self.tray_opened = None,
            FocusInput::ContextMenuOpened { .. } => self.ctx_opened = Some(t),
            FocusInput::ContextMenuClosed => self.ctx_opened = None,
            _ => {}
        }
    }

    /// The shell's synchronous reaction to `effects`, as one batch of policy inputs.
    fn react(&mut self, t: u64, effects: &[FocusEffect]) -> Vec<FocusInput> {
        let mut inputs = Vec::new();
        for effect in effects {
            match effect {
                FocusEffect::DismissPanel if self.dock_on_dismiss => {
                    inputs.push(FocusInput::PanelParked);
                    inputs.push(FocusInput::Stage(PanelStage {
                        closing_to_idle: true,
                        hover_expanded: false,
                        ..self.stage
                    }));
                }
                FocusEffect::DismissPanel => inputs.push(FocusInput::PanelHidden),
                FocusEffect::YieldToBystander => inputs.push(FocusInput::Mode {
                    mode: PanelFocusMode::PinnedBystander,
                    has_anchor: self.has_anchor,
                }),
                FocusEffect::PromoteToActiveInput => {
                    inputs.push(FocusInput::Mode {
                        mode: PanelFocusMode::ActiveInput,
                        has_anchor: self.has_anchor,
                    });
                    inputs.push(FocusInput::ActivationRequested);
                }
                FocusEffect::PromoteHoverExpanded => {
                    inputs.push(FocusInput::Stage(PanelStage {
                        hover_expanded: false,
                        ..self.stage
                    }));
                    inputs.push(FocusInput::Mode {
                        mode: PanelFocusMode::ActiveInput,
                        has_anchor: self.has_anchor,
                    });
                    inputs.push(FocusInput::ActivationRequested);
                }
                FocusEffect::CollapseHoverExpanded => inputs.push(FocusInput::Stage(PanelStage {
                    closing_to_idle: true,
                    ..self.stage
                })),
                FocusEffect::CloseTrayMenu => inputs.push(FocusInput::TrayMenuClosed),
                FocusEffect::CloseContextMenu => inputs.push(FocusInput::ContextMenuClosed),
                _ => {}
            }
        }
        for input in &inputs {
            self.observe(t, *input);
        }
        inputs
    }
}

type Log = Vec<(u64, FocusEffect)>;

fn end_of(script: &Script) -> u64 {
    script.ops.last().map_or(0, |(t, _)| *t) + TAIL_MS
}

/// Invariant bookkeeping for the policy run.
#[derive(Debug, Default)]
struct Checks {
    dismissals_this_presentation: u32,
    tray_closes: u32,
    ctx_closes: u32,
}

impl Checks {
    fn on_inputs(&mut self, inputs: &[FocusInput]) {
        for input in inputs {
            match input {
                FocusInput::PanelOpened { .. }
                | FocusInput::PanelParked
                | FocusInput::PanelExpanded => {
                    self.dismissals_this_presentation = 0;
                }
                FocusInput::TrayMenuOpened => self.tray_closes = 0,
                FocusInput::ContextMenuOpened { .. } => self.ctx_closes = 0,
                _ => {}
            }
        }
    }

    fn on_effects(&mut self, caps: FocusPolicyCaps, shell: &Shell, effects: &[FocusEffect]) {
        let ex = shell.exemptions;
        for effect in effects.iter().copied() {
            if is_panel_effect(effect) {
                assert!(shell.visible, "invariant 5: {effect:?} while hidden");
            }
            if matches!(
                effect,
                FocusEffect::DismissPanel | FocusEffect::YieldToBystander
            ) {
                assert!(
                    !(ex.modal_dialog
                        || ex.transient_hold
                        || ex.resizing
                        || ex.blind_dragging
                        || ex.companion_overlay
                        || shell.tray_opened.is_some()
                        || shell.ctx_opened.is_some()),
                    "invariant 1: {effect:?} while exempt {ex:?}"
                );
            }
            if effect == FocusEffect::DismissPanel {
                let passive_path = shell.mode == PanelFocusMode::PassiveOverlay
                    && caps.passive_key_hook
                    && !shell.stage.in_capsule;
                assert!(
                    !(passive_path && ex.window_pinned),
                    "invariant 2: pinned passive panel dismissed"
                );
                self.dismissals_this_presentation += 1;
                assert!(self.dismissals_this_presentation <= 1, "invariant 7: panel");
            }
            if effect == FocusEffect::CloseTrayMenu {
                self.tray_closes += 1;
                assert!(self.tray_closes <= 1, "invariant 7: tray menu");
            }
            if effect == FocusEffect::CloseContextMenu {
                self.ctx_closes += 1;
                assert!(self.ctx_closes <= 1, "invariant 7: context menu");
            }
        }
    }
}

fn record(log: &mut Log, t: u64, effects: &[FocusEffect]) {
    log.extend(
        effects
            .iter()
            .copied()
            .filter(|e| !matches!(e, FocusEffect::WakeAt(_) | FocusEffect::CancelWake))
            .map(|e| (t, e)),
    );
}

fn wake_ms(shell: &Shell, wake: Instant) -> u64 {
    u64::try_from(wake.duration_since(shell.base).as_millis()).unwrap_or(u64::MAX)
}

fn run_policy(script: &Script) -> Log {
    let base = Instant::now();
    let mut shell = Shell::new(base, script.dock_on_dismiss);
    let mut policy = ShellFocusPolicy::new(script.caps, base);
    let mut checks = Checks::default();
    let mut log = Log::new();

    let settle = |policy: &mut ShellFocusPolicy,
                  shell: &mut Shell,
                  checks: &mut Checks,
                  log: &mut Log,
                  t: u64,
                  mut effects: Vec<FocusEffect>| {
        let mut settled = false;
        for _ in 0..SETTLE_LIMIT {
            let reactions = shell.react(t, &effects);
            if reactions.is_empty() {
                settled = true;
                break;
            }
            checks.on_inputs(&reactions);
            effects = policy.step_batch(shell.at(t), &reactions);
            checks.on_effects(script.caps, shell, &effects);
            record(log, t, &effects);
        }
        assert!(settled, "effects did not settle at {t}ms");
    };

    let fire_wakes_before = |policy: &mut ShellFocusPolicy,
                             shell: &mut Shell,
                             checks: &mut Checks,
                             log: &mut Log,
                             limit: u64| {
        while let Some(wake) = policy.pending_wake() {
            let t = wake_ms(shell, wake);
            if t >= limit {
                return;
            }
            let effects = policy.step(wake, FocusInput::Tick);
            checks.on_effects(script.caps, shell, &effects);
            assert!(
                effects
                    .iter()
                    .any(|e| !matches!(e, FocusEffect::WakeAt(_) | FocusEffect::CancelWake)),
                "invariant 4: wake at {t}ms fired without an effect"
            );
            record(log, t, &effects);
            settle(policy, shell, checks, log, t, effects);
        }
    };

    for (t, op) in script.ops.iter().copied() {
        fire_wakes_before(&mut policy, &mut shell, &mut checks, &mut log, t);
        let stale = matches!(op, Op::StalePress);
        let wake_due_now = policy
            .pending_wake()
            .is_some_and(|w| wake_ms(&shell, w) <= t);
        let (stamp, inputs) = shell.translate(t, op);
        checks.on_inputs(&inputs);
        let effects = if stamp == t {
            policy.step_batch(shell.at(t), &inputs)
        } else {
            // A stale input is stamped in the past but delivered now.
            let mut fx = policy.step_batch(shell.at(t), &[FocusInput::Tick]);
            fx.extend(policy.step_batch(shell.at(stamp), &inputs));
            fx
        };
        if stale && !wake_due_now {
            assert!(
                effects
                    .iter()
                    .all(|e| matches!(e, FocusEffect::WakeAt(_) | FocusEffect::CancelWake)),
                "invariant 6: stale press acted: {effects:?}"
            );
        }
        checks.on_effects(script.caps, &shell, &effects);
        record(&mut log, t, &effects);
        settle(&mut policy, &mut shell, &mut checks, &mut log, t, effects);
        if !shell.visible && shell.tray_opened.is_none() && shell.ctx_opened.is_none() {
            assert_eq!(
                policy.pending_wake(),
                None,
                "invariant 4: idle wake at {t}ms"
            );
        }
    }
    fire_wakes_before(
        &mut policy,
        &mut shell,
        &mut checks,
        &mut log,
        end_of(script) + 1,
    );
    log
}

#[derive(Debug, Clone, Copy)]
struct RefMenu {
    opened: u64,
    non_activating: bool,
    closing: bool,
}

/// The polling shell: the old rule functions evaluated on every millisecond.
#[derive(Debug, Clone, Copy)]
struct Reference {
    caps: FocusPolicyCaps,
    base: Instant,
    own_fg: bool,
    anchor_fg: bool,
    pointer_over: bool,
    main_active: bool,
    preview_active: bool,
    ctx_active: bool,
    tray_active: bool,
    mode: PanelFocusMode,
    has_anchor: bool,
    stage: PanelStage,
    ex: PanelExemptions,
    visible: bool,
    dismissed: bool,
    parked: bool,
    opened_at: Option<u64>,
    last_window_focused: bool,
    blur_started_at: Option<u64>,
    suppress_until: Option<u64>,
    is_pointer_over: bool,
    hover_left_at: Option<u64>,
    popover_latch: bool,
    tray: Option<RefMenu>,
    ctx: Option<RefMenu>,
}

impl Reference {
    fn new(caps: FocusPolicyCaps, base: Instant) -> Self {
        Self {
            caps,
            base,
            own_fg: false,
            anchor_fg: true,
            pointer_over: false,
            main_active: false,
            preview_active: false,
            ctx_active: false,
            tray_active: false,
            mode: PanelFocusMode::PassiveOverlay,
            has_anchor: false,
            stage: PanelStage::default(),
            ex: PanelExemptions::default(),
            visible: false,
            dismissed: false,
            parked: false,
            opened_at: None,
            last_window_focused: false,
            blur_started_at: None,
            suppress_until: None,
            is_pointer_over: false,
            hover_left_at: None,
            popover_latch: false,
            tray: None,
            ctx: None,
        }
    }

    fn clear_bookkeeping(&mut self) {
        self.last_window_focused = false;
        self.opened_at = None;
        self.blur_started_at = None;
    }

    fn apply(&mut self, t: u64, input: FocusInput) -> Option<PointerPress> {
        match input {
            FocusInput::PanelOpened {
                mode,
                has_anchor,
                focused,
            } => {
                self.mode = mode;
                self.has_anchor = has_anchor;
                self.last_window_focused = focused;
                self.opened_at = Some(t);
                self.visible = true;
                self.dismissed = false;
                self.parked = false;
                self.popover_latch = false;
            }
            FocusInput::PanelParked => {
                self.clear_bookkeeping();
                self.visible = true;
                self.dismissed = false;
                self.parked = true;
                self.popover_latch = false;
            }
            FocusInput::PanelExpanded => {
                if self.visible {
                    self.dismissed = false;
                    self.parked = false;
                    self.popover_latch = false;
                }
            }
            FocusInput::PanelHidden => {
                self.clear_bookkeeping();
                self.visible = false;
                self.popover_latch = false;
            }
            FocusInput::Stage(stage) => {
                if (stage.hover_expanded && !self.stage.hover_expanded)
                    || (stage.in_capsule && !self.stage.in_capsule)
                {
                    self.hover_left_at = None;
                }
                self.stage = stage;
            }
            FocusInput::Mode { mode, has_anchor } => {
                self.mode = mode;
                self.has_anchor = has_anchor;
            }
            FocusInput::Exemptions(ex) => self.ex = ex,
            FocusInput::ActivationRequested => {
                self.blur_started_at = None;
                self.last_window_focused = true;
                let until = t + ACTIVATION_SUPPRESS_MS;
                self.suppress_until = Some(self.suppress_until.map_or(until, |p| p.max(until)));
            }
            FocusInput::BlurSuppressedUntil(until) => {
                self.blur_started_at = None;
                let until = u64::try_from(until.duration_since(self.base).as_millis()).unwrap_or(0);
                self.suppress_until = Some(self.suppress_until.map_or(until, |p| p.max(until)));
            }
            FocusInput::SurfaceActivation { surface, active } => match surface {
                FocusSurface::MainPanel => self.main_active = active,
                FocusSurface::HoverPreview => self.preview_active = active,
                FocusSurface::ContextMenu => self.ctx_active = active,
                FocusSurface::TrayMenu => self.tray_active = active,
            },
            FocusInput::Foreground {
                own_process,
                anchor_in_front,
            } => {
                self.own_fg = own_process;
                self.anchor_fg = anchor_in_front;
            }
            FocusInput::PointerPressed(press) => return Some(press),
            FocusInput::PointerOverSurfaces(over) => self.pointer_over = over,
            FocusInput::TrayMenuOpened => {
                self.tray = Some(RefMenu {
                    opened: t,
                    non_activating: false,
                    closing: false,
                });
            }
            FocusInput::TrayMenuClosed => self.tray = None,
            FocusInput::ContextMenuOpened { non_activating } => {
                self.ctx = Some(RefMenu {
                    opened: t,
                    non_activating,
                    closing: false,
                });
            }
            FocusInput::ContextMenuClosed => self.ctx = None,
            FocusInput::Tick => {}
        }
        None
    }

    fn menu_os_fg(&self) -> bool {
        if self.caps.strict_os_foreground_focus {
            self.own_fg
        } else {
            true
        }
    }

    fn poll(&mut self, t: u64, press: Option<PointerPress>) -> Vec<FocusEffect> {
        let mut out = Vec::new();
        let mut press = press;
        if let Some(menu) = self.tray {
            let p = press.take();
            if !menu.closing
                && should_close_tray_menu(
                    Duration::from_millis(t - menu.opened),
                    self.caps.strict_os_foreground_focus,
                    self.menu_os_fg(),
                    self.tray_active,
                    p.is_some(),
                    p.and_then(|p| p.over_tray_menu),
                )
            {
                out.push(FocusEffect::CloseTrayMenu);
                self.tray = Some(RefMenu {
                    closing: true,
                    ..menu
                });
            }
        }
        if let Some(menu) = self.ctx {
            let p = press.take();
            if !menu.closing
                && should_close_external_context_menu(ExternalContextMenuCloseInput {
                    elapsed: Duration::from_millis(t - menu.opened),
                    non_activating: menu.non_activating,
                    transient_target_alive: !self.has_anchor || self.anchor_fg,
                    strict_os_fg: self.caps.strict_os_foreground_focus,
                    os_fg: self.menu_os_fg(),
                    popup_active: self.ctx_active,
                    main_active: self.main_active,
                    mouse_just_pressed: p.is_some(),
                    cursor_over_popup: p.and_then(|p| p.over_context_menu),
                })
            {
                self.close_ctx(&mut out);
            }
        }
        self.poll_panel(t, press, &mut out);
        out
    }

    fn close_ctx(&mut self, out: &mut Vec<FocusEffect>) {
        if let Some(menu) = self.ctx
            && !menu.closing
        {
            out.push(FocusEffect::CloseContextMenu);
            self.ctx = Some(RefMenu {
                closing: true,
                ..menu
            });
        }
    }

    /// The workspace hover tick for a full panel.
    fn tick_hover(&mut self, t: u64, over: bool) -> bool {
        if self.ex.blind_dragging || self.ex.resizing {
            return false;
        }
        if over != self.is_pointer_over {
            self.is_pointer_over = over;
            self.hover_left_at = if over { None } else { Some(t) };
        }
        if self.stage.transition_pending || self.stage.in_capsule {
            return false;
        }
        let lock = HoverExpandLockState {
            hover_expanded: self.stage.hover_expanded,
            search_focused: self.ex.hover_locked,
            editing_inline: false,
            on_settings: self.ex.on_settings,
            window_pinned: self.ex.window_pinned,
        };
        if should_promote_hover_expanded_to_focused(lock) {
            return false;
        }
        should_collapse_hover_expanded_panel(HoverExpandedCollapseInput {
            lock,
            already_closing: self.stage.closing_to_idle,
            pointer_over_any_surface: self.is_pointer_over,
            elapsed_since_leave: self
                .hover_left_at
                .map(|left| Duration::from_millis(t - left)),
            collapse_delay: self.stage.hover_collapse_delay,
        })
    }

    fn opened_for(&self, t: u64, grace: u64) -> bool {
        self.opened_at.is_none_or(|opened| t - opened >= grace)
    }

    fn poll_panel(&mut self, t: u64, press: Option<PointerPress>, out: &mut Vec<FocusEffect>) {
        if !self.visible || self.dismissed || self.tray.is_some() || self.ex.companion_overlay {
            return;
        }
        if let Some(menu) = self.ctx {
            if self.stage.hover_expanded {
                let just_opened = t - menu.opened < TRAY_MENU_FOCUS_BLUR_GRACE_MS;
                if self.tick_hover(t, self.pointer_over || just_opened) {
                    out.push(FocusEffect::CollapseHoverExpanded);
                    self.close_ctx(out);
                }
            }
            return;
        }
        if self.ex.blind_dragging {
            return;
        }
        // The polling shell restarted a collapse it had already started; the policy waits for
        // the capsule geometry instead, and so does this reference.
        if self.parked && self.stage.transition_pending && !self.stage.in_capsule {
            return;
        }
        if self.tick_hover(t, self.pointer_over) {
            out.push(FocusEffect::CollapseHoverExpanded);
            return;
        }
        let ex = self.ex;
        let st = self.stage;
        if ex.resizing {
            self.blur_started_at = None;
        }
        let now_focused = if self.caps.strict_os_foreground_focus {
            self.own_fg
        } else {
            self.own_fg || self.main_active || self.preview_active || self.ctx_active
        };
        let clicked_outside = !ex.resizing && press.is_some_and(|p| p.over_panel == Some(false));
        let in_suppress = self.suppress_until.is_some_and(|until| t < until);
        let hook = self.caps.passive_key_hook;
        let anchor_grace = self.opened_for(t, PASSIVE_OVERLAY_ANCHOR_SWITCH_GRACE_MS);
        let (has_anchor_target, anchor_still_foreground) = if self.has_anchor {
            if !now_focused && self.mode == PanelFocusMode::PassiveOverlay && hook {
                (true, self.anchor_fg)
            } else {
                (true, true)
            }
        } else {
            (false, true)
        };
        let popover_input = TransientPopoverPollInput {
            in_capsule: st.in_capsule,
            closing_to_idle: st.closing_to_idle,
            hover_expanded: st.hover_expanded,
            focus_mode: self.mode,
            passive_hook_supported: hook,
            now_focused,
            last_window_focused: self.last_window_focused,
            in_open_blur_suppress_window: in_suppress,
            clicked_outside,
            has_anchor_target,
            anchor_still_foreground,
            anchor_switch_grace_elapsed: anchor_grace,
        };
        let level = should_dismiss_transient_popovers_on_poll(TransientPopoverPollInput {
            clicked_outside: false,
            ..popover_input
        });
        if should_dismiss_transient_popovers_on_poll(popover_input)
            && (clicked_outside || !self.popover_latch)
        {
            out.push(FocusEffect::DismissTransientPopovers);
        }
        self.popover_latch = level;

        if !st.in_capsule && ex.on_settings && self.mode == PanelFocusMode::PassiveOverlay {
            out.push(FocusEffect::PromoteToActiveInput);
            return;
        }

        if now_focused {
            self.blur_started_at = None;
            if st.hover_expanded && !st.in_capsule {
                let lock = HoverExpandLockState {
                    hover_expanded: true,
                    search_focused: ex.hover_locked,
                    editing_inline: false,
                    on_settings: ex.on_settings,
                    window_pinned: ex.window_pinned,
                };
                if should_promote_hover_expanded_to_focused(lock) {
                    out.push(FocusEffect::PromoteHoverExpanded);
                } else {
                    self.last_window_focused = true;
                }
            } else if !self.last_window_focused {
                self.last_window_focused = true;
                out.push(FocusEffect::PanelFocused);
            }
            return;
        }

        if self.mode == PanelFocusMode::PassiveOverlay && !st.in_capsule && hook {
            let transient_ws = ex.modal_dialog || ex.resizing || ex.transient_hold;
            match evaluate_passive_overlay_poll(PassiveOverlayPollInput {
                in_capsule: st.in_capsule,
                closing_to_idle: st.closing_to_idle,
                hover_expanded: st.hover_expanded,
                window_pinned: ex.window_pinned,
                transient_blur_exempt: transient_ws
                    || ex.resizing
                    || ex.blind_dragging
                    || ex.hotkey_held,
                on_settings: ex.on_settings,
                in_open_blur_suppress_window: in_suppress,
                clicked_outside,
                outside_click_grace_elapsed: self
                    .opened_for(t, PASSIVE_OVERLAY_OUTSIDE_CLICK_GRACE_MS),
                has_anchor_target,
                anchor_still_foreground,
                anchor_switch_grace_elapsed: anchor_grace,
            }) {
                PassiveOverlayPollDecision::KeepPassiveHooked => {}
                PassiveOverlayPollDecision::YieldPinnedToBystander => {
                    self.last_window_focused = false;
                    self.blur_started_at = None;
                    out.push(FocusEffect::YieldToBystander);
                }
                PassiveOverlayPollDecision::DismissToStandby => {
                    self.dismissed = true;
                    self.clear_bookkeeping();
                    out.push(FocusEffect::DismissPanel);
                }
            }
            return;
        }

        let blur_exempt = ex.on_settings
            || ex.window_pinned
            || ex.modal_dialog
            || ex.resizing
            || ex.transient_hold;
        match evaluate_unfocused_panel_dismiss(UnfocusedPanelDismissInput {
            in_capsule: st.in_capsule,
            closing_to_idle: st.closing_to_idle,
            hover_expanded: st.hover_expanded,
            blur_exempt,
            on_settings: ex.on_settings,
            in_open_blur_suppress_window: in_suppress,
            last_window_focused: self.last_window_focused,
            blur_debounce_elapsed: self
                .blur_started_at
                .is_some_and(|since| t - since >= BLUR_DEBOUNCE_MS),
            clicked_outside,
            outside_click_grace_elapsed: self.opened_for(t, FOREGROUND_LOCK_CLICK_GRACE_MS),
        }) {
            UnfocusedDismissDecision::ExemptResetFocus => {
                self.blur_started_at = None;
                self.last_window_focused = false;
            }
            UnfocusedDismissDecision::KeepOpen => {}
            UnfocusedDismissDecision::ArmOrWaitBlurDebounce => {
                self.blur_started_at.get_or_insert(t);
            }
            UnfocusedDismissDecision::DismissNow => {
                self.dismissed = true;
                self.clear_bookkeeping();
                out.push(FocusEffect::DismissPanel);
            }
        }
    }
}

fn run_reference(script: &Script) -> Log {
    let base = Instant::now();
    let mut shell = Shell::new(base, script.dock_on_dismiss);
    let mut reference = Reference::new(script.caps, base);
    let mut log = Log::new();
    let mut ops = script.ops.iter().copied().peekable();
    for t in 0..=end_of(script) {
        let mut press = None;
        if let Some((_, op)) = ops.next_if(|(at, _)| *at == t) {
            let (stamp, inputs) = shell.translate(t, op);
            // The polling shell never saw a press from before its consumer opened.
            if stamp == t {
                for input in inputs {
                    if let Some(p) = reference.apply(t, input) {
                        press = Some(p);
                    }
                }
            }
        }
        let mut effects = reference.poll(t, press);
        record(&mut log, t, &effects);
        let mut settled = false;
        for _ in 0..SETTLE_LIMIT {
            let reactions = shell.react(t, &effects);
            if reactions.is_empty() {
                settled = true;
                break;
            }
            for input in reactions {
                reference.apply(t, input);
            }
            effects = reference.poll(t, None);
            record(&mut log, t, &effects);
        }
        assert!(settled, "reference did not settle at {t}ms");
    }
    log
}

fn check_cases(runner: &mut TestRunner) -> HashSet<String> {
    let seen = RefCell::new(HashSet::new());
    let result = runner.run(&arb_script(), |script| {
        let policy_log = run_policy(&script);
        let reference_log = run_reference(&script);
        seen.borrow_mut().extend(
            policy_log
                .iter()
                .map(|(_, e)| format!("{e:?}").split('(').next().unwrap_or("").to_owned()),
        );
        prop_assert_eq!(policy_log, reference_log, "script: {:?}", script);
        Ok(())
    });
    assert!(result.is_ok(), "{result:?}");
    seen.into_inner()
}

#[test]
fn policy_matches_the_polling_reference_and_keeps_its_invariants() {
    let config = ProptestConfig {
        cases: 1024,
        ..ProptestConfig::default()
    };
    // A fixed seed makes the coverage check below stable; the random run explores further.
    let seen = check_cases(&mut TestRunner::new_with_rng(
        config.clone(),
        TestRng::deterministic_rng(RngAlgorithm::ChaCha),
    ));
    for effect in [
        "DismissPanel",
        "YieldToBystander",
        "DismissTransientPopovers",
        "PromoteToActiveInput",
        "PromoteHoverExpanded",
        "PanelFocused",
        "CollapseHoverExpanded",
        "CloseTrayMenu",
        "CloseContextMenu",
    ] {
        assert!(seen.contains(effect), "no script produced {effect}");
    }
    check_cases(&mut TestRunner::new(config));
}

#[test]
fn stale_press_at_hover_deadline_replays_the_minimized_script() {
    let script = Script {
        caps: FocusPolicyCaps {
            strict_os_foreground_focus: false,
            passive_key_hook: false,
        },
        dock_on_dismiss: false,
        ops: vec![
            (1, Op::Stage(false, false, false, true, 1)),
            (2, Op::Over(true)),
            (3, Op::Open(0, false, false)),
            (4, Op::Over(false)),
            (154, Op::StalePress),
        ],
    };
    let policy = run_policy(&script);
    let reference = run_reference(&script);
    assert_eq!(policy, reference, "{script:?}");
}

#[test]
fn a_reopened_hover_stage_can_collapse_on_the_existing_departure() {
    let script = Script {
        caps: FocusPolicyCaps {
            strict_os_foreground_focus: false,
            passive_key_hook: false,
        },
        dock_on_dismiss: false,
        ops: vec![
            (1, Op::Stage(false, false, false, true, 0)),
            (2, Op::CtxOpen(false)),
            (3, Op::Open(0, false, false)),
            (4, Op::Open(0, false, false)),
            (5, Op::Mode(0, false)),
            (82, Op::Press(0, 0, 2)),
            (83, Op::Open(0, false, false)),
            (84, Op::Stage(false, false, false, true, 0)),
        ],
    };
    let policy = run_policy(&script);
    let reference = run_reference(&script);
    assert_eq!(policy, reference, "{script:?}");
}
