//! Platform isolation, zero lateral sibling capability imports, unsafe quarantine, zero
//! `target_os` / `cfg(unix|windows)` in business crates, zero implicit
//! platform branching (`.is_wayland()` / `.is_x11()` / `OsKind::` match) in `cbx-app` and
//! `cbx-shell-fsm`, SAFETY comments, and three-OS packaging/sandbox verification gates.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::{fs, io};

use crate::{
    collect_rs_files, is_axioms_test_file, parse_workspace_members, strip_production_code,
    strip_rust_comments_and_strings, strip_rust_comments_for_scan, workspace_root,
};

/// Matches a `target_os` conditional once every whitespace character has been removed, so
/// tabs or line breaks inside the attribute can never hide the branch from the gate.
fn branches_on_target_os(compact: &str) -> bool {
    compact.contains("target_os=")
        || compact.contains("cfg(target_os")
        || compact.contains("cfg!(target_os")
}

/// Returns `true` when `code` contains an `unsafe` block, with or without a space before the
/// brace (`unsafe {` or `unsafe{`). Line prefix/suffix tests used to miss inline `unsafe{` and
/// any line that also mentioned `extern `.
fn has_unsafe_block(code: &str) -> bool {
    is_unsafe_keyword_followed_by(code, |next| next.starts_with('{'))
}

/// Returns `true` when `code` declares an `unsafe impl` block.
fn has_unsafe_impl(code: &str) -> bool {
    is_unsafe_keyword_followed_by(code, |next| next.starts_with("impl"))
}

/// Finds the `unsafe` keyword as a standalone word and applies `predicate` to the text that
/// follows it, so `unsafe fn` / `unsafe extern` modifiers are never mistaken for blocks and
/// identifiers such as `unsafe_flag` are never matched.
fn is_unsafe_keyword_followed_by(code: &str, predicate: impl Fn(&str) -> bool) -> bool {
    let mut rest = code;
    while let Some(pos) = rest.find("unsafe") {
        let starts_word = rest[..pos]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        let after = &rest[pos + "unsafe".len()..];
        let ends_word = after
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        if starts_word && ends_word && predicate(after.trim_start()) {
            return true;
        }
        rest = after;
    }
    false
}

const EIGHT_DOMAINS: &[&str] = &[
    "clipboard",
    "desktop",
    "display",
    "drag",
    "focus",
    "input",
    "system",
    "window",
];
const LINUX_GROUPS: &[(&str, &[&str])] = &[
    ("common", &["desktop", "display", "system"]),
    ("x11", &["clipboard", "drag", "focus", "input", "window"]),
    (
        "wayland",
        &["clipboard", "input_drag", "watch_supervisor", "window"],
    ),
];

fn linux_owner(module: &str) -> &str {
    if module == "watch_supervisor" {
        "clipboard"
    } else {
        module
    }
}

fn forbidden_reference(os: &str, from: &[&str], to: &[&str]) -> Option<&'static str> {
    let ([source, ..], [target, ..]) = (from, to) else {
        return None;
    };
    if os != "linux" {
        return (EIGHT_DOMAINS.contains(target) && source != target).then_some(
            if *source == "ffi" {
                "upward dependency"
            } else {
                "lateral sibling reference"
            },
        );
    }
    let is_group = |name: &str| LINUX_GROUPS.iter().any(|(group, _)| *group == name);
    if !is_group(target) {
        return None;
    }
    if *source == "ffi" {
        return Some("upward dependency");
    }
    if source != target && is_group(source) {
        return Some("cross-layer Linux reference");
    }
    let ([_, source_module, ..], [_, target_module, ..]) = (from, to) else {
        return None;
    };
    let domains = LINUX_GROUPS.iter().find(|(group, _)| group == source)?.1;
    (domains.contains(target_module) && linux_owner(source_module) != linux_owner(target_module))
        .then_some("lateral Linux sibling reference")
}

