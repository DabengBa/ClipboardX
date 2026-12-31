#![cfg(all(feature = "test-support", feature = "fault-injection"))]
//! End-to-end persistence boundary crash injection and production startup recovery verification.
//!
//! Spawns isolated child processes armed at each production persistence boundary via
//! `fault-injection` hooks, verifies each child publishes a correlated ready marker and stays
//! parked before crossing the boundary, terminates the child externally from the parent, and
//! reopens the crashed data directory through both the production startup pipeline
//! (`spawn_engine_actor_with_audit` / `AppRuntime::new_for_headless_ui_test`) and the standalone
//! recovery entrypoint (`run_startup_artifact_recovery`) across repeated passes.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cbx_config::fault_point::observer::{BoundaryHit, observe};
use cbx_config::{AppPaths, ConfigStore};
use cbx_domain::{
    AppConfig, CapturedClipboardEvent, ClipboardPayload, CreateTextCommand, DeleteItemCommand,
    FilterTab, PlatformCapabilities, SecretStorePolicy,
};
use cbx_engine::{CoreEngine, VaultService};
use cbx_host::host::storage_worker::{
    EngineAuditBootstrapTuning, run_startup_artifact_recovery, spawn_engine_actor_with_audit,
};
use cbx_host::runtime::AppRuntime;
use cbx_host::test_support::IsolatedTestDir;
use cbx_storage::{BlobStore, CasAuditBudget, HistoryStore, OsSecretStore, VaultStore};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const HOST_CRASH_SCENARIO_ENV: &str = "CBX_HOST_CRASH_SCENARIO";
const HOST_CRASH_DIR_ENV: &str = "CBX_HOST_CRASH_DIR";

fn make_test_caps() -> PlatformCapabilities {
    let mut caps = PlatformCapabilities::windows_desktop();
    caps.secret_store_policy = SecretStorePolicy::LocalProtectedFileWithKeyringMigration;
    caps
}

fn make_large_text_event(tag: &str, ts_ms: i64) -> CapturedClipboardEvent {
    let body = format!("{tag}:").repeat(16_384);
    CapturedClipboardEvent {
        payload: ClipboardPayload::Text { plain: body },
        native_formats: Vec::new(),
        source_app_name: Some("HostCrashSuite".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: ts_ms,
    }
}

fn open_direct_services(
    dir: &Path,
) -> Result<(HistoryStore, VaultService), Box<dyn std::error::Error>> {
    let paths = AppPaths::from_root(dir.to_path_buf());
    let blobs = Arc::new(BlobStore::new(paths.blobs_dir)?);
    let store = HistoryStore::open(&paths.history_db_path, blobs)?;
    let vault_store = VaultStore::new(paths.vault_db_path);
    let secret = Arc::new(OsSecretStore::local_file_only(dir));
    Ok((store, VaultService::new(vault_store, secret)))
}

fn parse_detail_field<'a>(detail: &'a str, key: &str) -> Option<&'a str> {
    detail
        .split(';')
        .find_map(|part| part.strip_prefix(&format!("{key}=")))
}

fn age_file_mtime(path: &Path, age_secs: u64) -> TestResult {
    let target = SystemTime::now()
        .checked_sub(Duration::from_secs(age_secs))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let file = fs::OpenOptions::new().write(true).open(path)?;
    file.set_modified(target)?;
    Ok(())
}

fn run_host_child_and_kill_at_boundary(
    scenario: &str,
    stage: &str,
    filter: &str,
    dir: &Path,
    run_id: &str,
) -> Result<BoundaryHit, Box<dyn std::error::Error>> {
    let ready_file = dir.join(format!("host_fault_ready_{run_id}.marker"));
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg("--exact")
        .arg("fault_boundary_child_runner")
        .arg("--nocapture")
        .env(HOST_CRASH_SCENARIO_ENV, scenario)
        .env(HOST_CRASH_DIR_ENV, dir);
    let hit = observe(
        &mut cmd,
        &ready_file,
        run_id,
        stage,
        filter,
        Duration::from_secs(20),
        || {},
    )?;
    Ok(hit)
}

