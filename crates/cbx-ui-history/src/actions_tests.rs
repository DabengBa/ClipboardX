use super::*;

#[test]
fn fallback_search_delay_is_immediate_for_clear_and_60ms_for_non_empty() {
    assert_eq!(search_debounce_delay_ms(""), 0);
    assert_eq!(search_debounce_delay_ms("r"), 60);
    assert_eq!(search_debounce_delay_ms("rust"), 60);
}

#[test]
fn undo_shortcut_respects_subform_and_active_search_input() {
    assert!(!should_handle_undo_shortcut(true, false, true, true));
    assert!(!should_handle_undo_shortcut(false, true, false, true));
    assert!(!should_handle_undo_shortcut(false, false, true, false));
    assert!(should_handle_undo_shortcut(false, false, false, true));
    assert!(should_handle_undo_shortcut(false, true, true, true));
}

#[test]
fn counterexample_ctrl_t_routes_to_pin_to_screen_instead_of_hiding_item_into_favorites() {
    assert_eq!(
        resolve_panel_shortcut("t", true, false, false),
        Some(ShortcutAction::PinToScreen),
    );
    assert_eq!(
        resolve_panel_shortcut("p", true, false, false),
        Some(ShortcutAction::ToggleTopPin),
    );
    assert_eq!(
        resolve_panel_shortcut("s", true, false, false),
        Some(ShortcutAction::ToggleFavorite),
    );
    assert_eq!(
        resolve_panel_shortcut("c", true, false, false),
        Some(ShortcutAction::CopyOnly),
    );
}

#[test]
fn property_search_yield_guard_preserves_typing_when_search_non_empty() {
    for action in [
        ShortcutAction::CopyOnly,
        ShortcutAction::ToggleBatchSelectAll,
        ShortcutAction::UndoDelete,
        ShortcutAction::ToggleSpacePreview,
        ShortcutAction::DeleteItem,
        ShortcutAction::BackspaceDelete,
        ShortcutAction::SelectFirst,
        ShortcutAction::SelectLast,
    ] {
        assert!(action.yields_to_non_empty_focused_search());
    }
    for action in [
        ShortcutAction::PinToScreen,
        ShortcutAction::ToggleTopPin,
        ShortcutAction::ToggleFavorite,
        ShortcutAction::PasteOrAutofill,
        ShortcutAction::ToggleCompactMode,
        ShortcutAction::QuickPasteIndex(1),
    ] {
        assert!(!action.yields_to_non_empty_focused_search());
    }
}

#[test]
fn counterexample_cjk_ime_and_modifier_chords_never_trigger_type_to_search() {
    assert_eq!(
        extract_type_to_search_char("a", Some("a"), false, false, false, true),
        None
    );
    assert_eq!(
        extract_type_to_search_char("c", Some("c"), true, false, false, false),
        None
    );
    assert_eq!(
        extract_type_to_search_char("v", Some("v"), false, true, false, false),
        None
    );
    assert_eq!(
        extract_type_to_search_char("f", Some("f"), false, false, true, false),
        None
    );
    // Space stays reserved for ToggleSpacePreview; named navigation keys never type text.
    assert_eq!(
        extract_type_to_search_char("space", Some(" "), false, false, false, false),
        None
    );
    assert_eq!(
        extract_type_to_search_char("enter", None, false, false, false, false),
        None
    );
    assert_eq!(
        extract_type_to_search_char("escape", None, false, false, false, false),
        None
    );
    assert_eq!(
        extract_type_to_search_char("a", Some("A"), false, false, false, false),
        Some('A')
    );
    assert_eq!(
        extract_type_to_search_char("3", Some("#"), false, false, false, false),
        Some('#')
    );
}

#[test]
fn property_extract_type_to_search_char_respects_modifiers_ime_and_printable_chars() {
    for ch in ['a', 'Z', '0', '9', '#', ':', '-', '/', '.', '中'] {
        let s = ch.to_string();
        assert_eq!(
            extract_type_to_search_char(&s, Some(&s), false, false, false, false),
            Some(ch)
        );
        for (ctrl, alt, plat, ime) in [
            (true, false, false, false),
            (false, true, false, false),
            (false, false, true, false),
            (false, false, false, true),
        ] {
            assert_eq!(
                extract_type_to_search_char(&s, Some(&s), ctrl, alt, plat, ime),
                None
            );
        }
    }
}
