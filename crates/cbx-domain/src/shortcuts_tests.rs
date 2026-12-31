use super::*;

fn parse_badge_to_keystroke(badge: &str) -> (&'static str, bool, bool, bool) {
    match badge {
        "↵" => ("enter", false, false, false),
        "⇧↵" => ("enter", false, true, false),
        "^↵" | "⌘↵" => ("enter", true, false, false),
        "F2" => ("f2", false, false, false),
        "Space" => ("space", false, false, false),
        "Del" => ("delete", false, false, false),
        "Esc" => ("escape", false, false, false),
        "↑" => ("up", false, false, false),
        "↓" => ("down", false, false, false),
        "⇧↑" => ("up", false, true, false),
        "⇧↓" => ("down", false, true, false),
        "^⇧↑" | "⌘⇧↑" => ("up", true, true, false),
        "^⇧↓" | "⌘⇧↓" => ("down", true, true, false),
        "PgUp" => ("pageup", false, false, false),
        "PgDn" => ("pagedown", false, false, false),
        "Home" => ("home", false, false, false),
        "End" => ("end", false, false, false),
        "Tab" => ("tab", false, false, false),
        "⇧Tab" => ("tab", false, true, false),
        "^⇧Del" => ("delete", true, true, false),
        "⌘⇧⌫" => ("backspace", true, true, false),
        other => {
            let tail = other
                .strip_prefix('^')
                .or_else(|| other.strip_prefix('⌘'))
                .unwrap_or("");
            let key = match tail {
                "C" => "c",
                "T" => "t",
                "P" => "p",
                "S" => "s",
                "O" => "o",
                "U" => "u",
                "E" => "e",
                "G" => "g",
                "K" => "k",
                "N" => "n",
                "F" => "f",
                "A" => "a",
                "Z" => "z",
                "\\" => "\\",
                "1" => "1",
                "2" => "2",
                "3" => "3",
                "4" => "4",
                "5" => "5",
                "6" => "6",
                "7" => "7",
                "8" => "8",
                "9" => "9",
                _ => "",
            };
            (key, true, false, false)
        }
    }
}

#[test]
fn localized_keycap_adapts_command_modifier_on_macos() {
    assert_eq!(FOOTER_HINTS_DUAL[2].localized_keycap(false), "Ctrl+1~9");
    assert_eq!(FOOTER_HINTS_DUAL[2].localized_keycap(true), "Cmd+1~9");
    assert_eq!(FOOTER_HINTS_DUAL[3].localized_keycap(true), "Cmd+\\");
    assert_eq!(FOOTER_HINTS_DUAL[0].localized_keycap(true), "↵");
}

#[test]
fn counterexample_ctrl_t_maps_to_pin_to_screen_and_never_to_favorite_or_top_pin() {
    assert_eq!(
        resolve_panel_shortcut("t", true, false, false),
        Some(ShortcutAction::PinToScreen)
    );
    assert_eq!(
        resolve_panel_shortcut("p", true, false, false),
        Some(ShortcutAction::ToggleTopPin)
    );
    assert_eq!(
        resolve_panel_shortcut("s", true, false, false),
        Some(ShortcutAction::ToggleFavorite)
    );
    assert_eq!(ShortcutAction::PinToScreen.menu_badge(false), "^T");
    assert_eq!(ShortcutAction::PinToScreen.menu_badge(true), "⌘T");
    assert_eq!(ShortcutAction::ToggleTopPin.menu_badge(false), "^P");
    assert_eq!(ShortcutAction::ToggleTopPin.menu_badge(true), "⌘P");
    assert_eq!(ShortcutAction::ToggleFavorite.menu_badge(false), "^S");
    assert_eq!(ShortcutAction::ToggleFavorite.menu_badge(true), "⌘S");
}