// Keep literals opaque so a string cannot introduce a module or a reference. A path
// attribute is the only place where the scanner opens a string token.
fn platform_tokens(mut code: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    while !code.is_empty() {
        code = code.trim_start();
        let Some(first) = code.chars().next() else {
            break;
        };
        let len = if code.starts_with("::") {
            2
        } else if let Some(raw) = code.strip_prefix('r').filter(|s| s.starts_with(['#', '"'])) {
            let hashes = raw.bytes().take_while(|b| *b == b'#').count();
            if let Some(body) = raw[hashes..].strip_prefix('"') {
                let close = format!("\"{}", "#".repeat(hashes));
                body.find(&close)
                    .map_or(code.len(), |pos| 2 + hashes + pos + close.len())
            } else if hashes == 1 {
                2 + raw[1..]
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count()
            } else {
                1
            }
        } else if first == '"' {
            let mut escaped = false;
            code[1..]
                .char_indices()
                .find_map(|(i, ch)| {
                    if escaped {
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == '"' {
                        return Some(i + 2);
                    }
                    None
                })
                .unwrap_or(code.len())
        } else if first == '\'' {
            // Rust character literals and lifetimes share the opening character.
            let mut rest = code[1..].chars();
            match rest.next() {
                Some('\\') => {
                    let mut escaped = true;
                    code[2..]
                        .char_indices()
                        .find_map(|(i, ch)| {
                            if escaped {
                                escaped = false;
                            } else if ch == '\'' {
                                return Some(i + 3);
                            }
                            None
                        })
                        .unwrap_or(1)
                }
                Some(ch) if rest.next() == Some('\'') => 2 + ch.len_utf8(),
                _ => 1,
            }
        } else if crate::is_ident_char(first) {
            code.bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count()
        } else {
            first.len_utf8()
        };
        let token = &code[..len];
        let token = token
            .strip_prefix("r#")
            .filter(|ident| {
                !ident.is_empty()
                    && ident
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
            .unwrap_or(token);
        tokens.push(token);
        code = &code[len..];
    }
    tokens
}

fn platform_path_literal(token: &str) -> Option<&str> {
    if let Some(raw) = token.strip_prefix('r') {
        let hashes = raw.bytes().take_while(|b| *b == b'#').count();
        return raw.get(hashes + 1..raw.len().checked_sub(hashes + 1)?);
    }
    token.strip_prefix('"')?.strip_suffix('"')
}

// Expand nested use groups while preserving the full path to each imported member.
fn platform_reference_paths<'a>(
    tokens: &mut &'a [&'a str],
    path: &mut Vec<&'a str>,
    visit: &mut impl FnMut(&[&str]),
) {
    let base = path.len();
    match *tokens {
        ["{", "}", rest @ ..] => {
            *tokens = rest;
            visit(path);
        }
        ["{", rest @ ..] => {
            *tokens = rest;
            loop {
                platform_reference_paths(tokens, path, visit);
                if let ["as", _, rest @ ..] = *tokens {
                    *tokens = rest;
                }
                match *tokens {
                    [",", rest @ ..] => *tokens = rest,
                    ["}", rest @ ..] => {
                        *tokens = rest;
                        break;
                    }
                    _ => break,
                }
            }
        }
        [first, rest @ ..]
            if first
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
        {
            path.push(first);
            *tokens = rest;
            if let ["::", rest @ ..] = *tokens {
                *tokens = rest;
                platform_reference_paths(tokens, path, visit);
            } else {
                visit(path);
            }
        }
        ["*", rest @ ..] => {
            *tokens = rest;
            visit(path);
        }
        // A turbofish ends the module path without terminating the expression.
        ["<", ..] => visit(path),
        _ => {}
    }
    path.truncate(base);
}

struct PlatformScan {
    os: &'static str,
    visited: BTreeMap<PathBuf, BTreeSet<String>>,
    active: BTreeSet<PathBuf>,
    modules: BTreeSet<String>,
    violations: Vec<String>,
}

impl PlatformScan {
    fn file(&mut self, file: &Path, module: &str, explicit_path: bool) -> io::Result<()> {
        let identity = file.canonicalize().map_err(|err| source_error(file, err))?;
        let modules = self.visited.entry(identity.clone()).or_default();
        if !modules.insert(module.to_owned()) {
            return Ok(());
        }
        if !self.active.insert(identity.clone()) {
            return Err(source_error(file, "cyclic module declaration"));
        }
        let code = fs::read_to_string(file).map_err(|err| source_error(file, err))?;
        let code = strip_rust_comments_for_scan(&code);
        let dir = file
            .parent()
            .ok_or_else(|| source_error(file, "missing source directory"))?;
        let layout_dir = if explicit_path || file.ends_with("lib.rs") || file.ends_with("mod.rs") {
            dir.to_path_buf()
        } else {
            file.with_extension("")
        };
        let tokens = platform_tokens(&code);
        let result = self.source(
            &mut tokens.as_slice(),
            file,
            module,
            dir,
            &layout_dir,
            false,
        );
        self.active.remove(&identity);
        result
    }

    fn source<'a>(
        &mut self,
        tokens: &mut &'a [&'a str],
        file: &Path,
        module: &str,
        path_dir: &Path,
        layout_dir: &Path,
        inline: bool,
    ) -> io::Result<()> {
        self.modules.insert(module.to_owned());
        let from: Vec<_> = module.split("::").filter(|s| !s.is_empty()).collect();
        let self_crate = format!("cbx_platform_{}", self.os);
        let mut depth = 0usize;
        let mut explicit = None;
        while let [token, rest @ ..] = *tokens {
            *tokens = rest;
            match (*token, rest) {
                ("#", ["[", "path", "=", literal, "]", after @ ..]) => {
                    explicit = Some(
                        platform_path_literal(literal)
                            .ok_or_else(|| source_error(file, "invalid module path literal"))?,
                    );
                    *tokens = after;
                }
                ("mod", [name, "{", after @ ..]) => {
                    *tokens = after;
                    let child = [module, name]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("::");
                    let child_dir = explicit
                        .take()
                        .map_or_else(|| layout_dir.join(name), |path| path_dir.join(path));
                    self.source(tokens, file, &child, &child_dir, &child_dir, true)?;
                }
                ("mod", [name, ";", after @ ..]) => {
                    *tokens = after;
                    let child = [module, name]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("::");
                    if let Some(path) = explicit.take() {
                        self.file(&path_dir.join(path), &child, true)?;
                    } else {
                        let single = layout_dir.join(format!("{name}.rs"));
                        let directory = layout_dir.join(name).join("mod.rs");
                        if single.is_file() || directory.is_file() {
                            self.file(
                                if single.is_file() {
                                    &single
                                } else {
                                    &directory
                                },
                                &child,
                                false,
                            )?;
                        }
                    }
                }
                ("{", _) => depth += 1,
                ("}", _) if depth == 0 && inline => break,
                ("}", _) => depth = depth.saturating_sub(1),
                (root, ["::", tail @ ..])
                    if matches!(root, "crate" | "super") || root == self_crate =>
                {
                    *tokens = tail;
                    platform_reference_paths(tokens, &mut vec![root], &mut |path| {
                        let to = if root == "super" {
                            let up = path.iter().take_while(|s| **s == "super").count();
                            let Some(ancestors) = from.len().checked_sub(up) else {
                                return;
                            };
                            [&from[..ancestors], &path[up..]].concat()
                        } else {
                            path[1..].to_vec()
                        };
                        if let Some(reason) = forbidden_reference(self.os, &from, &to) {
                            self.violations.push(format!(
                                "{file:?}: {reason} forbidden: `{module}` references `{}`",
                                to.join("::")
                            ));
                        }
                    });
                }
                (";", _) => explicit = None,
                _ => {}
            }
        }
        Ok(())
    }
}

fn source_error(file: &Path, err: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("{file:?}: {err}"))
}

