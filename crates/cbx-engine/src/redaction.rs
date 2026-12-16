//! Pluggable layered display-time redaction engine.
//!
//! Combines built-in zero-dependency offline deterministic and entropy detectors (Layer 1)
//! with an extensible [`SensitiveDetector`] trait for optional out-of-process semantic guard
//! plugins (Layer 2). Redaction runs strictly on display paths so stored clipboard histories
//! stay lossless and toggling preview masking takes effect immediately across all items.

use std::cmp::Reverse;
use std::sync::OnceLock;

use cbx_model::{PreviewRedaction, RedactionLayer, RedactionSpan, SensitiveKind};

use crate::semantic::{is_email, shannon_entropy};

/// Upper byte bound scanned per preview redaction invocation (`64 KiB`).
pub const MAX_REDACTION_SCAN_BYTES: usize = 64 * 1024;

/// Policy controlling which [`SensitiveKind`] categories are redacted by a detector layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedactionPolicy {
    pub mask_secrets: bool,
    pub mask_private_keys: bool,
    pub mask_bearer_tokens: bool,
    pub mask_secret_assignments: bool,
    pub mask_phones: bool,
    pub mask_emails: bool,
    pub mask_payment_cards: bool,
    pub mask_national_ids: bool,
}

impl Default for RedactionPolicy {
    /// Default zero-dependency shield covering credentials, private keys, bearer tokens,
    /// secret assignments, payment cards (Luhn-validated), national IDs (checksum-validated),
    /// and mainland mobile numbers while keeping routine work email addresses readable.
    fn default() -> Self {
        Self {
            mask_secrets: true,
            mask_private_keys: true,
            mask_bearer_tokens: true,
            mask_secret_assignments: true,
            mask_phones: true,
            mask_emails: false,
            mask_payment_cards: true,
            mask_national_ids: true,
        }
    }
}

impl RedactionPolicy {
    /// Strict policy enabling every built-in sensitive category, including email addresses.
    pub const fn strict() -> Self {
        Self {
            mask_secrets: true,
            mask_private_keys: true,
            mask_bearer_tokens: true,
            mask_secret_assignments: true,
            mask_phones: true,
            mask_emails: true,
            mask_payment_cards: true,
            mask_national_ids: true,
        }
    }

    pub const fn allows(self, kind: SensitiveKind) -> bool {
        match kind {
            SensitiveKind::Secret => self.mask_secrets,
            SensitiveKind::PrivateKey => self.mask_private_keys,
            SensitiveKind::BearerToken => self.mask_bearer_tokens,
            SensitiveKind::SecretAssignment => self.mask_secret_assignments,
            SensitiveKind::Phone => self.mask_phones,
            SensitiveKind::Email => self.mask_emails,
            SensitiveKind::PaymentCard => self.mask_payment_cards,
            SensitiveKind::NationalId => self.mask_national_ids,
        }
    }
}

/// Pluggable detector contract implemented by both built-in deterministic rules (Layer 1)
/// and optional external sandboxed PII plugins (Layer 2).
pub trait SensitiveDetector: Send + Sync {
    fn layer(&self) -> RedactionLayer;
    fn detect_spans(&self, text: &str) -> Vec<RedactionSpan>;
}

/// Built-in Layer 1 zero-dependency deterministic and entropy span detector.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeterministicSpanDetector {
    policy: RedactionPolicy,
}

impl DeterministicSpanDetector {
    pub const fn new(policy: RedactionPolicy) -> Self {
        Self { policy }
    }
}

impl SensitiveDetector for DeterministicSpanDetector {
    fn layer(&self) -> RedactionLayer {
        RedactionLayer::Deterministic
    }

