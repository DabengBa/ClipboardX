//! Pure offline text cleaning extensions (PDF hard-wrap paragraph joining, line deduplication
//! and sorting, JSON/string quote escaping and unescaping) and acronym-aware developer
//! identifier naming conversions (`camelCase`, `PascalCase`, `snake_case`, `kebab-case`,
//! `SCREAMING_SNAKE_CASE`).

use std::collections::BTreeSet;

use cbx_model::TextTransformKind;

/// Applies a pure offline [`TextTransformKind`] transformation to `input`.
pub fn apply_text_transform(input: &str, kind: TextTransformKind) -> String {
    match kind {
        TextTransformKind::Trim => input.trim().to_owned(),
        TextTransformKind::SingleLine => input.split_whitespace().collect::<Vec<_>>().join(" "),
        TextTransformKind::Lowercase => input.to_lowercase(),
        TextTransformKind::Uppercase => input.to_uppercase(),
        TextTransformKind::MergePdfLines => merge_pdf_hard_wrapped_lines(input),
        TextTransformKind::DeduplicateSortLines => deduplicate_and_sort_lines(input),
        TextTransformKind::SwapSlashes => swap_path_slashes(input),
        TextTransformKind::EscapeQuotes => escape_string_quotes(input),
        TextTransformKind::UnescapeQuotes => unescape_string_quotes(input),
        TextTransformKind::CamelCase
        | TextTransformKind::PascalCase
        | TextTransformKind::SnakeCase
        | TextTransformKind::KebabCase
        | TextTransformKind::ScreamingSnakeCase => convert_multiline_identifiers(input, kind),
    }
}

fn is_cjk_ideograph_or_punct(ch: char) -> bool {
    matches!(
        u32::from(ch),
        0x2E80..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    )
}

/// Joins hard-wrapped PDF lines while preserving blank-line paragraph breaks, stripping soft
/// line-end hyphens between ASCII letters (`inter-\nnational` -> `international`), avoiding
/// spurious spaces between adjacent CJK characters, and inserting single spaces between Latin words.
pub fn merge_pdf_hard_wrapped_lines(input: &str) -> String {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current = String::new();

    for raw_line in normalized.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() {
            if !current.is_empty() {
                paragraphs.push(std::mem::take(&mut current));
            }
            continue;
        }

        if current.is_empty() {
            current.push_str(line);
            continue;
        }

        let first_next = line.chars().next();
        if current.ends_with('-')
            && current.len() >= 2
            && current[..current.len() - 1]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphabetic())
            && first_next.is_some_and(|c| c.is_ascii_lowercase())
        {
            current.pop();
            current.push_str(line);
            continue;
        }

        let prev_char = current.chars().next_back();
        let omit_space = match (prev_char, first_next) {
            (Some(p), Some(n)) => is_cjk_ideograph_or_punct(p) && is_cjk_ideograph_or_punct(n),
            _ => false,
        };
        if !omit_space && !current.ends_with(' ') {
            current.push(' ');
        }
        current.push_str(line);
    }

    if !current.is_empty() {
        paragraphs.push(current);
    }
    paragraphs.join("\n\n")
}

/// Trims trailing `\r`, removes empty/duplicate lines, and sorts unique lines lexicographically.
pub fn deduplicate_and_sort_lines(input: &str) -> String {
    let mut unique = BTreeSet::new();
    for line in input.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            unique.insert(trimmed.to_owned());
        }
    }
    unique.into_iter().collect::<Vec<_>>().join("\n")
}

/// Converts path separators bidirectionally: if `input` contains any backslash (`\`),
/// converts all `\` to `/`; otherwise converts all `/` to `\`.
pub fn swap_path_slashes(input: &str) -> String {
    if input.contains('\\') {
        input.replace('\\', "/")
    } else if input.contains('/') {
        input.replace('/', "\\")
    } else {
        input.to_owned()
    }
}

/// Escapes backslashes, double quotes, tabs, and newlines as a valid string literal body.
pub fn escape_string_quotes(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

/// Unescapes surrounding quotes (when paired) and standard backslash escape sequences.
pub fn unescape_string_quotes(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.starts_with('"')
        && trimmed.ends_with('"')
        && trimmed.len() >= 2
        && let Ok(parsed) = serde_json::from_str::<String>(trimmed)
    {
        return parsed;
    }
    let body = if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
        || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        input
    };

    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\'') => out.push('\''),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Splits an identifier or phrase into lowercase words while preserving acronym boundaries
