//! Cancellable, slice-bounded background CAS audit state machine separating fast mandatory
//! startup root/integrity verification from deferred full-disk orphan reclamation.
//!
//! Safety invariants:
//! - Mandatory startup root validation (`verify_startup_storage_roots`) rejects symlink/junction
//!   redirection or unreadable roots before reporting engine readiness.
//! - Orphan `.blob` reclamation is forbidden unless the authoritative SQLite reference set was
//!   collected completely (`references_complete == true`) and `.pending` audited safely.
//! - Every slice checks cancellation and canonical root identity before touching disk, bounds
//!   wall time, entry count, scanned bytes, and per-shard exclusive lock hold duration, and
//!   obeys the global acyclic lock order `L1(shard, EX) -> L2(SQLite read)`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use cbx_config::fs_atomic::{
    EntryAgeStatus, PathOwnershipError, TempFileActivity, evaluate_entry_age,
    is_valid_blob_hash_hex, is_valid_hex_shard_name, parse_cas_blob_temp_filename,
    probe_temp_file_inactive, verify_real_child_directory, verify_real_child_file,
    verify_real_directory,
};
use cbx_domain::StorageError;
use rusqlite::params;

use crate::cas_audit_directory::{
    AuditDirectory, AuditDirectoryEntry, DirectoryIdentity, directory_path_bytes,
};
#[path = "cas_audit_metrics.rs"]
mod cas_audit_metrics;
#[path = "cas_audit_references.rs"]
mod cas_audit_references;
use crate::cas_recovery::{CasRecoveryReport, CasRecoveryStatus};
use crate::history_maintenance::GC_BLOB_REFERENCED_EXISTS_SQL;
use crate::history_repo::HistoryStore;
use crate::pending_blob_gc::StorageFaultStage;
use cas_audit_metrics::{AuditMetrics, SliceLocks};
use cas_audit_references::{FixedRefBloomFilter, ReferenceKey};

const DEFAULT_AUDIT_PENDING_GRACE: Duration = Duration::from_secs(600);
const SLICE_TIME_RESERVE: Duration = Duration::from_millis(5);
const REF_ROW_BASE_BYTES: u64 = 16;

/// Stable primary-key cursor state across paginated `clip_items` and `item_formats` reference scans.
#[derive(Debug, Clone, Copy)]
struct RefScanCursor {
    next_clip_id: Option<i64>,
    next_format_id: Option<i64>,
    scanned_rows_total: usize,
    non_empty_refs_seen: usize,
}

impl Default for RefScanCursor {
    fn default() -> Self {
        // SQLite accepts explicit nonpositive rowids even on AUTOINCREMENT tables.
        Self {
            next_clip_id: Some(i64::MIN),
            next_format_id: Some(i64::MIN),
            scanned_rows_total: 0,
            non_empty_refs_seen: 0,
        }
    }
}

/// Pre-registered resource budgets governing each background CAS audit slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CasAuditBudget {
    pub max_slice_duration: Duration,
    pub max_entries_per_slice: usize,
    pub max_bytes_per_slice: u64,
    pub max_lock_hold: Duration,
    pub max_retries: usize,
    pub inter_slice_yield: Duration,
}

impl Default for CasAuditBudget {
    fn default() -> Self {
        Self {
            max_slice_duration: Duration::from_millis(20),
            max_entries_per_slice: 128,
            max_bytes_per_slice: 8 * 1024 * 1024,
            max_lock_hold: Duration::from_millis(15),
            max_retries: 3,
            inter_slice_yield: Duration::from_millis(5),
        }
    }
}

/// Thread-safe cancellation and canonical root identity token shared with a running audit job.
#[derive(Debug, Clone)]
pub struct CasAuditCancelHandle {
    cancelled: Arc<AtomicBool>,
    expected_blobs_canon: PathBuf,
}

impl CasAuditCancelHandle {
    pub fn new(expected_blobs_canon: PathBuf) -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            expected_blobs_canon,
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn expected_blobs_canon(&self) -> &Path {
        &self.expected_blobs_canon
    }
}

/// Summary report emitted when a segmented CAS audit completes, cancels, or aborts on error.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SegmentedCasAuditReport {
    pub cas_report: CasRecoveryReport,
    pub slices_executed: usize,
    pub max_slice_entries: usize,
    /// Peak reference and directory-entry bytes charged to a slice.
    pub max_slice_bytes: u64,
    /// Logical lengths of files visited via metadata. The audit does not read file contents.
    pub logical_file_bytes: u64,
    /// One deferred directory path or orphan retry at most.
    pub max_deferred_path_bytes: u64,
    pub scanned_pending_entries: usize,
    pub scanned_root_entries: usize,
    pub scanned_shard_entries: usize,
    /// Peak orphan candidates retained for revalidation, including a deferred retry.
    pub max_orphan_candidates: usize,
    pub orphan_candidates_retry_exhausted: usize,
    pub max_slice_duration_ms: u64,
    /// Longest lock attempt, including file preparation and unsuccessful attempts.
    pub max_lock_acquire_ms: u64,
    /// Longest acquired guard lifetime, including release.
    pub max_lock_hold_ms: u64,
    pub max_candidate_prepare_ms: u64,
    pub max_candidate_recheck_ms: u64,
    pub max_candidate_unlink_ms: u64,
    pub scanned_ref_rows: usize,
    pub cancelled: bool,
    pub references_complete: bool,
    pub root_mismatch_aborted: bool,
}

/// Result of advancing [`SegmentedCasAuditJob`] by one bounded slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasAuditStepOutcome {
    Continue {
        slice_entries: usize,
        slice_bytes: u64,
        slice_duration_ms: u64,
        lock_hold_ms: u64,
    },
    Completed(SegmentedCasAuditReport),
    Cancelled(SegmentedCasAuditReport),
    Failed(SegmentedCasAuditReport),
}

