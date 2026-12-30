use super::*;

const STRICT_HOOKED: FocusPolicyCaps = FocusPolicyCaps {
    strict_os_foreground_focus: true,
    passive_key_hook: true,
};

const TOOLKIT_UNHOOKED: FocusPolicyCaps = FocusPolicyCaps {
    strict_os_foreground_focus: false,
    passive_key_hook: false,
};

struct Clock {
    base: Instant,
}

impl Clock {
    fn new() -> Self {
        Self {
            base: Instant::now(),
        }
    }

    fn at(&self, ms: u64) -> Instant {
        self.base + Duration::from_millis(ms)
    }
}

fn policy(caps: FocusPolicyCaps, clock: &Clock) -> ShellFocusPolicy {
    ShellFocusPolicy::new(caps, clock.at(0))
}

fn without_wake(effects: &[FocusEffect]) -> Vec<FocusEffect> {
    effects
        .iter()
        .copied()
        .filter(|e| !matches!(e, FocusEffect::WakeAt(_) | FocusEffect::CancelWake))
        .collect()
}

fn outside_press() -> FocusInput {
    FocusInput::PointerPressed(PointerPress {
        over_panel: Some(false),
        over_tray_menu: Some(false),
        over_context_menu: Some(false),
    })
}

fn open_passive(p: &mut ShellFocusPolicy, clock: &Clock, ms: u64) -> Vec<FocusEffect> {
    p.step(
        clock.at(ms),
        FocusInput::PanelOpened {
            mode: PanelFocusMode::PassiveOverlay,
            has_anchor: true,
            focused: false,
        },
    )
}

fn open_active_focused(p: &mut ShellFocusPolicy, clock: &Clock, ms: u64) {
    p.step(
        clock.at(ms),
        FocusInput::Foreground {
            own_process: true,
            anchor_in_front: false,
        },
    );
    p.step(
        clock.at(ms),
        FocusInput::PanelOpened {
            mode: PanelFocusMode::ActiveInput,
            has_anchor: true,
            focused: true,
        },
    );
}

#[test]
fn passive_outside_click_inside_opening_grace_is_ignored() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    let early = p.step(
        clock.at(PASSIVE_OVERLAY_OUTSIDE_CLICK_GRACE_MS - 1),
        outside_press(),
    );
    assert!(!without_wake(&early).contains(&FocusEffect::DismissPanel));
    let late = p.step(
        clock.at(PASSIVE_OVERLAY_OUTSIDE_CLICK_GRACE_MS),
        outside_press(),
    );
    assert_eq!(
        without_wake(&late),
        vec![
            FocusEffect::DismissTransientPopovers,
            FocusEffect::DismissPanel
        ]
    );
}

#[test]
fn passive_anchor_switch_dismisses_exactly_when_the_grace_ends() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    let switched = p.step(
        clock.at(50),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    let grace_end = clock.at(PASSIVE_OVERLAY_ANCHOR_SWITCH_GRACE_MS);
    assert_eq!(switched, vec![FocusEffect::WakeAt(grace_end)]);
    let fired = p.step(grace_end, FocusInput::Tick);
    assert_eq!(
        fired,
        vec![
            FocusEffect::DismissTransientPopovers,
            FocusEffect::DismissPanel
        ]
    );
    assert_eq!(p.pending_wake(), None);
}

#[test]
fn anchor_returning_before_the_grace_cancels_the_wake() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(
        clock.at(50),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    let back = p.step(
        clock.at(100),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: true,
        },
    );
    assert_eq!(back, vec![FocusEffect::CancelWake]);
    assert!(p.step(clock.at(5_000), FocusInput::Tick).is_empty());
}

#[test]
fn pinned_passive_panel_yields_instead_of_closing() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(
        clock.at(10),
        FocusInput::Exemptions(PanelExemptions {
            window_pinned: true,
            ..PanelExemptions::default()
        }),
    );
    let fx = p.step(clock.at(400), outside_press());
    assert!(fx.contains(&FocusEffect::YieldToBystander));
    assert!(!fx.contains(&FocusEffect::DismissPanel));
}