    fn detect_spans(&self, text: &str) -> Vec<RedactionSpan> {
        let scan_window = utf8_prefix_window(text, MAX_REDACTION_SCAN_BYTES);
        if scan_window.trim().is_empty() {
            return Vec::new();
        }

        let mut spans = Vec::new();
        if self.policy.mask_private_keys {
            collect_pem_private_key_spans(scan_window, &mut spans);
        }
        if self.policy.mask_secret_assignments {
            collect_secret_assignment_spans(scan_window, &mut spans);
        }
        if self.policy.mask_bearer_tokens {
            collect_bearer_token_spans(scan_window, &mut spans);
        }
        if self.policy.mask_secrets {
            collect_vendor_token_spans(scan_window, &mut spans);
            collect_standalone_high_entropy_span(scan_window, &mut spans);
        }
        if self.policy.mask_national_ids {
            collect_cn_national_id_spans(scan_window, &mut spans);
        }
        if self.policy.mask_payment_cards {
            collect_payment_card_spans(scan_window, &mut spans);
        }
        if self.policy.mask_phones {
            collect_cn_phone_spans(scan_window, &mut spans);
        }
        if self.policy.mask_emails {
            collect_email_spans(scan_window, &mut spans);
        }

        spans.retain(|s| self.policy.allows(s.kind));
        spans
    }
}

/// Layered display-time preview redactor combining instant zero-dependency deterministic detection
/// (Layer 1) with optional external plugin overlays (Layer 2).
pub struct LayeredPreviewRedactor {
    detectors: Vec<Box<dyn SensitiveDetector>>,
}

impl Default for LayeredPreviewRedactor {
    fn default() -> Self {
        Self {
            detectors: vec![Box::new(DeterministicSpanDetector::default())],
        }
    }
}

impl LayeredPreviewRedactor {
    /// Builds a layered redactor starting with a custom Layer 1 deterministic policy.
    pub fn with_policy(policy: RedactionPolicy) -> Self {
        Self {
            detectors: vec![Box::new(DeterministicSpanDetector::new(policy))],
        }
    }

    /// Registers an additional detector layer (for example an optional Layer 2 external plugin).
    pub fn with_detector(mut self, detector: Box<dyn SensitiveDetector>) -> Self {
        self.detectors.push(detector);
        self
    }

    /// Runs all configured layers over `raw` and returns a merged span-level redaction when at
    /// least one valid span matches.
    pub fn redact(&self, raw: &str) -> Option<PreviewRedaction> {
        if raw.trim().is_empty() {
            return None;
        }
        let mut collected = Vec::new();
        for detector in &self.detectors {
            collected.extend(detector.detect_spans(raw));
        }
        build_preview_redaction(raw, collected)
    }
}

/// Runs the shared default Layer 1 redactor over `raw` with zero per-call detector allocation.
pub fn redact_preview_text(raw: &str) -> Option<PreviewRedaction> {
    static DEFAULT_REDACTOR: OnceLock<LayeredPreviewRedactor> = OnceLock::new();
    DEFAULT_REDACTOR
        .get_or_init(LayeredPreviewRedactor::default)
        .redact(raw)
}

/// Normalizes, deduplicates, and merges candidate spans into non-overlapping UTF-8-safe ranges
/// and synthesizes the partial-redaction display string.
pub fn build_preview_redaction(
    raw: &str,
    mut spans: Vec<RedactionSpan>,
) -> Option<PreviewRedaction> {
    spans.retain(|s| {
        s.start < s.end
            && s.end <= raw.len()
            && raw.is_char_boundary(s.start)
            && raw.is_char_boundary(s.end)
    });
    if spans.is_empty() {
        return None;
    }

    spans.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| Reverse(a.kind.merge_priority()).cmp(&Reverse(b.kind.merge_priority())))
            .then_with(|| Reverse(a.end).cmp(&Reverse(b.end)))
    });

    let mut merged: Vec<RedactionSpan> = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(last) = merged.last_mut()
            && span.start < last.end
        {
            let span_higher_priority = span.kind.merge_priority() > last.kind.merge_priority()
                || (span.kind.merge_priority() == last.kind.merge_priority()
                    && span.confidence > last.confidence);
            if span.end > last.end {
                last.end = span.end;
            }
            if span_higher_priority {
                last.kind = span.kind;
                last.label = span.label;
                last.confidence = span.confidence;
                last.layer = span.layer;
            }
            continue;
        }
        merged.push(span);
    }

    let primary = merged.iter().max_by(|a, b| {
        a.kind
            .merge_priority()
            .cmp(&b.kind.merge_priority())
            .then_with(|| a.confidence.total_cmp(&b.confidence))
    })?;
    let primary_label = primary.label.clone();
    let primary_kind = primary.kind;

    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    for span in &merged {
        if span.start > cursor {
            out.push_str(&raw[cursor..span.start]);
        }
        let slice = &raw[span.start..span.end];
        out.push_str(&mask_span_slice(slice, span.kind));
        cursor = span.end;
    }
    if cursor < raw.len() {
        out.push_str(&raw[cursor..]);
    }

    Some(PreviewRedaction {
        primary_label,
        primary_kind,
        masked_text: out,
        spans: merged,
    })
}