fn fast_audit_budget() -> CasAuditBudget {
    CasAuditBudget {
        max_slice_duration: Duration::from_millis(50),
        max_entries_per_slice: 128,
        max_bytes_per_slice: 4 * 1024 * 1024,
        max_lock_hold: Duration::from_millis(50),
        max_retries: 3,
        inter_slice_yield: Duration::ZERO,
    }
}

fn oplog_state(store: &HistoryStore) -> Result<(usize, i64), Box<dyn std::error::Error>> {
    let (events, max_seq) = store
        .sync_oplog()
        .export_sync_events_since(0, i64::MAX, 0, 10_000)?;
    Ok((events.len(), max_seq))
}

#[test]
fn fault_boundary_child_runner() -> TestResult {
    let Ok(scenario) = std::env::var(HOST_CRASH_SCENARIO_ENV) else {
        return Ok(());
    };
    let dir_str = std::env::var(HOST_CRASH_DIR_ENV)?;
    let dir = Path::new(&dir_str);

    match scenario.as_str() {
        "config_before_atomic_rename" => {
            let paths = AppPaths::from_root(dir.to_path_buf());
            let cfg_store = ConfigStore::new(paths.config_path);
            let mut next_cfg = cfg_store.load_or_default()?;
            next_cfg.portable.retention.max_items = 999;
            cfg_store.save(&next_cfg)?;
            Ok(())
        }
        "blob_before_atomic_rename" => {
            let (store, vault) = open_direct_services(dir)?;
            let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
            let _ = engine.ingest_event(make_large_text_event(
                "host-blob-before-rename",
                1_740_000_002_000,
            ))?;
            Ok(())
        }
        "after_blob_before_tx_commit" => {
            let (store, vault) = open_direct_services(dir)?;
            let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
            let _ = engine.ingest_event(make_large_text_event(
                "host-after-blob-before-tx",
                1_740_000_003_000,
            ))?;
            Ok(())
        }
        "inside_sqlite_tx_before_commit" => {
            let (store, vault) = open_direct_services(dir)?;
            let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
            let _ = engine.ingest_event(make_large_text_event(
                "host-inside-tx-uncommitted",
                1_740_000_004_000,
            ))?;
            Ok(())
        }
        "after_commit_before_receipt" => {
            let (store, vault) = open_direct_services(dir)?;
            let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
            let _ = engine.execute_create_text(CreateTextCommand::new(
                "host-committed-before-receipt",
                "receipt-lost-alias",
                None,
            ));
            Ok(())
        }
        "after_delete_commit_before_gc" => {
            let (store, vault) = open_direct_services(dir)?;
            let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
            let target = store
                .clips()
                .query_summaries(FilterTab::All, None, "", 10)?
                .into_iter()
                .find(|s| s.preview_text.contains("host-delete-target"))
                .ok_or("missing seeded delete target")?;
            let _ = engine.execute_delete_item(DeleteItemCommand::new(target.id));
            Ok(())
        }
        "during_gc_unlink" => {
            let (store, vault) = open_direct_services(dir)?;
            let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
            let target = store
                .clips()
                .query_summaries(FilterTab::All, None, "", 10)?
                .into_iter()
                .find(|s| s.preview_text.contains("host-unlink-target"))
                .ok_or("missing seeded unlink target")?;
            let _ = engine.execute_delete_item(DeleteItemCommand::new(target.id));
            Ok(())
        }
        other => Err(format!("unknown host crash scenario: {other}").into()),
    }
}

