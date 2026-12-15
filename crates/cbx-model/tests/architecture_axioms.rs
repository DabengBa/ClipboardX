//! Workspace-wide architecture axiom gates enforcing the consolidated 14-crate strict DAG,
//! three-layer OS platform isolation, zero lateral sibling capability references,
//! unsafe-code quarantine, zero-clippy-allow discipline, lean dependencies, high-cohesion
//! file line budget, and bilingual locale symmetry.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_SOURCE_FILE_LINES: usize = 1_500;

fn workspace_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest)
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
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

fn strip_toml_comment(line: &str) -> &str {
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

fn parse_workspace_members(root: &Path) -> Vec<String> {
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
struct CrateManifest {
    name: String,
    inherits_workspace_lints: bool,
    all_deps: BTreeSet<String>,
    unconditional_deps: BTreeSet<String>,
}

fn parse_crate_manifest(crate_dir: &Path) -> CrateManifest {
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

#[test]
fn workspace_converges_to_exact_14_crates_with_zero_legacy_crates() {
    let root = workspace_root();
    let members = parse_workspace_members(&root);
    let expected: BTreeSet<&str> = BTreeSet::from([
        "crates/cbx-model",
        "crates/platform/cbx-platform-shared",
        "crates/platform/cbx-platform-win",
        "crates/platform/cbx-platform-macos",
        "crates/platform/cbx-platform-linux",
        "crates/platform/cbx-platform",
        "crates/cbx-storage",
        "crates/cbx-ocr",
        "crates/cbx-updater",
        "crates/cbx-sync",
        "crates/cbx-engine",
        "crates/cbx-shell-fsm",
        "crates/cbx-ui-primitives",
        "crates/cbx-app",
    ]);
    let actual: BTreeSet<&str> = members.iter().map(String::as_str).collect();
    assert_eq!(
        members.len(),
        14,
        "workspace must contain exactly 14 crates, found {}: {:?}",
        members.len(),
        members
    );
    assert_eq!(
        actual, expected,
        "workspace member set mismatch: actual={actual:?}, expected={expected:?}"
    );

    assert!(
        !root
            .join("crates")
            .read_dir()
            .into_iter()
            .flatten()
            .any(|entry| {
                entry
                    .ok()
                    .and_then(|e| e.file_name().into_string().ok())
                    .is_some_and(|name| name.starts_with("clipboardx-"))
            }),
        "legacy `crates/clipboardx-*` directory still exists on disk"
    );

    for retired in [
        "crates/platform/contracts",
        "crates/platform/win",
        "crates/platform/macos",
        "crates/platform/linux",
        "crates/platform/cbx-platform-bundle",
        "crates/cbx-storage-blob",
        "crates/cbx-storage-sqlite",
    ] {
        assert!(
            !root.join(retired).exists(),
            "retired fragmented micro-crate directory `{retired}` must be deleted"
        );
    }
}

#[test]
fn strict_14_crate_dag_and_zero_cross_os_platform_dependencies() {
    let root = workspace_root();
    let members = parse_workspace_members(&root);
    let mut manifests: BTreeMap<String, (String, CrateManifest)> = BTreeMap::new();

    for member in &members {
        let m = parse_crate_manifest(&root.join(member));
        assert!(
            !m.name.is_empty(),
            "missing package.name in {member}/Cargo.toml"
        );
        assert!(
            m.inherits_workspace_lints,
            "crate `{}` ({member}) must inherit `[lints] workspace = true`",
            m.name
        );
        manifests.insert(m.name.clone(), (member.clone(), m));
    }

    let internal_names: BTreeSet<String> = manifests.keys().cloned().collect();
    assert_eq!(internal_names.len(), 14);

    let os_impl_names = BTreeSet::from([
        "cbx-platform-win".to_owned(),
        "cbx-platform-macos".to_owned(),
        "cbx-platform-linux".to_owned(),
    ]);

    for (name, (_, manifest)) in &manifests {
        let internal_deps: BTreeSet<String> = manifest
            .all_deps
            .intersection(&internal_names)
            .cloned()
            .collect();

        if name == "cbx-model" {
            assert!(
                internal_deps.is_empty(),
                "cbx-model must have zero internal dependencies, found {internal_deps:?}"
            );
        } else if name == "cbx-platform-shared" {
            assert_eq!(
                internal_deps,
                BTreeSet::from(["cbx-model".to_owned()]),
                "cbx-platform-shared must depend internally only on `cbx-model`"
            );
        } else if os_impl_names.contains(name) {
            assert_eq!(
                internal_deps,
                BTreeSet::from(["cbx-model".to_owned(), "cbx-platform-shared".to_owned()]),
                "OS platform crate `{name}` must depend internally only on `cbx-model` + `cbx-platform-shared` and never on sibling OS crates"
            );
        } else if name == "cbx-platform" {
            let unconditional_internal: BTreeSet<String> = manifest
                .unconditional_deps
                .intersection(&internal_names)
                .cloned()
                .collect();
            assert_eq!(
                unconditional_internal,
                BTreeSet::from(["cbx-model".to_owned(), "cbx-platform-shared".to_owned()]),
                "cbx-platform unconditional internal deps must be `cbx-model` + `cbx-platform-shared` (OS crates must stay target_os cfg-gated)"
            );
            let mut expected_all = os_impl_names.clone();
            expected_all.insert("cbx-model".to_owned());
            expected_all.insert("cbx-platform-shared".to_owned());
            assert_eq!(
                internal_deps, expected_all,
                "cbx-platform total internal deps must be `cbx-model` + `cbx-platform-shared` + 3 OS platform crates"
            );
        } else {
            for dep in &internal_deps {
                assert!(
                    !os_impl_names.contains(dep),
                    "non-facade crate `{name}` must never depend directly on OS platform crate `{dep}`"
                );
            }
            let allowed: BTreeSet<&str> = match name.as_str() {
                "cbx-storage" | "cbx-ocr" | "cbx-shell-fsm" | "cbx-ui-primitives" => {
                    BTreeSet::from(["cbx-model"])
                }
                "cbx-updater" => BTreeSet::from(["cbx-model", "cbx-platform-shared"]),
                "cbx-sync" => BTreeSet::from(["cbx-model", "cbx-storage"]),
                "cbx-engine" => BTreeSet::from(["cbx-model", "cbx-storage", "cbx-sync"]),
                "cbx-app" => BTreeSet::from([
                    "cbx-model",
                    "cbx-platform",
                    "cbx-platform-shared",
                    "cbx-storage",
                    "cbx-ocr",
                    "cbx-updater",
                    "cbx-sync",
                    "cbx-engine",
                    "cbx-shell-fsm",
                    "cbx-ui-primitives",
                ]),
                other => panic!("unexpected workspace crate `{other}`"),
            };
            for dep in &internal_deps {
                assert!(
                    allowed.contains(dep.as_str()),
                    "crate `{name}` has forbidden internal dependency `{dep}`"
                );
            }
        }
    }
}

fn strip_rust_comments_for_scan(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        let code = line.split("//").next().unwrap_or("");
        out.push_str(code);
        out.push('\n');
    }
    out
}

fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

/// Extracts the immediate root module segment(s) referenced right after `prefix` (e.g. `"crate::"`
/// or `"super::"`), expanding braced group imports such as `use crate::{ffi, window::foo};`.
fn extract_referenced_segments_after_prefix(code: &str, prefix: &str) -> BTreeSet<String> {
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

#[test]
fn platform_fault_domain_files_have_zero_lateral_sibling_references() {
    let root = workspace_root();
    let eight_domains = [
        "clipboard",
        "desktop",
        "display",
        "drag",
        "focus",
        "input",
        "system",
        "window",
    ];
    let domain_set: BTreeSet<&str> = eight_domains.into_iter().collect();

    // 1. Windows and macOS: 8 top-level fault-domain files + `src/ffi/` with zero lateral or upward refs.
    for os_crate in [
        "crates/platform/cbx-platform-win",
        "crates/platform/cbx-platform-macos",
    ] {
        let src_dir = root.join(os_crate).join("src");
        for domain in eight_domains {
            let file = src_dir.join(format!("{domain}.rs"));
            assert!(
                file.is_file(),
                "expected fault-domain file missing: {:?}",
                file
            );
            let code = strip_rust_comments_for_scan(&fs::read_to_string(&file).unwrap_or_default());
            for prefix in ["crate::", "super::"] {
                for seg in extract_referenced_segments_after_prefix(&code, prefix) {
                    if seg.as_str() != domain && domain_set.contains(seg.as_str()) {
                        panic!(
                            "lateral sibling reference forbidden: {:?} references sibling capability `{seg}` via `{prefix}`",
                            file
                        );
                    }
                }
            }
        }

        let mut ffi_files = Vec::new();
        collect_rs_files(&src_dir.join("ffi"), &mut ffi_files);
        assert!(
            !ffi_files.is_empty(),
            "`{os_crate}/src/ffi` must contain shared low-level FFI modules"
        );
        for ffi_file in ffi_files {
            let code =
                strip_rust_comments_for_scan(&fs::read_to_string(&ffi_file).unwrap_or_default());
            for seg in extract_referenced_segments_after_prefix(&code, "crate::") {
                assert!(
                    !domain_set.contains(seg.as_str()),
                    "upward dependency forbidden: FFI file {:?} must not reference capability module `{seg}`",
                    ffi_file
                );
            }
        }
    }

    // 2. Linux: `common/`, `x11/`, `wayland/` fault-domain files + `src/ffi/` with zero lateral or cross-display-server refs.
    let linux_src = root.join("crates/platform/cbx-platform-linux/src");
    let linux_groups: &[(&str, &[&str], &[&str])] = &[
        (
            "common",
            &["desktop", "display", "system"],
            &["x11", "wayland"],
        ),
        (
            "x11",
            &["clipboard", "drag", "focus", "input", "window"],
            &["common", "wayland"],
        ),
        (
            "wayland",
            &["clipboard", "input_drag", "window"],
            &["common", "x11"],
        ),
    ];

    for &(group_name, members, forbidden_top_groups) in linux_groups {
        let member_set: BTreeSet<&str> = members.iter().copied().collect();
        for &module_name in members {
            let file = linux_src.join(group_name).join(format!("{module_name}.rs"));
            assert!(
                file.is_file(),
                "expected Linux fault-domain file missing: {:?}",
                file
            );
            let code = strip_rust_comments_for_scan(&fs::read_to_string(&file).unwrap_or_default());

            for forbidden_group in forbidden_top_groups {
                for seg in extract_referenced_segments_after_prefix(&code, "crate::") {
                    assert_ne!(
                        seg.as_str(),
                        *forbidden_group,
                        "cross-layer Linux reference forbidden: {:?} must not reference `crate::{forbidden_group}`",
                        file
                    );
                }
            }

            let group_prefix = format!("crate::{group_name}::");
            for prefix in [group_prefix.as_str(), "super::"] {
                for seg in extract_referenced_segments_after_prefix(&code, prefix) {
                    if seg.as_str() != module_name && member_set.contains(seg.as_str()) {
                        panic!(
                            "lateral Linux sibling reference forbidden: {:?} references sibling `{seg}` via `{prefix}`",
                            file
                        );
                    }
                }
            }
        }
    }

    let mut linux_ffi_files = Vec::new();
    collect_rs_files(&linux_src.join("ffi"), &mut linux_ffi_files);
    assert!(
        !linux_ffi_files.is_empty(),
        "`cbx-platform-linux/src/ffi` must contain shared X11/D-Bus FFI modules"
    );
    for ffi_file in linux_ffi_files {
        let code = strip_rust_comments_for_scan(&fs::read_to_string(&ffi_file).unwrap_or_default());
        for seg in extract_referenced_segments_after_prefix(&code, "crate::") {
            assert!(
                !matches!(seg.as_str(), "common" | "x11" | "wayland"),
                "upward dependency forbidden: Linux FFI file {:?} must not reference `crate::{seg}`",
                ffi_file
            );
        }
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
                    content.contains("#![forbid(unsafe_code)]"),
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
    for member in members {
        if member.starts_with("crates/platform/") {
            continue;
        }
        collect_rs_files(&root.join(&member).join("src"), &mut files);
    }

    for file in files {
        let is_app_main = file.ends_with(Path::new("cbx-app").join("src").join("main.rs"));
        let content = fs::read_to_string(&file).unwrap_or_default();
        for (idx, line) in content.lines().enumerate() {
            if is_app_main && is_allowed_windows_subsystem_attr(line) {
                continue;
            }
            let code = line.split("//").next().unwrap_or("");
            let has_cfg_target_os = code.contains("target_os =")
                || code.contains("target_os=")
                || code.contains("cfg(target_os")
                || code.contains("cfg!(target_os");
            assert!(
                !has_cfg_target_os,
                "non-platform crate file {:?}:{} must not branch on `target_os`",
                file,
                idx + 1
            );
        }
    }
}

#[test]
fn zero_clippy_allows_zero_const_chunks_exact_and_high_cohesion_line_budget() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut files);
    let forbidden_allow = concat!("#[allow(", "clippy::");
    let forbidden_inner_allow = concat!("#![allow(", "clippy::");

    for file in files {
        let content = fs::read_to_string(&file).unwrap_or_default();
        let line_count = content.lines().count();
        assert!(
            line_count <= MAX_SOURCE_FILE_LINES,
            "file {:?} has {line_count} lines (exceeds high-cohesion ceiling of {MAX_SOURCE_FILE_LINES} lines)",
            file
        );

        if file
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "architecture_axioms.rs")
        {
            continue;
        }

        assert!(
            !content.contains(forbidden_allow) && !content.contains(forbidden_inner_allow),
            "forbidden clippy allow attribute found in {:?}",
            file
        );

        for (idx, line) in content.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            if let Some(pos) = code.find(".chunks_exact(") {
                let after = &code[pos + ".chunks_exact(".len()..];
                if let Some(arg) = after.split(')').next() {
                    let trimmed = arg.trim();
                    assert!(
                        trimmed.is_empty() || !trimmed.chars().all(|c| c.is_ascii_digit()),
                        "use `as_chunks::<N>()` instead of constant `.chunks_exact({trimmed})` in {:?}:{}",
                        file,
                        idx + 1
                    );
                }
            }
        }
    }
}

