//! Keyless content-addressed plaintext/LZ77-compressed `BlobStore` (`blobs/<2-hex>/<sha256>.blob`),
//! lossless WebP image slimming and thumbnail generation.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::image_ingest::{decode_image_bounded, encode_thumbnail_png};
use cbx_domain::image_budget::compute_downscaled_dimensions;
use cbx_domain::{BlobLifecycleLease, BlobStorePort, StorageError};
use image::ImageFormat;
use image::imageops::FilterType;
use sha2::{Digest, Sha256};

use crate::compress::{compress_lz77, decompress_lz77, is_likely_precompressed};
use cbx_config::fs_atomic::write_bytes_atomic_if_absent;

const PLAIN_COMPRESSED_MAGIC: &[u8; 4] = b"CXPZ";
const THUMB_MAX_EDGE: u32 = 256;
const COMPRESS_MIN_BYTES: usize = 512;
const COMPRESS_MIN_SAVINGS_BYTES: usize = 16;
const IMAGE_SLIM_MIN_BYTES: usize = 256 * 1024;
/// Maximum age of a pending-commit marker before garbage collection may reclaim the blob. Covers
/// a slow ingest/commit while bounding marker leaks from a crashed staging writer.
const PENDING_BLOB_MARKER_GRACE: std::time::Duration = std::time::Duration::from_secs(600);
/// Maximum wait for the cross-process CAS lifecycle lock before surfacing a timeout error.
const BLOB_LIFECYCLE_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Computes lowercase hex-encoded SHA-256 digest of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Keyless content-addressed plaintext/LZ77-compressed blob store (`blobs/<2-hex>/<sha256>.blob`).
///
/// Uncompressed payloads (such as PNG/WebP images or short texts) are stored directly as raw bytes
/// on disk; larger compressible payloads use the `CXPZ` keyless LZ77 header. Every read verifies
/// the restored plaintext against its SHA-256 content-address hash.
#[derive(Clone, Debug)]
pub struct BlobStore {
    root_dir: PathBuf,
    active_read_leases: Arc<Mutex<HashMap<String, usize>>>,
    lifecycle_lock_timeout: std::time::Duration,
}

impl BlobStore {
    pub fn new(root_dir: PathBuf) -> Result<Self, StorageError> {
        Self::with_lifecycle_lock_timeout(root_dir, BLOB_LIFECYCLE_LOCK_TIMEOUT)
    }

    /// Creates a [`BlobStore`] using an explicit bounded wait timeout for `.gc.lock`.
    pub fn with_lifecycle_lock_timeout(
        root_dir: PathBuf,
        lifecycle_lock_timeout: std::time::Duration,
    ) -> Result<Self, StorageError> {
        fs::create_dir_all(&root_dir)
            .map_err(|err| StorageError::blob_io(format!("create blob root failed: {err}")))?;
        Ok(Self {
            root_dir,
            active_read_leases: Arc::new(Mutex::new(HashMap::new())),
            lifecycle_lock_timeout,
        })
    }

    /// Writes content by its SHA-256 hash, returning the lowercase hex digest.
    ///
    /// Payloads larger than 512 bytes that are not already in a compressed binary format
    /// (such as PNG/JPEG/WebP/ZIP) are transparently compressed with keyless LZ77 under
    /// the `CXPZ` header whenever compression saves at least 16 bytes.
    pub fn put_bytes(&self, plaintext: &[u8]) -> Result<String, StorageError> {
        let should_try_compress =
            plaintext.len() > COMPRESS_MIN_BYTES && !is_likely_precompressed(plaintext);
        if should_try_compress
            && let Some(compressed) = compress_lz77(plaintext)
            && PLAIN_COMPRESSED_MAGIC
                .len()
                .saturating_add(compressed.len())
                .saturating_add(COMPRESS_MIN_SAVINGS_BYTES)
                < plaintext.len()
        {
            let mut framed = Vec::with_capacity(PLAIN_COMPRESSED_MAGIC.len() + compressed.len());
            framed.extend_from_slice(PLAIN_COMPRESSED_MAGIC);
            framed.extend_from_slice(&compressed);
            return self.write_blob_atomic(plaintext, &framed);
        }
        self.write_blob_atomic(plaintext, plaintext)
    }

    /// Stores raw plaintext bytes without LZ77 compression.
    pub fn put_uncompressed_bytes(&self, plaintext: &[u8]) -> Result<String, StorageError> {
        self.write_blob_atomic(plaintext, plaintext)
    }

    fn write_blob_atomic(
        &self,
        plaintext_for_hash: &[u8],
        on_disk_bytes: &[u8],
    ) -> Result<String, StorageError> {
        let hash = sha256_hex(plaintext_for_hash);
        let path = self.blob_path(&hash)?;
        // Acquire `L0(.gc.lock SH) -> L1(shard.lock SH)` across pending-marker publication and
        // blob materialization: honors any external exclusive `.gc.lock` lease while allowing
        // concurrent readers/writers, and strictly excludes concurrent exclusive shard GC.
        // Never holds SQLite locks, preserving the global acyclic lock order `L0 -> L1 -> L2`.
        let _lifecycle_lease = self.lock_blob_lifecycle_shared()?;
        let _shard_lease = self.lock_shard_shared(&hash)?;
        self.mark_blob_pending(&hash)?;
        write_bytes_atomic_if_absent(&path, on_disk_bytes)
            .map_err(|err| StorageError::blob_io(format!("write blob failed: {err}")))?;
        Ok(hash)
    }