// Reopen with fresh connections on every pass, including the standalone recovery path.
fn verify_reopens(dir: &Path, hit: &BoundaryHit, expected_rows: usize) -> TestResult {
    let paths = AppPaths::from_root(dir.to_owned());
    let config = ConfigStore::new(paths.config_path.clone());
    let expected_retention = config.load_or_default()?.portable.retention.max_items;
    let (rows, oplog) = {
        let (store, _vault) = open_direct_services(dir)?;
        (
            store
                .clips()
                .query_summaries(FilterTab::All, None, "", 10)?,
            store
                .sync_oplog()
                .export_sync_events_since(0, i64::MAX, 0, 10_000)?,
        )
    };
    assert_eq!(rows.len(), expected_rows);
    for pass in 1..=2 {
        {
            let (actor, _creds, audit) = spawn_engine_actor_with_audit(
                &paths,
                config.load_or_default()?,
                &make_test_caps(),
                None,
                EngineAuditBootstrapTuning {
                    isolated_local_secret: true,
                    queue_limits: cbx_engine::EngineQueueLimits::default(),
                    audit_budget: fast_audit_budget(),
                },
                || Ok(()),
            )?;
            let report = audit.wait_for_completion();
            let count = actor.current_snapshot().total_clip_count;
            actor.shutdown();
            let cas = report.ok_or("missing repeated startup audit")?.cas_report;
            assert_eq!(count as usize, expected_rows);
            assert!(cas.dangling_refs.is_empty());
            assert_eq!(cas.removed_orphan_blobs, 0);
            assert_eq!(cas.removed_temp_files, 0);
            assert_eq!(cas.removed_stale_pending_markers, 0);
        }
        for entry in ["production", "standalone"] {
            let (store, _vault) = open_direct_services(dir)?;
            if entry == "standalone" {
                let audit = run_startup_artifact_recovery(&paths, &store, Duration::from_secs(600));
                assert_eq!(audit.temp_sweep.removed_files, 0);
                let cas = audit.cas_recovery?;
                assert!(cas.dangling_refs.is_empty());
                assert_eq!(cas.removed_orphan_blobs, 0);
                assert_eq!(cas.removed_temp_files, 0);
                assert_eq!(cas.removed_stale_pending_markers, 0);
            }
            assert_eq!(
                config.load_or_default()?.portable.retention.max_items,
                expected_retention
            );
            assert_eq!(
                store
                    .clips()
                    .query_summaries(FilterTab::All, None, "", 10)?,
                rows
            );
            assert_eq!(
                store
                    .sync_oplog()
                    .export_sync_events_since(0, i64::MAX, 0, 10_000)?,
                oplog
            );
            println!(
                "RECOVERY_REOPEN run_id={} entry={entry} pass={pass} rows={} events={} seq={}",
                hit.run_id,
                rows.len(),
                oplog.0.len(),
                oplog.1
            );
        }
    }
    Ok(())
}