#[test]
fn blur_debounce_dismisses_an_activated_panel_after_focus_loss() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_active_focused(&mut p, &clock, 0);
    let lost = p.step(
        clock.at(300),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    let debounce_end = clock.at(300 + BLUR_DEBOUNCE_MS);
    assert_eq!(
        lost,
        vec![
            FocusEffect::DismissTransientPopovers,
            FocusEffect::WakeAt(debounce_end)
        ]
    );
    assert_eq!(
        p.step(debounce_end, FocusInput::Tick),
        vec![FocusEffect::DismissPanel]
    );
}

#[test]
fn focus_returning_inside_the_debounce_keeps_the_panel() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_active_focused(&mut p, &clock, 0);
    p.step(
        clock.at(300),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    let back = p.step(
        clock.at(350),
        FocusInput::Foreground {
            own_process: true,
            anchor_in_front: false,
        },
    );
    assert_eq!(back, vec![FocusEffect::CancelWake]);
}

#[test]
fn blur_debounce_starts_when_the_suppression_ends_even_without_a_tick_there() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_active_focused(&mut p, &clock, 0);
    p.step(clock.at(0), FocusInput::BlurSuppressedUntil(clock.at(100)));
    let lost = p.step(
        clock.at(10),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    // Popovers close as soon as the suppression ends; the debounce starts there too.
    assert_eq!(lost, vec![FocusEffect::WakeAt(clock.at(100))]);
    let due = clock.at(100 + BLUR_DEBOUNCE_MS);
    assert_eq!(
        p.step(clock.at(100), FocusInput::Tick),
        vec![
            FocusEffect::DismissTransientPopovers,
            FocusEffect::WakeAt(due)
        ]
    );
    // An unrelated input after the suppression ended must not restart the debounce.
    let unrelated = p.step(clock.at(150), FocusInput::PointerOverSurfaces(false));
    assert!(without_wake(&unrelated).is_empty());
    assert_eq!(p.pending_wake(), Some(due));
}

#[test]
fn a_late_tick_replays_missed_deadlines_at_their_own_instants() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_active_focused(&mut p, &clock, 0);
    p.step(clock.at(0), FocusInput::BlurSuppressedUntil(clock.at(100)));
    p.step(
        clock.at(10),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    let fx = p.step(clock.at(900), FocusInput::Tick);
    assert_eq!(
        without_wake(&fx),
        vec![
            FocusEffect::DismissTransientPopovers,
            FocusEffect::DismissPanel
        ]
    );
}

#[test]
fn activation_request_suppresses_the_blur_that_precedes_activation() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(
        clock.at(20),
        FocusInput::Mode {
            mode: PanelFocusMode::ActiveInput,
            has_anchor: true,
        },
    );
    let fx = p.step(clock.at(20), FocusInput::ActivationRequested);
    let until = clock.at(20 + ACTIVE_INPUT_PROMOTION_BLUR_SUPPRESS_MS);
    assert_eq!(fx, vec![FocusEffect::WakeAt(until)]);
    let focused = p.step(
        clock.at(60),
        FocusInput::Foreground {
            own_process: true,
            anchor_in_front: false,
        },
    );
    assert_eq!(focused, vec![FocusEffect::CancelWake]);
}

#[test]
fn hover_expanded_panel_collapses_after_the_leave_delay() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(clock.at(0), FocusInput::PointerOverSurfaces(true));
    p.step(
        clock.at(0),
        FocusInput::Stage(PanelStage {
            hover_expanded: true,
            hover_collapse_delay: millis(300),
            ..PanelStage::default()
        }),
    );
    let left = p.step(clock.at(100), FocusInput::PointerOverSurfaces(false));
    assert_eq!(left, vec![FocusEffect::WakeAt(clock.at(400))]);
    assert_eq!(
        p.step(clock.at(400), FocusInput::Tick),
        vec![FocusEffect::CollapseHoverExpanded]
    );
}

#[test]
fn re_entering_the_panel_cancels_the_hover_collapse() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(clock.at(0), FocusInput::PointerOverSurfaces(true));
    p.step(
        clock.at(0),
        FocusInput::Stage(PanelStage {
            hover_expanded: true,
            hover_collapse_delay: millis(300),
            ..PanelStage::default()
        }),
    );
    p.step(clock.at(100), FocusInput::PointerOverSurfaces(false));
    let back = p.step(clock.at(200), FocusInput::PointerOverSurfaces(true));
    assert_eq!(back, vec![FocusEffect::CancelWake]);
}

