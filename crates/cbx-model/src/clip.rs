//! Clipboard history items, smart subtypes, semantic insights, and account vault models.
//!
//! Includes both full persistence/domain records ([`ClipSummary`], [`ClipItem`], [`VaultEntry`])
//! and hot/cold separated projections ([`ClipRowMeta`], [`ColdClipDetail`], [`VaultRowMeta`],
//! [`VaultSecretDetail`]) so lock-free render snapshots never retain plaintext vault passwords
//! or TOTP secrets.

use std::fmt;

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{OsKind, has_valid_totp_secret};

/// Strongly typed clipboard history item ID to prevent raw integer mix-ups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ClipItemId(pub i64);

/// Strongly typed custom group ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GroupId(pub i64);

/// Strongly typed account vault entry ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct VaultEntryId(pub i64);

impl fmt::Display for ClipItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "clip:{}", self.0)
    }
}

impl fmt::Display for GroupId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "group:{}", self.0)
    }
}

impl fmt::Display for VaultEntryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "vault:{}", self.0)
    }
}

/// Primary clipboard payload category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipKind {
    Text,
    RichText,
    Image,
    Files,
}

impl ClipKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::RichText => "rich_text",
            Self::Image => "image",
            Self::Files => "files",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "text" => Some(Self::Text),
            "rich_text" => Some(Self::RichText),
            "image" => Some(Self::Image),
            "files" => Some(Self::Files),
            _ => None,
        }
    }
}

/// Semantic color slot for `26x26 r=7` type badges and deterministic vault avatars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BadgeTone {
    Purple,
    Green,
    Amber,
    Blue,
    Slate,
    Ink,
    Red,
}

/// Smart-detected content subtype assigned during content parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SmartSubtype {
    #[default]
    Plain,
    Color,
    Url,
    Json,
    Code,
    Timestamp,
    Base64,
    Jwt,
}

impl SmartSubtype {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Color => "color",
            Self::Url => "url",
            Self::Json => "json",
            Self::Code => "code",
            Self::Timestamp => "timestamp",
            Self::Base64 => "base64",
            Self::Jwt => "jwt",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "color" => Self::Color,
            "url" => Self::Url,
            "json" => Self::Json,
            "code" => Self::Code,
            "timestamp" => Self::Timestamp,
            "base64" => Self::Base64,
            "jwt" => Self::Jwt,
            _ => Self::Plain,
        }
    }

    /// Short uppercase badge label rendered inside the `26x26 r=7` left anchor tile.
    pub const fn badge_glyph(self, kind: ClipKind) -> &'static str {
        match kind {
            ClipKind::Image => "IMG",
            ClipKind::Files => "FIL",
            ClipKind::RichText => "RTF",
            ClipKind::Text => match self {
                Self::Plain => "TXT",
                Self::Color => "HEX",
                Self::Url => "URL",
                Self::Json => "JSN",
                Self::Code => "COD",
                Self::Timestamp => "TS",
                Self::Base64 => "B64",
                Self::Jwt => "JWT",
            },
        }
    }
}

/// Resolves the `O(1)` precomputed `26x26` badge label and semantic color tone from
/// row metadata without scanning payload bodies on the scroll render path.
pub fn resolve_clip_badge(
    kind: ClipKind,
    subtype: SmartSubtype,
    detected_lang: Option<&str>,
) -> (&'static str, BadgeTone) {
    match kind {
        ClipKind::Image => ("IMG", BadgeTone::Blue),
        ClipKind::Files => ("FIL", BadgeTone::Slate),
        ClipKind::RichText => ("RTF", BadgeTone::Slate),
        ClipKind::Text => match subtype {
            SmartSubtype::Color => ("HEX", BadgeTone::Amber),
            SmartSubtype::Url => ("URL", BadgeTone::Green),
            SmartSubtype::Json => ("JSN", BadgeTone::Amber),
            SmartSubtype::Jwt => ("JWT", BadgeTone::Purple),
            SmartSubtype::Timestamp => ("TS", BadgeTone::Blue),
            SmartSubtype::Base64 => ("B64", BadgeTone::Slate),
            SmartSubtype::Code => match detected_lang.unwrap_or("") {
                "rust" | "rs" => ("RS", BadgeTone::Purple),
                "sql" => ("SQL", BadgeTone::Blue),
                "postgres" | "pgsql" => ("PG", BadgeTone::Purple),
                "sh" | "bash" | "zsh" | "shell" | "powershell" | "ps1" => ("SH", BadgeTone::Slate),
                "python" | "py" => ("PY", BadgeTone::Blue),
                "typescript" | "ts" | "tsx" => ("TS", BadgeTone::Blue),
                "javascript" | "js" | "jsx" => ("JS", BadgeTone::Amber),
                "go" | "golang" => ("GO", BadgeTone::Blue),
                "html" | "css" => ("UI", BadgeTone::Purple),
                "toml" | "yaml" | "yml" => ("CFG", BadgeTone::Amber),
                _ => ("RS", BadgeTone::Purple),
            },
            SmartSubtype::Plain => ("TXT", BadgeTone::Slate),
        },
    }
}