struct OpenAuditDirectory {
    path: PathBuf,
    canon: PathBuf,
    identity: DirectoryIdentity,
    entries: AuditDirectory,
}

struct OrphanRetry {
    path: PathBuf,
    attempts: usize,
}

impl OpenAuditDirectory {
    fn open(path: PathBuf, canon: PathBuf) -> std::io::Result<Self> {
        let identity = DirectoryIdentity::open(&path)?;
        let entries = AuditDirectory::open(&path)?;
        Ok(Self {
            path,
            canon,
            identity,
            entries,
        })
    }

    fn is_unchanged(&self, parent_canon: &Path) -> bool {
        verify_real_child_directory(&self.path, parent_canon).is_ok_and(|canon| canon == self.canon)
            && self.identity.matches(&self.path)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuditStage {
    CollectReferences,
    AuditPending,
    ScanShardEntries,
    Done,
}

/// Mandatory fast startup root safety verification: confirms both `data_dir` and `blobs_dir`
/// (creating `blobs_dir` when absent under a verified `data_dir`) are genuine non-redirected
/// directories before the engine reports startup readiness.
pub fn verify_startup_storage_roots(
    data_dir: &Path,
    blobs_dir: &Path,
) -> Result<(PathBuf, PathBuf), StorageError> {
    let data_canon = verify_real_directory(data_dir).map_err(|err| {
        StorageError::database(format!(
            "startup data directory ownership check failed ({err:?})"
        ))
    })?;
    if !blobs_dir.exists() {
        fs::create_dir_all(blobs_dir).map_err(|err| {
            StorageError::database(format!("create startup blobs directory failed: {err}"))
        })?;
    }
    let blobs_canon = verify_real_child_directory(blobs_dir, &data_canon).map_err(|err| {
        StorageError::database(format!(
            "startup blobs directory ownership check failed ({err:?})"
        ))
    })?;
    Ok((data_canon, blobs_canon))
}

/// Stateful, slice-bounded, cancellable CAS audit job executing safely in background slices.
pub struct SegmentedCasAuditJob {
    store: HistoryStore,
    blobs_dir: PathBuf,
    blobs_canon: PathBuf,
    now: SystemTime,
    min_age: Duration,
    pending_grace: Duration,
    budget: CasAuditBudget,
    cancel: CasAuditCancelHandle,
    stage: AuditStage,
    ref_bloom: FixedRefBloomFilter,
    ref_cursor: RefScanCursor,
    references_complete: bool,
    pending_safe_for_orphan_gc: bool,
    root_identity: Result<DirectoryIdentity, std::io::Error>,
    pending: Option<OpenAuditDirectory>,
    pending_identity: Option<DirectoryIdentity>,
    root_entries: Option<AuditDirectory>,
    current_shard: Option<OpenAuditDirectory>,
    orphan_retry: Option<OrphanRetry>,
    detached_blob: Option<PathBuf>,
    logical_file_bytes: u64,
    max_deferred_path_bytes: u64,
    scanned_pending_entries: usize,
    scanned_root_entries: usize,
    scanned_shard_entries: usize,
    max_orphan_candidates: usize,
    slice_candidates: usize,
    orphan_candidates_retry_exhausted: usize,
    report: CasRecoveryReport,
    slices_executed: usize,
    max_slice_entries: usize,
    max_slice_bytes: u64,
    metrics: AuditMetrics,
    root_mismatch_aborted: bool,
}

fn slice_time_exhausted(start: Instant, budget: Duration) -> bool {
    let reserve_nanos = budget.as_nanos() / 10;
    let reserve = Duration::from_nanos(
        u64::try_from(reserve_nanos)
            .unwrap_or(u64::MAX)
            .min(SLICE_TIME_RESERVE.as_nanos() as u64),
    );
    start.elapsed() >= budget.saturating_sub(reserve)
}

impl SegmentedCasAuditJob {
    /// Creates a new segmented audit job anchored to `blobs_canon` with explicit slice budgets.
    pub fn with_defaults(
        store: HistoryStore,
        blobs_dir: PathBuf,
        blobs_canon: PathBuf,
        min_age: Duration,
        budget: CasAuditBudget,
        cancel: CasAuditCancelHandle,
    ) -> Self {
        let root_identity = DirectoryIdentity::open(&blobs_dir);
        Self {
            store,
            blobs_dir,
            blobs_canon,
            now: SystemTime::now(),
            min_age,
            pending_grace: DEFAULT_AUDIT_PENDING_GRACE,
            budget,
            cancel,
            stage: AuditStage::CollectReferences,
            ref_bloom: FixedRefBloomFilter::new(),
            ref_cursor: RefScanCursor::default(),
            references_complete: false,
            pending_safe_for_orphan_gc: true,
            root_identity,
            pending: None,
            pending_identity: None,
            root_entries: None,
            current_shard: None,
            orphan_retry: None,
            detached_blob: None,
            logical_file_bytes: 0,
            max_deferred_path_bytes: 0,
            scanned_pending_entries: 0,
            scanned_root_entries: 0,
            scanned_shard_entries: 0,
            max_orphan_candidates: 0,
            slice_candidates: 0,
            orphan_candidates_retry_exhausted: 0,
            report: CasRecoveryReport::default(),
            slices_executed: 0,
            max_slice_entries: 0,
            max_slice_bytes: 0,
            metrics: AuditMetrics::default(),
            root_mismatch_aborted: false,
        }
    }

    /// Overrides the reference clock and pending grace window for deterministic testing.
    pub fn with_clock_and_grace(mut self, now: SystemTime, pending_grace: Duration) -> Self {
        self.now = now;
        self.pending_grace = pending_grace;
        self
    }

    fn verify_root_unchanged(&self) -> bool {
        match verify_real_directory(&self.blobs_dir) {
            Ok(cur) => {
                cur == self.blobs_canon
                    && cur == self.cancel.expected_blobs_canon()
                    && self
                        .root_identity
                        .as_ref()
                        .is_ok_and(|identity| identity.matches(&self.blobs_dir))
            }
            Err(_) => false,
        }
    }

    fn build_report(&self, cancelled: bool) -> SegmentedCasAuditReport {
        let mut cas_report = self.report.clone();
        if self.root_mismatch_aborted {
            cas_report.status = CasRecoveryStatus::Failed;
        } else if cancelled
            || !self.references_complete
            || self.orphan_candidates_retry_exhausted > 0
            || cas_report.skipped_unprotected_orphan_scan
            || cas_report.skipped_redirected_entries > 0
            || cas_report.skipped_clock_skew_entries > 0
            || cas_report.io_errors > 0
        {
            cas_report.status = CasRecoveryStatus::Incomplete;
        } else {
            cas_report.status = CasRecoveryStatus::Complete;
        }
        SegmentedCasAuditReport {
            cas_report,
            slices_executed: self.slices_executed,
            max_slice_entries: self.max_slice_entries,
            max_slice_bytes: self.max_slice_bytes,
            logical_file_bytes: self.logical_file_bytes,
            max_deferred_path_bytes: self.max_deferred_path_bytes,
            scanned_pending_entries: self.scanned_pending_entries,
            scanned_root_entries: self.scanned_root_entries,
            scanned_shard_entries: self.scanned_shard_entries,
            max_orphan_candidates: self.max_orphan_candidates,
            orphan_candidates_retry_exhausted: self.orphan_candidates_retry_exhausted,
            max_slice_duration_ms: self.metrics.max_slice_duration_ms,
            max_lock_acquire_ms: self.metrics.max_lock_acquire_ms,
            max_lock_hold_ms: self.metrics.max_lock_hold_ms,
            max_candidate_prepare_ms: self.metrics.max_candidate_prepare_ms,
            max_candidate_recheck_ms: self.metrics.max_candidate_recheck_ms,
            max_candidate_unlink_ms: self.metrics.max_candidate_unlink_ms,
            scanned_ref_rows: self.ref_cursor.scanned_rows_total,
            cancelled,
            references_complete: self.references_complete,
            root_mismatch_aborted: self.root_mismatch_aborted,
        }
    }

    /// Advances the audit by at most one bounded slice and returns whether more slices remain.
    pub fn step_slice(&mut self) -> CasAuditStepOutcome {
        if matches!(self.stage, AuditStage::Done) {
            return CasAuditStepOutcome::Completed(self.build_report(false));
        }
        self.slice_candidates = 0;
        let slice_start = Instant::now();
        let mut slice_entries = 0usize;
        let mut slice_bytes = 0u64;
        let locks = SliceLocks::new(slice_start);
        if self.cancel.is_cancelled() {
            self.record_slice_metrics(slice_entries, slice_bytes, slice_start, &locks);
            self.finish_directory_scan();
            return CasAuditStepOutcome::Cancelled(self.build_report(true));
        }
        if !self.verify_root_unchanged() {
            self.root_mismatch_aborted = true;
            self.report.skipped_redirected_entries += 1;
            self.report.skipped_unprotected_orphan_scan = true;
            self.record_slice_metrics(slice_entries, slice_bytes, slice_start, &locks);
            self.finish_directory_scan();
            return CasAuditStepOutcome::Failed(self.build_report(false));
        }

        let work_budget = match self.stage {
            AuditStage::CollectReferences => self.budget,
            AuditStage::AuditPending => CasAuditBudget {
                max_entries_per_slice: self.budget.max_entries_per_slice.min(8),
                ..self.budget
            },
            AuditStage::ScanShardEntries => CasAuditBudget {
                max_entries_per_slice: self.budget.max_entries_per_slice.min(4),
                ..self.budget
            },
            AuditStage::Done => self.budget,
        };
        let budget_exhausted = |entries: usize, bytes: u64, start: Instant, b: CasAuditBudget| {
            entries >= b.max_entries_per_slice.max(1)
                || bytes >= b.max_bytes_per_slice.max(1)
                || slice_time_exhausted(start, b.max_slice_duration)
        };

        match self.stage {
            AuditStage::CollectReferences => {
                match self.step_collect_references_slice(
                    slice_start,
                    &mut slice_entries,
                    &mut slice_bytes,
                    &locks,
                ) {
                    Ok(true) => {
                        self.references_complete = true;
                        self.report.referenced_blobs = self.ref_cursor.non_empty_refs_seen;
                        self.stage = AuditStage::AuditPending;
                    }
                    Ok(false) => {}
                    Err(_) => {
                        // Incomplete reference set: MUST NEVER delete any orphan blob.
                        self.references_complete = false;
                        self.pending_safe_for_orphan_gc = false;
                        self.report.io_errors += 1;
                        self.report.skipped_unprotected_orphan_scan = true;
                        self.stage = AuditStage::Done;
                        self.record_slice_metrics(slice_entries, slice_bytes, slice_start, &locks);
                        return CasAuditStepOutcome::Failed(self.build_report(false));
                    }
                }
            }
            AuditStage::AuditPending | AuditStage::ScanShardEntries => {
                let initial_stage = self.stage;
                while !budget_exhausted(slice_entries, slice_bytes, slice_start, work_budget) {
                    if self.cancel.is_cancelled() || !self.verify_root_unchanged() {
                        break;
                    }
                    let processed = match self.stage {
                        AuditStage::AuditPending => self.step_pending(&mut slice_bytes, &locks),
                        AuditStage::ScanShardEntries => self.step_shards(&mut slice_bytes, &locks),
                        _ => break,
                    };
                    match processed {
                        Some(true) => slice_entries += 1,
                        Some(false) => {}
                        None => break,
                    }
                    // Do not stack independent unlink attempts or spend the pending
                    // directory budget on a newly opened shard in the same slice.
                    if self.slice_candidates != 0 || self.stage != initial_stage {
                        break;
                    }
                }
            }
            AuditStage::Done => {}
        }

        if self.cancel.is_cancelled() {
            self.record_slice_metrics(slice_entries, slice_bytes, slice_start, &locks);
            self.finish_directory_scan();
            CasAuditStepOutcome::Cancelled(self.build_report(true))
        } else if !self.verify_root_unchanged() {
            self.root_mismatch_aborted = true;
            self.report.skipped_redirected_entries += 1;
            self.report.skipped_unprotected_orphan_scan = true;
            self.record_slice_metrics(slice_entries, slice_bytes, slice_start, &locks);
            self.finish_directory_scan();
            CasAuditStepOutcome::Failed(self.build_report(false))
        } else if matches!(self.stage, AuditStage::Done) {
            self.record_slice_metrics(slice_entries, slice_bytes, slice_start, &locks);
            CasAuditStepOutcome::Completed(self.build_report(false))
        } else {
            let slice_duration_ms =
                self.record_slice_metrics(slice_entries, slice_bytes, slice_start, &locks);
            CasAuditStepOutcome::Continue {
                slice_entries,
                slice_bytes,
                slice_duration_ms,
                lock_hold_ms: locks.hold_ms(),
            }
        }
    }

    fn finish_directory_scan(&mut self) {
        self.pending = None;
        self.pending_identity = None;
        self.root_entries = None;
        self.current_shard = None;
        self.detached_blob = None;
        self.orphan_retry = None;
        self.stage = AuditStage::Done;
    }

    fn step_pending(&mut self, slice_bytes: &mut u64, locks: &SliceLocks) -> Option<bool> {
        if self.pending.is_none() {
            let path = self.blobs_dir.join(".pending");
            match verify_real_child_directory(&path, &self.blobs_canon) {
                Ok(canon) => match OpenAuditDirectory::open(path, canon) {
                    Ok(dir) => self.pending = Some(dir),
                    Err(_) => self.invalidate_pending(false),
                },
                Err(PathOwnershipError::NotFound) => {}
                Err(error) => self.invalidate_pending(error != PathOwnershipError::IoError),
            }
        }
        let Some(mut dir) = self.pending.take() else {
            self.stage = AuditStage::ScanShardEntries;
            return None;
        };
        if !dir.is_unchanged(&self.blobs_canon) {
            self.invalidate_pending(true);
            self.stage = AuditStage::ScanShardEntries;
            return None;
        }
        let limit = self.budget.max_bytes_per_slice.max(1);
        match dir.entries.next(slice_bytes, limit) {
            AuditDirectoryEntry::Ready(path) => {
                self.audit_single_pending_entry(&dir, &path, locks);
            }
            AuditDirectoryEntry::Unreadable => self.invalidate_pending(false),
            AuditDirectoryEntry::Oversized => {
                self.report.skipped_unknown_entries += 1;
                self.pending_safe_for_orphan_gc = false;
                self.report.skipped_unprotected_orphan_scan = true;
            }
            AuditDirectoryEntry::Deferred => {
                self.max_deferred_path_bytes = self
                    .max_deferred_path_bytes
                    .max(dir.entries.deferred_bytes());
                self.pending = Some(dir);
                return None;
            }
            AuditDirectoryEntry::End => {
                self.pending_identity = Some(dir.identity);
                self.stage = AuditStage::ScanShardEntries;
                return None;
            }
        }
        self.scanned_pending_entries += 1;
        self.pending = Some(dir);
        Some(true)
    }

    fn invalidate_pending(&mut self, redirected: bool) {
        self.pending_safe_for_orphan_gc = false;
        self.report.skipped_unprotected_orphan_scan = true;
        if redirected {
            self.report.skipped_redirected_entries += 1;
        } else {
            self.report.io_errors += 1;
        }
    }

    fn pending_unchanged(&self) -> bool {
        let path = self.blobs_dir.join(".pending");
        match verify_real_child_directory(&path, &self.blobs_canon) {
            Ok(_) => self
                .pending_identity
                .as_ref()
                .is_none_or(|identity| identity.matches(&path)),
            Err(PathOwnershipError::NotFound) => self.pending_identity.is_none(),
            Err(_) => false,
        }
    }

    fn step_shards(&mut self, slice_bytes: &mut u64, locks: &SliceLocks) -> Option<bool> {
        let limit = self.budget.max_bytes_per_slice.max(1);
        if let Some(mut shard) = self.current_shard.take() {
            if !shard.is_unchanged(&self.blobs_canon) {
                self.report.skipped_redirected_entries += 1;
                self.orphan_retry = None;
                self.detached_blob = None;
                return Some(false);
            }
            if let Some(detached) = self.detached_blob.take() {
                // Finish a committed removal without retaining either foreground lock.
                *slice_bytes += directory_path_bytes(&detached);
                self.slice_candidates = 1;
                let started = Instant::now();
                match verify_real_child_file(&detached, &shard.canon) {
                    Ok(_) => match fs::remove_file(&detached) {
                        Ok(()) => self.report.removed_orphan_blobs += 1,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => self.report.io_errors += 1,
                    },
                    Err(PathOwnershipError::NotFound) => {}
                    Err(PathOwnershipError::IoError) => self.report.io_errors += 1,
                    Err(_) => self.report.skipped_redirected_entries += 1,
                }
                self.metrics.record_candidate_unlink(started.elapsed());
                self.current_shard = Some(shard);
                return Some(true);
            }
            if let Some(retry) = self.orphan_retry.take() {
                // A retry begins a new slice and revalidates the candidate under a fresh lease.
                *slice_bytes += directory_path_bytes(&retry.path);
                self.reclaim_with_retry(&shard, &retry.path, retry.attempts, locks);
                self.current_shard = Some(shard);
                return Some(true);
            }
            match shard.entries.next(slice_bytes, limit) {
                AuditDirectoryEntry::Ready(path) => {
                    let logical = self.scan_single_shard_entry(&shard, &path, locks);
                    self.logical_file_bytes = self.logical_file_bytes.saturating_add(logical);
                }
                AuditDirectoryEntry::Unreadable => self.report.io_errors += 1,
                AuditDirectoryEntry::Oversized => self.report.skipped_unknown_entries += 1,
                AuditDirectoryEntry::Deferred => {
                    self.max_deferred_path_bytes = self
                        .max_deferred_path_bytes
                        .max(shard.entries.deferred_bytes());
                    self.current_shard = Some(shard);
                    return None;
                }
                AuditDirectoryEntry::End => return Some(false),
            }
            self.scanned_shard_entries += 1;
            self.current_shard = Some(shard);
            return Some(true);
        }

        if self.root_entries.is_none() {
            match AuditDirectory::open(&self.blobs_dir) {
                Ok(entries) => self.root_entries = Some(entries),
                Err(_) => {
                    self.report.io_errors += 1;
                    self.finish_directory_scan();
                    return None;
                }
            }
        }
        let entries = self.root_entries.as_mut()?;
        match entries.next(slice_bytes, limit) {
            AuditDirectoryEntry::Ready(path) => self.open_shard(path),
            AuditDirectoryEntry::Unreadable => self.report.io_errors += 1,
            AuditDirectoryEntry::Oversized => self.report.skipped_unknown_entries += 1,
            AuditDirectoryEntry::Deferred => {
                self.max_deferred_path_bytes =
                    self.max_deferred_path_bytes.max(entries.deferred_bytes());
                return None;
            }
            AuditDirectoryEntry::End => {
                self.finish_directory_scan();
                return None;
            }
        }
        self.scanned_root_entries += 1;
        Some(true)
    }

    fn open_shard(&mut self, path: PathBuf) {
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        if matches!(name, ".pending" | ".gc.lock" | ".locks") {
            return;
        }
        if !is_valid_hex_shard_name(name) {
            self.report.skipped_unknown_entries += 1;
            return;
        }
        match verify_real_child_directory(&path, &self.blobs_canon) {
            Ok(canon) => match OpenAuditDirectory::open(path, canon) {
                Ok(dir) => self.current_shard = Some(dir),
                Err(_) => self.report.io_errors += 1,
            },
            Err(PathOwnershipError::NotFound) => {}
            Err(PathOwnershipError::IoError) => self.report.io_errors += 1,
            Err(_) => self.report.skipped_redirected_entries += 1,
        }
    }

    fn record_slice_metrics(
        &mut self,
        entries: usize,
        bytes: u64,
        start: Instant,
        locks: &SliceLocks,
    ) -> u64 {
        self.slices_executed += 1;
        self.max_slice_entries = self.max_slice_entries.max(entries);
        self.max_slice_bytes = self.max_slice_bytes.max(bytes);
        self.metrics.record_slice(start, locks)
    }

    /// Advances cursor-paginated reference scanning across `clip_items` and `item_formats` within
    /// one bounded slice, counting every scanned row (including duplicates and NULLs), releasing
    /// the SQLite connection lock at the end of every slice, and returning `Ok(true)` only once
    /// both tables have reached EOF cleanly.
    fn step_collect_references_slice(
        &mut self,
        slice_start: Instant,
        slice_entries: &mut usize,
        slice_bytes: &mut u64,
        locks: &SliceLocks,
    ) -> Result<bool, StorageError> {
        let max_entries = self.budget.max_entries_per_slice.max(1);
        let max_bytes = self.budget.max_bytes_per_slice.max(1);
        let max_dur = self.budget.max_slice_duration;
        let max_lock = self.budget.max_lock_hold;

        // Keep only one small batch of owned references. Hashing does not
        // need SQLite and must not block a foreground writer.
        const BATCH: usize = 16;
        let scan_start = Instant::now();
        let exhausted = || {
            self.cancel.is_cancelled()
                || slice_time_exhausted(slice_start, max_dur)
                || scan_start.elapsed() >= max_lock
        };
        while *slice_entries < max_entries && *slice_bytes < max_bytes && !exhausted() {
            let (sql, cursor) = if self.ref_cursor.next_clip_id.is_some() {
                (
                    "SELECT id, thumb_ref FROM clip_items WHERE id >= ?1 ORDER BY id ASC LIMIT ?2",
                    &mut self.ref_cursor.next_clip_id,
                )
            } else {
                (
                    "SELECT id, blob_hash FROM item_formats WHERE id >= ?1 ORDER BY id ASC LIMIT ?2",
                    &mut self.ref_cursor.next_format_id,
                )
            };
            let Some(lower_bound) = *cursor else {
                break;
            };
            let limit = (max_entries - *slice_entries).min(BATCH);
            let mut byte_limit_reached = false;
            let mut batch: [Option<ReferenceKey>; BATCH] = std::array::from_fn(|_| None);
            {
                let Some(conn) = locks.measure(|| self.store.try_lock_conn())? else {
                    break;
                };
                if exhausted() {
                    break;
                }
                let db_error = |err: rusqlite::Error| {
                    StorageError::database(format!("segmented reference scan: {err}"))
                };
                let mut stmt = conn.prepare_cached(sql).map_err(db_error)?;
                let mut rows = stmt
                    .query(params![
                        lower_bound,
                        i64::try_from(limit).unwrap_or(i64::MAX)
                    ])
                    .map_err(db_error)?;
                for slot in &mut batch[..limit] {
                    if *slice_bytes >= max_bytes || exhausted() {
                        break;
                    }
                    let Some(row) = rows.next().map_err(db_error)? else {
                        *cursor = None;
                        break;
                    };
                    let id: i64 = row.get(0).map_err(db_error)?;
                    let hash = match row.get_ref(1).map_err(db_error)? {
                        rusqlite::types::ValueRef::Null => None,
                        rusqlite::types::ValueRef::Text(bytes) => {
                            Some(std::str::from_utf8(bytes).map_err(|err| {
                                StorageError::database(format!("audit reference: {err}"))
                            })?)
                        }
                        _ => {
                            return Err(StorageError::database(
                                "invalid audit reference type".to_owned(),
                            ));
                        }
                    };
                    let bytes =
                        REF_ROW_BASE_BYTES.saturating_add(hash.map_or(0, |s| s.len() as u64));
                    if bytes > max_bytes.saturating_sub(*slice_bytes) {
                        // Never skip a reference that cannot fit. A single oversized
                        // row aborts the audit before any orphan can be removed.
                        if *slice_entries == 0 {
                            return Err(StorageError::database(
                                "audit row exceeds slice budget".to_owned(),
                            ));
                        }
                        byte_limit_reached = true;
                        break;
                    }
                    *slot = hash.filter(|s| !s.is_empty()).map(ReferenceKey::capture);
                    *cursor = id.checked_add(1);
                    self.ref_cursor.scanned_rows_total += 1;
                    *slice_entries += 1;
                    *slice_bytes += bytes;
                }
            }
            for hash in batch.iter().flatten() {
                self.ref_bloom.insert(hash);
                self.ref_cursor.non_empty_refs_seen += 1;
            }
            if byte_limit_reached {
                break;
            }
        }
        Ok(self.ref_cursor.next_clip_id.is_none() && self.ref_cursor.next_format_id.is_none())
    }

    /// Resolves whether `hash` is currently referenced by SQLite using the fixed-size Bloom filter
    /// as a fast zero-lock negative gate and an indexed single-row query on Bloom hit to eliminate
    /// false positives.
    fn is_hash_referenced(&self, hash: &str, locks: &SliceLocks) -> Result<bool, StorageError> {
        if !self.ref_bloom.might_contain(hash) {
            return Ok(false);
        }
        let conn = locks
            .measure(|| self.store.try_lock_conn())?
            .ok_or_else(|| {
                StorageError::database("history connection busy during audit".to_owned())
            })?;
        let referenced: bool = conn
            .query_row(GC_BLOB_REFERENCED_EXISTS_SQL, params![hash], |r| {
                r.get::<_, i64>(0)
            })
            .map(|flag| flag != 0)
            .map_err(|err| StorageError::database(format!("segmented audit ref recheck: {err}")))?;
        drop(conn);
        Ok(referenced)
    }

    fn audit_single_pending_entry(
        &mut self,
        pending: &OpenAuditDirectory,
        path: &Path,
        locks: &SliceLocks,
    ) {
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            self.pending_safe_for_orphan_gc = false;
            self.report.skipped_unknown_entries += 1;
            self.report.skipped_unprotected_orphan_scan = true;
            return;
        };
        let Some(hash) = file_name.strip_suffix(".pending") else {
            self.pending_safe_for_orphan_gc = false;
            self.report.skipped_unknown_entries += 1;
            self.report.skipped_unprotected_orphan_scan = true;
            return;
        };
        if !is_valid_blob_hash_hex(hash) {
            self.pending_safe_for_orphan_gc = false;
            self.report.skipped_unknown_entries += 1;
            self.report.skipped_unprotected_orphan_scan = true;
            return;
        }
        let meta = match verify_real_child_file(path, &pending.canon) {
            Ok(m) => m,
            Err(PathOwnershipError::NotFound) => return,
            Err(PathOwnershipError::Redirected | PathOwnershipError::NotExpectedType) => {
                self.pending_safe_for_orphan_gc = false;
                self.report.skipped_redirected_entries += 1;
                self.report.skipped_unprotected_orphan_scan = true;
                return;
            }
            Err(PathOwnershipError::IoError) => {
                self.pending_safe_for_orphan_gc = false;
                self.report.io_errors += 1;
                self.report.skipped_unprotected_orphan_scan = true;
                return;
            }
        };
        self.logical_file_bytes = self.logical_file_bytes.saturating_add(meta.len());
        let committed = match self.is_hash_referenced(hash, locks) {
            Ok(referenced) => referenced,
            Err(_) => {
                self.pending_safe_for_orphan_gc = false;
                self.report.io_errors += 1;
                self.report.skipped_unprotected_orphan_scan = true;
                return;
            }
        };
        let should_remove = if committed {
            true
        } else {
            match evaluate_entry_age(&meta, self.now, self.pending_grace) {
                EntryAgeStatus::Expired => true,
                EntryAgeStatus::Fresh => false,
                EntryAgeStatus::ClockSkewOrFuture => {
                    self.report.skipped_clock_skew_entries += 1;
                    false
                }
                EntryAgeStatus::MetadataUnreadable => {
                    self.pending_safe_for_orphan_gc = false;
                    self.report.io_errors += 1;
                    self.report.skipped_unprotected_orphan_scan = true;
                    false
                }
            }
        };
        if should_remove {
            let _lease = match locks.measure(|| self.store.blobs().try_lock_shard_exclusive(hash)) {
                Ok(Some(lease)) => lease,
                Ok(None) => {
                    self.report.skipped_active_writers += 1;
                    return;
                }
                Err(_) => {
                    self.invalidate_pending(false);
                    return;
                }
            };
            let still_committed = if committed {
                match self.is_hash_referenced(hash, locks) {
                    Ok(referenced) => referenced,
                    Err(_) => {
                        self.invalidate_pending(false);
                        return;
                    }
                }
            } else {
                false
            };
            if !self.cancel.is_cancelled()
                && self.verify_root_unchanged()
                && pending.is_unchanged(&self.blobs_canon)
                && verify_real_child_file(path, &pending.canon).is_ok_and(|live| {
                    still_committed
                        || matches!(
                            evaluate_entry_age(&live, self.now, self.pending_grace),
                            EntryAgeStatus::Expired
                        )
                })
            {
                match fs::remove_file(path) {
                    Ok(()) => self.report.removed_stale_pending_markers += 1,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => {
                        self.report.io_errors += 1;
                    }
                }
            } else {
                self.pending_safe_for_orphan_gc = false;
                self.report.skipped_redirected_entries += 1;
                self.report.skipped_unprotected_orphan_scan = true;
            }
        }
    }

    fn scan_single_shard_entry(
        &mut self,
        shard: &OpenAuditDirectory,
        path: &Path,
        locks: &SliceLocks,
    ) -> u64 {
        let shard_name = shard
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let shard_canon = &shard.canon;
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            self.report.skipped_unknown_entries += 1;
            return 0;
        };
        if file_name.starts_with('.') && file_name.ends_with(".tmp") {
            let Some(tmp_hash) = parse_cas_blob_temp_filename(file_name, shard_name) else {
                self.report.skipped_unknown_entries += 1;
                return 0;
            };
            let meta = match verify_real_child_file(path, shard_canon) {
                Ok(m) => m,
                Err(PathOwnershipError::NotFound) => return 0,
                Err(PathOwnershipError::Redirected | PathOwnershipError::NotExpectedType) => {
                    self.report.skipped_redirected_entries += 1;
                    return 0;
                }
                Err(PathOwnershipError::IoError) => {
                    self.report.io_errors += 1;
                    return 0;
                }
            };
            let file_bytes = meta.len();
            match evaluate_entry_age(&meta, self.now, self.min_age) {
                EntryAgeStatus::Expired => {}
                EntryAgeStatus::Fresh => return file_bytes,
                EntryAgeStatus::ClockSkewOrFuture => {
                    self.report.skipped_clock_skew_entries += 1;
                    return file_bytes;
                }
                EntryAgeStatus::MetadataUnreadable => {
                    self.report.io_errors += 1;
                    return file_bytes;
                }
            }
            let _lease =
                match locks.measure(|| self.store.blobs().try_lock_shard_exclusive(tmp_hash)) {
                    Ok(Some(l)) => l,
                    Ok(None) => {
                        self.report.skipped_active_writers += 1;
                        return file_bytes;
                    }
                    Err(_) => {
                        self.report.io_errors += 1;
                        return file_bytes;
                    }
                };
            if matches!(probe_temp_file_inactive(path), TempFileActivity::Inactive)
                && !self.cancel.is_cancelled()
                && self.verify_root_unchanged()
                && shard.is_unchanged(&self.blobs_canon)
                && verify_real_child_file(path, shard_canon).is_ok_and(|live| {
                    matches!(
                        evaluate_entry_age(&live, self.now, self.min_age),
                        EntryAgeStatus::Expired
                    )
                })
            {
                match fs::remove_file(path) {
                    Ok(()) => self.report.removed_temp_files += 1,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => self.report.io_errors += 1,
                }
            } else {
                self.report.skipped_active_writers += 1;
            }
            return file_bytes;
        }

        let Some(hash) = file_name.strip_suffix(".blob") else {
            self.report.skipped_unknown_entries += 1;
            return 0;
        };
        if !is_valid_blob_hash_hex(hash) || !hash.starts_with(shard_name) {
            self.report.skipped_unknown_entries += 1;
            return 0;
        }
        let meta = match verify_real_child_file(path, shard_canon) {
            Ok(m) => m,
            Err(PathOwnershipError::NotFound) => return 0,
            Err(PathOwnershipError::Redirected | PathOwnershipError::NotExpectedType) => {
                self.report.skipped_redirected_entries += 1;
                return 0;
            }
            Err(PathOwnershipError::IoError) => {
                self.report.io_errors += 1;
                return 0;
            }
        };
        let file_bytes = meta.len();
        if self.ref_bloom.might_contain(hash) {
            match self.is_hash_referenced(hash, locks) {
                Ok(true) => return file_bytes,
                Ok(false) => {}
                Err(_) => {
                    self.report.io_errors += 1;
                    return file_bytes;
                }
            }
        }
        if !self.pending_safe_for_orphan_gc {
            self.report.skipped_pending_blobs += 1;
            return file_bytes;
        }
        match evaluate_entry_age(&meta, self.now, self.min_age) {
            EntryAgeStatus::Expired => {}
            EntryAgeStatus::Fresh => return file_bytes,
            EntryAgeStatus::ClockSkewOrFuture => {
                self.report.skipped_clock_skew_entries += 1;
                return file_bytes;
            }
            EntryAgeStatus::MetadataUnreadable => {
                self.report.io_errors += 1;
                return file_bytes;
            }
        }
        self.reclaim_with_retry(shard, path, 0, locks);
        file_bytes
    }

