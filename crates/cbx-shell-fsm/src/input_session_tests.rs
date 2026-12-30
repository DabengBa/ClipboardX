use cbx_domain::{
    ClipboardWatchMode, ForegroundWindowToken, PassivePanelKeyEvent, PlatformCapabilities,
    ShortcutAction,
};

use super::*;

const POLICY: SessionPolicy = SessionPolicy {
    passive_capture: true,
    foreground_window_capture: true,
};
const ANCHOR: ForegroundWindowToken = ForegroundWindowToken(0x42);

#[test]
fn explicit_panel_summons_activate_when_the_platform_cannot_receive_passive_input() {
    let scenarios = [
        (PlatformCapabilities::linux_x11(), SummonKind::Active),
        (
            PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::Unavailable),
            SummonKind::Active,
        ),
        (PlatformCapabilities::windows_desktop(), SummonKind::Passive),
        (PlatformCapabilities::macos_cocoa(true), SummonKind::Passive),
    ];
    for (caps, expected) in scenarios {
        let kind = crate::PanelPolicy::from_capabilities(&caps).summon(false, false);
        assert_eq!(kind, expected);
        assert_eq!(
            crate::PanelPolicy::from_capabilities(&caps).summon(true, false),
            SummonKind::Active
        );

        assert_eq!(
            crate::PanelPolicy::from_capabilities(&caps).summon(true, true),
            SummonKind::Active
        );
        let mut session = InputSession::new(SessionPolicy {
            passive_capture: caps.supports_passive_overlay_key_hook(),
            foreground_window_capture: caps.foreground_window_capture,
        });
        let effects = session.step(InputEvent::Summon {
            kind,
            anchor: Some(ANCHOR),
        });
        assert!(effects.contains(&InputEffect::Show {
            session: session.current_session(),
            activate: expected == SummonKind::Active,
        }));
        assert_eq!(
            session.is_capture_armed(),
            caps.supports_passive_overlay_key_hook()
        );
        if expected == SummonKind::Active {
            assert_eq!(session.panel_focus_mode(), PanelFocusMode::ActiveInput);
            let _ = session.step(InputEvent::Shown {
                session: session.current_session(),
            });
            let _ = focus(&mut session);
            assert!(matches!(session.phase(), InputPhase::Editing { .. }));
        }

        let kind = crate::PanelPolicy::from_capabilities(&caps).summon(false, true);
        assert_eq!(kind, SummonKind::Hover);
        let effects = session.step(InputEvent::Summon {
            kind,
            anchor: Some(ANCHOR),
        });
        assert!(effects.contains(&InputEffect::Show {
            session: session.current_session(),
            activate: false,
        }));
        assert!(effects.contains(&InputEffect::ClickActivation { activates: false }));
    }
}

fn shown_passive() -> InputSession {
    let mut s = InputSession::new(POLICY);
    let _ = s.step(InputEvent::Summon {
        kind: SummonKind::Passive,
        anchor: Some(ANCHOR),
    });
    let session = s.current_session();
    let _ = s.step(InputEvent::Shown { session });
    assert_eq!(s.phase(), InputPhase::Passive { session });
    s
}

fn key(s: &mut InputSession, key: PassivePanelKeyEvent) -> Vec<InputEffect> {
    let session = s.current_session();
    s.step(InputEvent::PassiveKey { session, key })
}

fn focus(s: &mut InputSession) -> Vec<InputEffect> {
    let session = s.current_session();
    s.step(InputEvent::OwnFocus {
        session,
        gained: true,
    })
}

#[test]
fn counterexample_literal_typing_keeps_the_panel_passive() {
    let mut s = shown_passive();
    let session = s.current_session();
    let fx = key(&mut s, PassivePanelKeyEvent::TypeToSearch('a'));
    assert!(matches!(
        fx.as_slice(),
        [InputEffect::RouteToPanel { stroke, .. }]
            if stroke.key == PassivePanelKeyEvent::TypeToSearch('a')
    ));
    assert!(
        !fx.contains(&InputEffect::RequestActivation { session }),
        "literal text must not activate: the external app (an extension popup) stays in front"
    );
    assert_eq!(s.phase(), InputPhase::Passive { session });
    assert!(s.is_capture_armed());
}