/// Deterministically derives a 2-letter monogram and semantic [`BadgeTone`] for a vault service title.
pub fn resolve_vault_monogram(title: &str) -> (String, BadgeTone) {
    let trimmed = title.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("github") || lower.contains("gitlab") {
        return ("GH".to_owned(), BadgeTone::Ink);
    }
    if lower.contains("postgres") || lower.contains("figma") {
        let code = if lower.contains("figma") { "FG" } else { "PG" };
        return (code.to_owned(), BadgeTone::Purple);
    }
    if lower.contains("aws") || lower.contains("amazon") {
        return ("AW".to_owned(), BadgeTone::Amber);
    }
    if lower.contains("cloudflare") {
        return ("CF".to_owned(), BadgeTone::Blue);
    }

    let mut chars = trimmed.chars().filter(|c| c.is_alphanumeric());
    let first = chars
        .next()
        .map(|c| c.to_uppercase().next().unwrap_or(c))
        .unwrap_or('K');
    let second = chars
        .next()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase());
    let label = match second {
        Some(c2) if first.is_ascii() => format!("{first}{c2}"),
        _ => first.to_string(),
    };

    let hash = trimmed.bytes().fold(0u32, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(u32::from(b))
    });
    let tone = match hash % 5 {
        0 => BadgeTone::Blue,
        1 => BadgeTone::Purple,
        2 => BadgeTone::Green,
        3 => BadgeTone::Amber,
        _ => BadgeTone::Ink,
    };
    (label, tone)
}

/// Top filter strip tabs driving dual-pane, slim-pane, and search query prefixes.
///
/// Both dual-pane (`700x440`) and slim-pane (`336x440`) views share the full 8-tab track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FilterTab {
    #[default]
    All,
    Accounts,
    Text,
    Image,
    Code,
    Color,
    Files,
    Favorites,
}

impl FilterTab {
    pub const ALL_FULL: &'static [Self] = &[
        Self::All,
        Self::Favorites,
        Self::Accounts,
        Self::Text,
        Self::Image,
        Self::Code,
        Self::Color,
        Self::Files,
    ];

    pub const ALL_SLIM: &'static [Self] = Self::ALL_FULL;

    pub const fn i18n_key(self) -> &'static str {
        match self {
            Self::All => "filter.all",
            Self::Accounts => "filter.accounts",
            Self::Text => "filter.text",
            Self::Image => "filter.image",
            Self::Code => "filter.code",
            Self::Color => "filter.color",
            Self::Files => "filter.files",
            Self::Favorites => "filter.favorites",
        }
    }

    /// Zero-based display order index matching [`Self::ALL_FULL`].
    pub const fn index(self) -> usize {
        match self {
            Self::All => 0,
            Self::Favorites => 1,
            Self::Accounts => 2,
            Self::Text => 3,
            Self::Image => 4,
            Self::Code => 5,
            Self::Color => 6,
            Self::Files => 7,
        }
    }

    /// Cycles forward to the next top filter tab, wrapping from `Files` back to `All`.
    pub const fn next(self) -> Self {
        Self::ALL_FULL[(self.index() + 1) % Self::ALL_FULL.len()]
    }

    /// Cycles backward to the previous top filter tab, wrapping from `All` to `Files`.
    pub const fn prev(self) -> Self {
        Self::ALL_FULL[(self.index() + Self::ALL_FULL.len() - 1) % Self::ALL_FULL.len()]
    }
}

/// Stored category tag for an encrypted account vault entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default, Zeroize)]
#[serde(rename_all = "snake_case")]
pub enum VaultCategory {
    #[default]
    Common,
    Work,
    Server,
}

impl VaultCategory {
    pub const ALL: &'static [Self] = &[Self::Common, Self::Work, Self::Server];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Common => "common",
            Self::Work => "work",
            Self::Server => "server",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "work" => Self::Work,
            "server" => Self::Server,
            _ => Self::Common,
        }
    }

    pub const fn i18n_key(self) -> &'static str {
        match self {
            Self::Common => "vault.cat_common",
            Self::Work => "vault.cat_work",
            Self::Server => "vault.cat_server",
        }
    }
}

/// Left-pane 4-tab filter inside the dual-pane account vault (`All / Common / Work / Server`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VaultFilterTab {
    #[default]
    All,
    Common,
    Work,
    Server,
}

impl VaultFilterTab {
    pub const ALL: &'static [Self] = &[Self::All, Self::Common, Self::Work, Self::Server];

    pub const fn matches(self, category: VaultCategory) -> bool {
        match self {
            Self::All => true,
            Self::Common => matches!(category, VaultCategory::Common),
            Self::Work => matches!(category, VaultCategory::Work),
            Self::Server => matches!(category, VaultCategory::Server),
        }
    }

    pub const fn i18n_key(self) -> &'static str {
        match self {
            Self::All => "vault.cat_all",
            Self::Common => "vault.cat_common",
            Self::Work => "vault.cat_work",
            Self::Server => "vault.cat_server",
        }
    }
}

/// Maximum byte size permitted for a single captured platform-native raw format (`16 MiB`).
pub const MAX_SINGLE_NATIVE_FORMAT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum cumulative byte budget for platform-native raw formats in a single capture (`32 MiB`).
pub const MAX_TOTAL_NATIVE_BATCH_BYTES: usize = 32 * 1024 * 1024;

pub const CANONICAL_MIME_TEXT_PLAIN: &str = "text/plain";
pub const CANONICAL_MIME_TEXT_HTML: &str = "text/html";
pub const CANONICAL_MIME_TEXT_RTF: &str = "text/rtf";
pub const CANONICAL_MIME_IMAGE_PNG: &str = "image/png";
pub const CANONICAL_MIME_URI_LIST: &str = "text/uri-list";

/// Tier separating cross-platform canonical representations from OS-specific raw formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormatTier {
    Canonical,
    NativeRaw,
}

impl FormatTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Canonical => "canonical",
            Self::NativeRaw => "native_raw",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "native_raw" => Self::NativeRaw,
            _ => Self::Canonical,
        }
    }
}