#[test]
fn property_every_menu_badged_action_roundtrips_to_identical_shortcut_action() {
    let all_actions = [
        ShortcutAction::PasteOrAutofill,
        ShortcutAction::PastePlainOrPasswordOnly,
        ShortcutAction::CopyOnly,
        ShortcutAction::CopyOnlyAndDismiss,
        ShortcutAction::QuickPasteIndex(1),
        ShortcutAction::QuickPasteIndex(5),
        ShortcutAction::QuickPasteIndex(9),
        ShortcutAction::PinToScreen,
        ShortcutAction::ToggleTopPin,
        ShortcutAction::ToggleFavorite,
        ShortcutAction::CopyOcrText,
        ShortcutAction::PasteVaultUsername,
        ShortcutAction::EditContentOrVault,
        ShortcutAction::EditAlias,
        ShortcutAction::MoveToGroup,
        ShortcutAction::ToggleGroupFilter,
        ShortcutAction::NewVaultEntry,
        ShortcutAction::FocusSearch,
        ShortcutAction::ToggleBatchSelectAll,
        ShortcutAction::UndoDelete,
        ShortcutAction::ToggleCompactMode,
        ShortcutAction::ToggleSpacePreview,
        ShortcutAction::DeleteItem,
        ShortcutAction::ClearUnprotectedPrompt,
        ShortcutAction::HideOrClearSearch,
        ShortcutAction::MovePinnedUp,
        ShortcutAction::MovePinnedDown,
        ShortcutAction::ExtendSelectionUp,
        ShortcutAction::ExtendSelectionDown,
        ShortcutAction::SelectPrev,
        ShortcutAction::SelectNext,
        ShortcutAction::SelectPageUp,
        ShortcutAction::SelectPageDown,
        ShortcutAction::SelectFirst,
        ShortcutAction::SelectLast,
        ShortcutAction::NextFilterTab,
        ShortcutAction::PrevFilterTab,
    ];

    for is_cmd in [false, true] {
        for action in all_actions {
            let badge = action.menu_badge(is_cmd);
            assert!(!badge.is_empty());
            let (key, primary, shift, alt) = parse_badge_to_keystroke(badge);
            assert_eq!(
                resolve_panel_shortcut(key, primary, shift, alt),
                Some(action),
                "badge `{badge}` (is_cmd={is_cmd}) failed to round-trip back to {action:?}"
            );
        }
    }

    // Reject extra Shift or Alt modifiers on primary-only letter chords.
    for key in [
        "c", "t", "p", "s", "o", "u", "e", "m", "g", "k", "n", "f", "a", "z", "\\", "1", "9",
    ] {
        assert_eq!(resolve_panel_shortcut(key, false, false, false), None);
        assert_eq!(resolve_panel_shortcut(key, true, true, false), None);
        assert_eq!(resolve_panel_shortcut(key, true, false, true), None);
        assert_eq!(resolve_panel_shortcut(key, true, true, true), None);
        assert!(resolve_panel_shortcut(key, true, false, false).is_some());
        assert_eq!(
            resolve_panel_shortcut(&key.to_ascii_uppercase(), true, false, false),
            resolve_panel_shortcut(key, true, false, false)
        );
    }
}

#[test]
fn passive_overlay_classifier_routes_navigation_chords_and_type_to_search_without_swallowing_unrelated_keys()
 {
    assert_eq!(
        classify_passive_overlay_key("down", false, false, false, false),
        Some(PassivePanelKeyEvent::Action(ShortcutAction::SelectNext))
    );
    assert_eq!(
        classify_passive_overlay_key("enter", false, false, false, false),
        Some(PassivePanelKeyEvent::Action(
            ShortcutAction::PasteOrAutofill
        ))
    );
    assert_eq!(
        classify_passive_overlay_key("t", true, false, false, false),
        Some(PassivePanelKeyEvent::Action(ShortcutAction::PinToScreen))
    );
    assert_eq!(
        classify_passive_overlay_key("a", false, false, false, false),
        Some(PassivePanelKeyEvent::TypeToSearch('a'))
    );
    assert_eq!(
        classify_passive_overlay_key("a", false, true, false, false),
        Some(PassivePanelKeyEvent::TypeToSearch('A'))
    );
    assert_eq!(
        classify_passive_overlay_key("3", false, true, false, false),
        Some(PassivePanelKeyEvent::TypeToSearch('#'))
    );
    // Unmapped function keys, Alt combos, and Win/Meta combos pass through untouched.
    assert_eq!(
        classify_passive_overlay_key("f5", false, false, false, false),
        None
    );
    assert_eq!(
        classify_passive_overlay_key("tab", false, false, true, false),
        None
    );
    assert_eq!(
        classify_passive_overlay_key("v", false, false, false, true),
        None
    );
}