fn platform_isolation_scan(src: &Path, os: &'static str) -> io::Result<PlatformScan> {
    let mut scan = PlatformScan {
        os,
        visited: BTreeMap::new(),
        active: BTreeSet::new(),
        modules: BTreeSet::new(),
        violations: Vec::new(),
    };
    scan.file(&src.join("lib.rs"), "", false)?;
    // Retain the directory scan for source files that have no module declaration.
    // Declared modules use their logical owner even when their filename differs.
    for domain in platform_domains(os) {
        let dir = src.join(domain.replace("::", "/"));
        let mut files = Vec::new();
        collect_rs_files(&dir, &mut files);
        let flat = dir.with_extension("rs");
        if flat.is_file() {
            files.push(flat);
        }
        for file in files {
            let identity = file
                .canonicalize()
                .map_err(|err| source_error(&file, err))?;
            if scan.visited.contains_key(&identity) {
                continue;
            }
            let module = file
                .strip_prefix(src)
                .map_err(|err| source_error(&file, err))?;
            let module = if module.ends_with("mod.rs") {
                module
                    .parent()
                    .ok_or_else(|| source_error(&file, "missing module directory"))?
                    .to_path_buf()
            } else {
                module.with_extension("")
            };
            let module = module
                .iter()
                .map(|part| {
                    part.to_str()
                        .ok_or_else(|| source_error(&file, "non-UTF-8 module name"))
                })
                .collect::<io::Result<Vec<_>>>()?
                .join("::");
            scan.file(&file, &module, false)?;
        }
    }
    Ok(scan)
}

fn platform_domains(os: &str) -> impl Iterator<Item = String> {
    let domains: Vec<_> = if os == "linux" {
        LINUX_GROUPS
            .iter()
            .flat_map(|(group, members)| members.iter().map(move |name| format!("{group}::{name}")))
            .collect()
    } else {
        EIGHT_DOMAINS
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    };
    domains.into_iter().chain(["ffi".to_owned()])
}

#[test]
fn platform_fault_domain_modules_have_zero_lateral_sibling_references() -> io::Result<()> {
    let root = workspace_root();
    for os in ["win", "macos", "linux"] {
        let src = root.join(format!("crates/platform/cbx-platform-{os}/src"));
        let scan = platform_isolation_scan(&src, os)?;
        for domain in platform_domains(os) {
            assert!(
                scan.modules.contains(&domain),
                "{src:?}: expected module `{domain}` missing"
            );
        }
        assert!(scan.violations.is_empty(), "{}", scan.violations.join("\n"));
    }
    Ok(())
}

struct PlatformFixture(PathBuf);

impl PlatformFixture {
    fn new(os: &str, files: &[(&str, &str)]) -> io::Result<Self> {
        let root = std::env::temp_dir().join(format!(
            "cbx-platform-isolation-{os}-{}",
            std::process::id()
        ));
        fs::create_dir(&root)?;
        let fixture = Self(root);
        for (file, contents) in files {
            fixture.write(file, contents)?;
        }
        Ok(fixture)
    }

    fn write(&self, file: &str, contents: &str) -> io::Result<()> {
        let file = self.0.join(file);
        let parent = file
            .parent()
            .ok_or_else(|| source_error(&file, "missing fixture parent"))?;
        fs::create_dir_all(parent)?;
        fs::write(file, contents)
    }

    fn check(&self, os: &'static str, expected: Option<(&str, &str)>) -> io::Result<()> {
        let results = platform_isolation_scan(&self.0, os)?;
        if let Some((file, target)) = expected {
            assert_eq!(results.violations.len(), 1, "{:?}", results.violations);
            let diagnostic = &results.violations[0];
            let filename = Path::new(file)
                .file_name()
                .ok_or_else(|| source_error(Path::new(file), "missing fixture file name"))?
                .to_string_lossy();
            assert!(diagnostic.contains(filename.as_ref()), "{diagnostic}");
            assert!(
                diagnostic.contains(&format!("references `{target}`")),
                "{diagnostic}"
            );
        } else {
            assert!(results.violations.is_empty(), "{:?}", results.violations);
        }
        Ok(())
    }
}

impl Drop for PlatformFixture {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.0) {
            eprintln!("cannot remove platform fixture {:?}: {err}", self.0);
        }
    }
}

#[test]
fn windows_isolation_checks_flat_children_and_nested_directory_modules() -> io::Result<()> {
    let fixture = PlatformFixture::new(
        "win",
        &[
            ("lib.rs", "mod clipboard; mod focus; mod ffi;"),
            ("clipboard.rs", ""),
            (
                "focus.rs",
                r##"// #[path = "missing.rs"] mod fake;
            const EXAMPLE: &str = r#"#[path = "missing.rs"] mod fake; use crate::clipboard;"#;
            #[path =
                "focus_foreground_watch.rs"
            ]
            mod foreground_watch;
            mod hooks;"##,
            ),
            (
                "focus_foreground_watch.rs",
                "use crate::ffi::read; use super::hooks;",
            ),
            ("focus/hooks/mod.rs", "use crate::focus::foreground_watch;"),
            ("focus/hooks/unlisted.rs", ""),
            ("ffi/mod.rs", "mod native; pub(crate) fn read() {}"),
            ("ffi/native.rs", ""),
        ],
    )?;
    fixture.check("win", None)?;

    for (file, forbidden, target) in [
        (
            "focus_foreground_watch.rs",
            "use super::super::clipboard;",
            "clipboard",
        ),
        (
            "focus/hooks/mod.rs",
            "use crate::{ffi, clipboard};",
            "clipboard",
        ),
        (
            "focus/hooks/mod.rs",
            "fn r() { crate::clipboard::read::<u8>(); }",
            "clipboard::read",
        ),
        (
            "focus/hooks/unlisted.rs",
            "use crate::clipboard;",
            "clipboard",
        ),
        (
            "ffi/native.rs",
            "use super::super::{r#clipboard};",
            "clipboard",
        ),
    ] {
        let original = fs::read_to_string(fixture.0.join(file))?;
        fixture.write(file, forbidden)?;
        fixture.check("win", Some((file, target)))?;
        fixture.write(file, &original)?;
    }
    Ok(())
}

