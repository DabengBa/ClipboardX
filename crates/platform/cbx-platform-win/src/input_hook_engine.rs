use std::time::{Duration, Instant};

use cbx_domain::CapturedHotkeyEvent;
use cbx_domain::{
    HotkeyEventKind, PassivePanelKeyEvent, ShortcutAction,
    classify_passive_overlay_key_with_residual, is_passive_navigation_or_control_key,
};
use cbx_platform_shared::{HotkeyModifiers, PlannedHookBinding, is_reserved_system_key};

use crate::ffi::kbd_hook::{
    RawKeyInput, VK_ESCAPE_U32, VK_F1_U32, VK_F12_U32, format_canonical_hotkey, is_modifier_vk,
    is_text_candidate_vk, vk_to_canonical_key, vk_to_panel_key,
};

const SWALLOWED_VK_TTL: Duration = Duration::from_secs(3);

/// A text key typed into the passive panel; the hook handler decides, from the external app's
/// keyboard layout and input method, whether it becomes literal search text or a text-input
/// hand-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PassiveTextKey {
    pub(super) vk: u32,
    pub(super) mods: HotkeyModifiers,
    pub(super) alt_gr: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HookDecision {
    pub(super) suppress: bool,
    pub(super) send_win_mask: bool,
    pub(super) emit: Option<HotkeyEventKind>,
    pub(super) passive_key: Option<PassivePanelKeyEvent>,
    pub(super) passive_text: Option<PassiveTextKey>,
}

impl HookDecision {
    const PASS: Self = Self {
        suppress: false,
        send_win_mask: false,
        emit: None,
        passive_key: None,
        passive_text: None,
    };
}