    fn reclaim_with_retry(
        &mut self,
        shard: &OpenAuditDirectory,
        path: &Path,
        attempts: usize,
        locks: &SliceLocks,
    ) {
        let Some(hash) = path.file_stem().and_then(|stem| stem.to_str()) else {
            return;
        };
        self.slice_candidates += 1;
        self.max_orphan_candidates = self.max_orphan_candidates.max(self.slice_candidates);
        let retry = self.reclaim_single_candidate(shard, path, hash, locks);
        if retry {
            if attempts < self.budget.max_retries {
                self.max_deferred_path_bytes =
                    self.max_deferred_path_bytes.max(directory_path_bytes(path));
                self.orphan_retry = Some(OrphanRetry {
                    path: path.to_owned(),
                    attempts: attempts + 1,
                });
            } else {
                self.orphan_candidates_retry_exhausted += 1;
            }
        }
    }

    /// Returns whether the candidate needs another slice.
    fn reclaim_single_candidate(
        &mut self,
        shard: &OpenAuditDirectory,
        path: &Path,
        hash: &str,
        locks: &SliceLocks,
    ) -> bool {
        let candidate_started = Instant::now();
        if !self.pending_unchanged() {
            self.invalidate_pending(true);
            return false;
        }
        if self
            .store
            .blobs()
            .is_blob_pending_with_grace(hash, self.pending_grace)
        {
            self.report.skipped_pending_blobs += 1;
            return false;
        }
        if self.store.blobs().is_blob_read_leased(hash) {
            self.report.skipped_read_leased_blobs += 1;
            return false;
        }
        if self.cancel.is_cancelled() {
            return false;
        }

        // Fault hooks and other potentially blocking work must run outside the shard lock.
        // The candidate is revalidated after acquiring the lock before unlinking.
        if self
            .store
            .check_fault_stage(StorageFaultStage::BeforeGcUnlink)
            .is_err()
        {
            self.report.io_errors += 1;
            return false;
        }
        self.metrics
            .record_candidate_prepare(candidate_started.elapsed());
        if candidate_started.elapsed() >= self.budget.max_lock_hold {
            return true;
        }

        // Reuse the shard temp grammar so interrupted removals are swept on restart.
        let detached = cbx_config::unique_temp_path(path, "orphan");
        let cost = directory_path_bytes(&detached);
        if cost > self.budget.max_bytes_per_slice {
            self.report.skipped_unknown_entries += 1;
            return false;
        }
        let lock_t0 = Instant::now();
        let allowance = cas_audit_metrics::recheck_allowance(
            self.budget
                .max_lock_hold
                .min(self.budget.max_slice_duration),
            locks.remaining(self.budget.max_slice_duration),
        );
        if allowance.is_zero() {
            return true;
        }
        let out_of_time = || lock_t0.elapsed() >= allowance;
        let shard_ex_lease =
            match locks.measure(|| self.store.blobs().try_lock_shard_exclusive(hash)) {
                Ok(Some(lease)) => lease,
                Ok(None) => {
                    self.report.skipped_active_writers += 1;
                    return false;
                }
                Err(_) => {
                    self.report.io_errors += 1;
                    return false;
                }
            };
        let recheck_started = Instant::now();
        let recheck = (|| {
            if out_of_time() {
                return Some(true);
            }
            if self.cancel.is_cancelled() || !self.verify_root_unchanged() {
                return Some(false);
            }
            if out_of_time() {
                return Some(true);
            }
            if !shard.is_unchanged(&self.blobs_canon) {
                return Some(false);
            }
            if out_of_time() {
                return Some(true);
            }
            if !self.pending_unchanged() {
                return Some(false);
            }
            if out_of_time() {
                return Some(true);
            }
            if !verify_real_child_file(path, &shard.canon).is_ok_and(|live| {
                matches!(
                    evaluate_entry_age(&live, self.now, self.min_age),
                    EntryAgeStatus::Expired
                )
            }) {
                return Some(false);
            }
            if out_of_time() {
                return Some(true);
            }
            if self
                .store
                .blobs()
                .is_blob_pending_with_grace(hash, self.pending_grace)
            {
                return Some(false);
            }
            if self.store.blobs().is_blob_read_leased(hash) {
                self.report.skipped_read_leased_blobs += 1;
                return Some(false);
            }
            out_of_time().then_some(true)
        })();
        self.metrics
            .record_candidate_recheck(recheck_started.elapsed());
        if let Some(retry) = recheck {
            return retry;
        }

        let detach = (|| -> Result<bool, StorageError> {
            let Some(conn) = locks.measure(|| self.store.try_lock_conn())? else {
                return Ok(true);
            };
            if out_of_time() {
                return Ok(true);
            }
            let mut stmt = conn
                .prepare_cached(GC_BLOB_REFERENCED_EXISTS_SQL)
                .map_err(|err| StorageError::database(format!("segmented recheck: {err}")))?;
            if out_of_time() {
                return Ok(true);
            }
            if stmt
                .query_row(params![hash], |r| r.get::<_, bool>(0))
                .map_err(|err| StorageError::database(format!("segmented recheck row: {err}")))?
                || self.cancel.is_cancelled()
            {
                return Ok(false);
            }
            if out_of_time() {
                return Ok(true);
            }
            // Never replace an earlier process's temporary file after PID reuse.
            if !matches!(fs::symlink_metadata(&detached), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            {
                return Ok(true);
            }
            if out_of_time() || self.cancel.is_cancelled() {
                return Ok(true);
            }
            match fs::rename(path, &detached) {
                Ok(()) => {
                    self.max_deferred_path_bytes = self.max_deferred_path_bytes.max(cost);
                    self.detached_blob = Some(detached);
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => self.report.io_errors += 1,
            }
            Ok(false)
        })();
        drop(shard_ex_lease);
        match detach {
            Ok(retry) => retry,
            Err(_) => {
                self.report.io_errors += 1;
                false
            }
        }
    }
}