#[test]
fn macos_isolation_checks_transitive_flat_children_and_self_crate_paths() -> io::Result<()> {
    let fixture = PlatformFixture::new(
        "macos",
        &[
            (
                "lib.rs",
                "extern crate self as cbx_platform_macos; mod focus; mod input; mod ffi;",
            ),
            ("focus.rs", ""),
            (
                "input.rs",
                r##"#[path = r#"input_key_watch.rs"#] mod keys;"##,
            ),
            (
                "input_key_watch.rs",
                r#"#[path = "input_key_watch_leaf.rs"] mod leaf;"#,
            ),
            (
                "input_key_watch_leaf.rs",
                "use super::super::keys; use crate::ffi::native;",
            ),
            ("ffi/mod.rs", "pub(crate) mod native;"),
            ("ffi/native.rs", ""),
        ],
    )?;
    fixture.check("macos", None)?;
    fixture.write(
        "input_key_watch_leaf.rs",
        "use cbx_platform_macos :: {focus};",
    )?;
    fixture.check("macos", Some(("input_key_watch_leaf.rs", "focus")))?;
    Ok(())
}

#[test]
fn linux_isolation_checks_wayland_clipboard_helper_and_grouped_paths() -> io::Result<()> {
    let fixture = PlatformFixture::new(
        "linux",
        &[
            ("lib.rs", "mod wayland; mod x11; mod ffi;"),
            (
                "wayland/mod.rs",
                "mod clipboard; mod watch_supervisor; mod window;",
            ),
            ("wayland/clipboard.rs", "use super::watch_supervisor;"),
            (
                "wayland/watch_supervisor.rs",
                "use crate::{wayland::clipboard, ffi::x11};",
            ),
            ("wayland/window.rs", ""),
            ("x11/mod.rs", "mod clipboard;"),
            ("x11/clipboard.rs", ""),
            ("ffi/mod.rs", "pub(crate) mod x11; mod x11_clipboard;"),
            ("ffi/x11.rs", ""),
            ("ffi/x11_clipboard.rs", "use super::x11;"),
        ],
    )?;
    fixture.check("linux", None)?;

    for (file, forbidden, target) in [
        (
            "wayland/watch_supervisor.rs",
            "use crate::{wayland::{clipboard, window}};",
            "wayland::window",
        ),
        (
            "wayland/watch_supervisor.rs",
            "use super::super::{x11::{clipboard}};",
            "x11::clipboard",
        ),
        (
            "wayland/mod.rs",
            "mod clipboard; mod watch_supervisor; mod window; use super::x11;",
            "x11",
        ),
        (
            "wayland/window.rs",
            "use super::watch_supervisor;",
            "wayland::watch_supervisor",
        ),
        (
            "ffi/x11_clipboard.rs",
            "mod inner { use super::super::super::{x11}; }",
            "x11",
        ),
        (
            "ffi/x11_clipboard.rs",
            "use cbx_platform_linux::{wayland::window};",
            "wayland::window",
        ),
    ] {
        let original = fs::read_to_string(fixture.0.join(file))?;
        fixture.write(file, forbidden)?;
        fixture.check("linux", Some((file, target)))?;
        fixture.write(file, &original)?;
    }
    Ok(())
}

fn forbids_unsafe_at_crate_root(source: &str) -> bool {
    let code = strip_rust_comments_and_strings(source);
    let tokens = platform_tokens(&code);
    let mut rest = tokens.as_slice();
    while let ["#", "!", "[", body @ ..] = rest {
        if body.starts_with(&["forbid", "(", "unsafe_code", ")", "]"]) {
            return true;
        }
        let Some(end) = body.iter().position(|token| *token == "]") else {
            return false;
        };
        rest = &body[end + 1..];
    }
    false
}

#[test]
fn only_a_crate_attribute_can_satisfy_the_unsafe_gate() {
    assert!(forbids_unsafe_at_crate_root(
        "//! Doc\n#![deny(warnings)]\n#![forbid( unsafe_code )]"
    ));
    for fake in [
        "// #![forbid(unsafe_code)]",
        "/* #![forbid(unsafe_code)] */",
        r##"#![doc = "#![forbid(unsafe_code)]"]"##,
        "mod inner { #![forbid(unsafe_code)] }",
        "#![cfg_attr(test, forbid(unsafe_code))]",
    ] {
        assert!(!forbids_unsafe_at_crate_root(fake), "{fake}");
    }
}

#[test]
fn unsafe_code_strictly_quarantined_to_three_os_platform_crates() {
    let root = workspace_root();
    let members = parse_workspace_members(&root);

    for member in members {
        let is_os_impl = matches!(
            member.as_str(),
            "crates/platform/cbx-platform-win"
                | "crates/platform/cbx-platform-macos"
                | "crates/platform/cbx-platform-linux"
        );
        if is_os_impl {
            continue;
        }
        let crate_dir = root.join(&member);
        for entry_rel in ["src/lib.rs", "src/main.rs"] {
            let entry = crate_dir.join(entry_rel);
            if entry.exists() {
                let content = fs::read_to_string(&entry).unwrap_or_default();
                assert!(
                    forbids_unsafe_at_crate_root(&content),
                    "safe crate `{member}` must declare `#![forbid(unsafe_code)]` in {:?}",
                    entry
                );
            }
        }
    }
}

fn is_allowed_windows_subsystem_attr(raw_line: &str) -> bool {
    let without_comment = raw_line.split("//").next().unwrap_or("");
    let compact: String = without_comment
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    compact.starts_with("#![cfg_attr(")
        && compact.contains("target_os=\"windows\"")
        && compact.ends_with(",windows_subsystem=\"windows\")]")
}