#[test]
fn counterexample_handoff_keeps_capture_until_every_held_key_arrived() {
    // Focus first, then the platform reports the held keys delivered.
    let mut s = shown_passive();
    let session = s.current_session();
    let fx = key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
    assert_eq!(
        fx,
        vec![
            InputEffect::FocusSearch { session },
            InputEffect::ClickActivation { activates: true },
            InputEffect::RequestActivation { session },
        ]
    );
    let on_focus = focus(&mut s);
    assert!(
        !on_focus.contains(&InputEffect::DisarmPassiveCapture),
        "disarming before the held keys arrived would drop what the user typed meanwhile"
    );
    assert_eq!(s.phase(), InputPhase::Activating { session });
    assert!(s.is_capture_armed());
    let settled = key(&mut s, PassivePanelKeyEvent::TextInputSettled);
    assert_eq!(settled, vec![InputEffect::DisarmPassiveCapture]);
    assert_eq!(s.phase(), InputPhase::Editing { session });

    // The held keys arrive before the focus report: editing starts with the focus report.
    let mut s = shown_passive();
    let session = s.current_session();
    let _ = key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
    assert!(key(&mut s, PassivePanelKeyEvent::TextInputSettled).is_empty());
    assert_eq!(s.phase(), InputPhase::Activating { session });
    assert_eq!(focus(&mut s), vec![InputEffect::DisarmPassiveCapture]);
    assert_eq!(s.phase(), InputPhase::Editing { session });
}

#[test]
fn counterexample_refused_handoff_returns_to_passive_and_keeps_released_text() {
    let mut s = shown_passive();
    let session = s.current_session();
    let _ = key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
    // Keys routed before the hand-off started still reach the panel while activating.
    assert!(matches!(
        key(
            &mut s,
            PassivePanelKeyEvent::Action(ShortcutAction::SelectNext)
        )
        .as_slice(),
        [InputEffect::RouteToPanel { .. }]
    ));
    let fx = s.step(InputEvent::ActivationFailed { session });
    assert!(fx.contains(&InputEffect::ClickActivation { activates: false }));
    assert!(
        s.is_capture_armed(),
        "capture never dropped during the hand-off"
    );
    assert_eq!(s.phase(), InputPhase::Passive { session });
    // The platform gives the held keys back as literal text.
    assert!(matches!(
        key(&mut s, PassivePanelKeyEvent::TypeToSearch('n')).as_slice(),
        [InputEffect::RouteToPanel { .. }]
    ));
    // A late settle from the abandoned hand-off changes nothing.
    assert!(key(&mut s, PassivePanelKeyEvent::TextInputSettled).is_empty());
    assert_eq!(s.phase(), InputPhase::Passive { session });
}

#[test]
fn promote_without_handoff_enters_editing_on_focus() {
    let mut s = shown_passive();
    let session = s.current_session();
    let _ = s.step(InputEvent::Promote);
    assert_eq!(focus(&mut s), vec![InputEffect::DisarmPassiveCapture]);
    assert_eq!(s.phase(), InputPhase::Editing { session });
}

#[test]
fn counterexample_hide_hands_input_back_before_the_window_hides() {
    let mut passive = shown_passive();
    let session = passive.current_session();
    assert_eq!(
        passive.step(InputEvent::Hide),
        vec![
            InputEffect::DisarmPassiveCapture,
            InputEffect::Hide { session }
        ]
    );
    assert!(!passive.is_capture_armed());

    let mut editing = shown_passive();
    let _ = editing.step(InputEvent::Promote);
    let session = editing.current_session();
    let _ = editing.step(InputEvent::OwnFocus {
        session,
        gained: true,
    });
    assert_eq!(
        editing.step(InputEvent::Hide),
        vec![
            InputEffect::ReleaseFocus {
                session,
                target: None
            },
            InputEffect::Hide { session }
        ]
    );
    assert_eq!(editing.phase(), InputPhase::Dormant);
}