/// Masks a single matched span while preserving minimal non-secret prefix/suffix cues so users
/// can still distinguish items in history lists without exposing sensitive middle characters.
pub fn mask_span_slice(slice: &str, kind: SensitiveKind) -> String {
    match kind {
        SensitiveKind::PrivateKey => {
            let first_line = slice
                .lines()
                .next()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .unwrap_or("-----BEGIN PRIVATE KEY-----");
            format!("{first_line} •••• [REDACTED]")
        }
        SensitiveKind::Phone => {
            let chars: Vec<char> = slice.chars().collect();
            if chars.len() >= 11 {
                let head: String = chars[..3].iter().collect();
                let tail: String = chars[chars.len() - 4..].iter().collect();
                format!("{head}••••{tail}")
            } else {
                mask_token_middle(slice)
            }
        }
        SensitiveKind::Email => {
            if let Some((local, domain)) = slice.split_once('@') {
                let chars: Vec<char> = local.chars().collect();
                if chars.len() <= 2 {
                    format!("••@{domain}")
                } else {
                    let head: String = chars[..2].iter().collect();
                    format!("{head}••••@{domain}")
                }
            } else {
                mask_token_middle(slice)
            }
        }
        SensitiveKind::PaymentCard => {
            let digits: Vec<char> = slice.chars().filter(char::is_ascii_digit).collect();
            if digits.len() >= 12 {
                let head: String = digits[..4].iter().collect();
                let tail: String = digits[digits.len() - 4..].iter().collect();
                format!("{head} •••• •••• {tail}")
            } else {
                mask_token_middle(slice)
            }
        }
        SensitiveKind::NationalId => {
            let chars: Vec<char> = slice.chars().collect();
            if chars.len() == 18 {
                let head: String = chars[..6].iter().collect();
                let tail: String = chars[14..].iter().collect();
                format!("{head}••••••••{tail}")
            } else {
                mask_token_middle(slice)
            }
        }
        SensitiveKind::Secret | SensitiveKind::BearerToken | SensitiveKind::SecretAssignment => {
            mask_token_middle(slice)
        }
    }
}

pub(crate) fn mask_token_middle(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    let len = chars.len();
    if len <= 8 {
        return "••••••••".to_owned();
    }
    let keep = if len >= 12 { 4 } else { 2 };
    let head: String = chars[..keep].iter().collect();
    let tail: String = chars[len - keep..].iter().collect();
    format!("{head}••••{tail}")
}

fn utf8_prefix_window(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

fn is_ascii_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
}