#[test]
fn real_pre_commit_boundaries_recover_via_production_startup_and_standalone_entry() -> TestResult {
    // 1a. ConfigStore::save interrupted after fsync and before atomic rename.
    {
        let dir = IsolatedTestDir::new("host_b1a_config_rename");
        let paths = AppPaths::from_root(dir.path());
        let cfg_store = ConfigStore::new(paths.config_path.clone());
        let mut baseline = AppConfig::default();
        baseline.portable.retention.max_items = 777;
        cfg_store.save(&baseline)?;

        let hit = run_host_child_and_kill_at_boundary(
            "config_before_atomic_rename",
            "before_atomic_rename",
            "config.toml",
            &dir.path(),
            "host-b1a-config",
        )?;
        let tmp_str = parse_detail_field(&hit.detail, "tmp").ok_or("missing tmp path")?;
        let tmp_path = Path::new(tmp_str);
        assert!(
            tmp_path.exists(),
            "real config atomic temp must remain on disk"
        );
        assert_eq!(
            cfg_store.load_or_default()?.portable.retention.max_items,
            777,
            "previous committed config must remain intact with zero partial write"
        );

        age_file_mtime(tmp_path, 900)?;
        let (actor, _creds, audit) = spawn_engine_actor_with_audit(
            &paths,
            cfg_store.load_or_default()?,
            &make_test_caps(),
            None,
            EngineAuditBootstrapTuning {
                isolated_local_secret: true,
                queue_limits: cbx_engine::EngineQueueLimits::default(),
                audit_budget: fast_audit_budget(),
            },
            || Ok(()),
        )?;
        let _ = audit.wait_for_completion();
        actor.shutdown();
        assert!(
            !tmp_path.exists(),
            "production startup must sweep expired owned config temp file"
        );
        assert_eq!(
            cfg_store.load_or_default()?.portable.retention.max_items,
            777
        );

        let (store, _vault) = open_direct_services(&dir.path())?;
        let standalone = run_startup_artifact_recovery(&paths, &store, Duration::from_secs(600));
        assert_eq!(standalone.temp_sweep.removed_files, 0);
        assert!(standalone.cas_recovery?.dangling_refs.is_empty());
        drop((store, _vault));
        verify_reopens(&dir.path(), &hit, 0)?;
    }

    // 1b. CAS blob atomic write interrupted before rename.
    {
        let dir = IsolatedTestDir::new("host_b1b_blob_rename");
        let paths = AppPaths::from_root(dir.path());
        {
            let (store, vault) = open_direct_services(&dir.path())?;
            let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
            let _ = engine.ingest_event(make_large_text_event(
                "host-baseline-blob",
                1_740_000_001_000,
            ))?;
        }
        let hit = run_host_child_and_kill_at_boundary(
            "blob_before_atomic_rename",
            "before_atomic_rename",
            ".blob",
            &dir.path(),
            "host-b1b-blob",
        )?;
        let tmp_str = parse_detail_field(&hit.detail, "tmp").ok_or("missing tmp path")?;
        let tmp_path = Path::new(tmp_str);
        assert!(tmp_path.exists());
        age_file_mtime(tmp_path, 900)?;

        let (actor, _creds, audit) = spawn_engine_actor_with_audit(
            &paths,
            AppConfig::default(),
            &make_test_caps(),
            None,
            EngineAuditBootstrapTuning {
                isolated_local_secret: true,
                queue_limits: cbx_engine::EngineQueueLimits::default(),
                audit_budget: fast_audit_budget(),
            },
            || Ok(()),
        )?;
        let audit_report = audit
            .wait_for_completion()
            .ok_or("expected background audit completion report")?;
        assert!(audit_report.cas_report.dangling_refs.is_empty());
        assert_eq!(audit_report.cas_report.removed_temp_files, 1);
        assert!(!tmp_path.exists());
        assert_eq!(actor.current_snapshot().total_clip_count, 1);
        actor.shutdown();
        verify_reopens(&dir.path(), &hit, 1)?;
    }

    // 2. Blob persisted with fresh pending marker before SQLite tx starts.
    {
        let dir = IsolatedTestDir::new("host_b2_blob_before_tx");
        let paths = AppPaths::from_root(dir.path());
        let hit = run_host_child_and_kill_at_boundary(
            "after_blob_before_tx_commit",
            "after_blob_before_tx_commit",
            "",
            &dir.path(),
            "host-b2-blob-before-tx",
        )?;
        let orphan_hash = parse_detail_field(&hit.detail, "blob").ok_or("missing blob hash")?;

        let pending_file = paths
            .blobs_dir
            .join(".pending")
            .join(format!("{orphan_hash}.pending"));
        let blob_file = paths
            .blobs_dir
            .join(&orphan_hash[..2])
            .join(format!("{orphan_hash}.blob"));
        assert!(pending_file.exists());
        assert!(blob_file.exists());
        // Age only the `.blob` file so production startup proves the fresh `.pending` marker
        // alone blocks orphan reclamation.
        age_file_mtime(&blob_file, 900)?;

        // First production startup while pending marker is fresh: preserve pending blob.
        {
            let (actor, _creds, audit) = spawn_engine_actor_with_audit(
                &paths,
                AppConfig::default(),
                &make_test_caps(),
                None,
                EngineAuditBootstrapTuning {
                    isolated_local_secret: true,
                    queue_limits: cbx_engine::EngineQueueLimits::default(),
                    audit_budget: fast_audit_budget(),
                },
                || Ok(()),
            )?;
            let rep = audit
                .wait_for_completion()
                .ok_or("expected fresh audit report")?;
            assert_eq!(actor.current_snapshot().total_clip_count, 0);
            assert_eq!(rep.cas_report.skipped_pending_blobs, 1);
            assert_eq!(rep.cas_report.removed_orphan_blobs, 0);
            assert!(pending_file.exists());
            assert!(blob_file.exists());
            actor.shutdown();
        }

        // Now age the pending marker past grace as well, then verify production startup reclaims.
        age_file_mtime(&pending_file, 900)?;

        {
            let (actor, _creds, audit) = spawn_engine_actor_with_audit(
                &paths,
                AppConfig::default(),
                &make_test_caps(),
                None,
                EngineAuditBootstrapTuning {
                    isolated_local_secret: true,
                    queue_limits: cbx_engine::EngineQueueLimits::default(),
                    audit_budget: fast_audit_budget(),
                },
                || Ok(()),
            )?;
            let rep = audit
                .wait_for_completion()
                .ok_or("expected expired audit report")?;
            assert!(rep.cas_report.dangling_refs.is_empty());
            assert_eq!(rep.cas_report.removed_stale_pending_markers, 1);
            assert_eq!(rep.cas_report.removed_orphan_blobs, 1);
            assert!(!blob_file.exists());
            actor.shutdown();
        }

        // Repeated standalone recovery produces zero additional business or blob mutations.
        let (store, _vault) = open_direct_services(&dir.path())?;
        let r1 = run_startup_artifact_recovery(&paths, &store, Duration::from_secs(600));
        assert_eq!(r1.cas_recovery?.removed_orphan_blobs, 0);
        assert_eq!(store.clips().total_count()?, 0);
        assert_eq!(oplog_state(&store)?, (0, 0));
        drop((store, _vault));
        verify_reopens(&dir.path(), &hit, 0)?;
    }

    // 3. Killed inside real SQLite IMMEDIATE transaction before tx.commit().
    {
        let dir = IsolatedTestDir::new("host_b3_inside_tx");
        let paths = AppPaths::from_root(dir.path());
        {
            let (store, vault) = open_direct_services(&dir.path())?;
            let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
            let _ = engine.ingest_event(make_large_text_event(
                "host-inside-tx-baseline",
                1_740_000_001_000,
            ))?;
        }
        let hit = run_host_child_and_kill_at_boundary(
            "inside_sqlite_tx_before_commit",
            "inside_sqlite_tx_before_commit",
            "",
            &dir.path(),
            "host-b3-inside-tx",
        )?;
        let staged_blob = parse_detail_field(&hit.detail, "blob").ok_or("missing staged blob")?;

        let rt = AppRuntime::new_for_headless_ui_test(dir.path())?;
        assert_eq!(
            rt.render_snapshot().total_clip_count,
            1,
            "uncommitted transaction must not appear after production runtime reopen"
        );
        rt.shutdown_gracefully();

        let (store, _vault) = open_direct_services(&dir.path())?;
        assert_eq!(store.clips().total_count()?, 1);
        let oplog_before = oplog_state(&store)?;
        assert_eq!(oplog_before.0, 1);
        assert!(store.blobs().exists(staged_blob));

        let pending_file = paths
            .blobs_dir
            .join(".pending")
            .join(format!("{staged_blob}.pending"));
        let blob_file = paths
            .blobs_dir
            .join(&staged_blob[..2])
            .join(format!("{staged_blob}.blob"));
        age_file_mtime(&pending_file, 900)?;
        age_file_mtime(&blob_file, 900)?;

        let r1 = run_startup_artifact_recovery(&paths, &store, Duration::from_secs(600));
        let cas1 = r1.cas_recovery?;
        assert!(cas1.dangling_refs.is_empty());
        assert_eq!(cas1.removed_orphan_blobs, 1);
        let r2 = run_startup_artifact_recovery(&paths, &store, Duration::from_secs(600));
        let cas2 = r2.cas_recovery?;
        assert!(cas2.dangling_refs.is_empty());
        assert_eq!(cas2.removed_orphan_blobs, 0);
        assert_eq!(oplog_state(&store)?, oplog_before);
        drop((store, _vault));
        verify_reopens(&dir.path(), &hit, 1)?;
    }

    Ok(())
}

