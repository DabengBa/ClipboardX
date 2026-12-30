//! Atomic storage-directory pointer persistence, pre-flight target validation, and lock-free
//! startup data migration with automatic rollback on I/O failure.

use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::fs_atomic::{rename_replacing_with_retry, write_bytes_atomic};
use cbx_domain::ClipboardXError;
use serde::{Deserialize, Serialize};

use crate::paths::{AppPaths, STORAGE_LOCATION_POINTER_FILE};

const POINTER_SCHEMA_VERSION: u32 = 1;
const COPY_CHUNK_BYTES: usize = 128 * 1024;

/// On-disk sentinel placed inside the destination directory before copying any files and removed
/// only after the copy completes cleanly, preventing an interrupted migration from being mistaken
/// for a complete existing ClipboardX dataset.
pub const MIGRATION_IN_PROGRESS_MARKER: &str = ".cbx-migration-in-progress";

/// Transient or bootstrap-owned entries inside a data directory that must never be copied
/// as user payload during a storage directory migration.
const TRANSIENT_OR_BOOTSTRAP_ENTRIES: &[&str] = &[
    STORAGE_LOCATION_POINTER_FILE,
    MIGRATION_IN_PROGRESS_MARKER,
    "logs",
    "updates",
    "paste_staging",
    "editor_scratch",
    "wakeup.signal",
    "wakeup_queue",
    "clipboardx-instance.lock",
    "update-session.lock",
    "update-msi-handoff.lock",
    "webdav_sync_status.json",
    "webdav_sync_cache.json",
    "webdav_sync.lock",
];

/// Disposable transient directories cleaned from `from_dir` once migration has committed cleanly.
const DISPOSABLE_SOURCE_DIRS: &[&str] = &["logs", "updates", "paste_staging", "editor_scratch"];

/// Disposable transient signal/lock files cleaned from `from_dir` once migration has committed.
const DISPOSABLE_SOURCE_FILES: &[&str] = &[
    "wakeup.signal",
    "webdav_sync_status.json",
    "webdav_sync_cache.json",
];

/// Core marker files indicating that a directory already holds an initialized ClipboardX dataset.
const EXISTING_DATASET_MARKERS: &[&str] = &[
    "history.db",
    "vault.db",
    "vault.key.json",
    "config.toml",
    ".master.key",
    ".sync_credentials.enc",
];

static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

const fn default_pointer_version() -> u32 {
    POINTER_SCHEMA_VERSION
}

/// Strategy used when switching the active ClipboardX data directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageSwitchMode {
    /// Copy all persistent data from `from_dir` into `to_dir`, verify file sizes, atomically
    /// switch the bootstrap pointer, and remove migrated items from `from_dir`.
    MigrateCurrent,
    /// Switch directly to `to_dir` which already contains ClipboardX data without overwriting it.
    AttachExisting,
}

/// Staged directory switch transaction executed on the next process startup before any SQLite
/// databases or log files are opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingStorageMigration {
    pub from_dir: PathBuf,
    pub to_dir: PathBuf,
    pub target_is_default: bool,
    pub mode: StorageSwitchMode,
}

/// Outcome category recorded for one-shot UI notification after a startup migration completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationNoticeKind {
    Migrated,
    AttachedExisting,
    RestoredDefault,
    RolledBackError,
}

/// One-shot startup migration outcome consumed by the UI to display a confirmation or error toast.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationNotice {
    pub kind: MigrationNoticeKind,
    pub target_dir: PathBuf,
    #[serde(default)]
    pub detail: Option<String>,
}

/// Bootstrap pointer document persisted at `<bootstrap_dir>/storage-location.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageLocationConfig {
    #[serde(default = "default_pointer_version")]
    pub version: u32,
    #[serde(default)]
    pub custom_data_dir: Option<PathBuf>,
    #[serde(default)]
    pub pending_migration: Option<PendingStorageMigration>,
    #[serde(default)]
    pub last_notice: Option<MigrationNotice>,
}

impl Default for StorageLocationConfig {
    fn default() -> Self {
        Self {
            version: POINTER_SCHEMA_VERSION,
            custom_data_dir: None,
            pending_migration: None,
            last_notice: None,
        }
    }
}

