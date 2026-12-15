//! Single Source of Truth (SSOT) in-panel keyboard action registry, keystroke resolver,
//! context-menu shortcut badges, settings cheat-sheet labels, and footer keycap legends.

use serde::{Deserialize, Serialize};

/// Canonical in-panel keyboard actions shared across GPUI key dispatch, passive-overlay
/// key routing, context-menu shortcut badges, settings cheat-sheets, and footer legends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ShortcutAction {
    PasteOrAutofill,
    PastePlainOrPasswordOnly,
    CopyOnly,
    CopyOnlyAndDismiss,
    QuickPasteIndex(u8),
    PinToScreen,
    ToggleTopPin,
    ToggleFavorite,
    CopyOcrText,
    PasteVaultUsername,
    EditContentOrVault,
    EditAlias,
    MoveToGroup,
    ToggleGroupFilter,
    NewVaultEntry,
    FocusSearch,
    ToggleBatchSelectAll,
    UndoDelete,
    ToggleCompactMode,
    ToggleSpacePreview,
    DeleteItem,
    BackspaceDelete,
    ForceDeleteItem,
    ClearUnpinnedPrompt,
    HideOrClearSearch,
    MovePinnedUp,
    MovePinnedDown,
    ExtendSelectionUp,
    ExtendSelectionDown,
    SelectPrev,
    SelectNext,
    SelectPageUp,
    SelectPageDown,
    SelectFirst,
    SelectLast,
    NextFilterTab,
    PrevFilterTab,
}

