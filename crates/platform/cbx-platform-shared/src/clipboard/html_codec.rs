//! HTML and RTF clipboard payload normalization, visible-text extraction, single-`<img>` shell
//! classification, and byte-budget guards.

pub use cbx_model::{
    extract_visible_text_from_html, is_cf_html_header_line, normalize_html_for_clipboard_write,
};

/// Hard byte ceiling (`16 MiB`) for text, HTML, and RTF clipboard payloads so huge spreadsheet
/// or document selections cannot stall the watcher thread or bloat SQLite.
pub const MAX_CLIP_TEXT_BYTES: usize = 16 * 1024 * 1024;

/// Upper bound on single-line plain text length treated as auxiliary `alt`/filename metadata
/// alongside a pure single-`<img>` HTML wrapper copied from a browser.
const MAX_IMAGE_SHELL_ALT_CHARS: usize = 120;

#[derive(Debug, Default, PartialEq, Eq)]
struct SingleImageHtmlShell {
    src: Option<String>,
    alt: Option<String>,
    title: Option<String>,
}

pub(crate) const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_html_entity(entity: &str) -> Option<char> {
    if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        let code = u32::from_str_radix(hex, 16).ok()?;
        return char::from_u32(code);
    }
    if let Some(dec) = entity.strip_prefix('#') {
        let code = dec.parse::<u32>().ok()?;
        return char::from_u32(code);
    }
    match entity {
        "amp" | "AMP" => Some('&'),
        "quot" | "QUOT" => Some('"'),
        "apos" | "APOS" => Some('\''),
        "lt" | "LT" => Some('<'),
        "gt" | "GT" => Some('>'),
        "nbsp" | "NBSP" => Some(' '),
        _ => None,
    }
}

fn decode_basic_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input.as_bytes()[i] == b'&'
            && let Some(rel_semi) = input[i..].find(';')
        {
            let entity = &input[i + 1..i + rel_semi];
            if let Some(ch) = decode_html_entity(entity) {
                out.push(ch);
                i += rel_semi + 1;
                continue;
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_ignorable_html_whitespace_entity(entity: &str) -> bool {
    let lower = entity.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "nbsp"
            | "ensp"
            | "emsp"
            | "thinsp"
            | "zwnj"
            | "zwj"
            | "#9"
            | "#10"
            | "#13"
            | "#32"
            | "#160"
            | "#x9"
            | "#x09"
            | "#xa"
            | "#x0a"
            | "#xd"
            | "#x0d"
            | "#x20"
            | "#xa0"
            | "#x00a0"
            | "#8203"
            | "#x200b"
            | "#65279"
            | "#xfeff"
    )
}

fn find_html_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return Some(i),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

fn find_closing_tag_end_ci(html: &str, start: usize, tag_name: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let rel_lt = html[i..].find('<')?;
        let lt = i + rel_lt;
        if bytes.get(lt + 1) == Some(&b'/') {
            let mut name_start = lt + 2;
            while name_start < bytes.len() && bytes[name_start].is_ascii_whitespace() {
                name_start += 1;
            }
            let mut name_end = name_start;
            while name_end < bytes.len()
                && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
            {
                name_end += 1;
            }
            if html[name_start..name_end].eq_ignore_ascii_case(tag_name)
                && let Some(gt) = find_html_tag_end(html, name_end)
            {
                return Some(gt + 1);
            }
        }
        i = lt + 1;
    }
    None
}

fn parse_img_tag_attributes(attr_slice: &str, shell: &mut SingleImageHtmlShell) {
    let bytes = attr_slice.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let attr_name = &attr_slice[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let raw_val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            let val = &attr_slice[val_start..i];
            if i < bytes.len() && bytes[i] == q {
                i += 1;
            }
            val
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            &attr_slice[val_start..i]
        };

        if attr_name.eq_ignore_ascii_case("src") {
            shell.src = Some(decode_basic_html_entities(raw_val));
        } else if attr_name.eq_ignore_ascii_case("alt") {
            shell.alt = Some(decode_basic_html_entities(raw_val));
        } else if attr_name.eq_ignore_ascii_case("title") {
            shell.title = Some(decode_basic_html_entities(raw_val));
        }
    }
}

