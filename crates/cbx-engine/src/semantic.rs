//! Offline semantic enrichment: Cron explanations, URL tracking-parameter cleanup,
//! network/email/SQL/curl classification, OTP extraction, and entropy-based secret masking.

use std::net::IpAddr;

use cbx_model::{CronDescription, SemanticInsights, SemanticKind, SensitiveMatch};

const MAX_SEMANTIC_BYTES: usize = 64 * 1024;

/// Tracking query parameter names stripped when cleaning URLs.
const TRACKING_EXACT_KEYS: &[&str] = &[
    "fbclid",
    "gclid",
    "dclid",
    "msclkid",
    "yclid",
    "spm",
    "ref",
    "ref_src",
    "ref_url",
    "igsh",
    "igshid",
    "mc_cid",
    "mc_eid",
    "si",
    "vd_source",
    "share_source",
    "_hsenc",
    "_hsmi",
];

/// Runs zero-dependency offline semantic detectors over plain text.
pub fn analyze_semantics(raw: &str) -> SemanticInsights {
    if raw.len() > MAX_SEMANTIC_BYTES {
        return SemanticInsights::default();
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return SemanticInsights::default();
    }

    let mut insights = SemanticInsights::default();

    if let Some(cron) = parse_cron_expression(trimmed) {
        insights.tags.push(SemanticKind::Cron);
        insights.cron = Some(cron);
    }

    if is_http_url(trimmed)
        && let Some((cleaned, stripped)) = clean_url_tracking(trimmed)
    {
        insights.tags.push(SemanticKind::TrackingUrl);
        insights.cleaned_url = Some(cleaned);
        insights.stripped_tracking_params = stripped;
    }

    if is_cidr(trimmed) {
        insights.tags.push(SemanticKind::Cidr);
    } else if is_ip_address(trimmed) {
        insights.tags.push(SemanticKind::IpAddress);
    }

    if is_email(trimmed) {
        insights.tags.push(SemanticKind::Email);
    }

    if is_sql_statement(trimmed) {
        insights.tags.push(SemanticKind::Sql);
    }

    if is_curl_command(trimmed) {
        insights.tags.push(SemanticKind::Curl);
    }

    if let Some(otp) = detect_otp_code(trimmed) {
        insights.tags.push(SemanticKind::OtpCode);
        insights.otp_code = Some(otp);
    }

    if let Some(sensitive) = detect_sensitive_credential(trimmed) {
        insights.tags.push(SemanticKind::SensitiveCredential);
        insights.sensitive = Some(sensitive);
    }

    insights
}

/// Returns `true` if `key_lower` is a known marketing or tracking query parameter.
pub fn is_tracking_query_key(key_lower: &str) -> bool {
    key_lower.starts_with("utm_") || TRACKING_EXACT_KEYS.contains(&key_lower)
}

/// Strips tracking query parameters from `raw_url`.
/// Returns `Some((cleaned_url, removed_keys))` only when at least one tracking parameter was removed.
pub fn clean_url_tracking(raw_url: &str) -> Option<(String, Vec<String>)> {
    let (base, query) = raw_url.split_once('?')?;
    let (query_part, fragment) = match query.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (query, None),
    };

    let mut kept = Vec::new();
    let mut removed = Vec::new();
    for pair in query_part.split('&') {
        if pair.is_empty() {
            continue;
        }
        let key = pair.split('=').next().unwrap_or("");
        let key_lower = key.to_ascii_lowercase();
        if key_lower.is_empty() {
            continue;
        }
        if is_tracking_query_key(&key_lower) {
            removed.push(key.to_owned());
        } else {
            kept.push(pair);
        }
    }

    if removed.is_empty() {
        return None;
    }

    let mut out = if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    if let Some(frag) = fragment {
        out.push('#');
        out.push_str(frag);
    }
    Some((out, removed))
}

