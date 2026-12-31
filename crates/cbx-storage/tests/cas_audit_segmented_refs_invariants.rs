//! Segmented cursor-paginated CAS reference scanning invariants under tight per-slice budgets,
//! concurrent foreground mutations, read leases, pending markers, cancellation, and root switches.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use cbx_domain::BlobStorePort;
use cbx_storage::{
    BlobStore, CasAuditBudget, CasAuditCancelHandle, CasAuditStepOutcome, CasRecoveryStatus,
    HistoryStore, SegmentedCasAuditJob, StorageFaultStage, verify_startup_storage_roots,
};
use rusqlite::{Connection, params};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn directory_slices_charge_the_first_page_and_release_handles_after_cancel() -> TestResult {
    let dir = TempDirGuard::new("directory_budget")?;
    let blobs_dir = dir.path().join("blobs");
    let (_, canon) = verify_startup_storage_roots(dir.path(), &blobs_dir)?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(blobs_dir.clone())?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    let pending = blobs_dir.join(".pending");
    fs::create_dir_all(&pending)?;
    for i in 0..17 {
        fs::write(pending.join(format!("{i:064x}.pending")), b"1")?;
    }
    let cancel = CasAuditCancelHandle::new(canon.clone());
    let mut job = SegmentedCasAuditJob::with_defaults(
        store,
        blobs_dir.clone(),
        canon,
        Duration::from_secs(600),
        tight_budget(),
        cancel.clone(),
    );
    assert!(matches!(
        job.step_slice(),
        CasAuditStepOutcome::Continue {
            slice_entries: 0,
            ..
        }
    ));
    // Root verification may consume the work window before the cursor opens.
    let budget = tight_budget();
    let mut yields = 0;
    loop {
        let outcome = job.step_slice();
        let CasAuditStepOutcome::Continue {
            slice_entries,
            slice_bytes,
            slice_duration_ms,
            ..
        } = outcome
        else {
            panic!("expected a partial pending directory scan, got {outcome:?}");
        };
        if slice_entries > 0 {
            assert!(slice_entries <= 8, "{outcome:?}");
            assert!(
                (1..=budget.max_bytes_per_slice).contains(&slice_bytes),
                "{outcome:?}"
            );
            break;
        }
        assert_eq!(slice_bytes, 0, "{outcome:?}");
        assert!(
            u128::from(slice_duration_ms) >= budget.max_slice_duration.as_millis() * 9 / 10,
            "{outcome:?}"
        );
        yields += 1;
        assert!(
            yields <= budget.max_retries,
            "no directory progress: {outcome:?}"
        );
    }
    cancel.cancel();
    let CasAuditStepOutcome::Cancelled(report) = job.step_slice() else {
        panic!("audit must stop while the directory cursor is open");
    };
    assert!(report.references_complete);
    assert_eq!(report.cas_report.removed_orphan_blobs, 0);
    assert_eq!(report.cas_report.removed_stale_pending_markers, 0);
    assert_eq!(fs::read_dir(&pending)?.count(), 17);
    fs::rename(&pending, blobs_dir.join("pending-after-cancel"))?;
    Ok(())
}

