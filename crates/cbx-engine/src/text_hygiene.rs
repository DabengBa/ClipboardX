//! Preview text sanitization (BiDi overrides, zero-width invisibles, and Emoji ZWJ hygiene),
//! grapheme-cluster-safe preview truncation, secret pattern detection, bounded ignore-regex
//! validation, byte-size formatting, and ordered plain-text multi-selection concatenation.

use std::sync::OnceLock;

use cbx_model::{META_KEY_SOURCE_WINDOW_TITLE, normalize_source_window_title};
use regex::{Regex, RegexBuilder};
use serde_json::{Map, Value};

use crate::search::MAX_REGEX_PATTERN_BYTES;

pub(crate) const SEARCH_TEXT_INDEX_LIMIT_BYTES: usize = 64 * 1024;
pub(crate) const PREVIEW_TRUNCATE_CHARS: usize = 240;
const MAX_REGEX_SIZE_LIMIT: usize = 256 * 1024;
const MAX_SECRET_SCAN_BYTES: usize = 256 * 1024;
const STREAMING_PREVIEW_SCAN_CAP_BYTES: usize = 16 * 1024;
const MAX_SINGLE_GRAPHEME_CODEPOINTS: usize = 32;

/// Returns `true` for invisible formatting, BiDi override/isolate, and zero-width characters
/// stripped unconditionally from display-only previews (`U+FFFC`, BiDi controls, `U+FEFF` BOM,
/// `U+200B` ZWSP, `U+200C` ZWNJ, `U+2060` Word Joiner, and `U+00AD` Soft Hyphen).
const fn is_stripped_invisible_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{FFFC}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{061C}'
            | '\u{FEFF}'
            | '\u{200B}'
            | '\u{200C}'
            | '\u{2060}'
            | '\u{00AD}'
    )
}

const fn is_line_or_tab_break(ch: char) -> bool {
    matches!(
        ch,
        '\r' | '\n' | '\t' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
    )
}

/// Returns `true` when `ch` is an Emoji or pictographic symbol capable of participating in a
/// valid Unicode Emoji `U+200D` (ZWJ) ligature sequence.
const fn is_emoji_pictographic(ch: char) -> bool {
    matches!(
        ch,
        '\u{1F000}'..='\u{1FAFF}'
            | '\u{2600}'..='\u{27BF}'
            | '\u{2300}'..='\u{23FF}'
            | '\u{2B50}'
            | '\u{2B55}'
            | '\u{203C}'
            | '\u{2049}'
            | '\u{2122}'
            | '\u{2139}'
            | '\u{2194}'..='\u{21AA}'
            | '\u{25AA}'..='\u{25FE}'
            | '\u{2934}'..='\u{2935}'
            | '\u{3030}'
            | '\u{303D}'
            | '\u{3297}'
            | '\u{3299}'
            | '\u{00A9}'
            | '\u{00AE}'
    )
}

const fn is_emoji_zwj_trailing_modifier(ch: char) -> bool {
    matches!(
        ch,
        '\u{FE0E}' | '\u{FE0F}' | '\u{1F3FB}'..='\u{1F3FF}' | '\u{E0020}'..='\u{E007F}'
    )
}

fn ends_with_emoji_cluster(out: &str) -> bool {
    for ch in out.chars().rev() {
        if is_emoji_zwj_trailing_modifier(ch) {
            continue;
        }
        return is_emoji_pictographic(ch);
    }
    false
}

fn next_significant_is_emoji(mut iter: std::str::Chars<'_>) -> bool {
    for ch in &mut iter {
        if is_stripped_invisible_char(ch) {
            continue;
        }
        return is_emoji_pictographic(ch);
    }
    false
}