/// Detects browser "Copy Image" HTML fragments that wrap a single `<img>` element inside
/// boilerplate comments/tags with zero visible text outside tags and no table markup.
fn extract_single_image_html_shell(html: &str) -> Option<SingleImageHtmlShell> {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut img_count = 0usize;
    let mut shell = SingleImageHtmlShell::default();

    while i < len {
        if bytes[i] == b'<' {
            if html[i..].starts_with("<!--") {
                if let Some(rel_end) = html[i + 4..].find("-->") {
                    i = i + 4 + rel_end + 3;
                    continue;
                }
                break;
            }

            let next = bytes.get(i + 1).copied();
            let starts_tag = matches!(
                next,
                Some(b'/' | b'!' | b'?') | Some(b'a'..=b'z') | Some(b'A'..=b'Z')
            );
            if starts_tag {
                let Some(tag_end) = find_html_tag_end(html, i + 1) else {
                    break;
                };
                if !matches!(next, Some(b'!' | b'?')) {
                    let is_closing = next == Some(b'/');
                    let mut name_start = if is_closing { i + 2 } else { i + 1 };
                    while name_start < tag_end && bytes[name_start].is_ascii_whitespace() {
                        name_start += 1;
                    }
                    let mut name_end = name_start;
                    while name_end < tag_end
                        && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
                    {
                        name_end += 1;
                    }
                    let tag_name = &html[name_start..name_end];
                    let is_self_closing = html[name_end..tag_end].trim_end().ends_with('/');

                    if !is_closing {
                        if tag_name.eq_ignore_ascii_case("table")
                            || tag_name.eq_ignore_ascii_case("tr")
                            || tag_name.eq_ignore_ascii_case("td")
                            || tag_name.eq_ignore_ascii_case("th")
                        {
                            return None;
                        }
                        if tag_name.eq_ignore_ascii_case("img") {
                            img_count += 1;
                            if img_count > 1 {
                                return None;
                            }
                            parse_img_tag_attributes(&html[name_end..tag_end], &mut shell);
                        } else if !is_self_closing
                            && (tag_name.eq_ignore_ascii_case("style")
                                || tag_name.eq_ignore_ascii_case("script")
                                || tag_name.eq_ignore_ascii_case("title"))
                        {
                            if let Some(after_close) =
                                find_closing_tag_end_ci(html, tag_end + 1, tag_name)
                            {
                                i = after_close;
                                continue;
                            }
                            break;
                        }
                    }
                }
                i = tag_end + 1;
                continue;
            }
        }

        if bytes[i] == b'&'
            && let Some(rel_semi) = html[i..].find(';')
            && rel_semi <= 10
            && is_ignorable_html_whitespace_entity(&html[i + 1..i + rel_semi])
        {
            i += rel_semi + 1;
            continue;
        }

        let Some(ch) = html[i..].chars().next() else {
            break;
        };
        if !ch.is_whitespace() && ch != '\u{200B}' && ch != '\u{FEFF}' {
            return None;
        }
        i += ch.len_utf8();
    }

    (img_count == 1).then_some(shell)
}

fn is_single_image_url_like(s: &str) -> bool {
    if s.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("data:image/")
        || lower.starts_with("blob:")
        || lower.starts_with("file://")
}

fn is_image_shell_auxiliary_plain(plain: &str, shell: &SingleImageHtmlShell) -> bool {
    let trimmed = plain.trim();
    if trimmed.is_empty() || is_single_image_url_like(trimmed) {
        return true;
    }
    if let Some(src) = shell.src.as_deref()
        && !src.trim().is_empty()
        && trimmed == src.trim()
    {
        return true;
    }
    if let Some(alt) = shell.alt.as_deref()
        && !alt.trim().is_empty()
        && trimmed == alt.trim()
    {
        return true;
    }
    if let Some(title) = shell.title.as_deref()
        && !title.trim().is_empty()
        && trimmed == title.trim()
    {
        return true;
    }
    !trimmed.contains('\n')
        && !trimmed.contains('\r')
        && !trimmed.contains('\t')
        && trimmed.chars().count() <= MAX_IMAGE_SHELL_ALT_CHARS
}

/// Decides whether simultaneous `Text + (HTML | RTF)` clipboard representations should take
/// precedence over an accompanying `Image` representation.
pub fn prefer_rich_text_over_image(
    plain: Option<&str>,
    html: Option<&str>,
    rtf: Option<&str>,
    has_image: bool,
) -> bool {
    let Some(plain_text) = plain.filter(|p| !p.trim().is_empty()) else {
        return false;
    };
    if rtf.is_some() {
        return true;
    }
    let Some(html_text) = html else {
        return false;
    };
    if has_image
        && let Some(shell) = extract_single_image_html_shell(html_text)
        && is_image_shell_auxiliary_plain(plain_text, &shell)
    {
        return false;
    }
    true
}

pub(crate) fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_owned()
}

pub(crate) fn apply_text_budget(
    plain: Option<String>,
    html: Option<String>,
    rtf: Option<String>,
    max_bytes: usize,
) -> (Option<String>, Option<String>, Option<String>) {
    let bounded_html = html.and_then(|h| {
        if h.len() > max_bytes {
            tracing::warn!(
                bytes = h.len(),
                limit = max_bytes,
                "dropping oversized clipboard HTML payload to protect memory and database"
            );
            None
        } else {
            Some(h)
        }
    });
    let bounded_rtf = rtf.and_then(|r| {
        if r.len() > max_bytes {
            tracing::warn!(
                bytes = r.len(),
                limit = max_bytes,
                "dropping oversized clipboard RTF payload to protect memory and database"
            );
            None
        } else {
            Some(r)
        }
    });
    let bounded_plain = plain.map(|p| {
        if p.len() > max_bytes {
            tracing::warn!(
                bytes = p.len(),
                limit = max_bytes,
                "truncating oversized clipboard plain text payload at UTF-8 boundary"
            );
            truncate_utf8_bytes(&p, max_bytes)
        } else {
            p
        }
    });
    (bounded_plain, bounded_html, bounded_rtf)
}