#[test]
fn a_due_hover_departure_fires_once_before_shell_feedback_and_rearms_after_reentry() {
    for tick_at in [400, 401] {
        let clock = Clock::new();
        let mut p = policy(STRICT_HOOKED, &clock);
        open_passive(&mut p, &clock, 10);
        p.step(
            clock.at(10),
            FocusInput::Stage(PanelStage {
                hover_expanded: true,
                hover_collapse_delay: millis(300),
                ..PanelStage::default()
            }),
        );
        p.step(clock.at(11), FocusInput::PointerOverSurfaces(true));
        let left = p.step(clock.at(100), FocusInput::PointerOverSurfaces(false));
        assert_eq!(left, vec![FocusEffect::WakeAt(clock.at(400))]);
        assert!(without_wake(&p.step(clock.at(399), FocusInput::Tick)).is_empty());

        let collapse = p.step(clock.at(tick_at), FocusInput::Tick);
        assert_eq!(
            without_wake(&collapse),
            vec![FocusEffect::CollapseHoverExpanded]
        );
        // Match the shell pump: dispatch the queued press before receiving stage or park feedback.
        assert!(without_wake(&p.step(clock.at(9), outside_press())).is_empty());
        assert!(without_wake(&p.step(clock.at(tick_at), FocusInput::Tick)).is_empty());
        assert_eq!(p.pending_wake(), None);

        p.step(clock.at(410), FocusInput::PointerOverSurfaces(true));
        let left_again = p.step(clock.at(420), FocusInput::PointerOverSurfaces(false));
        assert_eq!(left_again, vec![FocusEffect::WakeAt(clock.at(720))]);
        let collapse_again = p.step(clock.at(720), FocusInput::Tick);
        assert_eq!(
            without_wake(&collapse_again),
            vec![FocusEffect::CollapseHoverExpanded]
        );
        // Parking can be dequeued before fresh stage facts are sampled.
        assert!(without_wake(&p.step(clock.at(721), FocusInput::PanelParked)).is_empty());
        assert!(without_wake(&p.step(clock.at(9), outside_press())).is_empty());
    }
}

#[test]
fn a_reopened_hover_stage_can_collapse_after_feedback_without_pointer_movement() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 10);
    let hover = PanelStage {
        hover_expanded: true,
        hover_collapse_delay: millis(150),
        ..PanelStage::default()
    };
    p.step(clock.at(10), FocusInput::Stage(hover));
    p.step(clock.at(11), FocusInput::PointerOverSurfaces(true));
    p.step(clock.at(20), FocusInput::PointerOverSurfaces(false));
    assert_eq!(
        without_wake(&p.step(clock.at(170), FocusInput::Tick)),
        vec![FocusEffect::CollapseHoverExpanded],
    );

    let closing = FocusInput::Stage(PanelStage {
        closing_to_idle: true,
        ..hover
    });
    assert!(without_wake(&p.step(clock.at(171), closing)).is_empty());
    let reopened = p.step(clock.at(172), FocusInput::Stage(hover));
    assert_eq!(
        without_wake(&reopened),
        vec![FocusEffect::CollapseHoverExpanded]
    );
}

#[test]
fn an_open_context_menu_consumes_the_same_hover_deadline() {
    let clock = Clock::new();
    let mut p = policy(TOOLKIT_UNHOOKED, &clock);
    open_passive(&mut p, &clock, 10);
    p.step(
        clock.at(10),
        FocusInput::Stage(PanelStage {
            hover_expanded: true,
            hover_collapse_delay: millis(150),
            ..PanelStage::default()
        }),
    );
    p.step(clock.at(11), FocusInput::PointerOverSurfaces(true));
    p.step(
        clock.at(20),
        FocusInput::ContextMenuOpened {
            non_activating: true,
        },
    );
    p.step(clock.at(300), FocusInput::PointerOverSurfaces(false));
    let collapse = p.step(clock.at(450), FocusInput::Tick);
    assert_eq!(
        without_wake(&collapse),
        vec![
            FocusEffect::CollapseHoverExpanded,
            FocusEffect::CloseContextMenu
        ],
    );
    assert!(without_wake(&p.step(clock.at(9), outside_press())).is_empty());
    assert!(without_wake(&p.step(clock.at(451), FocusInput::Tick)).is_empty());
}

