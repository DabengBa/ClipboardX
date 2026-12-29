//! Discriminating concurrency tests for cross-store and cross-process CAS reference
//! re-verification, reader-vs-reclamation mutual exclusion, crash-released OS leases, and
//! deadlock-free lock ordering (`L0(.gc.lock) -> L1(shard.lock) -> L2(SQLite conn)`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use cbx_domain::{ClipKind, NewFormatRecord, SmartSubtype};
use cbx_storage::{BlobStore, HistoryStore, NewClipRecord, StorageFaultStage};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const CHILD_MODE_ENV: &str = "CBX_CAS_MUTEX_CHILD_MODE";
const CHILD_DIR_ENV: &str = "CBX_CAS_MUTEX_CHILD_DIR";
const CHILD_HASH_ENV: &str = "CBX_CAS_MUTEX_CHILD_HASH";
const CHILD_READY_ENV: &str = "CBX_CAS_MUTEX_CHILD_READY";
const CHILD_RELEASE_ENV: &str = "CBX_CAS_MUTEX_CHILD_RELEASE";

struct SandboxDir {
    path: PathBuf,
}

impl SandboxDir {
    fn new(tag: &str) -> std::io::Result<Self> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "cbx_cas_mutex_{tag}_{}_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SandboxDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn synthetic_payload(tag: &str) -> Vec<u8> {
    format!("synthetic-cas-payload-{tag}-")
        .repeat(256)
        .into_bytes()
}

fn insert_blob_clip(
    store: &HistoryStore,
    hash: &str,
    payload_len: u64,
    tag: &str,
    ts_ms: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let rec = NewClipRecord {
        kind: ClipKind::Text,
        content_hash: format!("ch_{tag}_{ts_ms}"),
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: tag.to_owned(),
        search_text: tag.to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: Some("CasMutexTest".to_owned()),
        source_app_id: None,
        byte_size: payload_len,
        timestamp_ms: ts_ms,
        formats: vec![NewFormatRecord::canonical_blob(
            "text/plain",
            hash.to_owned(),
            payload_len,
        )],
    };
    let _ = store.clips().upsert_item(&rec)?;
    Ok(())
}

fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

/// Child helper entrypoint driven exclusively via environment variables for real OS multi-process
/// concurrency tests.
#[test]
fn cas_mutex_child_entrypoint() -> TestResult {
    let Ok(mode) = std::env::var(CHILD_MODE_ENV) else {
        return Ok(());
    };
    let dir = PathBuf::from(std::env::var(CHILD_DIR_ENV)?);
    let db_path = dir.join("history.db");
    let blobs_dir = dir.join("blobs");

    match mode.as_str() {
        "reref_and_commit" => {
            let expected_hash = std::env::var(CHILD_HASH_ENV)?;
            let payload = synthetic_payload("cross-process-reref");
            let blobs = Arc::new(BlobStore::new(blobs_dir)?);
            let store = HistoryStore::open(&db_path, blobs)?;
            let hash = store.blobs().put_bytes(&payload)?;
            assert_eq!(hash, expected_hash);
            insert_blob_clip(
                &store,
                &hash,
                payload.len() as u64,
                "child-reref-commit",
                1_700_000_000_200,
            )?;
            Ok(())
        }
        "hold_read_lease_until_release" => {
            let hash = std::env::var(CHILD_HASH_ENV)?;
            let ready_path = PathBuf::from(std::env::var(CHILD_READY_ENV)?);
            let release_path = PathBuf::from(std::env::var(CHILD_RELEASE_ENV)?);
            let expected = synthetic_payload("cross-process-reader");

            let blobs = Arc::new(BlobStore::new(blobs_dir)?);
            let lease = blobs.acquire_read_lease_checked(&hash)?;
            fs::write(&ready_path, b"ready")?;
            assert!(
                wait_for_file(&release_path, Duration::from_secs(10)),
                "parent did not signal release"
            );
            // Reader must still read and SHA-256-verify full payload after parent ran recovery.
            assert_eq!(blobs.get_bytes(&hash)?, expected);
            drop(lease);
            Ok(())
        }
        "hold_read_lease_until_killed" => {
            let hash = std::env::var(CHILD_HASH_ENV)?;
            let ready_path = PathBuf::from(std::env::var(CHILD_READY_ENV)?);
            let blobs = Arc::new(BlobStore::new(blobs_dir)?);
            let _lease = blobs.acquire_read_lease_checked(&hash)?;
            fs::write(&ready_path, b"ready")?;
            // Park until parent kills this child process to test OS automatic lease release.
            thread::sleep(Duration::from_secs(30));
            Ok(())
        }
        other => Err(format!("unknown child mode: {other}").into()),
    }
}

