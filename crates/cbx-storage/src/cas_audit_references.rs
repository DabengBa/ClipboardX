use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cbx_domain::StorageError;
use rusqlite::{Connection, OpenFlags, params};

use super::{PhaseTimer, SegmentedCasAuditJob, SliceLocks, slice_time_exhausted};

const REF_ROW_BASE_BYTES: u64 = 16;

/// Stable primary-key cursor state across paginated `clip_items` and `item_formats` reference scans.
pub(super) struct RefScanCursor {
    reader: Option<Connection>,
    next_clip_id: Option<i64>,
    next_format_id: Option<i64>,
    pub(super) scanned_rows_total: usize,
    pub(super) non_empty_refs_seen: usize,
}

impl Default for RefScanCursor {
    fn default() -> Self {
        // SQLite accepts explicit nonpositive rowids even on AUTOINCREMENT tables.
        Self {
            reader: None,
            next_clip_id: Some(i64::MIN),
            next_format_id: Some(i64::MIN),
            scanned_rows_total: 0,
            non_empty_refs_seen: 0,
        }
    }
}

impl RefScanCursor {
    pub(super) fn close(&mut self) {
        self.reader = None;
    }
}

/// Each batch has its own WAL snapshot. Deletion still requires the writer connection.
fn open_reference_reader(path: &Path) -> Result<Connection, StorageError> {
    if !path.is_absolute() {
        return Err(StorageError::database("missing history database path"));
    }
    let configure = || -> rusqlite::Result<Connection> {
        let reader = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        reader.busy_timeout(Duration::ZERO)?;
        reader.execute_batch(
            "PRAGMA query_only = ON; PRAGMA cache_size = -128; PRAGMA temp_store = MEMORY;",
        )?;
        Ok(reader)
    };
    configure().map_err(|err| StorageError::database(format!("open audit reader: {err}")))
}

const REF_BLOOM_WORDS: usize = 8_192; // Fixed 64 KiB bitset (524,288 bits) independent of DB row count.
const REF_BLOOM_BITS: usize = REF_BLOOM_WORDS * 64;

/// Copy ordinary CAS keys without allocating while the SQLite cursor is held.
enum ReferenceKey {
    Digest([u8; 64]),
    Other(Box<str>),
}

impl ReferenceKey {
    fn capture(value: &str) -> Self {
        match value.as_bytes().try_into() {
            Ok(digest) => Self::Digest(digest),
            Err(_) => Self::Other(value.into()),
        }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Self::Digest(digest) => digest,
            Self::Other(value) => value.as_bytes(),
        }
    }
}

/// Fixed-size O(1) memory Bloom filter accelerating live-reference checks without retaining an
/// unbounded in-memory `HashSet<String>` across 100k+ reference rows.
///
/// False negatives are impossible for hashes inserted during the completed cursor scan; rare false
/// positives are resolved deterministically against the indexed `GC_BLOB_REFERENCED_EXISTS_SQL`.
pub(super) struct FixedRefBloomFilter {
    words: Box<[u64; REF_BLOOM_WORDS]>,
}

impl FixedRefBloomFilter {
    pub(super) fn new() -> Self {
        Self {
            words: Box::new([0u64; REF_BLOOM_WORDS]),
        }
    }

    fn hashes(key: &[u8]) -> [usize; 3] {
        let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
        let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
        for &b in key {
            let lb = b.to_ascii_lowercase() as u64;
            h1 ^= lb;
            h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
            h2 = h2
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                .wrapping_add(lb ^ 0x55);
        }
        let h3 = h1.wrapping_add(h2.rotate_left(17));
        [
            (h1 as usize) % REF_BLOOM_BITS,
            (h2 as usize) % REF_BLOOM_BITS,
            (h3 as usize) % REF_BLOOM_BITS,
        ]
    }

    fn insert(&mut self, key: &ReferenceKey) {
        for bit in Self::hashes(key.bytes()) {
            self.words[bit >> 6] |= 1u64 << (bit & 63);
        }
    }

    pub(super) fn might_contain(&self, key: &str) -> bool {
        Self::hashes(key.as_bytes())
            .into_iter()
            .all(|bit| (self.words[bit >> 6] & (1u64 << (bit & 63))) != 0)
    }
}

impl SegmentedCasAuditJob {
    /// Advances cursor-paginated reference scanning across `clip_items` and `item_formats` within
    /// one bounded slice, counting every scanned row (including duplicates and NULLs), releasing
    /// the read snapshot at the end of every batch, and returning `Ok(true)` only once
    /// both tables have reached EOF cleanly.
    pub(super) fn step_collect_references_slice(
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

        // Resolve the writer's actual database once. Open and page it without
        // retaining the foreground mutex across any file or query operations.
        let reader = match &mut self.ref_cursor.reader {
            Some(reader) => reader,
            slot @ None => {
                let path = {
                    let Some(writer) = locks.measure(|| self.store.try_lock_conn())? else {
                        return Ok(false);
                    };
                    writer.path().map(PathBuf::from).ok_or_else(|| {
                        StorageError::database("history database path unavailable")
                    })?
                };
                slot.insert(open_reference_reader(&path)?)
            }
        };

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
                if exhausted() {
                    break;
                }
                let db_error = |err: rusqlite::Error| {
                    StorageError::database(format!("segmented reference scan: {err}"))
                };
                let _batch_time = PhaseTimer::start(&mut self.metrics.max_reference_batch_ms);
                let mut stmt = reader.prepare_cached(sql).map_err(db_error)?;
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
}

#[cfg(test)]
mod tests {
    use super::{FixedRefBloomFilter, ReferenceKey, open_reference_reader};

    #[test]
    fn reference_reader_does_not_create_or_modify_history() -> Result<(), Box<dyn std::error::Error>>
    {
        let path = std::env::temp_dir().join(format!(
            "cbx-audit-{}-{}.db",
            std::process::id(),
            rand::random::<u64>()
        ));
        assert!(open_reference_reader(std::path::Path::new("")).is_err());
        assert!(open_reference_reader(&path).is_err());
        assert!(!path.exists());
        let writer = rusqlite::Connection::open(&path)?;
        writer.execute_batch("CREATE TABLE data (id INTEGER PRIMARY KEY);")?;
        let reader = open_reference_reader(&path)?;
        assert!(
            reader
                .execute("INSERT INTO data DEFAULT VALUES", [])
                .is_err()
        );
        assert_eq!(
            reader.query_row("SELECT COUNT(*) FROM data", [], |r| r.get::<_, i64>(0))?,
            0
        );
        drop(reader);
        drop(writer);
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn reference_batch_preserves_digest_and_nonstandard_key_bytes() {
        for key in [
            "Ab".repeat(32),
            "a".repeat(63),
            "B".repeat(65),
            "é".repeat(32),
            "π".repeat(128),
        ] {
            let captured = ReferenceKey::capture(&key);
            assert_eq!(matches!(captured, ReferenceKey::Digest(_)), key.len() == 64);
            assert_eq!(captured.bytes(), key.as_bytes());
            let mut filter = FixedRefBloomFilter::new();
            filter.insert(&captured);
            assert!(filter.might_contain(&key));
            assert!(filter.might_contain(&key.to_ascii_lowercase()));
        }
    }
}
