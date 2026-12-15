//! Atomic storage-directory pointer persistence, pre-flight target validation, and lock-free
//! startup data migration with automatic rollback on I/O failure.

use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_model::ClipboardXError;
use serde::{Deserialize, Serialize};

use crate::paths::{AppPaths, STORAGE_LOCATION_POINTER_FILE};

const POINTER_SCHEMA_VERSION: u32 = 1;
const COPY_CHUNK_BYTES: usize = 128 * 1024;

/// Transient or bootstrap-owned entries inside a data directory that must never be copied
/// as user payload during a storage directory migration.
const TRANSIENT_OR_BOOTSTRAP_ENTRIES: &[&str] = &[
    STORAGE_LOCATION_POINTER_FILE,
    "logs",
    "updates",
    "paste_staging",
    "editor_scratch",
    "wakeup.signal",
    "update-session.lock",
];

/// Disposable transient directories cleaned from `from_dir` once migration has committed cleanly.
const DISPOSABLE_SOURCE_DIRS: &[&str] = &["logs", "updates", "paste_staging", "editor_scratch"];

/// Disposable transient signal/lock files cleaned from `from_dir` once migration has committed.
const DISPOSABLE_SOURCE_FILES: &[&str] = &["wakeup.signal", "update-session.lock"];

/// Core marker files indicating that a directory already holds an initialized ClipboardX dataset.
const EXISTING_DATASET_MARKERS: &[&str] = &[
    "history.db",
    "vault.db",
    "vault.key.json",
    "config.toml",
    ".master.key",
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

/// Loads `<bootstrap_dir>/storage-location.toml` with fail-closed semantics:
/// - Missing file returns `Ok(StorageLocationConfig::default())`.
/// - Unreadable or malformed TOML returns `Err(ClipboardXError::Config(...))` rather than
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
            return Err(ClipboardXError::Config(format!(
                "failed to read storage pointer {}: {err}",
                path.display()
            )));
        }
    };

    let mut parsed: StorageLocationConfig = toml::from_str(&raw).map_err(|err| {
        ClipboardXError::Config(format!(
            "corrupted storage pointer {}: {err}",
            path.display()
        ))
    })?;

    if let Some(custom) = &parsed.custom_data_dir
        && custom.as_os_str().is_empty()
    {
        parsed.custom_data_dir = None;
    }
    Ok(parsed)
}

