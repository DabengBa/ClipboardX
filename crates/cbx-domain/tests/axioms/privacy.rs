//! Vault session gate, guarded secret clipboard channels, disk budget / log cap / WAL limits,
//! and prohibition of using `cas_thumb_bytes()` as a pseudo synchronization barrier.

use std::fs;

use crate::{
    collect_rs_files, extract_balanced_fn_body, strip_production_code,
    strip_rust_comments_and_strings, workspace_root,
};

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
    let right_pane = fs::read_to_string(root.join("crates/cbx-ui-history/src/right_pane.rs"))
        .unwrap_or_default();
    assert!(
        right_pane.contains("load_vault_secret_passive("),
        "TOTP UI render path must use load_vault_secret_passive so countdown repaints never renew vault timeout"
    );

    let right_pane_prod = strip_production_code(&right_pane);
    for fn_name in [
        "fn copy_vault_username_by_id(",
        "fn copy_vault_password_by_id(",
        "fn copy_vault_totp_by_id(",
    ] {
        let fn_body = extract_balanced_fn_body(&right_pane_prod, fn_name);
        assert!(
            fn_body.is_some(),
            "expected `{fn_name}` in production right_pane.rs"
        );
        if let Some(body) = fn_body {
            assert!(
                body.contains("write_vault_secret_to_clipboard("),
                "`{fn_name}` must write secrets via write_vault_secret_to_clipboard"
            );
            assert!(
                !body.contains("write_clipboard_with_copy_cue("),
                "`{fn_name}` must never use unmarked standard write_clipboard_with_copy_cue"
            );
        }
    }

    let autofill = fs::read_to_string(
        root.join("crates/platform/cbx-platform-shared/src/clipboard/autofill.rs"),
    )
    .unwrap_or_default();
    let autofill_prod = strip_production_code(&autofill);
    assert!(
        autofill_prod.contains("fn write_confidential_text(")
            && autofill_prod.contains("write_and_paste(&secret.password)")
            && autofill_prod.contains("write_and_paste(&secret.username)")
            && autofill_prod.contains("guard.write(value, write)")
            && autofill_prod.contains("driver.write_confidential_text(text, expected)"),
        "all autofill credential writes (password and username) must route through AutofillTargetDriver::write_confidential_text"
    );
    let autofill_fn_body =
        extract_balanced_fn_body(&autofill_prod, "pub fn execute_secret_autofill_guarded(")
            .unwrap_or_default();
    assert!(
        !autofill_fn_body.is_empty() && !autofill_fn_body.contains("write_clipboard("),
        "execute_secret_autofill must never write vault credentials through unmarked write_clipboard"
    );
}

#[test]
fn disk_budget_log_cap_migration_exclusions_and_sqlite_wal_limit_enforced() {
    let root = workspace_root();

    let logging_src =
        fs::read_to_string(root.join("crates/cbx-host/src/logging.rs")).unwrap_or_default();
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

    let migration_src = fs::read_to_string(root.join("crates/cbx-config/src/storage_migration.rs"))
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
        fs::read_to_string(root.join("crates/cbx-host/src/runtime/mod.rs")).unwrap_or_default();
    let bg_workers =
        fs::read_to_string(root.join("crates/cbx-host/src/host/background_workers.rs"))
            .unwrap_or_default();
    assert!(
        runtime_mod.contains("prune_stale_updates_dir")
            && bg_workers.contains("prune_stale_updates_dir")
            && bg_workers.contains("prune_inactive_logs_to_budget"),
        "runtime startup and maintenance workers must prune stale updates and inactive oversized logs"
    );
}