#[test]
fn pending_shard_and_orphan_counts_stay_bounded_by_the_slice() -> TestResult {
    let count =
        std::env::var("CBX_CAS_AUDIT_TEST_FILES").map_or(Ok(17), |value| value.parse::<usize>())?;
    assert!(matches!(count, 17 | 10_000 | 100_000));
    let dir = TempDirGuard::new("directory_scale")?;
    let blobs_dir = dir.path().join("blobs");
    let (_, canon) = verify_startup_storage_roots(dir.path(), &blobs_dir)?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(blobs_dir.clone())?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    let pending_dir = blobs_dir.join(".pending");
    let shard_dir = blobs_dir.join("bc");
    fs::create_dir_all(&pending_dir)?;
    fs::create_dir_all(&shard_dir)?;
    for i in 0..count {
        fs::write(pending_dir.join(format!("ba{i:062x}.pending")), b"1")?;
        fs::write(shard_dir.join(format!("bc{i:062x}.blob")), b"1")?;
    }
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    if count == 17 {
        let calls = Arc::clone(&attempts);
        let delay_once = AtomicBool::new(true);
        store.set_fault_hook(Some(Arc::new(move |stage| {
            if stage != StorageFaultStage::BeforeGcUnlink {
                return Ok(());
            }
            calls.fetch_add(1, Ordering::Relaxed);
            if delay_once.swap(false, Ordering::AcqRel) {
                // Bound the timer coalescing interval while still charging the entire
                // wall-clock stall to this slice, including any scheduler overshoot.
                let start = Instant::now();
                let stall = Duration::from_millis(25);
                while let Some(left) = stall.checked_sub(start.elapsed()) {
                    std::thread::sleep(left.min(Duration::from_millis(1)));
                }
                println!(
                    "[DIR-AUDIT-STALL] actual_us={}",
                    start.elapsed().as_micros()
                );
            }
            Ok(())
        })));
    }
    let budget = tight_budget();
    let mut job = SegmentedCasAuditJob::with_defaults(
        store,
        blobs_dir,
        canon.clone(),
        Duration::ZERO,
        budget,
        CasAuditCancelHandle::new(canon),
    );
    let start = Instant::now();
    let mut actual_slice_count = 0usize;
    let mut max_actual_slice_duration = Duration::ZERO;
    let report = loop {
        let slice_started = Instant::now();
        let outcome = job.step_slice();
        actual_slice_count += 1;
        max_actual_slice_duration = max_actual_slice_duration.max(slice_started.elapsed());
        match outcome {
            CasAuditStepOutcome::Continue {
                slice_entries,
                slice_bytes,
                ..
            } => {
                assert!(slice_entries <= budget.max_entries_per_slice);
                assert!(slice_bytes <= budget.max_bytes_per_slice);
            }
            CasAuditStepOutcome::Completed(report) => break report,
            other => panic!("unexpected directory audit outcome: {other:?}"),
        }
    };
    println!(
        "[DIR-AUDIT] files_per_stage={count} wall_ms={} {report:?}",
        start.elapsed().as_millis()
    );
    assert_eq!(report.scanned_pending_entries, count);
    assert_eq!(report.scanned_shard_entries, count);
    assert_eq!(report.cas_report.removed_orphan_blobs, count);
    assert_eq!(report.max_orphan_candidates, 1);
    assert!(
        actual_slice_count > count,
        "each orphan and the forced retry need separate slices"
    );
    assert_eq!(report.orphan_candidates_retry_exhausted, 0);
    println!(
        "[DIR-AUDIT-TIME] files_per_stage={count} slices={actual_slice_count} max_actual_slice_ms={}",
        max_actual_slice_duration.as_secs_f64() * 1000.0
    );
    assert!(max_actual_slice_duration <= budget.max_slice_duration);
    assert!(report.max_slice_duration_ms <= 50);
    assert!(report.max_lock_hold_ms <= 20);
    if count == 17 {
        assert!(report.max_candidate_prepare_ms >= 25);
        assert!(attempts.load(Ordering::Relaxed) > count);
        assert!(
            report.max_deferred_path_bytes > 0,
            "the over-budget unlink must retry in another slice"
        );
    }
    assert_eq!(report.cas_report.removed_stale_pending_markers, 0);
    assert_eq!(report.logical_file_bytes, (count * 2) as u64);
    assert_eq!(fs::read_dir(&pending_dir)?.count(), count);
    assert_eq!(fs::read_dir(&shard_dir)?.count(), 0);
    Ok(())
}

#[test]
fn directory_audit_actual_time_budget_without_fault_injection() -> TestResult {
    let dir = TempDirGuard::new("directory_budget_no_injection")?;
    let blobs_dir = dir.path().join("blobs");
    let (_, canon) = verify_startup_storage_roots(dir.path(), &blobs_dir)?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(blobs_dir.clone())?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    let shard_dir = blobs_dir.join("bd");
    fs::create_dir_all(&shard_dir)?;
    for i in 0..17 {
        fs::write(shard_dir.join(format!("bd{i:062x}.blob")), b"1")?;
    }

    let budget = tight_budget();
    let mut job = SegmentedCasAuditJob::with_defaults(
        store,
        blobs_dir,
        canon.clone(),
        Duration::ZERO,
        budget,
        CasAuditCancelHandle::new(canon),
    );
    let mut actual_slice_count = 0usize;
    let mut max_actual_slice_duration = Duration::ZERO;
    let report = loop {
        let slice_started = Instant::now();
        let outcome = job.step_slice();
        actual_slice_count += 1;
        max_actual_slice_duration = max_actual_slice_duration.max(slice_started.elapsed());
        match outcome {
            CasAuditStepOutcome::Continue { .. } => {}
            CasAuditStepOutcome::Completed(report) => break report,
            other => panic!("unexpected directory audit outcome: {other:?}"),
        }
    };
    assert_eq!(report.cas_report.removed_orphan_blobs, 17);
    println!(
        "[DIR-AUDIT-TIME] files_per_stage=17 slices={actual_slice_count} max_actual_slice_ms={}",
        max_actual_slice_duration.as_secs_f64() * 1000.0
    );
    assert!(max_actual_slice_duration <= budget.max_slice_duration);
    assert!(report.max_slice_duration_ms <= 50);
    assert!(report.max_lock_hold_ms <= 20);
    Ok(())
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "cbx_cas_ref_seg_{label}_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn tight_budget() -> CasAuditBudget {
    CasAuditBudget {
        max_slice_duration: Duration::from_millis(50),
        max_entries_per_slice: 16,
        max_bytes_per_slice: 128 * 1024,
        max_lock_hold: Duration::from_millis(20),
        max_retries: 3,
        inter_slice_yield: Duration::ZERO,
    }
}