/// Sanitizes display-only `preview_text` by stripping `U+FFFC`, BiDi overrides/isolates, BOM,
/// isolated zero-width invisibles (`U+200B`, `U+200C`, `U+2060`, `U+00AD`), and dangling `U+200D`
/// joiners (at string edges, adjacent to whitespace, or outside Emoji sequences), while
/// preserving valid `U+200D` (ZWJ) links between two non-empty Emoji and folding whitespace.
///
/// Raw `payload_inline` and `blob_ref` bytes always remain untouched.
pub fn sanitize_preview_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    let mut chars = raw.chars();

    while let Some(ch) = chars.next() {
        if is_stripped_invisible_char(ch) {
            continue;
        }
        if ch == '\u{200D}' {
            if !pending_space
                && ends_with_emoji_cluster(&out)
                && next_significant_is_emoji(chars.clone())
            {
                out.push('\u{200D}');
            }
            continue;
        }
        if is_line_or_tab_break(ch) {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        if ch == ' ' {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }

    out
}

const fn is_regional_indicator(ch: char) -> bool {
    matches!(ch, '\u{1F1E6}'..='\u{1F1FF}')
}

const fn is_grapheme_extending_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{FE00}'..='\u{FE0F}'
            | '\u{E0100}'..='\u{E01EF}'
            | '\u{1F3FB}'..='\u{1F3FF}'
            | '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

/// Returns `true` if splitting right before `next` (given `prev` and `regional_indicator_run`
/// immediately preceding `next`) preserves Unicode extended grapheme clusters (Emoji ZWJ
/// sequences, skin tones, variation selectors, combining diacritics, keycaps, tag flags, and
/// paired regional indicator flags).
const fn is_safe_grapheme_boundary(prev: char, next: char, regional_indicator_run: usize) -> bool {
    if prev == '\u{200D}' || next == '\u{200D}' {
        return false;
    }
    if prev == '\r' && next == '\n' {
        return false;
    }
    if is_grapheme_extending_mark(next) {
        return false;
    }
    if is_regional_indicator(next) && !regional_indicator_run.is_multiple_of(2) {
        return false;
    }
    true
}

/// Truncates an already-sanitized string to at most `max_chars` Unicode scalar values along a
/// grapheme-cluster-safe boundary, appending `'…'` when truncated.
pub(crate) fn truncate_sanitized_grapheme_safe(sanitized: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return if sanitized.is_empty() {
            String::new()
        } else {
            "…".to_owned()
        };
    }

    let mut iter = sanitized.char_indices();
    let Some((_, mut prev_ch)) = iter.next() else {
        return String::new();
    };

    let mut char_count = 1usize;
    let mut ri_run = usize::from(is_regional_indicator(prev_ch));
    let mut last_safe_byte: Option<usize> = None;
    let mut hard_cap_byte: usize = prev_ch.len_utf8();

    for (byte_idx, ch) in iter {
        let safe_here = is_safe_grapheme_boundary(prev_ch, ch, ri_run);
        if char_count <= max_chars && safe_here {
            last_safe_byte = Some(byte_idx);
        }

        if char_count >= max_chars {
            if let Some(safe_end) = last_safe_byte {
                let mut out = sanitized[..safe_end].to_owned();
                out.push('…');
                return out;
            }
            if safe_here {
                let mut out = sanitized[..byte_idx].to_owned();
                out.push('…');
                return out;
            }
            if char_count >= max_chars.saturating_add(MAX_SINGLE_GRAPHEME_CODEPOINTS) {
                let mut out = sanitized[..hard_cap_byte].to_owned();
                out.push('…');
                return out;
            }
        }

        char_count += 1;
        if char_count == max_chars {
            hard_cap_byte = byte_idx + ch.len_utf8();
        }
        if is_regional_indicator(ch) {
            ri_run += 1;
        } else {
            ri_run = 0;
        }
        prev_ch = ch;
    }

    sanitized.to_owned()
}