#[test]
fn production_app_forbids_cas_thumb_bytes_as_sync_barrier() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/cbx-app/src"), &mut files);
    collect_rs_files(&root.join("crates/cbx-ui-core/src"), &mut files);
    collect_rs_files(&root.join("crates/cbx-ui-vault/src"), &mut files);
    collect_rs_files(&root.join("crates/cbx-ui-history/src"), &mut files);
    collect_rs_files(&root.join("crates/cbx-ui-settings/src"), &mut files);
    collect_rs_files(&root.join("crates/cbx-ui-shell/src"), &mut files);
    collect_rs_files(&root.join("crates/cbx-host/src"), &mut files);

    for file in files {
        let rel = file
            .strip_prefix(&root)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        if rel.ends_with("/runtime/services.rs") {
            continue;
        }
        let prod_code = strip_production_code(&fs::read_to_string(&file).unwrap_or_default());
        assert!(
            !prod_code.contains("cas_thumb_bytes("),
            "production code `{rel}` must never call `cas_thumb_bytes()` as a synchronization barrier; use `engine.sync_barrier()` instead"
        );
    }
}

#[test]
fn ui_crates_forbid_production_sync_barrier() {
    let root = workspace_root();
    let mut files = Vec::new();
    for ui_dir in [
        "crates/cbx-ui-primitives/src",
        "crates/cbx-ui-core/src",
        "crates/cbx-ui-vault/src",
        "crates/cbx-ui-history/src",
        "crates/cbx-ui-settings/src",
        "crates/cbx-ui-shell/src",
    ] {
        collect_rs_files(&root.join(ui_dir), &mut files);
    }

    for file in files {
        let rel = file
            .strip_prefix(&root)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        if rel.contains("headless_") || rel.ends_with("/test_hooks.rs") {
            continue;
        }
        let prod_code = strip_production_code(&fs::read_to_string(&file).unwrap_or_default());
        assert!(
            !prod_code.contains(".sync_barrier("),
            "UI production code `{rel}` must never block on `sync_barrier()`; use single-flight asynchronous `execute_query` instead"
        );
    }
}