/// Platform-native memory binary stream captured alongside canonical clipboard formats
/// (e.g. Excel `Biff12`, `XML Spreadsheet`, Figma/CAD custom registered formats).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedNativeFormat {
    pub os_kind: OsKind,
    pub format_name: String,
    pub bytes: Vec<u8>,
}

/// Metadata summary of a stored representation in `item_formats` (`1:N` per logical item).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipFormatDescriptor {
    pub tier: FormatTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_kind: Option<OsKind>,
    pub format_name: String,
    pub byte_size: u64,
}

/// Confidentiality level governing whether OS clipboard write transactions attach
/// platform-standard privacy exclusion markers alongside the primary payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardSensitivity {
    /// Ordinary clipboard content eligible for standard OS clipboard behavior.
    #[default]
    Standard,
    /// Sensitive credential material (vault passwords, TOTP codes, autofill secrets)
    /// that must emit OS-standard concealed/history-exclusion markers atomically on write.
    Confidential,
}

impl ClipboardSensitivity {
    pub const fn is_standard(&self) -> bool {
        matches!(self, Self::Standard)
    }

    pub const fn is_confidential(self) -> bool {
        matches!(self, Self::Confidential)
    }
}

/// Atomic single-lock OS clipboard write batch combining canonical formats with optional
/// same-OS native raw formats, optional staged file paths (for dual-channel image paste),
/// and confidentiality marking so paste triggers only one clipboard sequence increment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardWriteBatch {
    pub primary: ClipboardPayload,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub native_formats: Vec<CapturedNativeFormat>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub staged_file_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "ClipboardSensitivity::is_standard")]
    pub sensitivity: ClipboardSensitivity,
}

impl ClipboardWriteBatch {
    pub const fn primary_only(primary: ClipboardPayload) -> Self {
        Self {
            primary,
            native_formats: Vec::new(),
            staged_file_paths: Vec::new(),
            sensitivity: ClipboardSensitivity::Standard,
        }
    }

    pub fn confidential_text(secret: impl Into<String>) -> Self {
        Self {
            primary: ClipboardPayload::Text {
                plain: secret.into(),
            },
            native_formats: Vec::new(),
            staged_file_paths: Vec::new(),
            sensitivity: ClipboardSensitivity::Confidential,
        }
    }

    pub const fn with_native_formats(
        primary: ClipboardPayload,
        native_formats: Vec<CapturedNativeFormat>,
    ) -> Self {
        Self {
            primary,
            native_formats,
            staged_file_paths: Vec::new(),
            sensitivity: ClipboardSensitivity::Standard,
        }
    }

    pub fn with_staged_file_paths(mut self, staged_file_paths: Vec<String>) -> Self {
        self.staged_file_paths = staged_file_paths;
        self
    }

    pub const fn with_sensitivity(mut self, sensitivity: ClipboardSensitivity) -> Self {
        self.sensitivity = sensitivity;
        self
    }
}

/// Raw payload captured from or written to the OS clipboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardPayload {
    Text {
        plain: String,
    },
    RichText {
        plain: String,
        html: Option<String>,
        rtf: Option<String>,
    },
    Image {
        png_bytes: Vec<u8>,
        width: u32,
        height: u32,
    },
    Files {
        paths: Vec<String>,
    },
}

impl ClipboardPayload {
    pub const fn kind(&self) -> ClipKind {
        match self {
            Self::Text { .. } => ClipKind::Text,
            Self::RichText { .. } => ClipKind::RichText,
            Self::Image { .. } => ClipKind::Image,
            Self::Files { .. } => ClipKind::Files,
        }
    }
}

/// Metadata key storing the cleaned foreground window title inside `ClipSummary.meta_json`.
pub const META_KEY_SOURCE_WINDOW_TITLE: &str = "source_window_title";
/// Maximum character length retained for a cleaned foreground window title.
pub const MAX_SOURCE_WINDOW_TITLE_CHARS: usize = 96;

/// Captured clipboard event with source application metadata, optional foreground window title,
/// timestamp, and optional budget-bounded platform-native raw format streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedClipboardEvent {
    pub payload: ClipboardPayload,
    pub native_formats: Vec<CapturedNativeFormat>,
    pub source_app_name: Option<String>,
    pub source_app_id: Option<String>,
    pub source_window_title: Option<String>,
    pub captured_at_ms: i64,
}

fn is_title_invisible_or_bidi(ch: char) -> bool {
    matches!(
        ch,
        '\u{FFFC}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200B}'..='\u{200F}'
            | '\u{061C}'
            | '\u{FEFF}'
            | '\u{2060}'
            | '\u{00AD}'
    )
}