impl ShortcutAction {
    /// Returns the compact context-menu badge (`"^T"` / `"⌘T"`, `"↵"`, `"F2"`, `"Del"`)
    /// guaranteed to match [`resolve_panel_shortcut`].
    pub const fn menu_badge(self, primary_is_command: bool) -> &'static str {
        match (self, primary_is_command) {
            (Self::PasteOrAutofill, _) => "↵",
            (Self::PastePlainOrPasswordOnly, _) => "⇧↵",
            (Self::CopyOnly, true) => "⌘C",
            (Self::CopyOnly, false) => "^C",
            (Self::CopyOnlyAndDismiss, true) => "⌘↵",
            (Self::CopyOnlyAndDismiss, false) => "^↵",
            (Self::QuickPasteIndex(1), true) => "⌘1",
            (Self::QuickPasteIndex(1), false) => "^1",
            (Self::QuickPasteIndex(2), true) => "⌘2",
            (Self::QuickPasteIndex(2), false) => "^2",
            (Self::QuickPasteIndex(3), true) => "⌘3",
            (Self::QuickPasteIndex(3), false) => "^3",
            (Self::QuickPasteIndex(4), true) => "⌘4",
            (Self::QuickPasteIndex(4), false) => "^4",
            (Self::QuickPasteIndex(5), true) => "⌘5",
            (Self::QuickPasteIndex(5), false) => "^5",
            (Self::QuickPasteIndex(6), true) => "⌘6",
            (Self::QuickPasteIndex(6), false) => "^6",
            (Self::QuickPasteIndex(7), true) => "⌘7",
            (Self::QuickPasteIndex(7), false) => "^7",
            (Self::QuickPasteIndex(8), true) => "⌘8",
            (Self::QuickPasteIndex(8), false) => "^8",
            (Self::QuickPasteIndex(9), true) => "⌘9",
            (Self::QuickPasteIndex(9), false) => "^9",
            (Self::QuickPasteIndex(_), _) => "",
            (Self::PinToScreen, true) => "⌘T",
            (Self::PinToScreen, false) => "^T",
            (Self::ToggleTopPin, true) => "⌘P",
            (Self::ToggleTopPin, false) => "^P",
            (Self::ToggleFavorite, true) => "⌘S",
            (Self::ToggleFavorite, false) => "^S",
            (Self::CopyOcrText, true) => "⌘O",
            (Self::CopyOcrText, false) => "^O",
            (Self::PasteVaultUsername, true) => "⌘U",
            (Self::PasteVaultUsername, false) => "^U",
            (Self::EditContentOrVault, true) => "⌘E",
            (Self::EditContentOrVault, false) => "^E",
            (Self::EditAlias, _) => "F2",
            (Self::MoveToGroup, true) => "⌘G",
            (Self::MoveToGroup, false) => "^G",
            (Self::ToggleGroupFilter, true) => "⌘K",
            (Self::ToggleGroupFilter, false) => "^K",
            (Self::NewVaultEntry, true) => "⌘N",
            (Self::NewVaultEntry, false) => "^N",
            (Self::FocusSearch, true) => "⌘F",
            (Self::FocusSearch, false) => "^F",
            (Self::ToggleBatchSelectAll, true) => "⌘A",
            (Self::ToggleBatchSelectAll, false) => "^A",
            (Self::UndoDelete, true) => "⌘Z",
            (Self::UndoDelete, false) => "^Z",
            (Self::ToggleCompactMode, true) => "⌘\\",
            (Self::ToggleCompactMode, false) => "^\\",
            (Self::ToggleSpacePreview, _) => "Space",
            (Self::DeleteItem | Self::BackspaceDelete | Self::ForceDeleteItem, _) => "Del",
            (Self::ClearUnpinnedPrompt, true) => "⌘⇧⌫",
            (Self::ClearUnpinnedPrompt, false) => "^⇧Del",
            (Self::HideOrClearSearch, _) => "Esc",
            (Self::MovePinnedUp, true) => "⌘⇧↑",
            (Self::MovePinnedUp, false) => "^⇧↑",
            (Self::MovePinnedDown, true) => "⌘⇧↓",
            (Self::MovePinnedDown, false) => "^⇧↓",
            (Self::ExtendSelectionUp, _) => "⇧↑",
            (Self::ExtendSelectionDown, _) => "⇧↓",
            (Self::SelectPrev, _) => "↑",
            (Self::SelectNext, _) => "↓",
            (Self::SelectPageUp, _) => "PgUp",
            (Self::SelectPageDown, _) => "PgDn",
            (Self::SelectFirst, _) => "Home",
            (Self::SelectLast, _) => "End",
            (Self::NextFilterTab, _) => "Tab",
            (Self::PrevFilterTab, _) => "⇧Tab",
        }
    }

    /// Returns the human-readable Settings cheat-sheet keycap label for this action.
    pub const fn cheatsheet_label(self, primary_is_command: bool) -> &'static str {
        match (self, primary_is_command) {
            (Self::CopyOnly, true) => "⌘C",
            (Self::CopyOnly, false) => "Ctrl+C",
            (Self::CopyOnlyAndDismiss, true) => "⌘Enter",
            (Self::CopyOnlyAndDismiss, false) => "Ctrl+Enter",
            (Self::PinToScreen, true) => "⌘T",
            (Self::PinToScreen, false) => "Ctrl+T",
            (Self::ToggleTopPin, true) => "⌘P",
            (Self::ToggleTopPin, false) => "Ctrl+P",
            (Self::ToggleFavorite, true) => "⌘S",
            (Self::ToggleFavorite, false) => "Ctrl+S",
            (Self::EditContentOrVault, true) => "⌘E",
            (Self::EditContentOrVault, false) => "Ctrl+E",
            (Self::MoveToGroup, true) => "⌘G",
            (Self::MoveToGroup, false) => "Ctrl+G",
            (Self::ToggleGroupFilter, true) => "⌘K",
            (Self::ToggleGroupFilter, false) => "Ctrl+K",
            (Self::NewVaultEntry, true) => "⌘N",
            (Self::NewVaultEntry, false) => "Ctrl+N",
            (Self::FocusSearch, true) => "⌘F",
            (Self::FocusSearch, false) => "Ctrl+F",
            (Self::ToggleBatchSelectAll, true) => "⌘A",
            (Self::ToggleBatchSelectAll, false) => "Ctrl+A",
            (Self::UndoDelete, true) => "⌘Z",
            (Self::UndoDelete, false) => "Ctrl+Z",
            (Self::ToggleCompactMode, true) => "⌘\\",
            (Self::ToggleCompactMode, false) => "Ctrl+\\",
            (Self::ToggleSpacePreview, _) => "Space",
            (Self::HideOrClearSearch, _) => "Esc",
            (Self::PasteOrAutofill, _) => "Enter",
            (Self::PastePlainOrPasswordOnly, _) => "Shift+Enter",
            (Self::NextFilterTab, _) => "Tab",
            (Self::PrevFilterTab, _) => "Shift+Tab",
            _ => self.menu_badge(primary_is_command),
        }
    }

    /// Returns `true` when this shortcut must yield to native text-editing keys whenever the
    /// search input is actively focused with a non-empty query.
    pub const fn yields_to_non_empty_focused_search(self) -> bool {
        matches!(
            self,
            Self::CopyOnly
                | Self::ToggleBatchSelectAll
                | Self::UndoDelete
                | Self::ToggleSpacePreview
                | Self::DeleteItem
                | Self::BackspaceDelete
                | Self::SelectFirst
                | Self::SelectLast
        )
    }

    /// Returns `true` when executing this action requires promoting the main window from
    /// non-activating passive overlay mode into foreground active-input mode for text/IME editing.
    pub const fn promotes_to_active_input(self) -> bool {
        matches!(
            self,
            Self::EditContentOrVault
                | Self::EditAlias
                | Self::MoveToGroup
                | Self::ToggleGroupFilter
                | Self::NewVaultEntry
                | Self::FocusSearch
                | Self::ClearUnpinnedPrompt
        )
    }
}