fn collect_pem_private_key_spans(text: &str, out: &mut Vec<RedactionSpan>) {
    let mut search_from = 0usize;
    while let Some(rel_start) = text[search_from..].find("-----BEGIN ") {
        let start = search_from + rel_start;
        let rest = &text[start..];
        let Some(header_end_rel) = rest.find("PRIVATE KEY-----") else {
            break;
        };
        let header_end = start + header_end_rel + "PRIVATE KEY-----".len();
        let after_header = &text[header_end..];
        let end = if let Some(end_marker_rel) = after_header.find("-----END ")
            && let Some(end_tail_rel) = after_header[end_marker_rel..].find("PRIVATE KEY-----")
        {
            header_end + end_marker_rel + end_tail_rel + "PRIVATE KEY-----".len()
        } else {
            text.trim_end().len().max(header_end)
        };
        out.push(RedactionSpan {
            start,
            end,
            kind: SensitiveKind::PrivateKey,
            label: "Private Key".to_owned(),
            confidence: 1.0,
            layer: RedactionLayer::Deterministic,
        });
        search_from = end;
    }
}

fn collect_secret_assignment_spans(text: &str, out: &mut Vec<RedactionSpan>) {
    let mut line_start = 0usize;
    for raw_line in text.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if let Some((val_rel_start, val_rel_end)) = find_secret_assignment_value_range(line) {
            out.push(RedactionSpan {
                start: line_start + val_rel_start,
                end: line_start + val_rel_end,
                kind: SensitiveKind::SecretAssignment,
                label: "Secret Assignment".to_owned(),
                confidence: 0.95,
                layer: RedactionLayer::Deterministic,
            });
        }
        line_start += raw_line.len();
    }
}

pub(crate) fn find_secret_assignment_value_range(line: &str) -> Option<(usize, usize)> {
    let eq_idx = line.find('=')?;
    let lhs = line[..eq_idx].trim();
    if lhs.is_empty() || lhs.len() > 64 || lhs.contains("://") {
        return None;
    }
    let key_last = lhs.split_whitespace().last().unwrap_or(lhs);
    let key_clean = key_last.trim_matches(['"', '\'']);
    let key_lower = key_clean.to_ascii_lowercase();
    let is_secret_key = key_lower.contains("api_key")
        || key_lower.contains("apikey")
        || key_lower.contains("secret")
        || key_lower.contains("password")
        || key_lower.contains("passwd")
        || key_lower.contains("access_token")
        || key_lower.contains("auth_token")
        || key_lower.contains("private_key");
    if !is_secret_key {
        return None;
    }

    let rhs_base = eq_idx + 1;
    let rhs = &line[rhs_base..];
    let leading_ws = rhs.len() - rhs.trim_start().len();
    let trimmed_start = rhs_base + leading_ws;
    let mut val_start = trimmed_start;
    let mut val_end = rhs_base + rhs.trim_end().len();

    if val_end > val_start && line.as_bytes()[val_end - 1] == b';' {
        val_end -= 1;
    }
    if val_end >= val_start + 2 {
        let first = line.as_bytes()[val_start];
        let last = line.as_bytes()[val_end - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            val_start += 1;
            val_end -= 1;
        }
    }
    if val_end <= val_start {
        return None;
    }

    let val = &line[val_start..val_end];
    if val.len() < 10 || val.contains(char::is_whitespace) || is_obvious_placeholder(val) {
        return None;
    }
    Some((val_start, val_end))
}

fn is_obvious_placeholder(val: &str) -> bool {
    let lower = val.to_ascii_lowercase();
    (val.starts_with("${") && val.ends_with('}'))
        || (val.starts_with('<') && val.ends_with('>'))
        || lower.starts_with("your_")
        || lower.starts_with("replace_")
        || lower == "changeme"
        || lower == "placeholder"
}

fn collect_bearer_token_spans(text: &str, out: &mut Vec<RedactionSpan>) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + 7 < bytes.len() {
        let prev_ok = i == 0 || !is_ascii_word_byte(bytes[i - 1]);
        if prev_ok && bytes[i..i + 7].eq_ignore_ascii_case(b"bearer ") {
            let mut tok_start = i + 7;
            while tok_start < bytes.len() && bytes[tok_start].is_ascii_whitespace() {
                tok_start += 1;
            }
            let mut tok_end = tok_start;
            while tok_end < bytes.len()
                && !bytes[tok_end].is_ascii_whitespace()
                && !matches!(
                    bytes[tok_end],
                    b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}'
                )
            {
                tok_end += 1;
            }
            if tok_end.saturating_sub(tok_start) >= 16 {
                out.push(RedactionSpan {
                    start: tok_start,
                    end: tok_end,
                    kind: SensitiveKind::BearerToken,
                    label: "Bearer Token".to_owned(),
                    confidence: 0.96,
                    layer: RedactionLayer::Deterministic,
                });
                i = tok_end;
                continue;
            }
        }
        i += 1;
    }
}