#[test]
fn non_platform_crates_contain_zero_target_os_conditionals() {
    let root = workspace_root();
    let members = parse_workspace_members(&root);
    let mut files = Vec::new();
    for member in &members {
        if member.starts_with("crates/platform/") {
            continue;
        }
        collect_rs_files(&root.join(member).join("src"), &mut files);
    }

    for file in files {
        let is_app_bin_entry = file.ends_with(Path::new("cbx-app").join("src").join("main.rs"));
        let raw = fs::read_to_string(&file).unwrap_or_default();
        let stripped = strip_rust_comments_and_strings(&raw);
        let mut whole_file = String::new();
        for (idx, (raw_line, code_line)) in raw.lines().zip(stripped.lines()).enumerate() {
            let compact: String = code_line.chars().filter(|c| !c.is_whitespace()).collect();
            if is_app_bin_entry && is_allowed_windows_subsystem_attr(raw_line) {
                continue;
            }
            assert!(
                !branches_on_target_os(&compact),
                "non-platform crate file {:?}:{} must not branch on `target_os`",
                file,
                idx + 1
            );
            whole_file.push_str(&compact);
        }
        // Backstop for an attribute split across lines in a way no single line reveals.
        assert!(
            !branches_on_target_os(&whole_file),
            "non-platform crate file {:?} must not branch on `target_os`",
            file
        );
    }
}

#[test]
fn business_and_ui_crates_forbid_os_family_cfg_and_implicit_platform_branching() {
    let root = workspace_root();

    // 1. Pure business, state-machine, and UI crates must contain zero `#[cfg(unix)]` or
    //    `#[cfg(windows)]` conditionals inside `src/`.
    for crate_dir in [
        "crates/cbx-domain",
        "crates/cbx-content",
        "crates/cbx-engine",
        "crates/cbx-sync",
        "crates/cbx-shell-fsm",
        "crates/cbx-ui-primitives",
        "crates/cbx-ui-core",
        "crates/cbx-ui-vault",
        "crates/cbx-ui-history",
        "crates/cbx-ui-settings",
        "crates/cbx-ui-shell",
        "crates/cbx-host",
        "crates/cbx-app",
    ] {
        let mut files = Vec::new();
        collect_rs_files(&root.join(crate_dir).join("src"), &mut files);
        for file in files {
            let code =
                strip_rust_comments_and_strings(&fs::read_to_string(&file).unwrap_or_default());
            for (idx, line) in code.lines().enumerate() {
                let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
                let has_os_family_cfg = compact.contains("cfg(unix)")
                    || compact.contains("cfg(windows)")
                    || compact.contains("cfg!(unix)")
                    || compact.contains("cfg!(windows)")
                    || compact.contains("cfg(not(unix))")
                    || compact.contains("cfg(not(windows))");
                assert!(
                    !has_os_family_cfg,
                    "pure business/UI source {:?}:{} must not branch on `cfg(unix|windows)`",
                    file,
                    idx + 1
                );
            }
        }
    }

    // 2. `cbx-app` and `cbx-shell-fsm` production code must stay 100% capability-driven with
    //    zero direct `.is_wayland()`, `.is_x11()`, or `OsKind::` branching.
    for crate_dir in [
        "crates/cbx-host",
        "crates/cbx-app",
        "crates/cbx-shell-fsm",
        "crates/cbx-ui-core",
        "crates/cbx-ui-vault",
        "crates/cbx-ui-history",
        "crates/cbx-ui-settings",
        "crates/cbx-ui-shell",
    ] {
        let mut files = Vec::new();
        collect_rs_files(&root.join(crate_dir).join("src"), &mut files);
        for file in files {
            let rel = file
                .strip_prefix(&root)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            if rel.contains("headless_")
                || rel.ends_with("_tests.rs")
                || rel.ends_with("tests.rs")
                || rel.ends_with("test_hooks.rs")
                || rel.contains("/tests/")
            {
                continue;
            }
            let prod_code = strip_production_code(&fs::read_to_string(&file).unwrap_or_default());
            for (idx, line) in prod_code.lines().enumerate() {
                assert!(
                    !line.contains(".is_wayland()") && !line.contains(".is_x11()"),
                    "implicit session branching forbidden in production code {rel}:{}; expose a semantic capability on `PlatformCapabilities` instead",
                    idx + 1
                );
                assert!(
                    !line.contains("OsKind::Windows")
                        && !line.contains("OsKind::MacOs")
                        && !line.contains("OsKind::Linux"),
                    "implicit `OsKind::*` branching forbidden in production code {rel}:{}; sink OS-specific logic into `cbx-platform-*`",
                    idx + 1
                );
            }
        }
    }
}