    fn pending_marker_path(&self, hash: &str) -> Result<PathBuf, StorageError> {
        if hash.len() < 4 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StorageError::blob_io("malformed content hash".to_owned()));
        }
        Ok(self
            .root_dir
            .join(".pending")
            .join(format!("{hash}.pending")))
    }

    fn shard_lock_path(&self, hash: &str) -> Result<PathBuf, StorageError> {
        if hash.len() < 4 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StorageError::blob_io("malformed content hash".to_owned()));
        }
        let shard = hash[..2].to_ascii_lowercase();
        let locks_dir = self.root_dir.join(".locks");
        fs::create_dir_all(&locks_dir)
            .map_err(|err| StorageError::blob_io(format!("create blob lock dir failed: {err}")))?;
        Ok(locks_dir.join(format!("{shard}.lock")))
    }

    /// Acquires a cross-process shared advisory lock (`L1(shard, SH)`) for the 2-hex CAS shard
    /// containing `hash`, waiting up to `self.lifecycle_lock_timeout` when an exclusive reclaimer
    /// currently holds the shard. Released automatically by the OS if the holding process exits.
    fn lock_shard_shared(&self, hash: &str) -> Result<fs::File, StorageError> {
        let lock_path = self.shard_lock_path(hash)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| StorageError::blob_io(format!("open shard lock failed: {err}")))?;
        let deadline = std::time::Instant::now() + self.lifecycle_lock_timeout;
        let mut backoff = std::time::Duration::from_millis(1);
        loop {
            match file.try_lock_shared() {
                Ok(()) => return Ok(file),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(StorageError::blob_io(format!(
                            "acquire shared shard lock timed out after {} ms",
                            self.lifecycle_lock_timeout.as_millis()
                        )));
                    }
                    std::thread::sleep(backoff.min(std::time::Duration::from_millis(10)));
                    backoff = backoff.saturating_mul(2);
                }
                Err(std::fs::TryLockError::Error(err)) => {
                    return Err(StorageError::blob_io(format!(
                        "acquire shared shard lock failed: {err}"
                    )));
                }
            }
        }
    }

    /// Non-blocking attempt to acquire the cross-process exclusive reclamation lock
    /// (`L1(shard, EX)`) for `hash`'s 2-hex CAS shard. Returns `Ok(None)` when any reader or
    /// staging writer across any store or process holds a shared lease on this shard.
    pub fn try_lock_shard_exclusive(
        &self,
        hash: &str,
    ) -> Result<Option<BlobLifecycleLease>, StorageError> {
        if self.is_blob_read_leased(hash) {
            return Ok(None);
        }
        let lock_path = self.shard_lock_path(hash)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| StorageError::blob_io(format!("open shard lock failed: {err}")))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(BlobLifecycleLease::new(Box::new(
                ShardExclusiveGuard { _file: file },
            )))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(err)) => Err(StorageError::blob_io(format!(
                "acquire exclusive shard lock failed: {err}"
            ))),
        }
    }

    /// Returns `true` when `hash` carries a pending-commit marker younger than
    /// [`PENDING_BLOB_MARKER_GRACE`]. Stale markers (crashed writer) no longer protect the blob.
    pub fn is_blob_pending(&self, hash: &str) -> bool {
        self.is_blob_pending_with_grace(hash, PENDING_BLOB_MARKER_GRACE)
    }

    /// Returns `true` when `hash` carries a pending-commit marker younger than `grace` or whose
    /// modification timestamp is unreadable or in the future.
    pub fn is_blob_pending_with_grace(&self, hash: &str, grace: std::time::Duration) -> bool {
        let Ok(path) = self.pending_marker_path(hash) else {
            return false;
        };
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return true;
        }
        !matches!(
            cbx_config::fs_atomic::evaluate_entry_age(&meta, std::time::SystemTime::now(), grace),
            cbx_config::fs_atomic::EntryAgeStatus::Expired
        )
    }

    /// Acquires a shared cross-process lease on `<blobs_root>/.gc.lock` (`L0(SH)`). Concurrent
    /// reclaimers on disjoint shards do not block one another, while an exclusive holder of
    /// `.gc.lock` still gates reclamation with bounded timeout semantics.
    pub fn lock_blob_lifecycle_shared(&self) -> Result<BlobLifecycleLease, StorageError> {
        let lock_path = self.root_dir.join(".gc.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| {
                StorageError::blob_io(format!("open blob lifecycle lock failed: {err}"))
            })?;
        let deadline = std::time::Instant::now() + self.lifecycle_lock_timeout;
        let mut backoff = std::time::Duration::from_millis(1);
        loop {
            match file.try_lock_shared() {
                Ok(()) => {
                    return Ok(BlobLifecycleLease::new(Box::new(SharedLifecycleGuard {
                        _file: file,
                    })));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        tracing::warn!(
                            timeout_ms = self.lifecycle_lock_timeout.as_millis() as u64,
                            "shared blob lifecycle lock timed out; exclusive holder owns .gc.lock"
                        );
                        return Err(StorageError::blob_io(format!(
                            "acquire blob lifecycle lock timed out after {} ms: another writer or GC holds .gc.lock",
                            self.lifecycle_lock_timeout.as_millis()
                        )));
                    }
                    std::thread::sleep(backoff.min(std::time::Duration::from_millis(10)));
                    backoff = backoff.saturating_mul(2);
                }
                Err(std::fs::TryLockError::Error(err)) => {
                    return Err(StorageError::blob_io(format!(
                        "acquire blob lifecycle lock failed: {err}"
                    )));
                }
            }
        }
    }

    /// Acquires the cross-process advisory lock guarding CAS blob staging against garbage
    /// collection. The lock file lives inside the blob root and is never treated as a blob.
    ///
    /// The OS advisory lock is acquired by the outermost holder on the calling thread for this
    /// blob root; nested acquisitions on the same thread (for example a GC lease held while
    /// `apply_remote_sync_event` stages inline images) share the outer lease instead of
    /// deadlocking on the non-reentrant OS file lock. Other threads and processes always
    /// contend on the OS lock, which is released when the outermost lease on the thread drops.
    ///
    /// Acquisition is bounded by [`BLOB_LIFECYCLE_LOCK_TIMEOUT`]: a holder that never releases
    /// (crashed peer or wedged thread) surfaces a timeout `StorageError::BlobIo` instead of
    /// hanging the caller forever.
    pub fn lock_blob_lifecycle(&self) -> Result<BlobLifecycleLease, StorageError> {
        self.lock_blob_lifecycle_with_timeout(self.lifecycle_lock_timeout)
    }

    /// Acquires the CAS lifecycle lease with an explicit bounded wait. Nested same-thread
    /// acquisitions return immediately without touching the OS lock; other callers poll
    /// `try_lock` with a short backoff until `timeout` elapses.
    pub fn lock_blob_lifecycle_with_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> Result<BlobLifecycleLease, StorageError> {
        let key = self.root_dir.clone();
        let already_held = LIFECYCLE_LOCK_DEPTH.with(|depth| {
            let mut map = depth.borrow_mut();
            let entry = map.entry(key.clone()).or_insert(0);
            if *entry > 0 {
                *entry += 1;
                true
            } else {
                false
            }
        });
        if already_held {
            return Ok(BlobLifecycleLease::new(Box::new(NestedLifecycleGuard {
                key,
            })));
        }
        let lock_path = self.root_dir.join(".gc.lock");
        let file = match fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(err) => {
                return Err(StorageError::blob_io(format!(
                    "open blob lifecycle lock failed: {err}"
                )));
            }
        };
        let deadline = std::time::Instant::now() + timeout;
        let mut backoff = std::time::Duration::from_millis(1);
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        tracing::warn!(
                            timeout_ms = timeout.as_millis() as u64,
                            "blob lifecycle lock acquisition timed out; another writer or GC holds .gc.lock"
                        );
                        return Err(StorageError::blob_io(format!(
                            "acquire blob lifecycle lock timed out after {} ms: another writer or GC holds .gc.lock",
                            timeout.as_millis()
                        )));
                    }
                    std::thread::sleep(backoff.min(std::time::Duration::from_millis(10)));
                    backoff = backoff.saturating_mul(2);
                }
                Err(std::fs::TryLockError::Error(err)) => {
                    return Err(StorageError::blob_io(format!(
                        "acquire blob lifecycle lock failed: {err}"
                    )));
                }
            }
        }
        LIFECYCLE_LOCK_DEPTH.with(|depth| {
            depth.borrow_mut().insert(key.clone(), 1);
        });
        Ok(BlobLifecycleLease::new(Box::new(OuterLifecycleGuard {
            _file: file,
            key,
        })))
    }

    /// Reads and SHA-256-verifies a plaintext or `CXPZ` keyless-compressed blob by hash while
    /// holding a cross-store and cross-process shared read lease (`L1(shard, SH)`) so concurrent
    /// exclusive GC cannot unlink or partially invalidate it mid-read.
    pub fn get_bytes(&self, hash: &str) -> Result<Vec<u8>, StorageError> {
        let _read_lease = self.acquire_read_lease_checked(hash)?;
        let path = self.blob_path(hash)?;
        let raw = fs::read(&path)
            .map_err(|err| StorageError::blob_io(format!("read blob {hash} failed: {err}")))?;

        // Fast collision-free check: any raw uncompressed payload (even one starting with `CXPZ`)
        // matches its exact SHA-256 content address directly.
        if sha256_hex(&raw) == hash {
            return Ok(raw);
        }

        if let Some(compressed_body) = raw.strip_prefix(PLAIN_COMPRESSED_MAGIC) {
            let plaintext = decompress_lz77(compressed_body).map_err(|err| {
                StorageError::blob_io(format!("compressed blob decompression failed: {err}"))
            })?;
            if sha256_hex(&plaintext) == hash {
                return Ok(plaintext);
            }
        }

        Err(StorageError::blob_io(format!(
            "blob {hash} content digest mismatch"
        )))
    }

    /// Slims oversized PNG images (> 256 KB) into lossless WebP when doing so reduces size
    /// by at least 10%, keeping the original bytes otherwise.
    pub fn optimize_image_bytes(png_bytes: &[u8]) -> (Vec<u8>, &'static str) {
        if png_bytes.len() < IMAGE_SLIM_MIN_BYTES || !png_bytes.starts_with(b"\x89PNG\r\n\x1A\n") {
            return (png_bytes.to_vec(), "PNG");
        }
        let Some(decoded) = decode_image_bounded(png_bytes) else {
            return (png_bytes.to_vec(), "PNG");
        };
        let mut webp_buf = Cursor::new(Vec::new());
        if decoded.write_to(&mut webp_buf, ImageFormat::WebP).is_ok() {
            let webp_bytes = webp_buf.into_inner();
            if !webp_bytes.is_empty() && webp_bytes.len() * 10 < png_bytes.len() * 9 {
                return (webp_bytes, "WEBP");
            }
        }
        (png_bytes.to_vec(), "PNG")
    }

    /// Stores an image payload after optional lossless WebP slimming for large PNGs.
    /// Returns `(blob_hash, stored_plain_byte_size, format_tag)`.
    pub fn put_optimized_image(
        &self,
        png_bytes: &[u8],
    ) -> Result<(String, u64, &'static str), StorageError> {
        let (optimized, format_tag) = Self::optimize_image_bytes(png_bytes);
        let stored_len = optimized.len() as u64;
        let hash = self.put_bytes(&optimized)?;
        Ok((hash, stored_len, format_tag))
    }

    /// Stores the lossless optimized image payload and its `THUMB_MAX_EDGE` PNG thumbnail while
    /// decoding the source image at most once, avoiding dual full-frame RGBA spikes on 4K captures.
    pub fn put_optimized_image_with_thumbnail(
        &self,
        png_bytes: &[u8],
    ) -> Result<(String, u64, &'static str, Option<String>), StorageError> {
        let can_slim =
            png_bytes.len() >= IMAGE_SLIM_MIN_BYTES && png_bytes.starts_with(b"\x89PNG\r\n\x1A\n");
        // Decode through the shared bounded-limits helper (max edge 16384, max alloc 256 MiB) so a
        // hostile/oversized image cannot trigger unbounded allocation on the ingest path.
        let decoded = decode_image_bounded(png_bytes);

        let (blob_ref, stored_len, format_tag) = if can_slim && let Some(ref img) = decoded {
            let mut webp_buf = Cursor::new(Vec::new());
            if img.write_to(&mut webp_buf, ImageFormat::WebP).is_ok() {
                let webp_bytes = webp_buf.into_inner();
                if !webp_bytes.is_empty() && webp_bytes.len() * 10 < png_bytes.len() * 9 {
                    let len = webp_bytes.len() as u64;
                    let hash = self.put_bytes(&webp_bytes)?;
                    (hash, len, "WEBP")
                } else {
                    let hash = self.put_bytes(png_bytes)?;
                    (hash, png_bytes.len() as u64, "PNG")
                }
            } else {
                let hash = self.put_bytes(png_bytes)?;
                (hash, png_bytes.len() as u64, "PNG")
            }
        } else {
            let hash = self.put_bytes(png_bytes)?;
            (hash, png_bytes.len() as u64, "PNG")
        };

        let thumb_ref = decoded.and_then(|img| {
            let (tw, th) = compute_downscaled_dimensions(img.width(), img.height(), THUMB_MAX_EDGE);
            let thumb = if tw < img.width() || th < img.height() {
                img.resize_exact(tw, th, FilterType::Triangle)
            } else {
                img
            };
            let encoded = encode_thumbnail_png(thumb).ok()?;
            self.put_bytes(&encoded).ok()
        });

        Ok((blob_ref, stored_len, format_tag, thumb_ref))
    }

    /// Reads an image blob and guarantees PNG output bytes.
    /// Already-PNG blobs pass through with zero re-encoding; lossless WebP-slimmed blobs
    /// are decoded and losslessly re-encoded back to PNG so downstream PNG consumers
    /// (clipboard write-back, OCR, native `.png` drag export) receive valid PNG bytes.
    pub fn get_image_png_bytes(&self, hash: &str) -> Result<Vec<u8>, StorageError> {
        let raw = self.get_bytes(hash)?;
        if raw.starts_with(b"\x89PNG\r\n\x1A\n") {
            return Ok(raw);
        }
        let decoded = decode_image_bounded(&raw).ok_or_else(|| {
            StorageError::blob_io(format!(
                "decode slimmed image blob {hash} failed or exceeded limits"
            ))
        })?;
        let mut out = Cursor::new(Vec::new());
        decoded
            .write_to(&mut out, ImageFormat::Png)
            .map_err(|err| {
                StorageError::blob_io(format!("re-encode image blob to PNG failed: {err}"))
            })?;
        Ok(out.into_inner())
    }

    /// Generates and stores a fast PNG thumbnail (max edge 256px) for image payloads.
    pub fn put_image_thumbnail(&self, png_bytes: &[u8]) -> Result<String, StorageError> {
        let decoded = decode_image_bounded(png_bytes).ok_or_else(|| {
            StorageError::blob_io("decode image for thumb failed or exceeded limits".to_owned())
        })?;
        let (tw, th) =
            compute_downscaled_dimensions(decoded.width(), decoded.height(), THUMB_MAX_EDGE);
        let thumb = if tw < decoded.width() || th < decoded.height() {
            decoded.resize_exact(tw, th, FilterType::Triangle)
        } else {
            decoded
        };
        let encoded = encode_thumbnail_png(thumb)
            .map_err(|err| StorageError::blob_io(format!("encode fast png failed: {err}")))?;
        self.put_bytes(&encoded)
    }

    /// Deletes a blob file if present on disk and clears its pending marker.
    ///
    /// Lock contract: callers that race with staging writers must hold the blob lifecycle lease
    /// (see [`Self::lock_blob_lifecycle`]) across the reference check, this deletion and marker
    /// cleanup. The current production caller (`HistoryStore::gc_blobs_if_unreferenced`) holds
    /// that lease; direct callers without the lease are only safe for blobs no writer can stage.
    pub fn remove_if_exists(&self, hash: &str) -> Result<(), StorageError> {
        let path = self.blob_path(hash)?;
        if path.exists() {
            fs::remove_file(&path)
                .map_err(|err| StorageError::blob_io(format!("remove blob failed: {err}")))?;
        }
        self.mark_blobs_committed(&[hash.to_owned()]);
        Ok(())
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Returns the on-disk byte size of a specific CAS blob if present.
    pub fn blob_file_len(&self, hash: &str) -> u64 {
        self.blob_path(hash)
            .ok()
            .and_then(|p| fs::metadata(p).ok().map(|m| m.len()))
            .unwrap_or(0)
    }

    /// Returns `true` when the CAS blob exists on disk without reading its contents into memory.
    pub fn exists(&self, hash: &str) -> bool {
        self.blob_path(hash).map(|p| p.is_file()).unwrap_or(false)
    }

    /// Acquires a cross-store and cross-process shared read lease (`L1(shard, SH)`) protecting
    /// `hash` from concurrent post-delete GC or orphan recovery across all `BlobStore` handles
    /// and OS processes. Released automatically on drop or abnormal process exit.
    pub fn acquire_read_lease(&self, hash: &str) -> BlobLifecycleLease {
        match self.acquire_read_lease_checked(hash) {
            Ok(lease) => lease,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "cross-process read lease fallback to in-process guard"
                );
                let key = hash.to_ascii_lowercase();
                if let Ok(mut leases) = self.active_read_leases.lock() {
                    *leases.entry(key.clone()).or_insert(0) += 1;
                }
                BlobLifecycleLease::new(Box::new(BlobReadLeaseGuard {
                    leases: Arc::clone(&self.active_read_leases),
                    key,
                    _shard_lock: None,
                }))
            }
        }
    }

    /// Fallible variant of [`Self::acquire_read_lease`] that acquires the OS shared lock
    /// `blobs/.locks/<2-hex>.lock` with bounded timeout and surfaces errors explicitly.
    pub fn acquire_read_lease_checked(
        &self,
        hash: &str,
    ) -> Result<BlobLifecycleLease, StorageError> {
        let shard_lock = self.lock_shard_shared(hash)?;
        let key = hash.to_ascii_lowercase();
        if let Ok(mut leases) = self.active_read_leases.lock() {
            *leases.entry(key.clone()).or_insert(0) += 1;
        }
        Ok(BlobLifecycleLease::new(Box::new(BlobReadLeaseGuard {
            leases: Arc::clone(&self.active_read_leases),
            key,
            _shard_lock: Some(shard_lock),
        })))
    }

    /// Returns `true` when at least one active reader holds a read lease on `hash`.
    pub fn is_blob_read_leased(&self, hash: &str) -> bool {
        let key = hash.to_ascii_lowercase();
        self.active_read_leases
            .lock()
            .map(|leases| leases.get(&key).copied().unwrap_or(0) > 0)
            .unwrap_or(false)
    }

    fn blob_path(&self, hash: &str) -> Result<PathBuf, StorageError> {
        if hash.len() < 4 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StorageError::blob_io("malformed content hash".to_owned()));
        }
        Ok(self.root_dir.join(&hash[..2]).join(format!("{hash}.blob")))
    }
}