fn collapse_title_whitespace(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(256));
    let mut prev_space = true;
    for ch in raw.chars() {
        if is_title_invisible_or_bidi(ch) {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

fn normalize_app_stem(app: &str) -> String {
    let trimmed = app.trim();
    let without_ext = trimmed
        .strip_suffix(".exe")
        .or_else(|| trimmed.strip_suffix(".EXE"))
        .or_else(|| trimmed.strip_suffix(".app"))
        .or_else(|| trimmed.strip_suffix(".APP"))
        .unwrap_or(trimmed);
    collapse_title_whitespace(without_ext).to_lowercase()
}

fn is_redundant_app_or_profile_suffix(segment: &str, app_stem: Option<&str>) -> bool {
    let norm = segment.trim().to_lowercase();
    if norm.is_empty() {
        return true;
    }
    if let Some(stem) = app_stem
        && !stem.is_empty()
        && norm == stem
    {
        return true;
    }
    if matches!(
        norm.as_str(),
        "visual studio code"
            | "vs code"
            | "vscode"
            | "visual studio code - insiders"
            | "google chrome"
            | "microsoft edge"
            | "mozilla firefox"
            | "firefox"
            | "firefox developer edition"
            | "firefox nightly"
            | "brave"
            | "brave browser"
            | "chromium"
            | "vivaldi"
            | "opera"
            | "arc"
            | "safari"
            | "cursor"
            | "windsurf"
            | "zed"
            | "wezterm"
            | "windows terminal"
            | "obsidian"
            | "notion"
            | "typora"
            | "slack"
            | "discord"
            | "telegram"
            | "wechat"
            | "微信"
            | "feishu"
            | "lark"
            | "飞书"
            | "dingtalk"
            | "钉钉"
            | "microsoft word"
            | "word"
            | "microsoft excel"
            | "excel"
            | "microsoft powerpoint"
            | "powerpoint"
            | "wps office"
            | "个人"
            | "工作"
            | "personal"
            | "work"
    ) {
        return true;
    }
    if let Some(rest) = norm.strip_prefix("profile ")
        && !rest.is_empty()
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    false
}

fn strip_trailing_app_suffix<'a>(title: &'a str, app_stem: Option<&str>) -> Option<&'a str> {
    const SEPS: &[&str] = &[" - ", " — ", " – ", " | "];
    let mut best_cut: Option<usize> = None;
    for sep in SEPS {
        if let Some(idx) = title.rfind(sep) {
            let suffix = &title[idx + sep.len()..];
            if is_redundant_app_or_profile_suffix(suffix, app_stem) {
                best_cut = Some(best_cut.map_or(idx, |prev| prev.max(idx)));
            }
        }
    }
    best_cut.map(|idx| title[..idx].trim())
}

/// Cleans and denoises a foreground window title for non-intrusive display in preview cards:
/// - Strips BiDi controls, zero-width invisibles, and control characters, collapsing whitespace.
/// - Strips up to two trailing redundant application/browser/profile suffixes (e.g.
///   `" - Visual Studio Code"`, `" - 个人 - Microsoft Edge"`, `" - Google Chrome"`).
/// - Returns `None` when empty or redundant with `source_app_name`.
/// - Truncates safely on character boundaries to [`MAX_SOURCE_WINDOW_TITLE_CHARS`].
pub fn normalize_source_window_title(
    raw_title: Option<&str>,
    source_app_name: Option<&str>,
) -> Option<String> {
    let raw = raw_title?;
    let collapsed = collapse_title_whitespace(raw);
    if collapsed.is_empty() {
        return None;
    }

    let app_stem = source_app_name
        .map(normalize_app_stem)
        .filter(|s| !s.is_empty());

    let mut current = collapsed.as_str();
    for _ in 0..2 {
        let Some(trimmed_prefix) = strip_trailing_app_suffix(current, app_stem.as_deref()) else {
            break;
        };
        current = trimmed_prefix;
        if current.is_empty() {
            return None;
        }
    }

    if is_redundant_app_or_profile_suffix(current, app_stem.as_deref()) {
        return None;
    }
    if let Some(app_raw) = source_app_name.map(str::trim).filter(|s| !s.is_empty())
        && current.eq_ignore_ascii_case(app_raw)
    {
        return None;
    }

    let char_count = current.chars().count();
    if char_count <= MAX_SOURCE_WINDOW_TITLE_CHARS {
        return Some(current.to_owned());
    }
    let prefix: String = current
        .chars()
        .take(MAX_SOURCE_WINDOW_TITLE_CHARS.saturating_sub(1))
        .collect();
    Some(format!("{}…", prefix.trim_end()))
}

/// Maximum character count accepted for a custom group name.
pub const MAX_GROUP_NAME_CHARS: usize = 64;

/// Custom collection group; grouped items are exempt from automatic retention eviction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub id: GroupId,
    pub name: String,
    pub color: Option<String>,
    pub sort_order: i32,
    pub created_at_ms: i64,
}

/// Lightweight history item projection used for virtualized list rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipSummary {
    pub id: ClipItemId,
    pub content_hash: String,
    pub kind: ClipKind,
    pub subtype: SmartSubtype,
    pub detected_lang: Option<String>,
    pub preview_text: String,
    pub alias: String,
    pub ocr_text: String,
    pub thumb_ref: Option<String>,
    pub source_app_name: Option<String>,
    pub is_pinned: bool,
    /// Independent top-pin slot order (`1, 2, 3, ...`) orthogonal to `is_pinned` favorites.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_order: Option<i64>,
    pub group_id: Option<GroupId>,
    pub use_count: u32,
    pub byte_size: u64,
    pub meta_json: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    /// Globally unique RFC 9562 `UUIDv7` synchronization identifier.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sync_uuid: String,
    /// Optional lossless derived-text override leaving original `1:N` formats intact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derived_text: Option<String>,
    /// Whether this logical item preserves additional platform-native raw format streams.
    #[serde(default)]
    pub has_native_formats: bool,
    /// User-assigned `#tags` sorted alphabetically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Optional context snippet around a deep full-text or regex match beyond `preview_text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_snippet: Option<String>,
}

impl ClipSummary {
    pub const fn is_top_pinned(&self) -> bool {
        self.pin_order.is_some()
    }

    pub fn has_derived_text(&self) -> bool {
        self.derived_text.as_deref().is_some_and(|s| !s.is_empty())
    }

    pub fn type_badge(&self) -> (&'static str, BadgeTone) {
        resolve_clip_badge(self.kind, self.subtype, self.detected_lang.as_deref())
    }
}

/// Hot-path row metadata alias published in lock-free [`ClipSummary`] snapshots.
pub type ClipRowMeta = ClipSummary;

/// Relative move action for reordering independently top-pinned clipboard entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinMoveDirection {
    Up,
    Down,
    Top,
}