/// Pre-flight validated plan ready for user confirmation and staging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedStorageSwitch {
    pub from_dir: PathBuf,
    pub to_dir: PathBuf,
    pub target_is_default: bool,
    pub mode: StorageSwitchMode,
    pub estimated_bytes: u64,
}

/// Structured validation failures returned before staging a storage directory switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageSwitchValidationError {
    ExternallyLocked,
    EmptyTargetPath,
    SameDirectory,
    TargetInsideCurrent,
    CurrentInsideTarget,
    TargetIsFile,
    NotWritable(String),
}

impl fmt::Display for StorageSwitchValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExternallyLocked => {
                write!(
                    f,
                    "data directory is locked by portable mode, CLI argument, or environment variable"
                )
            }
            Self::EmptyTargetPath => write!(f, "target directory path is empty"),
            Self::SameDirectory => {
                write!(f, "selected directory is already the active data directory")
            }
            Self::TargetInsideCurrent => {
                write!(
                    f,
                    "target directory cannot be placed inside the current data directory"
                )
            }
            Self::CurrentInsideTarget => {
                write!(
                    f,
                    "target directory cannot be a parent of the current data directory"
                )
            }
            Self::TargetIsFile => {
                write!(f, "selected path points to a file instead of a directory")
            }
            Self::NotWritable(reason) => write!(f, "target directory is not writable: {reason}"),
        }
    }
}

impl std::error::Error for StorageSwitchValidationError {}

/// Returns the canonical file path of `storage-location.toml` inside `bootstrap_dir`.
pub fn storage_location_pointer_path(bootstrap_dir: &Path) -> PathBuf {
    bootstrap_dir.join(STORAGE_LOCATION_POINTER_FILE)
}

impl StorageLocationConfig {
    /// Check before session locks can create an absent source directory.
    pub(crate) fn validate_pending_source(&self, bootstrap: &Path) -> Result<(), ClipboardXError> {
        if let Some(pending) = &self.pending_migration {
            if pending.from_dir != self.custom_data_dir.as_deref().unwrap_or(bootstrap) {
                return Err(ClipboardXError::config(
                    "pending storage source is no longer active",
                ));
            }
            pending.check_source()?;
        }
        Ok(())
    }
}

impl PendingStorageMigration {
    fn check_source(&self) -> Result<(), ClipboardXError> {
        if self.mode == StorageSwitchMode::MigrateCurrent {
            let metadata = fs::metadata(&self.from_dir).map_err(|err| {
                ClipboardXError::config(format!("migration source is unavailable: {err}"))
            })?;
            if !metadata.is_dir() {
                return Err(ClipboardXError::config(
                    "migration source is not a directory",
                ));
            }
        }
        Ok(())
    }
}

/// Loads `<bootstrap_dir>/storage-location.toml` with fail-closed semantics:
/// - Missing file returns `Ok(StorageLocationConfig::default())`.
/// - Unreadable or malformed TOML returns `Err(ClipboardXError::config(...))` rather than
///   silently resetting the user back to an empty default directory.
pub fn load_storage_location_config(
    bootstrap_dir: &Path,
) -> Result<StorageLocationConfig, ClipboardXError> {
    let path = storage_location_pointer_path(bootstrap_dir);
    let raw = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StorageLocationConfig::default());
        }
        Err(err) => {
            return Err(ClipboardXError::config(format!(
                "failed to read storage pointer {}: {err}",
                path.display()
            )));
        }
    };

    let mut parsed: StorageLocationConfig = toml::from_str(&raw).map_err(|err| {
        ClipboardXError::config(format!(
            "corrupted storage pointer {}: {err}",
            path.display()
        ))
    })?;
    if parsed.version != POINTER_SCHEMA_VERSION {
        return Err(ClipboardXError::config(format!(
            "unsupported storage pointer version {} in {} (expected {POINTER_SCHEMA_VERSION})",
            parsed.version,
            path.display()
        )));
    }

    if let Some(custom) = &parsed.custom_data_dir
        && custom.as_os_str().is_empty()
    {
        parsed.custom_data_dir = None;
    }
    Ok(parsed)
}