#[test]
fn destructive_audit_invariants_lock_archive_gates_relaunch_and_compositor_caps() {
    let root = workspace_root();

    // 1. Retired premature-relaunch, blind-7z extraction, and dual-process symbols stay zero-hit.
    let mut all_crate_files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut all_crate_files);
    let retired_symbols = [
        "spawn_relaunch_process",
        "AppliedManualRestartRequired",
        "extract_7z_via_system_tool",
        "WorkerIpcClient",
        "PipeRpcHostClient",
        "run_thin_daemon",
        "bootstrap_ui_worker",
        "UI_WORKER_CLI_FLAG",
        "is_ephemeral_ui_worker",
        "export_unlocked_dek",
        "export_vault_dek",
        "restore_unlocked_session_with_dek",
        "restore_vault_dek",
        "VaultSyncHooks",
        "set_session_lifecycle_hooks",
        "QueryVaultDek",
    ];
    for file in &all_crate_files {
        if file.ends_with("tests/axioms/privacy.rs") {
            continue;
        }
        let code = strip_rust_comments_and_strings(&fs::read_to_string(file).unwrap_or_default());
        for sym in retired_symbols {
            assert!(
                !code.contains(sym),
                "retired fragile symbol {sym} reappeared in {:?}",
                file
            );
        }
        assert!(
            !code.contains("UpdateApplyOutcome::Relaunched"),
            "retired UpdateApplyOutcome::Relaunched variant reappeared in {:?}",
            file
        );
    }

    // 3. Pre-extraction archive gates & strict 0o0777 executable permission mask.
    assert!(
        root.join("crates/cbx-ocr/src/archive_gate.rs").is_file(),
        "cbx-ocr pre-extraction archive manifest gate module must exist"
    );
    let ocr_installer =
        fs::read_to_string(root.join("crates/cbx-ocr/src/installer.rs")).unwrap_or_default();
    assert!(
        ocr_installer.contains("verify_and_extract_7z_archive("),
        "cbx-ocr installer must route .7z extraction through verify_and_extract_7z_archive"
    );
    let macos_verify =
        fs::read_to_string(root.join("crates/cbx-updater/src/macos_verify.rs")).unwrap_or_default();
    let macos_verify_prod = strip_production_code(&macos_verify);
    let extract_bundle_body =
        extract_balanced_fn_body(&macos_verify_prod, "pub(crate) fn extract_bundle_archive(")
            .unwrap_or_default();
    assert!(
        extract_bundle_body.contains("preflight_audit_bundle_zip_archive("),
        "macos_verify::extract_bundle_archive must run preflight_audit_bundle_zip_archive before invoking ditto"
    );
    let updater_installer =
        fs::read_to_string(root.join("crates/cbx-updater/src/installer.rs")).unwrap_or_default();
    let updater_installer_prod = strip_production_code(&updater_installer);
    let perm_body =
        extract_balanced_fn_body(&updater_installer_prod, "fn ensure_executable_permissions(")
            .unwrap_or_default();
    assert!(
        perm_body.contains("0o0777") && !perm_body.contains("0o7777"),
        "ensure_executable_permissions must mask Unix mode strictly with 0o0777 (stripping setuid/setgid/sticky)"
    );

    // 4. GNOME Shell extension must cap Mutter transfer_async and trim UTF-8 on codepoint boundaries.
    let gnome_ext = fs::read_to_string(
        root.join("crates/platform/cbx-platform-linux/src/ffi/gnome_extension.rs"),
    )
    .unwrap_or_default();
    assert!(
        gnome_ext.contains("transferCap")
            && gnome_ext.contains("trimUtf8Subarray(")
            && !gnome_ext.contains("mimeType,\n                    -1,"),
        "GNOME Shell companion bridge must enforce bounded Mutter transfer_async(transferCap) and UTF-8 boundary trimming"
    );

    // 5. --check-update-once fail-closed read-only config & Clean-Room post-lock-release relaunch.
    let cli_ops =
        fs::read_to_string(root.join("crates/cbx-host/src/cli_ops.rs")).unwrap_or_default();
    let cli_ops_prod = strip_production_code(&cli_ops);
    let check_once_body =
        extract_balanced_fn_body(&cli_ops_prod, "fn run_check_update_once(").unwrap_or_default();
    assert!(
        check_once_body.contains("load_existing_readonly_for_os(")
            && !check_once_body.contains("unwrap_or_default"),
        "run_check_update_once must fail closed via load_existing_readonly_for_os without unwrap_or_default"
    );
    let launch_src =
        fs::read_to_string(root.join("crates/cbx-host/src/launch.rs")).unwrap_or_default();
    let launch_prod = strip_production_code(&launch_src);
    let relaunch_body =
        extract_balanced_fn_body(&launch_prod, "pub fn relaunch_if_requested(").unwrap_or_default();
    assert!(
        relaunch_body.contains("configure_external_child_command("),
        "relaunch_if_requested must sanitize inherited AppImage/bundle loader env via configure_external_child_command"
    );
}

/// The vault DEK never leaves `cbx-storage`'s `VaultStore` session: no other crate names the raw
/// 32-byte DEK type, and no public `VaultStore` method takes or returns it.
#[test]
fn vault_dek_never_leaves_the_storage_session() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut files);
    for file in &files {
        let rel = file
            .strip_prefix(&root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        if rel.starts_with("crates/cbx-storage/") || rel.contains("/tests/") {
            continue;
        }
        let code = strip_rust_comments_and_strings(&strip_production_code(
            &fs::read_to_string(file).unwrap_or_default(),
        ));
        assert!(
            !code.contains("DEK_LEN") && !code.contains("Zeroizing<[u8; 32]>"),
            "`{rel}` must not handle a raw vault DEK; only cbx-storage's VaultStore session holds it"
        );
    }

    let vault = strip_rust_comments_and_strings(&strip_production_code(
        &fs::read_to_string(root.join("crates/cbx-storage/src/vault.rs")).unwrap_or_default(),
    ));
    let mut rest = vault.as_str();
    while let Some(pos) = rest.find("    pub fn ") {
        let sig_end = rest[pos..].find('{').map_or(rest.len(), |e| pos + e);
        let signature = &rest[pos..sig_end];
        assert!(
            !signature.contains("DEK_LEN") && !signature.contains("[u8; 32]"),
            "public VaultStore API must never take or return the DEK: {}",
            signature.trim()
        );
        rest = &rest[sig_end..];
    }
}
