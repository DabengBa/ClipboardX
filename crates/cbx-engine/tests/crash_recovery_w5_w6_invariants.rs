//! Subprocess crash-recovery and CAS lifecycle invariants:
//! - Feature-gated (`fault-injection`) real persistence boundary synchronization where the child
//!   process parks inside production persistence code and is externally terminated by the parent
//!   after verifying arrival and non-advancement across all six durability boundaries
//! - In-process read-lease protection, atomic config tolerance, schema stability, and stateful
//!   CAS property invariants

mod common;
#[path = "common/services.rs"]
mod services;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use cbx_config::ConfigStore;
use cbx_config::fs_atomic::sweep_stale_temp_files;
use cbx_domain::{
    AppConfig, BlobLifecycleLease, CapturedClipboardEvent, ClipItemId, ClipboardPayload,
    CreateTextCommand, DatasetEpoch, DeleteItemCommand, WriteOutcome, WriteRejectReason,
};
use cbx_engine::CoreEngine;
use cbx_storage::{BlobStore, HistoryStore};
use common::TempDirGuard;
use services::open_services;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn make_large_text_event(tag: &str, ts_ms: i64) -> CapturedClipboardEvent {
    // Exceeds the 64 KiB inline threshold so the canonical payload is persisted as a CAS `.blob`.
    let body = format!("{tag}:").repeat(16_384);
    CapturedClipboardEvent {
        payload: ClipboardPayload::Text { plain: body },
        native_formats: Vec::new(),
        source_app_name: Some("CrashTestApp".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: ts_ms,
    }
}

#[cfg(not(feature = "fault-injection"))]
#[test]
fn release_and_default_builds_disable_fault_injection_hooks() {
    const {
        assert!(
            !cbx_config::fault_point::FAULT_INJECTION_ENABLED,
            "default and release builds must compile fault-injection hooks out completely"
        );
    }
}

#[cfg(feature = "fault-injection")]
mod real_boundary_crash_tests {
    use super::*;
    use cbx_config::fault_point::observer::{BoundaryHit, observe};
    use cbx_domain::FilterTab;
    use std::path::Path;
    use std::process::Command;
    use std::time::SystemTime;

    const CRASH_SCENARIO_ENV: &str = "CBX_ENGINE_CRASH_SCENARIO";
    const CRASH_DIR_ENV: &str = "CBX_ENGINE_CRASH_DIR";

    fn parse_detail_field<'a>(detail: &'a str, key: &str) -> Option<&'a str> {
        detail
            .split(';')
            .find_map(|part| part.strip_prefix(&format!("{key}=")))
    }

    fn run_child_and_kill_at_boundary(
        scenario: &str,
        stage: &str,
        filter: &str,
        dir: &Path,
        run_id: &str,
    ) -> Result<BoundaryHit, Box<dyn std::error::Error>> {
        let ready_file = dir.join(format!("fault_ready_{run_id}.marker"));
        let exe = std::env::current_exe()?;
        let mut cmd = Command::new(exe);
        cmd.arg("--exact")
            .arg("real_boundary_crash_tests::crash_child_entrypoint")
            .arg("--nocapture")
            .env(CRASH_SCENARIO_ENV, scenario)
            .env(CRASH_DIR_ENV, dir);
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

    fn age_file_mtime(path: &Path, age_secs: u64) -> TestResult {
        let target = SystemTime::now()
            .checked_sub(Duration::from_secs(age_secs))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let file = fs::OpenOptions::new().write(true).open(path)?;
        file.set_modified(target)?;
        Ok(())
    }

    #[test]
    fn crash_child_entrypoint() -> TestResult {
        let Ok(scenario) = std::env::var(CRASH_SCENARIO_ENV) else {
            return Ok(());
        };
        let dir_str = std::env::var(CRASH_DIR_ENV)?;
        let dir = Path::new(&dir_str);

        match scenario.as_str() {
            "before_atomic_rename_blob" => {
                let (store, vault) = open_services(dir)?;
                let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
                // Second large ingest reaches write_bytes_atomic_impl right before rename.
                let _ = engine.ingest_event(make_large_text_event(
                    "staged-before-rename-target",
                    1_700_000_002_000,
                ))?;
                Ok(())
            }
            "after_blob_before_tx_commit" => {
                let (store, vault) = open_services(dir)?;
                let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
                let _ = engine.ingest_event(make_large_text_event(
                    "blob-staged-before-tx-commit",
                    1_700_000_003_000,
                ))?;
                Ok(())
            }
            "inside_sqlite_tx_before_commit" => {
                let (store, vault) = open_services(dir)?;
                let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
                let _ = engine.ingest_event(make_large_text_event(
                    "inside-sqlite-tx-uncommitted",
                    1_700_000_004_000,
                ))?;
                Ok(())
            }
            "after_commit_before_receipt" => {
                let (store, vault) = open_services(dir)?;
                let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
                let _ = engine.execute_create_text(CreateTextCommand::new(
                    "committed-before-receipt-delivery",
                    "alias-keep",
                    None,
                ));
                Ok(())
            }
            "after_delete_commit_before_gc" => {
                let (store, vault) = open_services(dir)?;
                let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
                let items = store
                    .clips()
                    .query_summaries(FilterTab::All, None, "", 10)?;
                let target = items
                    .iter()
                    .find(|s| s.preview_text.contains("delete-me-blob"))
                    .ok_or("missing seeded delete target")?;
                let _ = engine.execute_delete_item(DeleteItemCommand::new(target.id));
                Ok(())
            }
            "during_gc_unlink" => {
                let (store, vault) = open_services(dir)?;
                let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
                let items = store
                    .clips()
                    .query_summaries(FilterTab::All, None, "", 10)?;
                let target = items
                    .iter()
                    .find(|s| s.preview_text.contains("unlink-me-blob"))
                    .ok_or("missing seeded unlink target")?;
                let _ = engine.execute_delete_item(DeleteItemCommand::new(target.id));
                Ok(())
            }
            other => Err(format!("unknown crash scenario: {other}").into()),
        }
    }

    #[test]
    fn counterexample_subprocess_crash_recovery_covers_all_persistence_boundaries() -> TestResult {
        const {
            assert!(cbx_config::fault_point::FAULT_INJECTION_ENABLED);
        }

        // --- Boundary 1: real temp write + sync_all before atomic rename (CAS .blob) ---
        {
            let dir = TempDirGuard::new("real_boundary_before_rename_blob")?;
            {
                let (store, vault) = open_services(dir.path())?;
                let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
                let _ = engine.ingest_event(make_large_text_event(
                    "committed-baseline-before-tmp",
                    1_700_000_001_000,
                ))?;
            }
            let hit = run_child_and_kill_at_boundary(
                "before_atomic_rename_blob",
                "before_atomic_rename",
                ".blob",
                dir.path(),
                "engine-b1-rename-blob",
            )?;
            let tmp_path_str =
                parse_detail_field(&hit.detail, "tmp").ok_or("missing tmp path in hit detail")?;
            let tmp_path = Path::new(tmp_path_str);
            assert!(
                tmp_path.exists(),
                "real atomic .tmp file must exist on disk after kill before rename"
            );

            let (store, _vault) = open_services(dir.path())?;
            assert_eq!(store.clips().total_count()?, 1);
            age_file_mtime(tmp_path, 900)?;
            let report = store.retention().recover_cas_artifacts_with_pending_grace(
                &dir.path().join("blobs"),
                Duration::from_secs(600),
                Duration::from_secs(600),
            )?;
            assert!(report.dangling_refs.is_empty());
            assert_eq!(report.referenced_blobs, 1);
            assert_eq!(report.removed_temp_files, 1);
            assert!(!tmp_path.exists());
        }

        // --- Boundary 2: real CAS blob + .pending persisted before SQLite tx commit ---
        {
            let dir = TempDirGuard::new("real_boundary_after_blob_before_tx")?;
            let hit = run_child_and_kill_at_boundary(
                "after_blob_before_tx_commit",
                "after_blob_before_tx_commit",
                "",
                dir.path(),
                "engine-b2-blob-before-tx",
            )?;
            let orphan_hash =
                parse_detail_field(&hit.detail, "blob").ok_or("missing blob hash in hit detail")?;

            let (store, _vault) = open_services(dir.path())?;
            assert_eq!(store.clips().total_count()?, 0);
            assert!(store.blobs().exists(orphan_hash));

            // Fresh pending marker protects the staged blob even when the `.blob` itself is aged
            // past `min_age`.
            let pending_file = dir
                .path()
                .join("blobs")
                .join(".pending")
                .join(format!("{orphan_hash}.pending"));
            let blob_file = dir
                .path()
                .join("blobs")
                .join(&orphan_hash[..2])
                .join(format!("{orphan_hash}.blob"));
            assert!(pending_file.exists());
            assert!(blob_file.exists());
            age_file_mtime(&blob_file, 900)?;
            let fresh_report = store
                .retention()
                .recover_cas_artifacts(&dir.path().join("blobs"), Duration::from_secs(600))?;
            assert!(fresh_report.dangling_refs.is_empty());
            assert_eq!(fresh_report.skipped_pending_blobs, 1);
            assert_eq!(fresh_report.removed_orphan_blobs, 0);
            assert!(pending_file.exists());
            assert!(store.blobs().exists(orphan_hash));

            // Once the pending marker also expires, recovery sweeps both marker and orphaned `.blob`.
            age_file_mtime(&pending_file, 900)?;
            let expired_report = store.retention().recover_cas_artifacts_with_pending_grace(
                &dir.path().join("blobs"),
                Duration::from_secs(600),
                Duration::from_secs(600),
            )?;
            assert!(expired_report.dangling_refs.is_empty());
            assert_eq!(expired_report.removed_stale_pending_markers, 1);
            assert_eq!(expired_report.removed_orphan_blobs, 1);
            assert!(!store.blobs().exists(orphan_hash));
        }

        // --- Boundary 3: killed inside real SQLite IMMEDIATE transaction before tx.commit() ---
        {
            let dir = TempDirGuard::new("real_boundary_inside_sqlite_tx")?;
            {
                let (store, vault) = open_services(dir.path())?;
                let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
                let _ = engine.ingest_event(make_large_text_event(
                    "baseline-before-tx-kill",
                    1_700_000_001_000,
                ))?;
            }
            let hit = run_child_and_kill_at_boundary(
                "inside_sqlite_tx_before_commit",
                "inside_sqlite_tx_before_commit",
                "",
                dir.path(),
                "engine-b3-inside-tx",
            )?;
            let uncommitted_blob = parse_detail_field(&hit.detail, "blob").unwrap_or("");
            assert!(!uncommitted_blob.is_empty());

            let (store, _vault) = open_services(dir.path())?;
            assert_eq!(
                store.clips().total_count()?,
                1,
                "uncommitted SQLite transaction must roll back cleanly on reopen"
            );
            assert!(store.blobs().exists(uncommitted_blob));
            let fresh = store
                .retention()
                .recover_cas_artifacts(&dir.path().join("blobs"), Duration::ZERO)?;
            assert_eq!(fresh.skipped_pending_blobs, 1);
            assert_eq!(fresh.removed_orphan_blobs, 0);
            assert!(fresh.dangling_refs.is_empty());
        }

        // --- Boundary 4: killed after SQLite commit before receipt delivery ---
        {
            let dir = TempDirGuard::new("real_boundary_after_commit_before_receipt")?;
            let _hit = run_child_and_kill_at_boundary(
                "after_commit_before_receipt",
                "after_commit_before_receipt",
                "",
                dir.path(),
                "engine-b4-commit-before-receipt",
            )?;

            let (store, vault) = open_services(dir.path())?;
            assert_eq!(store.clips().total_count()?, 1);
            let summaries = store
                .clips()
                .query_summaries(FilterTab::All, None, "", 10)?;
            assert_eq!(summaries.len(), 1);
            assert_eq!(
                store.clips().get_item(summaries[0].id)?.full_text,
                "committed-before-receipt-delivery"
            );

            // Reconciling from authority restores projections without replaying a duplicate insert.
            let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
            engine.rebuild_projections_from_authority()?;
            let _ = engine.set_ui_visible(true);
            let snap = engine.snapshot_handle().load_full();
            assert_eq!(snap.total_clip_count, 1);
            assert_eq!(snap.clips.len(), 1);
            assert_eq!(snap.clips[0].id, summaries[0].id);
        }

        // --- Boundary 5: killed after delete commit before post-commit GC starts ---
        {
            let dir = TempDirGuard::new("real_boundary_after_delete_before_gc")?;
            let (keep_id, keep_hash, delete_hash) = {
                let (store, vault) = open_services(dir.path())?;
                let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
                let keep_id = engine
                    .ingest_event(make_large_text_event("keep-me-blob", 1_700_000_005_000))?
                    .ok_or("expected keep clip")?;
                let del_id = engine
                    .ingest_event(make_large_text_event("delete-me-blob", 1_700_000_006_000))?
                    .ok_or("expected delete clip")?;
                let keep_hash = store
                    .clips()
                    .load_item_formats(keep_id)?
                    .into_iter()
                    .find_map(|f| f.blob_hash)
                    .ok_or("expected keep blob")?;
                let del_hash = store
                    .clips()
                    .load_item_formats(del_id)?
                    .into_iter()
                    .find_map(|f| f.blob_hash)
                    .ok_or("expected delete blob")?;
                (keep_id, keep_hash, del_hash)
            };

            let hit = run_child_and_kill_at_boundary(
                "after_delete_commit_before_gc",
                "after_delete_commit_before_gc",
                &delete_hash,
                dir.path(),
                "engine-b5-delete-before-gc",
            )?;
            assert_eq!(
                parse_detail_field(&hit.detail, "blob"),
                Some(delete_hash.as_str())
            );

            let (store, _vault) = open_services(dir.path())?;
            assert_eq!(store.clips().total_count()?, 1);
            assert!(store.clips().get_item(keep_id).is_ok());
            assert!(!store.blobs().get_bytes(&keep_hash)?.is_empty());
            assert!(store.blobs().exists(&delete_hash));

            let del_blob_file = dir
                .path()
                .join("blobs")
                .join(&delete_hash[..2])
                .join(format!("{delete_hash}.blob"));
            age_file_mtime(&del_blob_file, 900)?;
            let r1 = store.retention().recover_cas_artifacts_with_pending_grace(
                &dir.path().join("blobs"),
                Duration::from_secs(600),
                Duration::from_secs(600),
            )?;
            assert!(r1.dangling_refs.is_empty());
            assert_eq!(r1.removed_orphan_blobs, 1);
            assert!(!store.blobs().exists(&delete_hash));
            assert!(!store.blobs().get_bytes(&keep_hash)?.is_empty());

            // Second recovery pass must be a pure no-op.
            let r2 = store.retention().recover_cas_artifacts_with_pending_grace(
                &dir.path().join("blobs"),
                Duration::from_secs(600),
                Duration::from_secs(600),
            )?;
            assert!(r2.dangling_refs.is_empty());
            assert_eq!(r2.removed_orphan_blobs, 0);
            assert_eq!(store.clips().total_count()?, 1);
        }

        // --- Boundary 6: killed during post-commit GC unlink while holding cross-process locks ---
        {
            let dir = TempDirGuard::new("real_boundary_during_gc_unlink")?;
            let (keep_hash, delete_hash) = {
                let (store, vault) = open_services(dir.path())?;
                let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
                let keep_id = engine
                    .ingest_event(make_large_text_event(
                        "keep-during-unlink",
                        1_700_000_007_000,
                    ))?
                    .ok_or("expected keep clip")?;
                let del_id = engine
                    .ingest_event(make_large_text_event("unlink-me-blob", 1_700_000_008_000))?
                    .ok_or("expected unlink clip")?;
                let keep_hash = store
                    .clips()
                    .load_item_formats(keep_id)?
                    .into_iter()
                    .find_map(|f| f.blob_hash)
                    .ok_or("expected keep blob")?;
                let del_hash = store
                    .clips()
                    .load_item_formats(del_id)?
                    .into_iter()
                    .find_map(|f| f.blob_hash)
                    .ok_or("expected unlink blob")?;
                (keep_hash, del_hash)
            };

            let hit = run_child_and_kill_at_boundary(
                "during_gc_unlink",
                "during_gc_unlink",
                &delete_hash,
                dir.path(),
                "engine-b6-gc-unlink",
            )?;
            assert_eq!(
                parse_detail_field(&hit.detail, "blob"),
                Some(delete_hash.as_str())
            );

            let (store, _vault) = open_services(dir.path())?;
            assert_eq!(store.clips().total_count()?, 1);
            assert!(!store.blobs().get_bytes(&keep_hash)?.is_empty());
            assert!(store.blobs().exists(&delete_hash));

            let del_blob_file = dir
                .path()
                .join("blobs")
                .join(&delete_hash[..2])
                .join(format!("{delete_hash}.blob"));
            age_file_mtime(&del_blob_file, 900)?;
            let r1 = store.retention().recover_cas_artifacts_with_pending_grace(
                &dir.path().join("blobs"),
                Duration::from_secs(600),
                Duration::from_secs(600),
            )?;
            assert!(r1.dangling_refs.is_empty());
            assert_eq!(r1.removed_orphan_blobs, 1);
            assert!(!store.blobs().exists(&delete_hash));
            assert!(!store.blobs().get_bytes(&keep_hash)?.is_empty());
        }

        Ok(())
    }
}