/// Returns `true` when `text` contains a high-confidence secret credential pattern such as
/// PEM private key headers (`-----BEGIN ... PRIVATE KEY-----`), GitHub tokens (`ghp_`, `gho_`,
/// `github_pat_`), OpenAI or Anthropic API keys (`sk-`, `sk-ant-`, `sk-proj-`), AWS Access Keys
/// (`AKIA[0-9A-Z]{16}`), Stripe live keys, Slack tokens, or Google API keys.
///
/// Designed to avoid false positives on ordinary source code and prose while staying bounded
/// by `RegexBuilder::size_limit(256 * 1024)`.
pub fn is_high_confidence_secret_text(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let slice = truncate_utf8_bytes(text, MAX_SECRET_SCAN_BYTES);

    static HIGH_CONFIDENCE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let direct_re = HIGH_CONFIDENCE_RE.get_or_init(|| {
        RegexBuilder::new(concat!(
            r"-----BEGIN [A-Z0-9 ]{0,32}PRIVATE KEY-----",
            r"|(?:^|[^A-Za-z0-9_])(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,255}(?:$|[^A-Za-z0-9_])",
            r"|(?:^|[^A-Za-z0-9_])github_pat_[A-Za-z0-9_]{22,255}(?:$|[^A-Za-z0-9_])",
            r"|(?:^|[^A-Za-z0-9_-])sk-ant-[A-Za-z0-9_-]{20,255}(?:$|[^A-Za-z0-9_-])",
            r"|(?:^|[^A-Za-z0-9_-])sk-proj-[A-Za-z0-9_-]{20,255}(?:$|[^A-Za-z0-9_-])",
            r"|(?:^|[^A-Za-z0-9])(?:AKIA|ASIA)[0-9A-Z]{16}(?:$|[^A-Za-z0-9])",
            r"|(?:^|[^A-Za-z0-9_])(?:sk|rk)_live_[A-Za-z0-9]{20,255}(?:$|[^A-Za-z0-9_])",
            r"|(?:^|[^A-Za-z0-9_-])xox[bpoa]-[A-Za-z0-9-]{20,255}(?:$|[^A-Za-z0-9_-])",
            r"|(?:^|[^A-Za-z0-9_-])AIza[0-9A-Za-z_-]{35}(?:$|[^A-Za-z0-9_-])",
        ))
        .size_limit(MAX_REGEX_SIZE_LIMIT)
        .dfa_size_limit(MAX_REGEX_SIZE_LIMIT)
        .build()
        .ok()
    });
    if direct_re.as_ref().is_some_and(|re| re.is_match(slice)) {
        return true;
    }

    // Classic `sk-<alnum>` API keys: require mixed digits and letters to avoid false positives
    // on plain English identifiers or hyphenated CSS tokens.
    static CLASSIC_SK_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let sk_re = CLASSIC_SK_RE.get_or_init(|| {
        RegexBuilder::new(r"(?:^|[^A-Za-z0-9_-])(sk-([A-Za-z0-9]{20,255}))(?:$|[^A-Za-z0-9_-])")
            .size_limit(MAX_REGEX_SIZE_LIMIT)
            .dfa_size_limit(MAX_REGEX_SIZE_LIMIT)
            .build()
            .ok()
    });
    if let Some(re) = sk_re.as_ref() {
        for caps in re.captures_iter(slice) {
            if let Some(body) = caps.get(2).map(|m| m.as_str()) {
                let has_alpha = body.bytes().any(|b| b.is_ascii_alphabetic());
                let has_digit = body.bytes().any(|b| b.is_ascii_digit());
                if has_alpha && has_digit {
                    return true;
                }
            }
        }
    }

    false
}

fn compile_ignore_regex(pattern: &str) -> Result<Regex, String> {
    let pat = pattern.trim();
    if pat.is_empty() {
        return Err("ignore regex pattern must not be empty".to_owned());
    }
    if pat.len() > MAX_REGEX_PATTERN_BYTES {
        return Err(format!(
            "ignore regex pattern exceeds {MAX_REGEX_PATTERN_BYTES} bytes"
        ));
    }
    RegexBuilder::new(pat)
        .size_limit(MAX_REGEX_SIZE_LIMIT)
        .dfa_size_limit(MAX_REGEX_SIZE_LIMIT)
        .build()
        .map_err(|err| err.to_string())
}

/// Validates a user-defined ignore regex pattern using the exact same length and
/// NFA/DFA size bounds enforced by [`matches_any_ignore_regex`].
pub fn validate_ignore_regex(pattern: &str) -> Result<(), String> {
    compile_ignore_regex(pattern).map(|_| ())
}

/// Evaluates user-defined ignore regex rules against `text`.
/// Invalid, oversized (> 512 bytes), or size-limit-exceeding patterns are safely skipped.
pub fn matches_any_ignore_regex(text: &str, rules: &[String]) -> bool {
    if text.is_empty() || rules.is_empty() {
        return false;
    }
    for rule in rules {
        let Ok(re) = compile_ignore_regex(rule) else {
            continue;
        };
        if re.is_match(text) {
            return true;
        }
    }
    false
}