/// Returns `true` when `html` contains visible non-whitespace text outside markup tags, comments,
/// `<head>`/`<style>`/`<script>`/`<title>` blocks, and ignorable whitespace entities.
pub fn has_substantive_html(html: &str) -> bool {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] == b'<' {
            if html[i..].starts_with("<!--") {
                if let Some(rel_end) = html[i + 4..].find("-->") {
                    i = i + 4 + rel_end + 3;
                    continue;
                }
                break;
            }
            let next = bytes.get(i + 1).copied();
            let starts_tag = matches!(
                next,
                Some(b'/' | b'!' | b'?') | Some(b'a'..=b'z') | Some(b'A'..=b'Z')
            );
            if starts_tag {
                let Some(tag_end) = find_html_tag_end(html, i + 1) else {
                    break;
                };
                if !matches!(next, Some(b'!' | b'?' | b'/')) {
                    let mut name_start = i + 1;
                    while name_start < tag_end && bytes[name_start].is_ascii_whitespace() {
                        name_start += 1;
                    }
                    let mut name_end = name_start;
                    while name_end < tag_end
                        && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
                    {
                        name_end += 1;
                    }
                    let tag_name = &html[name_start..name_end];
                    let is_self_closing = html[name_end..tag_end].trim_end().ends_with('/');
                    if !is_self_closing
                        && (tag_name.eq_ignore_ascii_case("style")
                            || tag_name.eq_ignore_ascii_case("script")
                            || tag_name.eq_ignore_ascii_case("title")
                            || tag_name.eq_ignore_ascii_case("head"))
                    {
                        if let Some(after_close) =
                            find_closing_tag_end_ci(html, tag_end + 1, tag_name)
                        {
                            i = after_close;
                            continue;
                        }
                        break;
                    }
                }
                i = tag_end + 1;
                continue;
            }
        }

        if bytes[i] == b'&'
            && let Some(rel_semi) = html[i..].find(';')
            && rel_semi <= 10
            && is_ignorable_html_whitespace_entity(&html[i + 1..i + rel_semi])
        {
            i += rel_semi + 1;
            continue;
        }

        let Some(ch) = html[i..].chars().next() else {
            break;
        };
        if !ch.is_whitespace() && ch != '\u{200B}' && ch != '\u{FEFF}' {
            return true;
        }
        i += ch.len_utf8();
    }

    false
}

fn is_rtf_metadata_destination(word: &str) -> bool {
    matches!(
        word,
        "fonttbl"
            | "colortbl"
            | "stylesheet"
            | "info"
            | "pict"
            | "object"
            | "header"
            | "footer"
            | "headerl"
            | "headerr"
            | "headerf"
            | "footerl"
            | "footerr"
            | "footerf"
            | "listtable"
            | "listoverridetable"
            | "rsidtbl"
            | "generator"
            | "themedata"
            | "colorschememapping"
            | "datastore"
            | "latentstyles"
            | "mmathPr"
            | "xmlnstbl"
    )
}

/// Returns `true` when `rtf` contains visible non-whitespace text after stripping RTF control
/// words, braces, and metadata destination groups (`\fonttbl`, `\colortbl`, `\*`, etc.).
pub fn has_substantive_rtf(rtf: &str) -> bool {
    let bytes = rtf.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut skip_group_depth: Option<usize> = None;
    let mut just_opened_group = false;

    while i < len {
        let b = bytes[i];
        match b {
            b'{' => {
                depth = depth.saturating_add(1);
                just_opened_group = true;
                i += 1;
            }
            b'}' => {
                if skip_group_depth == Some(depth) {
                    skip_group_depth = None;
                }
                depth = depth.saturating_sub(1);
                just_opened_group = false;
                i += 1;
            }
            b'\\' => {
                let in_skip = skip_group_depth.is_some();
                i += 1;
                if i >= len {
                    break;
                }
                let next = bytes[i];
                if next == b'*' {
                    if just_opened_group && skip_group_depth.is_none() {
                        skip_group_depth = Some(depth);
                    }
                    just_opened_group = false;
                    i += 1;
                } else if matches!(next, b'\\' | b'{' | b'}' | b'_') {
                    just_opened_group = false;
                    if !in_skip {
                        return true;
                    }
                    i += 1;
                } else if next == b'\'' {
                    just_opened_group = false;
                    if i + 2 < len
                        && let (Some(hi), Some(lo)) =
                            (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
                    {
                        let decoded = (hi << 4) | lo;
                        if !in_skip && decoded > 0x20 && decoded != 0xA0 {
                            return true;
                        }
                        i += 3;
                    } else {
                        i += 1;
                    }
                } else if next.is_ascii_alphabetic() {
                    let word_start = i;
                    while i < len && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    let word = &rtf[word_start..i];
                    let num_start = i;
                    if i < len && bytes[i] == b'-' {
                        i += 1;
                    }
                    while i < len && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    let num_slice = &rtf[num_start..i];
                    if i < len && bytes[i] == b' ' {
                        i += 1;
                    }
                    if just_opened_group
                        && skip_group_depth.is_none()
                        && is_rtf_metadata_destination(word)
                    {
                        skip_group_depth = Some(depth);
                    } else if !in_skip
                        && word == "u"
                        && let Ok(raw_code) = num_slice.parse::<i32>()
                    {
                        let code_unit = if raw_code < 0 {
                            raw_code.wrapping_add(65_536) as u32
                        } else {
                            raw_code as u32
                        };
                        if let Some(ch) = char::from_u32(code_unit)
                            && !ch.is_whitespace()
                            && ch != '\u{00A0}'
                            && ch != '\u{200B}'
                            && ch != '\u{FEFF}'
                        {
                            return true;
                        }
                    }
                    just_opened_group = false;
                } else {
                    just_opened_group = false;
                    i += 1;
                }
            }
            _ => {
                let Some(ch) = rtf[i..].chars().next() else {
                    break;
                };
                if !ch.is_whitespace() {
                    just_opened_group = false;
                    if skip_group_depth.is_none() && ch != '\u{200B}' && ch != '\u{FEFF}' {
                        return true;
                    }
                }
                i += ch.len_utf8();
            }
        }
    }

    false
}

/// Wraps an HTML snippet in a valid Windows `CF_HTML` (`HTML Format`) envelope with exact UTF-8
/// byte offsets after stripping any pre-existing `CF_HTML` header layers.
pub fn wrap_windows_cf_html(html_fragment: &str) -> String {
    let fragment = normalize_html_for_clipboard_write(html_fragment);
    const PREFIX: &str = "<html>\r\n<body>\r\n<!--StartFragment-->";
    const SUFFIX: &str = "<!--EndFragment-->\r\n</body>\r\n</html>";
    const HEADER_LEN: usize = 105;
    let start_html = HEADER_LEN;
    let start_fragment = start_html + PREFIX.len();
    let end_fragment = start_fragment + fragment.len();
    let end_html = end_fragment + SUFFIX.len();
    format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n{PREFIX}{fragment}{SUFFIX}"
    )
}

fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || matches!(bytes[2], b'\\' | b'/'))
}

fn has_file_uri_scheme(raw: &str) -> bool {
    raw.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
}

fn strip_uri_slash_prefix(input: &str) -> Option<&str> {
    if let Some(rest) = input.strip_prefix('/') {
        return Some(rest);
    }
    input
        .get(..3)
        .filter(|prefix| prefix.eq_ignore_ascii_case("%2F"))
        .map(|_| &input[3..])
}

fn split_first_path_separator(input: &str) -> Option<(&str, &str)> {
    let idx = input.find(['/', '\\'])?;
    Some((&input[..idx], &input[idx + 1..]))
}

fn is_decoded_unc_remote_tail(tail: &str) -> bool {
    let Some((host, share_rest)) = split_first_path_separator(tail) else {
        return false;
    };
    if host.is_empty() || is_windows_drive_path(host) || host == "." {
        return false;
    }
    if host == "?" {
        let Some((sub, unc_tail)) = split_first_path_separator(share_rest) else {
            return false;
        };
        return sub.eq_ignore_ascii_case("UNC") && !unc_tail.trim_matches(['/', '\\']).is_empty();
    }
    !share_rest.trim_matches(['/', '\\']).is_empty()
}

fn decode_local_file_uri_body(raw_body: &str) -> String {
    let decoded = percent_decode_bytes(raw_body);
    if is_windows_drive_path(&decoded) {
        decoded
    } else if let Some(five_slash_tail) = decoded.strip_prefix("//")
        && !five_slash_tail.starts_with(['/', '\\'])
        && is_decoded_unc_remote_tail(five_slash_tail)
    {
        // RFC 8089 Appendix E.3.2 5-slash UNC variant (`file://///server/share/...`):
        // normalize to canonical `//server/share/...` so UNC blocking stays consistent with raw URI.
        format!("//{five_slash_tail}")
    } else {
        format!("/{decoded}")
    }
}

/// Decodes a single RFC 8089 `file://` URI into a local filesystem or UNC (`//host/...`) path.
///
/// Matches the `file://` scheme and `localhost` authority ASCII case-insensitively, percent-decodes
/// before checking for a strict Windows drive prefix (`[A-Za-z]:(/|\|$)` so `file:///C%3A/...` and
/// `file://C:/...` resolve to `C:/...` while POSIX names like `file:///1:2.png` or `file:///a:b`
/// retain their leading `/`), rejects host-only remote authorities without a share segment, and
/// returns `None` when `raw_uri` is not a valid `file://` URI.
pub fn decode_file_uri_path(raw_uri: &str) -> Option<String> {
    if !has_file_uri_scheme(raw_uri) {
        return None;
    }
    let after_scheme = &raw_uri[7..];
    if let Some(body) = strip_uri_slash_prefix(after_scheme) {
        let decoded = decode_local_file_uri_body(body);
        return (!decoded.is_empty()).then_some(decoded);
    }
    if let Some(prefix) = after_scheme.get(..9)
        && prefix.eq_ignore_ascii_case("localhost")
    {
        let tail = &after_scheme[9..];
        if tail.is_empty() {
            return None;
        }
        if let Some(body) = strip_uri_slash_prefix(tail) {
            let decoded = decode_local_file_uri_body(body);
            return (!decoded.is_empty()).then_some(decoded);
        }
    }
    if after_scheme.is_empty() {
        return None;
    }
    let decoded = percent_decode_bytes(after_scheme);
    if is_windows_drive_path(&decoded) {
        return Some(decoded);
    }
    if !is_decoded_unc_remote_tail(&decoded) {
        return None;
    }
    Some(format!("//{decoded}"))
}

/// Percent-decodes an RFC 8089 `text/uri-list` payload into local or remote file paths,
/// ignoring `#` comment lines and blank lines.
pub fn parse_uri_list_paths(raw: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if has_file_uri_scheme(trimmed) {
            if let Some(decoded) = decode_file_uri_path(trimmed) {
                paths.push(decoded);
            }
        } else {
            paths.push(trimmed.to_owned());
        }
    }
    paths
}

/// Returns `true` when `path` uses explicit Windows syntax (drive-letter prefix such as `C:\...`,
/// `C:/...`, or bare `C:`, or a UNC prefix `\\server\share`). POSIX paths starting with `/` or
/// relative filenames containing colons (e.g. `a:b\c`) never match, so literal backslashes in
/// Linux/macOS filenames are preserved and percent-encoded as `%5C`.
pub fn is_windows_style_file_path(path: &str) -> bool {
    is_windows_drive_path(path) || path.starts_with(r"\\")
}