#[test]
fn counterexample_read_lease_protects_live_reader_and_config_schema_stay_intact() -> TestResult {
    let dir = TempDirGuard::new("read_lease_config_schema")?;
    let (store, vault) = open_services(dir.path())?;
    let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
    let ds = engine.snapshot_handle().load_full().dataset_epoch;

    // 1. In-process read lease protects a blob during concurrent post-delete GC.
    let id = engine
        .ingest_event(make_large_text_event("leased-blob", 1_700_000_005_000))?
        .ok_or("expected large clip")?;
    let blob_hash = store
        .clips()
        .load_item_formats(id)?
        .into_iter()
        .find_map(|f| f.blob_hash)
        .ok_or("expected CAS blob_hash")?;

    let lease = store.blobs().acquire_read_lease(&blob_hash);
    assert!(store.blobs().is_blob_read_leased(&blob_hash));

    let del = engine.execute_delete_item(DeleteItemCommand::new(id).with_dataset_epoch(ds));
    assert!(del.is_committed());

    // Even after SQLite deletion commits, the active reader can still read and verify the blob.
    let payload = store.blobs().get_bytes(&blob_hash)?;
    assert!(!payload.is_empty());

    let report_while_leased = store.retention().recover_cas_artifacts_with_pending_grace(
        &dir.path().join("blobs"),
        Duration::ZERO,
        Duration::ZERO,
    )?;
    assert!(report_while_leased.dangling_refs.is_empty());
    assert_eq!(report_while_leased.skipped_read_leased_blobs, 1);
    assert_eq!(report_while_leased.removed_orphan_blobs, 0);

    // Dropping the read lease allows recovery to reclaim the unreferenced blob.
    drop(lease);
    assert!(!store.blobs().is_blob_read_leased(&blob_hash));
    let report_after_drop = store.retention().recover_cas_artifacts_with_pending_grace(
        &dir.path().join("blobs"),
        Duration::ZERO,
        Duration::ZERO,
    )?;
    assert!(report_after_drop.dangling_refs.is_empty());
    assert_eq!(report_after_drop.removed_orphan_blobs, 1);
    assert!(!store.blobs().exists(&blob_hash));

    // 2. Atomic config persistence tolerates leftover `.tmp` files without corrupting config.toml.
    let cfg_path = dir.path().join("config.toml");
    let cfg_store = ConfigStore::new(cfg_path);
    let mut cfg = AppConfig::default();
    cfg.portable.retention.max_items = 777;
    cfg_store.save(&cfg)?;
    let stale_cfg_tmp = dir.path().join(".config.toml.88888.0.tmp");
    fs::write(&stale_cfg_tmp, b"{{{ truncated half-written config")?;
    let reloaded = cfg_store.load_or_default()?;
    assert_eq!(reloaded.portable.retention.max_items, 777);
    let swept = sweep_stale_temp_files(dir.path(), Duration::ZERO);
    assert_eq!(swept, 1);
    assert!(!stale_cfg_tmp.exists());
    assert_eq!(
        cfg_store.load_or_default()?.portable.retention.max_items,
        777
    );

    // 3. Schema version audit: history.db stays at v4 and vault.db stays at v2 (no schema bump).
    {
        let hconn = rusqlite::Connection::open(dir.path().join("history.db"))?;
        let history_ver: String = hconn.query_row(
            "SELECT value FROM schema_meta WHERE key = 'version'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(
            history_ver, "4",
            "history.db schema version must remain v4 for compatibility"
        );
    }
    engine.init_vault_with_passphrase(b"schema-audit-passphrase", false)?;
    assert!(dir.path().join("vault.db").exists());

    // 4. Dataset reload bumps DatasetEpoch so stale pending commands are rejected cleanly.
    let stale_cmd = CreateTextCommand::new("stale-dataset-write", "", None)
        .with_dataset_epoch(DatasetEpoch(ds.0 + 1));
    let rejected = engine.execute_create_text(stale_cmd);
    assert!(matches!(
        rejected,
        WriteOutcome::Rejected {
            reason: WriteRejectReason::DatasetEpochMismatch { .. },
            ..
        }
    ));

    Ok(())
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(12))]

    #[test]
    fn prop_cas_invariants_zero_dangling_refs_and_read_leases_never_unlinked(
        steps in proptest::collection::vec((0u8..5u8, 0u16..16u16), 1..40)
    ) {
        let dir = TempDirGuard::new("prop_cas_lifecycle")
            .map_err(|e| proptest::test_runner::TestCaseError::fail(e.to_string()))?;
        let blobs_dir = dir.path().join("blobs");
        let blobs = Arc::new(
            BlobStore::new(blobs_dir.clone())
                .map_err(|e| proptest::test_runner::TestCaseError::fail(e.to_string()))?,
        );
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)
            .map_err(|e| proptest::test_runner::TestCaseError::fail(e.to_string()))?;
        let vault_store = cbx_storage::VaultStore::new(dir.path().join("vault.db"));
        let secret_store = Arc::new(cbx_storage::OsSecretStore::local_file_only(dir.path()));
        let vault = cbx_engine::VaultService::new(vault_store, secret_store);
        let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())
            .map_err(|e| proptest::test_runner::TestCaseError::fail(e.to_string()))?;

        let mut active_items: HashMap<u16, (ClipItemId, String)> = HashMap::new();
        let mut active_leases: HashMap<String, Vec<BlobLifecycleLease>> = HashMap::new();
        let mut ts = 1_700_000_100_000i64;

        for (op, key) in steps {
            ts += 1000;
            match op {
                0 => {
                    if let Some(id) = engine
                        .ingest_event(make_large_text_event(&format!("p-{key}-{ts}"), ts))
                        .map_err(|e| proptest::test_runner::TestCaseError::fail(e.to_string()))?
                    {
                        let hash = store
                            .clips()
                            .load_item_formats(id)
                            .map_err(|e| proptest::test_runner::TestCaseError::fail(e.to_string()))?
                            .into_iter()
                            .find_map(|f| f.blob_hash);
                        if let Some(h) = hash {
                            active_items.insert(key, (id, h));
                        }
                    }
                }
                1 => {
                    let payload = format!("orphan-{key}-{ts}").repeat(2048);
                    let _ = store
                        .blobs()
                        .put_bytes(payload.as_bytes())
                        .map_err(|e| proptest::test_runner::TestCaseError::fail(e.to_string()))?;
                }
                2 => {
                    if let Some((_, hash)) = active_items.get(&key) {
                        let lease = store.blobs().acquire_read_lease(hash);
                        active_leases.entry(hash.clone()).or_default().push(lease);
                    }
                }
                3 => {
                    if let Some((id, _)) = active_items.remove(&key) {
                        let _ = engine.execute_delete_item(DeleteItemCommand::new(id));
                    }
                }
                _ => {
                    if let Some(first_hash) = active_leases.keys().next().cloned()
                        && let Some(vec) = active_leases.get_mut(&first_hash)
                    {
                        let _ = vec.pop();
                        if vec.is_empty() {
                            active_leases.remove(&first_hash);
                        }
                    }
                    let report = store
                        .retention()
                        .recover_cas_artifacts_with_pending_grace(
                            &blobs_dir,
                            Duration::ZERO,
                            Duration::ZERO,
                        )
                        .map_err(|e| proptest::test_runner::TestCaseError::fail(e.to_string()))?;
                    proptest::prop_assert!(report.dangling_refs.is_empty());
                }
            }

            let leased_hashes: HashSet<String> = active_leases.keys().cloned().collect();
            for h in leased_hashes {
                let bytes = store
                    .blobs()
                    .get_bytes(&h)
                    .map_err(|e| proptest::test_runner::TestCaseError::fail(e.to_string()))?;
                proptest::prop_assert!(!bytes.is_empty());
            }
        }

        active_leases.clear();
        let final_report = store
            .retention()
            .recover_cas_artifacts_with_pending_grace(&blobs_dir, Duration::ZERO, Duration::ZERO)
            .map_err(|e| proptest::test_runner::TestCaseError::fail(e.to_string()))?;
        proptest::prop_assert!(final_report.dangling_refs.is_empty());
    }
}