#[test]
fn platform_crates_enforce_safety_comments_xinitthreads_zero_dbus_send_and_clean_comments() {
    let root = workspace_root();
    let mut os_files = Vec::new();
    for dir in [
        "crates/platform/cbx-platform-win",
        "crates/platform/cbx-platform-macos",
        "crates/platform/cbx-platform-linux",
    ] {
        collect_rs_files(&root.join(dir), &mut os_files);
    }

    let forbidden_dbus_cli = concat!("dbus-", "send");

    for file in &os_files {
        let content = fs::read_to_string(file).unwrap_or_default();
        if content.contains("XOpenDisplay") {
            assert!(
                content.contains("XInitThreads"),
                "X11 source file {:?} calls XOpenDisplay without ensuring XInitThreads",
                file
            );
        }
        assert!(
            !content.contains(forbidden_dbus_cli),
            "external `dbus-send` subprocess invocation is forbidden in {:?}; use pure-Rust `zbus` instead",
            file
        );

        let lines: Vec<&str> = content.lines().collect();
        let stripped = strip_rust_comments_and_strings(&content);
        for (idx, code_raw) in stripped.lines().enumerate() {
            let code = code_raw.trim();
            if code.is_empty()
                || code.starts_with("#![allow(unsafe_code)]")
                || code.starts_with("unsafe extern")
            {
                continue;
            }
            let is_unsafe_block_or_impl =
                has_unsafe_block(code) || has_unsafe_impl(code) || code == "unsafe";

            if is_unsafe_block_or_impl {
                let start = idx.saturating_sub(8);
                let has_safety_doc = lines[start..=idx]
                    .iter()
                    .any(|prev| prev.contains("// SAFETY:"));
                assert!(
                    has_safety_doc,
                    "missing `// SAFETY:` justification before unsafe block/impl at {:?}:{}",
                    file,
                    idx + 1
                );
            }
        }
    }

    let mut all_files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut all_files);
    let banned_markers = [
        concat!("Wave", " 0"),
        concat!("Wave", " 1"),
        concat!("Wave", " 2"),
        concat!("Phase", " 1"),
        concat!("Phase", " 2"),
        concat!("v2-", "next"),
        concat!("Plan", " A"),
        concat!("289:", "183"),
        concat!("Figma", " Page"),
        concat!("remember_", "main_window"),
        concat!("reset_", "main_window"),
        concat!("configure_", "pin_sticker_window"),
        concat!("register_", "hover_preview_window"),
        concat!("reset_", "hover_preview_window"),
        concat!("register_", "tray_popup_window"),
        concat!("reset_", "tray_popup_window"),
        concat!("PassiveOverlay", "Lease"),
        concat!(
            "should_release_passive_overlay_key_",
            "on_external_activity"
        ),
    ];
    for file in all_files {
        if is_axioms_test_file(&file) {
            continue;
        }
        let content = fs::read_to_string(&file).unwrap_or_default();
        for marker in banned_markers {
            assert!(
                !content.contains(marker),
                "internal planning codename `{marker}` must not appear in {:?}",
                file
            );
        }
    }
}

#[test]
fn linux_session_sandbox_provides_wl_seat_and_isolates_wayland_client_env() {
    let root = workspace_root();
    let installer = "tools/linux-sandbox/install-session-deps.sh";
    for workflow in ["ci", "platform-probe", "release"] {
        let path = root.join(format!(".github/workflows/{workflow}.yml"));
        let content = fs::read_to_string(path).unwrap_or_default();
        let setup = content.find(&format!("sudo bash {installer}"));
        let probe = content.find("tools/linux-sandbox/verify-linux-sessions.sh");
        assert!(
            matches!((setup, probe), (Some(before), Some(after)) if before < after),
            "{workflow} must install the shared Linux session dependencies before verification"
        );
    }
    let packages = fs::read_to_string(root.join(installer)).unwrap_or_default();
    let install_args = packages
        .split_once("apt-get install -y --no-install-recommends")
        .map(|(_, args)| args.replace("\\\n", " "))
        .unwrap_or_default();
    let install_line = install_args.lines().next().unwrap_or_default();
    for package in [
        "xvfb",
        "xauth",
        "x11-utils",
        "dbus-x11",
        "weston",
        "python3",
        "xdotool",
        "libglib2.0-bin",
        "libxkbcommon-x11-0",
        "libxkbcommon0",
        "libxcb1",
        "libwayland-client0",
        "libxtst6",
        "libfontconfig1",
        "libfreetype6",
        "x11-xkb-utils",
        "mesa-vulkan-drivers",
        "libgl1-mesa-dri",
        "libx11-6",
        "libx11-xcb1",
    ] {
        assert!(
            install_line.split_whitespace().any(|word| word == package),
            "missing Linux session dependency: {package}"
        );
    }
    let image = fs::read_to_string(root.join("tools/linux-sandbox/Dockerfile")).unwrap_or_default();
    assert!(image.contains("RUN bash /tmp/install-session-deps.sh"));
    let script_path = root.join("tools/linux-sandbox/verify-linux-sessions.sh");
    let script = fs::read_to_string(&script_path).unwrap_or_default();
    assert!(
        script.contains("verify-tray.py")
            && root.join("tools/linux-sandbox/verify-tray.py").is_file()
    );
    assert!(
        !script.is_empty(),
        "Linux dual-session verification script must exist at {:?}",
        script_path
    );
    assert!(
        !script.contains("--backend=headless-backend.so"),
        "Weston `headless-backend.so` omits `wl_seat` and breaks GPUI Wayland initialization"
    );
    assert!(
        script.contains("--backend=x11-backend.so") && script.contains("--use-pixman"),
        "Wayland smoke sandbox must host Weston via `x11-backend.so --use-pixman` so `wl_seat` is exposed without GPU hardware"
    );
    assert!(
        script.contains("env -u DISPLAY") && script.contains("WAYLAND_DISPLAY=cbx-wl-0"),
        "Wayland smoke sandbox must strip `DISPLAY` from the ClipboardX process so GPUI connects strictly over Wayland"
    );
    assert!(
        !script.contains("clipboardx-daemon") && !script.contains("CLIPBOARDX_SINGLE_PROCESS"),
        "Linux session sandbox must exercise the single `clipboardx` binary only"
    );
}

#[test]
fn windows_msvc_cargo_config_enforces_static_crt_and_pe_import_gate() {
    let root = workspace_root();
    let cfg_path = root.join(".cargo/config.toml");
    let raw = fs::read_to_string(&cfg_path).unwrap_or_default();
    assert!(
        !raw.is_empty(),
        "Windows static-CRT Cargo configuration must exist at {:?}",
        cfg_path
    );
    assert!(
        raw.contains("[target.x86_64-pc-windows-msvc]")
            && raw.contains("[target.aarch64-pc-windows-msvc]")
            && raw.contains("+crt-static"),
        ".cargo/config.toml must enable `+crt-static` for Windows MSVC targets so portable binaries never require external VCRUNTIME140_1.dll"
    );

    let pe_gate = root.join("tools/windows-build/verify-pe-imports.py");
    assert!(
        pe_gate.is_file(),
        "Windows PE import-table gate script missing at {:?}",
        pe_gate
    );
    let ci_yml = fs::read_to_string(root.join(".github/workflows/ci.yml")).unwrap_or_default();
    let release_yml =
        fs::read_to_string(root.join(".github/workflows/release.yml")).unwrap_or_default();
    assert!(
        ci_yml.contains("tools/windows-build/verify-pe-imports.py")
            && release_yml.contains("tools/windows-build/verify-pe-imports.py"),
        "both CI and Release workflows must run `tools/windows-build/verify-pe-imports.py` against Windows executables"
    );
}