fn collect_vendor_token_spans(text: &str, out: &mut Vec<RedactionSpan>) {
    const PREFIXES: &[(&str, &str, usize)] = &[
        ("github_pat_", "GitHub Token", 24),
        ("sk-ant-", "Anthropic API Key", 24),
        ("sk-proj-", "API Secret Key", 24),
        ("sk_live_", "Stripe Live Key", 24),
        ("rk_live_", "Stripe Live Key", 24),
        ("ghp_", "GitHub Token", 24),
        ("gho_", "GitHub Token", 24),
        ("ghu_", "GitHub Token", 24),
        ("ghs_", "GitHub Token", 24),
        ("xoxb-", "Slack Token", 24),
        ("xoxp-", "Slack Token", 24),
        ("xoxa-", "Slack Token", 24),
        ("AIza", "Google API Key", 30),
        ("AKIA", "AWS Access Key", 20),
        ("sk-", "API Secret Key", 24),
    ];

    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !bytes[i].is_ascii() {
            i += 1;
            continue;
        }
        let prev_ok = i == 0 || !is_ascii_word_byte(bytes[i - 1]);
        if !prev_ok {
            i += 1;
            continue;
        }
        let rest = &text[i..];
        let mut matched: Option<(&str, usize)> = None;
        for &(prefix, label, min_len) in PREFIXES {
            if !rest.starts_with(prefix) {
                continue;
            }
            let mut end = i + prefix.len();
            while end < bytes.len() && is_token_byte(bytes[end]) {
                end += 1;
            }
            let token = &text[i..end];
            let valid = match prefix {
                "AKIA" => {
                    token.len() == 20
                        && token
                            .bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                }
                "sk-" => {
                    token.len() >= min_len
                        && token
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                        && token.bytes().any(|b| b.is_ascii_digit())
                }
                _ => token.len() >= min_len,
            };
            if valid {
                matched = Some((label, end));
                break;
            }
        }
        if let Some((label, end)) = matched {
            out.push(RedactionSpan {
                start: i,
                end,
                kind: SensitiveKind::Secret,
                label: label.to_owned(),
                confidence: 0.99,
                layer: RedactionLayer::Deterministic,
            });
            i = end;
        } else {
            i += 1;
        }
    }
}

fn collect_standalone_high_entropy_span(text: &str, out: &mut Vec<RedactionSpan>) {
    let trimmed = text.trim();
    if trimmed.contains(char::is_whitespace)
        || !(24..=256).contains(&trimmed.len())
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.starts_with("eyJ")
        || trimmed.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return;
    }
    let has_upper = trimmed.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = trimmed.bytes().any(|b| b.is_ascii_lowercase());
    let has_digit = trimmed.bytes().any(|b| b.is_ascii_digit());
    let entropy = shannon_entropy(trimmed);
    if has_upper && has_lower && has_digit && entropy >= 4.2 {
        let start = text.len() - text.trim_start().len();
        let end = start + trimmed.len();
        out.push(RedactionSpan {
            start,
            end,
            kind: SensitiveKind::Secret,
            label: "High-Entropy Secret".to_owned(),
            confidence: 0.88,
            layer: RedactionLayer::Deterministic,
        });
    }
}

fn is_numeric_boundary_before(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || (!bytes[idx - 1].is_ascii_alphanumeric() && !matches!(bytes[idx - 1], b'.' | b'_'))
}

fn is_numeric_boundary_after(bytes: &[u8], idx: usize) -> bool {
    idx >= bytes.len() || (!bytes[idx].is_ascii_alphanumeric() && bytes[idx] != b'_')
}

