//! Modifier-aware synthetic paste chord planner shared across raw-event input backends
//! (Win32 `SendInput` and Linux X11 `XTestFakeKeyEvent`).
//!
//! When a user holds hotkey modifiers (for example holding `Ctrl+Shift` while tapping `G`
//! repeatedly for sequential paste), blindly emitting `[Ctrl down, V down, V up, Ctrl up]`
//! leaks the held `Shift` into the target window (`Ctrl+Shift+V`) and flips the OS logical
//! `Ctrl` state to released even though the physical key is still held. This module computes
//! the minimal delta sequence that temporarily releases conflicting modifiers, reuses already
//! held required modifiers, taps `V`, and restores the exact initial held-modifier state.

use crate::input::PasteShortcut;

/// Exact per-side physical modifier snapshot sampled immediately before injecting a paste chord.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeldModifierKeys {
    pub left_ctrl: bool,
    pub right_ctrl: bool,
    pub left_shift: bool,
    pub right_shift: bool,
    pub left_alt: bool,
    pub right_alt: bool,
    pub left_meta: bool,
    pub right_meta: bool,
}

impl HeldModifierKeys {
    /// Decodes an 8-bit bitmask (`bit 0..=7`) into a [`HeldModifierKeys`] snapshot.
    pub const fn from_mask(mask: u8) -> Self {
        Self {
            left_ctrl: (mask & (1 << 0)) != 0,
            right_ctrl: (mask & (1 << 1)) != 0,
            left_shift: (mask & (1 << 2)) != 0,
            right_shift: (mask & (1 << 3)) != 0,
            left_alt: (mask & (1 << 4)) != 0,
            right_alt: (mask & (1 << 5)) != 0,
            left_meta: (mask & (1 << 6)) != 0,
            right_meta: (mask & (1 << 7)) != 0,
        }
    }

    /// Returns whether any Control key is currently held.
    pub const fn any_ctrl(self) -> bool {
        self.left_ctrl || self.right_ctrl
    }

    /// Returns whether any Shift key is currently held.
    pub const fn any_shift(self) -> bool {
        self.left_shift || self.right_shift
    }

    /// Returns whether any Alt key is currently held.
    pub const fn any_alt(self) -> bool {
        self.left_alt || self.right_alt
    }

    /// Returns whether any Meta/Win/Super key is currently held.
    pub const fn any_meta(self) -> bool {
        self.left_meta || self.right_meta
    }
}

/// Logical key targeted by a single step in a planned paste chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChordKey {
    LeftCtrl,
    RightCtrl,
    LeftShift,
    RightShift,
    LeftAlt,
    RightAlt,
    LeftMeta,
    RightMeta,
    KeyV,
}

/// Single key transition (`press = true` for key-down, `false` for key-up) inside a paste chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChordKeyStep {
    pub key: ChordKey,
    pub press: bool,
}

/// Returns `true` when `held` contains any physical modifier that conflicts with `shortcut`
/// on Ctrl-based desktop platforms (`Windows` / `Linux X11`):
/// - `PrimaryV` (`Ctrl+V`): holding `Ctrl` alone has zero conflict; holding `Shift`, `Alt`,
///   or `Meta` conflicts.
/// - `CtrlShiftV` (`Ctrl+Shift+V`): holding `Ctrl` and/or `Shift` has zero conflict; holding
///   `Alt` or `Meta` conflicts.
pub const fn has_conflicting_paste_modifiers(
    shortcut: PasteShortcut,
    held: HeldModifierKeys,
) -> bool {
    if held.any_alt() || held.any_meta() {
        return true;
    }
    match shortcut {
        PasteShortcut::PrimaryV => held.any_shift(),
        PasteShortcut::CtrlShiftV => false,
    }
}