#[test]
fn counterexample_tab_and_ctrl_tab_cycle_filter_tabs_while_preserving_alt_and_super_tab() {
    for primary in [false, true] {
        assert_eq!(
            resolve_panel_shortcut("tab", primary, false, false),
            Some(ShortcutAction::NextFilterTab)
        );
        assert_eq!(
            resolve_panel_shortcut("Tab", primary, true, false),
            Some(ShortcutAction::PrevFilterTab)
        );
        assert_eq!(
            classify_passive_overlay_key("Tab", primary, false, false, false),
            Some(PassivePanelKeyEvent::Action(ShortcutAction::NextFilterTab))
        );
        assert_eq!(
            classify_passive_overlay_key("Tab", primary, true, false, false),
            Some(PassivePanelKeyEvent::Action(ShortcutAction::PrevFilterTab))
        );
        // `Alt+Tab` and `Super/Win+Tab` must never be intercepted by the panel.
        assert_eq!(resolve_panel_shortcut("tab", primary, false, true), None);
        assert_eq!(resolve_panel_shortcut("tab", primary, true, true), None);
        assert_eq!(
            classify_passive_overlay_key("tab", primary, false, false, true),
            None
        );
    }
    assert!(!ShortcutAction::NextFilterTab.yields_to_non_empty_focused_search());
    assert!(!ShortcutAction::PrevFilterTab.yields_to_non_empty_focused_search());
    assert!(!ShortcutAction::NextFilterTab.promotes_to_active_input());
    assert!(!ShortcutAction::PrevFilterTab.promotes_to_active_input());
}

#[test]
fn property_filter_tab_cycle_is_bijective_eight_step_ring_with_favorites_one_tab_away() {
    use crate::FilterTab;

    assert_eq!(FilterTab::All.next(), FilterTab::Favorites);
    assert_eq!(FilterTab::Favorites.prev(), FilterTab::All);

    for (expected_idx, &start) in FilterTab::ALL_FULL.iter().enumerate() {
        assert_eq!(start.index(), expected_idx);
        assert_eq!(start.next().prev(), start);
        assert_eq!(start.prev().next(), start);

        let mut cursor = start;
        for step in 0..FilterTab::ALL_FULL.len() {
            if step > 0 {
                assert_ne!(cursor, start, "premature cycle wrap at step {step}");
            }
            cursor = cursor.next();
        }
        assert_eq!(cursor, start);
    }

    let mut seed: u64 = 0xCB35_7AB5_2026_F117;
    let mut cursor = FilterTab::All;
    let mut net_steps: isize = 0;
    let ring_len = FilterTab::ALL_FULL.len() as isize;
    for _ in 0..512 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        if seed & 1 == 0 {
            cursor = cursor.next();
            net_steps = (net_steps + 1).rem_euclid(ring_len);
        } else {
            cursor = cursor.prev();
            net_steps = (net_steps - 1).rem_euclid(ring_len);
        }
        assert_eq!(cursor, FilterTab::ALL_FULL[net_steps as usize]);
    }
}

#[test]
fn counterexample_cmd_or_ctrl_enter_resolves_to_copy_only_and_dismiss_without_yielding_to_search() {
    for key in ["enter", "Enter", "return", "RETURN"] {
        assert_eq!(
            resolve_panel_shortcut(key, true, false, false),
            Some(ShortcutAction::CopyOnlyAndDismiss)
        );
        assert_eq!(
            classify_passive_overlay_key(key, true, false, false, false),
            Some(PassivePanelKeyEvent::Action(
                ShortcutAction::CopyOnlyAndDismiss
            ))
        );
    }
    assert_eq!(ShortcutAction::CopyOnlyAndDismiss.menu_badge(false), "^↵");
    assert_eq!(ShortcutAction::CopyOnlyAndDismiss.menu_badge(true), "⌘↵");
    assert_eq!(
        ShortcutAction::CopyOnlyAndDismiss.cheatsheet_label(false),
        "Ctrl+Enter"
    );
    assert_eq!(
        ShortcutAction::CopyOnlyAndDismiss.cheatsheet_label(true),
        "⌘Enter"
    );
    // Must execute directly from a focused non-empty search box and never steal OS focus
    // while the window is in passive-overlay mode.
    assert!(!ShortcutAction::CopyOnlyAndDismiss.yields_to_non_empty_focused_search());
    assert!(!ShortcutAction::CopyOnlyAndDismiss.promotes_to_active_input());
    // Ctrl/Cmd+C remains distinct and still yields to non-empty focused search inputs.
    assert!(ShortcutAction::CopyOnly.yields_to_non_empty_focused_search());
}

