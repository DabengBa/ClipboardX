//! Vault session gate, guarded secret clipboard channels, disk budget / log cap / WAL limits,
//! and prohibition of using `cas_thumb_bytes()` as a pseudo synchronization barrier.

use std::fs;

use crate::{collect_rs_files, strip_production_code, workspace_root};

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

#[test]
fn production_app_forbids_cas_thumb_bytes_as_sync_barrier() {
    let root = workspace_root();
    let app_src = root.join("crates/cbx-app/src");
    let mut files = Vec::new();
    collect_rs_files(&app_src, &mut files);

    for file in files {
        let rel = file
            .strip_prefix(&app_src)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        if rel == "runtime/services.rs" {
            continue;
        }
        let prod_code = strip_production_code(&fs::read_to_string(&file).unwrap_or_default());
        assert!(
            !prod_code.contains("cas_thumb_bytes("),
            "production code `{rel}` must never call `cas_thumb_bytes()` as a synchronization barrier; use `engine.sync_barrier()` instead"
        );
    }
}