#[test]
fn counterexample_resummon_while_hiding_supersedes_the_pending_hide() {
    let mut s = shown_passive();
    let old = s.current_session();
    let _ = s.step(InputEvent::Hide);
    let fx = s.step(InputEvent::Summon {
        kind: SummonKind::Passive,
        anchor: Some(ANCHOR),
    });
    let new = s.current_session();
    assert_ne!(old, new);
    assert!(
        !s.admits(old),
        "the old hide must not run after a re-summon"
    );
    assert!(fx.contains(&InputEffect::Show {
        session: new,
        activate: false
    }));
    assert!(s.is_capture_armed());
}

#[test]
fn interrupted_handoff_cannot_mutate_the_resummoned_session() {
    for settled_first in [false, true] {
        let mut s = shown_passive();
        let old = s.current_session();
        let _ = key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
        let _ = focus(&mut s);
        let _ = s.step(InputEvent::OwnFocus {
            session: old,
            gained: false,
        });
        assert_eq!(s.phase(), InputPhase::Bystander { session: old });
        let _ = s.step(InputEvent::Hide);
        let _ = s.step(InputEvent::Summon {
            kind: SummonKind::Passive,
            anchor: Some(ANCHOR),
        });
        let new = s.current_session();
        assert_ne!(new, old);
        let _ = s.step(InputEvent::Shown { session: new });
        let _ = key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
        let stale = [
            InputEvent::ForegroundRestored {
                session: old,
                confirmed: true,
            },
            InputEvent::ImeEnded { session: old },
            InputEvent::PassiveKey {
                session: old,
                key: PassivePanelKeyEvent::TextInputSettled,
            },
            InputEvent::OwnFocus {
                session: old,
                gained: true,
            },
            InputEvent::ActivationFailed { session: old },
            InputEvent::ShowFailed { session: old },
            InputEvent::ImeStarted { session: old },
            InputEvent::Shown { session: old },
        ];
        let settled = InputEvent::PassiveKey {
            session: new,
            key: PassivePanelKeyEvent::TextInputSettled,
        };
        let gained = InputEvent::OwnFocus {
            session: new,
            gained: true,
        };
        let (first, last) = if settled_first {
            (settled, gained)
        } else {
            (gained, settled)
        };
        assert!(s.step(first).is_empty());
        for event in stale {
            assert!(s.step(event).is_empty(), "{event:?}");
            assert_eq!(s.phase(), InputPhase::Activating { session: new });
            assert!(s.is_capture_armed());
        }
        assert_eq!(s.step(last), vec![InputEffect::DisarmPassiveCapture]);
        assert_eq!(s.phase(), InputPhase::Editing { session: new });
        assert!(s.step(settled).is_empty());
        assert!(!s.is_capture_armed());
    }
}

#[test]
fn counterexample_keys_captured_before_the_window_shows_are_not_lost() {
    let mut s = InputSession::new(POLICY);
    let _ = s.step(InputEvent::Summon {
        kind: SummonKind::Passive,
        anchor: Some(ANCHOR),
    });
    let session = s.current_session();
    let _ = key(
        &mut s,
        PassivePanelKeyEvent::Action(ShortcutAction::SelectNext),
    );
    let fx = s.step(InputEvent::Shown { session });
    assert!(matches!(
        fx.as_slice(),
        [InputEffect::RouteToPanel { stroke, .. }]
            if stroke.key == PassivePanelKeyEvent::Action(ShortcutAction::SelectNext)
    ));
}

#[test]
fn ordinary_paste_keeps_async_target_verification_without_a_ui_thread_focus_probe() {
    let mut state = shown_passive();
    let session = state.current_session();
    assert_eq!(
        state.step(InputEvent::Paste {
            kind: PasteKind::Regular,
            keep_visible: false,
        }),
        vec![
            InputEffect::DisarmPassiveCapture,
            InputEffect::ReleaseFocus {
                session,
                target: None,
            },
            InputEffect::Hide { session },
        ],
    );
    assert_eq!(
        state.step(InputEvent::ForegroundRestored {
            session,
            confirmed: false,
        }),
        vec![InputEffect::RequestPaste {
            session,
            target: Some(ANCHOR),
            kind: PasteKind::Regular,
        }],
    );

    let mut sensitive = shown_passive();
    let session = sensitive.current_session();
    let effects = sensitive.step(InputEvent::Paste {
        kind: PasteKind::Sensitive,
        keep_visible: false,
    });
    assert!(effects.contains(&InputEffect::ReleaseFocus {
        session,
        target: Some(ANCHOR),
    }));
    assert_eq!(
        sensitive.step(InputEvent::ForegroundRestored {
            session,
            confirmed: false,
        }),
        vec![InputEffect::AbortPaste {
            session,
            kind: PasteKind::Sensitive,
        }],
    );
}