/// Formats a raw byte count into human-readable `B`, `KB`, or `MB` units.
pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Concatenates non-empty plain-text segments in selection order separated by `separator`.
pub fn merge_plain_texts_in_order(segments: &[String], separator: &str) -> String {
    segments
        .iter()
        .filter(|segment| !segment.is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(separator)
}

/// Truncates `s` to at most `max_bytes` along a valid UTF-8 character boundary.
pub(crate) fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Sanitizes and truncates `s` to [`PREVIEW_TRUNCATE_CHARS`] along a grapheme-cluster-safe
/// boundary in bounded `O(1)` time even on multi-megabyte inputs.
pub(crate) fn truncate_preview(s: &str) -> String {
    if s.len() <= STREAMING_PREVIEW_SCAN_CAP_BYTES {
        let sanitized = sanitize_preview_text(s);
        return truncate_sanitized_grapheme_safe(&sanitized, PREVIEW_TRUNCATE_CHARS);
    }

    let head = truncate_utf8_bytes(s, STREAMING_PREVIEW_SCAN_CAP_BYTES);
    let sanitized_head = sanitize_preview_text(head);
    if sanitized_head.chars().count() > PREVIEW_TRUNCATE_CHARS {
        return truncate_sanitized_grapheme_safe(&sanitized_head, PREVIEW_TRUNCATE_CHARS);
    }

    let sanitized_full = sanitize_preview_text(s);
    truncate_sanitized_grapheme_safe(&sanitized_full, PREVIEW_TRUNCATE_CHARS)
}

/// Sanitizes a captured foreground window title before persistence:
/// - Suppresses the title when `suppress_for_sensitive_item` is set (shoulder-surfing protection
///   for detected credentials).
/// - Applies [`normalize_source_window_title`] to strip BiDi controls, redundant app/browser
///   suffixes, duplicate pure-app names, and oversized length.
/// - Drops titles that themselves contain high-confidence secret credentials.
pub fn sanitize_captured_source_window_title(
    raw_title: Option<&str>,
    source_app_name: Option<&str>,
    suppress_for_sensitive_item: bool,
) -> Option<String> {
    if suppress_for_sensitive_item {
        return None;
    }
    let cleaned = normalize_source_window_title(raw_title, source_app_name)?;
    if is_high_confidence_secret_text(&cleaned) {
        return None;
    }
    Some(cleaned)
}

/// Inserts a cleaned `source_window_title` field into `meta` when present and safe.
pub(crate) fn attach_source_window_title_meta(
    meta: &mut Map<String, Value>,
    raw_title: Option<&str>,
    source_app_name: Option<&str>,
    suppress_for_sensitive_item: bool,
) {
    if let Some(title) = sanitize_captured_source_window_title(
        raw_title,
        source_app_name,
        suppress_for_sensitive_item,
    ) {
        meta.insert(
            META_KEY_SOURCE_WINDOW_TITLE.to_owned(),
            Value::String(title),
        );
    }
}

/// Extracts and re-normalizes `source_window_title` from a serialized `meta_json` payload.
pub fn extract_source_window_title_from_meta(
    meta_json: &str,
    source_app_name: Option<&str>,
) -> Option<String> {
    if meta_json.is_empty() || !meta_json.contains(META_KEY_SOURCE_WINDOW_TITLE) {
        return None;
    }
    let val = serde_json::from_str::<Value>(meta_json).ok()?;
    let raw = val.get(META_KEY_SOURCE_WINDOW_TITLE)?.as_str()?;
    sanitize_captured_source_window_title(Some(raw), source_app_name, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_confidence_secret_and_ignore_regex_filters_are_accurate_and_safe() {
        assert!(is_high_confidence_secret_text(
            "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----"
        ));
        assert!(is_high_confidence_secret_text(
            "-----BEGIN RSA PRIVATE KEY-----\nMIIE..."
        ));
        assert!(is_high_confidence_secret_text(
            "export TOKEN=ghp_AbCdEfGhIjKlMnOpQrStUvWxYz1234567890"
        ));
        assert!(is_high_confidence_secret_text(
            "gho_1234567890abcdef1234567890abcdef"
        ));
        assert!(is_high_confidence_secret_text(
            "github_pat_11ABCDEF0123456789_abcdef0123456789"
        ));
        assert!(is_high_confidence_secret_text(
            "OPENAI_API_KEY=sk-AbCdEf1234567890GhIjKlMn"
        ));
        assert!(is_high_confidence_secret_text(
            "sk-ant-api03-AbCdEf1234567890XyZ98765432"
        ));
        assert!(is_high_confidence_secret_text(
            "aws_access_key_id = AKIAIOSFODNN7EXAMPLE"
        ));

        assert!(!is_high_confidence_secret_text(
            "fn detect(s: &str) -> bool { s.starts_with(\"ghp_\") || s.starts_with(\"sk-\") }"
        ));
        assert!(!is_high_confidence_secret_text(
            "const CLASS = \"sk-button-primary-large-disabled\";"
        ));
        assert!(!is_high_confidence_secret_text(
            "const DOC = \"-----BEGIN ... PRIVATE KEY-----\";"
        ));
        assert!(!is_high_confidence_secret_text("AKIA12345"));
        assert!(!is_high_confidence_secret_text(""));

        let rules = vec![
            "[invalid-unclosed".to_owned(),
            "a".repeat(MAX_REGEX_PATTERN_BYTES + 10),
            "a{100000}".to_owned(),
            r"^SECRET_PREFIX_\d{4}$".to_owned(),
        ];
        assert!(matches_any_ignore_regex("SECRET_PREFIX_2026", &rules));
        assert!(!matches_any_ignore_regex("ordinary clipboard line", &rules));
    }

    #[test]
    fn validate_ignore_regex_enforces_empty_length_syntax_and_size_limits() {
        assert!(validate_ignore_regex("").is_err());
        assert!(validate_ignore_regex("   \t\n").is_err());
        assert!(validate_ignore_regex(&"a".repeat(MAX_REGEX_PATTERN_BYTES + 1)).is_err());
        assert!(validate_ignore_regex("[unclosed(").is_err());
        assert!(validate_ignore_regex("a{100000}").is_err());

        assert!(validate_ignore_regex(&"a".repeat(MAX_REGEX_PATTERN_BYTES)).is_ok());
        assert!(validate_ignore_regex(r"  ^SECRET_PREFIX_\d{4}$  ").is_ok());
    }

    #[test]
    fn merges_plain_texts_in_selection_order_skipping_empty_segments() {
        let segments = vec![
            "alpha".to_owned(),
            String::new(),
            "beta".to_owned(),
            "gamma".to_owned(),
        ];
        assert_eq!(
            merge_plain_texts_in_order(&segments, "\n"),
            "alpha\nbeta\ngamma"
        );
        assert_eq!(
            merge_plain_texts_in_order(&segments, " "),
            "alpha beta gamma"
        );
        assert_eq!(merge_plain_texts_in_order(&[String::new()], "\n"), "");
    }

    #[test]
    fn sanitize_preview_strips_zero_width_invisibles_and_dangling_zwj_while_preserving_emoji_zwj() {
        // Isolated zero-width invisibles (ZWSP, ZWNJ, Word Joiner, Soft Hyphen) and text-injected ZWJ.
        let dirty = "\u{200D}He\u{200B}ll\u{200C}o\u{2060}Wo\u{00AD}rld\u{200D}!";
        assert_eq!(sanitize_preview_text(dirty), "HelloWorld!");

        // Valid Emoji ZWJ sequences (family, rainbow flag with FE0F, skin-tone technologist) stay intact.
        let emoji_line = "\u{200D}Team 👨‍👩‍👧‍👦 🏳️‍🌈 👩🏽‍💻 \u{200D}👨\u{200D} 👩\u{200D}";
        assert_eq!(sanitize_preview_text(emoji_line), "Team 👨‍👩‍👧‍👦 🏳️‍🌈 👩🏽‍💻 👨 👩");
    }

    #[test]
    fn truncate_preview_never_splits_zwj_skin_tones_flags_or_combining_diacritics() {
        // 1. Family Emoji ZWJ cluster ("👨‍👩‍👧‍👦" = 7 code points) straddling PREVIEW_TRUNCATE_CHARS (240).
        let prefix_237 = "a".repeat(237);
        let family_input = format!("{prefix_237}👨‍👩‍👧‍👦tail");
        let family_trunc = truncate_preview(&family_input);
        assert_eq!(family_trunc, format!("{prefix_237}…"));
        assert!(!family_trunc.ends_with("\u{200D}…"));

        // 2. Skin-tone modifier ("👋🏽" = 2 code points) right at boundary 240 (char 240 is 👋, 241 is 🏽).
        let prefix_239 = "b".repeat(239);
        let wave_input = format!("{prefix_239}👋🏽tail");
        let wave_trunc = truncate_preview(&wave_input);
        assert_eq!(wave_trunc, format!("{prefix_239}…"));

        // 3. Regional Indicator flag ("🇨🇳" = 2 code points) right at boundary 240 (char 240 is 🇨, 241 is 🇳).
        let flag_input = format!("{prefix_239}🇨🇳🇺🇸");
        let flag_trunc = truncate_preview(&flag_input);
        assert_eq!(flag_trunc, format!("{prefix_239}…"));

        // Two consecutive flags where the first flag ("🇨🇳") finishes right at 240: safe to break between 🇨🇳 and 🇺🇸!
        let prefix_238 = "c".repeat(238);
        let two_flags = format!("{prefix_238}🇨🇳🇺🇸");
        assert_eq!(truncate_preview(&two_flags), format!("{prefix_238}🇨🇳…"));

        // 4. Combining acute accent ("e\u{0301}" = 2 code points) right at boundary 240.
        let accent_input = format!("{prefix_239}e\u{0301}clair");
        let accent_trunc = truncate_preview(&accent_input);
        assert_eq!(accent_trunc, format!("{prefix_239}…"));

        // Direct small-limit unit verification across all 4 clusters.
        assert_eq!(truncate_sanitized_grapheme_safe("x👨‍👩‍👧‍👦y", 3), "x…");
        assert_eq!(truncate_sanitized_grapheme_safe("x👋🏽y", 2), "x…");
        assert_eq!(truncate_sanitized_grapheme_safe("x🇨🇳y", 2), "x…");
        assert_eq!(truncate_sanitized_grapheme_safe("xe\u{0301}y", 2), "x…");
    }

    #[test]
    fn sanitize_captured_source_window_title_blocks_sensitive_items_and_secret_titles() {
        assert_eq!(
            sanitize_captured_source_window_title(
                Some("Issue #12 · ClipboardX - Google Chrome"),
                Some("chrome.exe"),
                false,
            )
            .as_deref(),
            Some("Issue #12 · ClipboardX")
        );
        // Suppress window title when the copied clip itself is a masked sensitive credential.
        assert_eq!(
            sanitize_captured_source_window_title(
                Some("Production Secrets - 1Password"),
                Some("Browser"),
                true,
            ),
            None
        );
        // Drop any window title that embeds a high-confidence API token.
        assert_eq!(
            sanitize_captured_source_window_title(
                Some("Debug ghp_0123456789abcdef0123456789abcdef0123 - Terminal"),
                Some("Terminal"),
                false,
            ),
            None
        );
        let meta = serde_json::json!({
            "chars": 12,
            "source_window_title": "main.rs - ClipboardX - Visual Studio Code"
        })
        .to_string();
        assert_eq!(
            extract_source_window_title_from_meta(&meta, Some("Code")).as_deref(),
            Some("main.rs - ClipboardX")
        );
        assert_eq!(
            extract_source_window_title_from_meta("{}", Some("Code")),
            None
        );
    }

    #[test]
    fn property_normalize_source_window_title_is_idempotent_bounded_and_never_echoes_app() {
        let apps: &[Option<&str>] = &[
            None,
            Some("Code"),
            Some("chrome.exe"),
            Some("msedge.exe"),
            Some("Safari"),
            Some("WeChat"),
            Some("Terminal"),
        ];
        let titles: &[&str] = &[
            "",
            "   \t\r\n\u{200B}\u{202E}",
            "Code",
            "Visual Studio Code",
            "Google Chrome",
            "Microsoft Edge",
            "Issue #12 · ClipboardX - Google Chrome",
            "README.md - ClipboardX - Visual Studio Code",
            "架构评审 - 个人 - Microsoft Edge",
            "Safari — Apple Developer",
            "WeChat",
            "会议纪要 | 飞书",
            "a\u{202E}b\u{FEFF}c\n\td - Profile 1 - Google Chrome",
            "超级长的网页文章标题用于测试多字节UTF8截断边界_0123456789_ABCDEFGHIJKLMNOPQRSTUVWXYZ_中文标题不会被截断破坏UTF8字符完整性_TAIL_END",
        ];

        for &app in apps {
            for &raw in titles {
                let once = normalize_source_window_title(Some(raw), app);
                if let Some(ref cleaned) = once {
                    assert!(!cleaned.is_empty());
                    assert!(
                        cleaned.chars().count() <= cbx_model::MAX_SOURCE_WINDOW_TITLE_CHARS,
                        "cleaned title exceeded char cap: {cleaned}"
                    );
                    assert!(
                        !cleaned.chars().any(|c| c.is_control()),
                        "cleaned title must not retain control chars: {cleaned:?}"
                    );
                    if let Some(app_name) = app {
                        let stem = app_name
                            .strip_suffix(".exe")
                            .or_else(|| app_name.strip_suffix(".EXE"))
                            .unwrap_or(app_name);
                        assert!(
                            !cleaned.eq_ignore_ascii_case(app_name)
                                && !cleaned.eq_ignore_ascii_case(stem),
                            "cleaned title `{cleaned}` must not echo app `{app_name}`"
                        );
                    }
                    let twice = normalize_source_window_title(Some(cleaned), app);
                    assert_eq!(twice.as_deref(), Some(cleaned.as_str()));
                }
            }
        }
    }
}
