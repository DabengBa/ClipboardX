//! Offline `.cbx` migration packager supporting plaintext ZIP export or
//! `Argon2id` + `XChaCha20-Poly1305` authenticated full-bundle encryption,
//! bounded ZIP-bomb protection, and fault-tolerant portable configuration merging.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use argon2::{Algorithm, Argon2, Params, Version};
use cbx_model::{
    AppConfig, ArchiveError, ClipItem, ClipboardXError, Group, GroupId, OsKind, VaultEntry,
    VaultEntryDraft,
};
use cbx_storage::{HistoryStore, ImportClipOptions, NewClipRecord};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::Rng;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::pinyin_index::build_pinyin_index;
use crate::text_hygiene::{
    SEARCH_TEXT_INDEX_LIMIT_BYTES, sanitize_preview_text, truncate_utf8_bytes,
};
use crate::vault_service::VaultService;

const ARCHIVE_AAD_V1: &[u8] = b"clipboardx.cbx.archive.v1";
const ARCHIVE_AAD_V2_PREFIX: &[u8] = b"clipboardx.cbx.archive.v2";
const ARCHIVE_FORMAT_VERSION_V1: u8 = 1;
const ARCHIVE_FORMAT_VERSION_V2: u8 = 2;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const KEY_LEN: usize = 32;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_PAYLOAD_BYTES: u64 = 512 * 1024 * 1024;

static ARCHIVE_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Summary counts returned after exporting a `.cbx` migration package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CbxExportStats {
    pub history_exported: usize,
    pub groups_exported: usize,
    pub vault_exported: usize,
    pub vault_skipped_unencrypted: bool,
    pub blobs_exported: usize,
    pub encrypted: bool,
    pub config_exported: bool,
}

/// Summary counts returned after importing a `.cbx` migration package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CbxImportStats {
    pub history_imported: usize,
    pub history_skipped_duplicates: usize,
    pub groups_created: usize,
    pub vault_imported: usize,
    pub encrypted: bool,
    pub config_imported: bool,
    pub source_os: Option<OsKind>,
}

/// Strips machine-specific transient window geometry, executable command hooks, security
/// unlock policies, update state, and remote sync endpoints from [`AppConfig`] before bundling
/// portable preferences into a `.cbx` archive (or after restoring them on another machine).
pub fn sanitize_config_for_archive(config: &AppConfig) -> AppConfig {
    let mut portable = config.clone();
    let defaults = AppConfig::default();
    portable.remembered_window_origin = None;
    portable.remembered_capsule_origin = None;
    portable.remembered_window_height = None;
    portable.remembered_slim_width = None;
    portable.remembered_dual_width = None;
    portable.hover_preview_height = None;
    portable.ignored_update_version = None;
    portable.external_editor_command.clear();
    portable.vault_unlock_policy = defaults.vault_unlock_policy;
    portable.vault_timeout_minutes = defaults.vault_timeout_minutes;
    portable.active_ocr_plugin = None;
    portable.launch_at_startup = defaults.launch_at_startup;
    portable.background_auto_update = defaults.background_auto_update;
    portable.update_channel = defaults.update_channel;
    portable.webdav_sync_enabled = false;
    portable.webdav_endpoint_url.clear();
    portable.webdav_username.clear();
    portable.webdav_remote_dir = defaults.webdav_remote_dir;
    portable.sync_device_name.clear();
    portable
}

/// Merges portable [`AppConfig`] preferences restored from a `.cbx` archive into `local`
/// while preserving machine-specific window geometry, local security/execution policies,
/// remote sync endpoints, already-enabled privacy protections, and incompatible cross-OS
/// global hotkeys.
pub fn merge_imported_config_for_os(
    local: &AppConfig,
    imported: AppConfig,
    archive_source_os: Option<OsKind>,
    local_os: OsKind,
) -> AppConfig {
    let mut merged = sanitize_config_for_archive(&imported);
    merged.remembered_window_origin = local.remembered_window_origin;
    merged.remembered_capsule_origin = local.remembered_capsule_origin;
    merged.remembered_window_height = local.remembered_window_height;
    merged.remembered_slim_width = local.remembered_slim_width;
    merged.remembered_dual_width = local.remembered_dual_width;
    merged.hover_preview_height = local.hover_preview_height;
    merged.ignored_update_version = local.ignored_update_version.clone();
    merged.external_editor_command = local.external_editor_command.clone();
    merged.vault_unlock_policy = local.vault_unlock_policy;
    merged.vault_timeout_minutes = local.vault_timeout_minutes;
    merged.active_ocr_plugin = local.active_ocr_plugin.clone();
    merged.launch_at_startup = local.launch_at_startup;
    merged.background_auto_update = local.background_auto_update;
    merged.update_channel = local.update_channel;
    merged.webdav_sync_enabled = local.webdav_sync_enabled;
    merged.webdav_endpoint_url = local.webdav_endpoint_url.clone();
    merged.webdav_username = local.webdav_username.clone();
    merged.webdav_remote_dir = local.webdav_remote_dir.clone();
    merged.sync_device_name = local.sync_device_name.clone();

    // Never allow an imported archive to silently weaken locally enabled privacy guards.
    merged.ignore_confidential_clipboard =
        local.ignore_confidential_clipboard || merged.ignore_confidential_clipboard;
    merged.filter_sensitive_secrets =
        local.filter_sensitive_secrets || merged.filter_sensitive_secrets;
    merged.ignore_private_browsing =
        local.ignore_private_browsing || merged.ignore_private_browsing;
    merged.hide_from_screen_capture =
        local.hide_from_screen_capture || merged.hide_from_screen_capture;

    let is_cross_os = matches!(archive_source_os, Some(src) if src != local_os);
    if is_cross_os {
        merged.toggle_hotkey = local.toggle_hotkey.clone();
        merged.compact_hotkey = local.compact_hotkey.clone();
        merged.pause_hotkey = local.pause_hotkey.clone();
        merged.queue_paste_hotkey = local.queue_paste_hotkey.clone();
        return merged;
    }

    if !is_hotkey_compatible_with_os(&merged.toggle_hotkey, local_os, true) {
        merged.toggle_hotkey = local.toggle_hotkey.clone();
    }
    if !is_hotkey_compatible_with_os(&merged.compact_hotkey, local_os, false) {
        merged.compact_hotkey = local.compact_hotkey.clone();
    }
    if !is_hotkey_compatible_with_os(&merged.pause_hotkey, local_os, false) {
        merged.pause_hotkey = local.pause_hotkey.clone();
    }
    if !is_hotkey_compatible_with_os(&merged.queue_paste_hotkey, local_os, false) {
        merged.queue_paste_hotkey = local.queue_paste_hotkey.clone();
    }

    merged
}