/// Plans an atomic modifier-preserving key sequence for `shortcut` given the currently `held`
/// physical modifier keys:
///
/// 1. Temporarily releases every held modifier that conflicts with `shortcut`.
/// 2. Presses only required modifiers that are not already held (reusing held ones in place).
/// 3. Emits `KeyV` down + `KeyV` up.
/// 4. Releases only the newly pressed modifiers in LIFO order, then re-presses temporarily
///    released modifiers in reverse order so the OS logical modifier state matches `held`
///    identically after injection.
pub fn plan_modifier_aware_paste_steps(
    shortcut: PasteShortcut,
    held: HeldModifierKeys,
) -> Vec<ChordKeyStep> {
    let need_shift = matches!(shortcut, PasteShortcut::CtrlShiftV);
    let mut steps = Vec::with_capacity(14);
    let mut temporarily_released: Vec<ChordKey> = Vec::with_capacity(6);
    let mut newly_pressed: Vec<ChordKey> = Vec::with_capacity(2);

    // 1. Temporarily release held modifiers that conflict with the target paste shortcut.
    if !need_shift {
        if held.left_shift {
            steps.push(ChordKeyStep {
                key: ChordKey::LeftShift,
                press: false,
            });
            temporarily_released.push(ChordKey::LeftShift);
        }
        if held.right_shift {
            steps.push(ChordKeyStep {
                key: ChordKey::RightShift,
                press: false,
            });
            temporarily_released.push(ChordKey::RightShift);
        }
    }
    for (is_held, key) in [
        (held.left_alt, ChordKey::LeftAlt),
        (held.right_alt, ChordKey::RightAlt),
        (held.left_meta, ChordKey::LeftMeta),
        (held.right_meta, ChordKey::RightMeta),
    ] {
        if is_held {
            steps.push(ChordKeyStep { key, press: false });
            temporarily_released.push(key);
        }
    }

    // 2. Press only required modifiers that are not already physically held.
    if !held.any_ctrl() {
        steps.push(ChordKeyStep {
            key: ChordKey::LeftCtrl,
            press: true,
        });
        newly_pressed.push(ChordKey::LeftCtrl);
    }
    if need_shift && !held.any_shift() {
        steps.push(ChordKeyStep {
            key: ChordKey::LeftShift,
            press: true,
        });
        newly_pressed.push(ChordKey::LeftShift);
    }

    // 3. Emit the paste keystroke while the logical modifier set exactly matches `shortcut`.
    steps.push(ChordKeyStep {
        key: ChordKey::KeyV,
        press: true,
    });
    steps.push(ChordKeyStep {
        key: ChordKey::KeyV,
        press: false,
    });

    // 4. Restore exact initial logical modifier state: release newly pressed keys (LIFO),
    //    then re-press temporarily released keys (LIFO). Shared held modifiers stay pressed.
    for key in newly_pressed.into_iter().rev() {
        steps.push(ChordKeyStep { key, press: false });
    }
    for key in temporarily_released.into_iter().rev() {
        steps.push(ChordKeyStep { key, press: true });
    }

    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_step(state: &mut HeldModifierKeys, step: ChordKeyStep) {
        match step.key {
            ChordKey::LeftCtrl => state.left_ctrl = step.press,
            ChordKey::RightCtrl => state.right_ctrl = step.press,
            ChordKey::LeftShift => state.left_shift = step.press,
            ChordKey::RightShift => state.right_shift = step.press,
            ChordKey::LeftAlt => state.left_alt = step.press,
            ChordKey::RightAlt => state.right_alt = step.press,
            ChordKey::LeftMeta => state.left_meta = step.press,
            ChordKey::RightMeta => state.right_meta = step.press,
            ChordKey::KeyV => {}
        }
    }

    #[test]
    fn counterexample_ctrl_only_has_zero_conflict_for_primary_paste_while_alt_shift_meta_conflict()
    {
        let ctrl_only = HeldModifierKeys {
            left_ctrl: true,
            ..HeldModifierKeys::default()
        };
        assert!(!has_conflicting_paste_modifiers(
            PasteShortcut::PrimaryV,
            ctrl_only
        ));
        assert!(!has_conflicting_paste_modifiers(
            PasteShortcut::CtrlShiftV,
            ctrl_only
        ));

        let ctrl_shift = HeldModifierKeys {
            left_ctrl: true,
            left_shift: true,
            ..HeldModifierKeys::default()
        };
        assert!(has_conflicting_paste_modifiers(
            PasteShortcut::PrimaryV,
            ctrl_shift
        ));
        assert!(!has_conflicting_paste_modifiers(
            PasteShortcut::CtrlShiftV,
            ctrl_shift
        ));

        let alt_only = HeldModifierKeys {
            left_alt: true,
            ..HeldModifierKeys::default()
        };
        assert!(has_conflicting_paste_modifiers(
            PasteShortcut::PrimaryV,
            alt_only
        ));
        assert!(has_conflicting_paste_modifiers(
            PasteShortcut::CtrlShiftV,
            alt_only
        ));
    }

    #[test]
    fn property_conflict_predicate_matches_whether_planner_temporarily_releases_any_key() {
        for mask in 0u8..=u8::MAX {
            let held = HeldModifierKeys::from_mask(mask);
            for shortcut in [PasteShortcut::PrimaryV, PasteShortcut::CtrlShiftV] {
                let steps = plan_modifier_aware_paste_steps(shortcut, held);
                let v_pos = steps
                    .iter()
                    .position(|s| s.key == ChordKey::KeyV && s.press)
                    .unwrap_or(0);
                let released_before_v = steps[..v_pos].iter().any(|s| !s.press);
                assert_eq!(
                    has_conflicting_paste_modifiers(shortcut, held),
                    released_before_v,
                    "mask={mask:#010b} shortcut={shortcut:?}"
                );
            }
        }
    }

    #[test]
    fn counterexample_ctrl_shift_held_for_sequential_queue_preserves_ctrl_and_restores_shift() {
        let held = HeldModifierKeys {
            left_ctrl: true,
            left_shift: true,
            ..HeldModifierKeys::default()
        };
        let steps = plan_modifier_aware_paste_steps(PasteShortcut::PrimaryV, held);
        assert_eq!(
            steps,
            vec![
                ChordKeyStep {
                    key: ChordKey::LeftShift,
                    press: false,
                },
                ChordKeyStep {
                    key: ChordKey::KeyV,
                    press: true,
                },
                ChordKeyStep {
                    key: ChordKey::KeyV,
                    press: false,
                },
                ChordKeyStep {
                    key: ChordKey::LeftShift,
                    press: true,
                },
            ]
        );
        // LeftCtrl must never be released while the user holds Ctrl+Shift across repeated taps.
        assert!(
            !steps
                .iter()
                .any(|s| s.key == ChordKey::LeftCtrl && !s.press)
        );
    }

    #[test]
    fn clean_idle_keyboard_emits_standard_ctrl_v_and_ctrl_shift_v_chords() {
        let idle = HeldModifierKeys::default();
        assert_eq!(
            plan_modifier_aware_paste_steps(PasteShortcut::PrimaryV, idle),
            vec![
                ChordKeyStep {
                    key: ChordKey::LeftCtrl,
                    press: true,
                },
                ChordKeyStep {
                    key: ChordKey::KeyV,
                    press: true,
                },
                ChordKeyStep {
                    key: ChordKey::KeyV,
                    press: false,
                },
                ChordKeyStep {
                    key: ChordKey::LeftCtrl,
                    press: false,
                },
            ]
        );
        assert_eq!(
            plan_modifier_aware_paste_steps(PasteShortcut::CtrlShiftV, idle),
            vec![
                ChordKeyStep {
                    key: ChordKey::LeftCtrl,
                    press: true,
                },
                ChordKeyStep {
                    key: ChordKey::LeftShift,
                    press: true,
                },
                ChordKeyStep {
                    key: ChordKey::KeyV,
                    press: true,
                },
                ChordKeyStep {
                    key: ChordKey::KeyV,
                    press: false,
                },
                ChordKeyStep {
                    key: ChordKey::LeftShift,
                    press: false,
                },
                ChordKeyStep {
                    key: ChordKey::LeftCtrl,
                    press: false,
                },
            ]
        );
    }

    #[test]
    fn exhaustive_all_256_held_modifier_states_preserve_state_and_deliver_exact_paste_chord() {
        for shortcut in [PasteShortcut::PrimaryV, PasteShortcut::CtrlShiftV] {
            for mask in 0u8..=u8::MAX {
                let initial = HeldModifierKeys::from_mask(mask);
                let steps = plan_modifier_aware_paste_steps(shortcut, initial);
                let mut sim = initial;
                let mut saw_v_press = false;
                let mut saw_v_release = false;

                for step in steps {
                    if step.key == ChordKey::KeyV {
                        if step.press {
                            assert!(
                                sim.any_ctrl(),
                                "Ctrl must be active at KeyV press for mask={mask:#010b}"
                            );
                            assert_eq!(
                                sim.any_shift(),
                                shortcut == PasteShortcut::CtrlShiftV,
                                "Shift state mismatch at KeyV press for shortcut={shortcut:?} mask={mask:#010b}"
                            );
                            assert!(
                                !sim.any_alt() && !sim.any_meta(),
                                "Alt/Meta must be released at KeyV press for mask={mask:#010b}"
                            );
                            saw_v_press = true;
                        } else {
                            assert!(saw_v_press);
                            saw_v_release = true;
                        }
                    } else {
                        apply_step(&mut sim, step);
                    }
                }

                assert!(saw_v_press && saw_v_release);
                assert_eq!(
                    sim, initial,
                    "modifier state must be restored identically for shortcut={shortcut:?} mask={mask:#010b}"
                );
            }
        }
    }
}
