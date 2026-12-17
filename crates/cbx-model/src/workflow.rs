//! Workflow domain contracts for text cleaning & developer case conversions,
//! per-application paste customization rules, and hold-to-invoke mouse trigger buttons.

use serde::{Deserialize, Serialize};

/// Pure offline text cleaning, path/quote escaping, and developer identifier naming transformations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextTransformKind {
    Trim,
    SingleLine,
    Lowercase,
    Uppercase,
    MergePdfLines,
    DeduplicateSortLines,
    SwapSlashes,
    EscapeQuotes,
    UnescapeQuotes,
    CamelCase,
    PascalCase,
    SnakeCase,
    KebabCase,
    ScreamingSnakeCase,
}

impl TextTransformKind {
    /// Basic text cleanup actions (4 items).
    pub const BASIC_CLEANING: &'static [Self] = &[
        Self::Trim,
        Self::SingleLine,
        Self::MergePdfLines,
        Self::DeduplicateSortLines,
    ];

    /// Path separator, quote escaping, and letter case actions (5 items).
    pub const SYMBOL_AND_PATH: &'static [Self] = &[
        Self::SwapSlashes,
        Self::EscapeQuotes,
        Self::UnescapeQuotes,
        Self::Lowercase,
        Self::Uppercase,
    ];

    /// Acronym-aware developer identifier naming conversions (5 items).
    pub const DEVELOPER_NAMING: &'static [Self] = &[
        Self::CamelCase,
        Self::PascalCase,
        Self::SnakeCase,
        Self::KebabCase,
        Self::ScreamingSnakeCase,
    ];

    /// All 14 supported transformations in canonical display order.
    pub const ALL: &'static [Self] = &[
        Self::Trim,
        Self::SingleLine,
        Self::MergePdfLines,
        Self::DeduplicateSortLines,
        Self::SwapSlashes,
        Self::EscapeQuotes,
        Self::UnescapeQuotes,
        Self::Lowercase,
        Self::Uppercase,
        Self::CamelCase,
        Self::PascalCase,
        Self::SnakeCase,
        Self::KebabCase,
        Self::ScreamingSnakeCase,
    ];

    pub const fn i18n_key(self) -> &'static str {
        match self {
            Self::Trim => "context_menu.clean_trim",
            Self::SingleLine => "context_menu.clean_single_line",
            Self::Lowercase => "context_menu.clean_lowercase",
            Self::Uppercase => "context_menu.clean_uppercase",
            Self::MergePdfLines => "transform.merge_pdf_lines",
            Self::DeduplicateSortLines => "transform.dedup_sort_lines",
            Self::SwapSlashes => "transform.swap_slashes",
            Self::EscapeQuotes => "transform.escape_quotes",
            Self::UnescapeQuotes => "transform.unescape_quotes",
            Self::CamelCase => "transform.camel_case",
            Self::PascalCase => "transform.pascal_case",
            Self::SnakeCase => "transform.snake_case",
            Self::KebabCase => "transform.kebab_case",
            Self::ScreamingSnakeCase => "transform.screaming_snake_case",
        }
    }
}

/// Format selection policy for a user-defined per-application paste rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppPasteFormatMode {
    #[default]
    FollowDefault,
    ForcePlainText,
    PreferRichAndNative,
}

impl AppPasteFormatMode {
    pub const ALL: &'static [Self] = &[
        Self::FollowDefault,
        Self::ForcePlainText,
        Self::PreferRichAndNative,
    ];

    pub const fn i18n_key(self) -> &'static str {
        match self {
            Self::FollowDefault => "settings.app_rules.fmt_follow",
            Self::ForcePlainText => "settings.app_rules.fmt_plain",
            Self::PreferRichAndNative => "settings.app_rules.fmt_rich",
        }
    }
}

/// Paste keystroke chord policy for a user-defined per-application paste rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppPasteShortcutMode {
    #[default]
    AutoQuirk,
    PrimaryV,
    CtrlShiftV,
}

impl AppPasteShortcutMode {
    pub const ALL: &'static [Self] = &[Self::AutoQuirk, Self::PrimaryV, Self::CtrlShiftV];

    pub const fn i18n_key(self) -> &'static str {
        match self {
            Self::AutoQuirk => "settings.app_rules.key_auto",
            Self::PrimaryV => "settings.app_rules.key_primary_v",
            Self::CtrlShiftV => "settings.app_rules.key_ctrl_shift_v",
        }
    }
}

/// User-configured paste behavior override targeting a specific foreground application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPasteRule {
    pub app_pattern: String,
    #[serde(default)]
    pub format_mode: AppPasteFormatMode,
    #[serde(default)]
    pub shortcut_mode: AppPasteShortcutMode,
    #[serde(default)]
    pub extra_delay_ms: u64,
    #[serde(default = "default_rule_enabled")]
    pub enabled: bool,
}

const fn default_rule_enabled() -> bool {
    true
}

impl AppPasteRule {
    pub const MAX_EXTRA_DELAY_MS: u64 = 500;
    pub const DELAY_PRESETS_MS: &'static [u64] = &[0, 35, 80, 150];

    pub fn new(app_pattern: impl Into<String>) -> Self {
        Self {
            app_pattern: app_pattern.into(),
            format_mode: AppPasteFormatMode::FollowDefault,
            shortcut_mode: AppPasteShortcutMode::AutoQuirk,
            extra_delay_ms: 0,
            enabled: true,
        }
    }

    pub const fn clamped_extra_delay_ms(&self) -> u64 {
        if self.extra_delay_ms > Self::MAX_EXTRA_DELAY_MS {
            Self::MAX_EXTRA_DELAY_MS
        } else {
            self.extra_delay_ms
        }
    }
}

/// Optional mouse button hold gesture for summoning the main panel near the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseTriggerButton {
    #[default]
    Disabled,
    MiddleClickHold,
    SideBackHold,
    SideForwardHold,
}

impl MouseTriggerButton {
    pub const ALL: &'static [Self] = &[
        Self::Disabled,
        Self::MiddleClickHold,
        Self::SideBackHold,
        Self::SideForwardHold,
    ];

    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    pub const fn i18n_key(self) -> &'static str {
        match self {
            Self::Disabled => "settings.hotkeys.mouse_off",
            Self::MiddleClickHold => "settings.hotkeys.mouse_middle",
            Self::SideBackHold => "settings.hotkeys.mouse_x1",
            Self::SideForwardHold => "settings.hotkeys.mouse_x2",
        }
    }
}