fn seed_direct_references(
    db_path: &Path,
    clip_rows: usize,
    format_rows: usize,
    duplicate_rows: usize,
    null_rows: usize,
) -> Result<usize, Box<dyn std::error::Error>> {
    let conn = Connection::open(db_path)?;
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    let mut next_idx = 0usize;
    {
        let mut insert_clip = conn.prepare(
            "INSERT INTO clip_items (content_hash, kind, preview_text, search_text, thumb_ref, created_at, updated_at) \
             VALUES (?1, 'image', ?2, ?2, ?3, 1700000000000, 1700000000000)",
        )?;
        for i in 0..clip_rows {
            next_idx += 1;
            let hash = format!("{next_idx:064x}");
            insert_clip.execute(params![
                format!("ch_clip_{next_idx}"),
                format!("p{i}"),
                hash
            ])?;
        }
        let dup_hash = format!("{:064x}", 0xdead_beef_u64);
        for i in 0..duplicate_rows {
            next_idx += 1;
            insert_clip.execute(params![
                format!("ch_dup_{next_idx}"),
                format!("d{i}"),
                dup_hash
            ])?;
        }
        for i in 0..null_rows {
            next_idx += 1;
            insert_clip.execute(params![
                format!("ch_null_{next_idx}"),
                format!("n{i}"),
                Option::<String>::None
            ])?;
        }
    }
    let anchor_item_id: i64 = conn.query_row(
        "SELECT id FROM clip_items ORDER BY id ASC LIMIT 1",
        [],
        |r| r.get(0),
    )?;
    {
        let mut insert_fmt = conn.prepare(
            "INSERT INTO item_formats (item_id, tier, format_name, blob_hash, byte_size) \
             VALUES (?1, 'canonical', ?2, ?3, 1024)",
        )?;
        for i in 0..format_rows {
            next_idx += 1;
            let hash = format!("{next_idx:064x}");
            insert_fmt.execute(params![anchor_item_id, format!("image/png#{i}"), hash])?;
        }
        let dup_fmt_hash = format!("{:064x}", 0xcafe_babe_u64);
        for i in 0..duplicate_rows {
            insert_fmt.execute(params![
                anchor_item_id,
                format!("image/dup#{i}"),
                dup_fmt_hash
            ])?;
        }
        for i in 0..null_rows {
            insert_fmt.execute(params![
                anchor_item_id,
                format!("text/null#{i}"),
                Option::<String>::None
            ])?;
        }
    }
    conn.execute_batch("COMMIT;")?;
    let total_rows =
        clip_rows + duplicate_rows + null_rows + format_rows + duplicate_rows + null_rows;
    Ok(total_rows)
}

fn write_aged_orphan_blob(
    blobs_dir: &Path,
    shard_hex: &str,
    seed: u64,
    age_secs: u64,
) -> Result<(String, PathBuf), Box<dyn std::error::Error>> {
    let hash = format!("{shard_hex}{seed:062x}");
    let shard = blobs_dir.join(&hash[..2]);
    fs::create_dir_all(&shard)?;
    let path = shard.join(format!("{hash}.blob"));
    fs::write(&path, format!("orphan-payload-{seed}").as_bytes())?;
    let target = SystemTime::now()
        .checked_sub(Duration::from_secs(age_secs))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    fs::OpenOptions::new()
        .write(true)
        .open(&path)?
        .set_modified(target)?;
    Ok((hash, path))
}

#[test]
fn reference_byte_limit_resumes_the_unread_row_and_aborts_before_gc_if_it_cannot_fit() -> TestResult
{
    let dir = TempDirGuard::new("audit_byte_limit")?;
    let db_path = dir.path().join("history.db");
    let blobs_dir = dir.path().join("blobs");
    let (_, canon) = verify_startup_storage_roots(dir.path(), &blobs_dir)?;
    let store = HistoryStore::open(&db_path, Arc::new(BlobStore::new(blobs_dir.clone())?))?;
    let expected = seed_direct_references(&db_path, 37, 30, 3, 3)?;
    let (_, orphan) = write_aged_orphan_blob(&blobs_dir, "aa", 17, 900)?;
    // Row 26 cannot fit after 25 rows of 80 bytes. Losing it would delete a live blob.
    let (_, live) = write_aged_orphan_blob(&blobs_dir, "00", 26, 900)?;
    for limit in [79, 2047] {
        let mut job = SegmentedCasAuditJob::with_defaults(
            store.clone(),
            blobs_dir.clone(),
            canon.clone(),
            Duration::ZERO,
            CasAuditBudget {
                max_bytes_per_slice: limit,
                max_entries_per_slice: 100,
                ..tight_budget()
            },
            CasAuditCancelHandle::new(canon.clone()),
        );
        let mut steps = 0;
        loop {
            steps += 1;
            assert!(steps < 200);
            match job.step_slice() {
                CasAuditStepOutcome::Continue { slice_bytes, .. } => assert!(slice_bytes <= limit),
                CasAuditStepOutcome::Failed(report) if limit == 79 => {
                    assert!(!report.references_complete);
                    assert!(report.cas_report.skipped_unprotected_orphan_scan);
                    assert!(orphan.exists());
                    break;
                }
                CasAuditStepOutcome::Completed(report) if limit == 2047 => {
                    assert_eq!(report.scanned_ref_rows, expected);
                    assert_eq!(report.cas_report.referenced_blobs, expected - 6);
                    assert!(report.max_slice_bytes <= limit);
                    assert!(!orphan.exists());
                    break;
                }
                outcome => panic!("unexpected audit result: {outcome:?}"),
            }
        }
        assert!(live.exists());
    }
    Ok(())
}