/// (`parseHTTPResponse2URL` -> `["parse", "http", "response", "2", "url"]`).
pub fn split_identifier_words(raw: &str) -> Vec<String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();

    for i in 0..chars.len() {
        let ch = chars[i];
        if !ch.is_alphanumeric() {
            if !cur.is_empty() {
                words.push(cur.to_lowercase());
                cur.clear();
            }
            continue;
        }

        let prev = i.checked_sub(1).and_then(|p| chars.get(p)).copied();
        let next = chars.get(i + 1).copied();

        let boundary = if cur.is_empty() {
            false
        } else if let Some(p) = prev {
            if !p.is_alphanumeric() {
                true
            } else if p.is_lowercase() && ch.is_uppercase() {
                // `parseH` -> split before `H`
                true
            } else if p.is_uppercase()
                && ch.is_uppercase()
                && next.is_some_and(|n| n.is_lowercase())
            {
                // `HTTPResponse` at second `P`/`R`: split before `R`
                true
            } else {
                (p.is_alphabetic() && ch.is_numeric()) || (p.is_numeric() && ch.is_alphabetic())
            }
        } else {
            false
        };

        if boundary && !cur.is_empty() {
            words.push(cur.to_lowercase());
            cur.clear();
        }
        cur.push(ch);
    }

    if !cur.is_empty() {
        words.push(cur.to_lowercase());
    }
    words
}

fn capitalize_word(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = first.to_uppercase().to_string();
    out.push_str(chars.as_str());
    out
}

fn convert_single_identifier(raw: &str, kind: TextTransformKind) -> String {
    let words = split_identifier_words(raw);
    if words.is_empty() {
        return raw.trim().to_owned();
    }
    match kind {
        TextTransformKind::CamelCase => {
            let mut out = words[0].clone();
            for w in &words[1..] {
                out.push_str(&capitalize_word(w));
            }
            out
        }
        TextTransformKind::PascalCase => words.iter().map(|w| capitalize_word(w)).collect(),
        TextTransformKind::SnakeCase => words.join("_"),
        TextTransformKind::KebabCase => words.join("-"),
        TextTransformKind::ScreamingSnakeCase => words
            .into_iter()
            .map(|w| w.to_uppercase())
            .collect::<Vec<_>>()
            .join("_"),
        _ => raw.to_owned(),
    }
}

fn convert_multiline_identifiers(input: &str, kind: TextTransformKind) -> String {
    if !input.contains('\n') {
        return convert_single_identifier(input, kind);
    }
    input
        .lines()
        .map(|line| {
            if line.trim().is_empty() {
                String::new()
            } else {
                convert_single_identifier(line, kind)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn acronym_aware_case_conversions_and_pdf_line_joining_behave_accurately() {
        assert_eq!(
            apply_text_transform("parseHTTPResponseURL", TextTransformKind::SnakeCase),
            "parse_http_response_url"
        );
        assert_eq!(
            apply_text_transform("parse_http_response_url", TextTransformKind::CamelCase),
            "parseHttpResponseUrl"
        );
        assert_eq!(
            apply_text_transform("parse_http_response_url", TextTransformKind::PascalCase),
            "ParseHttpResponseUrl"
        );
        assert_eq!(
            apply_text_transform("XMLHttpRequest", TextTransformKind::KebabCase),
            "xml-http-request"
        );
        assert_eq!(
            apply_text_transform("xml-http-request", TextTransformKind::ScreamingSnakeCase),
            "XML_HTTP_REQUEST"
        );

        let pdf_en = "Multi-\nline PDF\ntext block.\n\nSecond\nparagraph.";
        assert_eq!(
            apply_text_transform(pdf_en, TextTransformKind::MergePdfLines),
            "Multiline PDF text block.\n\nSecond paragraph."
        );

        let pdf_cjk = "纯离线极速\n剪贴板架构\n\n跨平台支持";
        assert_eq!(
            apply_text_transform(pdf_cjk, TextTransformKind::MergePdfLines),
            "纯离线极速剪贴板架构\n\n跨平台支持"
        );

        let unescaped = apply_text_transform(
            &apply_text_transform("say \"hi\"\nnext\tline", TextTransformKind::EscapeQuotes),
            TextTransformKind::UnescapeQuotes,
        );
        assert_eq!(unescaped, "say \"hi\"\nnext\tline");

        assert_eq!(
            apply_text_transform(
                r"C:\Users\Guo\ClipboardX\src\main.rs",
                TextTransformKind::SwapSlashes
            ),
            "C:/Users/Guo/ClipboardX/src/main.rs"
        );
        assert_eq!(
            apply_text_transform(
                "C:/Users/Guo/ClipboardX/src/main.rs",
                TextTransformKind::SwapSlashes
            ),
            r"C:\Users\Guo\ClipboardX\src\main.rs"
        );
        assert_eq!(
            apply_text_transform("no-slashes-here", TextTransformKind::SwapSlashes),
            "no-slashes-here"
        );
    }

    proptest! {
        #[test]
        fn proptest_quote_escape_and_unescape_roundtrip_arbitrary_strings(s in ".*") {
            let escaped = escape_string_quotes(&s);
            let roundtripped = unescape_string_quotes(&format!("\"{escaped}\""));
            prop_assert_eq!(roundtripped, s);
        }

        #[test]
        fn proptest_swap_slashes_is_involution_for_uniform_slash_paths(
            parts in prop::collection::vec("[A-Za-z0-9_.-]{1,12}", 2..6),
            use_backslash in any::<bool>(),
        ) {
            let sep = if use_backslash { "\\" } else { "/" };
            let joined = parts.join(sep);
            let once = swap_path_slashes(&joined);
            let twice = swap_path_slashes(&once);
            prop_assert_ne!(&once, &joined);
            prop_assert_eq!(twice, joined);
        }
    }
}