thread_local! {
    /// Per-thread, per-blob-root nesting depth for [`BlobStore::lock_blob_lifecycle`].
    static LIFECYCLE_LOCK_DEPTH: RefCell<HashMap<PathBuf, usize>> = RefCell::new(HashMap::new());
}

/// Releases the OS advisory lock and clears the thread-local depth entry for the root.
struct OuterLifecycleGuard {
    _file: fs::File,
    key: PathBuf,
}

impl Drop for OuterLifecycleGuard {
    fn drop(&mut self) {
        LIFECYCLE_LOCK_DEPTH.with(|depth| {
            depth.borrow_mut().remove(&self.key);
        });
        // `_file` closes after this body, releasing the OS advisory lock.
    }
}

/// Decrements the thread-local nesting depth for a nested acquisition; the OS lock stays with
/// the outermost lease held by this thread.
struct NestedLifecycleGuard {
    key: PathBuf,
}

impl Drop for NestedLifecycleGuard {
    fn drop(&mut self) {
        LIFECYCLE_LOCK_DEPTH.with(|depth| {
            let mut map = depth.borrow_mut();
            if let Some(entry) = map.get_mut(&self.key) {
                *entry = entry.saturating_sub(1);
                if *entry == 0 {
                    map.remove(&self.key);
                }
            }
        });
    }
}
/// Releases a shared cross-process `.gc.lock` file handle on drop.
struct SharedLifecycleGuard {
    _file: fs::File,
}