fn collect_cn_national_id_spans(text: &str, out: &mut Vec<RedactionSpan>) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + 18 <= bytes.len() {
        if bytes[i].is_ascii_digit()
            && is_numeric_boundary_before(bytes, i)
            && is_numeric_boundary_after(bytes, i + 18)
            && is_valid_cn_national_id(&bytes[i..i + 18])
        {
            out.push(RedactionSpan {
                start: i,
                end: i + 18,
                kind: SensitiveKind::NationalId,
                label: SensitiveKind::NationalId.default_label().to_owned(),
                confidence: 0.99,
                layer: RedactionLayer::Deterministic,
            });
            i += 18;
            continue;
        }
        i += 1;
    }
}

/// Validates an 18-character GB 11643 Chinese resident identity number (province range, birth date
/// bounds, and weighted modulo-11 check character).
pub fn is_valid_cn_national_id(bytes: &[u8]) -> bool {
    const WEIGHTS: [u32; 17] = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
    const CHECK_MAP: [u8; 11] = *b"10X98765432";

    if bytes.len() != 18 || !bytes[..17].iter().all(u8::is_ascii_digit) {
        return false;
    }
    let last = bytes[17].to_ascii_uppercase();
    if !last.is_ascii_digit() && last != b'X' {
        return false;
    }
    let province = (bytes[0] - b'0') * 10 + (bytes[1] - b'0');
    if !(11..=65).contains(&province) {
        return false;
    }
    let year = u32::from(bytes[6] - b'0') * 1000
        + u32::from(bytes[7] - b'0') * 100
        + u32::from(bytes[8] - b'0') * 10
        + u32::from(bytes[9] - b'0');
    let month = (bytes[10] - b'0') * 10 + (bytes[11] - b'0');
    let day = (bytes[12] - b'0') * 10 + (bytes[13] - b'0');
    if !(1900..=2099).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return false;
    }
    let sum: u32 = bytes[..17]
        .iter()
        .zip(WEIGHTS)
        .map(|(&b, w)| u32::from(b - b'0') * w)
        .sum();
    CHECK_MAP[(sum % 11) as usize] == last
}

fn collect_payment_card_spans(text: &str, out: &mut Vec<RedactionSpan>) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() || !is_numeric_boundary_before(bytes, i) {
            i += 1;
            continue;
        }
        let mut j = i;
        let mut digits = [0u8; 20];
        let mut digit_count = 0usize;
        let mut last_was_sep = false;
        while j < bytes.len() && digit_count < 20 {
            let b = bytes[j];
            if b.is_ascii_digit() {
                digits[digit_count] = b - b'0';
                digit_count += 1;
                last_was_sep = false;
                j += 1;
            } else if matches!(b, b' ' | b'-')
                && !last_was_sep
                && j + 1 < bytes.len()
                && bytes[j + 1].is_ascii_digit()
            {
                last_was_sep = true;
                j += 1;
            } else {
                break;
            }
        }
        let candidate_end = j;
        if (13..=19).contains(&digit_count)
            && is_numeric_boundary_after(bytes, candidate_end)
            && !(candidate_end - i == 18 && is_valid_cn_national_id(&bytes[i..candidate_end]))
            && is_plausible_payment_card(&digits[..digit_count])
        {
            out.push(RedactionSpan {
                start: i,
                end: candidate_end,
                kind: SensitiveKind::PaymentCard,
                label: SensitiveKind::PaymentCard.default_label().to_owned(),
                confidence: 0.96,
                layer: RedactionLayer::Deterministic,
            });
            i = candidate_end;
            continue;
        }
        i = candidate_end.max(i + 1);
    }
}

