//! Production startup artifact-recovery integration tests exercising
//! `run_startup_artifact_recovery` and `spawn_engine_actor` against realistic data directories,
//! foreign temp files, and redirected sandbox sentinels.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cbx_config::AppPaths;
use cbx_config::fs_atomic::{SweepStatus, unique_temp_path};
use cbx_domain::{AppConfig, PlatformCapabilities};
use cbx_host::host::storage_worker::{run_startup_artifact_recovery, spawn_engine_actor};
use cbx_storage::{BlobStore, CasRecoveryStatus, HistoryStore};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct StartupSandbox {
    root: PathBuf,
    redirect_links: Vec<PathBuf>,
}

impl StartupSandbox {
    fn new(tag: &str) -> std::io::Result<Self> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "cbx_host_startup_recovery_{tag}_{}_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            redirect_links: Vec::new(),
        })
    }

    fn create_dir_redirect(&mut self, link: &Path, target: &Path) -> std::io::Result<()> {
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent)?;
        }
        create_dir_redirect_os(link, target)?;
        self.redirect_links.push(link.to_path_buf());
        Ok(())
    }
}

impl Drop for StartupSandbox {
    fn drop(&mut self) {
        for link in self.redirect_links.iter().rev() {
            let _ = remove_dir_redirect_os(link);
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[cfg(windows)]
fn create_dir_redirect_os(link: &Path, target: &Path) -> std::io::Result<()> {
    let output = std::process::Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(link)
        .arg(target)
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "mklink /J failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn create_dir_redirect_os(link: &Path, target: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn remove_dir_redirect_os(link: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(link).is_ok() {
        fs::remove_dir(link)
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn remove_dir_redirect_os(link: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(link).is_ok() {
        fs::remove_file(link)
    } else {
        Ok(())
    }
}

#[test]
fn production_startup_recovery_and_spawn_engine_actor_respect_ownership_boundaries() -> TestResult {
    let mut sandbox = StartupSandbox::new("prod_entry")?;
    let data_dir = sandbox.root.join("data");
    let paths = AppPaths::from_root(data_dir.clone());
    fs::create_dir_all(&paths.blobs_dir)?;

    // Place owned expired temp, unknown same-format temp, unrelated backup temp, and active locked temp.
    let owned_tmp = unique_temp_path(&paths.config_path, "config.toml");
    let unknown_tmp = data_dir.join(".foreign_doc.toml.3210.4.tmp");
    let backup_tmp = data_dir.join(".backup.tmp");
    let active_tmp = unique_temp_path(
        &paths.data_dir.join("window-state.toml"),
        "window-state.toml",
    );
    fs::write(&owned_tmp, b"stale-owned-config-tmp")?;
    fs::write(&unknown_tmp, b"foreign-same-format-tmp")?;
    fs::write(&backup_tmp, b"foreign-backup-tmp")?;
    let active_handle = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(&active_tmp)?;
    active_handle.try_lock()?;

    // Place a valid orphan blob in `aa` plus an outside sentinel reached through redirected shard `cc`.
    let valid_hash = format!("aa{}", "5".repeat(62));
    let shard_aa = paths.blobs_dir.join("aa");
    fs::create_dir_all(&shard_aa)?;
    let orphan_blob = shard_aa.join(format!("{valid_hash}.blob"));
    fs::write(&orphan_blob, b"expired-orphan-blob")?;

    let sentinel_dir = sandbox.root.join("outside_sentinel_cc");
    fs::create_dir_all(&sentinel_dir)?;
    let cc_hash = format!("cc{}", "6".repeat(62));
    let sentinel_blob = sentinel_dir.join(format!("{cc_hash}.blob"));
    fs::write(&sentinel_blob, b"outside-sentinel-bytes")?;
    sandbox.create_dir_redirect(&paths.blobs_dir.join("cc"), &sentinel_dir)?;

    // 1. Direct production startup-recovery pass with expired grace (`Duration::ZERO`).
    {
        let blobs = Arc::new(BlobStore::new(paths.blobs_dir.clone())?);
        let store = HistoryStore::open(&paths.history_db_path, blobs)?;
        let report = run_startup_artifact_recovery(&paths, &store, Duration::ZERO);

        assert_eq!(report.temp_sweep.status, SweepStatus::Complete);
        assert_eq!(report.temp_sweep.removed_files, 1);
        assert_eq!(report.temp_sweep.skipped_active_writers, 1);
        let cas = report.cas_recovery?;
        assert_eq!(cas.status, CasRecoveryStatus::Incomplete);
        assert_eq!(cas.removed_orphan_blobs, 1);
        assert!(cas.skipped_redirected_entries >= 1);
    }

    assert!(!owned_tmp.exists());
    assert!(!orphan_blob.exists());
    assert!(active_tmp.exists());
    assert_eq!(fs::read(&unknown_tmp)?, b"foreign-same-format-tmp");
    assert_eq!(fs::read(&backup_tmp)?, b"foreign-backup-tmp");
    assert_eq!(fs::read(&sentinel_blob)?, b"outside-sentinel-bytes");
    drop(active_handle);

    // 2. Full production `spawn_engine_actor` bootstrap must succeed even with redirected shard
    //    and foreign files present, preserving all non-owned artifacts.
    let (actor, _creds) = spawn_engine_actor(
        &paths,
        AppConfig::default(),
        &PlatformCapabilities::windows_desktop(),
        true,
        None,
        || Ok(()),
    )?;
    assert_eq!(actor.snapshot_handle().load_full().total_clip_count, 0);
    drop(actor);

    assert_eq!(fs::read(&unknown_tmp)?, b"foreign-same-format-tmp");
    assert_eq!(fs::read(&backup_tmp)?, b"foreign-backup-tmp");
    assert_eq!(fs::read(&sentinel_blob)?, b"outside-sentinel-bytes");

    Ok(())
}

#[test]
fn disconnected_migration_source_preserves_pointer_and_recovers_original_history() -> TestResult {
    use cbx_config::{PendingStorageMigration, StorageLocationConfig, StorageSwitchMode};
    use cbx_domain::{ClipboardPayload, ClipboardXError, OsKind};
    use cbx_updater::try_acquire_update_session_lock;

    let sandbox = StartupSandbox::new("source_disconnected")?;
    let source = sandbox.root.join("source");
    let offline = sandbox.root.join("offline");
    let target = sandbox.root.join("target");
    let bootstrap = sandbox.root.join("ClipboardX");
    let paths = AppPaths::from_root(source.clone());
    fs::create_dir_all(&paths.blobs_dir)?;
    let start = |p: &AppPaths| {
        spawn_engine_actor(
            p,
            AppConfig::default(),
            &PlatformCapabilities::windows_desktop(),
            true,
            None,
            || Ok(()),
        )
    };
    let text = "synthetic long migration payload ".repeat(3000);
    let id = {
        let (writer, _credentials) = start(&paths)?;
        let id = writer.create_text_item(text.clone(), "", None)?;
        writer.shutdown();
        id
    };
    cbx_config::save_storage_location_config_atomic(
        &bootstrap,
        &StorageLocationConfig {
            custom_data_dir: Some(source.clone()),
            pending_migration: Some(PendingStorageMigration {
                from_dir: source.clone(),
                to_dir: target.clone(),
                target_is_default: false,
                mode: StorageSwitchMode::MigrateCurrent,
            }),
            ..StorageLocationConfig::default()
        },
    )?;
    let pointer = cbx_config::storage_location_pointer_path(&bootstrap);
    let saved = fs::read(&pointer)?;
    let environment =
        |key: &str| (key == "LOCALAPPDATA").then(|| sandbox.root.as_os_str().to_owned());
    let resolve = || {
        let mut locks = std::collections::BTreeMap::new();
        let (p, _) = AppPaths::reconcile_and_resolve_with_inputs(
            OsKind::Windows,
            &[],
            None,
            environment,
            |dir| {
                if !locks.contains_key(dir) {
                    locks.insert(
                        dir.to_owned(),
                        try_acquire_update_session_lock(dir)
                            .ok_or_else(|| ClipboardXError::config("busy"))?,
                    );
                }
                Ok(())
            },
        )?;
        Ok::<_, ClipboardXError>((p, locks))
    };
    fs::rename(&source, &offline)?;
    let disconnected = resolve();
    assert!(
        disconnected.is_err(),
        "startup selected an empty directory after losing the source"
    );
    assert!(AppPaths::resolve_with_inputs(OsKind::Windows, &[], None, environment).is_err());
    assert_eq!(fs::read(&pointer)?, saved);
    assert!(!source.exists() && !target.exists());
    fs::rename(&offline, &source)?;
    for _ in 0..2 {
        let (active, _locks) = resolve()?;
        assert_eq!(active.data_dir, target);
        let (reader, _credentials) = start(&active)?;
        let ClipboardPayload::Text { plain } = reader.load_write_batch(id, true, None)?.primary
        else {
            return Err("unexpected payload".into());
        };
        assert_eq!(plain, text);
        assert_eq!(reader.current_snapshot().total_clip_count, 1);
        reader.shutdown();
    }
    Ok(())
}