#[test]
fn property_enter_modifier_matrix_separates_paste_plain_copy_dismiss_and_rejects_extra_mods() {
    for key in ["enter", "return", "ENTER", "Return"] {
        for primary in [false, true] {
            for shift in [false, true] {
                for alt in [false, true] {
                    let expected = match (primary, shift, alt) {
                        (false, false, false) => Some(ShortcutAction::PasteOrAutofill),
                        (false, true, false) => Some(ShortcutAction::PastePlainOrPasswordOnly),
                        (true, false, false) => Some(ShortcutAction::CopyOnlyAndDismiss),
                        _ => None,
                    };
                    assert_eq!(
                        resolve_panel_shortcut(key, primary, shift, alt),
                        expected,
                        "unexpected Enter mapping for key={key} primary={primary} shift={shift} alt={alt}"
                    );
                    // Meta/Super+Enter must always pass through untouched in passive overlay.
                    assert_eq!(
                        classify_passive_overlay_key(key, primary, shift, alt, true),
                        None
                    );
                }
            }
        }
    }
}

#[test]
fn property_passive_panel_key_event_u64_codec_is_lossless_bijection() {
    let all_unit_actions = [
        ShortcutAction::PasteOrAutofill,
        ShortcutAction::PastePlainOrPasswordOnly,
        ShortcutAction::CopyOnly,
        ShortcutAction::CopyOnlyAndDismiss,
        ShortcutAction::PinToScreen,
        ShortcutAction::ToggleTopPin,
        ShortcutAction::ToggleFavorite,
        ShortcutAction::CopyOcrText,
        ShortcutAction::PasteVaultUsername,
        ShortcutAction::EditContentOrVault,
        ShortcutAction::EditAlias,
        ShortcutAction::MoveToGroup,
        ShortcutAction::ToggleGroupFilter,
        ShortcutAction::NewVaultEntry,
        ShortcutAction::FocusSearch,
        ShortcutAction::ToggleBatchSelectAll,
        ShortcutAction::UndoDelete,
        ShortcutAction::ToggleCompactMode,
        ShortcutAction::ToggleSpacePreview,
        ShortcutAction::DeleteItem,
        ShortcutAction::BackspaceDelete,
        ShortcutAction::ForceDeleteItem,
        ShortcutAction::ClearUnprotectedPrompt,
        ShortcutAction::HideOrClearSearch,
        ShortcutAction::MovePinnedUp,
        ShortcutAction::MovePinnedDown,
        ShortcutAction::ExtendSelectionUp,
        ShortcutAction::ExtendSelectionDown,
        ShortcutAction::SelectPrev,
        ShortcutAction::SelectNext,
        ShortcutAction::SelectPageUp,
        ShortcutAction::SelectPageDown,
        ShortcutAction::SelectFirst,
        ShortcutAction::SelectLast,
        ShortcutAction::NextFilterTab,
        ShortcutAction::PrevFilterTab,
    ];

    let mut seen_encoded = std::collections::HashSet::new();
    for action in all_unit_actions {
        let ev = PassivePanelKeyEvent::Action(action);
        let encoded = ev.to_non_zero_u64();
        assert_ne!(encoded, 0);
        assert!(seen_encoded.insert(encoded));
        assert_eq!(PassivePanelKeyEvent::from_non_zero_u64(encoded), Some(ev));
    }

    for idx in 0..=9u8 {
        let ev = PassivePanelKeyEvent::Action(ShortcutAction::QuickPasteIndex(idx));
        let encoded = ev.to_non_zero_u64();
        assert_ne!(encoded, 0);
        assert!(seen_encoded.insert(encoded));
        assert_eq!(PassivePanelKeyEvent::from_non_zero_u64(encoded), Some(ev));
    }

    for ch in ['a', 'Z', '0', '/', '中', 'Й', '🚀'] {
        let ev = PassivePanelKeyEvent::TypeToSearch(ch);
        let encoded = ev.to_non_zero_u64();
        assert_ne!(encoded, 0);
        assert!(seen_encoded.insert(encoded));
        assert_eq!(PassivePanelKeyEvent::from_non_zero_u64(encoded), Some(ev));
    }

    for ev in [
        PassivePanelKeyEvent::TextInputHandoff,
        PassivePanelKeyEvent::TextInputSettled,
    ] {
        let encoded = ev.to_non_zero_u64();
        assert_ne!(encoded, 0);
        assert!(seen_encoded.insert(encoded));
        assert_eq!(PassivePanelKeyEvent::from_non_zero_u64(encoded), Some(ev));
    }
    assert_eq!(PassivePanelKeyEvent::from_non_zero_u64(4u64 << 32), None);
    // Zero and invalid tags/payloads must decode cleanly to None without panicking.
    assert_eq!(PassivePanelKeyEvent::from_non_zero_u64(0), None);
    assert_eq!(PassivePanelKeyEvent::from_non_zero_u64(u64::MAX), None);
    assert_eq!(PassivePanelKeyEvent::from_non_zero_u64(1u64 << 32), None);
    assert_eq!(
        PassivePanelKeyEvent::from_non_zero_u64((3u64 << 32) | 0xD800),
        None
    );
}

