//! Workspace-wide architecture axiom gates enforcing the consolidated 14-crate strict DAG,
//! three-layer OS platform isolation, zero lateral sibling capability references,
//! capability-driven business layers, unsafe-code quarantine, zero-clippy-allow discipline,
//! lean dependencies, high-cohesion file line budget, and bilingual locale symmetry.

mod axioms;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const MAX_SOURCE_FILE_LINES: usize = 1_500;

pub(crate) fn workspace_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest)
}

pub(crate) fn is_axioms_test_file(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/");
    normalized.ends_with("/tests/architecture_axioms.rs") || normalized.contains("/tests/axioms/")
}

pub(crate) fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut sorted: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    sorted.sort();
    for path in sorted {
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && matches!(name, "target" | ".git" | "node_modules")
            {
                continue;
            }
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

pub(crate) fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

pub(crate) fn parse_workspace_members(root: &Path) -> Vec<String> {
    let raw = fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    let mut members = Vec::new();
    let mut in_members = false;
    for raw_line in raw.lines() {
        let t = strip_toml_comment(raw_line).trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with("members") && t.contains('[') {
            in_members = true;
            if t.contains(']') {
                break;
            }
            continue;
        }
        if in_members {
            if t.starts_with(']') {
                break;
            }
            if let Some(start) = t.find('"')
                && let Some(end) = t[start + 1..].find('"')
            {
                members.push(t[start + 1..start + 1 + end].to_owned());
            }
        }
    }
    members
}

#[derive(Debug, Default)]
pub(crate) struct CrateManifest {
    pub(crate) name: String,
    pub(crate) inherits_workspace_lints: bool,
    pub(crate) all_deps: BTreeSet<String>,
    pub(crate) unconditional_deps: BTreeSet<String>,
}

pub(crate) fn parse_crate_manifest(crate_dir: &Path) -> CrateManifest {
    let raw = fs::read_to_string(crate_dir.join("Cargo.toml")).unwrap_or_default();
    let mut out = CrateManifest::default();
    let mut section = String::new();

    for raw_line in raw.lines() {
        let t = strip_toml_comment(raw_line).trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') {
            section = t[1..t.len() - 1].trim().to_owned();
            continue;
        }
        if section == "package"
            && let Some(rest) = t.strip_prefix("name")
            && let Some(val) = rest.trim_start().strip_prefix('=')
        {
            out.name = val.trim().trim_matches('"').to_owned();
            continue;
        }
        if section == "lints"
            && let Some(rest) = t.strip_prefix("workspace")
            && let Some(val) = rest.trim_start().strip_prefix('=')
            && val.trim() == "true"
        {
            out.inherits_workspace_lints = true;
            continue;
        }
        let is_prod_deps = section == "dependencies"
            || (section.starts_with("target.") && section.ends_with(".dependencies"));
        if is_prod_deps && let Some((lhs, _)) = t.split_once('=') {
            let dep_name = lhs
                .trim()
                .split('.')
                .next()
                .unwrap_or_default()
                .trim()
                .trim_matches('"');
            if !dep_name.is_empty() {
                out.all_deps.insert(dep_name.to_owned());
                if section == "dependencies" {
                    out.unconditional_deps.insert(dep_name.to_owned());
                }
            }
        }
    }
    out
}