/// Encodes a single local or UNC filesystem path into an RFC 8089 `file://` URI.
///
/// Only explicit Windows drive/UNC paths normalize `\` to `/`; POSIX paths preserve literal `\`
/// characters (as `%5C`) and significant leading/trailing filename spaces (as `%20`).
pub fn encode_local_path_to_file_uri(raw: &str) -> Option<String> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    if raw.trim().is_empty() {
        return None;
    }
    let cleaned = raw.trim_matches(['\r', '\n']);
    if has_file_uri_scheme(cleaned) {
        return Some(cleaned.to_owned());
    }

    let mut out = String::with_capacity(cleaned.len() + 16);
    if is_windows_style_file_path(cleaned) {
        let normalized = cleaned.replace('\\', "/");
        if let Some(remote) = normalized.strip_prefix("//") {
            out.push_str("file://");
            percent_encode_uri_segment(remote, false, &mut out, HEX);
        } else {
            out.push_str("file:///");
            percent_encode_uri_segment(&normalized, true, &mut out, HEX);
        }
    } else if let Some(remote) = cleaned.strip_prefix("//") {
        out.push_str("file://");
        percent_encode_uri_segment(remote, false, &mut out, HEX);
    } else if cleaned.starts_with('/') {
        out.push_str("file://");
        percent_encode_uri_segment(cleaned, false, &mut out, HEX);
    } else {
        out.push_str("file:///");
        percent_encode_uri_segment(cleaned, false, &mut out, HEX);
    }
    Some(out)
}

/// Encodes file paths into an RFC 2483 / RFC 8089 `text/uri-list` payload (`\r\n`-terminated).
pub fn encode_uri_list_paths(paths: &[String]) -> String {
    let mut out = String::new();
    for raw in paths {
        if let Some(uri) = encode_local_path_to_file_uri(raw) {
            out.push_str(&uri);
            out.push_str("\r\n");
        }
    }
    out
}

/// Encodes file paths into GNOME / Nautilus / Nemo / Thunar `x-special/gnome-copied-files`
/// format (`copy\nfile://...\n...`), strictly using `\n` separators without `\r` characters.
pub fn encode_gnome_copied_files_paths(paths: &[String]) -> Vec<u8> {
    let mut uris = Vec::with_capacity(paths.len());
    for raw in paths {
        if let Some(uri) = encode_local_path_to_file_uri(raw) {
            uris.push(uri);
        }
    }
    if uris.is_empty() {
        return Vec::new();
    }
    let mut out = String::from("copy");
    for uri in uris {
        out.push('\n');
        out.push_str(&uri);
    }
    out.into_bytes()
}

fn percent_encode_uri_segment(
    segment: &str,
    preserve_drive_colon: bool,
    out: &mut String,
    hex: &[u8; 16],
) {
    for (idx, &b) in segment.as_bytes().iter().enumerate() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~')
            || (preserve_drive_colon && idx == 1 && b == b':');
        if keep {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(hex[(b >> 4) as usize]));
            out.push(char::from(hex[(b & 0x0F) as usize]));
        }
    }
}