/// Releases an exclusive cross-process shard lock file handle on drop.
struct ShardExclusiveGuard {
    _file: fs::File,
}

/// Releases one in-process read lease count and its cross-process shared shard lock on drop.
struct BlobReadLeaseGuard {
    leases: Arc<Mutex<HashMap<String, usize>>>,
    key: String,
    _shard_lock: Option<fs::File>,
}

impl Drop for BlobReadLeaseGuard {
    fn drop(&mut self) {
        if let Ok(mut leases) = self.leases.lock()
            && let Some(count) = leases.get_mut(&self.key)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                leases.remove(&self.key);
            }
        }
    }
}

impl BlobStorePort for BlobStore {
    fn lock_blob_lifecycle(&self) -> Result<BlobLifecycleLease, StorageError> {
        Self::lock_blob_lifecycle(self)
    }

    fn lock_blob_lifecycle_shared(&self) -> Result<BlobLifecycleLease, StorageError> {
        Self::lock_blob_lifecycle_shared(self)
    }

    fn mark_blob_pending(&self, hash: &str) -> Result<(), StorageError> {
        let path = self.pending_marker_path(hash)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                StorageError::blob_io(format!("create pending blob dir failed: {err}"))
            })?;
        }
        let now = std::time::SystemTime::now();
        // Create and touch through the same handle so a reused marker's mtime is refreshed
        // deterministically; any failure is surfaced instead of silently leaving a stale marker.
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|err| {
                StorageError::blob_io(format!("open pending blob marker failed: {err}"))
            })?;
        file.set_modified(now).map_err(|err| {
            StorageError::blob_io(format!("refresh pending blob marker failed: {err}"))
        })?;
        Ok(())
    }

    fn mark_blobs_committed(&self, hashes: &[String]) {
        let mut failed = 0usize;
        for hash in hashes {
            let path = match self.pending_marker_path(hash) {
                Ok(path) => path,
                Err(_) => {
                    failed += 1;
                    continue;
                }
            };
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => failed += 1,
            }
        }
        if failed > 0 {
            tracing::warn!(
                failed,
                "pending blob marker cleanup failed; GC defers reclaim until marker expiry"
            );
        }
    }

    fn is_blob_pending(&self, hash: &str) -> bool {
        Self::is_blob_pending(self, hash)
    }

    fn is_blob_pending_with_grace(&self, hash: &str, grace: std::time::Duration) -> bool {
        Self::is_blob_pending_with_grace(self, hash, grace)
    }

    fn acquire_read_lease(&self, hash: &str) -> BlobLifecycleLease {
        Self::acquire_read_lease(self, hash)
    }

    fn acquire_read_lease_checked(&self, hash: &str) -> Result<BlobLifecycleLease, StorageError> {
        Self::acquire_read_lease_checked(self, hash)
    }

    fn try_lock_shard_exclusive(
        &self,
        hash: &str,
    ) -> Result<Option<BlobLifecycleLease>, StorageError> {
        Self::try_lock_shard_exclusive(self, hash)
    }

    fn is_blob_read_leased(&self, hash: &str) -> bool {
        Self::is_blob_read_leased(self, hash)
    }

    fn put_bytes(&self, plaintext: &[u8]) -> Result<String, StorageError> {
        Self::put_bytes(self, plaintext)
    }

    fn put_uncompressed_bytes(&self, plaintext: &[u8]) -> Result<String, StorageError> {
        Self::put_uncompressed_bytes(self, plaintext)
    }

    fn get_bytes(&self, hash: &str) -> Result<Vec<u8>, StorageError> {
        Self::get_bytes(self, hash)
    }

    fn put_optimized_image(
        &self,
        png_bytes: &[u8],
    ) -> Result<(String, u64, &'static str), StorageError> {
        Self::put_optimized_image(self, png_bytes)
    }

    fn put_optimized_image_with_thumbnail(
        &self,
        png_bytes: &[u8],
    ) -> Result<(String, u64, &'static str, Option<String>), StorageError> {
        Self::put_optimized_image_with_thumbnail(self, png_bytes)
    }

    fn get_image_png_bytes(&self, hash: &str) -> Result<Vec<u8>, StorageError> {
        Self::get_image_png_bytes(self, hash)
    }

    fn put_image_thumbnail(&self, png_bytes: &[u8]) -> Result<String, StorageError> {
        Self::put_image_thumbnail(self, png_bytes)
    }

    fn remove_if_exists(&self, hash: &str) -> Result<(), StorageError> {
        Self::remove_if_exists(self, hash)
    }

    fn blob_file_len(&self, hash: &str) -> u64 {
        Self::blob_file_len(self, hash)
    }

    fn exists(&self, hash: &str) -> bool {
        Self::exists(self, hash)
    }
}