#[test]
fn cross_store_and_cross_process_rereferencing_orphan_mid_recovery_survives() -> TestResult {
    // --- Part 1: Independent HistoryStore handles in the same process ---
    {
        let dir = SandboxDir::new("a_indep_store")?;
        let db_path = dir.path().join("history.db");
        let blobs_dir = dir.path().join("blobs");

        let blobs_a = Arc::new(BlobStore::new(blobs_dir.clone())?);
        let store_a = HistoryStore::open(&db_path, blobs_a)?;
        let blobs_b = Arc::new(BlobStore::new(blobs_dir.clone())?);
        let store_b = HistoryStore::open(&db_path, blobs_b)?;

        let payload = synthetic_payload("indep-store-reref");
        let hash = store_a.blobs().put_bytes(&payload)?;
        store_a
            .blobs()
            .mark_blobs_committed(std::slice::from_ref(&hash));

        let re_referenced = AtomicBool::new(false);
        let report = store_a
            .retention()
            .recover_cas_artifacts_with_clock_and_hook(
                &blobs_dir,
                SystemTime::now(),
                Duration::ZERO,
                Duration::ZERO,
                |target| {
                    if !re_referenced.swap(true, Ordering::AcqRel)
                        && target.file_name().and_then(|n| n.to_str())
                            == Some(&format!("{hash}.blob"))
                    {
                        let _ = store_b.blobs().put_bytes(&payload);
                        let _ = insert_blob_clip(
                            &store_b,
                            &hash,
                            payload.len() as u64,
                            "store-b-reref",
                            1_700_000_000_100,
                        );
                    }
                },
            )?;

        assert!(re_referenced.load(Ordering::Acquire));
        assert_eq!(report.removed_orphan_blobs, 0);
        assert_eq!(store_b.blobs().get_bytes(&hash)?, payload);
    }

    // --- Part 2: Two independent OS processes sharing SQLite + blobs root ---
    {
        let dir = SandboxDir::new("a_cross_process")?;
        let db_path = dir.path().join("history.db");
        let blobs_dir = dir.path().join("blobs");

        let blobs_a = Arc::new(BlobStore::new(blobs_dir.clone())?);
        let store_a = HistoryStore::open(&db_path, blobs_a)?;

        let payload = synthetic_payload("cross-process-reref");
        let hash = store_a.blobs().put_bytes(&payload)?;
        store_a
            .blobs()
            .mark_blobs_committed(std::slice::from_ref(&hash));

        let exe = std::env::current_exe()?;
        let dir_path = dir.path().to_path_buf();
        let hash_for_child = hash.clone();
        let child_ran = AtomicBool::new(false);

        let report = store_a
            .retention()
            .recover_cas_artifacts_with_clock_and_hook(
                &blobs_dir,
                SystemTime::now(),
                Duration::ZERO,
                Duration::ZERO,
                |target| {
                    if !child_ran.swap(true, Ordering::AcqRel)
                        && target.file_name().and_then(|n| n.to_str())
                            == Some(&format!("{hash_for_child}.blob"))
                    {
                        let status = Command::new(&exe)
                            .arg("--exact")
                            .arg("cas_mutex_child_entrypoint")
                            .env(CHILD_MODE_ENV, "reref_and_commit")
                            .env(CHILD_DIR_ENV, &dir_path)
                            .env(CHILD_HASH_ENV, &hash_for_child)
                            .status();
                        assert!(
                            status.is_ok_and(|s| s.success()),
                            "child process B must commit re-reference cleanly"
                        );
                    }
                },
            )?;

        assert!(child_ran.load(Ordering::Acquire));
        assert_eq!(report.removed_orphan_blobs, 0);
        assert_eq!(store_a.blobs().get_bytes(&hash)?, payload);
    }

    // --- Part 3: Exclusive reclaimer acquires shard lock first; concurrent writer B blocks
    //     until A releases, then recreates and commits the blob cleanly ---
    {
        let dir = SandboxDir::new("a_exclusive_first")?;
        let db_path = dir.path().join("history.db");
        let blobs_dir = dir.path().join("blobs");

        let blobs_a = Arc::new(BlobStore::new(blobs_dir.clone())?);
        let store_a = HistoryStore::open(&db_path, blobs_a)?;
        let blobs_b = Arc::new(BlobStore::new(blobs_dir.clone())?);
        let store_b = HistoryStore::open(&db_path, blobs_b)?;

        let payload = synthetic_payload("exclusive-first-reref");
        let hash = store_a.blobs().put_bytes(&payload)?;
        store_a
            .blobs()
            .mark_blobs_committed(std::slice::from_ref(&hash));

        let entered_ex = Arc::new(Barrier::new(2));
        let entered_ex_cb = Arc::clone(&entered_ex);
        let release_ex = Arc::new(Barrier::new(2));
        let release_ex_cb = Arc::clone(&release_ex);

        store_a.set_fault_hook(Some(Arc::new(move |stage| {
            if stage == StorageFaultStage::BeforeGcUnlink {
                entered_ex_cb.wait();
                release_ex_cb.wait();
            }
            Ok(())
        })));

        let blobs_dir_a = blobs_dir.clone();
        let store_a_thread = store_a.clone();
        let handle_a = thread::spawn(move || {
            store_a_thread
                .retention()
                .recover_cas_artifacts_with_pending_grace(
                    &blobs_dir_a,
                    Duration::ZERO,
                    Duration::ZERO,
                )
        });

        // Wait until A holds L1(shard, EX) inside the protected reclaim boundary.
        entered_ex.wait();

        // Start independent writer B while A holds L1(shard, EX): B must wait for A to finish
        // unlinking and release L1(shard, EX), then recreate the blob and commit to SQLite.
        let b_finished = Arc::new(AtomicBool::new(false));
        let b_finished_flag = Arc::clone(&b_finished);
        let payload_b = payload.clone();
        let hash_b = hash.clone();
        let store_b_thread = store_b.clone();
        let handle_b = thread::spawn(move || -> Result<(), String> {
            let written = store_b_thread
                .blobs()
                .put_bytes(&payload_b)
                .map_err(|e| e.to_string())?;
            assert_eq!(written, hash_b);
            insert_blob_clip(
                &store_b_thread,
                &hash_b,
                payload_b.len() as u64,
                "writer-b-after-ex",
                1_700_000_000_300,
            )
            .map_err(|e| e.to_string())?;
            b_finished_flag.store(true, Ordering::Release);
            Ok(())
        });

        // Give B a brief window to contend on L1(shard, SH): it must stay blocked while A holds EX.
        thread::sleep(Duration::from_millis(60));
        assert!(
            !b_finished.load(Ordering::Acquire),
            "writer B must not bypass A's exclusive shard lock"
        );

        // Release A so A finishes unlinking and drops L1(shard, EX), unblocking B.
        release_ex.wait();
        let report_a = handle_a.join().map_err(|_| "thread A panicked")??;
        handle_b.join().map_err(|_| "thread B panicked")??;
        store_a.set_fault_hook(None);

        assert_eq!(report_a.removed_orphan_blobs, 1);
        assert_eq!(store_b.blobs().get_bytes(&hash)?, payload);
        assert_eq!(store_a.blobs().get_bytes(&hash)?, payload);
    }

    Ok(())
}