#[test]
fn counterexample_sensitive_paste_never_lands_on_an_unconfirmed_target() {
    let mut no_anchor = InputSession::new(POLICY);
    let _ = no_anchor.step(InputEvent::Summon {
        kind: SummonKind::Passive,
        anchor: None,
    });
    let session = no_anchor.current_session();
    let _ = no_anchor.step(InputEvent::Shown { session });
    assert_eq!(
        no_anchor.step(InputEvent::Paste {
            kind: PasteKind::Sensitive,
            keep_visible: false
        }),
        vec![InputEffect::AbortPaste {
            session,
            kind: PasteKind::Sensitive
        }]
    );

    let mut s = shown_passive();
    let session = s.current_session();
    let _ = s.step(InputEvent::Paste {
        kind: PasteKind::Sensitive,
        keep_visible: false,
    });
    assert_eq!(
        s.step(InputEvent::ForegroundRestored {
            session,
            confirmed: false
        }),
        vec![InputEffect::AbortPaste {
            session,
            kind: PasteKind::Sensitive
        }]
    );
}

#[test]
fn composition_blocks_keys_paste_and_summon() {
    let mut s = shown_passive();
    let _ = s.step(InputEvent::Promote);
    let session = s.current_session();
    let _ = s.step(InputEvent::OwnFocus {
        session,
        gained: true,
    });
    let _ = s.step(InputEvent::ImeStarted { session });
    assert_eq!(s.phase(), InputPhase::Composing { session });
    assert!(key(&mut s, PassivePanelKeyEvent::TypeToSearch('n')).is_empty());
    assert!(
        s.step(InputEvent::Paste {
            kind: PasteKind::Regular,
            keep_visible: false
        })
        .is_empty()
    );
    assert!(
        s.step(InputEvent::Summon {
            kind: SummonKind::Passive,
            anchor: None
        })
        .is_empty()
    );
    let _ = s.step(InputEvent::ImeEnded { session });
    assert_eq!(s.phase(), InputPhase::Editing { session });
}

#[test]
fn pinned_paste_keeps_the_panel_as_a_bystander() {
    let mut s = shown_passive();
    let session = s.current_session();
    let fx = s.step(InputEvent::Paste {
        kind: PasteKind::Regular,
        keep_visible: true,
    });
    assert!(!fx.contains(&InputEffect::Hide { session }));
    let done = s.step(InputEvent::ForegroundRestored {
        session,
        confirmed: true,
    });
    assert!(done.contains(&InputEffect::RequestPaste {
        session,
        target: Some(ANCHOR),
        kind: PasteKind::Regular
    }));
    assert_eq!(s.phase(), InputPhase::Bystander { session });
    assert!(s.is_visible());
}

#[test]
fn platforms_without_passive_capture_show_passively_without_arming() {
    let mut s = InputSession::new(SessionPolicy {
        passive_capture: false,
        foreground_window_capture: true,
    });
    let fx = s.step(InputEvent::Summon {
        kind: SummonKind::Passive,
        anchor: Some(ANCHOR),
    });
    let session = s.current_session();
    assert!(!fx.contains(&InputEffect::ArmPassiveCapture { session }));
    assert!(fx.contains(&InputEffect::Show {
        session,
        activate: false
    }));
    let _ = s.step(InputEvent::Shown { session });
    assert_eq!(s.phase(), InputPhase::Passive { session });
    // The window may hold OS focus here; that does not change the summon kind.
    let _ = s.step(InputEvent::OwnFocus {
        session,
        gained: true,
    });
    assert_eq!(s.phase(), InputPhase::Passive { session });
    let _ = s.step(InputEvent::Promote);
    assert_eq!(s.phase(), InputPhase::Activating { session });
}