#[test]
fn invalid_reference_at_zero_prevents_orphan_collection() -> TestResult {
    let dir = TempDirGuard::new("invalid_zero")?;
    let db = dir.path().join("history.db");
    let blobs = dir.path().join("blobs");
    let (_, canon) = verify_startup_storage_roots(dir.path(), &blobs)?;
    let store = HistoryStore::open(&db, Arc::new(BlobStore::new(blobs.clone())?))?;
    Connection::open(&db)?.execute(
        "INSERT INTO clip_items (id, content_hash, kind, preview_text, search_text, thumb_ref, created_at, updated_at)
         VALUES (0, 'zero', 'image', '', '', X'FF', 1, 1)",
        [],
    )?;
    let (_, orphan) = write_aged_orphan_blob(&blobs, "aa", 17, 900)?;
    let mut job = SegmentedCasAuditJob::with_defaults(
        store,
        blobs,
        canon.clone(),
        Duration::ZERO,
        tight_budget(),
        CasAuditCancelHandle::new(canon),
    );
    for _ in 0..100 {
        match job.step_slice() {
            CasAuditStepOutcome::Continue { .. } => {}
            CasAuditStepOutcome::Failed(report) => {
                assert!(!report.references_complete);
                assert!(report.cas_report.skipped_unprotected_orphan_scan);
                assert!(orphan.exists());
                return Ok(());
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    Err("reference scan did not reject an invalid row".into())
}

#[test]
fn reference_scan_includes_signed_rowid_boundaries_once_across_both_tables() -> TestResult {
    let dir = TempDirGuard::new("signed_ids")?;
    let db = dir.path().join("history.db");
    let blobs = dir.path().join("blobs");
    let (_, canon) = verify_startup_storage_roots(dir.path(), &blobs)?;
    let store = HistoryStore::open(&db, Arc::new(BlobStore::new(blobs.clone())?))?;
    let conn = Connection::open(&db)?;
    let ids = [i64::MIN, -1, 0, 1, i64::MAX];
    for (i, id) in ids.into_iter().enumerate() {
        conn.execute(
            "INSERT INTO clip_items (id, content_hash, kind, preview_text, search_text, thumb_ref, created_at, updated_at)
             VALUES (?1, ?2, 'image', '', '', ?3, 1, 1)",
            params![id, format!("item-{i}"), format!("{i:064x}")],
        )?;
        conn.execute(
            "INSERT INTO item_formats (id, item_id, tier, format_name, blob_hash)
             VALUES (?1, ?1, 'canonical', 'image/png', ?2)",
            params![id, format!("{:064x}", i + 10)],
        )?;
    }
    drop(conn);
    let mut budget = tight_budget();
    budget.max_entries_per_slice = 1;
    let mut job = SegmentedCasAuditJob::with_defaults(
        store,
        blobs,
        canon.clone(),
        Duration::from_secs(600),
        budget,
        CasAuditCancelHandle::new(canon),
    );
    for _ in 0..100 {
        match job.step_slice() {
            CasAuditStepOutcome::Continue { slice_entries, .. } => assert!(slice_entries <= 1),
            CasAuditStepOutcome::Completed(report) => {
                assert!(report.references_complete);
                assert_eq!(report.scanned_ref_rows, ids.len() * 2);
                assert_eq!(report.cas_report.referenced_blobs, ids.len() * 2);
                return Ok(());
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    Err("reference cursor did not terminate".into())
}

/// Count raw rows including duplicates and NULLs while enforcing all four slice budgets.
#[test]
fn segmented_reference_scan_enforces_four_budgets_across_17_10k_and_100k_rows() -> TestResult {
    let tiers = [
        ("tier_17", 17usize, 17usize, 10usize, 10usize),
        ("tier_10k", 5_000usize, 5_000usize, 500usize, 500usize),
        (
            "tier_100k",
            50_000usize,
            50_000usize,
            2_000usize,
            2_000usize,
        ),
    ];

    let budget = tight_budget();
    for (label, clips, fmts, dups, nulls) in tiers {
        let dir = TempDirGuard::new(label)?;
        let db_path = dir.path().join("history.db");
        let blobs_dir = dir.path().join("blobs");
        let (_, blobs_canon) = verify_startup_storage_roots(dir.path(), &blobs_dir)?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(blobs_dir.clone())?);
        let store = HistoryStore::open(&db_path, blobs)?;
        let expected_rows = seed_direct_references(&db_path, clips, fmts, dups, nulls)?;

        let mut job = SegmentedCasAuditJob::with_defaults(
            store,
            blobs_dir,
            blobs_canon.clone(),
            Duration::from_secs(600),
            budget,
            CasAuditCancelHandle::new(blobs_canon),
        );

        let t0 = Instant::now();
        let mut observed_slices = 0usize;
        let report = loop {
            match job.step_slice() {
                CasAuditStepOutcome::Continue {
                    slice_entries,
                    slice_bytes,
                    slice_duration_ms,
                    lock_hold_ms,
                } => {
                    observed_slices += 1;
                    assert!(
                        slice_entries <= budget.max_entries_per_slice,
                        "{label} slice {observed_slices}: entries {slice_entries} > {}",
                        budget.max_entries_per_slice
                    );
                    assert!(
                        slice_bytes <= budget.max_bytes_per_slice,
                        "{label} slice {observed_slices}: bytes {slice_bytes} > {}",
                        budget.max_bytes_per_slice
                    );
                    assert!(
                        slice_duration_ms <= budget.max_slice_duration.as_millis() as u64,
                        "{label} slice {observed_slices}: duration {slice_duration_ms}ms > 50ms, lock {lock_hold_ms}ms, entries {slice_entries}, bytes {slice_bytes}"
                    );
                    assert!(
                        lock_hold_ms <= budget.max_lock_hold.as_millis() as u64,
                        "{label} slice {observed_slices}: lock_hold {lock_hold_ms}ms > 20ms"
                    );
                }
                CasAuditStepOutcome::Completed(rep) => break rep,
                other => panic!("{label}: unexpected terminal outcome {other:?}"),
            }
        };

        assert!(report.references_complete);
        assert_eq!(report.cas_report.status, CasRecoveryStatus::Complete);
        assert_eq!(
            report.scanned_ref_rows, expected_rows,
            "{label}: scanned rows must equal full raw row count including duplicates and NULLs"
        );
        assert!(
            report.slices_executed >= expected_rows / budget.max_entries_per_slice,
            "{label}: slices_executed={} too small for {expected_rows} rows under 16/slice",
            report.slices_executed
        );
        assert!(report.max_slice_entries <= budget.max_entries_per_slice);
        assert!(report.max_slice_bytes <= budget.max_bytes_per_slice);
        assert!(report.max_slice_duration_ms <= budget.max_slice_duration.as_millis() as u64);
        assert!(report.max_lock_hold_ms <= budget.max_lock_hold.as_millis() as u64);
        assert!(report.max_reference_batch_ms <= report.max_slice_duration_ms);
        println!(
            "[SEG-REF-SCAN] tier={} expected_rows={} scanned_rows={} slices={} max_entries={} max_bytes={} max_dur_ms={} max_lock_ms={} max_page_ms={} wall_ms={}",
            label,
            expected_rows,
            report.scanned_ref_rows,
            report.slices_executed,
            report.max_slice_entries,
            report.max_slice_bytes,
            report.max_slice_duration_ms,
            report.max_lock_hold_ms,
            report.max_reference_batch_ms,
            t0.elapsed().as_millis()
        );
    }
    Ok(())
}

/// Verifies interleaved foreground writes, newly added references to an orphan candidate, active
/// read leases, and `.pending` markers survive mid-scan, while confirmed orphans are reclaimed
/// once protections are lifted.
#[test]
fn interleaved_writes_new_reference_read_lease_and_pending_marker_protect_live_blobs() -> TestResult
{
    let dir = TempDirGuard::new("interleaved_protect")?;
    let db_path = dir.path().join("history.db");
    let blobs_dir = dir.path().join("blobs");
    let (_, blobs_canon) = verify_startup_storage_roots(dir.path(), &blobs_dir)?;
    let blobs_concrete = Arc::new(BlobStore::new(blobs_dir.clone())?);
    let blobs: Arc<dyn BlobStorePort> = Arc::clone(&blobs_concrete) as Arc<dyn BlobStorePort>;
    let store = HistoryStore::open(&db_path, blobs)?;
    seed_direct_references(&db_path, 40, 40, 5, 5)?;

    let (adopted_hash, adopted_path) = write_aged_orphan_blob(&blobs_dir, "a1", 0xaa01, 3600)?;
    let (leased_hash, leased_path) = write_aged_orphan_blob(&blobs_dir, "a2", 0xaa02, 3600)?;
    let (pending_hash, pending_path) = write_aged_orphan_blob(&blobs_dir, "a3", 0xaa03, 3600)?;
    let (true_orphan_hash, true_orphan_path) =
        write_aged_orphan_blob(&blobs_dir, "a4", 0xaa04, 3600)?;

    // Place a fresh `.pending` marker for pending_hash and acquire an active read lease on leased_hash.
    let pending_dir = blobs_dir.join(".pending");
    fs::create_dir_all(&pending_dir)?;
    let pending_marker = pending_dir.join(format!("{pending_hash}.pending"));
    fs::write(&pending_marker, b"1")?;
    let read_lease = blobs_concrete.acquire_read_lease(&leased_hash);

    let budget = tight_budget();
    let mut job = SegmentedCasAuditJob::with_defaults(
        store.clone(),
        blobs_dir.clone(),
        blobs_canon.clone(),
        Duration::from_secs(600),
        budget,
        CasAuditCancelHandle::new(blobs_canon.clone()),
    );

    // Step 2 reference slices (still mid-scan), then interleave a foreground DB write that adopts
    // `adopted_hash` as a live `thumb_ref`.
    for _ in 0..2 {
        assert!(matches!(
            job.step_slice(),
            CasAuditStepOutcome::Continue { .. }
        ));
    }
    {
        let conn = Connection::open(&db_path)?;
        conn.execute(
            "INSERT INTO clip_items (content_hash, kind, preview_text, search_text, thumb_ref, created_at, updated_at) \
             VALUES ('ch_adopted_live', 'image', 'adopted', 'adopted', ?1, 1700000000100, 1700000000100)",
            params![adopted_hash],
        )?;
    }

    let report1 = loop {
        match job.step_slice() {
            CasAuditStepOutcome::Continue { .. } => {}
            CasAuditStepOutcome::Completed(r) => break r,
            other => panic!("unexpected pass 1 outcome: {other:?}"),
        }
    };
    assert!(report1.references_complete);
    assert!(
        adopted_path.exists(),
        "newly referenced blob must be retained"
    );
    assert!(leased_path.exists(), "read-leased blob must be retained");
    assert!(
        report1.cas_report.skipped_read_leased_blobs > 0,
        "active read lease must be counted during the exceptional audit path"
    );
    assert!(
        pending_path.exists(),
        "pending-protected blob must be retained"
    );
    assert!(
        !true_orphan_path.exists(),
        "unprotected expired orphan {true_orphan_hash} must be reclaimed"
    );
    assert_eq!(report1.cas_report.removed_orphan_blobs, 1);

    // Release read lease and remove pending marker, then run pass 2: now leased + pending orphans
    // are reclaimed while adopted live reference stays intact.
    drop(read_lease);
    fs::remove_file(&pending_marker)?;
    let mut job2 = SegmentedCasAuditJob::with_defaults(
        store,
        blobs_dir,
        blobs_canon.clone(),
        Duration::from_secs(600),
        budget,
        CasAuditCancelHandle::new(blobs_canon),
    );
    let report2 = loop {
        match job2.step_slice() {
            CasAuditStepOutcome::Continue { .. } => {}
            CasAuditStepOutcome::Completed(r) => break r,
            other => panic!("unexpected pass 2 outcome: {other:?}"),
        }
    };
    assert!(
        adopted_path.exists(),
        "live referenced blob must still exist"
    );
    assert!(
        !leased_path.exists(),
        "unleased orphan must now be reclaimed"
    );
    assert!(
        !pending_path.exists(),
        "unprotected pending orphan must now be reclaimed"
    );
    assert_eq!(report2.cas_report.removed_orphan_blobs, 2);
    Ok(())
}

/// Verifies zero deletion on first-slice cancel, mid-scan cancel, SQL query failure, root switch,
/// and unknown `.pending` markers, followed by complete 120-orphan reclamation and idempotent rerun.
#[test]
fn incomplete_cancel_sql_fault_root_switch_never_delete_and_120_orphans_reclaim_idempotently()
-> TestResult {
    let dir = TempDirGuard::new("incomplete_and_120_orphans")?;
    let db_path = dir.path().join("history.db");
    let blobs_dir = dir.path().join("blobs");
    let (_, blobs_canon) = verify_startup_storage_roots(dir.path(), &blobs_dir)?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(blobs_dir.clone())?);
    let store = HistoryStore::open(&db_path, blobs)?;
    seed_direct_references(&db_path, 64, 64, 8, 8)?;

    let mut orphan_paths = Vec::new();
    for i in 0..120u64 {
        let (_, path) = write_aged_orphan_blob(&blobs_dir, "bb", 0xbb0000 + i, 3600)?;
        orphan_paths.push(path);
    }

    let budget = tight_budget();

    // 1. First-slice cancel before scanning completes -> zero deletions.
    {
        let cancel = CasAuditCancelHandle::new(blobs_canon.clone());
        cancel.cancel();
        let mut job = SegmentedCasAuditJob::with_defaults(
            store.clone(),
            blobs_dir.clone(),
            blobs_canon.clone(),
            Duration::from_secs(600),
            budget,
            cancel,
        );
        let rep = match job.step_slice() {
            CasAuditStepOutcome::Cancelled(r) => r,
            other => panic!("expected immediate cancel on first slice, got {other:?}"),
        };
        assert!(!rep.references_complete);
        assert_eq!(rep.cas_report.removed_orphan_blobs, 0);
        assert!(orphan_paths.iter().all(|p| p.exists()));
    }

    // 2. Mid-scan cancel after 3 reference slices -> zero deletions.
    {
        let cancel = CasAuditCancelHandle::new(blobs_canon.clone());
        let mut job = SegmentedCasAuditJob::with_defaults(
            store.clone(),
            blobs_dir.clone(),
            blobs_canon.clone(),
            Duration::from_secs(600),
            budget,
            cancel.clone(),
        );
        for _ in 0..3 {
            assert!(matches!(
                job.step_slice(),
                CasAuditStepOutcome::Continue { .. }
            ));
        }
        let cancel_t0 = Instant::now();
        cancel.cancel();
        let rep = match job.step_slice() {
            CasAuditStepOutcome::Cancelled(r) => r,
            other => panic!("expected mid-scan cancel, got {other:?}"),
        };
        assert!(cancel_t0.elapsed() < Duration::from_millis(50));
        assert!(!rep.references_complete);
        assert_eq!(rep.cas_report.removed_orphan_blobs, 0);
        assert!(orphan_paths.iter().all(|p| p.exists()));
    }

    // 3. Root switch mismatch -> aborts immediately without touching new root or deleting orphans.
    {
        let other_root = TempDirGuard::new("switched_new_root")?;
        let (_, other_canon) =
            verify_startup_storage_roots(other_root.path(), &other_root.path().join("blobs"))?;
        let cancel_new_root = CasAuditCancelHandle::new(other_canon);
        let mut job = SegmentedCasAuditJob::with_defaults(
            store.clone(),
            blobs_dir.clone(),
            blobs_canon.clone(),
            Duration::from_secs(600),
            budget,
            cancel_new_root,
        );
        let rep = match job.step_slice() {
            CasAuditStepOutcome::Failed(r) => r,
            other => panic!("expected root mismatch failure, got {other:?}"),
        };
        assert!(rep.root_mismatch_aborted);
        assert!(!rep.references_complete);
        assert_eq!(rep.cas_report.removed_orphan_blobs, 0);
        assert!(orphan_paths.iter().all(|p| p.exists()));
    }

    // 4. SQL query failure during reference scan (separate DB with corrupted/dropped item_formats).
    {
        let dir_sql = TempDirGuard::new("sql_fail_refs")?;
        let db_sql = dir_sql.path().join("history.db");
        let blobs_sql = dir_sql.path().join("blobs");
        let (_, blobs_sql_canon) = verify_startup_storage_roots(dir_sql.path(), &blobs_sql)?;
        let blobs_arc: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(blobs_sql.clone())?);
        let store_sql = HistoryStore::open(&db_sql, blobs_arc)?;
        let (_, sql_orphan_path) = write_aged_orphan_blob(&blobs_sql, "cc", 0xcc01, 3600)?;
        {
            let conn = Connection::open(&db_sql)?;
            conn.execute_batch("DROP TABLE item_formats;")?;
        }
        let mut job = SegmentedCasAuditJob::with_defaults(
            store_sql,
            blobs_sql,
            blobs_sql_canon.clone(),
            Duration::from_secs(600),
            budget,
            CasAuditCancelHandle::new(blobs_sql_canon),
        );
        let rep = loop {
            match job.step_slice() {
                CasAuditStepOutcome::Continue { .. } => {}
                CasAuditStepOutcome::Failed(r) => break r,
                other => panic!("expected SQL fault failure, got {other:?}"),
            }
        };
        assert!(!rep.references_complete);
        assert_eq!(rep.cas_report.removed_orphan_blobs, 0);
        assert!(sql_orphan_path.exists());
    }

    // 5. Unknown `.pending` marker blocks all 120 orphan deletions; removing marker lets full
    //    audit reclaim all 120 orphans, and a second rerun is idempotent (0 removed).
    let pending_dir = blobs_dir.join(".pending");
    fs::create_dir_all(&pending_dir)?;
    let unknown_marker = pending_dir.join("unknown_foreign.dat");
    fs::write(&unknown_marker, b"x")?;

    let mut job_blocked = SegmentedCasAuditJob::with_defaults(
        store.clone(),
        blobs_dir.clone(),
        blobs_canon.clone(),
        Duration::from_secs(600),
        budget,
        CasAuditCancelHandle::new(blobs_canon.clone()),
    );
    let rep_blocked = loop {
        match job_blocked.step_slice() {
            CasAuditStepOutcome::Continue { .. } => {}
            CasAuditStepOutcome::Completed(r) => break r,
            other => panic!("unexpected blocked outcome: {other:?}"),
        }
    };
    assert_eq!(rep_blocked.cas_report.removed_orphan_blobs, 0);
    assert!(orphan_paths.iter().all(|p| p.exists()));

    fs::remove_file(&unknown_marker)?;
    let mut job_full = SegmentedCasAuditJob::with_defaults(
        store.clone(),
        blobs_dir.clone(),
        blobs_canon.clone(),
        Duration::from_secs(600),
        budget,
        CasAuditCancelHandle::new(blobs_canon.clone()),
    );
    let rep_full = loop {
        match job_full.step_slice() {
            CasAuditStepOutcome::Continue { .. } => {}
            CasAuditStepOutcome::Completed(r) => break r,
            other => panic!("unexpected full outcome: {other:?}"),
        }
    };
    assert!(rep_full.references_complete);
    assert_eq!(rep_full.cas_report.removed_orphan_blobs, 120);
    assert!(orphan_paths.iter().all(|p| !p.exists()));

    let mut job_idem = SegmentedCasAuditJob::with_defaults(
        store,
        blobs_dir,
        blobs_canon.clone(),
        Duration::from_secs(600),
        budget,
        CasAuditCancelHandle::new(blobs_canon),
    );
    let rep_idem = loop {
        match job_idem.step_slice() {
            CasAuditStepOutcome::Continue { .. } => {}
            CasAuditStepOutcome::Completed(r) => break r,
            other => panic!("unexpected idempotent outcome: {other:?}"),
        }
    };
    assert_eq!(rep_idem.cas_report.removed_orphan_blobs, 0);
    assert_eq!(rep_idem.cas_report.status, CasRecoveryStatus::Complete);
    Ok(())
}

#[test]
fn shorter_slice_than_lock_limit_still_reclaims_an_aged_orphan() -> TestResult {
    let dir = TempDirGuard::new("shorter_slice")?;
    let blobs_dir = dir.path().join("blobs");
    let (_, canon) = verify_startup_storage_roots(dir.path(), &blobs_dir)?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(blobs_dir.clone())?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    let (_, path) = write_aged_orphan_blob(&blobs_dir, "bb", 0xbb0001, 3600)?;
    let mut job = SegmentedCasAuditJob::with_defaults(
        store,
        blobs_dir,
        canon.clone(),
        Duration::from_secs(600),
        CasAuditBudget {
            max_slice_duration: Duration::from_millis(30),
            max_lock_hold: Duration::from_millis(90),
            ..tight_budget()
        },
        CasAuditCancelHandle::new(canon),
    );
    for _ in 0..128 {
        match job.step_slice() {
            CasAuditStepOutcome::Continue { .. } => continue,
            CasAuditStepOutcome::Completed(report) => {
                assert_eq!(report.orphan_candidates_retry_exhausted, 0);
                assert_eq!(report.cas_report.removed_orphan_blobs, 1);
                assert!(!path.exists());
                return Ok(());
            }
            other => return Err(format!("unexpected outcome: {other:?}").into()),
        }
    }
    Err("orphan reclamation did not converge".into())
}

#[test]
fn detached_orphan_cleanup_preserves_same_hash_republication() -> TestResult {
    exercise_detached_orphan(false)
}

#[test]
fn interrupted_orphan_cleanup_recovers_only_the_detached_file() -> TestResult {
    exercise_detached_orphan(true)
}

fn exercise_detached_orphan(restart: bool) -> TestResult {
    let dir = TempDirGuard::new(if restart {
        "restart_detach"
    } else {
        "replace_detach"
    })?;
    let root = dir.path().join("blobs");
    let (_, canon) = verify_startup_storage_roots(dir.path(), &root)?;
    let blobs = Arc::new(BlobStore::new(root.clone())?);
    let db = dir.path().join("history.db");
    let payload = b"same hash after audit";
    let hash = cbx_storage::sha256_hex(payload);
    let shard = root.join(&hash[..2]);
    fs::create_dir_all(&shard)?;
    let live = shard.join(format!("{hash}.blob"));
    fs::write(&live, payload)?;
    let open = || -> Result<_, cbx_domain::StorageError> {
        let store = HistoryStore::open(&db, blobs.clone())?;
        Ok(SegmentedCasAuditJob::with_defaults(
            store,
            root.clone(),
            canon.clone(),
            Duration::ZERO,
            tight_budget(),
            CasAuditCancelHandle::new(canon.clone()),
        ))
    };
    let mut job = open()?;
    for _ in 0..128 {
        assert!(matches!(
            job.step_slice(),
            CasAuditStepOutcome::Continue { .. }
        ));
        if !live.try_exists()? {
            break;
        }
    }
    assert!(!live.try_exists()?);
    let temp = fs::read_dir(&shard)?.collect::<Result<Vec<_>, _>>()?;
    assert_eq!(temp.len(), 1);
    let retired = temp[0].path();
    assert_eq!(fs::read(&retired)?, payload);
    assert_eq!(blobs.put_bytes(payload)?, hash);
    assert_eq!(fs::read(&live)?, payload);
    if restart {
        drop(job);
        job = open()?;
    }
    for _ in 0..128 {
        match job.step_slice() {
            CasAuditStepOutcome::Continue { .. } => {}
            CasAuditStepOutcome::Completed(report) => {
                assert_eq!(report.cas_report.io_errors, 0);
                assert_eq!(report.cas_report.removed_temp_files, usize::from(restart));
                assert_eq!(
                    report.cas_report.removed_orphan_blobs,
                    usize::from(!restart)
                );
                assert!(!retired.try_exists()?);
                assert_eq!(blobs.get_bytes(&hash)?, payload);
                return Ok(());
            }
            other => return Err(format!("unexpected audit outcome: {other:?}").into()),
        }
    }
    Err("detached cleanup did not converge".into())
}