/// Keystroke routed from a low-level passive-overlay keyboard hook while the floating history
/// panel is visible without stealing external OS foreground activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassivePanelKeyEvent {
    /// Dispatches a canonical in-panel navigation or command shortcut.
    Action(ShortcutAction),
    /// Promotes the panel into active-input mode, focuses the search box, and appends `char`.
    TypeToSearch(char),
}

impl PassivePanelKeyEvent {
    const TAG_ACTION: u64 = 1;
    const TAG_QUICK_PASTE: u64 = 2;
    const TAG_TYPE_TO_SEARCH: u64 = 3;

    /// Losslessly encodes `self` into a non-zero `u64` for lock-free atomic ring buffers (`0` is
    /// reserved for empty slots).
    pub const fn to_non_zero_u64(self) -> u64 {
        match self {
            Self::TypeToSearch(ch) => (Self::TAG_TYPE_TO_SEARCH << 32) | (ch as u32 as u64),
            Self::Action(ShortcutAction::QuickPasteIndex(idx)) => {
                (Self::TAG_QUICK_PASTE << 32) | (idx as u64)
            }
            Self::Action(action) => {
                let code: u64 = match action {
                    ShortcutAction::PasteOrAutofill => 1,
                    ShortcutAction::PastePlainOrPasswordOnly => 2,
                    ShortcutAction::CopyOnly => 3,
                    ShortcutAction::CopyOnlyAndDismiss => 4,
                    ShortcutAction::QuickPasteIndex(_) => 0,
                    ShortcutAction::PinToScreen => 5,
                    ShortcutAction::ToggleTopPin => 6,
                    ShortcutAction::ToggleFavorite => 7,
                    ShortcutAction::CopyOcrText => 8,
                    ShortcutAction::PasteVaultUsername => 9,
                    ShortcutAction::EditContentOrVault => 10,
                    ShortcutAction::EditAlias => 11,
                    ShortcutAction::MoveToGroup => 12,
                    ShortcutAction::ToggleGroupFilter => 13,
                    ShortcutAction::NewVaultEntry => 14,
                    ShortcutAction::FocusSearch => 15,
                    ShortcutAction::ToggleBatchSelectAll => 16,
                    ShortcutAction::UndoDelete => 17,
                    ShortcutAction::ToggleCompactMode => 18,
                    ShortcutAction::ToggleSpacePreview => 19,
                    ShortcutAction::DeleteItem => 20,
                    ShortcutAction::BackspaceDelete => 21,
                    ShortcutAction::ForceDeleteItem => 22,
                    ShortcutAction::ClearUnpinnedPrompt => 23,
                    ShortcutAction::HideOrClearSearch => 24,
                    ShortcutAction::MovePinnedUp => 25,
                    ShortcutAction::MovePinnedDown => 26,
                    ShortcutAction::ExtendSelectionUp => 27,
                    ShortcutAction::ExtendSelectionDown => 28,
                    ShortcutAction::SelectPrev => 29,
                    ShortcutAction::SelectNext => 30,
                    ShortcutAction::SelectPageUp => 31,
                    ShortcutAction::SelectPageDown => 32,
                    ShortcutAction::SelectFirst => 33,
                    ShortcutAction::SelectLast => 34,
                    ShortcutAction::NextFilterTab => 35,
                    ShortcutAction::PrevFilterTab => 36,
                };
                (Self::TAG_ACTION << 32) | code
            }
        }
    }