#[test]
fn focus_mode_follows_the_phase() {
    use crate::policy::PanelFocusMode;

    let mut s = shown_passive();
    assert_eq!(s.panel_focus_mode(), PanelFocusMode::PassiveOverlay);
    let _ = s.step(InputEvent::Promote);
    assert_eq!(s.panel_focus_mode(), PanelFocusMode::ActiveInput);
    let _ = s.step(InputEvent::Yield);
    assert_eq!(s.panel_focus_mode(), PanelFocusMode::PinnedBystander);
    let _ = s.step(InputEvent::Hide);
    assert_eq!(s.panel_focus_mode(), PanelFocusMode::PassiveOverlay);
    let _ = s.step(InputEvent::Summon {
        kind: SummonKind::Active,
        anchor: None,
    });
    assert_eq!(s.panel_focus_mode(), PanelFocusMode::ActiveInput);
}

#[test]
fn counterexample_wayland_tokenless_regular_paste_succeeds_while_sensitive_aborts() {
    let mut s = InputSession::new(SessionPolicy {
        passive_capture: false,
        foreground_window_capture: false,
    });
    let _ = s.step(InputEvent::Summon {
        kind: SummonKind::Active,
        anchor: None,
    });
    let session = s.current_session();
    let _ = s.step(InputEvent::Shown { session });
    let _ = s.step(InputEvent::OwnFocus {
        session,
        gained: true,
    });
    let _ = s.step(InputEvent::Paste {
        kind: PasteKind::Regular,
        keep_visible: false,
    });
    let done = s.step(InputEvent::ForegroundRestored {
        session,
        confirmed: false,
    });
    assert!(
        done.contains(&InputEffect::RequestPaste {
            session,
            target: None,
            kind: PasteKind::Regular
        }),
        "tokenless platforms must allow regular auto-paste"
    );

    // Sensitive credential paste stays fail-closed without an anchor token.
    let _ = s.step(InputEvent::Summon {
        kind: SummonKind::Active,
        anchor: None,
    });
    let session2 = s.current_session();
    let _ = s.step(InputEvent::Shown { session: session2 });
    let _ = s.step(InputEvent::OwnFocus {
        session: session2,
        gained: true,
    });
    let sens = s.step(InputEvent::Paste {
        kind: PasteKind::Sensitive,
        keep_visible: false,
    });
    assert!(sens.contains(&InputEffect::AbortPaste {
        session: session2,
        kind: PasteKind::Sensitive
    }));
}

#[test]
fn counterexample_ime_started_before_text_input_settled_enters_composing() {
    let mut s = shown_passive();
    let session = s.current_session();
    let _ = key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
    let _ = focus(&mut s);
    let _ = s.step(InputEvent::ImeStarted { session });
    let _ = key(&mut s, PassivePanelKeyEvent::TextInputSettled);
    assert_eq!(
        s.phase(),
        InputPhase::Composing { session },
        "IME composition started during hand-off drain must carry into Composing once settled"
    );
}

#[test]
fn counterexample_stale_ime_events_are_ignored_across_sessions() {
    let mut s = shown_passive();
    let session_a = s.current_session();
    let _ = s.step(InputEvent::Hide);
    let _ = s.step(InputEvent::Summon {
        kind: SummonKind::Active,
        anchor: Some(ForegroundWindowToken(99)),
    });
    let session_b = s.current_session();
    let _ = s.step(InputEvent::Shown { session: session_b });
    let _ = s.step(InputEvent::OwnFocus {
        session: session_b,
        gained: true,
    });
    assert_eq!(s.phase(), InputPhase::Editing { session: session_b });
    assert!(
        s.step(InputEvent::ImeStarted { session: session_a })
            .is_empty()
    );
    assert_eq!(s.phase(), InputPhase::Editing { session: session_b });
    let _ = s.step(InputEvent::ImeStarted { session: session_b });
    assert_eq!(s.phase(), InputPhase::Composing { session: session_b });
    assert!(
        s.step(InputEvent::ImeEnded { session: session_a })
            .is_empty()
    );
    assert_eq!(s.phase(), InputPhase::Composing { session: session_b });
}