#[test]
fn a_delayed_press_from_the_current_presentation_is_still_delivered() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 10);
    let press_at = 10 + PASSIVE_OVERLAY_OUTSIDE_CLICK_GRACE_MS;
    assert!(without_wake(&p.step(clock.at(press_at + 1), FocusInput::Tick)).is_empty());
    let effects = p.step(clock.at(press_at), outside_press());
    assert!(effects.contains(&FocusEffect::DismissPanel));
}

#[test]
fn tray_menu_ignores_the_opening_click_and_closes_on_a_later_outside_press() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    p.step(
        clock.at(0),
        FocusInput::Foreground {
            own_process: true,
            anchor_in_front: true,
        },
    );
    p.step(
        clock.at(0),
        FocusInput::SurfaceActivation {
            surface: FocusSurface::TrayMenu,
            active: true,
        },
    );
    p.step(clock.at(0), FocusInput::TrayMenuOpened);
    assert!(p.step(clock.at(40), outside_press()).is_empty());
    assert_eq!(
        p.step(clock.at(TRAY_MENU_OUTSIDE_CLICK_GRACE_MS), outside_press()),
        vec![FocusEffect::CloseTrayMenu]
    );
    assert!(p.step(clock.at(200), outside_press()).is_empty());
}

#[test]
fn inactive_tray_menu_closes_when_the_focus_grace_ends() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    let opened = p.step(clock.at(0), FocusInput::TrayMenuOpened);
    let grace_end = clock.at(TRAY_MENU_FOCUS_BLUR_GRACE_MS);
    assert_eq!(opened, vec![FocusEffect::WakeAt(grace_end)]);
    assert_eq!(
        p.step(grace_end, FocusInput::Tick),
        vec![FocusEffect::CloseTrayMenu]
    );
}

#[test]
fn a_press_on_an_open_menu_never_reaches_the_panel() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(
        clock.at(500),
        FocusInput::SurfaceActivation {
            surface: FocusSurface::TrayMenu,
            active: true,
        },
    );
    p.step(
        clock.at(500),
        FocusInput::Foreground {
            own_process: true,
            anchor_in_front: true,
        },
    );
    p.step(clock.at(500), FocusInput::TrayMenuOpened);
    let fx = p.step(clock.at(700), outside_press());
    assert_eq!(without_wake(&fx), vec![FocusEffect::CloseTrayMenu]);
}

#[test]
fn non_activating_context_menu_closes_when_another_app_takes_the_foreground() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(
        clock.at(500),
        FocusInput::ContextMenuOpened {
            non_activating: true,
        },
    );
    let moved = p.step(
        clock.at(550),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    let grace_end = clock.at(500 + TRAY_MENU_FOCUS_BLUR_GRACE_MS);
    assert_eq!(moved, vec![FocusEffect::WakeAt(grace_end)]);
    assert_eq!(
        p.step(grace_end, FocusInput::Tick),
        vec![FocusEffect::CloseContextMenu]
    );
}

#[test]
fn context_menu_keeps_the_panel_open_while_it_lives() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(
        clock.at(500),
        FocusInput::ContextMenuOpened {
            non_activating: true,
        },
    );
    let fx = p.step(
        clock.at(600),
        FocusInput::PointerPressed(PointerPress {
            over_panel: Some(false),
            over_tray_menu: None,
            over_context_menu: Some(true),
        }),
    );
    assert!(without_wake(&fx).is_empty());
}

#[test]
fn a_press_from_before_the_summon_is_ignored() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 1_000);
    p.step(clock.at(1_300), FocusInput::Tick);
    let fx = p.step(clock.at(990), outside_press());
    assert!(without_wake(&fx).is_empty());
}

#[test]
fn hidden_panel_is_silent_and_keeps_no_timer() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(
        clock.at(50),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    assert!(p.pending_wake().is_some());
    assert_eq!(
        p.step(clock.at(60), FocusInput::PanelHidden),
        vec![FocusEffect::CancelWake]
    );
    assert!(p.step(clock.at(700), outside_press()).is_empty());
    assert_eq!(p.pending_wake(), None);
}