#[cfg(test)]
mod tests {
    use cbx_domain::image_budget::MAX_DECODE_IMAGE_EDGE;
    use std::sync::{Arc, Barrier};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> std::io::Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "cbx_blob_test_{name}_{}_{}",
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

    #[test]
    fn plaintext_blob_roundtrip_compression_magic_collision_safety_and_tamper_detection()
    -> TestResult {
        let dir = TempDirGuard::new("blob_plain")?;
        let store = BlobStore::new(dir.path().to_path_buf())?;

        // 1. Short raw payload stays readable directly on disk as `.blob`.
        let plain = b"open-plaintext-clipboard-payload-12345";
        let hash = store.put_bytes(plain)?;
        assert_eq!(store.get_bytes(&hash)?, plain);
        let blob_path = dir.path().join(&hash[..2]).join(format!("{hash}.blob"));
        assert_eq!(fs::read(&blob_path)?, plain);

        // 2. Payload beginning literally with `CXPZ` never collides with compressed magic.
        let literal_magic_payload = b"CXPZ-user-copied-literal-prefix-bytes";
        let magic_hash = store.put_uncompressed_bytes(literal_magic_payload)?;
        assert_eq!(store.get_bytes(&magic_hash)?, literal_magic_payload);

        // 3. Large repetitive payload compresses losslessly under `CXPZ`.
        let large_text = "repetitive-markdown-line-for-keyless-lz77\n".repeat(64);
        let large_hash = store.put_bytes(large_text.as_bytes())?;
        let large_path = dir
            .path()
            .join(&large_hash[..2])
            .join(format!("{large_hash}.blob"));
        let on_disk = fs::read(&large_path)?;
        assert!(on_disk.starts_with(PLAIN_COMPRESSED_MAGIC));
        assert!(on_disk.len() < large_text.len());
        assert_eq!(store.get_bytes(&large_hash)?, large_text.as_bytes());

        // 4. Corrupting on-disk bytes fails SHA-256 verification.
        let mut corrupted = fs::read(&blob_path)?;
        corrupted[0] ^= 0xFF;
        fs::write(&blob_path, corrupted)?;
        assert!(store.get_bytes(&hash).is_err());

        Ok(())
    }