/// Returns `true` if `s` is a valid standalone IPv4 or IPv6 address.
pub fn is_ip_address(s: &str) -> bool {
    if s.len() > 64 || s.contains(char::is_whitespace) {
        return false;
    }
    s.parse::<IpAddr>().is_ok()
}

/// Returns `true` if `s` is a valid IPv4 or IPv6 CIDR block (such as `10.0.0.0/8` or `fe80::/10`).
pub fn is_cidr(s: &str) -> bool {
    if s.len() > 68 || s.contains(char::is_whitespace) {
        return false;
    }
    let Some((ip_part, prefix_part)) = s.split_once('/') else {
        return false;
    };
    let Ok(addr) = ip_part.parse::<IpAddr>() else {
        return false;
    };
    let Ok(prefix) = prefix_part.parse::<u8>() else {
        return false;
    };
    match addr {
        IpAddr::V4(_) => prefix <= 32,
        IpAddr::V6(_) => prefix <= 128,
    }
}

/// Returns `true` if `s` is a valid standalone email address.
pub fn is_email(s: &str) -> bool {
    if s.len() < 5 || s.len() > 254 || s.contains(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    if local.is_empty()
        || local.len() > 64
        || domain.is_empty()
        || domain.contains('@')
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
    {
        return false;
    }
    let local_ok = local
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-'));
    if !local_ok {
        return false;
    }

    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    let tld = labels[labels.len() - 1];
    if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    labels.iter().all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// Returns `true` if `s` looks like a SQL query or DDL/DML statement.
pub fn is_sql_statement(s: &str) -> bool {
    let lower = s.trim_start().to_ascii_lowercase();
    (lower.starts_with("select ") && lower.contains(" from "))
        || lower.starts_with("insert into ")
        || (lower.starts_with("update ") && lower.contains(" set "))
        || lower.starts_with("delete from ")
        || lower.starts_with("create table ")
        || lower.starts_with("create index ")
        || lower.starts_with("alter table ")
        || lower.starts_with("drop table ")
        || (lower.starts_with("with ") && lower.contains(" select "))
}

/// Returns `true` if `s` is a `curl` command invocation.
pub fn is_curl_command(s: &str) -> bool {
    let trimmed = s.trim_start();
    trimmed.starts_with("curl ")
        || trimmed.starts_with("curl\t")
        || trimmed.starts_with("curl.exe ")
}

/// Validates and describes a standard 5-field Cron expression (`min hour dom month dow`)
/// in both Simplified Chinese and English without external dependencies.
pub fn parse_cron_expression(raw: &str) -> Option<CronDescription> {
    if raw.contains('\n') || raw.len() > 80 {
        return None;
    }
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }

    let (min, hour, dom, month, dow) = (parts[0], parts[1], parts[2], parts[3], parts[4]);
    validate_cron_field(min, 0, 59, &[])?;
    validate_cron_field(hour, 0, 23, &[])?;
    validate_cron_field(dom, 1, 31, &[])?;
    validate_cron_field(
        month,
        1,
        12,
        &[
            "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
        ],
    )?;
    validate_cron_field(
        dow,
        0,
        7,
        &["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"],
    )?;

    let (zh_cn, en_us) = describe_cron_fields(min, hour, dom, month, dow);
    Some(CronDescription {
        expression: parts.join(" "),
        zh_cn,
        en_us,
    })
}

/// Computes Shannon entropy in bits per byte for `s`.
pub fn shannon_entropy(s: &str) -> f64 {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return 0.0;
    }
    let mut freq = [0u32; 256];
    for &b in bytes {
        freq[usize::from(b)] += 1;
    }
    let len = bytes.len() as f64;
    let mut entropy = 0.0;
    for &count in &freq {
        if count > 0 {
            let p = f64::from(count) / len;
            entropy -= p * p.log2();
        }
    }
    entropy
}

