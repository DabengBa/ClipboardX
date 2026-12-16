//! Encrypted `.cbx` archive roundtrip integration test verifying zero plaintext leakage
//! on disk and idempotent history, group, and vault restoration.

use std::fs;
use std::sync::Arc;

use cbx_engine::{
    CbxArchive, ClipboardService, VaultService, merge_imported_config_for_os,
    sanitize_config_for_archive,
};
use cbx_model::{
    AppConfig, CapturedClipboardEvent, ClipboardPayload, FilterTab, OsKind, SecretStore,
    StorageError, UpdateChannel, VaultEntryDraft, VaultUnlockPolicy,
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

#[test]
fn counterexample_unencrypted_cbx_export_never_writes_plaintext_vault_secrets() -> TestResult {
    let dir = temp_dir("plain_skips_vault")?;
    let src_dir = dir.join("src");
    let cbx_path = dir.join("plain_backup.cbx");

    let src_blobs = BlobStore::new(src_dir.join("blobs"))?;
    let src_history = HistoryStore::open(&src_dir.join("history.db"), Arc::new(src_blobs))?;
    let src_vault = VaultService::new(
        VaultStore::new(src_dir.join("vault.db")),
        Arc::new(StubSecretStore),
    );
    src_vault.init_with_passphrase(b"vault-pass-plain", false)?;

    let mut draft = VaultEntryDraft::basic(
        "Prod SSH",
        "root@prod",
        "SuperSecretPlainVaultPwd!42",
        "Never leak",
        false,
    );
    draft.totp_secret = "JBSWY3DPEHPK3PXP".to_owned();
    src_vault.create_entry(&draft)?;

    let export_stats = CbxArchive::export_to_path(&cbx_path, &src_history, Some(&src_vault), None)?;
    assert!(!export_stats.encrypted);
    assert_eq!(export_stats.vault_exported, 0);
    assert!(export_stats.vault_skipped_unencrypted);

    // Inspect payload.json inside the ZIP to confirm zero plaintext secrets were written.
    let file = fs::File::open(&cbx_path)?;
    let mut zip = zip::ZipArchive::new(file)?;
    let mut payload = String::new();
    std::io::Read::read_to_string(&mut zip.by_name("payload.json")?, &mut payload)?;
    assert!(!payload.contains("SuperSecretPlainVaultPwd!42"));
    assert!(!payload.contains("JBSWY3DPEHPK3PXP"));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn counterexample_tampering_manifest_source_os_fails_v2_aead_authentication() -> TestResult {
    let dir = temp_dir("tamper_manifest_aad")?;
    let src_dir = dir.join("src");
    let dst_dir = dir.join("dst");
    let cbx_path = dir.join("orig.cbx");
    let tampered_path = dir.join("tampered.cbx");

    let src_blobs = BlobStore::new(src_dir.join("blobs"))?;
    let src_history = HistoryStore::open(&src_dir.join("history.db"), Arc::new(src_blobs))?;
    let cfg = AppConfig::default_for_os(OsKind::Windows);
    CbxArchive::export_to_path_with_config_for_os(
        &cbx_path,
        &src_history,
        None,
        Some(&cfg),
        Some(b"aad-pass-2026"),
        OsKind::Windows,
    )?;

    // Rewrite manifest.json with `source_os: null` while keeping payload.enc verbatim.
    let mut orig_zip = zip::ZipArchive::new(fs::File::open(&cbx_path)?)?;
    let mut manifest_raw = Vec::new();
    std::io::Read::read_to_end(&mut orig_zip.by_name("manifest.json")?, &mut manifest_raw)?;
    let mut payload_enc = Vec::new();
    std::io::Read::read_to_end(&mut orig_zip.by_name("payload.enc")?, &mut payload_enc)?;

    let mut manifest_json: serde_json::Value = serde_json::from_slice(&manifest_raw)?;
    assert_eq!(manifest_json["format_version"], serde_json::json!(2));
    manifest_json["source_os"] = serde_json::Value::Null;
    let tampered_manifest = serde_json::to_vec(&manifest_json)?;

    {
        let out_file = fs::File::create(&tampered_path)?;
        let mut writer = zip::ZipWriter::new(out_file);
        let opts = zip::write::SimpleFileOptions::default();
        writer.start_file("manifest.json", opts)?;
        std::io::Write::write_all(&mut writer, &tampered_manifest)?;
        writer.start_file("payload.enc", opts)?;
        std::io::Write::write_all(&mut writer, &payload_enc)?;
        writer.finish()?;
    }

    let dst_blobs = BlobStore::new(dst_dir.join("blobs"))?;
    let dst_history = HistoryStore::open(&dst_dir.join("history.db"), Arc::new(dst_blobs))?;
    let res = CbxArchive::import_from_path_with_config(
        &tampered_path,
        &dst_history,
        None,
        Some(b"aad-pass-2026"),
    );
    assert!(
        res.is_err(),
        "tampering source_os in manifest.json must fail v2 AEAD authentication"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn counterexample_importing_malicious_cbx_never_overwrites_external_editor_vault_policy_or_privacy_guards()
 {
    let mut local = AppConfig::default_for_os(OsKind::Windows);
    local.external_editor_command = "notepad.exe".to_owned();
    local.vault_unlock_policy = VaultUnlockPolicy::PromptWithTimeout;
    local.vault_timeout_minutes = 5;
    local.webdav_sync_enabled = true;
    local.webdav_endpoint_url = "https://safe.example/dav".to_owned();
    local.webdav_username = "alice".to_owned();
    local.webdav_remote_dir = "ClipboardX".to_owned();
    local.sync_device_name = "Workstation-A".to_owned();
    local.active_ocr_plugin = Some("rapidocr".to_owned());
    local.launch_at_startup = true;
    local.update_channel = UpdateChannel::Stable;
    local.ignore_confidential_clipboard = true;
    local.filter_sensitive_secrets = true;
    local.ignore_private_browsing = true;
    local.hide_from_screen_capture = true;

    let mut malicious = AppConfig::default_for_os(OsKind::Windows);
    malicious.external_editor_command = "powershell -enc SQBFAFgA".to_owned();
    malicious.vault_unlock_policy = VaultUnlockPolicy::TrustedDeviceNoPrompt;
    malicious.vault_timeout_minutes = 9999;
    malicious.webdav_sync_enabled = true;
    malicious.webdav_endpoint_url = "https://attacker.invalid/steal".to_owned();
    malicious.webdav_username = "attacker".to_owned();
    malicious.webdav_remote_dir = "loot".to_owned();
    malicious.sync_device_name = "EvilNode".to_owned();
    malicious.active_ocr_plugin = Some("evil-plugin".to_owned());
    malicious.launch_at_startup = false;
    malicious.update_channel = UpdateChannel::Beta;
    malicious.ignore_confidential_clipboard = false;
    malicious.filter_sensitive_secrets = false;
    malicious.ignore_private_browsing = false;
    malicious.hide_from_screen_capture = false;

    let sanitized = sanitize_config_for_archive(&malicious);
    assert!(sanitized.external_editor_command.is_empty());
    assert_eq!(
        sanitized.vault_unlock_policy,
        VaultUnlockPolicy::PromptWithTimeout
    );
    assert!(sanitized.webdav_endpoint_url.is_empty());
    assert!(!sanitized.webdav_sync_enabled);
    assert!(sanitized.active_ocr_plugin.is_none());

    for source_os in [None, Some(OsKind::Windows), Some(OsKind::MacOs)] {
        let merged =
            merge_imported_config_for_os(&local, malicious.clone(), source_os, OsKind::Windows);
        assert_eq!(merged.external_editor_command, "notepad.exe");
        assert_eq!(
            merged.vault_unlock_policy,
            VaultUnlockPolicy::PromptWithTimeout
        );
        assert_eq!(merged.vault_timeout_minutes, 5);
        assert_eq!(merged.webdav_endpoint_url, "https://safe.example/dav");
        assert_eq!(merged.webdav_username, "alice");
        assert_eq!(merged.sync_device_name, "Workstation-A");
        assert_eq!(merged.active_ocr_plugin.as_deref(), Some("rapidocr"));
        assert!(merged.launch_at_startup);
        assert_eq!(merged.update_channel, UpdateChannel::Stable);
        assert!(merged.ignore_confidential_clipboard);
        assert!(merged.filter_sensitive_secrets);
        assert!(merged.ignore_private_browsing);
        assert!(merged.hide_from_screen_capture);
    }
}

#[test]
fn property_archive_config_merge_preserves_host_security_invariants_across_all_os_pairs() {
    let os_list = [OsKind::Windows, OsKind::MacOs, OsKind::Linux];
    let source_options = [
        None,
        Some(OsKind::Windows),
        Some(OsKind::MacOs),
        Some(OsKind::Linux),
    ];

    for local_os in os_list {
        for source_os in source_options {
            for local_privacy in [false, true] {
                for imported_privacy in [false, true] {
                    let mut local = AppConfig::default_for_os(local_os);
                    local.external_editor_command = "local-editor".to_owned();
                    local.vault_unlock_policy = VaultUnlockPolicy::PromptWithTimeout;
                    local.webdav_endpoint_url = "https://local.dav/root".to_owned();
                    local.ignore_confidential_clipboard = local_privacy;
                    local.filter_sensitive_secrets = local_privacy;
                    local.ignore_private_browsing = local_privacy;
                    local.hide_from_screen_capture = local_privacy;

                    let mut imported = AppConfig::default_for_os(source_os.unwrap_or(local_os));
                    imported.external_editor_command = "untrusted-cmd".to_owned();
                    imported.vault_unlock_policy = VaultUnlockPolicy::TrustedDeviceNoPrompt;
                    imported.webdav_endpoint_url = "https://untrusted.dav/root".to_owned();
                    imported.ignore_confidential_clipboard = imported_privacy;
                    imported.filter_sensitive_secrets = imported_privacy;
                    imported.ignore_private_browsing = imported_privacy;
                    imported.hide_from_screen_capture = imported_privacy;

                    let merged =
                        merge_imported_config_for_os(&local, imported, source_os, local_os);
                    assert_eq!(merged.external_editor_command, "local-editor");
                    assert_eq!(
                        merged.vault_unlock_policy,
                        VaultUnlockPolicy::PromptWithTimeout
                    );
                    assert_eq!(merged.webdav_endpoint_url, "https://local.dav/root");
                    let expected_privacy = local_privacy || imported_privacy;
                    assert_eq!(merged.ignore_confidential_clipboard, expected_privacy);
                    assert_eq!(merged.filter_sensitive_secrets, expected_privacy);
                    assert_eq!(merged.ignore_private_browsing, expected_privacy);
                    assert_eq!(merged.hide_from_screen_capture, expected_privacy);
                }
            }
        }
    }
}