/// Lexical state-machine scanner stripping Rust line comments (`// ...`) and nested block
/// comments (`/* ... /* ... */ ... */`) while preserving newlines, string literals, and raw
/// strings (`r#"..."#`) verbatim.
///
/// When `mask_strings` is `true`, the interior bytes of string/byte-string literals are replaced
/// with spaces (preserving newlines and line numbers) so keyword checks never trigger false
/// positives on string contents or fail to see `//` embedded inside URLs.
pub(crate) fn lex_strip_rust(raw: &str, mask_strings: bool) -> String {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut block_depth = 0usize;

    while i < len {
        if block_depth > 0 {
            if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_depth += 1;
                out.push_str("  ");
                i += 2;
            } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                block_depth -= 1;
                out.push_str("  ");
                i += 2;
            } else if bytes[i] == b'\n' {
                out.push('\n');
                i += 1;
            } else {
                let ch = raw[i..].chars().next().unwrap_or(' ');
                out.push(' ');
                i += ch.len_utf8();
            }
            continue;
        }

        // Line comment `//...`
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment `/*...*/`
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            block_depth = 1;
            out.push_str("  ");
            i += 2;
            continue;
        }

        // Raw string literal `r"..."`, `r#"..."#`, `br"..."`, `br#"..."#`
        let raw_prefix_start = if bytes[i] == b'b' && i + 1 < len && bytes[i + 1] == b'r' {
            Some(i + 2)
        } else if bytes[i] == b'r' {
            let prev_is_ident =
                i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if prev_is_ident { None } else { Some(i + 1) }
        } else {
            None
        };
        if let Some(mut j) = raw_prefix_start {
            let mut hashes = 0usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                let prefix_slice = &raw[i..=j];
                if mask_strings {
                    out.push('"');
                } else {
                    out.push_str(prefix_slice);
                }
                i = j + 1;
                while i < len {
                    if bytes[i] == b'"' {
                        let mut k = i + 1;
                        let mut matched = 0usize;
                        while matched < hashes && k < len && bytes[k] == b'#' {
                            matched += 1;
                            k += 1;
                        }
                        if matched == hashes {
                            if mask_strings {
                                out.push('"');
                            } else {
                                out.push_str(&raw[i..k]);
                            }
                            i = k;
                            break;
                        }
                    }
                    let ch = raw[i..].chars().next().unwrap_or(' ');
                    if mask_strings {
                        out.push(if ch == '\n' { '\n' } else { ' ' });
                    } else {
                        out.push(ch);
                    }
                    i += ch.len_utf8();
                }
                continue;
            }
        }

        // Normal string or byte string literal `"..."` / `b"..."`
        let is_byte_str = bytes[i] == b'b' && i + 1 < len && bytes[i + 1] == b'"';
        if bytes[i] == b'"' || is_byte_str {
            if is_byte_str {
                if !mask_strings {
                    out.push('b');
                }
                i += 1;
            }
            out.push('"');
            i += 1;
            let mut escaped = false;
            while i < len {
                let ch = raw[i..].chars().next().unwrap_or(' ');
                if escaped {
                    escaped = false;
                    if mask_strings {
                        out.push(if ch == '\n' { '\n' } else { ' ' });
                    } else {
                        out.push(ch);
                    }
                    i += ch.len_utf8();
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    if mask_strings {
                        out.push(' ');
                    } else {
                        out.push(ch);
                    }
                    i += 1;
                    continue;
                }
                if ch == '"' {
                    out.push('"');
                    i += 1;
                    break;
                }
                if mask_strings {
                    out.push(if ch == '\n' { '\n' } else { ' ' });
                } else {
                    out.push(ch);
                }
                i += ch.len_utf8();
            }
            continue;
        }

        // Character literal `'a'`, `'\''`, `'\\'` (avoid confusing lifetimes like `'a`)
        if bytes[i] == b'\'' {
            let mut look = i + 1;
            let mut is_char_lit = false;
            if look < len && bytes[look] == b'\\' {
                look += 1;
                if look < len {
                    let esc_ch = raw[look..].chars().next().unwrap_or(' ');
                    look += esc_ch.len_utf8();
                    // Handle `\xNN` or `\u{...}` escapes cleanly.
                    while look < len
                        && bytes[look] != b'\''
                        && bytes[look] != b'\n'
                        && look - i < 12
                    {
                        let c = raw[look..].chars().next().unwrap_or(' ');
                        look += c.len_utf8();
                    }
                    if look < len && bytes[look] == b'\'' {
                        is_char_lit = true;
                        look += 1;
                    }
                }
            } else if look < len {
                let c = raw[look..].chars().next().unwrap_or(' ');
                if c != '\'' && c != '\n' {
                    look += c.len_utf8();
                    if look < len && bytes[look] == b'\'' {
                        is_char_lit = true;
                        look += 1;
                    }
                }
            }
            if is_char_lit {
                if mask_strings {
                    out.push_str("' '");
                } else {
                    out.push_str(&raw[i..look]);
                }
                i = look;
                continue;
            }
        }

        let ch = raw[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub(crate) fn strip_rust_comments_for_scan(raw: &str) -> String {
    lex_strip_rust(raw, false)
}

pub(crate) fn strip_rust_comments_and_strings(raw: &str) -> String {
    lex_strip_rust(raw, true)
}

/// Returns the production code portion of a Rust source file (everything before the first
/// `#[cfg(test)]` test-module block, stripped of comments and string interiors).
pub(crate) fn strip_production_code(raw: &str) -> String {
    let prod = raw.split("#[cfg(test)]").next().unwrap_or(raw);
    strip_rust_comments_and_strings(prod)
}

pub(crate) fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

/// Extracts the immediate root module segment(s) referenced right after `prefix` (e.g. `"crate::"`
/// or `"super::"`), expanding braced group imports such as `use crate::{ffi, window::foo};`.
pub(crate) fn extract_referenced_segments_after_prefix(
    code: &str,
    prefix: &str,
) -> BTreeSet<String> {
    let mut segments = BTreeSet::new();
    let bytes = code.as_bytes();
    let mut search_from = 0;

    while let Some(rel_idx) = code[search_from..].find(prefix) {
        let abs_idx = search_from + rel_idx;
        let prev_is_ident = abs_idx > 0
            && code[..abs_idx]
                .chars()
                .next_back()
                .is_some_and(is_ident_char);
        let after_idx = abs_idx + prefix.len();
        search_from = after_idx;
        if prev_is_ident || after_idx >= bytes.len() {
            continue;
        }

        let rest = code[after_idx..].trim_start();
        if let Some(inside_braces) = rest.strip_prefix('{') {
            let mut depth = 1usize;
            let mut group = String::new();
            for ch in inside_braces.chars() {
                if ch == '{' {
                    depth += 1;
                    group.push(ch);
                } else if ch == '}' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    group.push(ch);
                } else if depth == 1 {
                    group.push(ch);
                }
            }
            for item in group.split(',') {
                let first_seg: String = item
                    .trim_start()
                    .chars()
                    .take_while(|c| is_ident_char(*c))
                    .collect();
                if !first_seg.is_empty() {
                    segments.insert(first_seg);
                }
            }
        } else {
            let first_seg: String = rest.chars().take_while(|c| is_ident_char(*c)).collect();
            if !first_seg.is_empty() {
                segments.insert(first_seg);
            }
        }
    }

    segments
}
