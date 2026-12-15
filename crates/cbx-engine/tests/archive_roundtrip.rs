//! Encrypted `.cbx` archive roundtrip integration test verifying zero plaintext leakage
//! on disk and idempotent history, group, and vault restoration.

use std::fs;
use std::sync::Arc;

use cbx_engine::{CbxArchive, ClipboardService, VaultService};
use cbx_model::{
    AppConfig, CapturedClipboardEvent, ClipboardPayload, FilterTab, SecretStore, StorageError,
    VaultEntryDraft,
};
use cbx_storage::BlobStore;
use cbx_storage::{HistoryStore, VaultStore};
use zeroize::Zeroizing;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct StubSecretStore;

impl SecretStore for StubSecretStore {
    fn get_or_create_master_key(&self) -> Result<Zeroizing<Vec<u8>>, StorageError> {
        Ok(Zeroizing::new(vec![0x11; 32]))
    }

    fn save_vault_trusted_dek(&self, _: &[u8]) -> Result<(), StorageError> {
        Ok(())
    }

    fn load_vault_trusted_dek(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError> {
        Ok(None)
    }

    fn clear_vault_trusted_dek(&self) -> Result<(), StorageError> {
        Ok(())
    }
}

fn temp_dir(name: &str) -> Result<std::path::PathBuf, std::io::Error> {
    let dir = std::env::temp_dir().join(format!(
        "cbx_archive_test_{}_{name}_{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[test]
fn encrypted_cbx_archive_roundtrip_preserves_history_groups_and_vault_without_plaintext_leak()
-> TestResult {
    let dir = temp_dir("roundtrip")?;
    let src_dir = dir.join("src");
    let dst_dir = dir.join("dst");
    let cbx_path = dir.join("backup.cbx");

    let src_blobs = BlobStore::new(src_dir.join("blobs"))?;
    let src_history = HistoryStore::open(&src_dir.join("history.db"), Arc::new(src_blobs))?;
    let src_svc = ClipboardService::new(src_history.clone());

    let gid = src_svc.create_group("DesignTokens")?;
    let cfg = AppConfig::default();
    let clip_secret = "SecretArchiveContent#9988";
    let clip_id = src_svc
        .ingest_event(
            CapturedClipboardEvent {
                payload: ClipboardPayload::Text {
                    plain: clip_secret.to_owned(),
                },
                native_formats: Vec::new(),
                source_app_name: Some("Editor".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 123_456,
            },
            &cfg,
        )?
        .ok_or("expected ingested clip id")?;
    src_svc.toggle_pin(clip_id)?;
    src_svc.update_alias(clip_id, "Brand Color")?;
    src_svc.assign_group(clip_id, Some(gid))?;

    let src_vault = VaultService::new(
        VaultStore::new(src_dir.join("vault.db")),
        Arc::new(StubSecretStore),
    );
    src_vault.init_with_passphrase(b"vault-pass-1", false)?;
    let vault_secret = "VaultPassword!Archive77";
    src_vault.create_entry(&VaultEntryDraft::basic(
        "GitLab Corp",
        "guo@corp.local",
        vault_secret,
        "Internal git",
        true,
    ))?;

    let export_stats = CbxArchive::export_to_path(
        &cbx_path,
        &src_history,
        Some(&src_vault),
        Some(b"export-pass-2026"),
    )?;
    assert!(export_stats.encrypted);
    assert_eq!(export_stats.history_exported, 1);
    assert_eq!(export_stats.groups_exported, 1);
    assert_eq!(export_stats.vault_exported, 1);

    // Raw .cbx bytes must not expose history or vault plaintext.
    let raw_zip = fs::read(&cbx_path)?;
    assert!(
        !raw_zip
            .windows(clip_secret.len())
            .any(|w| w == clip_secret.as_bytes())
    );
    assert!(
        !raw_zip
            .windows(vault_secret.len())
            .any(|w| w == vault_secret.as_bytes())
    );

    // Target store setup.
    let dst_blobs = BlobStore::new(dst_dir.join("blobs"))?;
    let dst_history = HistoryStore::open(&dst_dir.join("history.db"), Arc::new(dst_blobs))?;
    let dst_vault = VaultService::new(
        VaultStore::new(dst_dir.join("vault.db")),
        Arc::new(StubSecretStore),
    );
    dst_vault.init_with_passphrase(b"vault-pass-2", false)?;

    // Wrong passphrase must fail.
    assert!(
        CbxArchive::import_from_path(&cbx_path, &dst_history, Some(&dst_vault), Some(b"wrong"))
            .is_err()
    );

    // Correct passphrase imports everything cleanly.
    let import_stats = CbxArchive::import_from_path(
        &cbx_path,
        &dst_history,
        Some(&dst_vault),
        Some(b"export-pass-2026"),
    )?;
    assert_eq!(import_stats.history_imported, 1);
    assert_eq!(import_stats.groups_created, 1);
    assert_eq!(import_stats.vault_imported, 1);

    let dst_svc = ClipboardService::new(dst_history.clone());
    let imported_items = dst_svc.query_summaries(FilterTab::Favorites, None, "", true, 10)?;
    assert_eq!(imported_items.len(), 1);
    assert_eq!(imported_items[0].alias, "Brand Color");
    assert!(imported_items[0].group_id.is_some());

    let imported_vault = dst_vault.list_row_metas("GitLab")?;
    assert_eq!(imported_vault.len(), 1);
    let imported_detail = dst_vault.get_secret_detail(imported_vault[0].id)?;
    assert_eq!(imported_detail.password, vault_secret);

    // Re-importing the same package skips duplicates cleanly.
    let second_import = CbxArchive::import_from_path(
        &cbx_path,
        &dst_history,
        Some(&dst_vault),
        Some(b"export-pass-2026"),
    )?;
    assert_eq!(second_import.history_imported, 0);
    assert_eq!(second_import.history_skipped_duplicates, 1);
    assert_eq!(second_import.vault_imported, 0);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