/// Produces a partially masked preview string safe for UI list rows (keeps short head and tail).
pub fn mask_sensitive_text(raw: &str) -> String {
    if let Some(redacted) = crate::redaction::redact_preview_text(raw) {
        return redacted.masked_text;
    }
    crate::redaction::mask_token_middle(raw.trim())
}

/// Detects sensitive API keys, private keys, bearer tokens, secret assignments, high-entropy
/// single-token credentials, or validated structured PII via the default Layer 1 redactor.
pub fn detect_sensitive_credential(raw: &str) -> Option<SensitiveMatch> {
    let redaction = crate::redaction::redact_preview_text(raw)?;
    Some(SensitiveMatch {
        label: redaction.primary_label,
        masked_preview: redaction.masked_text,
        entropy: shannon_entropy(raw.trim()),
    })
}

/// Detects a 4-to-6 digit verification or OTP code, either standalone or embedded in a short
/// verification message.
pub fn detect_otp_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 240 {
        return None;
    }

    // Case 1: Pure 4..=6 ASCII digits (excluding common 4-digit calendar years 1900..=2099).
    if (4..=6).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        if trimmed.len() == 4
            && let Ok(year) = trimmed.parse::<u16>()
            && (1900..=2099).contains(&year)
        {
            return None;
        }
        return Some(trimmed.to_owned());
    }

    // Case 2: Short SMS or notification snippet with explicit OTP keyword.
    let lower = trimmed.to_ascii_lowercase();
    let has_otp_keyword = trimmed.contains("验证码")
        || trimmed.contains("动态码")
        || trimmed.contains("校验码")
        || trimmed.contains("安全码")
        || lower.contains("verification code")
        || lower.contains("verify code")
        || lower.contains("security code")
        || lower.contains("passcode")
        || lower.contains("one-time")
        || lower.contains("otp");

    if !has_otp_keyword {
        return None;
    }

    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let len = i - start;
            if (4..=6).contains(&len) {
                return Some(trimmed[start..i].to_owned());
            }
        } else {
            i += 1;
        }
    }

    None
}

