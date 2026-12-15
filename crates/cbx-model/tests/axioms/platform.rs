//! Platform isolation, zero lateral sibling capability imports, unsafe quarantine (including
//! `daemon_main.rs`), zero `target_os` / `cfg(unix|windows)` in business crates, zero implicit
//! platform branching (`.is_wayland()` / `.is_x11()` / `OsKind::` match) in `cbx-app` and
//! `cbx-shell-fsm`, SAFETY comments, and three-OS packaging/sandbox verification gates.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use crate::{
    collect_rs_files, extract_referenced_segments_after_prefix, is_axioms_test_file,
    parse_workspace_members, strip_production_code, strip_rust_comments_and_strings,
    workspace_root,
};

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
            let code =
                strip_rust_comments_and_strings(&fs::read_to_string(&file).unwrap_or_default());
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
                strip_rust_comments_and_strings(&fs::read_to_string(&ffi_file).unwrap_or_default());
            for seg in extract_referenced_segments_after_prefix(&code, "crate::") {
                assert!(
                    !domain_set.contains(seg.as_str()),
                    "upward dependency forbidden: FFI file {:?} must not reference capability module `{seg}`",
                    ffi_file
                );
            }
        }
    }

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
            let code =
                strip_rust_comments_and_strings(&fs::read_to_string(&file).unwrap_or_default());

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
        "`cbx-platform-linux/src/ffi` must contain shared X11/D-Bus/Wayland FFI modules"
    );
    for ffi_file in linux_ffi_files {
        let code =
            strip_rust_comments_and_strings(&fs::read_to_string(&ffi_file).unwrap_or_default());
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
        for entry_rel in ["src/lib.rs", "src/main.rs", "src/daemon_main.rs"] {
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
    for member in &members {
        if member.starts_with("crates/platform/") {
            continue;
        }
        collect_rs_files(&root.join(member).join("src"), &mut files);
    }

    for file in files {
        let is_app_bin_entry = file.ends_with(Path::new("cbx-app").join("src").join("main.rs"))
            || file.ends_with(Path::new("cbx-app").join("src").join("daemon_main.rs"));
        let raw = fs::read_to_string(&file).unwrap_or_default();
        let stripped = strip_rust_comments_and_strings(&raw);
        for (idx, (raw_line, code_line)) in raw.lines().zip(stripped.lines()).enumerate() {
            if is_app_bin_entry && is_allowed_windows_subsystem_attr(raw_line) {
                continue;
            }
            let has_cfg_target_os = code_line.contains("target_os =")
                || code_line.contains("target_os=")
                || code_line.contains("cfg(target_os")
                || code_line.contains("cfg!(target_os");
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
fn business_and_ui_crates_forbid_os_family_cfg_and_implicit_platform_branching() {
    let root = workspace_root();

    // 1. Pure business, state-machine, and UI crates must contain zero `#[cfg(unix)]` or
    //    `#[cfg(windows)]` conditionals inside `src/`.
    for crate_dir in [
        "crates/cbx-model",
        "crates/cbx-engine",
        "crates/cbx-sync",
        "crates/cbx-shell-fsm",
        "crates/cbx-ui-primitives",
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
    for crate_dir in ["crates/cbx-app", "crates/cbx-shell-fsm"] {
        let mut files = Vec::new();
        collect_rs_files(&root.join(crate_dir).join("src"), &mut files);
        for file in files {
            let rel = file
                .strip_prefix(&root)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            if rel.contains("headless_") {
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