    /// Decodes a non-zero `u64` produced by [`Self::to_non_zero_u64`].
    pub const fn from_non_zero_u64(raw: u64) -> Option<Self> {
        let tag = raw >> 32;
        let payload = (raw & 0xFFFF_FFFF) as u32;
        match tag {
            Self::TAG_TYPE_TO_SEARCH => match char::from_u32(payload) {
                Some(ch) => Some(Self::TypeToSearch(ch)),
                None => None,
            },
            Self::TAG_QUICK_PASTE => {
                if payload <= u8::MAX as u32 {
                    Some(Self::Action(ShortcutAction::QuickPasteIndex(payload as u8)))
                } else {
                    None
                }
            }
            Self::TAG_ACTION => {
                let action = match payload {
                    1 => ShortcutAction::PasteOrAutofill,
                    2 => ShortcutAction::PastePlainOrPasswordOnly,
                    3 => ShortcutAction::CopyOnly,
                    4 => ShortcutAction::CopyOnlyAndDismiss,
                    5 => ShortcutAction::PinToScreen,
                    6 => ShortcutAction::ToggleTopPin,
                    7 => ShortcutAction::ToggleFavorite,
                    8 => ShortcutAction::CopyOcrText,
                    9 => ShortcutAction::PasteVaultUsername,
                    10 => ShortcutAction::EditContentOrVault,
                    11 => ShortcutAction::EditAlias,
                    12 => ShortcutAction::MoveToGroup,
                    13 => ShortcutAction::ToggleGroupFilter,
                    14 => ShortcutAction::NewVaultEntry,
                    15 => ShortcutAction::FocusSearch,
                    16 => ShortcutAction::ToggleBatchSelectAll,
                    17 => ShortcutAction::UndoDelete,
                    18 => ShortcutAction::ToggleCompactMode,
                    19 => ShortcutAction::ToggleSpacePreview,
                    20 => ShortcutAction::DeleteItem,
                    21 => ShortcutAction::BackspaceDelete,
                    22 => ShortcutAction::ForceDeleteItem,
                    23 => ShortcutAction::ClearUnpinnedPrompt,
                    24 => ShortcutAction::HideOrClearSearch,
                    25 => ShortcutAction::MovePinnedUp,
                    26 => ShortcutAction::MovePinnedDown,
                    27 => ShortcutAction::ExtendSelectionUp,
                    28 => ShortcutAction::ExtendSelectionDown,
                    29 => ShortcutAction::SelectPrev,
                    30 => ShortcutAction::SelectNext,
                    31 => ShortcutAction::SelectPageUp,
                    32 => ShortcutAction::SelectPageDown,
                    33 => ShortcutAction::SelectFirst,
                    34 => ShortcutAction::SelectLast,
                    35 => ShortcutAction::NextFilterTab,
                    36 => ShortcutAction::PrevFilterTab,
                    _ => return None,
                };
                Some(Self::Action(action))
            }
            _ => None,
        }
    }
}

