//! Workspace-wide architecture axiom gates enforcing the declared workspace crate set and strict DAG,
//! three-layer OS platform isolation, zero lateral sibling capability references,
//! capability-driven business layers, unsafe-code quarantine, zero-clippy-allow discipline,
//! lean dependencies, high-cohesion file line budget, bilingual locale symmetry, and
//! documentation / CLI single-source-of-truth synchronization.

mod axioms;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Default line ceiling for one source file. It is a ratchet against accidental sprawl, not a
/// design rule: a cohesive file may exceed it only when registered in
/// [`LINE_BUDGET_EXCEPTIONS`].
pub(crate) const MAX_SOURCE_FILE_LINES: usize = 1_500;
/// Registered files allowed above [`MAX_SOURCE_FILE_LINES`], each with its own ceiling. A
/// ceiling may only go down; an entry must be removed once its file is back under the default.
pub(crate) const LINE_BUDGET_EXCEPTIONS: &[(&str, usize)] = &[];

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

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CrateManifest {
    pub(crate) name: String,
    pub(crate) inherits_workspace_lints: bool,
    pub(crate) all_deps: BTreeSet<String>,
    pub(crate) unconditional_deps: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ManifestDepScope {
    None,
    Table {
        unconditional: bool,
    },
    SubTable {
        dep_key: String,
        unconditional: bool,
    },
}

fn classify_manifest_dep_section(section: &str) -> ManifestDepScope {
    if section == "dependencies" || section == "build-dependencies" {
        return ManifestDepScope::Table {
            unconditional: true,
        };
    }
    if let Some(dep) = section
        .strip_prefix("dependencies.")
        .or_else(|| section.strip_prefix("build-dependencies."))
    {
        let key = dep.trim().trim_matches('"').trim_matches('\'');
        if !key.is_empty() {
            return ManifestDepScope::SubTable {
                dep_key: key.to_owned(),
                unconditional: true,
            };
        }
    }
    if section.starts_with("target.") {
        if section.ends_with(".dependencies") || section.ends_with(".build-dependencies") {
            return ManifestDepScope::Table {
                unconditional: false,
            };
        }
        if let Some((_, dep)) = section
            .rsplit_once(".dependencies.")
            .or_else(|| section.rsplit_once(".build-dependencies."))
        {
            let key = dep.trim().trim_matches('"').trim_matches('\'');
            if !key.is_empty() {
                return ManifestDepScope::SubTable {
                    dep_key: key.to_owned(),
                    unconditional: false,
                };
            }
        }
    }
    ManifestDepScope::None
}

fn extract_quoted_toml_string(val: &str) -> Option<&str> {
    let trimmed = val.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        return rest.split('"').next();
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        return rest.split('\'').next();
    }
    None
}

fn extract_inline_package_override(rhs: &str) -> Option<&str> {
    let trimmed = rhs.trim();
    let inside = trimmed.strip_prefix('{')?.strip_suffix('}')?;
    for entry in inside.split(',') {
        let Some((k, v)) = entry.split_once('=') else {
            continue;
        };
        if k.trim() == "package" {
            return extract_quoted_toml_string(v).filter(|s| !s.is_empty());
        }
    }
    None
}

fn record_manifest_dep(out: &mut CrateManifest, dep_name: &str, unconditional: bool) {
    let clean = dep_name.trim().trim_matches('"').trim_matches('\'');
    if clean.is_empty() {
        return;
    }
    out.all_deps.insert(clean.to_owned());
    if unconditional {
        out.unconditional_deps.insert(clean.to_owned());
    }
}

pub(crate) fn parse_crate_manifest_str(raw: &str) -> CrateManifest {
    let mut out = CrateManifest::default();
    let mut section = String::new();
    let mut dep_scope = ManifestDepScope::None;

    for raw_line in raw.lines() {
        let t = strip_toml_comment(raw_line).trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') && !t.starts_with("[[") {
            section = t[1..t.len() - 1].trim().to_owned();
            dep_scope = classify_manifest_dep_section(&section);
            if let ManifestDepScope::SubTable {
                ref dep_key,
                unconditional,
            } = dep_scope
            {
                record_manifest_dep(&mut out, dep_key, unconditional);
            }
            continue;
        }
        if t.starts_with("[[") {
            section.clear();
            dep_scope = ManifestDepScope::None;
            continue;
        }
        if section == "package"
            && let Some(rest) = t.strip_prefix("name")
            && let Some(val) = rest.trim_start().strip_prefix('=')
            && let Some(pkg_name) = extract_quoted_toml_string(val)
        {
            out.name = pkg_name.to_owned();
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
        if section.is_empty()
            && let Some(rest) = t.strip_prefix("lints.workspace")
            && let Some(val) = rest.trim_start().strip_prefix('=')
            && val.trim() == "true"
        {
            out.inherits_workspace_lints = true;
            continue;
        }

        match dep_scope {
            ManifestDepScope::None => {}
            ManifestDepScope::Table { unconditional } => {
                if let Some((lhs, rhs)) = t.split_once('=') {
                    let dep_key = lhs.trim().split('.').next().unwrap_or_default();
                    record_manifest_dep(&mut out, dep_key, unconditional);
                    if let Some(real_pkg) = extract_inline_package_override(rhs) {
                        record_manifest_dep(&mut out, real_pkg, unconditional);
                    }
                }
            }
            ManifestDepScope::SubTable { unconditional, .. } => {
                if let Some((lhs, rhs)) = t.split_once('=')
                    && lhs.trim() == "package"
                    && let Some(real_pkg) = extract_quoted_toml_string(rhs)
                {
                    record_manifest_dep(&mut out, real_pkg, unconditional);
                }
            }
        }
    }
    out
}