#[test]
fn exemptions_hold_the_panel_open() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(
        clock.at(10),
        FocusInput::Exemptions(PanelExemptions {
            modal_dialog: true,
            ..PanelExemptions::default()
        }),
    );
    let fx = p.step(clock.at(700), outside_press());
    assert!(!fx.contains(&FocusEffect::DismissPanel));
}

#[test]
fn a_panel_is_dismissed_at_most_once_per_presentation() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    assert!(
        p.step(clock.at(400), outside_press())
            .contains(&FocusEffect::DismissPanel)
    );
    assert!(p.step(clock.at(500), outside_press()).is_empty());
    open_passive(&mut p, &clock, 600);
    assert!(
        p.step(clock.at(900), outside_press())
            .contains(&FocusEffect::DismissPanel)
    );
}

#[test]
fn toolkit_activation_counts_as_focus_on_non_strict_platforms() {
    let clock = Clock::new();
    let mut p = policy(TOOLKIT_UNHOOKED, &clock);
    p.step(
        clock.at(0),
        FocusInput::PanelOpened {
            mode: PanelFocusMode::PassiveOverlay,
            has_anchor: false,
            focused: false,
        },
    );
    let gained = p.step(
        clock.at(30),
        FocusInput::SurfaceActivation {
            surface: FocusSurface::MainPanel,
            active: true,
        },
    );
    assert_eq!(gained, vec![FocusEffect::PanelFocused]);
    let lost = p.step(
        clock.at(400),
        FocusInput::SurfaceActivation {
            surface: FocusSurface::MainPanel,
            active: false,
        },
    );
    let debounce_end = clock.at(400 + BLUR_DEBOUNCE_MS);
    assert!(lost.contains(&FocusEffect::WakeAt(debounce_end)));
    assert_eq!(
        p.step(debounce_end, FocusInput::Tick),
        vec![FocusEffect::DismissPanel]
    );
}

#[test]
fn settings_in_a_passive_panel_asks_for_active_input() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    let fx = p.step(
        clock.at(10),
        FocusInput::Exemptions(PanelExemptions {
            on_settings: true,
            ..PanelExemptions::default()
        }),
    );
    assert_eq!(without_wake(&fx), vec![FocusEffect::PromoteToActiveInput]);
}

#[test]
fn an_unfocused_panel_that_never_got_focus_still_closes_on_an_outside_click() {
    // A full panel shown while another app kept the foreground (for example a screenshot
    // overlay holding the foreground lock) must not become impossible to dismiss.
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    p.step(
        clock.at(0),
        FocusInput::PanelOpened {
            mode: PanelFocusMode::ActiveInput,
            has_anchor: false,
            focused: false,
        },
    );
    let early = p.step(
        clock.at(FOREGROUND_LOCK_CLICK_GRACE_MS - 1),
        outside_press(),
    );
    assert!(!early.contains(&FocusEffect::DismissPanel));
    let late = p.step(clock.at(FOREGROUND_LOCK_CLICK_GRACE_MS), outside_press());
    assert!(late.contains(&FocusEffect::DismissPanel));
}

#[test]
fn a_hover_expanded_panel_closes_on_the_first_outside_click() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    p.step(
        clock.at(0),
        FocusInput::PanelOpened {
            mode: PanelFocusMode::ActiveInput,
            has_anchor: false,
            focused: false,
        },
    );
    p.step(
        clock.at(0),
        FocusInput::Stage(PanelStage {
            hover_expanded: true,
            hover_collapse_delay: millis(300),
            ..PanelStage::default()
        }),
    );
    let fx = p.step(clock.at(20), outside_press());
    assert!(fx.contains(&FocusEffect::DismissPanel));
}

#[test]
fn a_passive_panel_stays_open_while_its_anchor_stays_in_front() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    let opened = open_passive(&mut p, &clock, 0);
    assert!(without_wake(&opened).is_empty());
    assert_eq!(p.pending_wake(), None);
    let inside = p.step(
        clock.at(400),
        FocusInput::PointerPressed(PointerPress {
            over_panel: Some(true),
            over_tray_menu: None,
            over_context_menu: None,
        }),
    );
    assert!(
        inside.is_empty(),
        "a press inside the panel changes nothing"
    );
    assert!(p.step(clock.at(10_000), FocusInput::Tick).is_empty());
}