    #[test]
    fn concurrent_put_same_payload_is_idempotent_without_sharing_violation() -> TestResult {
        let dir = TempDirGuard::new("concurrent_put")?;
        let store = Arc::new(BlobStore::new(dir.path().to_path_buf())?);

        const THREADS: usize = 16;
        for round in 0..12usize {
            let payload: Arc<Vec<u8>> = Arc::new(if round % 2 == 0 {
                format!("short-concurrent-payload-round-{round}").into_bytes()
            } else {
                format!("compressible-concurrent-payload-round-{round}-")
                    .repeat(64)
                    .into_bytes()
            });
            let expected_hash = sha256_hex(&payload);
            let barrier = Arc::new(Barrier::new(THREADS));
            let mut handles = Vec::with_capacity(THREADS);

            for _ in 0..THREADS {
                let s = Arc::clone(&store);
                let p = Arc::clone(&payload);
                let b = Arc::clone(&barrier);
                handles.push(std::thread::spawn(
                    move || -> Result<String, StorageError> {
                        b.wait();
                        s.put_bytes(&p)
                    },
                ));
            }

            for handle in handles {
                let actual_hash = handle
                    .join()
                    .map_err(|_| std::io::Error::other("worker thread panicked"))??;
                assert_eq!(actual_hash, expected_hash);
            }

            let loaded = store.get_bytes(&expected_hash)?;
            assert_eq!(loaded, *payload);

            let shard_dir = dir.path().join(&expected_hash[..2]);
            for entry in fs::read_dir(&shard_dir)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                assert!(
                    !name.ends_with(".tmp"),
                    "unexpected leftover temp file in blob shard: {name}"
                );
            }
        }