#[test]
fn composition_during_focus_transfer_blocks_panel_commands_until_settled() {
    for event in [
        InputEvent::Paste {
            kind: PasteKind::Regular,
            keep_visible: false,
        },
        InputEvent::Paste {
            kind: PasteKind::Sensitive,
            keep_visible: true,
        },
        InputEvent::Summon {
            kind: SummonKind::Passive,
            anchor: None,
        },
    ] {
        let mut s = shown_passive();
        let session = s.current_session();
        let _ = key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
        let _ = focus(&mut s);
        let _ = s.step(InputEvent::ImeStarted { session });
        assert!(s.step(event).is_empty());
        assert!(key(&mut s, PassivePanelKeyEvent::TypeToSearch('n')).is_empty());
        let _ = key(&mut s, PassivePanelKeyEvent::TextInputSettled);
        assert_eq!(s.phase(), InputPhase::Composing { session });
        let _ = s.step(InputEvent::ImeEnded { session });
        assert_eq!(s.phase(), InputPhase::Editing { session });
    }
}

#[test]
fn failed_activation_does_not_leak_composition_into_the_next_focus_attempt() {
    let mut s = shown_passive();
    let session = s.current_session();
    let _ = s.step(InputEvent::Promote);
    let _ = s.step(InputEvent::ImeStarted { session });
    let _ = s.step(InputEvent::ActivationFailed { session });
    assert_eq!(s.phase(), InputPhase::Passive { session });
    let _ = s.step(InputEvent::Promote);
    let _ = focus(&mut s);
    assert_eq!(s.phase(), InputPhase::Editing { session });
}

#[test]
fn loss_at_activation_settlement_releases_capture_during_ime_transfer() {
    for ime_before_focus in [true, false] {
        let mut s = shown_passive();
        let session = s.current_session();
        let _ = key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
        if ime_before_focus {
            let _ = s.step(InputEvent::ImeStarted { session });
        }
        let _ = focus(&mut s);
        if !ime_before_focus {
            let _ = s.step(InputEvent::ImeStarted { session });
        }
        let effects = s.step(InputEvent::ActivationFailed { session });
        assert!(effects.contains(&InputEffect::DisarmPassiveCapture));
        assert_eq!(s.phase(), InputPhase::Bystander { session });
        assert!(
            key(
                &mut s,
                PassivePanelKeyEvent::Action(ShortcutAction::SelectNext)
            )
            .is_empty()
        );
        assert!(key(&mut s, PassivePanelKeyEvent::TextInputSettled).is_empty());
        let _ = focus(&mut s);
        assert_eq!(s.phase(), InputPhase::Editing { session });
    }
}

#[test]
fn only_an_unconfirmed_live_handoff_can_delay_activation_failure() {
    let mut s = shown_passive();
    let session = s.current_session();
    let _ = s.step(InputEvent::Promote);
    assert!(!s.awaiting_editor_focus());
    let _ = key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
    assert!(s.awaiting_editor_focus());
    let _ = focus(&mut s);
    assert!(!s.awaiting_editor_focus());
    let _ = key(&mut s, PassivePanelKeyEvent::TextInputSettled);
    assert_eq!(s.phase(), InputPhase::Editing { session });
    for terminal in [InputEvent::Hide, InputEvent::ActivationFailed { session }] {
        let mut s = shown_passive();
        let _ = key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
        assert!(s.awaiting_editor_focus());
        let _ = s.step(terminal);
        assert!(!s.awaiting_editor_focus());
    }
    let mut s = shown_passive();
    let _ = key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
    let _ = key(&mut s, PassivePanelKeyEvent::TextInputSettled);
    assert!(!s.awaiting_editor_focus());
    let _ = s.step(InputEvent::ActivationFailed { session });
    assert_eq!(s.phase(), InputPhase::Passive { session });
}

#[test]
fn focus_before_presentation_preserves_buffered_keys_and_waits_for_handoff() {
    for kind in [SummonKind::Passive, SummonKind::Hover] {
        let mut s = InputSession::new(POLICY);
        s.step(InputEvent::Summon {
            kind,
            anchor: Some(ANCHOR),
        });
        let session = s.current_session();
        let literal = PassivePanelKeyEvent::TypeToSearch('q');
        assert!(key(&mut s, literal).is_empty());
        assert!(key(&mut s, PassivePanelKeyEvent::TextInputHandoff).is_empty());
        assert!(focus(&mut s).is_empty());
        assert!(s.is_capture_armed());
        let effects = s.step(InputEvent::Shown { session });
        let received: Vec<_> = effects
            .iter()
            .filter_map(|effect| match effect {
                InputEffect::RouteToPanel { stroke, .. } => Some(stroke.key),
                _ => None,
            })
            .collect();
        assert_eq!(received, [literal]);
        assert!(effects.contains(&InputEffect::FocusSearch { session }));
        assert!(s.is_capture_armed());
        assert!(s.step(InputEvent::Shown { session }).is_empty());
        assert_eq!(
            key(&mut s, PassivePanelKeyEvent::TextInputSettled),
            [InputEffect::DisarmPassiveCapture]
        );
        assert_eq!(s.phase(), InputPhase::Editing { session });
    }
}