/// Atomically persists `<bootstrap_dir>/storage-location.toml` via write + fsync + retryable rename.
pub fn save_storage_location_config_atomic(
    bootstrap_dir: &Path,
    cfg: &StorageLocationConfig,
) -> Result<(), ClipboardXError> {
    let target = storage_location_pointer_path(bootstrap_dir);
    let encoded = toml::to_string_pretty(cfg)
        .map_err(|err| ClipboardXError::config(format!("encode storage pointer failed: {err}")))?;
    write_bytes_atomic(&target, encoded.as_bytes()).map_err(|err| {
        ClipboardXError::config(format!(
            "failed to persist storage pointer {}: {err}",
            target.display()
        ))
    })
}

/// Consumes and clears any pending one-shot [`MigrationNotice`] from `bootstrap_dir`.
pub fn take_last_migration_notice(bootstrap_dir: &Path) -> Option<MigrationNotice> {
    let mut cfg = load_storage_location_config(bootstrap_dir).ok()?;
    let notice = cfg.last_notice.take()?;
    let _ = save_storage_location_config_atomic(bootstrap_dir, &cfg);
    Some(notice)
}

/// Returns `true` when `dir` still carries an incomplete migration sentinel left behind by a
/// previously interrupted migration run.
pub fn directory_has_incomplete_migration(dir: &Path) -> bool {
    dir.join(MIGRATION_IN_PROGRESS_MARKER).is_file()
}

/// Returns `true` when `dir` already contains a complete initialized ClipboardX dataset
/// (never matching a directory marked with [`MIGRATION_IN_PROGRESS_MARKER`]).
pub fn directory_contains_existing_dataset(dir: &Path) -> bool {
    if directory_has_incomplete_migration(dir) {
        return false;
    }
    EXISTING_DATASET_MARKERS
        .iter()
        .any(|marker| dir.join(marker).is_file())
}

fn is_transient_entry_name(name: &str) -> bool {
    TRANSIENT_OR_BOOTSTRAP_ENTRIES.contains(&name) || name.starts_with(".cbx_mig_")
}

/// Estimates the total byte size of persistent entries inside `data_dir` that would be copied
/// during a full storage migration.
pub fn estimate_migratable_bytes(data_dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(data_dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        if let Some(name) = file_name.to_str()
            && is_transient_entry_name(name)
        {
            continue;
        }
        total = total.saturating_add(path_tree_bytes(&entry.path()));
    }
    total
}

fn path_tree_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        meta.len()
    } else if meta.is_dir() {
        let Ok(entries) = fs::read_dir(path) else {
            return 0;
        };
        let mut sum = 0u64;
        for entry in entries.flatten() {
            sum = sum.saturating_add(path_tree_bytes(&entry.path()));
        }
        sum
    } else {
        0
    }
}

fn probe_directory_writable(dir: &Path) -> Result<(), String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(
        ".cbx_write_probe_{}_{nanos}_{seq}",
        std::process::id()
    ));
    let mut file = File::create(&probe).map_err(|err| err.to_string())?;
    file.write_all(b"ok").map_err(|err| err.to_string())?;
    file.sync_all().map_err(|err| err.to_string())?;
    drop(file);
    fs::remove_file(&probe).map_err(|err| err.to_string())?;
    Ok(())
}