pub(crate) fn percent_decode_bytes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_copy_image_single_img_html_shells_yield_to_image_payload() {
        let chrome_html = concat!(
            "<html>\r\n<body>\r\n",
            "<!--StartFragment-->",
            "<img src=\"https://cdn.example.com/assets/hero.png?w=1200\" alt=\"Hero Banner\"/>",
            "<!--EndFragment-->\r\n</body>\r\n</html>"
        );
        assert!(!prefer_rich_text_over_image(
            Some("https://cdn.example.com/assets/hero.png?w=1200"),
            Some(chrome_html),
            None,
            true,
        ));
        assert!(!prefer_rich_text_over_image(
            Some("Hero Banner"),
            Some(chrome_html),
            None,
            true,
        ));
        assert!(prefer_rich_text_over_image(
            Some("https://cdn.example.com/assets/hero.png?w=1200"),
            Some(chrome_html),
            None,
            false,
        ));
    }

    #[test]
    fn mixed_rich_text_selections_spreadsheets_and_rtf_stay_rich_text() {
        assert!(prefer_rich_text_over_image(
            Some("A1\tB1\n10\t20"),
            Some("<table><tr><td>A1</td><td>B1</td></tr></table>"),
            None,
            true,
        ));
        let figure_html = "<figure><img src=\"https://example.com/a.png\"><figcaption>图 1：系统架构</figcaption></figure>";
        assert!(prefer_rich_text_over_image(
            Some("图 1：系统架构"),
            Some(figure_html),
            None,
            true,
        ));
        assert!(prefer_rich_text_over_image(
            Some("Styled title"),
            Some("<img src=\"https://example.com/a.png\">"),
            Some(r"{\rtf1\ansi Styled title}"),
            true,
        ));
    }

    #[test]
    fn normalize_html_for_clipboard_write_strips_cf_html_headers_without_double_wrapping() {
        let cf_html = concat!(
            "Version:0.9\r\n",
            "StartHTML:0000000105\r\n",
            "EndHTML:0000000240\r\n",
            "StartFragment:0000000141\r\n",
            "EndFragment:0000000204\r\n",
            "SourceURL:https://example.com\r\n",
            "<html>\r\n<body>\r\n",
            "<!--StartFragment--><b>Hello &amp; <i>World</i></b><!--EndFragment-->\r\n",
            "</body>\r\n</html>"
        );
        assert_eq!(
            normalize_html_for_clipboard_write(cf_html),
            "<b>Hello &amp; <i>World</i></b>"
        );

        let double_wrapped = format!(
            "Version:0.9\r\nStartHTML:0000000097\r\nEndHTML:0000000500\r\nStartFragment:0000000133\r\nEndFragment:0000000460\r\n<html><body><!--StartFragment-->{cf_html}<!--EndFragment--></body></html>"
        );
        assert_eq!(
            normalize_html_for_clipboard_write(&double_wrapped),
            "<b>Hello &amp; <i>World</i></b>"
        );

        let plain_html = "<p>Version:0.9 StartHTML:0000000105</p>";
        assert_eq!(normalize_html_for_clipboard_write(plain_html), plain_html);
    }

    #[test]
    fn extract_visible_text_and_ghost_detection_handle_html_and_rtf() {
        let cf_html = concat!(
            "Version:0.9\r\n",
            "StartHTML:0000000105\r\n",
            "EndHTML:0000000300\r\n",
            "StartFragment:0000000141\r\n",
            "EndFragment:0000000270\r\n",
            "<html><head><style>.a{color:red}</style></head><body>",
            "<!--StartFragment--><div>Hello &amp; &#x4E2D;&#25991;<br>Line 2</div><!--EndFragment-->",
            "</body></html>"
        );
        assert_eq!(
            extract_visible_text_from_html(cf_html),
            Some("Hello & 中文\nLine 2".to_owned())
        );

        let ghost_html = "<html><head><style>body { color: red; }</style></head><body><!--StartFragment--><p>&nbsp;  </p><br><!--EndFragment--></body></html>";
        assert!(!has_substantive_html(ghost_html));
        assert!(has_substantive_html("<div><b>Hello</b></div>"));

        let ghost_rtf = r"{\rtf1\ansi\deff0 {\fonttbl{\f0 Arial;}} {\colortbl;\red0\green0\blue0;} \par \tab \'20 \'a0 }";
        assert!(!has_substantive_rtf(ghost_rtf));
        assert!(has_substantive_rtf(r"{\rtf1\ansi Hello}"));
        assert!(has_substantive_rtf(r"{\rtf1\ansi \u20013?}"));
    }

    #[test]
    fn cf_html_wrapper_and_uri_list_codec_preserve_exact_utf8_offsets_and_paths() {
        let snippet = "<p>你好 &amp; <b>ClipboardX</b></p>";
        let wrapped = wrap_windows_cf_html(snippet);
        assert_eq!(normalize_html_for_clipboard_write(&wrapped), snippet);
        assert!(
            wrapped
                .as_bytes()
                .get(105..)
                .is_some_and(|b| b.starts_with(b"<html>"))
        );

        let paths = vec![
            "/home/alice/My Photos/截图 01.png".to_owned(),
            "//nas-offline/design/hero.png".to_owned(),
        ];
        let encoded = encode_uri_list_paths(&paths);
        let parsed = parse_uri_list_paths(&format!("# comment\r\n{encoded}"));
        assert_eq!(parsed, paths);
    }

    #[test]
    fn counterexample_posix_literal_backslash_encodes_as_percent_5c_without_splitting_dirs() {
        // Reproduces Linux filename `/tmp/a\b` being misencoded as `/tmp/a/b`, plus significant
        // trailing spaces and colon-prefixed relative names that must not trigger Windows rules.
        let posix_paths = vec![
            r"/tmp/a\b".to_owned(),
            r"/home/alice/dir/foo\bar baz.png".to_owned(),
            r"/c:literal\file".to_owned(),
            "/tmp/trailing ".to_owned(),
        ];
        let encoded = encode_uri_list_paths(&posix_paths);
        assert_eq!(
            encoded,
            "file:///tmp/a%5Cb\r\nfile:///home/alice/dir/foo%5Cbar%20baz.png\r\nfile:///c%3Aliteral%5Cfile\r\nfile:///tmp/trailing%20\r\n"
        );
        assert_eq!(parse_uri_list_paths(&encoded), posix_paths);

        assert!(!is_windows_style_file_path(r"a:b\c"));
        assert_eq!(
            encode_local_path_to_file_uri(r"a:b\c"),
            Some("file:///a%3Ab%5Cc".to_owned())
        );

        // Windows drive and UNC paths still normalize directory separators to `/`.
        let win_paths = vec![
            r"C:\Users\Alice\My Pic.png".to_owned(),
            r"\\192.168.1.10\share\a b.txt".to_owned(),
        ];
        let win_encoded = encode_uri_list_paths(&win_paths);
        assert_eq!(
            win_encoded,
            "file:///C:/Users/Alice/My%20Pic.png\r\nfile://192.168.1.10/share/a%20b.txt\r\n"
        );
    }

    #[test]
    fn property_posix_uri_list_roundtrip_preserves_backslashes_spaces_colons_and_unicode() {
        const SEGMENTS: &[&str] = &[
            "a\\b",
            "back\\\\double",
            "12:30",
            "c:root",
            "space name",
            "100%real",
            "截图_中文",
            "a,b;c#d",
        ];

        let mut seed: u64 = 0x2026_1211_3030_5C5C;
        for _ in 0..256 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let seg1 = SEGMENTS[(seed as usize) % SEGMENTS.len()];
            let seg2 = SEGMENTS[((seed >> 8) as usize) % SEGMENTS.len()];
            let path = format!("/{seg1}/{seg2}");
            let encoded = encode_uri_list_paths(std::slice::from_ref(&path));
            assert!(
                !encoded.contains('\\'),
                "raw backslash leaked into URI: {encoded}"
            );
            assert_eq!(
                encoded.matches("%5C").count(),
                path.matches('\\').count(),
                "backslash count mismatch for {path} -> {encoded}"
            );
            assert_eq!(parse_uri_list_paths(&encoded), vec![path]);
        }
    }

    #[test]
    fn counterexample_file_uri_handles_percent_encoded_drive_colon_case_and_posix_colons() {
        // Percent-encoded Windows drive colons (`%3A`/`%3a`) and uppercase scheme/authority
        // must decode identically to standard `file:///C:/...` paths without leaving a bogus `/`.
        assert_eq!(
            decode_file_uri_path("file:///C%3A/Users/Alice/My%20Pic.png"),
            Some("C:/Users/Alice/My Pic.png".to_owned())
        );
        assert_eq!(
            decode_file_uri_path("FILE://LOCALHOST/d%3a/docs/report.pdf"),
            Some("d:/docs/report.pdf".to_owned())
        );
        assert_eq!(
            decode_file_uri_path("File://LocalHost/Users/alice/shot%201.png"),
            Some("/Users/alice/shot 1.png".to_owned())
        );

        // POSIX filenames containing colons at index 1 must keep their leading `/` because they
        // are not Windows drive-letter paths.
        assert_eq!(
            decode_file_uri_path("file:///1:2.png"),
            Some("/1:2.png".to_owned())
        );
        assert_eq!(
            decode_file_uri_path("file:///a:b/test.png"),
            Some("/a:b/test.png".to_owned())
        );

        // Remote file URI authority preserves the `//` UNC prefix and bare authority-only URIs
        // degrade cleanly instead of emitting broken relative paths.
        assert_eq!(
            decode_file_uri_path("FILE://fileserver/share/a%20b.png"),
            Some("//fileserver/share/a b.png".to_owned())
        );
        assert_eq!(decode_file_uri_path("file://"), None);
        assert_eq!(decode_file_uri_path("file://localhost"), None);

        // Uppercase `FILE://` inputs passed to the encoder must not be double-wrapped.
        assert_eq!(
            encode_local_path_to_file_uri("FILE:///tmp/already.txt"),
            Some("FILE:///tmp/already.txt".to_owned())
        );
    }

    #[test]
    fn counterexample_rfc8089_4_and_5_slash_and_ipv6_unc_uris_stay_blocked_after_decode() {
        use cbx_model::is_network_unc_path;

        let cases = [
            (
                "file:////nas-offline/design/hero%201.png",
                "//nas-offline/design/hero 1.png",
            ),
            (
                "FILE://///nas-offline/design/hero%201.png",
                "//nas-offline/design/hero 1.png",
            ),
            (
                "file:///%2Fnas-offline/design/hero.png",
                "//nas-offline/design/hero.png",
            ),
            (
                "file:///%2F%2Fnas-offline/design/hero.png",
                "//nas-offline/design/hero.png",
            ),
            (
                "file://[2001:db8::1]/share/spec%201.pdf",
                "//[2001:db8::1]/share/spec 1.pdf",
            ),
            (
                "file:////[2001:db8::1]/share/spec%201.pdf",
                "//[2001:db8::1]/share/spec 1.pdf",
            ),
            (
                "file://///[2001:db8::1]/share/spec%201.pdf",
                "//[2001:db8::1]/share/spec 1.pdf",
            ),
            (
                "file://///?/UNC/nas-offline/share/a.png",
                "//?/UNC/nas-offline/share/a.png",
            ),
        ];

        for (uri, expected_decoded) in cases {
            assert!(
                is_network_unc_path(uri),
                "raw URI must be blocked as UNC: {uri}"
            );
            let decoded = decode_file_uri_path(uri);
            assert_eq!(decoded.as_deref(), Some(expected_decoded), "uri={uri}");
            assert!(
                is_network_unc_path(expected_decoded),
                "decoded path must stay blocked as UNC: {expected_decoded}"
            );
        }
    }

    #[test]
    fn counterexample_file_uri_and_unc_agree_on_mixed_slashes_localhost_unc_and_drive_authorities()
    {
        use cbx_model::is_network_unc_path;

        // `file://C:/...` is classified as a local drive path and must decode to `C:/...`
        // rather than `//C:/...`.
        assert_eq!(
            decode_file_uri_path("file://C:/Users/Alice/My%20Pic.png"),
            Some("C:/Users/Alice/My Pic.png".to_owned())
        );
        assert_eq!(
            decode_file_uri_path("file://C%3A/Users/Alice/My%20Pic.png"),
            Some("C:/Users/Alice/My Pic.png".to_owned())
        );

        // Bare remote authorities without a share segment cannot be opened as files and return None.
        assert_eq!(decode_file_uri_path("file://nas-offline"), None);
        assert_eq!(decode_file_uri_path("file://nas-offline/"), None);

        // Mixed slashes, `file://localhost//...`, encoded `%5C%5C`, `%3F`, and `%2F` prefixes must
        // preserve identical UNC classification before and after decoding.
        let cases = [
            (
                "file://localhost//nas-offline/share/a.png",
                "//nas-offline/share/a.png",
                true,
            ),
            (
                "file://localhost///nas-offline/share/a.png",
                "//nas-offline/share/a.png",
                true,
            ),
            (
                r"file:////nas-offline\share\a.png",
                r"//nas-offline\share\a.png",
                true,
            ),
            (
                r"file://///nas-offline\share\a.png",
                r"//nas-offline\share\a.png",
                true,
            ),
            (
                "file:////%3F/UNC/nas-offline/share/a.png",
                "//?/UNC/nas-offline/share/a.png",
                true,
            ),
            (
                "file://localhost.evil.com/share/a.png",
                "//localhost.evil.com/share/a.png",
                true,
            ),
            (
                "file:////%3F/C:/Users/Alice/a.png",
                "//?/C:/Users/Alice/a.png",
                false,
            ),
            ("file:///%5C%5C%20", r"/\\ ", false),
            (
                "file://%2Fnas-offline/share/a.png",
                "/nas-offline/share/a.png",
                false,
            ),
            (
                "file://%2F%2Fnas-offline/share/a.png",
                "//nas-offline/share/a.png",
                true,
            ),
        ];

        for (uri, expected_decoded, expected_unc) in cases {
            assert_eq!(
                is_network_unc_path(uri),
                expected_unc,
                "raw UNC mismatch for {uri}"
            );
            let decoded = decode_file_uri_path(uri);
            assert_eq!(decoded.as_deref(), Some(expected_decoded), "uri={uri}");
            assert_eq!(
                is_network_unc_path(expected_decoded),
                expected_unc,
                "decoded UNC mismatch for {expected_decoded}"
            );
        }
    }

    #[test]
    fn property_unc_classification_is_invariant_across_file_uri_decoding() {
        use cbx_model::is_network_unc_path;

        let schemes = ["file://", "FILE://", "File://"];
        let authorities = ["", "localhost", "LOCALHOST"];
        let slash_prefixes = ["/", "//", "///", "/%2F", "%2F", "%2F%2F", "/%2F%2F"];
        let tails = [
            "Users/alice/shot%201.png",
            "C:/Users/alice/shot%201.png",
            "C%3A/Users/alice/shot%201.png",
            "?/C:/Users/alice/a.png",
            "%3F/C:/Users/alice/a.png",
            "./PhysicalDrive0",
            "%2E/PhysicalDrive0",
            "?/UNC/nas-offline/share/a.png",
            "%3F/UNC/nas-offline/share/a.png",
            r"?\UNC\nas-offline\share\a.png",
            "nas-offline/share/a.png",
            r"nas-offline\share\a.png",
            "[2001:db8::1]/share/a.png",
            "%5C%5Cnas-offline%5Cshare%5Ca.png",
            "%5C%5C%3F%5CC:%5CUsers%5Ca.png",
            "%5C%5C%3F%5CUNC%5Cnas%5Cshare%5Ca.png",
        ];

        let mut tested = 0usize;
        for &scheme in &schemes {
            for &auth in &authorities {
                for &slashes in &slash_prefixes {
                    for &tail in &tails {
                        let uri = format!("{scheme}{auth}{slashes}{tail}");
                        if let Some(decoded) = decode_file_uri_path(&uri) {
                            assert_eq!(
                                is_network_unc_path(&uri),
                                is_network_unc_path(&decoded),
                                "UNC classification diverged between raw `{uri}` and decoded `{decoded}`"
                            );
                            tested += 1;
                        }
                    }
                }
            }
            for &direct_tail in &[
                "C:/Users/alice/a.png",
                "C%3A/Users/alice/a.png",
                "nas-offline/share/a.png",
                r"nas-offline\share\a.png",
                "[2001:db8::1]/share/a.png",
                "localhost.evil.com/share/a.png",
            ] {
                let uri = format!("{scheme}{direct_tail}");
                let decoded = decode_file_uri_path(&uri);
                assert!(decoded.is_some(), "expected decodable URI: {uri}");
                if let Some(path) = decoded {
                    assert_eq!(
                        is_network_unc_path(&uri),
                        is_network_unc_path(&path),
                        "UNC classification diverged between raw `{uri}` and decoded `{path}`"
                    );
                    tested += 1;
                }
            }
        }
        assert!(tested > 900);
    }

    #[test]
    fn property_rfc8089_file_uri_case_and_colon_encoding_invariants() {
        const SCHEMES: &[&str] = &["file://", "FILE://", "File://"];
        const AUTH_PREFIXES: &[&str] = &["/", "localhost/", "LOCALHOST/", "LocalHost/"];
        const COLONS: &[&str] = &[":", "%3A", "%3a"];
        const DRIVES: &[char] = &['C', 'D', 'z', 'a'];
        const TAILS: &[&str] = &["Users/Alice/a%20b.png", "dir/sub/file.txt", ""];

        for &scheme in SCHEMES {
            for &auth in AUTH_PREFIXES {
                for &drive in DRIVES {
                    for &colon in COLONS {
                        for &tail in TAILS {
                            let uri = if tail.is_empty() {
                                format!("{scheme}{auth}{drive}{colon}")
                            } else {
                                format!("{scheme}{auth}{drive}{colon}/{tail}")
                            };
                            let expected = if tail.is_empty() {
                                format!("{drive}:")
                            } else {
                                format!("{drive}:/{}", percent_decode_bytes(tail))
                            };
                            assert_eq!(
                                decode_file_uri_path(&uri),
                                Some(expected.clone()),
                                "mismatch for {uri}"
                            );
                            assert_eq!(parse_uri_list_paths(&uri), vec![expected]);
                        }
                    }
                }
            }
        }
    }
}