#[test]
fn early_focus_loss_or_show_failure_never_confirms_a_later_summon() {
    let mut s = InputSession::new(POLICY);
    let summon = InputEvent::Summon {
        kind: SummonKind::Passive,
        anchor: Some(ANCHOR),
    };
    for failed in [true, false] {
        s.step(summon);
        let session = s.current_session();
        focus(&mut s);
        if failed {
            let fx = s.step(InputEvent::ShowFailed { session });
            assert_eq!(
                fx,
                [
                    InputEffect::DisarmPassiveCapture,
                    InputEffect::ReleaseFocus {
                        session,
                        target: None
                    }
                ]
            );
            assert_eq!(s.phase(), InputPhase::Dormant);
        } else {
            s.step(InputEvent::OwnFocus {
                session,
                gained: false,
            });
            s.step(InputEvent::Shown { session });
            assert_eq!(s.phase(), InputPhase::Passive { session });
            assert!(s.is_capture_armed());
        }
    }
}

#[test]
fn composition_admission_covers_pre_show_replay_and_passive_commands() {
    for early in [true, false] {
        let mut s = InputSession::new(POLICY);
        s.step(InputEvent::Summon {
            kind: SummonKind::Passive,
            anchor: Some(ANCHOR),
        });
        let session = s.current_session();
        if early {
            key(
                &mut s,
                PassivePanelKeyEvent::Action(ShortcutAction::SelectNext),
            );
            key(&mut s, PassivePanelKeyEvent::TypeToSearch('n'));
        } else {
            s.step(InputEvent::Shown { session });
        }
        s.step(InputEvent::ImeStarted { session });
        let replay = s.step(InputEvent::Shown { session });
        assert!(
            !replay
                .iter()
                .any(|fx| matches!(fx, InputEffect::RouteToPanel { .. }))
        );
        assert!(
            key(
                &mut s,
                PassivePanelKeyEvent::Action(ShortcutAction::SelectNext)
            )
            .is_empty()
        );
        assert!(key(&mut s, PassivePanelKeyEvent::TypeToSearch('n')).is_empty());
        for kind in [PasteKind::Regular, PasteKind::Sensitive] {
            assert!(
                s.step(InputEvent::Paste {
                    kind,
                    keep_visible: false
                })
                .is_empty()
            );
        }
        key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
        focus(&mut s);
        key(&mut s, PassivePanelKeyEvent::TextInputSettled);
        assert_eq!(s.phase(), InputPhase::Composing { session });
        s.step(InputEvent::ImeEnded { session });
        assert_eq!(s.phase(), InputPhase::Editing { session });
    }
}

#[test]
fn composition_admission_preserves_only_native_receipts_after_early_commit() {
    let mut s = InputSession::new(POLICY);
    s.step(InputEvent::Summon {
        kind: SummonKind::Passive,
        anchor: Some(ANCHOR),
    });
    let session = s.current_session();
    key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
    key(
        &mut s,
        PassivePanelKeyEvent::Action(ShortcutAction::SelectNext),
    );
    key(&mut s, PassivePanelKeyEvent::TypeToSearch('n'));
    key(&mut s, PassivePanelKeyEvent::TextInputSettled);
    focus(&mut s);
    s.step(InputEvent::ImeStarted { session });
    s.step(InputEvent::ImeEnded { session });
    let replay = s.step(InputEvent::Shown { session });
    assert!(
        !replay
            .iter()
            .any(|fx| matches!(fx, InputEffect::RouteToPanel { .. }))
    );
    assert!(replay.contains(&InputEffect::FocusSearch { session }));
    assert_eq!(s.phase(), InputPhase::Editing { session });
    assert!(!s.is_capture_armed());
}