#[test]
fn transient_exemptions_keep_a_passive_panel_after_its_anchor_left() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(
        clock.at(10),
        FocusInput::Exemptions(PanelExemptions {
            transient_hold: true,
            ..PanelExemptions::default()
        }),
    );
    p.step(
        clock.at(50),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    let fx = p.step(clock.at(1_000), FocusInput::Tick);
    assert!(!fx.contains(&FocusEffect::DismissPanel));
    assert!(!fx.contains(&FocusEffect::YieldToBystander));
}

#[test]
fn a_pinned_passive_panel_yields_when_another_window_comes_to_front() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(
        clock.at(10),
        FocusInput::Exemptions(PanelExemptions {
            window_pinned: true,
            ..PanelExemptions::default()
        }),
    );
    let switched = p.step(
        clock.at(500),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    assert!(switched.contains(&FocusEffect::YieldToBystander));
    assert!(!switched.contains(&FocusEffect::DismissPanel));
}

#[test]
fn popovers_inside_a_passive_panel_survive_until_outside_activity() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(
        clock.at(10),
        FocusInput::Exemptions(PanelExemptions {
            window_pinned: true,
            ..PanelExemptions::default()
        }),
    );
    let steady = p.step(clock.at(2_000), FocusInput::Tick);
    assert!(!steady.contains(&FocusEffect::DismissTransientPopovers));
    let clicked = p.step(clock.at(2_100), outside_press());
    assert!(clicked.contains(&FocusEffect::DismissTransientPopovers));
}