/// Zero-dependency semantic tags detected on plain/rich text payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticKind {
    Cron,
    TrackingUrl,
    IpAddress,
    Cidr,
    Sql,
    Curl,
    Email,
    OtpCode,
    SensitiveCredential,
}

impl SemanticKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cron => "cron",
            Self::TrackingUrl => "tracking_url",
            Self::IpAddress => "ip_address",
            Self::Cidr => "cidr",
            Self::Sql => "sql",
            Self::Curl => "curl",
            Self::Email => "email",
            Self::OtpCode => "otp_code",
            Self::SensitiveCredential => "sensitive_credential",
        }
    }
}

/// Human-readable bilingual explanation for a validated 5-field Cron expression.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronDescription {
    pub expression: String,
    pub zh_cn: String,
    pub en_us: String,
}

/// Detected sensitive credential metadata with masked preview and Shannon entropy score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SensitiveMatch {
    pub label: String,
    pub masked_preview: String,
    pub entropy: f64,
}

/// Lightweight structured semantic enrichment attached to inspected clipboard text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SemanticInsights {
    pub tags: Vec<SemanticKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cron: Option<CronDescription>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleaned_url: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stripped_tracking_params: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otp_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sensitive: Option<SensitiveMatch>,
}

impl SemanticInsights {
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty()
            && self.cron.is_none()
            && self.cleaned_url.is_none()
            && self.otp_code.is_none()
            && self.sensitive.is_none()
    }

    pub fn is_sensitive(&self) -> bool {
        self.sensitive.is_some()
    }

    pub fn is_otp(&self) -> bool {
        self.otp_code.is_some()
    }
}

/// Full history item loaded on demand for right-pane preview and paste write-back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipItem {
    pub summary: ClipSummary,
    pub full_text: String,
    pub payload_inline: Option<String>,
    pub blob_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<ClipFormatDescriptor>,
}

/// Cold-storage clip detail alias resolved on demand for preview and paste execution.
pub type ColdClipDetail = ClipItem;

/// Password-free and TOTP-secret-free vault row projection safe to retain inside lock-free UI snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultRowMeta {
    pub id: VaultEntryId,
    pub title: String,
    pub username: String,
    #[serde(default)]
    pub login_url: String,
    #[serde(default)]
    pub category: VaultCategory,
    #[serde(default)]
    pub has_totp: bool,
    pub note: String,
    pub auto_submit: bool,
    pub pinyin_index: String,
    pub updated_at_ms: i64,
}

/// Zeroized on-demand decrypted credential detail for vault autofill, TOTP evaluation, copy, or editing.
#[derive(Debug, Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct VaultSecretDetail {
    #[zeroize(skip)]
    pub id: VaultEntryId,
    pub title: String,
    pub username: String,
    pub password: String,
    pub login_url: String,
    #[zeroize(skip)]
    pub category: VaultCategory,
    pub totp_secret: String,
    pub note: String,
    pub auto_submit: bool,
}

/// Account credential card stored in the separate encrypted `vault.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct VaultEntry {
    #[zeroize(skip)]
    pub id: VaultEntryId,
    pub title: String,
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub login_url: String,
    #[serde(default)]
    #[zeroize(skip)]
    pub category: VaultCategory,
    #[serde(default)]
    pub totp_secret: String,
    pub note: String,
    pub auto_submit: bool,
    pub pinyin_index: String,
    #[zeroize(skip)]
    pub updated_at_ms: i64,
}

impl VaultEntry {
    /// Projects password-free and TOTP-secret-free metadata safe for list snapshots.
    pub fn to_row_meta(&self) -> VaultRowMeta {
        VaultRowMeta {
            id: self.id,
            title: self.title.clone(),
            username: self.username.clone(),
            login_url: self.login_url.clone(),
            category: self.category,
            has_totp: has_valid_totp_secret(&self.totp_secret),
            note: self.note.clone(),
            auto_submit: self.auto_submit,
            pinyin_index: self.pinyin_index.clone(),
            updated_at_ms: self.updated_at_ms,
        }
    }

    /// Extracts zeroizing secret detail on demand.
    pub fn to_secret_detail(&self) -> VaultSecretDetail {
        VaultSecretDetail {
            id: self.id,
            title: self.title.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            login_url: self.login_url.clone(),
            category: self.category,
            totp_secret: self.totp_secret.clone(),
            note: self.note.clone(),
            auto_submit: self.auto_submit,
        }
    }
}

/// Input draft for creating or updating a vault entry.
#[derive(Debug, Clone, PartialEq, Eq, Default, Zeroize, ZeroizeOnDrop)]
pub struct VaultEntryDraft {
    pub title: String,
    pub username: String,
    pub password: String,
    pub login_url: String,
    #[zeroize(skip)]
    pub category: VaultCategory,
    pub totp_secret: String,
    pub note: String,
    pub auto_submit: bool,
}

impl VaultEntryDraft {
    pub fn basic(
        title: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
        note: impl Into<String>,
        auto_submit: bool,
    ) -> Self {
        Self {
            title: title.into(),
            username: username.into(),
            password: password.into(),
            login_url: String::new(),
            category: VaultCategory::Common,
            totp_secret: String::new(),
            note: note.into(),
            auto_submit,
        }
    }
}