/// Validates a payment card digit sequence using standard IIN prefix filtering, non-triviality
/// checks, and the Luhn modulo-10 checksum.
pub fn is_plausible_payment_card(digits: &[u8]) -> bool {
    if !(13..=19).contains(&digits.len()) {
        return false;
    }
    // Common major card network leading digits: Visa (4), Mastercard/UnionPay (5, 6), Amex (3), JCB/2-series (2).
    if !matches!(digits[0], 2..=6) {
        return false;
    }
    if digits.iter().all(|&d| d == digits[0]) {
        return false;
    }
    // Reject 13-digit Unix millisecond timestamps (`17...` already excluded by leading digit check).
    let mut sum = 0u32;
    let mut double = false;
    for &d in digits.iter().rev() {
        let mut val = u32::from(d);
        if double {
            val *= 2;
            if val > 9 {
                val -= 9;
            }
        }
        sum += val;
        double = !double;
    }
    sum.is_multiple_of(10)
}

fn collect_cn_phone_spans(text: &str, out: &mut Vec<RedactionSpan>) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + 11 <= bytes.len() {
        if bytes[i] == b'1'
            && (b'3'..=b'9').contains(&bytes[i + 1])
            && is_numeric_boundary_before(bytes, i)
            && is_numeric_boundary_after(bytes, i + 11)
            && bytes[i + 2..i + 11].iter().all(u8::is_ascii_digit)
        {
            out.push(RedactionSpan {
                start: i,
                end: i + 11,
                kind: SensitiveKind::Phone,
                label: SensitiveKind::Phone.default_label().to_owned(),
                confidence: 0.92,
                layer: RedactionLayer::Deterministic,
            });
            i += 11;
            continue;
        }
        i += 1;
    }
}