#[test]
fn a_non_activating_context_menu_stays_open_while_the_anchor_popup_holds_focus() {
    // A browser extension popup keeps the foreground; the menu over it must not close until
    // the user clicks elsewhere or the popup goes away.
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    p.step(
        clock.at(500),
        FocusInput::ContextMenuOpened {
            non_activating: true,
        },
    );
    assert!(without_wake(&p.step(clock.at(1_300), FocusInput::Tick)).is_empty());
    assert_eq!(
        without_wake(&p.step(clock.at(1_300), outside_press())),
        vec![FocusEffect::CloseContextMenu]
    );
    p.step(clock.at(1_310), FocusInput::ContextMenuClosed);

    p.step(
        clock.at(2_000),
        FocusInput::ContextMenuOpened {
            non_activating: true,
        },
    );
    let gone = p.step(
        clock.at(2_100),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    let grace_end = clock.at(2_000 + TRAY_MENU_FOCUS_BLUR_GRACE_MS);
    assert!(gone.contains(&FocusEffect::WakeAt(grace_end)));
    assert!(
        p.step(grace_end, FocusInput::Tick)
            .contains(&FocusEffect::CloseContextMenu)
    );
}

#[test]
fn a_context_menu_never_closes_on_its_own_while_clipboardx_holds_the_foreground() {
    for non_activating in [false, true] {
        let clock = Clock::new();
        let mut p = policy(STRICT_HOOKED, &clock);
        p.step(
            clock.at(0),
            FocusInput::Foreground {
                own_process: true,
                anchor_in_front: false,
            },
        );
        p.step(
            clock.at(0),
            FocusInput::SurfaceActivation {
                surface: FocusSurface::MainPanel,
                active: true,
            },
        );
        p.step(
            clock.at(0),
            FocusInput::ContextMenuOpened { non_activating },
        );
        assert!(
            without_wake(&p.step(clock.at(30), outside_press())).is_empty(),
            "the opening click never closes the menu"
        );
        assert!(
            without_wake(&p.step(clock.at(5_000), FocusInput::Tick)).is_empty(),
            "non_activating={non_activating}"
        );
    }
}

#[test]
fn an_activating_context_menu_closes_once_clipboardx_loses_the_foreground() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    p.step(
        clock.at(0),
        FocusInput::Foreground {
            own_process: true,
            anchor_in_front: false,
        },
    );
    p.step(
        clock.at(0),
        FocusInput::SurfaceActivation {
            surface: FocusSurface::ContextMenu,
            active: true,
        },
    );
    p.step(
        clock.at(0),
        FocusInput::ContextMenuOpened {
            non_activating: false,
        },
    );
    let lost = p.step(
        clock.at(100),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    let grace_end = clock.at(TRAY_MENU_FOCUS_BLUR_GRACE_MS);
    assert_eq!(lost, vec![FocusEffect::WakeAt(grace_end)]);
    assert_eq!(
        p.step(grace_end, FocusInput::Tick),
        vec![FocusEffect::CloseContextMenu]
    );
}

#[test]
fn a_panel_parking_as_the_capsule_is_not_dismissed_again_while_its_geometry_settles() {
    let clock = Clock::new();
    let mut p = policy(STRICT_HOOKED, &clock);
    open_passive(&mut p, &clock, 0);
    let fx = p.step(
        clock.at(500),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    assert!(fx.contains(&FocusEffect::DismissPanel));
    p.step_batch(
        clock.at(500),
        &[
            FocusInput::PanelParked,
            FocusInput::Stage(PanelStage {
                closing_to_idle: true,
                ..PanelStage::default()
            }),
        ],
    );
    let settling = p.step(
        clock.at(700),
        FocusInput::Stage(PanelStage {
            transition_pending: true,
            ..PanelStage::default()
        }),
    );
    assert!(
        !settling.contains(&FocusEffect::DismissPanel),
        "dismissing again would restart the collapse"
    );
    assert!(
        without_wake(&p.step(
            clock.at(750),
            FocusInput::Stage(PanelStage {
                in_capsule: true,
                ..PanelStage::default()
            }),
        ))
        .is_empty()
    );
    // Expanding from the capsule makes it a live panel again.
    p.step_batch(
        clock.at(2_000),
        &[
            FocusInput::Stage(PanelStage::default()),
            FocusInput::Foreground {
                own_process: false,
                anchor_in_front: true,
            },
            FocusInput::PanelExpanded,
        ],
    );
    assert!(
        p.step(clock.at(2_100), outside_press())
            .contains(&FocusEffect::DismissPanel)
    );
}

#[test]
fn counterexample_shorter_blur_suppression_never_shortens_active_window() {
    let clock = Clock::new();
    let mut p = ShellFocusPolicy::new(STRICT_HOOKED, clock.at(0));
    p.step_batch(
        clock.at(100),
        &[
            FocusInput::PanelOpened {
                mode: PanelFocusMode::ActiveInput,
                has_anchor: true,
                focused: true,
            },
            FocusInput::BlurSuppressedUntil(clock.at(500)),
            FocusInput::BlurSuppressedUntil(clock.at(200)),
        ],
    );
    let _ = p.step(
        clock.at(250),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: true,
        },
    );
    // At t=400 (past 200+120ms debounce, still before 500ms suppression end), panel must remain open.
    assert!(
        !p.step(clock.at(400), FocusInput::Tick)
            .contains(&FocusEffect::DismissPanel),
        "shorter suppression window must not overwrite a longer active suppression window"
    );
}

#[test]
fn delayed_first_activation_does_not_replay_a_fictitious_blur() {
    let clock = Clock::new();
    let mut p = policy(TOOLKIT_UNHOOKED, &clock);
    let caps = cbx_domain::PlatformCapabilities::linux_wayland(
        false,
        cbx_domain::ClipboardWatchMode::Unavailable,
    );
    p.step(
        clock.at(0),
        FocusInput::PanelOpened {
            mode: PanelFocusMode::ActiveInput,
            has_anchor: false,
            focused: crate::PanelPolicy::from_capabilities(&caps).focus_on_open(
                PanelFocusMode::ActiveInput,
                false,
                || false,
            ),
        },
    );
    let received = p.step(
        clock.at(190),
        FocusInput::SurfaceActivation {
            surface: FocusSurface::MainPanel,
            active: true,
        },
    );
    assert_eq!(without_wake(&received), vec![FocusEffect::PanelFocused]);
    let lost = p.step(
        clock.at(300),
        FocusInput::SurfaceActivation {
            surface: FocusSurface::MainPanel,
            active: false,
        },
    );
    let deadline = clock.at(300 + BLUR_DEBOUNCE_MS);
    assert!(lost.contains(&FocusEffect::WakeAt(deadline)));
    assert_eq!(
        p.step(deadline, FocusInput::Tick),
        vec![FocusEffect::DismissPanel]
    );
}