fn shifted_us_printable_char(base: char, shift: bool) -> Option<char> {
    if base.is_ascii_alphabetic() {
        return Some(if shift {
            base.to_ascii_uppercase()
        } else {
            base.to_ascii_lowercase()
        });
    }
    Some(match (base, shift) {
        ('0'..='9', false) => base,
        ('1', true) => '!',
        ('2', true) => '@',
        ('3', true) => '#',
        ('4', true) => '$',
        ('5', true) => '%',
        ('6', true) => '^',
        ('7', true) => '&',
        ('8', true) => '*',
        ('9', true) => '(',
        ('0', true) => ')',
        ('-', false) => '-',
        ('-', true) => '_',
        ('=', false) => '=',
        ('=', true) => '+',
        ('[', false) => '[',
        ('[', true) => '{',
        (']', false) => ']',
        (']', true) => '}',
        ('\\', false) => '\\',
        ('\\', true) => '|',
        (';', false) => ';',
        (';', true) => ':',
        ('\'', false) => '\'',
        ('\'', true) => '"',
        (',', false) => ',',
        (',', true) => '<',
        ('.', false) => '.',
        ('.', true) => '>',
        ('/', false) => '/',
        ('/', true) => '?',
        ('`', false) => '`',
        ('`', true) => '~',
        _ => return None,
    })
}

/// Classifies a normalized key token observed while the history panel is in non-activating
/// passive-overlay mode into either an in-panel [`ShortcutAction`] or a type-to-search character,
/// returning `None` for unrelated system/function keys so they pass through untouched.
pub fn classify_passive_overlay_key(
    key: &str,
    primary_modifier: bool,
    shift: bool,
    alt: bool,
    meta: bool,
) -> Option<PassivePanelKeyEvent> {
    if meta {
        return None;
    }
    if let Some(action) = resolve_panel_shortcut(key, primary_modifier, shift, alt) {
        return Some(PassivePanelKeyEvent::Action(action));
    }
    if primary_modifier || alt {
        return None;
    }
    let trimmed = key.trim();
    if trimmed.len() == 1
        && let Some(raw) = trimmed.chars().next()
        && let Some(ch) = shifted_us_printable_char(raw, shift)
    {
        return Some(PassivePanelKeyEvent::TypeToSearch(ch));
    }
    None
}

/// Combined cheat-sheet keycap label for quick-paste slots `1..=9`.
pub const fn cheatsheet_quick_paste_range_label(primary_is_command: bool) -> &'static str {
    if primary_is_command {
        "⌘1 ~ ⌘9"
    } else {
        "Ctrl+1 ~ 9"
    }
}

/// Combined cheat-sheet keycap label for `Enter` and `Shift+Enter`.
pub const fn cheatsheet_enter_pair_label() -> &'static str {
    "Enter / Shift+Enter"
}

/// Combined cheat-sheet keycap label for top-pin (`Ctrl/Cmd+P`) and favorite (`Ctrl/Cmd+S`).
pub const fn cheatsheet_pin_and_favorite_label(primary_is_command: bool) -> &'static str {
    if primary_is_command {
        "⌘P / ⌘S"
    } else {
        "Ctrl+P / Ctrl+S"
    }
}

/// Combined cheat-sheet keycap label for forward/backward filter-tab cycling (`Tab` / `Shift+Tab`).
pub const fn cheatsheet_filter_tab_cycle_label() -> &'static str {
    "Tab / Shift+Tab"
}

/// Combined cheat-sheet keycap label for content/vault edit (`Ctrl/Cmd+E`) and alias rename (`F2`).
pub const fn cheatsheet_edit_content_and_alias_label(primary_is_command: bool) -> &'static str {
    if primary_is_command {
        "⌘E / F2"
    } else {
        "Ctrl+E / F2"
    }
}

/// Combined cheat-sheet keycap label for group assignment (`Ctrl/Cmd+G`) and group filter (`Ctrl/Cmd+K`).
pub const fn cheatsheet_group_assign_and_filter_label(primary_is_command: bool) -> &'static str {
    if primary_is_command {
        "⌘G / ⌘K"
    } else {
        "Ctrl+G / Ctrl+K"
    }
}

/// Combined cheat-sheet keycap label for delete (`Del`) and undo last delete (`Ctrl/Cmd+Z`).
pub const fn cheatsheet_delete_and_undo_label(primary_is_command: bool) -> &'static str {
    if primary_is_command {
        "Del / ⌘Z"
    } else {
        "Del / Ctrl+Z"
    }
}

/// Combined cheat-sheet keycap label for search focus (`Ctrl/Cmd+F`) and compact toggle (`Ctrl/Cmd+\`).
pub const fn cheatsheet_search_and_compact_label(primary_is_command: bool) -> &'static str {
    if primary_is_command {
        "⌘F / ⌘\\"
    } else {
        "Ctrl+F / Ctrl+\\"
    }
}