fn normalize_for_comparison(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Validates a user-selected target storage directory and builds a [`PlannedStorageSwitch`].
pub fn inspect_and_plan_storage_switch(
    paths: &AppPaths,
    candidate_dir: &Path,
) -> Result<PlannedStorageSwitch, StorageSwitchValidationError> {
    if paths.source.is_externally_locked() {
        return Err(StorageSwitchValidationError::ExternallyLocked);
    }
    if candidate_dir.as_os_str().is_empty() {
        return Err(StorageSwitchValidationError::EmptyTargetPath);
    }
    if candidate_dir.exists() && !candidate_dir.is_dir() {
        return Err(StorageSwitchValidationError::TargetIsFile);
    }

    let created_fresh_dir = !candidate_dir.exists();
    if created_fresh_dir && let Err(err) = fs::create_dir_all(candidate_dir) {
        return Err(StorageSwitchValidationError::NotWritable(err.to_string()));
    }

    let current_norm = normalize_for_comparison(&paths.data_dir);
    let candidate_norm = normalize_for_comparison(candidate_dir);
    let bootstrap_norm = normalize_for_comparison(&paths.bootstrap_dir);

    if candidate_norm == current_norm {
        if created_fresh_dir {
            let _ = fs::remove_dir(candidate_dir);
        }
        return Err(StorageSwitchValidationError::SameDirectory);
    }
    if candidate_norm.starts_with(&current_norm) {
        if created_fresh_dir {
            let _ = fs::remove_dir(candidate_dir);
        }
        return Err(StorageSwitchValidationError::TargetInsideCurrent);
    }
    if current_norm.starts_with(&candidate_norm) {
        return Err(StorageSwitchValidationError::CurrentInsideTarget);
    }

    if let Err(err) = probe_directory_writable(candidate_dir) {
        if created_fresh_dir {
            let _ = fs::remove_dir(candidate_dir);
        }
        return Err(StorageSwitchValidationError::NotWritable(err));
    }

    let target_is_default = candidate_norm == bootstrap_norm;
    let mode = if directory_contains_existing_dataset(candidate_dir) {
        StorageSwitchMode::AttachExisting
    } else {
        StorageSwitchMode::MigrateCurrent
    };
    let estimated_bytes = match mode {
        StorageSwitchMode::MigrateCurrent => estimate_migratable_bytes(&paths.data_dir),
        StorageSwitchMode::AttachExisting => 0,
    };

    Ok(PlannedStorageSwitch {
        from_dir: paths.data_dir.clone(),
        to_dir: candidate_dir.to_path_buf(),
        target_is_default,
        mode,
        estimated_bytes,
    })
}

/// Builds a validated [`PlannedStorageSwitch`] that restores storage back to `paths.bootstrap_dir`.
pub fn plan_restore_default_storage(
    paths: &AppPaths,
) -> Result<PlannedStorageSwitch, StorageSwitchValidationError> {
    inspect_and_plan_storage_switch(paths, &paths.bootstrap_dir)
}

/// Persists a validated [`PlannedStorageSwitch`] into `<bootstrap_dir>/storage-location.toml`
/// so the relaunched process executes it cleanly before opening databases or log files.
pub fn stage_pending_storage_switch(
    bootstrap_dir: &Path,
    plan: &PlannedStorageSwitch,
) -> Result<(), ClipboardXError> {
    let mut cfg = load_storage_location_config(bootstrap_dir)?;
    cfg.pending_migration = Some(PendingStorageMigration {
        from_dir: plan.from_dir.clone(),
        to_dir: plan.to_dir.clone(),
        target_is_default: plan.target_is_default,
        mode: plan.mode,
    });
    save_storage_location_config_atomic(bootstrap_dir, &cfg)
}

#[derive(Default)]
struct RollbackJournal {
    created_files: Vec<PathBuf>,
    created_dirs: Vec<PathBuf>,
}

impl RollbackJournal {
    fn rollback(self) {
        for file in self.created_files.into_iter().rev() {
            let _ = fs::remove_file(file);
        }
        for dir in self.created_dirs.into_iter().rev() {
            let _ = fs::remove_dir(dir);
        }
    }
}

fn copy_file_verified(
    src: &Path,
    dst: &Path,
    journal: &mut RollbackJournal,
) -> std::io::Result<u64> {
    let src_meta = fs::metadata(src)?;
    let expected_len = src_meta.len();
    let perms = src_meta.permissions();

    let dst_parent = dst.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination file has no parent directory",
        )
    })?;
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("payload");
    let tmp_dst = dst_parent.join(format!(
        ".cbx_mig_{file_name}.{}.{seq}.tmp",
        std::process::id()
    ));

    let mut reader = File::open(src)?;
    let mut writer = File::create(&tmp_dst)?;
    let mut buf = vec![0u8; COPY_CHUNK_BYTES];
    let mut copied = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        copied = copied.saturating_add(n as u64);
    }
    writer.sync_all()?;
    drop(writer);
    drop(reader);

    if copied != expected_len {
        let _ = fs::remove_file(&tmp_dst);
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!(
                "size mismatch copying {} (expected {expected_len}, wrote {copied})",
                src.display()
            ),
        ));
    }

    let _ = fs::set_permissions(&tmp_dst, perms);
    let existed_before = dst.exists();
    if let Err(err) = rename_replacing_with_retry(&tmp_dst, dst) {
        let _ = fs::remove_file(&tmp_dst);
        return Err(err);
    }
    if !existed_before {
        journal.created_files.push(dst.to_path_buf());
    }
    let dst_len = fs::metadata(dst)?.len();
    if dst_len != expected_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "verified length mismatch on {} (expected {expected_len}, actual {dst_len})",
                dst.display()
            ),
        ));
    }
    Ok(copied)
}