#[test]
fn property_shortcut_specs_table_is_unique_and_complete() {
    let mut seen_actions = std::collections::HashSet::new();
    let mut seen_codes = std::collections::HashSet::new();
    for spec in SHORTCUT_SPECS {
        assert!(
            seen_actions.insert(spec.action),
            "duplicate ShortcutAction in SHORTCUT_SPECS: {:?}",
            spec.action
        );
        assert_ne!(spec.wire_code, 0, "wire_code 0 is reserved");
        assert!(
            seen_codes.insert(spec.wire_code),
            "duplicate wire_code {} in SHORTCUT_SPECS",
            spec.wire_code
        );
        assert!(!spec.badge_cmd.is_empty());
        assert!(!spec.badge_ctrl.is_empty());
        assert!(!spec.cheatsheet_cmd.is_empty());
        assert!(!spec.cheatsheet_ctrl.is_empty());
        assert_eq!(spec.action.menu_badge(true), spec.badge_cmd);
        assert_eq!(spec.action.menu_badge(false), spec.badge_ctrl);
        assert_eq!(spec.action.cheatsheet_label(true), spec.cheatsheet_cmd);
        assert_eq!(spec.action.cheatsheet_label(false), spec.cheatsheet_ctrl);
        assert_eq!(
            spec.action.yields_to_non_empty_focused_search(),
            spec.yields_to_non_empty_search
        );
        assert_eq!(
            spec.action.promotes_to_active_input(),
            spec.promotes_to_active_input
        );
        let encoded = PassivePanelKeyEvent::Action(spec.action).to_non_zero_u64();
        assert_eq!(
            PassivePanelKeyEvent::from_non_zero_u64(encoded),
            Some(PassivePanelKeyEvent::Action(spec.action))
        );
    }
}

#[test]
fn cheatsheet_combines_related_actions_and_keeps_contextual_keys_out() {
    for cmd in [false, true] {
        let entries = ShortcutAction::cheatsheet(cmd);
        for expected in [
            (
                cheatsheet_enter_pair_label(),
                "settings.general.cheatsheet_enter",
            ),
            (
                cheatsheet_quick_paste_range_label(cmd),
                "settings.general.cheatsheet_1_9",
            ),
            (
                ShortcutAction::CopyOnly.cheatsheet_label(cmd),
                "settings.general.cheatsheet_copy_only",
            ),
        ] {
            assert!(entries.contains(&expected));
        }
        let mut descriptions = std::collections::HashSet::new();
        for &(keys, id) in entries {
            assert!(descriptions.insert(id), "duplicate {id}");
            assert_ne!(keys, ShortcutAction::CopyOcrText.cheatsheet_label(cmd));
            assert_ne!(keys, ShortcutAction::SelectNext.cheatsheet_label(cmd));
        }
    }
}

#[test]
fn editor_chords_do_not_change_panel_enter() {
    assert_eq!(
        resolve_panel_shortcut("enter", true, false, false),
        Some(ShortcutAction::CopyOnlyAndDismiss)
    );
    assert_eq!(EditorShortcut::resolve("enter", false, true), None);
    assert_eq!(EditorShortcut::resolve("return", true, false), None);
    assert_eq!(
        EditorShortcut::resolve("enter", true, false),
        Some(EditorShortcut::Save)
    );
    assert_eq!(
        EditorShortcut::resolve("enter", true, true),
        Some(EditorShortcut::SaveAndPaste)
    );
}