/// Returns `true` when `raw` points to a Windows/SMB UNC network share (`\\server\share...`,
/// `//server/share...`, `\\?\UNC\server\share...`, RFC 8089 2/4/5-slash remote `file://` URIs
/// including IPv6 literal hosts such as `file://[2001:db8::1]/share...`) whose synchronous
/// `metadata()` / `exists()` / `is_file()` probes can stall threads for 20-60 seconds when the
/// remote host or NAS is unreachable.
///
/// Local drive extended paths (`\\?\C:\...`), local device paths (`\\.\...`), and local `file:///`
/// or `file://localhost/` URIs return `false`.
pub fn is_network_unc_path(raw: &str) -> bool {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.len() < 3 || trimmed.contains('\n') || trimmed.contains('\r') {
        return false;
    }

    if let Some(rest) = strip_ascii_prefix_ci(trimmed, "file://") {
        let normalized_rest = if let Some(after_local) = strip_ascii_prefix_ci(rest, "localhost") {
            if after_local.is_empty() {
                return false;
            }
            if strip_uri_slash(after_local).is_some() {
                after_local
            } else {
                rest
            }
        } else {
            rest
        };

        if let Some(after_third) = strip_uri_slash(normalized_rest) {
            if let Some(after_fourth) = strip_uri_slash(after_third) {
                if let Some(after_fifth) = strip_uri_slash(after_fourth) {
                    if strip_uri_slash(after_fifth).is_some() {
                        return false;
                    }
                    return is_unc_remote_tail(after_fifth);
                }
                return is_unc_remote_tail(after_fourth);
            }
            return false;
        }
        let host = split_first_uri_segment(normalized_rest).0;
        return !host.is_empty()
            && !host.eq_ignore_ascii_case("localhost")
            && !is_windows_drive_token(host);
    }

    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && is_path_sep(bytes[0]) && is_path_sep(bytes[1]) {
        let rest = &trimmed[2..];
        if rest.is_empty() || rest.as_bytes().first().copied().is_some_and(is_path_sep) {
            return false;
        }
        if let Some(after_q) = rest.strip_prefix('?')
            && after_q.as_bytes().first().copied().is_some_and(is_path_sep)
        {
            let device_tail = &after_q[1..];
            if let Some(unc_tail) = strip_ascii_prefix_ci(device_tail, "UNC")
                && unc_tail
                    .as_bytes()
                    .first()
                    .copied()
                    .is_some_and(is_path_sep)
            {
                return !unc_tail[1..].trim_matches(['\\', '/']).is_empty();
            }
            return false;
        }
        if let Some(after_dot) = rest.strip_prefix('.')
            && after_dot
                .as_bytes()
                .first()
                .copied()
                .is_some_and(is_path_sep)
        {
            return false;
        }
        if bytes[0] == b'\\' && bytes[1] == b'\\' {
            return true;
        }
        if let Some((host, share_rest)) = split_first_path_sep(rest) {
            return !host.is_empty()
                && !is_windows_drive_token(host)
                && host != "."
                && host != "?"
                && !share_rest.trim_matches(['/', '\\']).is_empty();
        }
    }

    false
}

const fn is_path_sep(byte: u8) -> bool {
    byte == b'/' || byte == b'\\'
}

fn split_first_path_sep(input: &str) -> Option<(&str, &str)> {
    let idx = input.find(['/', '\\'])?;
    Some((&input[..idx], &input[idx + 1..]))
}

fn strip_ascii_prefix_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let head = input.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then_some(&input[prefix.len()..])
}

fn strip_uri_slash(input: &str) -> Option<&str> {
    input
        .strip_prefix('/')
        .or_else(|| strip_ascii_prefix_ci(input, "%2F"))
}

fn strip_uri_backslash(input: &str) -> Option<&str> {
    input
        .strip_prefix('\\')
        .or_else(|| strip_ascii_prefix_ci(input, "%5C"))
}

fn is_windows_drive_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    match bytes.len() {
        2 => bytes[0].is_ascii_alphabetic() && bytes[1] == b':',
        4 => bytes[0].is_ascii_alphabetic() && token[1..].eq_ignore_ascii_case("%3A"),
        _ => false,
    }
}

fn is_uri_question_token(token: &str) -> bool {
    token == "?" || token.eq_ignore_ascii_case("%3F")
}

fn is_uri_dot_token(token: &str) -> bool {
    token == "." || token.eq_ignore_ascii_case("%2E")
}

fn split_first_uri_segment(input: &str) -> (&str, Option<&str>) {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' || bytes[i] == b'\\' {
            return (&input[..i], Some(&input[i + 1..]));
        }
        if bytes[i] == b'%'
            && let Some(tail) = input.get(i..i + 3)
            && (tail.eq_ignore_ascii_case("%2F") || tail.eq_ignore_ascii_case("%5C"))
        {
            return (&input[..i], Some(&input[i + 3..]));
        }
        i += 1;
    }
    (input, None)
}

fn has_non_slash_uri_content(mut input: &str) -> bool {
    while let Some(rest) = strip_uri_slash(input).or_else(|| strip_uri_backslash(input)) {
        input = rest;
    }
    !input.is_empty()
}