#[test]
fn reader_vs_reclamation_mutex_covers_clone_independent_store_cross_process_and_late_reader()
-> TestResult {
    // --- Part 1: Cloned handle + Independent BlobStore handle ---
    {
        let dir = SandboxDir::new("b_clone_and_indep")?;
        let db_path = dir.path().join("history.db");
        let blobs_dir = dir.path().join("blobs");

        let blobs_a = Arc::new(BlobStore::new(blobs_dir.clone())?);
        let blobs_clone = Arc::new((*blobs_a).clone());
        let blobs_indep = Arc::new(BlobStore::new(blobs_dir.clone())?);
        let store_a = HistoryStore::open(&db_path, blobs_a)?;

        let payload = synthetic_payload("reader-mutex");
        let hash = store_a.blobs().put_bytes(&payload)?;
        store_a
            .blobs()
            .mark_blobs_committed(std::slice::from_ref(&hash));

        // 1a. Cloned handle lease protects blob.
        let lease_clone = blobs_clone.acquire_read_lease(&hash);
        let r1 = store_a
            .retention()
            .recover_cas_artifacts_with_pending_grace(&blobs_dir, Duration::ZERO, Duration::ZERO)?;
        assert_eq!(r1.skipped_read_leased_blobs, 1);
        assert_eq!(r1.removed_orphan_blobs, 0);
        assert_eq!(blobs_clone.get_bytes(&hash)?, payload);
        drop(lease_clone);

        // 1b. Independent BlobStore handle lease protects blob across separate Arcs.
        let lease_indep = blobs_indep.acquire_read_lease(&hash);
        let r2 = store_a
            .retention()
            .recover_cas_artifacts_with_pending_grace(&blobs_dir, Duration::ZERO, Duration::ZERO)?;
        assert_eq!(r2.skipped_read_leased_blobs, 1);
        assert_eq!(r2.removed_orphan_blobs, 0);
        assert_eq!(blobs_indep.get_bytes(&hash)?, payload);
        drop(lease_indep);

        // 1c. Once all leases are released, orphan is reclaimed cleanly.
        let r3 = store_a
            .retention()
            .recover_cas_artifacts_with_pending_grace(&blobs_dir, Duration::ZERO, Duration::ZERO)?;
        assert_eq!(r3.removed_orphan_blobs, 1);
        assert!(!blobs_indep.exists(&hash));
    }

    // --- Part 2: Cross-process reader holds read lease while parent runs recovery ---
    {
        let dir = SandboxDir::new("b_cross_process_reader")?;
        let db_path = dir.path().join("history.db");
        let blobs_dir = dir.path().join("blobs");
        let ready_file = dir.path().join("reader_ready.flag");
        let release_file = dir.path().join("reader_release.flag");

        let blobs_a = Arc::new(BlobStore::new(blobs_dir.clone())?);
        let store_a = HistoryStore::open(&db_path, blobs_a)?;

        let payload = synthetic_payload("cross-process-reader");
        let hash = store_a.blobs().put_bytes(&payload)?;
        store_a
            .blobs()
            .mark_blobs_committed(std::slice::from_ref(&hash));

        let exe = std::env::current_exe()?;
        let mut child = Command::new(exe)
            .arg("--exact")
            .arg("cas_mutex_child_entrypoint")
            .env(CHILD_MODE_ENV, "hold_read_lease_until_release")
            .env(CHILD_DIR_ENV, dir.path())
            .env(CHILD_HASH_ENV, &hash)
            .env(CHILD_READY_ENV, &ready_file)
            .env(CHILD_RELEASE_ENV, &release_file)
            .spawn()?;

        assert!(
            wait_for_file(&ready_file, Duration::from_secs(10)),
            "child reader did not signal ready"
        );

        let report_while_child_reads = store_a
            .retention()
            .recover_cas_artifacts_with_pending_grace(&blobs_dir, Duration::ZERO, Duration::ZERO)?;
        assert_eq!(report_while_child_reads.skipped_read_leased_blobs, 1);
        assert_eq!(report_while_child_reads.removed_orphan_blobs, 0);

        fs::write(&release_file, b"go")?;
        let status = child.wait()?;
        assert!(
            status.success(),
            "child reader must verify full payload cleanly"
        );

        let report_after_child = store_a
            .retention()
            .recover_cas_artifacts_with_pending_grace(&blobs_dir, Duration::ZERO, Duration::ZERO)?;
        assert_eq!(report_after_child.removed_orphan_blobs, 1);
        assert!(!store_a.blobs().exists(&hash));
    }

    // --- Part 3: GC acquires exclusive lock first and pauses right before unlink;
    //     late readers either time out cleanly or wait until unlink finishes (zero torn reads) ---
    {
        let dir = SandboxDir::new("b_gc_first_late_reader")?;
        let db_path = dir.path().join("history.db");
        let blobs_dir = dir.path().join("blobs");

        let blobs_a = Arc::new(BlobStore::new(blobs_dir.clone())?);
        let store_a = HistoryStore::open(&db_path, blobs_a)?;
        let short_timeout_reader = Arc::new(BlobStore::with_lifecycle_lock_timeout(
            blobs_dir.clone(),
            Duration::from_millis(40),
        )?);
        let waiting_reader = Arc::new(BlobStore::new(blobs_dir.clone())?);

        let payload = synthetic_payload("gc-first-late-reader");
        let hash = store_a.blobs().put_bytes(&payload)?;
        store_a
            .blobs()
            .mark_blobs_committed(std::slice::from_ref(&hash));

        let entered = Arc::new(Barrier::new(2));
        let entered_cb = Arc::clone(&entered);
        let release = Arc::new(Barrier::new(2));
        let release_cb = Arc::clone(&release);

        store_a.set_fault_hook(Some(Arc::new(move |stage| {
            if stage == StorageFaultStage::BeforeGcUnlink {
                entered_cb.wait();
                release_cb.wait();
            }
            Ok(())
        })));

        let store_a_bg = store_a.clone();
        let blobs_dir_bg = blobs_dir.clone();
        let gc_handle = thread::spawn(move || {
            store_a_bg
                .retention()
                .recover_cas_artifacts_with_pending_grace(
                    &blobs_dir_bg,
                    Duration::ZERO,
                    Duration::ZERO,
                )
        });

        // Wait until GC holds L1(shard, EX) after passing reference checks and before unlinking.
        entered.wait();

        // Short-timeout late reader surfaces an explicit timeout error instead of a torn read.
        let short_err = short_timeout_reader.get_bytes(&hash);
        assert!(
            short_err.is_err(),
            "short-timeout reader must not read while GC holds exclusive shard lock"
        );

        // Waiting late reader blocks until GC unlinks and releases L1(shard, EX), then sees
        // clean unavailability rather than partial bytes.
        let waiting_done = Arc::new(AtomicBool::new(false));
        let waiting_done_flag = Arc::clone(&waiting_done);
        let hash_wait = hash.clone();
        let waiting_handle = thread::spawn(move || {
            let res = waiting_reader.get_bytes(&hash_wait);
            waiting_done_flag.store(true, Ordering::Release);
            res
        });

        thread::sleep(Duration::from_millis(50));
        assert!(
            !waiting_done.load(Ordering::Acquire),
            "waiting reader must remain blocked while GC holds exclusive shard lock"
        );

        release.wait();
        let gc_report = gc_handle.join().map_err(|_| "GC thread panicked")??;
        let wait_res = waiting_handle
            .join()
            .map_err(|_| "waiting reader panicked")?;
        store_a.set_fault_hook(None);

        assert_eq!(gc_report.removed_orphan_blobs, 1);
        assert!(
            wait_res.is_err(),
            "after GC finishes unlink, late reader must receive clean NotFound error"
        );
    }

    Ok(())
}