pub(crate) fn parse_crate_manifest(crate_dir: &Path) -> CrateManifest {
    let raw = fs::read_to_string(crate_dir.join("Cargo.toml")).unwrap_or_default();
    parse_crate_manifest_str(&raw)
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

fn is_test_only_cfg_predicate(compact_pred: &str) -> bool {
    if compact_pred == "test" {
        return true;
    }
    let Some(all_inner) = compact_pred
        .strip_prefix("all(")
        .and_then(|s| s.strip_suffix(')'))
    else {
        return false;
    };
    let mut depth = 0usize;
    let mut clause_start = 0usize;
    for (idx, b) in all_inner.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                if is_test_only_cfg_predicate(&all_inner[clause_start..idx]) {
                    return true;
                }
                clause_start = idx + 1;
            }
            _ => {}
        }
    }
    is_test_only_cfg_predicate(&all_inner[clause_start..])
}

fn is_test_only_cfg_attr(attr_inner: &str) -> bool {
    let compact: String = attr_inner.chars().filter(|c| !c.is_whitespace()).collect();
    let Some(pred) = compact
        .strip_prefix("cfg(")
        .and_then(|s| s.strip_suffix(')'))
    else {
        return false;
    };
    is_test_only_cfg_predicate(pred)
}

fn skip_ascii_ws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    pos
}

fn read_ascii_ident(bytes: &[u8], pos: usize) -> (&[u8], usize) {
    let mut end = pos;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    (&bytes[pos..end], end)
}

fn item_requires_semicolon_terminator(bytes: &[u8], start: usize) -> bool {
    let mut cur = skip_ascii_ws(bytes, start);
    let (kw1, next1) = read_ascii_ident(bytes, cur);
    if kw1 == b"pub" {
        cur = skip_ascii_ws(bytes, next1);
        if cur < bytes.len() && bytes[cur] == b'(' {
            let mut depth = 1usize;
            cur += 1;
            while cur < bytes.len() && depth > 0 {
                if bytes[cur] == b'(' {
                    depth += 1;
                } else if bytes[cur] == b')' {
                    depth -= 1;
                }
                cur += 1;
            }
            cur = skip_ascii_ws(bytes, cur);
        }
    }
    let (kw, after_kw) = read_ascii_ident(bytes, cur);
    match kw {
        b"use" | b"type" | b"static" | b"let" => true,
        b"const" => {
            let after_const = skip_ascii_ws(bytes, after_kw);
            let (next_kw, _) = read_ascii_ident(bytes, after_const);
            !matches!(next_kw, b"fn" | b"unsafe" | b"extern")
        }
        _ => false,
    }
}

fn find_annotated_rust_item_end(bytes: &[u8], item_start: usize) -> usize {
    let len = bytes.len();
    let semicolon_only = item_requires_semicolon_terminator(bytes, item_start);
    let mut pos = item_start;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;

    while pos < len {
        match bytes[pos] {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => {
                brace += 1;
            }
            b'}' => {
                if brace > 0 {
                    brace -= 1;
                    if !semicolon_only && brace == 0 && paren == 0 && bracket == 0 {
                        return pos + 1;
                    }
                }
            }
            b';' if paren == 0 && bracket == 0 && brace == 0 => {
                return pos + 1;
            }
            _ => {}
        }
        pos += 1;
    }
    len
}