#[test]
fn linux_appimage_release_workflow_packages_valid_png_diricon() {
    let root = workspace_root();
    let ci_yml = fs::read_to_string(root.join(".github/workflows/ci.yml")).unwrap_or_default();
    let probe_yml =
        fs::read_to_string(root.join(".github/workflows/platform-probe.yml")).unwrap_or_default();
    let release_yml =
        fs::read_to_string(root.join(".github/workflows/release.yml")).unwrap_or_default();
    let dockerfile =
        fs::read_to_string(root.join("tools/linux-build/Dockerfile.glibc235")).unwrap_or_default();
    assert!(
        release_yml.contains("AppDir/.DirIcon")
            && release_yml.contains("AppDir/clipboardx.png")
            && release_yml.contains("b'\\x89PNG\\r\\n\\x1a\\n'"),
        ".github/workflows/release.yml must package and verify a PNG AppDir/.DirIcon for AppImageHub compliance"
    );
    assert!(
        release_yml.contains("prerelease: ${{ contains(github.ref_name, '-') }}")
            && release_yml.contains("make_latest: ${{ contains(github.ref_name, '-')"),
        ".github/workflows/release.yml must mark hyphenated tags as prerelease without overriding Latest"
    );
    assert!(
        dockerfile.contains("FROM ubuntu:22.04")
            && root
                .join("tools/linux-build/build-in-container.sh")
                .is_file()
            && root
                .join("tools/linux-build/verify-glibc-ceiling.py")
                .is_file()
            && ci_yml.contains("tools/linux-build/build-in-container.sh ci")
            && ci_yml.contains("tools/linux-build/verify-glibc-ceiling.py --max 2.35")
            && probe_yml.contains("tools/linux-build/build-in-container.sh ci")
            && probe_yml.contains("tools/linux-build/verify-glibc-ceiling.py --max 2.35")
            && probe_yml.contains("./target/linux-compat/ci/clipboardx")
            && release_yml.contains("tools/linux-build/build-in-container.sh release")
            && release_yml.contains("tools/linux-build/verify-glibc-ceiling.py --max 2.35")
            && release_yml.contains("CBX_APPIMAGE_LD_GUARD=1")
            && release_yml.contains("CBX_HOST_LD_LIBRARY_PATH")
            && release_yml.contains("CBX_HOST_LD_LIBRARY_PATH_SET")
            && release_yml.contains("CBX_APPIMAGE_LIB_DIR")
            && release_yml
                .contains("sudo bash tools/linux-sandbox/install-session-deps.sh binutils file"),
        "Linux CI, Platform Probe, and Release workflows must build in ubuntu:22.04, enforce GLIBC <= 2.35, preserve pre-AppImage host LD_LIBRARY_PATH, and install host smoke runtime libs"
    );
    assert!(
        release_yml.contains("NSAutoFillRequiresTextContentTypeForOneTimeCodeOnMac"),
        "macOS Info.plist must disable speculative AutoFill helper spawning for search inputs"
    );
}

#[test]
fn counterexample_platform_gate_scanners_see_whitespace_split_cfg_and_inline_unsafe_blocks() {
    fn compact(raw: &str) -> String {
        raw.chars().filter(|c| !c.is_whitespace()).collect()
    }
    // A `target_os` branch hidden behind tabs or line breaks inside the attribute is matched
    // once whitespace is removed, exactly as the gate now does for every non-platform file.
    assert!(branches_on_target_os(&compact(
        "#[cfg(target_os\t=\t\"windows\")]"
    )));
    assert!(branches_on_target_os(&compact(
        "#[cfg(any(\n    unix,\n    target_os = \"macos\"\n))]"
    )));
    assert!(!branches_on_target_os(&compact("#[cfg(test)]")));

    // Inline `unsafe{` without a space and a block sharing a line with an `extern` type are
    // both unsafe blocks; `unsafe fn` / `unsafe extern` modifiers and identifiers are not.
    assert!(has_unsafe_block("let x = unsafe{raw()};"));
    assert!(has_unsafe_block(
        "let p: extern \"C\" fn() = unsafe { get() };"
    ));
    assert!(has_unsafe_block(
        "let v = Transferred(if f { Some(unsafe { *p }) } else { None });"
    ));
    assert!(!has_unsafe_block("unsafe fn f() {}"));
    assert!(!has_unsafe_block("pub unsafe extern \"C\" fn f() {}"));
    assert!(!has_unsafe_block("let x = unsafe_flag + 1;"));
    // String literals never reach the scanner: the gate strips them first.
    assert!(!has_unsafe_block(&strip_rust_comments_and_strings(
        "let s = \"unsafe {\";"
    )));
    assert!(has_unsafe_impl("unsafe impl Send for X {}"));
    assert!(has_unsafe_impl("unsafe impl<T> Trait for T<T> {}"));
    assert!(!has_unsafe_impl("impl X { unsafe fn f() {} }"));
}

/// OS APIs that evict live pages to the page file, swap, or compressor instead of freeing them.
/// Memory reclamation may only return already-freed allocator pages (`malloc_trim`,
/// `malloc_zone_pressure_relief`); live pages must stay resident.
const FORCED_EVICTION_APIS: &[&str] = &[
    concat!("Empty", "WorkingSet"),
    concat!("SetProcessWorkingSet", "Size"),
    concat!("MADV_", "PAGEOUT"),
    concat!("MADV_", "DONTNEED"),
    concat!("MADV_", "COLD"),
];