#[test]
fn lean_dependencies_and_app_zero_rusqlite() {
    let root = workspace_root();
    let root_toml = fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    for (idx, line) in root_toml.lines().enumerate() {
        let code = strip_toml_comment(line);
        assert!(
            !code.contains("enigo"),
            "enigo is strictly forbidden in Cargo.toml:{}",
            idx + 1
        );
        assert!(
            !code.contains("\"syntect\""),
            "unused syntect feature must stay stripped in Cargo.toml:{}",
            idx + 1
        );
        assert!(
            !code.contains("tracing-appender"),
            "tracing-appender must stay stripped in Cargo.toml:{}",
            idx + 1
        );
        for forbidden_clip in ["clipboard-rs", "clipboard-win", "arboard"] {
            assert!(
                !code.contains(forbidden_clip),
                "black-box clipboard dependency `{forbidden_clip}` is forbidden in Cargo.toml:{}",
                idx + 1
            );
        }
    }

    let gpui_kit_line = root_toml
        .lines()
        .map(strip_toml_comment)
        .find(|line| line.trim_start().starts_with("gpui-kit"))
        .unwrap_or("");
    assert!(
        gpui_kit_line.contains("default-features = false")
            && gpui_kit_line.contains("\"gpui-pre\"")
            && gpui_kit_line.contains("\"component\"")
            && gpui_kit_line.contains("\"x11\"")
            && !gpui_kit_line.contains("\"assets\""),
        "gpui-kit must disable default features and explicitly enable gpui-pre + component + x11 without assets"
    );

    let tray_line = root_toml
        .lines()
        .map(strip_toml_comment)
        .find(|line| line.trim_start().starts_with("tray-icon"))
        .unwrap_or("");
    assert!(
        tray_line.contains("default-features = false") && !tray_line.contains("libappindicator"),
        "tray-icon must disable default features and never pull GTK/libappindicator"
    );

    let ksni_line = root_toml
        .lines()
        .map(strip_toml_comment)
        .find(|line| line.trim_start().starts_with("ksni"))
        .unwrap_or("");
    assert!(
        ksni_line.contains("default-features = false")
            && ksni_line.contains("\"blocking\"")
            && ksni_line.contains("\"async-io\"")
            && !ksni_line.contains("\"tokio\""),
        "ksni must disable default tokio feature and enable blocking + async-io"
    );

    if let Some(zbus_line) = root_toml
        .lines()
        .map(strip_toml_comment)
        .find(|line| line.trim_start().starts_with("zbus"))
    {
        assert!(
            zbus_line.contains("default-features = false")
                && zbus_line.contains("\"async-io\"")
                && !zbus_line.contains("\"tokio\""),
            "zbus must disable default tokio feature and use async-io"
        );
    }

    let lock = fs::read_to_string(root.join("Cargo.lock")).unwrap_or_default();
    for forbidden_pkg in [
        "enigo",
        "syntect",
        "tracing-appender",
        "libappindicator",
        "clipboard-rs",
        "clipboard-win",
        "arboard",
    ] {
        assert!(
            !lock.contains(&format!("name = \"{forbidden_pkg}\"")),
            "Cargo.lock must never resolve `{forbidden_pkg}`"
        );
    }

    for pkg_block in lock.split("[[package]]").skip(1) {
        let pkg_name = pkg_block
            .lines()
            .find_map(|line| line.trim().strip_prefix("name = \"")?.strip_suffix('"'))
            .unwrap_or("");
        let is_guarded_pkg = pkg_name.starts_with("cbx-") || matches!(pkg_name, "ksni" | "zbus");
        if is_guarded_pkg {
            assert!(
                !pkg_block.contains("\"tokio\"") && !pkg_block.contains("\"tokio "),
                "Package `{pkg_name}` in Cargo.lock must never pull in `tokio`"
            );
        }
    }

    let app_manifest = parse_crate_manifest(&root.join("crates/cbx-app"));
    assert!(
        !app_manifest.all_deps.contains("rusqlite"),
        "cbx-app must never depend directly on rusqlite"
    );

    let linux_platform = parse_crate_manifest(&root.join("crates/platform/cbx-platform-linux"));
    for forbidden in ["tray-icon", "gtk", "libappindicator"] {
        assert!(
            !linux_platform.all_deps.contains(forbidden),
            "cbx-platform-linux must use pure D-Bus ksni and never depend on `{forbidden}`"
        );
    }

    let mut files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut files);
    for file in files {
        if file
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "architecture_axioms.rs")
        {
            continue;
        }
        let content = fs::read_to_string(&file).unwrap_or_default();
        for (idx, line) in content.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            assert!(
                !code.contains("gpui_kit::assets") && !code.contains("gpui_kit_assets"),
                "bulk gpui-kit-assets must never be referenced in {:?}:{}",
                file,
                idx + 1
            );
        }
    }
}

