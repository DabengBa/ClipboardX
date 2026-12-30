//! Exact workspace crate set, strict DAG edges, strict DAG edges, lean dependency hygiene,
//! single focus/storage boundaries across UI crates, and the thin single-binary composition root.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use crate::{
    CrateManifest, collect_rs_files, is_axioms_test_file, parse_crate_manifest,
    parse_workspace_members, strip_production_code, strip_rust_comments_and_strings,
    strip_toml_comment, workspace_root,
};

#[test]
fn workspace_converges_to_declared_crate_set_with_zero_legacy_crates() {
    let root = workspace_root();
    let members = parse_workspace_members(&root);
    let expected: BTreeSet<&str> = BTreeSet::from([
        "crates/cbx-domain",
        "crates/cbx-config",
        "crates/cbx-content",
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
        "crates/cbx-ipc",
        "crates/cbx-client",
        "crates/cbx-ui-primitives",
        "crates/cbx-ui-core",
        "crates/cbx-ui-vault",
        "crates/cbx-ui-history",
        "crates/cbx-ui-settings",
        "crates/cbx-ui-shell",
        "crates/cbx-host",
        "crates/cbx-app",
    ]);
    let actual: BTreeSet<&str> = members.iter().map(String::as_str).collect();
    assert_eq!(
        members.len(),
        expected.len(),
        "workspace must contain exactly {} crates, found {}: {:?}",
        expected.len(),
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

/// Production dependencies a view crate may have: contracts, the host client and shared UI
/// layers, never the host, engine, storage, sync, OCR, updater or OS platform crates.
/// `cbx-ui-history` additionally uses the vault view and `cbx-platform-shared` path/image probes.
const VIEW_CRATE_ALLOWED_DEPS: [&str; 8] = [
    "cbx-client",
    "cbx-config",
    "cbx-content",
    "cbx-domain",
    "cbx-ipc",
    "cbx-shell-fsm",
    "cbx-ui-core",
    "cbx-ui-primitives",
];

#[test]
fn strict_crate_dag_and_zero_cross_os_platform_dependencies() {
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
    assert_eq!(internal_names.len(), members.len());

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

        if name == "cbx-domain" {
            assert!(
                internal_deps.is_empty(),
                "cbx-domain must have zero internal dependencies, found {internal_deps:?}"
            );
        } else if name == "cbx-platform-shared" {
            assert_eq!(
                internal_deps,
                BTreeSet::from(["cbx-domain".to_owned()]),
                "cbx-platform-shared must depend internally only on `cbx-domain`"
            );
        } else if os_impl_names.contains(name) {
            assert_eq!(
                internal_deps,
                BTreeSet::from(["cbx-domain".to_owned(), "cbx-platform-shared".to_owned()]),
                "OS platform crate `{name}` must depend internally only on `cbx-domain` + `cbx-platform-shared` and never on sibling OS crates"
            );
        } else if name == "cbx-platform" {
            let unconditional_internal: BTreeSet<String> = manifest
                .unconditional_deps
                .intersection(&internal_names)
                .cloned()
                .collect();
            assert_eq!(
                unconditional_internal,
                BTreeSet::from(["cbx-domain".to_owned(), "cbx-platform-shared".to_owned()]),
                "cbx-platform unconditional internal deps must be `cbx-domain` + `cbx-platform-shared` (OS crates must stay target_os cfg-gated)"
            );
            let mut expected_all = os_impl_names.clone();
            expected_all.insert("cbx-domain".to_owned());
            expected_all.insert("cbx-platform-shared".to_owned());
            assert_eq!(
                internal_deps, expected_all,
                "cbx-platform total internal deps must be `cbx-domain` + `cbx-platform-shared` + 3 OS platform crates"
            );
        } else {
            for dep in &internal_deps {
                assert!(
                    !os_impl_names.contains(dep),
                    "non-facade crate `{name}` must never depend directly on OS platform crate `{dep}`"
                );
            }
            let allowed: BTreeSet<&str> = match name.as_str() {
                "cbx-config" | "cbx-content" | "cbx-ocr" | "cbx-shell-fsm"
                | "cbx-ui-primitives" => BTreeSet::from(["cbx-domain"]),
                "cbx-ipc" => BTreeSet::from(["cbx-domain", "cbx-config", "cbx-shell-fsm"]),
                "cbx-storage" => BTreeSet::from(["cbx-domain", "cbx-config", "cbx-content"]),
                "cbx-updater" => BTreeSet::from(["cbx-domain", "cbx-platform-shared"]),
                "cbx-sync" => BTreeSet::from(["cbx-domain", "cbx-config", "cbx-storage"]),
                "cbx-engine" => BTreeSet::from([
                    "cbx-domain",
                    "cbx-config",
                    "cbx-content",
                    "cbx-storage",
                    "cbx-sync",
                ]),
                "cbx-ui-core" => BTreeSet::from([
                    "cbx-config",
                    "cbx-content",
                    "cbx-domain",
                    "cbx-ipc",
                    "cbx-platform",
                    "cbx-platform-shared",
                    "cbx-shell-fsm",
                    "cbx-ui-primitives",
                ]),
                "cbx-ui-vault" => BTreeSet::from(VIEW_CRATE_ALLOWED_DEPS),
                "cbx-ui-history" => {
                    let mut allowed = BTreeSet::from(VIEW_CRATE_ALLOWED_DEPS);
                    allowed.insert("cbx-ui-vault");
                    allowed.insert("cbx-platform-shared");
                    allowed
                }
                "cbx-ui-settings" => BTreeSet::from(VIEW_CRATE_ALLOWED_DEPS),
                "cbx-client" => BTreeSet::from(["cbx-ipc"]),
                "cbx-ui-shell" => BTreeSet::from([
                    "cbx-client",
                    "cbx-config",
                    "cbx-content",
                    "cbx-ipc",
                    "cbx-domain",
                    "cbx-platform",
                    "cbx-platform-shared",
                    "cbx-host",
                    "cbx-shell-fsm",
                    "cbx-ui-core",
                    "cbx-ui-history",
                    "cbx-ui-primitives",
                    "cbx-ui-settings",
                    "cbx-ui-vault",
                ]),
                "cbx-host" => BTreeSet::from([
                    "cbx-config",
                    "cbx-content",
                    "cbx-domain",
                    "cbx-platform",
                    "cbx-platform-shared",
                    "cbx-storage",
                    "cbx-ocr",
                    "cbx-updater",
                    "cbx-sync",
                    "cbx-engine",
                    "cbx-shell-fsm",
                    "cbx-ipc",
                ]),
                "cbx-app" => BTreeSet::from(["cbx-platform", "cbx-ui-shell"]),
                other => panic!("unexpected workspace crate `{other}`"),
            };
            if name == "cbx-app" {
                let actual: BTreeSet<String> = internal_deps.clone();
                let expected: BTreeSet<String> =
                    allowed.iter().map(|dep| (*dep).to_owned()).collect();
                assert_eq!(
                    actual, expected,
                    "cbx-app must stay a thin composition root depending internally only on {expected:?}"
                );
            }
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

    let lock = fs::read_to_string(root.join("Cargo.lock")).expect("workspace dependency lock");
    assert!(lock.contains("name = \"cbx-app\""));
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
        &root.join("crates/cbx-ui-settings/src"),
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

    let effect_exec = fs::read_to_string(root.join("crates/cbx-ui-shell/src/effect_executor.rs"))
        .unwrap_or_default();
    assert!(
        effect_exec.contains("set_main_window_visible(false)"),
        "effect_executor.rs must hide the resident main window via `set_main_window_visible(false)`"
    );

    // Focus goes back to the paste target while ClipboardX still holds foreground permission:
    // the paste hand-off steps the input session (whose `ReleaseFocus` precedes `Hide`) before it
    // dismisses the panel, and `ReleaseFocus` restores the foreground window.
    let input_exec = fs::read_to_string(root.join("crates/cbx-ui-shell/src/input_executor.rs"))
        .unwrap_or_default();
    let hand_off_start = input_exec.find("fn hand_off_paste").unwrap_or(0);
    let hand_off_body = &input_exec[hand_off_start..];
    let paste_pos = hand_off_body.find("InputEvent::Paste");
    let hide_pos = hand_off_body.find("dismiss_panel_explicitly(");
    assert!(
        matches!((paste_pos, hide_pos), (Some(p), Some(h)) if p < h),
        "hand_off_paste must step the input session with `InputEvent::Paste` before `dismiss_panel_explicitly()`"
    );
    let release_arm = input_exec
        .find("InputEffect::ReleaseFocus")
        .map(|start| &input_exec[start..])
        .and_then(|arm| arm.get(..arm[1..].find("InputEffect::").map_or(arm.len(), |e| e + 1)));
    assert!(
        release_arm.is_some_and(|arm| arm.contains("restore_foreground_now()")),
        "the `ReleaseFocus` effect must restore the foreground window via `restore_foreground_now()`"
    );

    let history_actions =
        fs::read_to_string(root.join("crates/cbx-ui-history/src/actions.rs")).unwrap_or_default();
    assert!(
        history_actions.contains("is_composing()"),
        "history/actions.rs must guard key handling with `InputState::is_composing()`"
    );
    assert!(
        history_actions.contains("resolve_panel_shortcut("),
        "history/actions.rs must delegate shortcut resolution to `cbx_domain::resolve_panel_shortcut`"
    );

    let history_overlays =
        fs::read_to_string(root.join("crates/cbx-ui-history/src/overlays.rs")).unwrap_or_default();
    assert!(
        history_overlays.contains("ShortcutAction::") && !history_overlays.contains("fn mod_key("),
        "history/overlays.rs must source context-menu shortcut badges exclusively from `cbx_domain::ShortcutAction`"
    );

    let settings_hotkeys =
        fs::read_to_string(root.join("crates/cbx-ui-settings/src/hotkeys.rs")).unwrap_or_default();
    assert!(
        settings_hotkeys.contains("ShortcutAction::"),
        "settings/hotkeys.rs cheat-sheet must source keycap labels from `cbx_domain::ShortcutAction`"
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

    let mut app_files = Vec::new();
    for src_dir in [
        "crates/cbx-app/src",
        "crates/cbx-ui-core/src",
        "crates/cbx-ui-vault/src",
        "crates/cbx-ui-history/src",
        "crates/cbx-ui-settings/src",
        "crates/cbx-ui-shell/src",
    ] {
        collect_rs_files(&root.join(src_dir), &mut app_files);
    }

    for file in app_files {
        let rel = file
            .strip_prefix(&root)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        let is_headless = rel
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with("headless_"));
        let code = strip_rust_comments_and_strings(&fs::read_to_string(&file).unwrap_or_default());

        for (idx, line) in code.lines().enumerate() {
            if rel != "crates/cbx-ui-core/src/focus_driver.rs" {
                assert!(
                    !line.contains("window.focus(") && !line.contains(".focus(window,"),
                    "focus transfer outside `focus_driver.rs` is forbidden at {rel}:{}",
                    idx + 1
                );
            }
            if rel != "crates/cbx-host/src/host/storage_worker.rs" {
                for store_ctor in [
                    "HistoryStore::open",
                    "VaultStore::new",
                    "BlobStore::new",
                    "OsSecretStore::",
                ] {
                    assert!(
                        !line.contains(store_ctor),
                        "storage construction `{store_ctor}` outside `host/storage_worker.rs` is forbidden at {rel}:{}",
                        idx + 1
                    );
                }
            }
            if !is_headless {
                assert!(
                    !line.contains("request_decorations(WindowDecorations::Server)"),
                    "requesting Wayland server decorations reintroduces KWin titlebars/borders at {rel}:{}",
                    idx + 1
                );
                assert!(
                    !line.contains("gpui_kit::base::Root::new"),
                    "use `mount_borderless_window_root` / `BorderlessWindowRoot` instead of `gpui_kit::base::Root::new` (avoids 20px Linux WindowBorder inset) at {rel}:{}",
                    idx + 1
                );
            }
        }
    }
}

#[test]
fn single_binary_composition_root_stays_thin() {
    let root = workspace_root();
    let app_cargo = fs::read_to_string(root.join("crates/cbx-app/Cargo.toml"))
        .unwrap_or_default()
        .replace("\r\n", "\n");
    assert_eq!(
        app_cargo.matches("[[bin]]").count(),
        1,
        "cbx-app must declare exactly one binary target"
    );
    assert!(
        app_cargo.contains("[[bin]]\nname = \"clipboardx\"\npath = \"src/main.rs\"")
            && !app_cargo.contains("[features]"),
        "cbx-app must build the single clipboardx binary without feature gates"
    );
    let app_manifest = parse_crate_manifest(&root.join("crates/cbx-app"));
    for forbidden in [
        "gpui-kit",
        "gpui",
        "raw-window-handle",
        "cbx-ui-primitives",
        "cbx-ui-core",
        "cbx-ui-vault",
        "cbx-ui-history",
        "cbx-ui-settings",
        "cbx-storage",
        "cbx-ocr",
        "cbx-sync",
        "cbx-engine",
        "cbx-host",
        "cbx-domain",
        "cbx-config",
        "cbx-content",
        "cbx-ipc",
        "cbx-shell-fsm",
        "mimalloc",
        "image",
        "rusqlite",
        "tokio",
        "reqwest",
    ] {
        assert!(
            !app_manifest.all_deps.contains(forbidden),
            "cbx-app must stay thin and never depend directly on {forbidden}"
        );
    }
}

#[test]
fn host_runtime_never_links_gpu_toolkit_or_custom_allocator() {
    let root = workspace_root();
    let runtime_manifest = parse_crate_manifest(&root.join("crates/cbx-host"));
    for forbidden in [
        "gpui-kit",
        "gpui",
        "image",
        "mimalloc",
        "raw-window-handle",
        "cbx-ui-primitives",
    ] {
        assert!(
            !runtime_manifest.all_deps.contains(forbidden),
            "cbx-host must never depend on {forbidden}"
        );
    }
    let runtime_src = root.join("crates/cbx-host/src");
    let mut files = vec![
        runtime_src.join("diagnose.rs"),
        runtime_src.join("logging.rs"),
        runtime_src.join("platform_bundle.rs"),
    ];
    collect_rs_files(&runtime_src.join("host"), &mut files);
    for file in files {
        let code = strip_rust_comments_and_strings(&fs::read_to_string(&file).unwrap_or_default());
        assert!(
            !code.contains("gpui_kit")
                && !code.contains("cbx_ui_primitives")
                && !code.contains("mimalloc"),
            "host file {:?} must never reference gpui_kit, cbx_ui_primitives, or mimalloc",
            file
        );
    }
}

#[test]
fn cbx_app_stays_a_single_entry_file_with_moved_flows_in_sublayers() {
    let root = workspace_root();
    let app_src = root.join("crates/cbx-app/src");
    let mut entries: Vec<String> = fs::read_dir(&app_src)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec!["main.rs".to_owned()],
        "cbx-app/src must contain only the thin binary entry file"
    );

    let main_raw = fs::read_to_string(app_src.join("main.rs")).unwrap_or_default();
    assert!(
        main_raw.contains("#![forbid(unsafe_code)]"),
        "cbx-app/src/main.rs must declare #![forbid(unsafe_code)]"
    );
    let main_prod = strip_production_code(&main_raw);
    assert!(
        main_prod.contains("fn main() -> ExitCode")
            && main_prod.contains("cbx_ui_shell::startup::run_ui_binary(")
            && main_prod.contains("cbx_platform::configure_process_allocator()")
            && !main_prod.contains("global_allocator"),
        "cbx-app/src/main.rs must stay a minimal allocator setup + `run_ui_binary` entry on the system allocator"
    );
    for moved in [
        "run_smoke_test(",
        "run_check_update_once(",
        "run_sync_webdav_once(",
        "dispatch_early_cli_modes(",
        "build_gpui_application(",
    ] {
        assert!(
            !main_prod.contains(moved),
            "cbx-app/src/main.rs must delegate `{moved}` to sublayers instead of re-implementing it"
        );
    }

    let cli_ops_path = root.join("crates/cbx-host/src/cli_ops.rs");
    let cli_ops_prod =
        strip_production_code(&fs::read_to_string(&cli_ops_path).unwrap_or_default());
    assert!(
        cli_ops_prod.contains("pub fn run_check_update_once(")
            && cli_ops_prod.contains("pub fn run_sync_webdav_once("),
        "headless CLI flows must live in `crates/cbx-host/src/cli_ops.rs`"
    );
    let startup_prod = strip_production_code(
        &fs::read_to_string(root.join("crates/cbx-ui-shell/src/startup.rs")).unwrap_or_default(),
    );
    assert!(
        startup_prod.contains("pub fn run_ui_binary(")
            && startup_prod.contains("fn dispatch_early_cli_modes(")
            && !startup_prod.contains("ui_worker")
            && !startup_prod.contains("thin_daemon"),
        "GPUI boot and early CLI dispatch must live in `cbx-ui-shell::startup` with no worker or daemon hand-off"
    );

    let smoke_prod = strip_production_code(
        &fs::read_to_string(root.join("crates/cbx-ui-shell/src/smoke.rs")).unwrap_or_default(),
    );
    assert!(
        smoke_prod.contains("pub fn parse_smoke_launch_config(")
            && smoke_prod.contains("pub fn run_smoke_test(")
            && smoke_prod.contains("pub fn smoke_test_event(")
            && smoke_prod.contains("pub fn smoke_window_options("),
        "native smoke-test flow must live in `cbx-ui-shell::smoke`"
    );
}

/// Only the host links the data and service layers; the UI reaches them through `cbx-client`
/// ports. The layers themselves keep their own documented edges (engine -> storage/sync,
/// sync -> storage).
#[test]
fn only_the_host_depends_on_engine_storage_sync_ocr_and_updater() {
    const HOST_ONLY: [&str; 5] = [
        "cbx-engine",
        "cbx-storage",
        "cbx-sync",
        "cbx-ocr",
        "cbx-updater",
    ];
    let root = workspace_root();
    for member in parse_workspace_members(&root) {
        let manifest = parse_crate_manifest(&root.join(&member));
        let name = manifest.name.as_str();
        if name == "cbx-host" || HOST_ONLY.contains(&name) {
            continue;
        }
        for dep in HOST_ONLY {
            assert!(
                !manifest.all_deps.contains(dep),
                "crate `{name}` must not depend on host-only crate `{dep}`; go through cbx-host"
            );
        }
    }
}