#[test]
fn killed_reader_releases_os_lease_and_opposite_schedule_stress_stays_deadlock_free() -> TestResult
{
    // --- Part 1: Child reader killed abruptly -> OS immediately releases L1(shard, SH) ---
    {
        let dir = SandboxDir::new("c_killed_reader")?;
        let db_path = dir.path().join("history.db");
        let blobs_dir = dir.path().join("blobs");
        let ready_file = dir.path().join("kill_ready.flag");

        let blobs_a = Arc::new(BlobStore::new(blobs_dir.clone())?);
        let store_a = HistoryStore::open(&db_path, blobs_a)?;
        let payload = synthetic_payload("killed-reader-payload");
        let hash = store_a.blobs().put_bytes(&payload)?;
        store_a
            .blobs()
            .mark_blobs_committed(std::slice::from_ref(&hash));

        let exe = std::env::current_exe()?;
        let mut child = Command::new(exe)
            .arg("--exact")
            .arg("cas_mutex_child_entrypoint")
            .env(CHILD_MODE_ENV, "hold_read_lease_until_killed")
            .env(CHILD_DIR_ENV, dir.path())
            .env(CHILD_HASH_ENV, &hash)
            .env(CHILD_READY_ENV, &ready_file)
            .spawn()?;

        assert!(wait_for_file(&ready_file, Duration::from_secs(10)));

        // While child is alive, recovery skips the orphan.
        let r_alive = store_a
            .retention()
            .recover_cas_artifacts_with_pending_grace(&blobs_dir, Duration::ZERO, Duration::ZERO)?;
        assert_eq!(r_alive.skipped_read_leased_blobs, 1);
        assert_eq!(r_alive.removed_orphan_blobs, 0);

        // Terminate child abruptly (no Drop runs); OS releases the file lock automatically.
        child.kill()?;
        let _ = child.wait()?;

        let r_after_kill = store_a
            .retention()
            .recover_cas_artifacts_with_pending_grace(&blobs_dir, Duration::ZERO, Duration::ZERO)?;
        assert_eq!(r_after_kill.skipped_read_leased_blobs, 0);
        assert_eq!(r_after_kill.removed_orphan_blobs, 1);
        assert!(!store_a.blobs().exists(&hash));
    }

    // --- Part 2: Four-thread opposite-schedule concurrency stress (staging writes, progressive
    //     plain merges, independent readers, and exclusive recovery) with zero deadlocks and
    //     100% readable committed references at the end ---
    {
        let dir = SandboxDir::new("c_deadlock_stress")?;
        let db_path = dir.path().join("history.db");
        let blobs_dir = dir.path().join("blobs");

        let setup_store =
            HistoryStore::open(&db_path, Arc::new(BlobStore::new(blobs_dir.clone())?))?;
        let stop = Arc::new(AtomicBool::new(false));
        let committed_hashes = Arc::new(std::sync::Mutex::new(Vec::<(String, Vec<u8>)>::new()));

        let start = Instant::now();

        // Thread 1: Independent Store staging blobs + committing rows.
        let t1_db = db_path.clone();
        let t1_blobs = blobs_dir.clone();
        let t1_hashes = Arc::clone(&committed_hashes);
        let t1 = thread::spawn(move || -> Result<(), String> {
            let store = HistoryStore::open(
                &t1_db,
                Arc::new(BlobStore::new(t1_blobs).map_err(|e| e.to_string())?),
            )
            .map_err(|e| e.to_string())?;
            for i in 0..30i64 {
                let payload = synthetic_payload(&format!("stress-w1-{i}"));
                let hash = store
                    .blobs()
                    .put_bytes(&payload)
                    .map_err(|e| e.to_string())?;
                insert_blob_clip(
                    &store,
                    &hash,
                    payload.len() as u64,
                    &format!("stress-w1-{i}"),
                    1_700_000_100_000 + i * 10,
                )
                .map_err(|e| e.to_string())?;
                if let Ok(mut list) = t1_hashes.lock() {
                    list.push((hash, payload));
                }
            }
            Ok(())
        });

        // Thread 2: Independent Store running progressive plain-text merges (exercises pre-fetch
        // outside SQLite conn lock).
        let t2_db = db_path.clone();
        let t2_blobs = blobs_dir.clone();
        let t2 = thread::spawn(move || -> Result<(), String> {
            let store = HistoryStore::open(
                &t2_db,
                Arc::new(BlobStore::new(t2_blobs).map_err(|e| e.to_string())?),
            )
            .map_err(|e| e.to_string())?;
            for i in 0..30i64 {
                let text = format!("merge-stress-body-{}", i % 5).repeat(1024);
                let hash = store
                    .blobs()
                    .put_bytes(text.as_bytes())
                    .map_err(|e| e.to_string())?;
                let rec = NewClipRecord {
                    kind: ClipKind::Text,
                    content_hash: format!("merge_ch_{i}"),
                    subtype: SmartSubtype::Plain,
                    detected_lang: None,
                    preview_text: "merge".to_owned(),
                    search_text: "merge".to_owned(),
                    pinyin_index: String::new(),
                    thumb_ref: None,
                    meta_json: "{}".to_owned(),
                    source_app_name: Some("MergeApp".to_owned()),
                    source_app_id: None,
                    byte_size: text.len() as u64,
                    timestamp_ms: 1_700_000_200_000 + i * 10,
                    formats: vec![NewFormatRecord::canonical_blob(
                        "text/plain",
                        hash,
                        text.len() as u64,
                    )],
                };
                let _ = store
                    .clips()
                    .ingest_record(&rec, Some(&text), 5_000, true)
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        });

        // Thread 3: Independent BlobStore reader continuously reading committed blobs.
        let t3_blobs = blobs_dir.clone();
        let t3_stop = Arc::clone(&stop);
        let t3_hashes = Arc::clone(&committed_hashes);
        let t3 = thread::spawn(move || -> Result<(), String> {
            let blobs = BlobStore::new(t3_blobs).map_err(|e| e.to_string())?;
            while !t3_stop.load(Ordering::Acquire) {
                let sample = t3_hashes.lock().ok().and_then(|list| list.last().cloned());
                if let Some((hash, expected)) = sample {
                    let actual = blobs.get_bytes(&hash).map_err(|e| e.to_string())?;
                    if actual != expected {
                        return Err("blob byte mismatch during concurrent stress".to_owned());
                    }
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            Ok(())
        });

        // Thread 4: Independent Store running repeated CAS recovery passes concurrently.
        let t4_db = db_path.clone();
        let t4_blobs = blobs_dir.clone();
        let t4_stop = Arc::clone(&stop);
        let t4 = thread::spawn(move || -> Result<(), String> {
            let store = HistoryStore::open(
                &t4_db,
                Arc::new(BlobStore::new(t4_blobs.clone()).map_err(|e| e.to_string())?),
            )
            .map_err(|e| e.to_string())?;
            while !t4_stop.load(Ordering::Acquire) {
                let _ = store
                    .retention()
                    .recover_cas_artifacts_with_pending_grace(
                        &t4_blobs,
                        Duration::ZERO,
                        Duration::from_secs(60),
                    )
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        });

        t1.join().map_err(|_| "t1 panicked")??;
        t2.join().map_err(|_| "t2 panicked")??;
        stop.store(true, Ordering::Release);
        t3.join().map_err(|_| "t3 panicked")??;
        t4.join().map_err(|_| "t4 panicked")??;

        assert!(
            start.elapsed() < Duration::from_secs(15),
            "opposite-schedule concurrency stress must complete promptly without deadlock"
        );

        // Final consistency audit: zero dangling refs and every committed blob verifies byte-for-byte.
        let final_audit = setup_store
            .retention()
            .recover_cas_artifacts_with_pending_grace(
                &blobs_dir,
                Duration::ZERO,
                Duration::from_secs(60),
            )?;
        assert!(
            final_audit.dangling_refs.is_empty(),
            "zero dangling references permitted after concurrent stress: {:?}",
            final_audit.dangling_refs
        );
        let all_committed = committed_hashes
            .lock()
            .map_err(|_| "lock poisoned")?
            .clone();
        assert_eq!(all_committed.len(), 30);
        for (hash, expected) in all_committed {
            assert_eq!(setup_store.blobs().get_bytes(&hash)?, expected);
        }
    }

    Ok(())
}