fn is_http_url(s: &str) -> bool {
    if s.contains(char::is_whitespace) || s.len() > 4096 {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://")) && s.len() > 10
}

fn validate_cron_field(field: &str, min: u32, max: u32, names: &[&str]) -> Option<()> {
    if field.is_empty() {
        return None;
    }
    for segment in field.split(',') {
        if segment.is_empty() {
            return None;
        }
        let (base, step_opt) = match segment.split_once('/') {
            Some((b, s)) => (b, Some(s)),
            None => (segment, None),
        };
        if let Some(step_str) = step_opt {
            let step: u32 = step_str.parse().ok()?;
            if step == 0 || step > max {
                return None;
            }
        }
        if base == "*" {
            continue;
        }
        if let Some((start_s, end_s)) = base.split_once('-') {
            let start = parse_cron_atom(start_s, min, max, names)?;
            let end = parse_cron_atom(end_s, min, max, names)?;
            if start > end {
                return None;
            }
        } else {
            let _ = parse_cron_atom(base, min, max, names)?;
        }
    }
    Some(())
}

fn parse_cron_atom(raw: &str, min: u32, max: u32, names: &[&str]) -> Option<u32> {
    if let Ok(v) = raw.parse::<u32>() {
        if (min..=max).contains(&v) {
            return Some(v);
        }
        return None;
    }
    let upper = raw.to_ascii_uppercase();
    names
        .iter()
        .position(|&name| name == upper)
        .map(|idx| min + idx as u32)
}

fn describe_cron_fields(
    min: &str,
    hour: &str,
    dom: &str,
    month: &str,
    dow: &str,
) -> (String, String) {
    // Common high-frequency shortcuts first for clear human phrasing.
    if min == "*" && hour == "*" && dom == "*" && month == "*" && dow == "*" {
        return ("每分钟执行".to_owned(), "Every minute".to_owned());
    }
    if let Some(step) = min.strip_prefix("*/")
        && hour == "*"
        && dom == "*"
        && month == "*"
        && dow == "*"
    {
        return (
            format!("每 {step} 分钟执行"),
            format!("Every {step} minutes"),
        );
    }
    if min == "0"
        && let Some(step) = hour.strip_prefix("*/")
        && dom == "*"
        && month == "*"
        && dow == "*"
    {
        return (
            format!("每 {step} 小时整点执行"),
            format!("Every {step} hours"),
        );
    }
    if let Ok(m) = min.parse::<u32>()
        && hour == "*"
        && dom == "*"
        && month == "*"
        && dow == "*"
    {
        return (
            format!("每小时第 {m:02} 分钟执行"),
            format!("At minute {m:02} past every hour"),
        );
    }

    let time_zh;
    let time_en;
    if let (Ok(h), Ok(m)) = (hour.parse::<u32>(), min.parse::<u32>()) {
        time_zh = format!("{h:02}:{m:02}");
        time_en = format!("at {h:02}:{m:02}");
    } else {
        time_zh = format!("时({hour}) 分({min})");
        time_en = format!("hour({hour}) minute({min})");
    }

    if dom == "*" && month == "*" && dow == "*" {
        return (
            format!("每天 {time_zh} 执行"),
            format!("Every day {time_en}"),
        );
    }
    if dom == "*" && month == "*" && dow == "1-5" {
        return (
            format!("每周一至周五 {time_zh} 执行"),
            format!("Monday through Friday {time_en}"),
        );
    }
    if dom == "*" && month == "*" && (dow == "0,6" || dow == "6,0" || dow == "6,7") {
        return (
            format!("每周末 {time_zh} 执行"),
            format!("On weekends {time_en}"),
        );
    }
    if dom == "*" && month == "*" && dow != "*" {
        let (dow_zh, dow_en) = format_dow(dow);
        return (
            format!("每{dow_zh} {time_zh} 执行"),
            format!("Every {dow_en} {time_en}"),
        );
    }
    if dom != "*" && month == "*" && dow == "*" {
        return (
            format!("每月 {dom} 日 {time_zh} 执行"),
            format!("On day {dom} of every month {time_en}"),
        );
    }

    let mut zh_parts = Vec::new();
    let mut en_parts = Vec::new();
    if month != "*" {
        zh_parts.push(format!("{month}月"));
        en_parts.push(format!("in month {month}"));
    }
    if dom != "*" {
        zh_parts.push(format!("{dom}日"));
        en_parts.push(format!("on day {dom}"));
    }
    if dow != "*" {
        let (dz, de) = format_dow(dow);
        zh_parts.push(dz);
        en_parts.push(format!("on {de}"));
    }
    zh_parts.push(time_zh);
    en_parts.push(time_en);

    (format!("{} 执行", zh_parts.join(" ")), en_parts.join(" "))
}

fn format_dow(dow: &str) -> (String, String) {
    let single = match dow.to_ascii_uppercase().as_str() {
        "0" | "7" | "SUN" => Some(("周日", "Sunday")),
        "1" | "MON" => Some(("周一", "Monday")),
        "2" | "TUE" => Some(("周二", "Tuesday")),
        "3" | "WED" => Some(("周三", "Wednesday")),
        "4" | "THU" => Some(("周四", "Thursday")),
        "5" | "FRI" => Some(("周五", "Friday")),
        "6" | "SAT" => Some(("周六", "Saturday")),
        _ => None,
    };
    if let Some((z, e)) = single {
        (z.to_owned(), e.to_owned())
    } else {
        (format!("周({dow})"), format!("weekday({dow})"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cron_expressions_bilingually_and_rejects_invalid() {
        let every_5m = parse_cron_expression("*/5 * * * *");
        assert!(every_5m.is_some());
        if let Some(desc) = every_5m {
            assert_eq!(desc.zh_cn, "每 5 分钟执行");
            assert_eq!(desc.en_us, "Every 5 minutes");
        }

        let weekday_9 = parse_cron_expression("0 9 * * 1-5");
        assert!(weekday_9.is_some());
        if let Some(desc) = weekday_9 {
            assert!(desc.zh_cn.contains("周一至周五") && desc.zh_cn.contains("09:00"));
            assert!(desc.en_us.contains("Monday through Friday") && desc.en_us.contains("09:00"));
        }

        let monthly = parse_cron_expression("30 2 1 * *");
        assert!(monthly.is_some());
        if let Some(desc) = monthly {
            assert_eq!(desc.zh_cn, "每月 1 日 02:30 执行");
        }

        assert!(parse_cron_expression("60 9 * * *").is_none());
        assert!(parse_cron_expression("0 24 * * *").is_none());
        assert!(parse_cron_expression("* * * *").is_none());
    }

    #[test]
    fn cleans_url_tracking_params_preserving_legit_query_and_fragment() {
        let dirty = "https://example.com/item?id=42&utm_source=twitter&spm=a1.b2&fbclid=xyz&gclid=abc&igsh=123&ref=nav&page=2#sec";
        let res = clean_url_tracking(dirty);
        assert!(res.is_some());
        if let Some((cleaned, removed)) = res {
            assert_eq!(cleaned, "https://example.com/item?id=42&page=2#sec");
            assert_eq!(removed.len(), 6);
        }

        assert!(clean_url_tracking("https://example.com/item?id=42").is_none());
    }

    #[test]
    fn detects_network_sql_curl_and_email_formats() {
        assert!(is_ip_address("192.168.1.10"));
        assert!(is_ip_address("2001:db8::1"));
        assert!(!is_ip_address("999.1.1.1"));

        assert!(is_cidr("10.0.0.0/8"));
        assert!(is_cidr("fe80::/10"));
        assert!(!is_cidr("10.0.0.0/33"));

        assert!(is_email("dev.team+ci@clipboardx.dev"));
        assert!(!is_email("not-an-email@localhost"));

        assert!(is_sql_statement(
            "SELECT id, name FROM users WHERE active = 1"
        ));
        assert!(is_curl_command("curl -X POST https://api.example.com/v1"));
    }

    #[test]
    fn detects_sensitive_credentials_and_masks_preview() {
        let gh = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz1234567890";
        let m = detect_sensitive_credential(gh);
        assert!(m.is_some());
        if let Some(matched) = m {
            assert_eq!(matched.label, "GitHub Token");
            assert!(matched.masked_preview.starts_with("ghp_"));
            assert!(matched.masked_preview.ends_with("7890"));
            assert!(matched.masked_preview.contains("••••"));
            assert!(!matched.masked_preview.contains("IjKlMn"));
        }

        let pem =
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA...\n-----END RSA PRIVATE KEY-----";
        let pem_match = detect_sensitive_credential(pem);
        assert!(pem_match.is_some());
        if let Some(matched) = pem_match {
            assert_eq!(matched.label, "Private Key");
            assert!(matched.masked_preview.contains("[REDACTED]"));
        }

        // Plain English phrase or hex SHA-256 must not trigger false positives.
        assert!(detect_sensitive_credential("hello world from clipboardx").is_none());
        assert!(
            detect_sensitive_credential(
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
            )
            .is_none()
        );
    }

    #[test]
    fn detects_otp_codes_and_ignores_calendar_years() {
        assert_eq!(detect_otp_code("482910").as_deref(), Some("482910"));
        assert_eq!(detect_otp_code("9527").as_deref(), Some("9527"));
        assert_eq!(detect_otp_code("2026"), None);
        assert_eq!(
            detect_otp_code("【ClipboardX】您的登录验证码为 739204，5分钟内有效。").as_deref(),
            Some("739204")
        );
        assert_eq!(
            detect_otp_code("Your verification code is 5182.").as_deref(),
            Some("5182")
        );
    }
}