/// Resolves an normalized key name and modifier state into its canonical [`ShortcutAction`].
///
/// Modifier discipline:
/// - Single-letter primary chords (`T`, `P`, `S`, `C`, `O`, `U`, `E`, `M`, `G`, `K`, `N`, `F`,
///   `A`, `Z`, `\\`, `1..=9`) strictly require `primary_modifier && !shift && !alt`.
pub fn resolve_panel_shortcut(
    key: &str,
    primary_modifier: bool,
    shift: bool,
    alt: bool,
) -> Option<ShortcutAction> {
    let k = key.trim();
    if k.is_empty() {
        return None;
    }

    if k.eq_ignore_ascii_case("escape") || k.eq_ignore_ascii_case("esc") {
        return (!primary_modifier && !shift && !alt).then_some(ShortcutAction::HideOrClearSearch);
    }
    if k.eq_ignore_ascii_case("enter") || k.eq_ignore_ascii_case("return") {
        if primary_modifier && !shift && !alt {
            return Some(ShortcutAction::CopyOnlyAndDismiss);
        }
        if !primary_modifier && !alt {
            return Some(if shift {
                ShortcutAction::PastePlainOrPasswordOnly
            } else {
                ShortcutAction::PasteOrAutofill
            });
        }
        return None;
    }
    if k.eq_ignore_ascii_case("up") || k.eq_ignore_ascii_case("arrowup") {
        if primary_modifier && shift && !alt {
            return Some(ShortcutAction::MovePinnedUp);
        }
        if !primary_modifier && shift && !alt {
            return Some(ShortcutAction::ExtendSelectionUp);
        }
        if !primary_modifier && !shift && !alt {
            return Some(ShortcutAction::SelectPrev);
        }
        return None;
    }
    if k.eq_ignore_ascii_case("down") || k.eq_ignore_ascii_case("arrowdown") {
        if primary_modifier && shift && !alt {
            return Some(ShortcutAction::MovePinnedDown);
        }
        if !primary_modifier && shift && !alt {
            return Some(ShortcutAction::ExtendSelectionDown);
        }
        if !primary_modifier && !shift && !alt {
            return Some(ShortcutAction::SelectNext);
        }
        return None;
    }
    if k.eq_ignore_ascii_case("pageup") {
        return (!primary_modifier && !shift && !alt).then_some(ShortcutAction::SelectPageUp);
    }
    if k.eq_ignore_ascii_case("pagedown") {
        return (!primary_modifier && !shift && !alt).then_some(ShortcutAction::SelectPageDown);
    }
    if k.eq_ignore_ascii_case("home") {
        return (!primary_modifier && !shift && !alt).then_some(ShortcutAction::SelectFirst);
    }
    if k.eq_ignore_ascii_case("end") {
        return (!primary_modifier && !shift && !alt).then_some(ShortcutAction::SelectLast);
    }
    if (key == " " || k.eq_ignore_ascii_case("space")) && !primary_modifier && !alt {
        return Some(ShortcutAction::ToggleSpacePreview);
    }
    if k.eq_ignore_ascii_case("f2") {
        return (!primary_modifier && !shift && !alt).then_some(ShortcutAction::EditAlias);
    }
    if k.eq_ignore_ascii_case("tab") {
        if !alt {
            return Some(if shift {
                ShortcutAction::PrevFilterTab
            } else {
                ShortcutAction::NextFilterTab
            });
        }
        return None;
    }
    if k.eq_ignore_ascii_case("delete") {
        if primary_modifier || alt {
            return Some(if shift {
                ShortcutAction::ClearUnpinnedPrompt
            } else {
                ShortcutAction::ForceDeleteItem
            });
        }
        return (!shift).then_some(ShortcutAction::DeleteItem);
    }
    if k.eq_ignore_ascii_case("backspace") {
        if primary_modifier || alt {
            return Some(if shift {
                ShortcutAction::ClearUnpinnedPrompt
            } else {
                ShortcutAction::ForceDeleteItem
            });
        }
        return (!shift).then_some(ShortcutAction::BackspaceDelete);
    }

    if !primary_modifier || shift || alt {
        return None;
    }

    if k.len() == 1
        && let Some(ch) = k.chars().next()
    {
        return match ch.to_ascii_lowercase() {
            '1'..='9' => Some(ShortcutAction::QuickPasteIndex((ch as u8) - b'0')),
            'c' => Some(ShortcutAction::CopyOnly),
            't' => Some(ShortcutAction::PinToScreen),
            'p' => Some(ShortcutAction::ToggleTopPin),
            's' => Some(ShortcutAction::ToggleFavorite),
            'o' => Some(ShortcutAction::CopyOcrText),
            'u' => Some(ShortcutAction::PasteVaultUsername),
            'e' => Some(ShortcutAction::EditContentOrVault),
            'm' => Some(ShortcutAction::EditAlias),
            'g' => Some(ShortcutAction::MoveToGroup),
            'k' => Some(ShortcutAction::ToggleGroupFilter),
            'n' => Some(ShortcutAction::NewVaultEntry),
            'f' => Some(ShortcutAction::FocusSearch),
            'a' => Some(ShortcutAction::ToggleBatchSelectAll),
            'z' => Some(ShortcutAction::UndoDelete),
            '\\' => Some(ShortcutAction::ToggleCompactMode),
            _ => None,
        };
    }
    if k.eq_ignore_ascii_case("backslash") {
        return Some(ShortcutAction::ToggleCompactMode);
    }
    None
}