/// Returns the forced-eviction APIs referenced by already stripped production code.
fn forced_eviction_api_hits(stripped_prod: &str) -> Vec<&'static str> {
    FORCED_EVICTION_APIS
        .iter()
        .copied()
        .filter(|api| stripped_prod.contains(api))
        .collect()
}

#[test]
fn memory_release_never_forces_live_pages_to_disk() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut files);
    let mut violations = Vec::new();
    for file in files {
        let rel = file.to_string_lossy().replace('\\', "/");
        if is_axioms_test_file(&file) || rel.contains("/tests/") || rel.ends_with("tests.rs") {
            continue;
        }
        let raw = fs::read_to_string(&file).unwrap_or_default();
        let hits = forced_eviction_api_hits(&strip_production_code(&raw));
        if !hits.is_empty() {
            violations.push(format!("{rel}: {hits:?}"));
        }
    }
    assert!(
        violations.is_empty(),
        "forced working-set eviction pushes live pages to disk; only release freed allocator pages:\n{}",
        violations.join("\n")
    );
}

#[test]
fn counterexample_forced_eviction_detector_flags_api_calls_and_ignores_comments() {
    let call = format!(
        "unsafe {{ let _ = K32{}(proc.0); }}",
        concat!("Empty", "WorkingSet")
    );
    assert_eq!(
        forced_eviction_api_hits(&strip_production_code(&call)),
        vec![concat!("Empty", "WorkingSet")]
    );
    let madvise = format!("madvise(addr, len, LINUX_{});", concat!("MADV_", "PAGEOUT"));
    assert_eq!(
        forced_eviction_api_hits(&strip_production_code(&madvise)),
        vec![concat!("MADV_", "PAGEOUT")]
    );
    let comment_only = format!(
        "// historical note: {}\nfn f() {{}}",
        concat!("MADV_", "DONTNEED")
    );
    assert!(forced_eviction_api_hits(&strip_production_code(&comment_only)).is_empty());
    let test_only = format!(
        "#[cfg(test)]\nmod tests {{ fn f() {{ let _ = {}; }} }}",
        concat!("MADV_", "COLD")
    );
    assert!(forced_eviction_api_hits(&strip_production_code(&test_only)).is_empty());
    assert!(forced_eviction_api_hits(&strip_production_code("malloc_trim(0);")).is_empty());
}

fn parse_semver_triple(raw: &str) -> Option<(u64, u64, u64)> {
    let mut parts = raw.trim().trim_start_matches('v').splitn(3, '.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.split(['-', '+']).next()?.parse().ok()?;
    Some((major, minor, patch))
}

fn workspace_package_version(root: &Path) -> Option<(u64, u64, u64)> {
    let cargo = fs::read_to_string(root.join("Cargo.toml")).ok()?;
    let section = cargo.split("[workspace.package]").nth(1)?;
    let line = section
        .lines()
        .find(|l| l.trim_start().starts_with("version"))?;
    parse_semver_triple(line.split('"').nth(1)?)
}

/// Returns the version of the first released CHANGELOG section mentioning `marker`.
fn first_changelog_version_mentioning(changelog: &str, marker: &str) -> Option<(u64, u64, u64)> {
    let mut current = None;
    let mut found = None;
    for line in changelog.lines() {
        if let Some(rest) = line.strip_prefix("## [") {
            current = rest.split(']').next().and_then(parse_semver_triple);
        } else if line.contains(marker)
            && let Some(version) = current
        {
            found = Some(found.map_or(version, |f: (u64, u64, u64)| f.min(version)));
        }
    }
    found
}

/// The Linux tarball carries a `clipboardx-daemon` copy for exactly one release so v0.8.24
/// tarball installs can update; the release after that must drop it.
#[test]
fn tarball_daemon_compat_copy_ships_in_one_release_only() {
    const LAST_DUAL_BINARY_VERSION: (u64, u64, u64) = (0, 8, 24);
    const CHANGELOG_MARKER: &str = "`clipboardx-daemon` 过渡副本";
    let root = workspace_root();
    let release =
        fs::read_to_string(root.join(".github/workflows/release.yml")).unwrap_or_default();
    let ships_copy = release.contains("target/release/clipboardx-daemon");
    if !ships_copy {
        return;
    }
    let Some(version) = workspace_package_version(&root) else {
        panic!("workspace package version must parse as MAJOR.MINOR.PATCH");
    };
    if version <= LAST_DUAL_BINARY_VERSION {
        return;
    }
    let changelog = fs::read_to_string(root.join("CHANGELOG.md")).unwrap_or_default();
    match first_changelog_version_mentioning(&changelog, CHANGELOG_MARKER) {
        None => panic!(
            "the release shipping the tarball `clipboardx-daemon` copy must say so in its CHANGELOG section (mention {CHANGELOG_MARKER})"
        ),
        Some(transition) => assert!(
            version <= transition,
            "v{}.{}.{} already shipped the tarball `clipboardx-daemon` transition copy; remove it from release.yml",
            transition.0,
            transition.1,
            transition.2
        ),
    }
}

#[test]
fn changelog_transition_lookup_and_version_parsing() {
    assert_eq!(parse_semver_triple("0.8.24"), Some((0, 8, 24)));
    assert_eq!(parse_semver_triple("v0.9.0-rc.1"), Some((0, 9, 0)));
    assert_eq!(parse_semver_triple("0.9"), None);
    let log = "## [v0.9.1] - x\n- copy gone\n## [v0.9.0] - x\n- ships `clipboardx-daemon` 过渡副本\n## [v0.8.24] - x\n";
    assert_eq!(
        first_changelog_version_mentioning(log, "`clipboardx-daemon` 过渡副本"),
        Some((0, 9, 0))
    );
    assert_eq!(first_changelog_version_mentioning(log, "absent"), None);
}