#[test]
fn presentation_handoff_receipts_survive_full_command_buffer() {
    for kind in [SummonKind::Passive, SummonKind::Hover] {
        for before in [0, PRE_SHOW_QUEUE_CAP - 1, PRE_SHOW_QUEUE_CAP] {
            for settled in [false, true] {
                let mut s = InputSession::new(POLICY);
                s.step(InputEvent::Summon {
                    kind,
                    anchor: Some(ANCHOR),
                });
                let session = s.current_session();
                let literal = PassivePanelKeyEvent::TypeToSearch('n');
                for _ in 0..before {
                    key(&mut s, literal);
                }
                key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
                for _ in before..PRE_SHOW_QUEUE_CAP + 1 {
                    key(&mut s, literal);
                }
                if settled {
                    key(&mut s, PassivePanelKeyEvent::TextInputSettled);
                }
                focus(&mut s);
                let effects = s.step(InputEvent::Shown { session });
                let focus_at = effects
                    .iter()
                    .position(|e| matches!(e, InputEffect::FocusSearch { .. }))
                    .unwrap();
                let routed = |events: &[InputEffect]| {
                    events
                        .iter()
                        .filter(|e| matches!(e, InputEffect::RouteToPanel { .. }))
                        .count()
                };
                assert_eq!(routed(&effects[..focus_at]), before);
                assert_eq!(routed(&effects), PRE_SHOW_QUEUE_CAP);
                if !settled {
                    assert_eq!(s.phase(), InputPhase::Activating { session });
                    assert!(s.is_capture_armed());
                    key(&mut s, PassivePanelKeyEvent::TextInputSettled);
                }
                assert_eq!(s.phase(), InputPhase::Editing { session });
                assert!(!s.is_capture_armed());
            }
        }
    }
}

#[test]
fn presentation_handoff_retains_last_native_state_across_preedit() {
    let mut s = InputSession::new(POLICY);
    s.step(InputEvent::Summon {
        kind: SummonKind::Passive,
        anchor: Some(ANCHOR),
    });
    let session = s.current_session();
    for _ in 0..PRE_SHOW_QUEUE_CAP {
        key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
        key(&mut s, PassivePanelKeyEvent::TextInputSettled);
    }
    key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
    focus(&mut s);
    s.step(InputEvent::ImeStarted { session });
    let replay = s.step(InputEvent::Shown { session });
    assert_eq!(
        replay
            .iter()
            .filter(|e| matches!(e, InputEffect::FocusSearch { .. }))
            .count(),
        1
    );
    assert!(s.is_capture_armed());
    key(&mut s, PassivePanelKeyEvent::TextInputSettled);
    assert_eq!(s.phase(), InputPhase::Composing { session });
    assert!(!s.is_capture_armed());
}

#[test]
fn presentation_handoff_protects_confirmed_preedit_until_focus_leaves() {
    for kind in [SummonKind::Passive, SummonKind::Hover, SummonKind::Active] {
        let mut s = InputSession::new(POLICY);
        s.step(InputEvent::Summon {
            kind,
            anchor: Some(ANCHOR),
        });
        let session = s.current_session();
        key(&mut s, PassivePanelKeyEvent::TextInputHandoff);
        focus(&mut s);
        s.step(InputEvent::ImeStarted { session });
        let next = InputEvent::Summon {
            kind: SummonKind::Active,
            anchor: None,
        };
        assert!(s.step(next).is_empty());
        assert_eq!(s.current_session(), session);
        assert_eq!(s.anchor(), Some(ANCHOR));
        assert!(s.has_ime_composition());
        s.step(InputEvent::OwnFocus {
            session,
            gained: false,
        });
        assert!(!s.has_ime_composition());
        let effects = s.step(InputEvent::Shown { session });
        assert!(!effects.iter().any(|fx| matches!(
            fx,
            InputEffect::FocusSearch { .. } | InputEffect::RequestActivation { .. }
        )));
        s.step(next);
        assert_ne!(s.current_session(), session);
        assert!(s.step(InputEvent::ImeEnded { session }).is_empty());
    }
}