/// Atomically persists `<bootstrap_dir>/storage-location.toml` via write + fsync + rename.
pub fn save_storage_location_config_atomic(
    bootstrap_dir: &Path,
    cfg: &StorageLocationConfig,
) -> Result<(), ClipboardXError> {
    fs::create_dir_all(bootstrap_dir).map_err(|err| {
        ClipboardXError::Config(format!(
            "failed to create bootstrap directory {}: {err}",
            bootstrap_dir.display()
        ))
    })?;

    let target = storage_location_pointer_path(bootstrap_dir);
    let encoded = toml::to_string_pretty(cfg)
        .map_err(|err| ClipboardXError::Config(format!("encode storage pointer failed: {err}")))?;

    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = bootstrap_dir.join(format!(
        ".{STORAGE_LOCATION_POINTER_FILE}.{}.{seq}.tmp",
        std::process::id()
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(encoded.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &target)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(ClipboardXError::Config(format!(
            "failed to persist storage pointer {}: {err}",
            target.display()
        )));
    }
    Ok(())
}

/// Consumes and clears any pending one-shot [`MigrationNotice`] from `bootstrap_dir`.
pub fn take_last_migration_notice(bootstrap_dir: &Path) -> Option<MigrationNotice> {
    let mut cfg = load_storage_location_config(bootstrap_dir).ok()?;
    let notice = cfg.last_notice.take()?;
    let _ = save_storage_location_config_atomic(bootstrap_dir, &cfg);
    Some(notice)
}

/// Returns `true` when `dir` already contains an initialized ClipboardX dataset.
pub fn directory_contains_existing_dataset(dir: &Path) -> bool {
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
    if let Err(err) = fs::rename(&tmp_dst, dst) {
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
    if !src_dir.exists() {
        return Ok(0);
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
/// On failure, rolls back newly copied destination artifacts, leaves `from_dir` and the previous
/// pointer untouched, clears `pending_migration`, and records a `RolledBackError` notice so the
/// application still starts safely from the previous directory with zero data loss.
pub fn reconcile_pending_storage_migration_in(
    bootstrap_dir: &Path,
) -> Result<Option<MigrationNotice>, ClipboardXError> {
    let mut cfg = load_storage_location_config(bootstrap_dir)?;
    let Some(pending) = cfg.pending_migration.take() else {
        return Ok(None);
    };

    let target_custom = if pending.target_is_default {
        None
    } else {
        Some(pending.to_dir.clone())
    };

    match pending.mode {
        StorageSwitchMode::AttachExisting => {
            let verify_res = fs::create_dir_all(&pending.to_dir)
                .map_err(|e| e.to_string())
                .and_then(|()| probe_directory_writable(&pending.to_dir));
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
            let copy_res = fs::create_dir_all(&pending.to_dir)
                .and_then(|()| {
                    probe_directory_writable(&pending.to_dir).map_err(std::io::Error::other)
                })
                .and_then(|()| {
                    copy_tree_verified(
                        &pending.from_dir,
                        &pending.to_dir,
                        true,
                        &mut journal,
                        &mut migrated_sources,
                    )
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
mod tests {
    use super::*;
    use crate::paths::DataDirSource;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cbx_storage_mig_{label}_{}_{nanos}_{seq}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    struct TempCleanup(PathBuf);

    impl Drop for TempCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn corrupted_storage_pointer_fails_closed_instead_of_silently_resetting() -> TestResult {
        let root = unique_temp_dir("fail_closed");
        let _guard = TempCleanup(root.clone());

        // Missing file returns clean default.
        let initial = load_storage_location_config(&root)?;
        assert_eq!(initial, StorageLocationConfig::default());

        // Corrupted TOML must fail closed.
        fs::write(storage_location_pointer_path(&root), b"version = [broken")?;
        let res = load_storage_location_config(&root);
        assert!(matches!(res, Err(ClipboardXError::Config(_))));
        Ok(())
    }

    #[test]
    fn validation_rejects_same_nested_parent_file_and_externally_locked_paths() -> TestResult {
        let sandbox = unique_temp_dir("validation");
        let _guard = TempCleanup(sandbox.clone());

        let current = sandbox.join("active").join("cbx");
        let bootstrap = sandbox.join("bootstrap");
        fs::create_dir_all(&current)?;
        fs::create_dir_all(&bootstrap)?;

        let paths = AppPaths::from_root_with_meta(
            current.clone(),
            bootstrap.clone(),
            DataDirSource::CustomPointer,
        );

        // Same directory rejected.
        assert_eq!(
            inspect_and_plan_storage_switch(&paths, &current),
            Err(StorageSwitchValidationError::SameDirectory)
        );
        // Subdirectory inside current rejected.
        assert_eq!(
            inspect_and_plan_storage_switch(&paths, &current.join("nested")),
            Err(StorageSwitchValidationError::TargetInsideCurrent)
        );
        // Parent of current rejected.
        assert_eq!(
            inspect_and_plan_storage_switch(&paths, &sandbox.join("active")),
            Err(StorageSwitchValidationError::CurrentInsideTarget)
        );
        // Regular file rejected.
        let some_file = sandbox.join("not_a_dir.txt");
        fs::write(&some_file, b"hello")?;
        assert_eq!(
            inspect_and_plan_storage_switch(&paths, &some_file),
            Err(StorageSwitchValidationError::TargetIsFile)
        );

        // Portable / CLI / Env locked paths reject pointer changes.
        let portable_paths =
            AppPaths::from_root_with_meta(current, bootstrap, DataDirSource::Portable);
        assert_eq!(
            inspect_and_plan_storage_switch(&portable_paths, &sandbox.join("other")),
            Err(StorageSwitchValidationError::ExternallyLocked)
        );
        Ok(())
    }

    #[test]
    fn full_migration_moves_persistent_data_keeps_pointer_and_restores_default() -> TestResult {
        let sandbox = unique_temp_dir("full_cycle");
        let _guard = TempCleanup(sandbox.clone());

        let bootstrap = sandbox.join("c_drive_appdata");
        let custom_d = sandbox.join("d_drive_clipboardx");
        fs::create_dir_all(bootstrap.join("blobs").join("ab"))?;
        fs::create_dir_all(bootstrap.join("plugins").join("ocr"))?;
        fs::create_dir_all(bootstrap.join("logs"))?;
        fs::create_dir_all(bootstrap.join("paste_staging"))?;
        fs::write(bootstrap.join("config.toml"), b"locale = \"zh-CN\"\n")?;
        fs::write(bootstrap.join("history.db"), b"SQLITE_HISTORY_PAYLOAD")?;
        fs::write(bootstrap.join("vault.db"), b"SQLITE_VAULT_PAYLOAD")?;
        fs::write(bootstrap.join("vault.key.json"), b"{\"kdf\":\"argon2id\"}")?;
        fs::write(
            bootstrap.join(".master.key"),
            b"32_BYTE_MASTER_KEY_MATERIAL_____",
        )?;
        fs::write(
            bootstrap.join("blobs").join("ab").join("img1.png"),
            b"PNGDATA",
        )?;
        fs::write(
            bootstrap.join("plugins").join("ocr").join("plugin.json"),
            b"{}",
        )?;
        fs::write(
            bootstrap.join("logs").join("clipboardx.log.2026-12-09"),
            b"INFO ok",
        )?;
        fs::write(
            bootstrap.join("paste_staging").join("temp.png"),
            b"TRANSIENT",
        )?;
        fs::write(bootstrap.join("wakeup.signal"), b"toggle")?;

        let default_paths = AppPaths::from_root_with_meta(
            bootstrap.clone(),
            bootstrap.clone(),
            DataDirSource::OsDefault,
        );

        let plan = inspect_and_plan_storage_switch(&default_paths, &custom_d)?;
        assert_eq!(plan.mode, StorageSwitchMode::MigrateCurrent);
        assert!(!plan.target_is_default);
        assert!(plan.estimated_bytes > 0);

        stage_pending_storage_switch(&bootstrap, &plan)?;
        let notice = reconcile_pending_storage_migration_in(&bootstrap)?;
        assert_eq!(
            notice,
            Some(MigrationNotice {
                kind: MigrationNoticeKind::Migrated,
                target_dir: custom_d.clone(),
                detail: None,
            })
        );

        // Verify pointer switched and all persistent files arrived intact on D drive.
        let cfg = load_storage_location_config(&bootstrap)?;
        assert_eq!(cfg.custom_data_dir.as_deref(), Some(custom_d.as_path()));
        assert!(cfg.pending_migration.is_none());
        assert_eq!(
            fs::read(custom_d.join("history.db"))?,
            b"SQLITE_HISTORY_PAYLOAD"
        );
        assert_eq!(
            fs::read(custom_d.join("vault.db"))?,
            b"SQLITE_VAULT_PAYLOAD"
        );
        assert_eq!(
            fs::read(custom_d.join("vault.key.json"))?,
            b"{\"kdf\":\"argon2id\"}"
        );
        assert_eq!(
            fs::read(custom_d.join(".master.key"))?,
            b"32_BYTE_MASTER_KEY_MATERIAL_____"
        );
        assert_eq!(
            fs::read(custom_d.join("blobs").join("ab").join("img1.png"))?,
            b"PNGDATA"
        );
        assert_eq!(
            fs::read(custom_d.join("plugins").join("ocr").join("plugin.json"))?,
            b"{}"
        );
        // Transient entries (including diagnostic logs and update staging) were NOT copied.
        assert!(!custom_d.join("logs").exists());
        assert!(!custom_d.join("updates").exists());
        assert!(!custom_d.join("paste_staging").exists());
        assert!(!custom_d.join("wakeup.signal").exists());

        // C drive old heavy files and disposable transient caches were cleaned, leaving only `storage-location.toml`.
        assert!(storage_location_pointer_path(&bootstrap).is_file());
        assert!(!bootstrap.join("history.db").exists());
        assert!(!bootstrap.join("vault.db").exists());
        assert!(!bootstrap.join("blobs").exists());
        assert!(!bootstrap.join("logs").exists());
        assert!(!bootstrap.join("paste_staging").exists());

        // Consuming notice clears `last_notice` once.
        let taken = take_last_migration_notice(&bootstrap);
        assert_eq!(
            taken.as_ref().map(|n| n.kind),
            Some(MigrationNoticeKind::Migrated)
        );
        assert_eq!(take_last_migration_notice(&bootstrap), None);

        // Now restore back to default directory.
        let custom_paths = AppPaths::from_root_with_meta(
            custom_d.clone(),
            bootstrap.clone(),
            DataDirSource::CustomPointer,
        );
        let restore_plan = plan_restore_default_storage(&custom_paths)?;
        assert!(restore_plan.target_is_default);
        assert_eq!(restore_plan.mode, StorageSwitchMode::MigrateCurrent);

        stage_pending_storage_switch(&bootstrap, &restore_plan)?;
        let restore_notice = reconcile_pending_storage_migration_in(&bootstrap)?;
        assert_eq!(
            restore_notice.as_ref().map(|n| n.kind),
            Some(MigrationNoticeKind::RestoredDefault)
        );
        let final_cfg = load_storage_location_config(&bootstrap)?;
        assert!(final_cfg.custom_data_dir.is_none());
        assert_eq!(
            fs::read(bootstrap.join("history.db"))?,
            b"SQLITE_HISTORY_PAYLOAD"
        );
        assert!(!custom_d.join("history.db").exists());
        Ok(())
    }

    #[test]
    fn attach_existing_dataset_switches_pointer_without_overwriting_target() -> TestResult {
        let sandbox = unique_temp_dir("attach_existing");
        let _guard = TempCleanup(sandbox.clone());

        let bootstrap = sandbox.join("default_dir");
        let existing_d = sandbox.join("existing_d_dir");
        fs::create_dir_all(&bootstrap)?;
        fs::create_dir_all(&existing_d)?;
        fs::write(bootstrap.join("history.db"), b"FRESH_EMPTY_DB")?;
        fs::write(existing_d.join("history.db"), b"TREASURED_EXISTING_DB")?;

        let paths = AppPaths::from_root_with_meta(
            bootstrap.clone(),
            bootstrap.clone(),
            DataDirSource::OsDefault,
        );
        let plan = inspect_and_plan_storage_switch(&paths, &existing_d)?;
        assert_eq!(plan.mode, StorageSwitchMode::AttachExisting);

        stage_pending_storage_switch(&bootstrap, &plan)?;
        let notice = reconcile_pending_storage_migration_in(&bootstrap)?;
        assert_eq!(
            notice.as_ref().map(|n| n.kind),
            Some(MigrationNoticeKind::AttachedExisting)
        );
        // Existing database on D drive was NOT overwritten, and source C drive remains intact.
        assert_eq!(
            fs::read(existing_d.join("history.db"))?,
            b"TREASURED_EXISTING_DB"
        );
        assert_eq!(fs::read(bootstrap.join("history.db"))?, b"FRESH_EMPTY_DB");
        Ok(())
    }

    #[test]
    fn failed_migration_rolls_back_cleanly_and_preserves_original_data() -> TestResult {
        let sandbox = unique_temp_dir("rollback_on_err");
        let _guard = TempCleanup(sandbox.clone());

        let bootstrap = sandbox.join("default_dir");
        fs::create_dir_all(&bootstrap)?;
        fs::write(bootstrap.join("history.db"), b"PRECIOUS_DATA")?;

        // Force failure by blocking `to_dir` with a regular file after staging.
        let blocked_target = sandbox.join("blocked_target");
        fs::write(&blocked_target, b"i am a file blocking mkdir")?;

        let cfg = StorageLocationConfig {
            version: POINTER_SCHEMA_VERSION,
            custom_data_dir: None,
            pending_migration: Some(PendingStorageMigration {
                from_dir: bootstrap.clone(),
                to_dir: blocked_target.clone(),
                target_is_default: false,
                mode: StorageSwitchMode::MigrateCurrent,
            }),
            last_notice: None,
        };
        save_storage_location_config_atomic(&bootstrap, &cfg)?;

        let notice = reconcile_pending_storage_migration_in(&bootstrap)?;
        assert!(matches!(
            notice,
            Some(MigrationNotice {
                kind: MigrationNoticeKind::RolledBackError,
                ..
            })
        ));
        let after = load_storage_location_config(&bootstrap)?;
        assert!(after.custom_data_dir.is_none());
        assert!(after.pending_migration.is_none());
        assert_eq!(fs::read(bootstrap.join("history.db"))?, b"PRECIOUS_DATA");
        Ok(())
    }

    #[test]
    fn counterexample_migration_skips_oversized_logs_and_updates_and_cleans_source_transients()
    -> TestResult {
        let sandbox = unique_temp_dir("skip_oversized_logs_updates");
        let _guard = TempCleanup(sandbox.clone());

        let bootstrap = sandbox.join("c_drive");
        let target_d = sandbox.join("d_drive");
        fs::create_dir_all(bootstrap.join("logs"))?;
        fs::create_dir_all(bootstrap.join("updates"))?;
        fs::write(bootstrap.join("history.db"), b"USER_HISTORY_14MB")?;
        fs::write(
            bootstrap.join("logs").join("clipboardx.log.2026-12-06"),
            vec![b'E'; 128 * 1024],
        )?;
        fs::write(
            bootstrap
                .join("updates")
                .join(".unverified-release-0.8.4.part"),
            vec![b'U'; 64 * 1024],
        )?;

        let paths = AppPaths::from_root_with_meta(
            bootstrap.clone(),
            bootstrap.clone(),
            DataDirSource::OsDefault,
        );
        let plan = inspect_and_plan_storage_switch(&paths, &target_d)?;
        assert_eq!(plan.mode, StorageSwitchMode::MigrateCurrent);
        assert_eq!(
            plan.estimated_bytes,
            b"USER_HISTORY_14MB".len() as u64,
            "estimated migration size must exclude diagnostic logs and update staging"
        );

        stage_pending_storage_switch(&bootstrap, &plan)?;
        let notice = reconcile_pending_storage_migration_in(&bootstrap)?;
        assert_eq!(
            notice.as_ref().map(|n| n.kind),
            Some(MigrationNoticeKind::Migrated)
        );
        assert_eq!(fs::read(target_d.join("history.db"))?, b"USER_HISTORY_14MB");
        assert!(!target_d.join("logs").exists());
        assert!(!target_d.join("updates").exists());
        assert!(!bootstrap.join("logs").exists());
        assert!(!bootstrap.join("updates").exists());
        assert!(storage_location_pointer_path(&bootstrap).is_file());
        Ok(())
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

        #[test]
        fn property_migration_excludes_transients_and_matches_exact_persistent_bytes(
            history_len in 1usize..4096,
            blob_len in 1usize..2048,
            log_len in 1usize..8192,
            update_len in 1usize..8192,
            staging_len in 1usize..4096,
        ) {
            let sandbox = unique_temp_dir("prop_transient_exclude");
            let _guard = TempCleanup(sandbox.clone());

            let bootstrap = sandbox.join("src_drive");
            let target = sandbox.join("dst_drive");
            proptest::prop_assert!(fs::create_dir_all(bootstrap.join("blobs")).is_ok());
            proptest::prop_assert!(fs::create_dir_all(bootstrap.join("logs")).is_ok());
            proptest::prop_assert!(fs::create_dir_all(bootstrap.join("updates")).is_ok());
            proptest::prop_assert!(fs::create_dir_all(bootstrap.join("paste_staging")).is_ok());

            let history_bytes = vec![b'H'; history_len];
            let blob_bytes = vec![b'B'; blob_len];
            proptest::prop_assert!(fs::write(bootstrap.join("history.db"), &history_bytes).is_ok());
            proptest::prop_assert!(fs::write(bootstrap.join("blobs").join("item.bin"), &blob_bytes).is_ok());
            proptest::prop_assert!(fs::write(bootstrap.join("logs").join("clipboardx.log.2026-12-06"), vec![b'L'; log_len]).is_ok());
            proptest::prop_assert!(fs::write(bootstrap.join("updates").join("staged.bin"), vec![b'U'; update_len]).is_ok());
            proptest::prop_assert!(fs::write(bootstrap.join("paste_staging").join("tmp.png"), vec![b'P'; staging_len]).is_ok());

            let paths = AppPaths::from_root_with_meta(
                bootstrap.clone(),
                bootstrap.clone(),
                DataDirSource::OsDefault,
            );
            let plan = inspect_and_plan_storage_switch(&paths, &target);
            proptest::prop_assert!(plan.is_ok());
            if let Ok(plan) = plan {
                proptest::prop_assert_eq!(plan.mode, StorageSwitchMode::MigrateCurrent);
                proptest::prop_assert_eq!(
                    plan.estimated_bytes,
                    (history_len + blob_len) as u64
                );
                proptest::prop_assert!(stage_pending_storage_switch(&bootstrap, &plan).is_ok());
                let notice = reconcile_pending_storage_migration_in(&bootstrap);
                proptest::prop_assert!(notice.is_ok());
                let actual_history = fs::read(target.join("history.db")).ok();
                proptest::prop_assert_eq!(
                    actual_history.as_deref(),
                    Some(history_bytes.as_slice())
                );
                let actual_blob = fs::read(target.join("blobs").join("item.bin")).ok();
                proptest::prop_assert_eq!(
                    actual_blob.as_deref(),
                    Some(blob_bytes.as_slice())
                );
                proptest::prop_assert!(!target.join("logs").exists());
                proptest::prop_assert!(!target.join("updates").exists());
                proptest::prop_assert!(!target.join("paste_staging").exists());
                proptest::prop_assert!(!bootstrap.join("logs").exists());
                proptest::prop_assert!(!bootstrap.join("updates").exists());
                proptest::prop_assert!(!bootstrap.join("paste_staging").exists());
                proptest::prop_assert!(storage_location_pointer_path(&bootstrap).is_file());
            }
        }
    }

    #[test]
    fn counterexample_migrate_current_refuses_to_clobber_existing_dataset_in_target_dir()
    -> TestResult {
        let bootstrap = unique_temp_dir("conflict_boot");
        let target = unique_temp_dir("conflict_target");
        fs::write(bootstrap.join("history.db"), b"source-history-v1")?;
        fs::write(
            target.join("history.db"),
            b"existing-target-history-precious",
        )?;

        let cfg = StorageLocationConfig {
            pending_migration: Some(PendingStorageMigration {
                from_dir: bootstrap.clone(),
                to_dir: target.clone(),
                target_is_default: false,
                mode: StorageSwitchMode::MigrateCurrent,
            }),
            ..StorageLocationConfig::default()
        };
        save_storage_location_config_atomic(&bootstrap, &cfg)?;

        let notice = reconcile_pending_storage_migration_in(&bootstrap)?
            .ok_or("expected RolledBackError notice")?;
        assert_eq!(notice.kind, MigrationNoticeKind::RolledBackError);
        assert_eq!(
            fs::read(target.join("history.db"))?,
            b"existing-target-history-precious"
        );
        assert_eq!(
            fs::read(bootstrap.join("history.db"))?,
            b"source-history-v1"
        );

        let _ = fs::remove_dir_all(&bootstrap);
        let _ = fs::remove_dir_all(&target);
        Ok(())
    }
}