fn collect_email_spans(text: &str, out: &mut Vec<RedactionSpan>) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'@' {
            i += 1;
            continue;
        }
        let mut start = i;
        while start > 0
            && (bytes[start - 1].is_ascii_alphanumeric()
                || matches!(bytes[start - 1], b'.' | b'_' | b'%' | b'+' | b'-'))
        {
            start -= 1;
        }
        let mut end = i + 1;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'.' | b'-'))
        {
            end += 1;
        }
        while end > i + 1 && bytes[end - 1] == b'.' {
            end -= 1;
        }
        let candidate = &text[start..end];
        if start < i && end > i + 1 && is_email(candidate) {
            out.push(RedactionSpan {
                start,
                end,
                kind: SensitiveKind::Email,
                label: SensitiveKind::Email.default_label().to_owned(),
                confidence: 0.95,
                layer: RedactionLayer::Deterministic,
            });
            i = end;
            continue;
        }
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockExternalPluginDetector;

    impl SensitiveDetector for MockExternalPluginDetector {
        fn layer(&self) -> RedactionLayer {
            RedactionLayer::ExternalPlugin
        }

        fn detect_spans(&self, text: &str) -> Vec<RedactionSpan> {
            let mut spans = Vec::new();
            if let Some(idx) = text.find("SuperSecretPhrase") {
                spans.push(RedactionSpan {
                    start: idx,
                    end: idx + "SuperSecretPhrase".len(),
                    kind: SensitiveKind::Secret,
                    label: "External Guard Secret".to_owned(),
                    confidence: 0.99,
                    layer: RedactionLayer::ExternalPlugin,
                });
            }
            spans
        }
    }

    #[test]
    fn redacts_embedded_secrets_assignments_and_structured_pii_preserving_context() {
        let env_block =
            "HOST=localhost\nAPI_KEY=ghp_AbCdEfGhIjKlMnOpQrStUvWxYz1234567890\nPHONE=13812345678";
        let Some(redacted) = redact_preview_text(env_block) else {
            panic!("expected redaction for env block");
        };
        assert!(redacted.masked_text.contains("HOST=localhost"));
        assert!(redacted.masked_text.contains("API_KEY=ghp_••••7890"));
        assert!(!redacted.masked_text.contains("IjKlMnOp"));
        assert!(redacted.masked_text.contains("PHONE=138••••5678"));
        assert!(!redacted.masked_text.contains("12345678"));

        // Luhn-valid Visa card (`4532 0151 1283 0366`) and valid GB 11643 ID (`11010519491231002X`).
        let pii = "卡号 4532 0151 1283 0366 身份证 11010519491231002X";
        let Some(pii_redacted) = redact_preview_text(pii) else {
            panic!("expected redaction for payment card and national ID");
        };
        assert!(pii_redacted.masked_text.contains("4532 •••• •••• 0366"));
        assert!(pii_redacted.masked_text.contains("110105••••••••002X"));
        assert!(!pii_redacted.masked_text.contains("0151 1283"));
        assert!(!pii_redacted.masked_text.contains("19491231"));
    }

    #[test]
    fn rejects_invalid_checksums_timestamps_and_ordinary_code_identifiers() {
        assert!(redact_preview_text("MainWindowView42").is_none());
        assert!(redact_preview_text("1700000123456").is_none());
        // Invalid Luhn digit (last digit flipped from 6 -> 7).
        assert!(redact_preview_text("order 4532 0151 1283 0367").is_none());
        // Invalid GB 11643 check digit (last char flipped from X -> 0).
        assert!(redact_preview_text("id 110105194912310020").is_none());
        // Routine email stays unmasked under default policy, masked under strict policy.
        assert!(redact_preview_text("alice@example.com").is_none());
        let strict = LayeredPreviewRedactor::with_policy(RedactionPolicy::strict());
        let Some(email_redacted) = strict.redact("Contact alice@example.com now") else {
            panic!("strict policy must mask email");
        };
        assert_eq!(email_redacted.masked_text, "Contact al••••@example.com now");
    }

    #[test]
    fn layered_redactor_composes_layer1_and_external_plugin_layer2_spans() {
        let layered =
            LayeredPreviewRedactor::default().with_detector(Box::new(MockExternalPluginDetector));
        let input = "token=ghp_AbCdEfGhIjKlMnOpQrStUvWxYz1234567890 note=SuperSecretPhrase";
        let Some(res) = layered.redact(input) else {
            panic!("expected combined Layer 1 + Layer 2 redaction");
        };
        assert!(res.masked_text.contains("ghp_••••7890"));
        assert!(res.masked_text.contains("Supe••••rase"));
        assert!(!res.masked_text.contains("SuperSecretPhrase"));
        assert!(
            res.spans
                .iter()
                .any(|s| s.layer == RedactionLayer::Deterministic)
        );
        assert!(
            res.spans
                .iter()
                .any(|s| s.layer == RedactionLayer::ExternalPlugin)
        );
    }

    #[test]
    fn property_malformed_plugin_spans_and_multibyte_utf8_never_panic_or_split_chars() {
        let samples = [
            "你好🌟世界 13812345678 ghp_AbCdEfGhIjKlMnOpQrStUvWxYz1234567890",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----",
            "Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.abc1234567890",
            "普通中文文本，无任何敏感信息 🚀",
            "",
        ];
        for sample in samples {
            // Deliberately inject out-of-bounds and mid-character byte offsets as adversarial spans.
            let bad_spans = vec![
                RedactionSpan {
                    start: 1,
                    end: sample.len().saturating_add(50),
                    kind: SensitiveKind::Secret,
                    label: "bad".to_owned(),
                    confidence: 1.0,
                    layer: RedactionLayer::ExternalPlugin,
                },
                RedactionSpan {
                    start: 5,
                    end: 2,
                    kind: SensitiveKind::Secret,
                    label: "reversed".to_owned(),
                    confidence: 1.0,
                    layer: RedactionLayer::ExternalPlugin,
                },
            ];
            let _ = build_preview_redaction(sample, bad_spans);
            if let Some(res) = redact_preview_text(sample) {
                let mut prev_end = 0usize;
                for span in &res.spans {
                    assert!(span.start >= prev_end);
                    assert!(span.start < span.end);
                    assert!(span.end <= sample.len());
                    assert!(sample.is_char_boundary(span.start));
                    assert!(sample.is_char_boundary(span.end));
                    prev_end = span.end;
                }
            }
        }
    }
}
