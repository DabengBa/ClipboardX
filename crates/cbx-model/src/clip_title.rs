//! Foreground window title sanitization, deduplication, and bounded truncation helpers.

/// Metadata key storing the cleaned foreground window title inside `ClipSummary.meta_json`.
pub const META_KEY_SOURCE_WINDOW_TITLE: &str = "source_window_title";
/// Maximum character length retained for a cleaned foreground window title.
pub const MAX_SOURCE_WINDOW_TITLE_CHARS: usize = 96;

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
/// - Strips up to two trailing redundant application/browser/profile suffixes.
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