const fn allows_passive_auto_repeat(ev: PassivePanelKeyEvent) -> bool {
    match ev {
        PassivePanelKeyEvent::TypeToSearch(_) => true,
        PassivePanelKeyEvent::TextInputHandoff | PassivePanelKeyEvent::TextInputSettled => false,
        PassivePanelKeyEvent::Action(act) => matches!(
            act,
            ShortcutAction::SelectPrev
                | ShortcutAction::SelectNext
                | ShortcutAction::ExtendSelectionUp
                | ShortcutAction::ExtendSelectionDown
                | ShortcutAction::SelectPageUp
                | ShortcutAction::SelectPageDown
                | ShortcutAction::DeleteItem
                | ShortcutAction::BackspaceDelete
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CaptureDecision {
    pub(super) suppress: bool,
    pub(super) send_win_mask: bool,
    pub(super) event: Option<CapturedHotkeyEvent>,
}

impl CaptureDecision {
    const PASS: Self = Self {
        suppress: false,
        send_win_mask: false,
        event: None,
    };
}

/// Runtime hook state machine matching summon/fallback shortcuts and passive-overlay navigation
/// using hook-stream logical modifiers and summon-chord residual modifier stripping.
#[derive(Debug, Clone)]
pub(super) struct HookDecisionEngine {
    bindings: Vec<PlannedHookBinding>,
    swallowed_vks: Vec<(u32, Instant)>,
}

impl HookDecisionEngine {
    pub(super) fn new(bindings: Vec<PlannedHookBinding>) -> Self {
        Self {
            bindings,
            swallowed_vks: Vec::new(),
        }
    }

    pub(super) fn reset_latched_state(&mut self) {
        self.swallowed_vks.clear();
    }

    /// Text ownership is decided by the handler after keyboard layout translation.
    pub(super) fn latch_swallowed(&mut self, vk: u32) {
        self.claim_down(vk, Instant::now());
    }

    /// Refresh the release latch and report whether this is a new press.
    fn claim_down(&mut self, vk: u32, now: Instant) -> bool {
        if let Some((_, since)) = self.swallowed_vks.iter_mut().find(|(v, _)| *v == vk) {
            *since = now;
            false
        } else {
            self.swallowed_vks.push((vk, now));
            true
        }
    }

    pub(super) fn process(
        &mut self,
        input: RawKeyInput,
        passive_overlay_active: bool,
        residual_mods: HotkeyModifiers,
    ) -> HookDecision {
        self.process_at(input, passive_overlay_active, residual_mods, Instant::now())
    }

    pub(super) fn process_at(
        &mut self,
        input: RawKeyInput,
        passive_overlay_active: bool,
        residual_mods: HotkeyModifiers,
        now: Instant,
    ) -> HookDecision {
        if input.injection.is_self_synthesized() {
            return HookDecision::PASS;
        }

        self.swallowed_vks
            .retain(|(_, since)| now.saturating_duration_since(*since) < SWALLOWED_VK_TTL);

        if is_reserved_system_key(input.logical_mods, input.vk) {
            return HookDecision::PASS;
        }

        if !input.is_key_down {
            if let Some(pos) = self
                .swallowed_vks
                .iter()
                .position(|&(vk, _)| vk == input.vk)
            {
                self.swallowed_vks.swap_remove(pos);
                return HookDecision {
                    suppress: true,
                    send_win_mask: false,
                    emit: None,
                    passive_key: None,
                    passive_text: None,
                };
            }
            return HookDecision::PASS;
        }

        if is_modifier_vk(input.vk) {
            return HookDecision::PASS;
        }

        if let Some(binding) = self
            .bindings
            .iter()
            .find(|b| b.vk == input.vk && b.modifiers == input.logical_mods)
        {
            let event = binding.event;
            let first = self.claim_down(input.vk, now);
            return HookDecision {
                suppress: true,
                // Disarm BOTH Windows Start-menu (`Win+*`) and `SC_KEYMENU` menu-bar focus
                // steal (`Alt+*`, e.g. Microsoft Edge `...` menu activation on `Alt` release).
                send_win_mask: first && (input.logical_mods.meta || input.logical_mods.alt),
                emit: first.then_some(event),
                passive_key: None,
                passive_text: None,
            };
        }

        // Keep an owned navigation press out of the previous editor through
        // release. Only a live panel can receive repeated navigation actions.
        let panel_key = vk_to_panel_key(input.vk);
        let is_horizontal = matches!(panel_key, Some("Left" | "Right"));
        let retired_navigation = !passive_overlay_active
            && !self.swallowed_vks.is_empty()
            && panel_key.is_some_and(is_passive_navigation_or_control_key);
        if (is_horizontal || retired_navigation)
            && let Some((_, since)) = self
                .swallowed_vks
                .iter_mut()
                .find(|(vk, _)| *vk == input.vk)
        {
            *since = now;
            return HookDecision {
                suppress: true,
                ..HookDecision::PASS
            };
        }
        if !passive_overlay_active {
            return HookDecision::PASS;
        }
        let mods = input.logical_mods;
        let is_alt_gr = mods.ctrl && mods.alt && !(residual_mods.ctrl || residual_mods.alt);
        let primary = mods.ctrl && !is_alt_gr;
        let alt = mods.alt && !is_alt_gr;
        if let Some(panel_key) = panel_key {
            let event = classify_passive_overlay_key_with_residual(
                panel_key,
                primary,
                mods.shift,
                alt,
                mods.meta,
                residual_mods.ctrl,
                residual_mods.shift,
                residual_mods.alt,
                residual_mods.meta,
            );
            // A passive list owns horizontal navigation even without a list action.
            // Preserve independent browser, editor, AltGr and window-manager chords.
            let horizontal = is_horizontal
                && (!mods.ctrl || residual_mods.ctrl)
                && (!mods.shift || residual_mods.shift)
                && (!mods.alt || residual_mods.alt)
                && (!mods.meta || residual_mods.meta);
            let routed = event.filter(|key| matches!(key, PassivePanelKeyEvent::Action(_)));
            if horizontal || routed.is_some() {
                let mask_residual_menu =
                    (mods.meta && residual_mods.meta) || (mods.alt && residual_mods.alt);
                let first = self.claim_down(input.vk, now);
                return HookDecision {
                    suppress: true,
                    send_win_mask: first && mask_residual_menu,
                    emit: None,
                    passive_key: routed.filter(|key| first || allows_passive_auto_repeat(*key)),
                    passive_text: None,
                };
            }
        }
        // Text keys: the handler translates them in the external app's layout. Until it
        // decides, the key is tentatively swallowed; the handler latches it when consumed.
        if is_text_candidate_vk(input.vk) && !mods.meta && !primary && !alt {
            return HookDecision {
                suppress: true,
                send_win_mask: false,
                emit: None,
                passive_key: None,
                passive_text: Some(PassiveTextKey {
                    vk: input.vk,
                    mods,
                    alt_gr: is_alt_gr,
                }),
            };
        }

        HookDecision::PASS
    }
}

#[derive(Debug, Default, Clone)]
pub(super) struct CaptureDecisionEngine {
    swallowed_vks: Vec<(u32, Instant)>,
}

impl CaptureDecisionEngine {
    pub(super) fn new() -> Self {
        Self {
            swallowed_vks: Vec::new(),
        }
    }

    pub(super) fn process(&mut self, input: RawKeyInput) -> CaptureDecision {
        self.process_at(input, Instant::now())
    }

    pub(super) fn process_at(&mut self, input: RawKeyInput, now: Instant) -> CaptureDecision {
        if input.injection.is_self_synthesized() {
            return CaptureDecision::PASS;
        }

        self.swallowed_vks
            .retain(|(_, since)| now.saturating_duration_since(*since) < SWALLOWED_VK_TTL);

        if !input.is_key_down {
            if let Some(pos) = self
                .swallowed_vks
                .iter()
                .position(|&(vk, _)| vk == input.vk)
            {
                self.swallowed_vks.swap_remove(pos);
                return CaptureDecision {
                    suppress: true,
                    send_win_mask: false,
                    event: None,
                };
            }
            return CaptureDecision::PASS;
        }

        if is_modifier_vk(input.vk) {
            return CaptureDecision::PASS;
        }

        if is_reserved_system_key(input.logical_mods, input.vk) {
            let key_label = vk_to_canonical_key(input.vk).unwrap_or("Key");
            let spec = format_canonical_hotkey(input.logical_mods, key_label);
            return CaptureDecision {
                suppress: false,
                send_win_mask: false,
                event: Some(CapturedHotkeyEvent::ReservedBlocked(spec)),
            };
        }

        if let Some((_, since)) = self
            .swallowed_vks
            .iter_mut()
            .find(|(vk, _)| *vk == input.vk)
        {
            *since = now;
            return CaptureDecision {
                suppress: true,
                send_win_mask: false,
                event: None,
            };
        }

        self.swallowed_vks.push((input.vk, now));

        if input.vk == VK_ESCAPE_U32 {
            return CaptureDecision {
                suppress: true,
                send_win_mask: input.logical_mods.meta || input.logical_mods.alt,
                event: Some(CapturedHotkeyEvent::Cancelled),
            };
        }

        let Some(canonical_key) = vk_to_canonical_key(input.vk) else {
            return CaptureDecision {
                suppress: true,
                send_win_mask: input.logical_mods.meta || input.logical_mods.alt,
                event: Some(CapturedHotkeyEvent::Unsupported(format!(
                    "VK_0x{:02X}",
                    input.vk
                ))),
            };
        };

        let is_fn_key = (VK_F1_U32..=VK_F12_U32).contains(&input.vk);
        if !input.logical_mods.has_primary() && !is_fn_key {
            return CaptureDecision {
                suppress: true,
                send_win_mask: false,
                event: Some(CapturedHotkeyEvent::MissingModifier),
            };
        }

        let spec = format_canonical_hotkey(input.logical_mods, canonical_key);
        CaptureDecision {
            suppress: true,
            send_win_mask: input.logical_mods.meta || input.logical_mods.alt,
            event: Some(CapturedHotkeyEvent::Captured(spec)),
        }
    }
}

#[cfg(test)]
mod tests {
    use cbx_platform_shared::{HotkeyModifiers, KeyInjectionKind};

    use crate::ffi::kbd_hook::{
        PBT_APMRESUMEAUTOMATIC_PARAM, PBT_APMRESUMESUSPEND_PARAM, VK_DELETE_U32,
        WM_POWERBROADCAST_MSG, is_power_resume_event,
    };

    use super::*;

    const VK_L_CODE: u32 = 0x4C;
    const WIN_ONLY: HotkeyModifiers = HotkeyModifiers {
        ctrl: false,
        alt: false,
        shift: false,
        meta: true,
    };
    const ALT_ONLY: HotkeyModifiers = HotkeyModifiers {
        ctrl: false,
        alt: true,
        shift: false,
        meta: false,
    };
    const CTRL_ALT: HotkeyModifiers = HotkeyModifiers {
        ctrl: true,
        alt: true,
        shift: false,
        meta: false,
    };
    const NO_MODS: HotkeyModifiers = HotkeyModifiers::NONE;

    #[test]
    fn passive_horizontal_arrows_pair_repeats_and_release_after_panel_close() {
        for vk in [0x25, 0x27] {
            for injection in [
                KeyInjectionKind::Hardware,
                KeyInjectionKind::ExternalInjected,
            ] {
                for mods in [NO_MODS, ALT_ONLY, WIN_ONLY, CTRL_ALT] {
                    let mut engine = HookDecisionEngine::new(Vec::new());
                    let start = Instant::now();
                    let down = RawKeyInput {
                        vk,
                        is_key_down: true,
                        injection,
                        logical_mods: mods,
                    };
                    let up = RawKeyInput {
                        is_key_down: false,
                        logical_mods: NO_MODS,
                        ..down
                    };
                    let first = engine.process_at(down, true, mods, start);
                    assert!(first.suppress, "{vk} {injection:?} {mods:?}");
                    assert_eq!(first.send_win_mask, mods.meta || mods.alt);
                    assert_eq!(first.emit, None);
                    assert_eq!(first.passive_key, None);
                    assert_eq!(first.passive_text, None);
                    let repeat =
                        engine.process_at(down, true, mods, start + Duration::from_secs(2));
                    assert!(repeat.suppress);
                    assert!(!repeat.send_win_mask);
                    let end = start + Duration::from_secs(4);
                    let after_close = engine.process_at(down, false, NO_MODS, end);
                    assert!(after_close.suppress);
                    assert!(!after_close.send_win_mask);
                    assert!(engine.process_at(up, false, NO_MODS, end).suppress);
                    assert!(!engine.process_at(up, false, NO_MODS, end).suppress);
                    assert!(!engine.process_at(down, false, NO_MODS, end).suppress);
                }
            }
        }
    }

    #[test]
    fn passive_navigation_repeats_cannot_escape_to_edge_when_panel_closes() {
        for vk in [0x26, 0x28, 0x09] {
            for mods in [ALT_ONLY, WIN_ONLY] {
                let mut engine = HookDecisionEngine::new(Vec::new());
                let down = RawKeyInput {
                    vk,
                    is_key_down: true,
                    injection: KeyInjectionKind::Hardware,
                    logical_mods: mods,
                };
                let first = engine.process(down, true, mods);
                assert!(first.suppress && first.passive_key.is_some());
                let held = RawKeyInput {
                    logical_mods: NO_MODS,
                    ..down
                };
                let repeat = engine.process(held, false, NO_MODS);
                assert!(repeat.suppress && repeat.passive_key.is_none());
                let up = RawKeyInput {
                    is_key_down: false,
                    ..held
                };
                assert!(engine.process(up, false, NO_MODS).suppress);
                assert!(!engine.process(held, false, NO_MODS).suppress);
            }
        }
    }

    #[test]
    fn horizontal_arrows_leave_independent_chords_and_explicit_bindings_intact() {
        for vk in [0x25, 0x27] {
            let mut engine = HookDecisionEngine::new(Vec::new());
            let down = RawKeyInput {
                vk,
                is_key_down: true,
                injection: KeyInjectionKind::Hardware,
                logical_mods: NO_MODS,
            };
            assert!(!engine.process(down, false, NO_MODS).suppress);
            let own = RawKeyInput {
                injection: KeyInjectionKind::SelfSynthesized,
                ..down
            };
            assert!(!engine.process(own, true, NO_MODS).suppress);
            let shift = HotkeyModifiers {
                shift: true,
                ..NO_MODS
            };
            for (logical_mods, residual) in [
                (ALT_ONLY, NO_MODS),
                (WIN_ONLY, NO_MODS),
                (shift, NO_MODS),
                (CTRL_ALT, ALT_ONLY),
                (CTRL_ALT, NO_MODS),
            ] {
                let chord = RawKeyInput {
                    logical_mods,
                    ..down
                };
                assert!(!engine.process(chord, true, residual).suppress);
                assert!(
                    !engine
                        .process(
                            RawKeyInput {
                                is_key_down: false,
                                ..chord
                            },
                            true,
                            residual
                        )
                        .suppress
                );
            }
            let mut bound = HookDecisionEngine::new(vec![PlannedHookBinding {
                event: HotkeyEventKind::TogglePanelPressed,
                modifiers: ALT_ONLY,
                vk,
            }]);
            let chord = RawKeyInput {
                logical_mods: ALT_ONLY,
                ..down
            };
            assert_eq!(
                bound.process(chord, true, ALT_ONLY).emit,
                Some(HotkeyEventKind::TogglePanelPressed)
            );
        }
    }

    #[test]
    fn counterexample_issue63_alt_summon_emits_menu_mask_and_strips_residual_alt_on_down_arrow() {
        let mut engine = HookDecisionEngine::new(vec![PlannedHookBinding {
            event: HotkeyEventKind::TogglePanelPressed,
            modifiers: ALT_ONLY,
            vk: 0xBF, // `/`
        }]);
        let t0 = Instant::now();

        // 1. `Alt+/` in hook sends `VK_WIN_MASK` (`send_win_mask == true`) so releasing `Alt`
        //    never activates Microsoft Edge's `...` menu bar (`SC_KEYMENU`).
        let summon = engine.process_at(
            RawKeyInput {
                vk: 0xBF,
                is_key_down: true,
                injection: KeyInjectionKind::Hardware,
                logical_mods: ALT_ONLY,
            },
            false,
            NO_MODS,
            t0,
        );
        assert!(summon.suppress);
        assert!(summon.send_win_mask);
        assert_eq!(summon.emit, Some(HotkeyEventKind::TogglePanelPressed));

        // 2. User immediately taps `Down` (`0x28`) while `Alt` is STILL held from `Alt+/`:
        //    `residual_mods = ALT_ONLY` strips residual `Alt` and routes `SelectNext`!
        let nav_with_residual = engine.process_at(
            RawKeyInput {
                vk: 0x28,
                is_key_down: true,
                injection: KeyInjectionKind::Hardware,
                logical_mods: ALT_ONLY,
            },
            true,
            ALT_ONLY,
            t0 + Duration::from_millis(12),
        );
        assert!(nav_with_residual.suppress);
        assert_eq!(
            nav_with_residual.passive_key,
            Some(PassivePanelKeyEvent::Action(ShortcutAction::SelectNext))
        );

        // 3. External remapper (`KeyInjectionKind::ExternalInjected`) injecting `Down` with
        //    clean logical modifiers is also captured and routed to `SelectNext`.
        let _ = engine.process_at(
            RawKeyInput {
                vk: 0x28,
                is_key_down: false,
                injection: KeyInjectionKind::Hardware,
                logical_mods: NO_MODS,
            },
            true,
            NO_MODS,
            t0 + Duration::from_millis(24),
        );
        let remapped_down = engine.process_at(
            RawKeyInput {
                vk: 0x28,
                is_key_down: true,
                injection: KeyInjectionKind::ExternalInjected,
                logical_mods: NO_MODS,
            },
            true,
            NO_MODS,
            t0 + Duration::from_millis(36),
        );
        assert!(remapped_down.suppress);
        assert_eq!(
            remapped_down.passive_key,
            Some(PassivePanelKeyEvent::Action(ShortcutAction::SelectNext))
        );
    }

    #[test]
    fn runtime_hook_engine_emits_once_suppresses_repeat_and_evicts_stale_latch() {
        let mut engine = HookDecisionEngine::new(vec![PlannedHookBinding {
            event: HotkeyEventKind::TogglePanelPressed,
            modifiers: WIN_ONLY,
            vk: 0x56,
        }]);
        let t0 = Instant::now();

        let first = engine.process_at(
            RawKeyInput {
                vk: 0x56,
                is_key_down: true,
                injection: KeyInjectionKind::Hardware,
                logical_mods: WIN_ONLY,
            },
            false,
            NO_MODS,
            t0,
        );
        assert!(first.suppress);
        assert!(first.send_win_mask);
        assert_eq!(first.emit, Some(HotkeyEventKind::TogglePanelPressed));

        let repeat = engine.process_at(
            RawKeyInput {
                vk: 0x56,
                is_key_down: true,
                injection: KeyInjectionKind::Hardware,
                logical_mods: WIN_ONLY,
            },
            false,
            NO_MODS,
            t0 + Duration::from_millis(120),
        );
        assert!(repeat.suppress);
        assert!(!repeat.send_win_mask);
        assert_eq!(repeat.emit, None);

        let recovered = engine.process_at(
            RawKeyInput {
                vk: 0x56,
                is_key_down: true,
                injection: KeyInjectionKind::Hardware,
                logical_mods: WIN_ONLY,
            },
            false,
            NO_MODS,
            t0 + Duration::from_secs(4),
        );
        assert!(recovered.suppress);
        assert_eq!(recovered.emit, Some(HotkeyEventKind::TogglePanelPressed));

        let up = engine.process_at(
            RawKeyInput {
                vk: 0x56,
                is_key_down: false,
                injection: KeyInjectionKind::Hardware,
                logical_mods: WIN_ONLY,
            },
            false,
            NO_MODS,
            t0 + Duration::from_secs(4) + Duration::from_millis(20),
        );
        assert!(up.suppress);
        assert_eq!(up.emit, None);
    }

    #[test]
    fn runtime_and_capture_engines_never_swallow_reserved_security_keys() {
        let mut runtime = HookDecisionEngine::new(vec![PlannedHookBinding {
            event: HotkeyEventKind::TogglePanelPressed,
            modifiers: WIN_ONLY,
            vk: VK_L_CODE,
        }]);
        let win_l = runtime.process(
            RawKeyInput {
                vk: VK_L_CODE,
                is_key_down: true,
                injection: KeyInjectionKind::Hardware,
                logical_mods: WIN_ONLY,
            },
            true,
            NO_MODS,
        );
        assert!(!win_l.suppress);
        assert_eq!(win_l.emit, None);

        let mut capture = CaptureDecisionEngine::new();
        let cad = capture.process(RawKeyInput {
            vk: VK_DELETE_U32,
            is_key_down: true,
            injection: KeyInjectionKind::Hardware,
            logical_mods: CTRL_ALT,
        });
        assert!(!cad.suppress);
        assert_eq!(
            cad.event,
            Some(CapturedHotkeyEvent::ReservedBlocked(
                "Ctrl+Alt+Delete".to_owned()
            ))
        );
    }

    #[test]
    fn capture_engine_handles_cancel_missing_modifier_fn_key_and_win_combo() {
        let mut capture = CaptureDecisionEngine::new();
        let t0 = Instant::now();

        let esc = capture.process_at(
            RawKeyInput {
                vk: VK_ESCAPE_U32,
                is_key_down: true,
                injection: KeyInjectionKind::Hardware,
                logical_mods: NO_MODS,
            },
            t0,
        );
        assert!(esc.suppress);
        assert_eq!(esc.event, Some(CapturedHotkeyEvent::Cancelled));

        let bare_v = capture.process_at(
            RawKeyInput {
                vk: 0x56,
                is_key_down: true,
                injection: KeyInjectionKind::Hardware,
                logical_mods: NO_MODS,
            },
            t0 + Duration::from_millis(10),
        );
        assert!(bare_v.suppress);
        assert_eq!(bare_v.event, Some(CapturedHotkeyEvent::MissingModifier));

        let bare_f8 = capture.process_at(
            RawKeyInput {
                vk: 0x77,
                is_key_down: true,
                injection: KeyInjectionKind::Hardware,
                logical_mods: NO_MODS,
            },
            t0 + Duration::from_millis(20),
        );
        assert!(bare_f8.suppress);
        assert_eq!(
            bare_f8.event,
            Some(CapturedHotkeyEvent::Captured("F8".to_owned()))
        );

        let win_e = capture.process_at(
            RawKeyInput {
                vk: 0x45,
                is_key_down: true,
                injection: KeyInjectionKind::Hardware,
                logical_mods: WIN_ONLY,
            },
            t0 + Duration::from_millis(30),
        );
        assert!(win_e.suppress);
        assert!(win_e.send_win_mask);
        assert_eq!(
            win_e.event,
            Some(CapturedHotkeyEvent::Captured("Win+E".to_owned()))
        );
    }

    #[test]
    fn power_resume_and_passive_auto_repeat_rules_hold() {
        assert!(is_power_resume_event(
            WM_POWERBROADCAST_MSG,
            PBT_APMRESUMEAUTOMATIC_PARAM
        ));
        assert!(is_power_resume_event(
            WM_POWERBROADCAST_MSG,
            PBT_APMRESUMESUSPEND_PARAM
        ));
        assert!(!is_power_resume_event(WM_POWERBROADCAST_MSG, 0x0004));

        let mut engine = HookDecisionEngine::new(Vec::new());
        let t0 = Instant::now();
        let enter1 = engine.process_at(
            RawKeyInput {
                vk: 0x0D,
                is_key_down: true,
                injection: KeyInjectionKind::Hardware,
                logical_mods: NO_MODS,
            },
            true,
            NO_MODS,
            t0,
        );
        assert_eq!(
            enter1.passive_key,
            Some(PassivePanelKeyEvent::Action(
                ShortcutAction::PasteOrAutofill
            ))
        );
        let enter_rep = engine.process_at(
            RawKeyInput {
                vk: 0x0D,
                is_key_down: true,
                injection: KeyInjectionKind::Hardware,
                logical_mods: NO_MODS,
            },
            true,
            NO_MODS,
            t0 + Duration::from_millis(40),
        );
        assert!(enter_rep.suppress);
        assert_eq!(enter_rep.passive_key, None);
    }
}