fn is_unc_remote_tail(tail: &str) -> bool {
    let (host, Some(share_rest)) = split_first_uri_segment(tail) else {
        return false;
    };
    if host.is_empty() || is_windows_drive_token(host) || is_uri_dot_token(host) {
        return false;
    }
    if is_uri_question_token(host) {
        let (sub, Some(unc_tail)) = split_first_uri_segment(share_rest) else {
            return false;
        };
        return sub.eq_ignore_ascii_case("UNC") && has_non_slash_uri_content(unc_tail);
    }
    has_non_slash_uri_content(share_rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_kind_roundtrip() {
        for kind in [
            ClipKind::Text,
            ClipKind::RichText,
            ClipKind::Image,
            ClipKind::Files,
        ] {
            assert_eq!(ClipKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(ClipKind::parse("unknown"), None);
    }

    #[test]
    fn filter_tabs_unify_full_and_slim_eight_tab_track() {
        assert_eq!(FilterTab::ALL_FULL.len(), 8);
        assert_eq!(FilterTab::ALL_SLIM.len(), 8);
        assert_eq!(FilterTab::ALL_FULL, FilterTab::ALL_SLIM);
        assert_eq!(FilterTab::ALL_FULL[1], FilterTab::Favorites);
    }

    #[test]
    fn vault_entry_projects_password_and_totp_free_row_meta() {
        let entry = VaultEntry {
            id: VaultEntryId(7),
            title: "GitHub".to_owned(),
            username: "dev@example.com".to_owned(),
            password: "super-secret-password".to_owned(),
            login_url: "https://github.com/login".to_owned(),
            category: VaultCategory::Work,
            totp_secret: "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ".to_owned(),
            note: "work".to_owned(),
            auto_submit: true,
            pinyin_index: "github".to_owned(),
            updated_at_ms: 1234,
        };
        let meta = entry.to_row_meta();
        assert_eq!(meta.id, VaultEntryId(7));
        assert_eq!(meta.title, "GitHub");
        assert_eq!(meta.username, "dev@example.com");
        assert_eq!(meta.login_url, "https://github.com/login");
        assert_eq!(meta.category, VaultCategory::Work);
        assert!(meta.has_totp);
        assert!(VaultFilterTab::All.matches(meta.category));
        assert!(VaultFilterTab::Work.matches(meta.category));
        assert!(!VaultFilterTab::Server.matches(meta.category));

        let secret = entry.to_secret_detail();
        assert_eq!(secret.password, "super-secret-password");
        assert_eq!(secret.totp_secret, "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
    }

    #[test]
    fn unc_network_path_detector_distinguishes_remote_shares_from_local_paths() {
        assert!(is_network_unc_path(r"\\nas-offline\design\hero.png"));
        assert!(is_network_unc_path(
            r#"  "\\192.168.10.5\share\archive.zip"  "#
        ));
        assert!(is_network_unc_path(r"\\?\UNC\nas-offline\share\photo.webp"));
        assert!(is_network_unc_path(r"\\?\unc\corp-files\team\spec.pdf"));
        assert!(is_network_unc_path("//nas-offline/design/hero.png"));
        assert!(is_network_unc_path("file://nas-offline/design/hero.png"));

        assert!(!is_network_unc_path(r"C:\Users\Demo\Pictures\hero.png"));
        assert!(!is_network_unc_path(r"\\?\C:\Users\Demo\Pictures\hero.png"));
        assert!(!is_network_unc_path(r"\\.\PhysicalDrive0"));
        assert!(!is_network_unc_path("/Users/demo/Pictures/hero.png"));
        assert!(!is_network_unc_path("///Users/demo/Pictures/hero.png"));
        assert!(!is_network_unc_path(
            "file:///C:/Users/Demo/Pictures/hero.png"
        ));
        assert!(!is_network_unc_path("file:///Users/demo/Pictures/hero.png"));
        assert!(!is_network_unc_path(
            "file://localhost/Users/demo/Pictures/hero.png"
        ));
        assert!(!is_network_unc_path(
            "file://C:/Users/Demo/Pictures/hero.png"
        ));
        assert!(!is_network_unc_path("https://cdn.example.com/hero.png"));
    }

    #[test]
    fn counterexample_network_unc_rejects_rfc8089_4_and_5_slash_and_ipv6_remote_uris() {
        // RFC 8089 Appendix E.3.2 4-slash and 5-slash path-based UNC URIs (including percent-encoded
        // leading slashes and `//?/UNC/` device prefixes) must be blocked as network UNC paths.
        assert!(is_network_unc_path("file:////nas-offline/design/hero.png"));
        assert!(is_network_unc_path("FILE://///nas-offline/design/hero.png"));
        assert!(is_network_unc_path(
            "file:///%2Fnas-offline/design/hero.png"
        ));
        assert!(is_network_unc_path(
            "file:///%2f%2fnas-offline/design/hero.png"
        ));
        assert!(is_network_unc_path(
            "file:////?/UNC/nas-offline/share/spec.pdf"
        ));

        // RFC 8089 / RFC 3986 IPv6 literal hosts contain colons and must not be mistaken for
        // Windows drive letters.
        assert!(is_network_unc_path("file://[2001:db8::1]/share/hero.png"));
        assert!(is_network_unc_path("file:////[2001:db8::1]/share/hero.png"));
        assert!(is_network_unc_path(
            "file://///[2001:db8::1]/share/hero.png"
        ));
        assert!(is_network_unc_path("//[2001:db8::1]/share/hero.png"));

        // Local extended-drive, device, drive-letter, and POSIX root paths stay allowed.
        assert!(!is_network_unc_path("file:////?/C:/Users/Alice/a.png"));
        assert!(!is_network_unc_path("file:////./PhysicalDrive0"));
        assert!(!is_network_unc_path("file://C:/Users/Alice/a.png"));
        assert!(!is_network_unc_path("file://C%3A/Users/Alice/a.png"));
        assert!(!is_network_unc_path("file://///C:/Users/Alice/a.png"));
        assert!(!is_network_unc_path("file://////Users/demo/a.png"));
        assert!(!is_network_unc_path("//C:/Users/Alice/a.png"));
    }

    #[test]
    fn counterexample_network_unc_blocks_mixed_slashes_localhost_unc_and_encoded_separators() {
        // Mixed forward/backslash UNC paths and mixed extended `//?\UNC\` or `\\?/UNC/` prefixes
        // still trigger blocking Windows SMB probes and must be rejected consistently.
        assert!(is_network_unc_path(r"//nas-offline\share\hero.png"));
        assert!(is_network_unc_path(r"\/nas-offline\share\hero.png"));
        assert!(is_network_unc_path(r"/\nas-offline/share/hero.png"));
        assert!(is_network_unc_path(r"//?\UNC\nas-offline\share\a.png"));
        assert!(is_network_unc_path(r"\\?/UNC/nas-offline/share/a.png"));

        // `file://localhost//...` and `file://localhost///...` carry an RFC 8089 UNC path after
        // stripping the local authority, and `%3F` / mixed slashes preserve UNC detection.
        assert!(is_network_unc_path(
            "file://localhost//nas-offline/share/a.png"
        ));
        assert!(is_network_unc_path(
            "FILE://LOCALHOST///nas-offline/share/a.png"
        ));
        assert!(is_network_unc_path(
            "file://localhost%2F%2Fnas-offline/share/a.png"
        ));
        assert!(is_network_unc_path(
            "file://localhost//?/UNC/nas-offline/share/a.png"
        ));
        assert!(is_network_unc_path(
            "file:////%3F/UNC/nas-offline/share/a.png"
        ));
        assert!(is_network_unc_path("file://localhost.evil.com/share/a.png"));

        // Local extended-path variants, POSIX literal `%5C` filenames under `file:///`, and
        // `%3F` / `%2E` local device encodings stay allowed.
        assert!(!is_network_unc_path(r"//?\C:\Users\Alice\a.png"));
        assert!(!is_network_unc_path(r"\\?/C:/Users/Alice/a.png"));
        assert!(!is_network_unc_path(r"//.\PhysicalDrive0"));
        assert!(!is_network_unc_path("file:////%3F/C:/Users/Alice/a.png"));
        assert!(!is_network_unc_path("file:////%2E/PhysicalDrive0"));
        assert!(!is_network_unc_path("file:///%5C%5C%20"));
        assert!(!is_network_unc_path(
            "file://localhost//?/C:/Users/Alice/a.png"
        ));
        assert!(!is_network_unc_path("file://%2Fnas-offline/share/a.png"));
    }

    #[test]
    fn property_network_unc_consistently_classifies_remote_hosts_and_local_paths() {
        const REMOTE_HOSTS: &[&str] = &[
            "fileserver",
            "192.168.1.50",
            "[2001:db8::1]",
            "[fe80::1]",
            "nas.corp.local",
        ];
        const SHARES: &[&str] = &["share/doc.pdf", "public/a%20b.png", "team/sub/item.txt"];
        const SCHEMES: &[&str] = &["file://", "FILE://", "File://"];

        for &host in REMOTE_HOSTS {
            for &share in SHARES {
                assert!(is_network_unc_path(&format!("//{host}/{share}")));
                for &scheme in SCHEMES {
                    assert!(is_network_unc_path(&format!("{scheme}{host}/{share}")));
                    assert!(is_network_unc_path(&format!("{scheme}//{host}/{share}")));
                    assert!(is_network_unc_path(&format!("{scheme}///{host}/{share}")));
                    assert!(is_network_unc_path(&format!("{scheme}/%2F{host}/{share}")));
                    assert!(is_network_unc_path(&format!(
                        "{scheme}/%2F%2F{host}/{share}"
                    )));
                }
            }
        }

        const LOCAL_URIS: &[&str] = &[
            "file:///Users/alice/a.png",
            "file:///C:/Users/alice/a.png",
            "file:///C%3A/Users/alice/a.png",
            "file://localhost/Users/alice/a.png",
            "FILE://LOCALHOST/C:/Users/alice/a.png",
            "file:////?/C:/Users/alice/a.png",
            "file:////./PhysicalDrive0",
        ];
        for &uri in LOCAL_URIS {
            assert!(!is_network_unc_path(uri), "expected local URI: {uri}");
        }
    }

    #[test]
    fn normalize_source_window_title_strips_app_suffixes_dedups_and_truncates_utf8() {
        assert_eq!(
            normalize_source_window_title(
                Some("Issue #12 · GXSZone/ClipboardX - Google Chrome"),
                Some("chrome.exe"),
            )
            .as_deref(),
            Some("Issue #12 · GXSZone/ClipboardX")
        );
        assert_eq!(
            normalize_source_window_title(
                Some("README.md - ClipboardX - Visual Studio Code"),
                Some("Code"),
            )
            .as_deref(),
            Some("README.md - ClipboardX")
        );
        assert_eq!(
            normalize_source_window_title(
                Some("设计评审文档 - 个人 - Microsoft\u{200B} Edge"),
                Some("msedge.exe"),
            )
            .as_deref(),
            Some("设计评审文档")
        );
        // Redundant pure-app titles collapse to `None`.
        assert_eq!(
            normalize_source_window_title(Some("Visual Studio Code"), Some("Code")),
            None
        );
        assert_eq!(
            normalize_source_window_title(Some("Google Chrome"), Some("Google Chrome")),
            None
        );
        assert_eq!(
            normalize_source_window_title(Some("Terminal"), Some("terminal.exe")),
            None
        );
        assert_eq!(
            normalize_source_window_title(Some("  \u{200B}\r\n  "), Some("App")),
            None
        );

        // Long CJK + ASCII titles truncate safely within `MAX_SOURCE_WINDOW_TITLE_CHARS`.
        let long = "超长标题测试".repeat(30);
        let cleaned = normalize_source_window_title(Some(&long), Some("Browser"));
        assert!(cleaned.is_some());
        if let Some(title) = cleaned {
            assert!(title.chars().count() <= MAX_SOURCE_WINDOW_TITLE_CHARS);
            assert!(title.ends_with('…'));
        }
    }
}