#[test]
fn real_post_commit_and_gc_boundaries_converge_without_replay_or_data_loss() -> TestResult {
    // 4. Killed after SQLite commit before receipt delivery to caller.
    {
        let dir = IsolatedTestDir::new("host_b4_commit_before_receipt");
        let paths = AppPaths::from_root(dir.path());
        let hit = run_host_child_and_kill_at_boundary(
            "after_commit_before_receipt",
            "after_commit_before_receipt",
            "",
            &dir.path(),
            "host-b4-commit-before-receipt",
        )?;

        // Reopen via production AppRuntime and verify authoritative state without blind replay.
        let rt = AppRuntime::new_for_headless_ui_test(dir.path())?;
        let snap = rt.render_snapshot();
        assert_eq!(snap.total_clip_count, 1);
        assert_eq!(snap.clips.len(), 1);
        assert_eq!(snap.clips[0].alias, "receipt-lost-alias");
        rt.shutdown_gracefully();

        let (store, _vault) = open_direct_services(&dir.path())?;
        let oplog_before = oplog_state(&store)?;
        assert_eq!(oplog_before.0, 1);
        let r1 = run_startup_artifact_recovery(&paths, &store, Duration::from_secs(600));
        assert!(r1.cas_recovery?.dangling_refs.is_empty());
        let r2 = run_startup_artifact_recovery(&paths, &store, Duration::from_secs(600));
        assert!(r2.cas_recovery?.dangling_refs.is_empty());
        assert_eq!(store.clips().total_count()?, 1);
        assert_eq!(oplog_state(&store)?, oplog_before);
        drop((store, _vault));
        verify_reopens(&dir.path(), &hit, 1)?;
    }

    // 5. Killed after delete commit before post-commit GC starts.
    {
        let dir = IsolatedTestDir::new("host_b5_delete_before_gc");
        let paths = AppPaths::from_root(dir.path());
        let (keep_id, keep_hash, keep_bytes, del_id, del_hash) = {
            let (store, vault) = open_direct_services(&dir.path())?;
            let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
            let keep_id = engine
                .ingest_event(make_large_text_event(
                    "host-keep-survivor",
                    1_740_000_005_000,
                ))?
                .ok_or("expected keep clip")?;
            let del_id = engine
                .ingest_event(make_large_text_event(
                    "host-delete-target",
                    1_740_000_006_000,
                ))?
                .ok_or("expected delete clip")?;
            let keep_hash = store
                .clips()
                .load_item_formats(keep_id)?
                .into_iter()
                .find_map(|f| f.blob_hash)
                .ok_or("expected keep blob hash")?;
            let keep_bytes = store.blobs().get_bytes(&keep_hash)?;
            let del_hash = store
                .clips()
                .load_item_formats(del_id)?
                .into_iter()
                .find_map(|f| f.blob_hash)
                .ok_or("expected del blob hash")?;
            (keep_id, keep_hash, keep_bytes, del_id, del_hash)
        };

        let hit = run_host_child_and_kill_at_boundary(
            "after_delete_commit_before_gc",
            "after_delete_commit_before_gc",
            &del_hash,
            &dir.path(),
            "host-b5-delete-before-gc",
        )?;
        assert_eq!(
            parse_detail_field(&hit.detail, "blob"),
            Some(del_hash.as_str())
        );

        let del_blob_file = paths
            .blobs_dir
            .join(&del_hash[..2])
            .join(format!("{del_hash}.blob"));
        assert!(del_blob_file.exists());
        age_file_mtime(&del_blob_file, 900)?;

        // Production startup audit reclaims deleted orphan while keeping survivor intact.
        {
            let (actor, _creds, audit) = spawn_engine_actor_with_audit(
                &paths,
                AppConfig::default(),
                &make_test_caps(),
                None,
                EngineAuditBootstrapTuning {
                    isolated_local_secret: true,
                    queue_limits: cbx_engine::EngineQueueLimits::default(),
                    audit_budget: fast_audit_budget(),
                },
                || Ok(()),
            )?;
            let rep = audit
                .wait_for_completion()
                .ok_or("expected post-delete audit completion")?;
            assert!(rep.cas_report.dangling_refs.is_empty());
            assert_eq!(rep.cas_report.removed_orphan_blobs, 1);
            assert_eq!(actor.current_snapshot().total_clip_count, 1);
            actor.shutdown();
        }

        // Verify deleted item never resurrects, survivor is byte-identical, and repeat recovery is idempotent.
        let (store, _vault) = open_direct_services(&dir.path())?;
        assert!(store.clips().get_item(del_id).is_err());
        assert!(store.clips().get_item(keep_id).is_ok());
        assert_eq!(store.blobs().get_bytes(&keep_hash)?, keep_bytes);
        assert!(!store.blobs().exists(&del_hash));

        let oplog_after = oplog_state(&store)?;
        let r1 = run_startup_artifact_recovery(&paths, &store, Duration::from_secs(600));
        assert_eq!(r1.cas_recovery?.removed_orphan_blobs, 0);
        let r2 = run_startup_artifact_recovery(&paths, &store, Duration::from_secs(600));
        assert_eq!(r2.cas_recovery?.removed_orphan_blobs, 0);
        assert_eq!(store.clips().total_count()?, 1);
        assert_eq!(oplog_state(&store)?, oplog_after);
        drop((store, _vault));
        verify_reopens(&dir.path(), &hit, 1)?;
    }

    // 6. Killed during post-commit GC unlink while holding cross-process L0/L1 locks.
    {
        let dir = IsolatedTestDir::new("host_b6_during_gc_unlink");
        let paths = AppPaths::from_root(dir.path());
        let (keep_id, keep_hash, keep_bytes, del_id, del_hash) = {
            let (store, vault) = open_direct_services(&dir.path())?;
            let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
            let keep_id = engine
                .ingest_event(make_large_text_event(
                    "host-keep-during-unlink",
                    1_740_000_007_000,
                ))?
                .ok_or("expected keep clip")?;
            let del_id = engine
                .ingest_event(make_large_text_event(
                    "host-unlink-target",
                    1_740_000_008_000,
                ))?
                .ok_or("expected unlink clip")?;
            let keep_hash = store
                .clips()
                .load_item_formats(keep_id)?
                .into_iter()
                .find_map(|f| f.blob_hash)
                .ok_or("expected keep blob hash")?;
            let keep_bytes = store.blobs().get_bytes(&keep_hash)?;
            let del_hash = store
                .clips()
                .load_item_formats(del_id)?
                .into_iter()
                .find_map(|f| f.blob_hash)
                .ok_or("expected del blob hash")?;
            (keep_id, keep_hash, keep_bytes, del_id, del_hash)
        };

        let hit = run_host_child_and_kill_at_boundary(
            "during_gc_unlink",
            "during_gc_unlink",
            &del_hash,
            &dir.path(),
            "host-b6-gc-unlink",
        )?;
        assert_eq!(
            parse_detail_field(&hit.detail, "blob"),
            Some(del_hash.as_str())
        );

        let del_blob_file = paths
            .blobs_dir
            .join(&del_hash[..2])
            .join(format!("{del_hash}.blob"));
        assert!(del_blob_file.exists());
        age_file_mtime(&del_blob_file, 900)?;

        // Production startup must acquire locks immediately (OS released killed process locks)
        // and reclaim the orphaned blob cleanly.
        {
            let (actor, _creds, audit) = spawn_engine_actor_with_audit(
                &paths,
                AppConfig::default(),
                &make_test_caps(),
                None,
                EngineAuditBootstrapTuning {
                    isolated_local_secret: true,
                    queue_limits: cbx_engine::EngineQueueLimits::default(),
                    audit_budget: fast_audit_budget(),
                },
                || Ok(()),
            )?;
            let rep = audit
                .wait_for_completion()
                .ok_or("expected post-unlink-kill audit completion")?;
            assert!(rep.cas_report.dangling_refs.is_empty());
            assert_eq!(rep.cas_report.removed_orphan_blobs, 1);
            assert_eq!(actor.current_snapshot().total_clip_count, 1);
            actor.shutdown();
        }

        let (store, _vault) = open_direct_services(&dir.path())?;
        assert!(store.clips().get_item(del_id).is_err());
        assert!(store.clips().get_item(keep_id).is_ok());
        assert_eq!(store.blobs().get_bytes(&keep_hash)?, keep_bytes);
        assert!(!store.blobs().exists(&del_hash));

        let oplog_after = oplog_state(&store)?;
        let r1 = run_startup_artifact_recovery(&paths, &store, Duration::from_secs(600));
        assert_eq!(r1.cas_recovery?.removed_orphan_blobs, 0);
        let r2 = run_startup_artifact_recovery(&paths, &store, Duration::from_secs(600));
        assert_eq!(r2.cas_recovery?.removed_orphan_blobs, 0);
        assert_eq!(store.clips().total_count()?, 1);
        assert_eq!(oplog_state(&store)?, oplog_after);
        drop((store, _vault));
        verify_reopens(&dir.path(), &hit, 1)?;
    }

    Ok(())
}
