//! 14-crate workspace convergence, strict DAG edges, lean dependency hygiene,
//! single focus/storage boundaries in `cbx-app`, and thin-daemon zero-UI/GPU isolation.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use crate::{
    CrateManifest, collect_rs_files, is_axioms_test_file, parse_crate_manifest,
    parse_workspace_members, strip_rust_comments_and_strings, strip_toml_comment, workspace_root,
};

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
        if is_axioms_test_file(&file) {
            continue;
        }
        let code = strip_rust_comments_and_strings(&fs::read_to_string(&file).unwrap_or_default());
        for (idx, line) in code.lines().enumerate() {
            assert!(
                !line.contains("gpui_kit::assets") && !line.contains("gpui_kit_assets"),
                "bulk gpui-kit-assets must never be referenced in {:?}:{}",
                file,
                idx + 1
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
        let code = strip_rust_comments_and_strings(&fs::read_to_string(&file).unwrap_or_default());

        for (idx, line) in code.lines().enumerate() {
            if rel != "focus_driver.rs" {
                assert!(
                    !line.contains("window.focus(") && !line.contains(".focus(window,"),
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
                        !line.contains(store_ctor),
                        "storage construction `{store_ctor}` outside `runtime/storage_worker.rs` is forbidden at {rel}:{}",
                        idx + 1
                    );
                }
            }
        }
    }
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
        let code = strip_rust_comments_and_strings(&fs::read_to_string(&file).unwrap_or_default());
        assert!(
            !code.contains("gpui_kit")
                && !code.contains("cbx_ui_primitives")
                && !code.contains("mimalloc"),
            "thin daemon file {:?} must never import gpui_kit, cbx_ui_primitives, or mimalloc",
            file
        );
    }
}