fn is_hotkey_compatible_with_os(hotkey: &str, local_os: OsKind, is_toggle_slot: bool) -> bool {
    let trimmed = hotkey.trim();
    if trimmed.is_empty() {
        return false;
    }

    let tokens: Vec<String> = trimmed
        .split('+')
        .map(|part| part.trim().to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect();
    if tokens.is_empty() {
        return false;
    }

    match local_os {
        OsKind::MacOs => {
            if tokens
                .iter()
                .any(|t| matches!(t.as_str(), "win" | "windows" | "super" | "meta"))
            {
                return false;
            }
            // Legacy archives without `source_os` exported from Windows/Linux carry default `Alt+V`,
            // which produces a dead/special character (`√`) on macOS instead of invoking the panel.
            if is_toggle_slot && tokens.as_slice() == ["alt", "v"] {
                return false;
            }
            true
        }
        OsKind::Windows | OsKind::Linux => !tokens
            .iter()
            .any(|t| matches!(t.as_str(), "cmd" | "command" | "opt" | "option")),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CbxManifest {
    format_version: u8,
    created_at_ms: i64,
    encrypted: bool,
    history_count: usize,
    group_count: usize,
    vault_count: usize,
    #[serde(default)]
    includes_config: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_os: Option<String>,
    salt_hex: Option<String>,
    nonce_hex: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CbxBundle {
    groups: Vec<Group>,
    history_items: Vec<ClipItem>,
    vault_entries: Vec<VaultEntry>,
    blobs_raw: BTreeMap<String, Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    app_config: Option<serde_json::Value>,
}

/// Offline `.cbx` migration packager supporting plaintext ZIP export or
/// `Argon2id + XChaCha20-Poly1305` authenticated full-bundle encryption.
pub struct CbxArchive;

impl CbxArchive {
    /// Exports history, groups, decrypted blobs (re-sealed cleanly), and optional unlocked vault entries.
    pub fn export_to_path(
        output_path: &Path,
        history: &HistoryStore,
        vault: Option<&VaultService>,
        passphrase: Option<&[u8]>,
    ) -> Result<CbxExportStats, ClipboardXError> {
        Self::export_to_path_with_config(output_path, history, vault, None, passphrase)
    }

    /// Exports history, groups, decrypted blobs, optional unlocked vault entries, and optional
    /// portable non-sensitive [`AppConfig`] preferences (with machine-local window coordinates
    /// and `ignored_update_version` stripped).
    pub fn export_to_path_with_config(
        output_path: &Path,
        history: &HistoryStore,
        vault: Option<&VaultService>,
        config: Option<&AppConfig>,
        passphrase: Option<&[u8]>,
    ) -> Result<CbxExportStats, ClipboardXError> {
        Self::export_to_path_with_config_for_os(
            output_path,
            history,
            vault,
            config,
            passphrase,
            OsKind::from_std_env(),
        )
    }

    /// Exports an archive tagged with an explicit `source_os` identifier in `manifest.json`.
    pub fn export_to_path_with_config_for_os(
        output_path: &Path,
        history: &HistoryStore,
        vault: Option<&VaultService>,
        config: Option<&AppConfig>,
        passphrase: Option<&[u8]>,
        source_os: OsKind,
    ) -> Result<CbxExportStats, ClipboardXError> {
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| ArchiveError::Io(format!("create backup dir failed: {err}")))?;
        }

        let groups = history.list_groups()?;
        let history_items = history.export_all_items()?;

        let mut blobs_raw = BTreeMap::new();
        for item in &history_items {
            for hash in [item.blob_ref.as_deref(), item.summary.thumb_ref.as_deref()]
                .into_iter()
                .flatten()
            {
                if !blobs_raw.contains_key(hash)
                    && let Ok(bytes) = history.blobs().get_bytes(hash)
                {
                    blobs_raw.insert(hash.to_owned(), bytes);
                }
            }
        }

        let (vault_entries, vault_skipped_unencrypted) = if let Some(v) = vault {
            if passphrase.is_some() {
                (v.export_all_entries().unwrap_or_default(), false)
            } else {
                let has_entries = !v.export_all_entries().unwrap_or_default().is_empty();
                (Vec::new(), has_entries)
            }
        } else {
            (Vec::new(), false)
        };

        let app_config = match config {
            Some(cfg) => {
                let portable = sanitize_config_for_archive(cfg);
                Some(serde_json::to_value(&portable).map_err(|err| {
                    ArchiveError::InvalidFormat(format!("serialize portable config failed: {err}"))
                })?)
            }
            None => None,
        };
        let config_exported = app_config.is_some();

        let bundle = CbxBundle {
            groups,
            history_items,
            vault_entries,
            blobs_raw,
            app_config,
        };

        let stats = CbxExportStats {
            history_exported: bundle.history_items.len(),
            groups_exported: bundle.groups.len(),
            vault_exported: bundle.vault_entries.len(),
            vault_skipped_unencrypted,
            blobs_exported: bundle.blobs_raw.len(),
            encrypted: passphrase.is_some(),
            config_exported,
        };

        let bundle_json = Zeroizing::new(serde_json::to_vec(&bundle).map_err(|err| {
            ArchiveError::InvalidFormat(format!("serialize bundle failed: {err}"))
        })?);

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        let (manifest, encrypted_payload) = if let Some(pass) = passphrase {
            if pass.len() < 4 {
                return Err(ArchiveError::InvalidFormat(
                    "archive passphrase must be at least 4 bytes".to_owned(),
                )
                .into());
            }
            let mut salt = [0u8; SALT_LEN];
            rand::rng().fill_bytes(&mut salt);
            let mut nonce_bytes = [0u8; NONCE_LEN];
            rand::rng().fill_bytes(&mut nonce_bytes);

            let m = CbxManifest {
                format_version: ARCHIVE_FORMAT_VERSION_V2,
                created_at_ms: now_ms,
                encrypted: true,
                history_count: stats.history_exported,
                group_count: stats.groups_exported,
                vault_count: stats.vault_exported,
                includes_config: config_exported,
                source_os: Some(source_os.as_code().to_owned()),
                salt_hex: Some(hex::encode(salt)),
                nonce_hex: Some(hex::encode(nonce_bytes)),
            };
            let aad = build_archive_v2_aad(&m);
            let key = derive_archive_key(pass, &salt)?;
            let cipher = XChaCha20Poly1305::new((&*key).into());
            let ciphertext = cipher
                .encrypt(
                    &XNonce::from(nonce_bytes),
                    Payload {
                        msg: &bundle_json,
                        aad: &aad,
                    },
                )
                .map_err(|err| {
                    ArchiveError::InvalidFormat(format!("encrypt archive failed: {err}"))
                })?;

            (m, Some(ciphertext))
        } else {
            let m = CbxManifest {
                format_version: ARCHIVE_FORMAT_VERSION_V2,
                created_at_ms: now_ms,
                encrypted: false,
                history_count: stats.history_exported,
                group_count: stats.groups_exported,
                vault_count: stats.vault_exported,
                includes_config: config_exported,
                source_os: Some(source_os.as_code().to_owned()),
                salt_hex: None,
                nonce_hex: None,
            };
            (m, None)
        };

        let tmp_path = unique_archive_temp_path(output_path);
        let write_res = (|| -> Result<(), ArchiveError> {
            let file = File::create(&tmp_path)
                .map_err(|err| ArchiveError::Io(format!("create cbx archive failed: {err}")))?;
            let mut zip = ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

            let manifest_bytes = serde_json::to_vec_pretty(&manifest)
                .map_err(|err| ArchiveError::InvalidFormat(format!("serialize manifest: {err}")))?;
            zip.start_file("manifest.json", opts)
                .map_err(|err| ArchiveError::Io(format!("zip manifest start: {err}")))?;
            zip.write_all(&manifest_bytes)
                .map_err(|err| ArchiveError::Io(format!("zip manifest write: {err}")))?;

            if let Some(cipher_bytes) = encrypted_payload {
                zip.start_file("payload.enc", opts)
                    .map_err(|err| ArchiveError::Io(format!("zip payload start: {err}")))?;
                zip.write_all(&cipher_bytes)
                    .map_err(|err| ArchiveError::Io(format!("zip payload write: {err}")))?;
            } else {
                zip.start_file("payload.json", opts)
                    .map_err(|err| ArchiveError::Io(format!("zip payload start: {err}")))?;
                zip.write_all(&bundle_json)
                    .map_err(|err| ArchiveError::Io(format!("zip payload write: {err}")))?;
            }

            let file = zip
                .finish()
                .map_err(|err| ArchiveError::Io(format!("zip finalize failed: {err}")))?;
            file.sync_all()
                .map_err(|err| ArchiveError::Io(format!("sync cbx archive failed: {err}")))?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err.into());
        }

        if let Err(err) = fs::rename(&tmp_path, output_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(ArchiveError::Io(format!("commit cbx file failed: {err}")).into());
        }

        Ok(stats)
    }

    /// Imports an archive package idempotently into `history` (and optionally an unlocked `vault`).
    pub fn import_from_path(
        input_path: &Path,
        history: &HistoryStore,
        vault: Option<&VaultService>,
        passphrase: Option<&[u8]>,
    ) -> Result<CbxImportStats, ClipboardXError> {
        let (stats, _restored_config) =
            Self::import_from_path_with_config(input_path, history, vault, passphrase)?;
        Ok(stats)
    }

    /// Imports an archive package idempotently into `history` (and optionally an unlocked `vault`),
    /// also returning any bundled portable [`AppConfig`] preferences parsed with fault tolerance.
    /// Legacy `.cbx` archives without an embedded `app_config` cleanly return `Ok((stats, None))`.
    pub fn import_from_path_with_config(
        input_path: &Path,
        history: &HistoryStore,
        vault: Option<&VaultService>,
        passphrase: Option<&[u8]>,
    ) -> Result<(CbxImportStats, Option<AppConfig>), ClipboardXError> {
        Self::import_from_path_with_limits(
            input_path,
            history,
            vault,
            passphrase,
            MAX_MANIFEST_BYTES,
            MAX_PAYLOAD_BYTES,
        )
    }

    fn import_from_path_with_limits(
        input_path: &Path,
        history: &HistoryStore,
        vault: Option<&VaultService>,
        passphrase: Option<&[u8]>,
        max_manifest_bytes: u64,
        max_payload_bytes: u64,
    ) -> Result<(CbxImportStats, Option<AppConfig>), ClipboardXError> {
        let file = File::open(input_path)
            .map_err(|err| ArchiveError::Io(format!("open cbx archive failed: {err}")))?;
        let mut zip = ZipArchive::new(file).map_err(|err| {
            ArchiveError::InvalidFormat(format!("read zip container failed: {err}"))
        })?;

        let manifest: CbxManifest = {
            let mut mf = zip.by_name("manifest.json").map_err(|err| {
                ArchiveError::InvalidFormat(format!("missing manifest.json: {err}"))
            })?;
            if mf.size() > max_manifest_bytes {
                return Err(ArchiveError::InvalidFormat(format!(
                    "manifest.json exceeds maximum allowed size of {max_manifest_bytes} bytes"
                ))
                .into());
            }
            let raw = read_zip_entry_bounded(&mut mf, "manifest.json", max_manifest_bytes)?;
            serde_json::from_slice(&raw)
                .map_err(|err| ArchiveError::InvalidFormat(format!("corrupt manifest: {err}")))?
        };

        if !matches!(
            manifest.format_version,
            ARCHIVE_FORMAT_VERSION_V1 | ARCHIVE_FORMAT_VERSION_V2
        ) {
            return Err(ArchiveError::InvalidFormat(format!(
                "unsupported archive format_version {}",
                manifest.format_version
            ))
            .into());
        }

        let bundle_bytes: Zeroizing<Vec<u8>> = if manifest.encrypted {
            let pass = passphrase.ok_or(ArchiveError::BadPassphrase)?;
            let salt_hex = manifest.salt_hex.as_deref().ok_or_else(|| {
                ArchiveError::InvalidFormat("missing salt in manifest".to_owned())
            })?;
            let nonce_hex = manifest.nonce_hex.as_deref().ok_or_else(|| {
                ArchiveError::InvalidFormat("missing nonce in manifest".to_owned())
            })?;

            let salt = hex::decode(salt_hex)
                .map_err(|err| ArchiveError::InvalidFormat(format!("decode salt: {err}")))?;
            let nonce_raw = hex::decode(nonce_hex)
                .map_err(|err| ArchiveError::InvalidFormat(format!("decode nonce: {err}")))?;
            if nonce_raw.len() != NONCE_LEN {
                return Err(
                    ArchiveError::InvalidFormat("invalid archive nonce length".to_owned()).into(),
                );
            }
            let mut nonce_arr = [0u8; NONCE_LEN];
            nonce_arr.copy_from_slice(&nonce_raw);

            let cipher_bytes = {
                let mut pf = zip.by_name("payload.enc").map_err(|err| {
                    ArchiveError::InvalidFormat(format!("missing payload.enc: {err}"))
                })?;
                if pf.size() > max_payload_bytes {
                    return Err(ArchiveError::InvalidFormat(format!(
                        "payload.enc exceeds maximum allowed size of {max_payload_bytes} bytes"
                    ))
                    .into());
                }
                read_zip_entry_bounded(&mut pf, "payload.enc", max_payload_bytes)?
            };

            let aad_v2;
            let aad: &[u8] = if manifest.format_version == ARCHIVE_FORMAT_VERSION_V2 {
                aad_v2 = build_archive_v2_aad(&manifest);
                &aad_v2
            } else {
                ARCHIVE_AAD_V1
            };
            let key = derive_archive_key(pass, &salt)?;
            let cipher = XChaCha20Poly1305::new((&*key).into());
            Zeroizing::new(
                cipher
                    .decrypt(
                        &XNonce::from(nonce_arr),
                        Payload {
                            msg: &cipher_bytes,
                            aad,
                        },
                    )
                    .map_err(|_| ArchiveError::BadPassphrase)?,
            )
        } else {
            let mut pf = zip.by_name("payload.json").map_err(|err| {
                ArchiveError::InvalidFormat(format!("missing payload.json: {err}"))
            })?;
            if pf.size() > max_payload_bytes {
                return Err(ArchiveError::InvalidFormat(format!(
                    "payload.json exceeds maximum allowed size of {max_payload_bytes} bytes"
                ))
                .into());
            }
            let raw = read_zip_entry_bounded(&mut pf, "payload.json", max_payload_bytes)?;
            Zeroizing::new(raw)
        };

        let bundle: CbxBundle = serde_json::from_slice(&bundle_bytes)
            .map_err(|err| ArchiveError::InvalidFormat(format!("corrupt bundle payload: {err}")))?;

        // 1. Recreate groups and map old group IDs to local DB group IDs.
        let existing_groups = history.list_groups()?;
        let mut groups_created = 0usize;
        let mut group_map: HashMap<i64, GroupId> = HashMap::new();
        for g in &bundle.groups {
            let already = existing_groups.iter().any(|eg| eg.name == g.name);
            let local_gid = history.create_group(&g.name, g.created_at_ms)?;
            if !already {
                groups_created += 1;
            }
            group_map.insert(g.id.0, local_gid);
        }

        // 2. Restore decrypted blob payloads into local CAS encrypted BlobStore.
        let mut blob_remap: HashMap<String, String> = HashMap::new();
        for (old_hash, plain_bytes) in &bundle.blobs_raw {
            let new_hash = history.blobs().put_bytes(plain_bytes)?;
            blob_remap.insert(old_hash.clone(), new_hash);
        }

        // 3. Merge history items idempotently by content_hash.
        let mut history_imported = 0usize;
        let mut history_skipped_duplicates = 0usize;
        for item in &bundle.history_items {
            let mapped_group = item
                .summary
                .group_id
                .and_then(|old_gid| group_map.get(&old_gid.0).copied());
            let mapped_blob = item
                .blob_ref
                .as_ref()
                .map(|old| blob_remap.get(old).cloned().unwrap_or_else(|| old.clone()));
            let mapped_thumb = item
                .summary
                .thumb_ref
                .as_ref()
                .map(|old| blob_remap.get(old).cloned().unwrap_or_else(|| old.clone()));

            let indexed_text = truncate_utf8_bytes(&item.full_text, SEARCH_TEXT_INDEX_LIMIT_BYTES);
            let rec = NewClipRecord {
                content_hash: item.summary.content_hash.clone(),
                kind: item.summary.kind,
                subtype: item.summary.subtype,
                detected_lang: item.summary.detected_lang.clone(),
                preview_text: sanitize_preview_text(&item.summary.preview_text),
                search_text: indexed_text.to_owned(),
                pinyin_index: build_pinyin_index(indexed_text),
                payload_inline: item.payload_inline.clone(),
                blob_ref: mapped_blob,
                thumb_ref: mapped_thumb,
                meta_json: item.summary.meta_json.clone(),
                source_app_name: item.summary.source_app_name.clone(),
                source_app_id: None,
                byte_size: item.summary.byte_size,
                timestamp_ms: item.summary.updated_at_ms,
                formats: Vec::new(),
            };

            let inserted = history.import_item_with_options(
                &rec,
                &ImportClipOptions {
                    is_pinned: item.summary.is_pinned,
                    pin_order: item.summary.pin_order,
                    group_id: mapped_group,
                    alias: &item.summary.alias,
                    ocr_text: &item.summary.ocr_text,
                    created_at_ms: item.summary.created_at_ms,
                },
            )?;
            if inserted {
                history_imported += 1;
            } else {
                history_skipped_duplicates += 1;
            }
        }

        // 4. Import vault entries when vault is attached and unlocked, skipping exact (title, username) duplicates.
        let mut vault_imported = 0usize;
        if let Some(v) = vault
            && !bundle.vault_entries.is_empty()
            && let Ok(existing_vault) = v.export_all_entries()
        {
            let mut seen: HashSet<(String, String)> = existing_vault
                .iter()
                .map(|e| (e.title.clone(), e.username.clone()))
                .collect();
            for entry in &bundle.vault_entries {
                let key = (entry.title.clone(), entry.username.clone());
                if !seen.contains(&key) {
                    let draft = VaultEntryDraft {
                        title: entry.title.clone(),
                        username: entry.username.clone(),
                        password: entry.password.clone(),
                        login_url: entry.login_url.clone(),
                        category: entry.category,
                        totp_secret: entry.totp_secret.clone(),
                        note: entry.note.clone(),
                        auto_submit: entry.auto_submit,
                    };
                    if v.create_entry(&draft).is_ok() {
                        seen.insert(key);
                        vault_imported += 1;
                    }
                }
            }
        }

        // 5. Fault-tolerantly parse optional bundled `AppConfig` preferences without failing import.
        let restored_config = bundle.app_config.and_then(parse_archived_config_tolerant);
        let config_imported = restored_config.is_some();
        let source_os = manifest.source_os.as_deref().and_then(OsKind::parse_code);

        Ok((
            CbxImportStats {
                history_imported,
                history_skipped_duplicates,
                groups_created,
                vault_imported,
                encrypted: manifest.encrypted,
                config_imported,
                source_os,
            },
            restored_config,
        ))
    }
}

/// Fault-tolerantly decodes an optional `app_config` JSON payload from a `.cbx` bundle.
/// If a single field is corrupt or incompatible across versions, falls back to merging all
/// individually valid fields onto `AppConfig::default()` instead of failing the archive import.
fn parse_archived_config_tolerant(raw: serde_json::Value) -> Option<AppConfig> {
    if let Ok(cfg) = serde_json::from_value::<AppConfig>(raw.clone()) {
        return Some(sanitize_config_for_archive(&cfg));
    }

    let serde_json::Value::Object(incoming) = raw else {
        tracing::warn!("ignoring malformed non-object app_config in .cbx archive");
        return None;
    };

    let Ok(serde_json::Value::Object(mut merged)) = serde_json::to_value(AppConfig::default())
    else {
        return None;
    };

    let mut applied_any = false;
    for (key, value) in incoming {
        if !merged.contains_key(&key) {
            continue;
        }
        let prev = merged.insert(key.clone(), value);
        if serde_json::from_value::<AppConfig>(serde_json::Value::Object(merged.clone())).is_ok() {
            applied_any = true;
        } else {
            tracing::warn!(field = %key, "skipping incompatible app_config field in .cbx archive");
            if let Some(old_val) = prev {
                merged.insert(key, old_val);
            } else {
                merged.remove(&key);
            }
        }
    }

    if !applied_any {
        return None;
    }

    serde_json::from_value::<AppConfig>(serde_json::Value::Object(merged))
        .ok()
        .map(|cfg| sanitize_config_for_archive(&cfg))
}

fn build_archive_v2_aad(manifest: &CbxManifest) -> Vec<u8> {
    let mut aad = Vec::with_capacity(192);
    aad.extend_from_slice(ARCHIVE_AAD_V2_PREFIX);
    aad.push(manifest.format_version);
    aad.push(u8::from(manifest.encrypted));
    aad.push(u8::from(manifest.includes_config));
    aad.extend_from_slice(&(manifest.created_at_ms as u64).to_le_bytes());
    aad.extend_from_slice(&(manifest.history_count as u64).to_le_bytes());
    aad.extend_from_slice(&(manifest.group_count as u64).to_le_bytes());
    aad.extend_from_slice(&(manifest.vault_count as u64).to_le_bytes());
    for opt in [
        manifest.source_os.as_deref(),
        manifest.salt_hex.as_deref(),
        manifest.nonce_hex.as_deref(),
    ] {
        match opt {
            Some(value) => {
                aad.push(1);
                let bytes = value.as_bytes();
                aad.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                aad.extend_from_slice(bytes);
            }
            None => {
                aad.push(0);
            }
        }
    }
    aad
}

fn unique_archive_temp_path(output_path: &Path) -> PathBuf {
    let seq = ARCHIVE_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = output_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("archive.cbx");
    output_path.with_file_name(format!(".{base}.{}.{seq}.tmp", std::process::id()))
}

fn read_zip_entry_bounded<R: Read>(
    entry: &mut R,
    entry_name: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, ArchiveError> {
    let mut raw = Vec::new();
    let limit = max_bytes.saturating_add(1);
    entry
        .take(limit)
        .read_to_end(&mut raw)
        .map_err(|err| ArchiveError::Io(format!("read {entry_name} failed: {err}")))?;
    if raw.len() as u64 > max_bytes {
        return Err(ArchiveError::InvalidFormat(format!(
            "{entry_name} exceeds maximum allowed size of {max_bytes} bytes"
        )));
    }
    Ok(raw)
}

fn derive_archive_key(
    passphrase: &[u8],
    salt: &[u8],
) -> Result<Zeroizing<[u8; KEY_LEN]>, ClipboardXError> {
    let params = Params::new(64 * 1024, 3, 1, Some(KEY_LEN))
        .map_err(|err| ArchiveError::InvalidFormat(format!("invalid argon2 params: {err}")))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    argon2
        .hash_password_into(passphrase, salt, &mut *key)
        .map_err(|err| ArchiveError::InvalidFormat(format!("argon2id KDF failed: {err}")))?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use cbx_model::{SecretStore, StorageError};
    use cbx_storage::BlobStore;
    use cbx_storage::VaultStore;

    use super::*;

    struct TestSecretStore;

    impl SecretStore for TestSecretStore {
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

    fn temp_archive_dir(label: &str) -> Result<PathBuf, std::io::Error> {
        let dir = std::env::temp_dir().join(format!(
            "cbx_archive_unit_{label}_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn open_test_history(dir: &Path) -> Result<HistoryStore, Box<dyn std::error::Error>> {
        let blobs = BlobStore::new(dir.join("blobs"))?;
        Ok(HistoryStore::open(
            &dir.join("history.db"),
            Arc::new(blobs),
        )?)
    }

    fn write_test_zip(
        path: &Path,
        entries: &[(&str, &[u8])],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let file = File::create(path)?;
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, content) in entries {
            zip.start_file(*name, opts)?;
            zip.write_all(content)?;
        }
        zip.finish()?;
        Ok(())
    }

    #[test]
    fn read_zip_entry_bounded_rejects_oversized_stream_and_allows_exact_limit()
    -> Result<(), Box<dyn std::error::Error>> {
        let exact = vec![b'x'; 4096];
        let mut exact_cursor = Cursor::new(exact.clone());
        let ok = read_zip_entry_bounded(&mut exact_cursor, "payload.json", 4096)?;
        assert_eq!(ok, exact);

        // An infinite stream must terminate immediately at max_bytes + 1 without OOM.
        let mut infinite = std::io::repeat(b'A');
        let err = read_zip_entry_bounded(&mut infinite, "payload.json", 4096);
        assert!(matches!(err, Err(ArchiveError::InvalidFormat(_))));
        Ok(())
    }

    #[test]
    fn import_rejects_oversized_manifest_and_payload_zip_bombs()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_archive_dir("zip_bomb")?;
        let history = open_test_history(&dir.join("db"))?;

        // 1. Oversized manifest.json (> 1 MiB uncompressed, highly compressed in ZIP).
        let huge_manifest_path = dir.join("manifest_bomb.cbx");
        let huge_manifest = vec![b' '; (MAX_MANIFEST_BYTES as usize) + 64];
        write_test_zip(&huge_manifest_path, &[("manifest.json", &huge_manifest)])?;
        let manifest_err = CbxArchive::import_from_path(&huge_manifest_path, &history, None, None);
        assert!(matches!(
            manifest_err,
            Err(ClipboardXError::Archive(ArchiveError::InvalidFormat(ref msg)))
                if msg.contains("exceeds maximum allowed size")
        ));

        // 2. Oversized plaintext payload.json rejected via configurable payload limit.
        let plain_manifest = serde_json::to_vec(&CbxManifest {
            format_version: 1,
            created_at_ms: 0,
            encrypted: false,
            history_count: 0,
            group_count: 0,
            vault_count: 0,
            includes_config: false,
            source_os: None,
            salt_hex: None,
            nonce_hex: None,
        })?;
        let huge_plain = vec![b' '; 64 * 1024];
        let plain_bomb_path = dir.join("plain_payload_bomb.cbx");
        write_test_zip(
            &plain_bomb_path,
            &[
                ("manifest.json", &plain_manifest),
                ("payload.json", &huge_plain),
            ],
        )?;
        let plain_err = CbxArchive::import_from_path_with_limits(
            &plain_bomb_path,
            &history,
            None,
            None,
            MAX_MANIFEST_BYTES,
            1024,
        );
        assert!(matches!(
            plain_err,
            Err(ClipboardXError::Archive(ArchiveError::InvalidFormat(ref msg)))
                if msg.contains("exceeds maximum allowed size")
        ));

        // 3. Oversized encrypted payload.enc rejected before AEAD decryption.
        let enc_manifest = serde_json::to_vec(&CbxManifest {
            format_version: 1,
            created_at_ms: 0,
            encrypted: true,
            history_count: 0,
            group_count: 0,
            vault_count: 0,
            includes_config: false,
            source_os: None,
            salt_hex: Some(hex::encode([0xAAu8; SALT_LEN])),
            nonce_hex: Some(hex::encode([0xBBu8; NONCE_LEN])),
        })?;
        let enc_bomb_path = dir.join("enc_payload_bomb.cbx");
        write_test_zip(
            &enc_bomb_path,
            &[
                ("manifest.json", &enc_manifest),
                ("payload.enc", &huge_plain),
            ],
        )?;
        let enc_err = CbxArchive::import_from_path_with_limits(
            &enc_bomb_path,
            &history,
            None,
            Some(b"test-pass"),
            MAX_MANIFEST_BYTES,
            1024,
        );
        assert!(matches!(
            enc_err,
            Err(ClipboardXError::Archive(ArchiveError::InvalidFormat(ref msg)))
                if msg.contains("exceeds maximum allowed size")
        ));

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn export_uses_unique_temp_and_exports_over_2000_vault_entries_cleanly()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_archive_dir("vault_over_2000")?;
        let src_dir = dir.join("src");
        let dst_dir = dir.join("dst");
        let cbx_path = dir.join("all_vault.cbx");

        let src_history = open_test_history(&src_dir)?;
        let src_vault = VaultService::new(
            VaultStore::new(src_dir.join("vault.db")),
            Arc::new(TestSecretStore),
        );
        src_vault.init_with_passphrase(b"pass-2026", false)?;

        const TOTAL_VAULT: usize = 2_005;
        for i in 0..TOTAL_VAULT {
            src_vault.create_entry(&VaultEntryDraft::basic(
                format!("Site-{i:04}"),
                format!("user-{i:04}@example.com"),
                format!("pw-{i:04}"),
                "",
                false,
            ))?;
        }

        let export_stats = CbxArchive::export_to_path(
            &cbx_path,
            &src_history,
            Some(&src_vault),
            Some(b"vault-bulk-pass-2026"),
        )?;
        assert!(export_stats.encrypted);
        assert!(!export_stats.vault_skipped_unencrypted);
        assert_eq!(export_stats.vault_exported, TOTAL_VAULT);

        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.ends_with(".tmp"),
                "unexpected leftover temp archive file: {name}"
            );
        }

        let dst_history = open_test_history(&dst_dir)?;
        let dst_vault = VaultService::new(
            VaultStore::new(dst_dir.join("vault.db")),
            Arc::new(TestSecretStore),
        );
        dst_vault.init_with_passphrase(b"pass-2026", false)?;

        let import_stats = CbxArchive::import_from_path(
            &cbx_path,
            &dst_history,
            Some(&dst_vault),
            Some(b"vault-bulk-pass-2026"),
        )?;
        assert_eq!(import_stats.vault_imported, TOTAL_VAULT);
        assert_eq!(dst_vault.export_all_entries()?.len(), TOTAL_VAULT);

        // Second import must deduplicate all 2005 entries cleanly.
        let second = CbxArchive::import_from_path(
            &cbx_path,
            &dst_history,
            Some(&dst_vault),
            Some(b"vault-bulk-pass-2026"),
        )?;
        assert_eq!(second.vault_imported, 0);

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn cbx_archive_roundtrips_portable_config_strips_machine_fields_and_is_fault_tolerant()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_archive_dir("portable_config")?;
        let src_history = open_test_history(&dir.join("src"))?;
        let dst_history = open_test_history(&dir.join("dst"))?;

        let cfg = AppConfig {
            locale: cbx_model::Locale::EnUs,
            ui_scale_percent: 125,
            mask_sensitive_preview: false,
            remembered_window_origin: Some((1920, 420)),
            remembered_window_height: Some(680.0),
            remembered_slim_width: Some(380.0),
            remembered_dual_width: Some(860.0),
            hover_preview_height: Some(300.0),
            ignored_update_version: Some("9.9.9".to_owned()),
            ..Default::default()
        };

        // 1. Encrypted archive bundles sanitized portable config and restores it cleanly.
        let enc_path = dir.join("with_config_enc.cbx");
        let exp = CbxArchive::export_to_path_with_config(
            &enc_path,
            &src_history,
            None,
            Some(&cfg),
            Some(b"cfg-pass-2026"),
        )?;
        assert!(exp.config_exported);
        assert!(exp.encrypted);

        let (imp, restored_opt) = CbxArchive::import_from_path_with_config(
            &enc_path,
            &dst_history,
            None,
            Some(b"cfg-pass-2026"),
        )?;
        assert!(imp.config_imported);
        let restored = restored_opt.ok_or("expected restored AppConfig")?;
        assert_eq!(restored.locale, cbx_model::Locale::EnUs);
        assert_eq!(restored.ui_scale_percent, 125);
        assert!(!restored.mask_sensitive_preview);
        assert!(restored.remembered_window_origin.is_none());
        assert!(restored.remembered_window_height.is_none());
        assert!(restored.remembered_slim_width.is_none());
        assert!(restored.remembered_dual_width.is_none());
        assert!(restored.hover_preview_height.is_none());
        assert!(restored.ignored_update_version.is_none());

        // 2. Legacy archive without `includes_config` or `app_config` stays compatible.
        let legacy_path = dir.join("legacy.cbx");
        let legacy_manifest = br#"{"format_version":1,"created_at_ms":1,"encrypted":false,"history_count":0,"group_count":0,"vault_count":0,"salt_hex":null,"nonce_hex":null}"#;
        let legacy_payload =
            br#"{"groups":[],"history_items":[],"vault_entries":[],"blobs_raw":{}}"#;
        write_test_zip(
            &legacy_path,
            &[
                ("manifest.json", legacy_manifest),
                ("payload.json", legacy_payload),
            ],
        )?;
        let (legacy_stats, legacy_cfg) =
            CbxArchive::import_from_path_with_config(&legacy_path, &dst_history, None, None)?;
        assert!(!legacy_stats.config_imported);
        assert!(legacy_cfg.is_none());

        // 3. Partially corrupt `app_config` degrades gracefully without failing import.
        let partial_corrupt_path = dir.join("partial_corrupt_cfg.cbx");
        let partial_payload = serde_json::to_vec(&serde_json::json!({
            "groups": [],
            "history_items": [],
            "vault_entries": [],
            "blobs_raw": {},
            "app_config": {
                "locale": "en-US",
                "mask_sensitive_preview": false,
                "ui_scale_percent": "not-a-number",
                "theme_mode": "unknown_future_variant",
                "remembered_window_origin": [100, 200],
                "ignored_update_version": "1.2.3"
            }
        }))?;
        write_test_zip(
            &partial_corrupt_path,
            &[
                ("manifest.json", legacy_manifest),
                ("payload.json", &partial_payload),
            ],
        )?;
        let (partial_stats, partial_cfg_opt) = CbxArchive::import_from_path_with_config(
            &partial_corrupt_path,
            &dst_history,
            None,
            None,
        )?;
        assert!(partial_stats.config_imported);
        let partial_cfg = partial_cfg_opt.ok_or("expected partial restored config")?;
        assert_eq!(partial_cfg.locale, cbx_model::Locale::EnUs);
        assert!(!partial_cfg.mask_sensitive_preview);
        assert_eq!(partial_cfg.ui_scale_percent, AppConfig::UI_SCALE_DEFAULT);
        assert!(partial_cfg.remembered_window_origin.is_none());
        assert!(partial_cfg.ignored_update_version.is_none());

        // 4. Completely malformed non-object `app_config` is ignored without failing import.
        let non_obj_path = dir.join("non_object_cfg.cbx");
        let non_obj_payload = serde_json::to_vec(&serde_json::json!({
            "groups": [],
            "history_items": [],
            "vault_entries": [],
            "blobs_raw": {},
            "app_config": 12345
        }))?;
        write_test_zip(
            &non_obj_path,
            &[
                ("manifest.json", legacy_manifest),
                ("payload.json", &non_obj_payload),
            ],
        )?;
        let (non_obj_stats, non_obj_cfg) =
            CbxArchive::import_from_path_with_config(&non_obj_path, &dst_history, None, None)?;
        assert!(!non_obj_stats.config_imported);
        assert!(non_obj_cfg.is_none());

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn cross_os_archive_config_merge_preserves_local_hotkeys_and_allows_same_os_custom_hotkeys()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_archive_dir("cross_os_hotkeys")?;
        let src_history = open_test_history(&dir.join("src"))?;
        let dst_history = open_test_history(&dir.join("dst"))?;

        // 1. Archive exported on macOS (`Cmd+Shift+V`) imported onto Windows preserves Windows hotkeys.
        let mut mac_cfg = AppConfig::default_for_os(OsKind::MacOs);
        mac_cfg.locale = cbx_model::Locale::EnUs;
        mac_cfg.ui_scale_percent = 120;
        mac_cfg.compact_hotkey = "Cmd+\\".to_owned();
        mac_cfg.pause_hotkey = "Cmd+Opt+P".to_owned();

        let mac_cbx = dir.join("from_macos.cbx");
        CbxArchive::export_to_path_with_config_for_os(
            &mac_cbx,
            &src_history,
            None,
            Some(&mac_cfg),
            None,
            OsKind::MacOs,
        )?;
        let (mac_stats, mac_imported_opt) =
            CbxArchive::import_from_path_with_config(&mac_cbx, &dst_history, None, None)?;
        assert_eq!(mac_stats.source_os, Some(OsKind::MacOs));
        let mac_imported = mac_imported_opt.ok_or("expected imported config")?;

        let mut win_local = AppConfig::default_for_os(OsKind::Windows);
        win_local.remembered_window_origin = Some((300, 180));
        win_local.ignored_update_version = Some("0.7.4".to_owned());

        let merged_on_win = merge_imported_config_for_os(
            &win_local,
            mac_imported.clone(),
            mac_stats.source_os,
            OsKind::Windows,
        );
        assert_eq!(merged_on_win.locale, cbx_model::Locale::EnUs);
        assert_eq!(merged_on_win.ui_scale_percent, 120);
        assert_eq!(merged_on_win.toggle_hotkey, "Alt+V");
        assert_eq!(merged_on_win.compact_hotkey, "Ctrl+\\");
        assert_eq!(merged_on_win.pause_hotkey, "Ctrl+Alt+P");
        assert_eq!(merged_on_win.remembered_window_origin, Some((300, 180)));
        assert_eq!(
            merged_on_win.ignored_update_version.as_deref(),
            Some("0.7.4")
        );

        // 2. Same-OS import (macOS -> macOS) applies customized macOS hotkeys cleanly.
        let mac_local = AppConfig::default_for_os(OsKind::MacOs);
        let merged_same_mac = merge_imported_config_for_os(
            &mac_local,
            mac_imported,
            mac_stats.source_os,
            OsKind::MacOs,
        );
        assert_eq!(merged_same_mac.toggle_hotkey, "Cmd+Shift+V");
        assert_eq!(merged_same_mac.compact_hotkey, "Cmd+\\");
        assert_eq!(merged_same_mac.pause_hotkey, "Cmd+Opt+P");

        // 3. Legacy archive without `source_os` carrying Windows `Alt+V` or `Win+V` imported onto macOS
        //    preserves local macOS `Cmd+Shift+V`; legacy `Cmd+Shift+V` imported onto Linux preserves `Alt+V`.
        let mut legacy_win_cfg = AppConfig::default_for_os(OsKind::Windows);
        legacy_win_cfg.pause_hotkey = "Win+Alt+P".to_owned();
        let merged_legacy_on_mac =
            merge_imported_config_for_os(&mac_local, legacy_win_cfg, None, OsKind::MacOs);
        assert_eq!(merged_legacy_on_mac.toggle_hotkey, "Cmd+Shift+V");
        assert_eq!(merged_legacy_on_mac.pause_hotkey, "Ctrl+Alt+P");

        let linux_local = AppConfig::default_for_os(OsKind::Linux);
        let merged_legacy_mac_on_linux =
            merge_imported_config_for_os(&linux_local, mac_cfg, None, OsKind::Linux);
        assert_eq!(merged_legacy_mac_on_linux.toggle_hotkey, "Alt+V");
        assert_eq!(merged_legacy_mac_on_linux.compact_hotkey, "Ctrl+\\");
        assert_eq!(merged_legacy_mac_on_linux.pause_hotkey, "Ctrl+Alt+P");

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }
}