/// Strips comments, string interiors, and ONLY the specific Rust items gated by `#[cfg(test)]`
/// or `#[cfg(all(..., test, ...))]`, preserving exact 1-based line numbers and keeping any
/// production code that appears after inline test items or modules.
pub(crate) fn strip_production_code(raw: &str) -> String {
    let stripped = strip_rust_comments_and_strings(raw);
    let mut bytes = stripped.into_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    // Handle whole-file `#![cfg(test)]` inner attribute if present near the top.
    let top = skip_ascii_ws(&bytes, 0);
    if top + 2 < len && bytes[top] == b'#' && bytes[top + 1] == b'!' && bytes[top + 2] == b'[' {
        let mut depth = 1usize;
        let mut cur = top + 3;
        while cur < len && depth > 0 {
            if bytes[cur] == b'[' {
                depth += 1;
            } else if bytes[cur] == b']' {
                depth -= 1;
            }
            cur += 1;
        }
        if depth == 0
            && let Ok(inner) = std::str::from_utf8(&bytes[top + 3..cur - 1])
            && is_test_only_cfg_attr(inner)
        {
            for b in &mut bytes {
                if *b != b'\n' {
                    *b = b' ';
                }
            }
            return String::from_utf8(bytes).unwrap_or_default();
        }
    }

    while i < len {
        if i + 1 < len && bytes[i] == b'#' && bytes[i + 1] == b'[' {
            let group_start = i;
            let mut cur = i;
            let mut has_test_only_cfg = false;

            while cur + 1 < len && bytes[cur] == b'#' && bytes[cur + 1] == b'[' {
                let attr_body_start = cur + 2;
                let mut depth = 1usize;
                cur += 2;
                while cur < len && depth > 0 {
                    if bytes[cur] == b'[' {
                        depth += 1;
                    } else if bytes[cur] == b']' {
                        depth -= 1;
                    }
                    cur += 1;
                }
                if depth == 0
                    && let Ok(attr_inner) = std::str::from_utf8(&bytes[attr_body_start..cur - 1])
                    && is_test_only_cfg_attr(attr_inner)
                {
                    has_test_only_cfg = true;
                }
                cur = skip_ascii_ws(&bytes, cur);
            }

            if has_test_only_cfg {
                let item_end = find_annotated_rust_item_end(&bytes, cur);
                for b in &mut bytes[group_start..item_end] {
                    if *b != b'\n' {
                        *b = b' ';
                    }
                }
                i = item_end;
                continue;
            }
            i = cur.max(group_start + 2);
            continue;
        }
        i += 1;
    }

    String::from_utf8(bytes).unwrap_or_default()
}

/// Extracts the full balanced `{ ... }` body of the function matching `fn_signature_prefix` from
/// comment/string-stripped Rust code without raw fixed-byte slicing across UTF-8 boundaries.
pub(crate) fn extract_balanced_fn_body<'a>(
    stripped_code: &'a str,
    fn_signature_prefix: &str,
) -> Option<&'a str> {
    let start = stripped_code.find(fn_signature_prefix)?;
    let bytes = stripped_code.as_bytes();
    let mut pos = start + fn_signature_prefix.len();
    let mut paren = usize::from(fn_signature_prefix.ends_with('('));

    while pos < bytes.len() {
        match bytes[pos] {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'{' if paren == 0 => {
                let body_open = pos;
                let mut brace = 1usize;
                pos += 1;
                while pos < bytes.len() && brace > 0 {
                    if bytes[pos] == b'{' {
                        brace += 1;
                    } else if bytes[pos] == b'}' {
                        brace -= 1;
                    }
                    pos += 1;
                }
                return (brace == 0).then(|| &stripped_code[body_open..pos]);
            }
            b';' if paren == 0 => return None,
            _ => {}
        }
        pos += 1;
    }
    None
}

pub(crate) fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

/// UI callers must retain a guard rather than release a global curtain directly.
#[test]
fn ui_window_transitions_use_the_guarded_platform_entry() {
    let root = workspace_root();
    let mut violations = Vec::new();
    let mut scanned_shell = false;
    for member in parse_workspace_members(&root) {
        if !member.starts_with("crates/cbx-ui-") {
            continue;
        }
        let mut files = Vec::new();
        collect_rs_files(&root.join(&member).join("src"), &mut files);
        scanned_shell |= member == "crates/cbx-ui-shell" && !files.is_empty();
        for file in files {
            let source = fs::read_to_string(&file).expect("read UI source");
            let code = strip_rust_comments_and_strings(&source);
            if code.split(|ch: char| !is_ident_char(ch)).any(|word| {
                matches!(
                    word,
                    "begin_atomic_window_transition" | "finish_atomic_window_transition"
                )
            }) {
                violations.push(file);
            }
        }
    }
    assert!(scanned_shell, "shell sources missing");
    assert!(
        violations.is_empty(),
        "unguarded transition calls: {violations:?}"
    );
}