fn copy_tree_verified(
    src_dir: &Path,
    dst_dir: &Path,
    skip_root_transients: bool,
    journal: &mut RollbackJournal,
    migrated_sources: &mut Vec<PathBuf>,
) -> std::io::Result<u64> {
    if !dst_dir.exists() {
        fs::create_dir_all(dst_dir)?;
        journal.created_dirs.push(dst_dir.to_path_buf());
    }

    let mut total = 0u64;
    for entry_res in fs::read_dir(src_dir)? {
        let entry = entry_res?;
        let name_os = entry.file_name();
        if skip_root_transients
            && let Some(name) = name_os.to_str()
            && is_transient_entry_name(name)
        {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst_dir.join(&name_os);
        let meta = fs::symlink_metadata(&src_path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let bytes = copy_tree_verified(&src_path, &dst_path, false, journal, &mut Vec::new())?;
            total = total.saturating_add(bytes);
            if skip_root_transients {
                migrated_sources.push(src_path);
            }
        } else if meta.is_file() {
            let bytes = copy_file_verified(&src_path, &dst_path, journal)?;
            total = total.saturating_add(bytes);
            if skip_root_transients {
                migrated_sources.push(src_path);
            }
        }
    }
    Ok(total)
}

fn cleanup_migrated_source_entries(
    from_dir: &Path,
    bootstrap_dir: &Path,
    migrated_sources: &[PathBuf],
) {
    for path in migrated_sources {
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if meta.is_dir() {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
    // Always reclaim disposable transient caches (including historical logs and update staging)
    // from the retired source directory so migrating off the OS default drive never strands
    // multi-gigabyte legacy logs behind `storage-location.toml`.
    for transient in DISPOSABLE_SOURCE_DIRS {
        let _ = fs::remove_dir_all(from_dir.join(transient));
    }
    for transient_file in DISPOSABLE_SOURCE_FILES {
        let _ = fs::remove_file(from_dir.join(transient_file));
    }
    let from_norm = normalize_for_comparison(from_dir);
    let bootstrap_norm = normalize_for_comparison(bootstrap_dir);
    if from_norm != bootstrap_norm {
        let _ = fs::remove_dir(from_dir);
    }
}

/// Executes any staged [`PendingStorageMigration`] inside `bootstrap_dir` while no SQLite
/// databases or log files are open.
///
/// A stale plan or unavailable endpoint stops startup before the pointer changes.
/// Recoverable copy failures roll back new artifacts and record a notice at the old root.
pub fn reconcile_pending_storage_migration_in(
    bootstrap_dir: &Path,
) -> Result<Option<MigrationNotice>, ClipboardXError> {
    reconcile_pending_storage_migration_with(bootstrap_dir, |_| Ok(()))
}

pub(crate) fn reconcile_pending_storage_migration_with(
    bootstrap_dir: &Path,
    mut lock_dir: impl FnMut(&Path) -> Result<(), ClipboardXError>,
) -> Result<Option<MigrationNotice>, ClipboardXError> {
    let mut cfg = load_storage_location_config(bootstrap_dir)?;
    cfg.validate_pending_source(bootstrap_dir)?;
    let Some(pending) = cfg.pending_migration.take() else {
        return Ok(None);
    };

    if pending.from_dir.try_exists().map_err(|err| {
        ClipboardXError::config(format!("cannot inspect source data directory: {err}"))
    })? {
        lock_dir(&pending.from_dir)?;
    }
    if pending.mode == StorageSwitchMode::AttachExisting && !pending.to_dir.is_dir() {
        return Err(ClipboardXError::config(
            "existing storage target is unavailable",
        ));
    }
    lock_dir(&pending.to_dir)?;
    pending.check_source()?;

    let target_custom = if pending.target_is_default {
        None
    } else {
        Some(pending.to_dir.clone())
    };

    match pending.mode {
        StorageSwitchMode::AttachExisting => {
            let verify_res = if directory_has_incomplete_migration(&pending.to_dir) {
                Err(
                    "target directory contains an interrupted migration sentinel; refusing to attach partial dataset"
                        .to_owned(),
                )
            } else if !directory_contains_existing_dataset(&pending.to_dir) {
                Err("existing storage target no longer contains a dataset".to_owned())
            } else {
                probe_directory_writable(&pending.to_dir)
            };
            match verify_res {
                Ok(()) => {
                    let kind = if pending.target_is_default {
                        MigrationNoticeKind::RestoredDefault
                    } else {
                        MigrationNoticeKind::AttachedExisting
                    };
                    let notice = MigrationNotice {
                        kind,
                        target_dir: pending.to_dir,
                        detail: None,
                    };
                    cfg.custom_data_dir = target_custom;
                    cfg.last_notice = Some(notice.clone());
                    save_storage_location_config_atomic(bootstrap_dir, &cfg)?;
                    Ok(Some(notice))
                }
                Err(err) => {
                    let notice = MigrationNotice {
                        kind: MigrationNoticeKind::RolledBackError,
                        target_dir: pending.to_dir,
                        detail: Some(err),
                    };
                    cfg.last_notice = Some(notice.clone());
                    save_storage_location_config_atomic(bootstrap_dir, &cfg)?;
                    Ok(Some(notice))
                }
            }
        }
        StorageSwitchMode::MigrateCurrent => {
            if directory_contains_existing_dataset(&pending.to_dir) {
                let notice = MigrationNotice {
                    kind: MigrationNoticeKind::RolledBackError,
                    target_dir: pending.to_dir,
                    detail: Some(
                        "target directory already contains an existing ClipboardX dataset; refusing to overwrite"
                            .to_owned(),
                    ),
                };
                cfg.last_notice = Some(notice.clone());
                save_storage_location_config_atomic(bootstrap_dir, &cfg)?;
                return Ok(Some(notice));
            }
            let mut journal = RollbackJournal::default();
            let mut migrated_sources = Vec::new();
            let in_progress_marker = pending.to_dir.join(MIGRATION_IN_PROGRESS_MARKER);
            let copy_res = fs::create_dir_all(&pending.to_dir)
                .and_then(|()| {
                    probe_directory_writable(&pending.to_dir).map_err(std::io::Error::other)
                })
                .and_then(|()| {
                    write_bytes_atomic(&in_progress_marker, b"in-progress")
                        .map_err(|err| std::io::Error::other(err.to_string()))?;
                    journal.created_files.push(in_progress_marker.clone());
                    Ok(())
                })
                .and_then(|()| {
                    copy_tree_verified(
                        &pending.from_dir,
                        &pending.to_dir,
                        true,
                        &mut journal,
                        &mut migrated_sources,
                    )
                })
                .and_then(|bytes| {
                    fs::remove_file(&in_progress_marker)?;
                    Ok(bytes)
                });

            match copy_res {
                Ok(_bytes) => {
                    let kind = if pending.target_is_default {
                        MigrationNoticeKind::RestoredDefault
                    } else {
                        MigrationNoticeKind::Migrated
                    };
                    let notice = MigrationNotice {
                        kind,
                        target_dir: pending.to_dir.clone(),
                        detail: None,
                    };
                    // Commit pointer atomically BEFORE deleting source files so an unexpected power
                    // loss never leaves both directories incomplete.
                    let prev_custom = cfg.custom_data_dir.clone();
                    cfg.custom_data_dir = target_custom;
                    cfg.last_notice = Some(notice.clone());
                    if let Err(err) = save_storage_location_config_atomic(bootstrap_dir, &cfg) {
                        journal.rollback();
                        cfg.custom_data_dir = prev_custom;
                        cfg.last_notice = None;
                        return Err(err);
                    }
                    cleanup_migrated_source_entries(
                        &pending.from_dir,
                        bootstrap_dir,
                        &migrated_sources,
                    );
                    Ok(Some(notice))
                }
                Err(err) => {
                    journal.rollback();
                    pending.check_source()?;
                    let notice = MigrationNotice {
                        kind: MigrationNoticeKind::RolledBackError,
                        target_dir: pending.to_dir,
                        detail: Some(err.to_string()),
                    };
                    cfg.last_notice = Some(notice.clone());
                    save_storage_location_config_atomic(bootstrap_dir, &cfg)?;
                    Ok(Some(notice))
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "storage_migration_tests.rs"]
mod tests;