/// Footer shortcut legend entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FooterHintSpec {
    pub keycap: &'static str,
    pub label_i18n_key: &'static str,
}

impl FooterHintSpec {
    /// Adapts `Ctrl` modifier labels to `Cmd` when `primary_modifier_is_command` is active.
    pub fn localized_keycap(self, primary_modifier_is_command: bool) -> &'static str {
        if !primary_modifier_is_command {
            return self.keycap;
        }
        match self.keycap {
            "Ctrl+1~9" => "Cmd+1~9",
            "Ctrl+\\" => "Cmd+\\",
            other => other,
        }
    }
}

/// Footer shortcut hints displayed in the full dual-pane workspace.
pub const FOOTER_HINTS_DUAL: &[FooterHintSpec] = &[
    FooterHintSpec {
        keycap: "↵",
        label_i18n_key: "footer.paste",
    },
    FooterHintSpec {
        keycap: "⇧↵",
        label_i18n_key: "footer.paste_plain",
    },
    FooterHintSpec {
        keycap: "Ctrl+1~9",
        label_i18n_key: "footer.quick_paste",
    },
    FooterHintSpec {
        keycap: "Ctrl+\\",
        label_i18n_key: "footer.toggle_compact",
    },
    FooterHintSpec {
        keycap: "Esc",
        label_i18n_key: "footer.hide",
    },
];

/// Footer shortcut hints displayed in the compact single-column panel.
pub const FOOTER_HINTS_SLIM: &[FooterHintSpec] = &[
    FooterHintSpec {
        keycap: "↵",
        label_i18n_key: "footer.paste",
    },
    FooterHintSpec {
        keycap: "⇧↵",
        label_i18n_key: "footer.paste_plain",
    },
    FooterHintSpec {
        keycap: "Ctrl+\\",
        label_i18n_key: "footer.expand",
    },
];

#[cfg(test)]
mod tests {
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
            ShortcutAction::ClearUnpinnedPrompt,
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
    fn counterexample_cmd_or_ctrl_enter_resolves_to_copy_only_and_dismiss_without_yielding_to_search()
     {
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
            ShortcutAction::ClearUnpinnedPrompt,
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

        // Zero and invalid tags/payloads must decode cleanly to None without panicking.
        assert_eq!(PassivePanelKeyEvent::from_non_zero_u64(0), None);
        assert_eq!(PassivePanelKeyEvent::from_non_zero_u64(u64::MAX), None);
        assert_eq!(PassivePanelKeyEvent::from_non_zero_u64(1u64 << 32), None);
        assert_eq!(
            PassivePanelKeyEvent::from_non_zero_u64((3u64 << 32) | 0xD800),
            None
        );
    }
}