#[test]
fn governance_files_brand_assets_and_forbidden_dirs_check() {
    let root = workspace_root();
    for required in [
        "AGENTS.md",
        "CLAUDE.md",
        "LESSONS.md",
        "docs/code-standards.md",
        "docs/contributors.md",
        "docs/subsystems/README.md",
        "docs/subsystems/platform-isolation.md",
        "assets/brand/app_icon.svg",
        "assets/brand/app_icon_256.png",
        "assets/brand/app_icon_1024.png",
        "assets/brand/clipboardx.ico",
        "assets/brand/tray_icon_64.png",
        "assets/brand/tray_icon_macos_template.svg",
        "assets/brand/tray_icon_macos_template_44.png",
    ] {
        assert!(
            root.join(required).is_file(),
            "required governance or brand file missing: {required}"
        );
    }

    assert!(
        !root.join("docs/superpowers").exists(),
        "process draft directory docs/superpowers is strictly forbidden"
    );
    assert!(
        !root.join("docs/arch-v2").exists(),
        "internal planning directory docs/arch-v2 must not be committed"
    );
}

fn parse_flat_yaml_locale(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut stack: Vec<(usize, String)> = Vec::new();

    for raw_line in raw.lines() {
        let trimmed_end = raw_line.trim_end();
        let trimmed = trimmed_end.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = trimmed_end.len() - trimmed.len();
        let Some((key_part, val_part)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key_part.trim();
        let val = val_part.trim();

        while stack
            .last()
            .is_some_and(|(prev_indent, _)| *prev_indent >= indent)
        {
            stack.pop();
        }

        if val.is_empty() {
            stack.push((indent, key.to_owned()));
        } else {
            let mut full_key = String::new();
            for (_, seg) in &stack {
                full_key.push_str(seg);
                full_key.push('.');
            }
            full_key.push_str(key);
            let unquoted = val
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(val)
                .to_owned();
            map.insert(full_key, unquoted);
        }
    }
    map
}

fn extract_placeholders(value: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut rest = value;
    while let Some(start) = rest.find("%{") {
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            out.insert(after[..end].to_owned());
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    out
}

fn extract_t_macro_keys_from_code(stripped_code: &str) -> Vec<String> {
    let bytes = stripped_code.as_bytes();
    let needle = b"t!(\"";
    let mut keys = Vec::new();
    let mut i = 0;
    while i + needle.len() < bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let valid_boundary = i == 0 || {
                let prev = bytes[i - 1];
                !(prev.is_ascii_alphanumeric() || prev == b'_')
            };
            if valid_boundary {
                let start = i + needle.len();
                let mut end = start;
                while end < bytes.len() && bytes[end] != b'"' {
                    end += 1;
                }
                if end < bytes.len()
                    && end > start
                    && let Ok(k) = std::str::from_utf8(&bytes[start..end])
                    && k.contains('.')
                {
                    keys.push(k.to_owned());
                }
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    keys
}

#[test]
fn bilingual_locale_files_maintain_strict_key_and_placeholder_symmetry() {
    let root = workspace_root();
    let zh_raw = fs::read_to_string(root.join("locales/zh-CN.yml")).unwrap_or_default();
    let en_raw = fs::read_to_string(root.join("locales/en-US.yml")).unwrap_or_default();

    let zh = parse_flat_yaml_locale(&zh_raw);
    let en = parse_flat_yaml_locale(&en_raw);
    assert!(
        zh.len() >= 200,
        "expected comprehensive locale catalog (>= 200 keys), found {}",
        zh.len()
    );

    let zh_keys: BTreeSet<&String> = zh.keys().collect();
    let en_keys: BTreeSet<&String> = en.keys().collect();

    let only_zh: Vec<&&String> = zh_keys.difference(&en_keys).collect();
    let only_en: Vec<&&String> = en_keys.difference(&zh_keys).collect();
    assert!(
        only_zh.is_empty() && only_en.is_empty(),
        "locale key asymmetry: only_in_zh={only_zh:?}, only_in_en={only_en:?}"
    );

    for (key, zh_val) in &zh {
        if let Some(en_val) = en.get(key) {
            let zh_ph = extract_placeholders(zh_val);
            let en_ph = extract_placeholders(en_val);
            assert_eq!(
                zh_ph, en_ph,
                "interpolation placeholder mismatch for locale key `{key}`"
            );
        }
    }

    // Self-check that the scanner catches a broken unregistered `t!("...")` call
    // while ignoring unrelated macros such as `concat!("a.b", "c")`.
    let synthetic = "let a = concat!(\"foo.bar\", \"x\"); let b = crate::t!(\"settings.general.__broken_probe__\");";
    let synthetic_hits = extract_t_macro_keys_from_code(synthetic);
    assert_eq!(
        synthetic_hits,
        vec!["settings.general.__broken_probe__".to_owned()]
    );

    let mut rs_files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut rs_files);
    let mut missing_in_catalog: Vec<(String, String)> = Vec::new();
    for file in rs_files {
        if file
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "architecture_axioms.rs")
        {
            continue;
        }
        let stripped = strip_rust_comments_for_scan(&fs::read_to_string(&file).unwrap_or_default());
        for key in extract_t_macro_keys_from_code(&stripped) {
            if !zh.contains_key(&key) || !en.contains_key(&key) {
                let rel = file
                    .strip_prefix(&root)
                    .unwrap_or(&file)
                    .to_string_lossy()
                    .into_owned();
                missing_in_catalog.push((key, rel));
            }
        }
    }
    assert!(
        missing_in_catalog.is_empty(),
        "unregistered `t!(...)` locale keys referenced in Rust sources: {missing_in_catalog:?}"
    );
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
        for (idx, raw_line) in lines.iter().enumerate() {
            let code = raw_line.split("//").next().unwrap_or("").trim();
            if code.is_empty()
                || code.starts_with("#![allow(unsafe_code)]")
                || code.starts_with("unsafe extern")
            {
                continue;
            }
            let is_unsafe_fn_sig = code.starts_with("unsafe fn ")
                || code.starts_with("pub unsafe fn ")
                || code.contains(") unsafe fn ")
                || code.contains("extern ");
            let is_unsafe_block_or_impl = !is_unsafe_fn_sig
                && (code.starts_with("unsafe {")
                    || code.starts_with("unsafe{")
                    || code == "unsafe"
                    || code.contains(" unsafe {")
                    || code.contains("(unsafe {")
                    || code.contains("= unsafe {")
                    || code.starts_with("unsafe impl ")
                    || code.contains(" unsafe impl "));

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
    ];
    for file in all_files {
        if file
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "architecture_axioms.rs")
        {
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
fn cbx_app_enforces_single_focus_driver_single_storage_boundary_and_binary_name() {
    let root = workspace_root();
    let app_cargo = fs::read_to_string(root.join("crates/cbx-app/Cargo.toml")).unwrap_or_default();
    assert!(
        app_cargo.contains("[[bin]]") && app_cargo.contains("name = \"clipboardx\""),
        "cbx-app/Cargo.toml must declare `[[bin]] name = \"clipboardx\"`"
    );

    // Verify Settings UI consumes tri-state `CapabilityState` gates instead of assuming uniform capabilities.
    let mut settings_files = Vec::new();
    collect_rs_files(
        &root.join("crates/cbx-app/src/settings"),
        &mut settings_files,
    );
    let mut combined_settings = String::new();
    for f in settings_files {
        combined_settings.push_str(&fs::read_to_string(f).unwrap_or_default());
        combined_settings.push('\n');
    }
    for required_gate in [
        "global_hotkey_state()",
        "auto_paste_state()",
        "foreground_caret_state()",
        "clipboard_watch_state()",
        "capture_protection_state()",
        "secret_store_state()",
    ] {
        assert!(
            combined_settings.contains(required_gate),
            "cbx-app settings UI must consume tri-state capability gate `{required_gate}`"
        );
    }
    // Verify resident main-window reuse, foreground focus restoration ordering before panel hide,
    // and read-only IME `is_composing()` guards across `cbx-app`.
    let effect_exec = fs::read_to_string(root.join("crates/cbx-app/src/shell/effect_executor.rs"))
        .unwrap_or_default();
    assert!(
        effect_exec.contains("set_main_window_visible(false)"),
        "effect_executor.rs must hide the resident main window via `set_main_window_visible(false)`"
    );

    let focus_ctrl = fs::read_to_string(root.join("crates/cbx-app/src/shell/focus_controller.rs"))
        .unwrap_or_default();
    let after_paste_start = focus_ctrl.find("fn handle_after_paste").unwrap_or(0);
    let after_paste_body = &focus_ctrl[after_paste_start..];
    let restore_pos = after_paste_body.find("restore_foreground_now()");
    let hide_pos = after_paste_body.find("hide_panel(");
    assert!(
        matches!((restore_pos, hide_pos), (Some(r), Some(h)) if r < h),
        "handle_after_paste must call `restore_foreground_now()` before `hide_panel()` while ClipboardX still holds foreground permission"
    );

    let history_actions =
        fs::read_to_string(root.join("crates/cbx-app/src/history/actions.rs")).unwrap_or_default();
    assert!(
        history_actions.contains("is_composing()"),
        "history/actions.rs must guard key handling with `InputState::is_composing()`"
    );
    assert!(
        history_actions.contains("resolve_panel_shortcut("),
        "history/actions.rs must delegate shortcut resolution to `cbx_model::resolve_panel_shortcut`"
    );

    let history_overlays =
        fs::read_to_string(root.join("crates/cbx-app/src/history/overlays.rs")).unwrap_or_default();
    assert!(
        history_overlays.contains("ShortcutAction::") && !history_overlays.contains("fn mod_key("),
        "history/overlays.rs must source context-menu shortcut badges exclusively from `cbx_model::ShortcutAction`"
    );

    let settings_hotkeys =
        fs::read_to_string(root.join("crates/cbx-app/src/settings/hotkeys.rs")).unwrap_or_default();
    assert!(
        settings_hotkeys.contains("ShortcutAction::"),
        "settings/hotkeys.rs cheat-sheet must source keycap labels from `cbx_model::ShortcutAction`"
    );

    for forbidden_dep in [
        "rust-i18n",
        "tracing-appender",
        "syntect",
        "rusqlite",
        "gpui-kit-assets",
    ] {
        assert!(
            !app_cargo.contains(forbidden_dep),
            "cbx-app/Cargo.toml must not depend on `{forbidden_dep}`"
        );
    }

    let app_src = root.join("crates/cbx-app/src");
    let mut app_files = Vec::new();
    collect_rs_files(&app_src, &mut app_files);

    for file in app_files {
        let rel = file
            .strip_prefix(&app_src)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        let content = fs::read_to_string(&file).unwrap_or_default();

        for (idx, raw_line) in content.lines().enumerate() {
            let code = raw_line.split("//").next().unwrap_or("");
            if rel != "focus_driver.rs" {
                assert!(
                    !code.contains("window.focus(") && !code.contains(".focus(window,"),
                    "focus transfer outside `focus_driver.rs` is forbidden at {rel}:{}",
                    idx + 1
                );
            }
            if rel != "runtime/storage_worker.rs" {
                for store_ctor in [
                    "HistoryStore::open",
                    "HistoryStore::open_with_legacy_migration",
                    "VaultStore::new",
                    "BlobStore::new",
                    "OsSecretStore::",
                ] {
                    assert!(
                        !code.contains(store_ctor),
                        "storage construction `{store_ctor}` outside `runtime/storage_worker.rs` is forbidden at {rel}:{}",
                        idx + 1
                    );
                }
            }
        }
    }
}

#[test]
fn linux_session_sandbox_provides_wl_seat_and_isolates_wayland_client_env() {
    let root = workspace_root();
    let script_path = root.join("tools/linux-sandbox/verify-linux-sessions.sh");
    let script = fs::read_to_string(&script_path).unwrap_or_default();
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
        script.contains("--daemon-smoke-test")
            && script.contains("clipboardx-daemon")
            && script.contains("CLIPBOARDX_DAEMON_SMOKE_IDLE pid=")
            && script.contains(
                "libvulkan|libEGL|libGL\\.so|libLLVM|libfontconfig|libfreetype|libwayland|libxkbcommon"
            ),
        "Linux session sandbox must verify zero-GPU clipboardx-daemon RSS and zero GPU/display/font library mappings"
    );
}

#[test]
fn thin_daemon_host_forbids_gpu_and_ui_toolkit_imports() {
    let root = workspace_root();
    let app_cargo = fs::read_to_string(root.join("crates/cbx-app/Cargo.toml")).unwrap_or_default();
    assert!(
        app_cargo.contains("name = \"clipboardx-daemon\"")
            && app_cargo.contains("path = \"src/daemon_main.rs\""),
        "cbx-app/Cargo.toml must declare the zero-GPU `clipboardx-daemon` binary target"
    );
    assert!(
        app_cargo.contains("cbx-ocr = { workspace = true, default-features = false }")
            && app_cargo.contains("cbx-updater = { workspace = true, default-features = false }")
            && app_cargo.contains("cbx-engine = { workspace = true, default-features = false }")
            && app_cargo.contains("cbx-sync = { workspace = true, optional = true }"),
        "clipboardx-daemon must exclude HTTP/TLS/sync features by default to keep static segments minimal"
    );

    let daemon_dir = root.join("crates/cbx-app/src/daemon");
    let mut files = Vec::new();
    collect_rs_files(&daemon_dir, &mut files);
    files.push(root.join("crates/cbx-app/src/daemon_main.rs"));
    assert!(
        !files.is_empty(),
        "expected thin daemon source files under {:?}",
        daemon_dir
    );
    for file in files {
        let code = strip_rust_comments_for_scan(&fs::read_to_string(&file).unwrap_or_default());
        assert!(
            !code.contains("gpui_kit")
                && !code.contains("cbx_ui_primitives")
                && !code.contains("mimalloc"),
            "thin daemon file {:?} must never import gpui_kit, cbx_ui_primitives, or mimalloc",
            file
        );
    }
}

#[test]
fn windows_msvc_cargo_config_enforces_static_crt_for_portable_zero_dll_builds() {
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
}

#[test]
fn linux_appimage_release_workflow_packages_valid_png_diricon() {
    let root = workspace_root();
    let ci_yml = fs::read_to_string(root.join(".github/workflows/ci.yml")).unwrap_or_default();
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
            && release_yml.contains("tools/linux-build/build-in-container.sh release")
            && release_yml.contains("tools/linux-build/verify-glibc-ceiling.py --max 2.35")
            && release_yml.contains("libxkbcommon-x11-0")
            && release_yml.contains("libxkbcommon0")
            && release_yml.contains("libxcb1"),
        "Linux CI/Release workflows must build in ubuntu:22.04, enforce GLIBC <= 2.35, and install host smoke runtime libs"
    );
    assert!(
        release_yml.contains("NSAutoFillRequiresTextContentTypeForOneTimeCodeOnMac"),
        "macOS Info.plist must disable speculative AutoFill helper spawning for search inputs"
    );
}

#[test]
fn vault_session_gate_is_sole_accessor_and_legacy_plaintext_apis_are_removed() {
    let root = workspace_root();
    let vault_src =
        fs::read_to_string(root.join("crates/cbx-storage/src/vault.rs")).unwrap_or_default();
    assert!(
        vault_src.contains("struct VaultSessionGate"),
        "VaultStore must enforce timeout validation through a private VaultSessionGate"
    );
    assert!(
        !vault_src.contains("self.session.lock("),
        "VaultStore must never touch a raw session mutex outside VaultSessionGate"
    );
    assert!(
        !vault_src.contains("pub fn list_entries(") && !vault_src.contains("pub fn get_entry("),
        "legacy plaintext VaultStore::list_entries/get_entry APIs must remain removed"
    );

    let service_src =
        fs::read_to_string(root.join("crates/cbx-engine/src/vault_service.rs")).unwrap_or_default();
    assert!(
        !service_src.contains("pub fn list_entries(") && !service_src.contains("pub fn get_entry("),
        "legacy plaintext VaultService::list_entries/get_entry APIs must remain removed"
    );
}

#[test]
fn vault_secret_clipboard_writes_and_totp_renders_use_guarded_channels() {
    let root = workspace_root();
    let right_pane = fs::read_to_string(root.join("crates/cbx-app/src/history/right_pane.rs"))
        .unwrap_or_default();
    assert!(
        right_pane.contains("load_vault_secret_passive("),
        "TOTP UI render path must use load_vault_secret_passive so countdown repaints never renew vault timeout"
    );

    for fn_name in ["fn copy_vault_password_by_id(", "fn copy_vault_totp_by_id("] {
        let start_opt = right_pane.find(fn_name);
        assert!(start_opt.is_some(), "expected `{fn_name}` in right_pane.rs");
        if let Some(start) = start_opt {
            let snippet = &right_pane[start..(start + 450).min(right_pane.len())];
            assert!(
                snippet.contains("write_vault_secret_to_clipboard("),
                "`{fn_name}` must write secrets via write_vault_secret_to_clipboard"
            );
            assert!(
                !snippet.contains("write_clipboard_with_copy_cue("),
                "`{fn_name}` must never use unmarked standard write_clipboard_with_copy_cue"
            );
        }
    }

    let autofill = fs::read_to_string(
        root.join("crates/platform/cbx-platform-shared/src/clipboard/autofill.rs"),
    )
    .unwrap_or_default();
    let autofill_prod = autofill
        .split("#[cfg(test)]")
        .next()
        .unwrap_or(autofill.as_str());
    assert!(
        autofill_prod.contains("fn write_confidential_text(")
            && autofill_prod.contains("driver.write_confidential_text(&secret.password)")
            && autofill_prod.contains("driver.write_confidential_text(&secret.username)"),
        "all autofill credential writes (password and username) must route through AutofillTargetDriver::write_confidential_text"
    );
    let autofill_fn_body = autofill_prod
        .split("pub fn execute_secret_autofill(")
        .nth(1)
        .unwrap_or("");
    assert!(
        !autofill_fn_body.contains("write_clipboard("),
        "execute_secret_autofill must never write vault credentials through unmarked write_clipboard"
    );
}

#[test]
fn disk_budget_log_cap_migration_exclusions_and_sqlite_wal_limit_enforced() {
    let root = workspace_root();

    let logging_src =
        fs::read_to_string(root.join("crates/cbx-app/src/logging.rs")).unwrap_or_default();
    assert!(
        logging_src.contains("struct DiskBoundedRollingLog")
            && logging_src.contains("MAX_TOTAL_LOG_BYTES")
            && logging_src.contains("fn enforce_logs_dir_budget("),
        "logging.rs must enforce total-directory and per-day disk caps via DiskBoundedRollingLog"
    );
    assert!(
        !logging_src.contains("MAX_LOG_BYTES_PER_SESSION")
            && !logging_src.contains("struct BoundedLogWriter"),
        "legacy session-only BoundedLogWriter/MAX_LOG_BYTES_PER_SESSION must remain removed"
    );

    let migration_src = fs::read_to_string(root.join("crates/cbx-engine/src/storage_migration.rs"))
        .unwrap_or_default();
    assert!(
        migration_src.contains("\"logs\"")
            && migration_src.contains("\"updates\"")
            && migration_src.contains("DISPOSABLE_SOURCE_DIRS"),
        "storage_migration.rs must exclude logs/updates from migration copies and sweep source transients"
    );

    for rel in [
        "crates/cbx-storage/src/history_repo.rs",
        "crates/cbx-storage/src/vault.rs",
    ] {
        let src = fs::read_to_string(root.join(rel)).unwrap_or_default();
        assert!(
            src.contains("PRAGMA journal_size_limit")
                && src.contains("SQLITE_JOURNAL_SIZE_LIMIT_BYTES"),
            "{rel} must bound WAL high-water size via PRAGMA journal_size_limit = SQLITE_JOURNAL_SIZE_LIMIT_BYTES"
        );
    }

    let runtime_mod =
        fs::read_to_string(root.join("crates/cbx-app/src/runtime/mod.rs")).unwrap_or_default();
    let bg_workers =
        fs::read_to_string(root.join("crates/cbx-app/src/runtime/background_workers.rs"))
            .unwrap_or_default();
    assert!(
        runtime_mod.contains("prune_stale_updates_dir")
            && bg_workers.contains("prune_stale_updates_dir")
            && bg_workers.contains("prune_inactive_logs_to_budget"),
        "runtime startup and maintenance workers must prune stale updates and inactive oversized logs"
    );
}