        Ok(())
    }

    #[test]
    fn blob_port_image_slimming_and_thumbnail() -> TestResult {
        let dir = TempDirGuard::new("image_and_port")?;
        let port: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().to_path_buf())?);

        // Oversized PNG (> 256 KB) slims via lossless WebP when savings >= 10% and re-encodes to PNG.
        let mut img = image::RgbaImage::new(512, 512);
        for y in 0..512u32 {
            for x in 0..512u32 {
                let r = ((x.wrapping_mul(7) ^ y.wrapping_mul(13)) & 0xFF) as u8;
                let g = ((x + y * 3) & 0xFF) as u8;
                let b = ((x ^ (y >> 1)) & 0xFF) as u8;
                img.put_pixel(x, y, image::Rgba([r, g, b, 255]));
            }
        }
        let mut png_cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img).write_to(&mut png_cursor, ImageFormat::Png)?;
        let png_bytes = png_cursor.into_inner();
        assert!(png_bytes.len() > IMAGE_SLIM_MIN_BYTES);

        let (img_hash, stored_len, fmt_tag) = port.put_optimized_image(&png_bytes)?;
        assert!(matches!(fmt_tag, "WEBP" | "PNG"));
        assert!(port.blob_file_len(&img_hash) > 0);
        assert_eq!(port.get_bytes(&img_hash)?.len() as u64, stored_len);

        let guaranteed_png = port.get_image_png_bytes(&img_hash)?;
        assert!(guaranteed_png.starts_with(b"\x89PNG\r\n\x1A\n"));
        let decoded = image::load_from_memory(&guaranteed_png)?;
        assert_eq!((decoded.width(), decoded.height()), (512, 512));

        let thumb_hash = port.put_image_thumbnail(&png_bytes)?;
        let thumb_png = port.get_image_png_bytes(&thumb_hash)?;
        let thumb_img = image::load_from_memory(&thumb_png)?;
        assert!(thumb_img.width() <= THUMB_MAX_EDGE && thumb_img.height() <= THUMB_MAX_EDGE);

        port.remove_if_exists(&img_hash)?;
        assert_eq!(port.blob_file_len(&img_hash), 0);

        Ok(())
    }

    #[test]
    fn single_decode_ingest_preserves_full_payload_and_bounds_thumbnail() -> TestResult {
        let dir = TempDirGuard::new("downscale_gpu_budget")?;
        let store = BlobStore::new(dir.path().to_path_buf())?;

        // Build a 1600x900 PNG and verify single-decode ingest.
        let large_img =
            image::DynamicImage::ImageRgba8(image::RgbaImage::from_fn(1600, 900, |x, y| {
                image::Rgba([(x % 256) as u8, (y % 256) as u8, ((x ^ y) % 256) as u8, 255])
            }));
        let large_png = encode_thumbnail_png(large_img)?;

        // Single-decode ingest stores lossless full payload plus bounded thumbnail.
        let (blob_hash, stored_size, _tag, thumb_hash) =
            store.put_optimized_image_with_thumbnail(&large_png)?;
        assert!(stored_size > 0);
        let restored = store.get_image_png_bytes(&blob_hash)?;
        let restored_decoded = image::load_from_memory(&restored)?;
        assert_eq!(
            (restored_decoded.width(), restored_decoded.height()),
            (1600, 900)
        );

        let thumb_ref = thumb_hash.ok_or("expected generated thumbnail ref")?;
        let thumb_bytes = store.get_bytes(&thumb_ref)?;
        let thumb_decoded = image::load_from_memory(&thumb_bytes)?;
        assert!(
            thumb_decoded.width() <= THUMB_MAX_EDGE && thumb_decoded.height() <= THUMB_MAX_EDGE
        );
        Ok(())
    }

    #[test]
    fn counterexample_oversized_image_is_never_decoded_by_optimize_or_thumbnail_paths() -> TestResult
    {
        // Valid PNG whose width exceeds MAX_DECODE_IMAGE_EDGE (16384). Default image limits would
        // still accept it, so only the bounded ingest helpers refuse to decode it.
        let oversized_w = MAX_DECODE_IMAGE_EDGE + 1;
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            oversized_w,
            4,
            image::Rgba([0x10, 0x20, 0x30, 0xFF]),
        ));
        let png = encode_thumbnail_png(img)?;
        assert!(decode_image_bounded(&png).is_none());

        let dir = TempDirGuard::new("blob_oversized")?;
        let store = BlobStore::new(dir.path().to_path_buf())?;
        let (blob_hash, stored_len, tag, thumb_ref) =
            store.put_optimized_image_with_thumbnail(&png)?;
        assert_eq!(tag, "PNG");
        assert_eq!(stored_len as usize, png.len());
        assert!(
            thumb_ref.is_none(),
            "oversized image must not be decoded for a thumbnail"
        );
        assert_eq!(store.get_bytes(&blob_hash)?, png);

        let (optimized, optimized_tag) = BlobStore::optimize_image_bytes(&png);
        assert_eq!(optimized_tag, "PNG");
        assert_eq!(optimized, png);
        Ok(())
    }
}
