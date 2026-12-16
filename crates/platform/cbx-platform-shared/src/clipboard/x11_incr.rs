//! Pure ICCCM `INCR` X11 selection transfer state machines shared by the X11 clipboard backend
//! and cross-platform property tests.
//!
//! Covers:
//! - Bounded write-side chunk slicing (`X11IncrWriteTransfer`) below the baseline X11 request size;
//! - Reference-counted external requestor `PropertyChangeMask` subscription tracking
//!   (`X11IncrWriteTable`) guaranteeing exact unsubscribe on completion, timeout, capacity
//!   eviction, and ownership clear/reclaim;
//! - Read-side dual-budget timeout tracking (`X11IncrReadClock`) combining per-chunk activity
//!   refreshes with a hard overall transfer ceiling;
//! - Multi-target selection-owner tear detection (`is_x11_selection_owner_torn`).

use std::collections::BTreeMap;
use std::time::Duration;

/// Default single-property chunk ceiling (`200 KiB`) for X11 `CLIPBOARD` selection writes,
/// staying strictly below the 256 KiB baseline X11 maximum request size so large PNG/rich-text
/// payloads switch to ICCCM `INCR` incremental transfer instead of failing with `BadLength`.
pub const X11_INCR_WRITE_CHUNK_BYTES: usize = 200 * 1024;

/// Maximum idle wait between consecutive `INCR` read chunks before aborting a stalled sender.
pub const X11_INCR_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_millis(600);

/// Overall hard wall-clock ceiling for an entire `INCR` read transfer regardless of chunk pacing.
pub const X11_INCR_READ_TOTAL_TIMEOUT: Duration = Duration::from_secs(5);

/// Pure ICCCM `INCR` write-side state machine slicing large X11 selection payloads into bounded
/// property chunks terminated by an empty (`&[]`) sentinel chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct X11IncrWriteTransfer {
    payload: Vec<u8>,
    offset: usize,
    chunk_size: usize,
    finished: bool,
}

impl X11IncrWriteTransfer {
    /// Returns `true` when `payload_len` exceeds `chunk_size` and must be transferred via `INCR`.
    pub const fn needs_incr(payload_len: usize, chunk_size: usize) -> bool {
        chunk_size > 0 && payload_len > chunk_size
    }

    /// Creates a new incremental transfer state over `payload` with the given positive `chunk_size`.
    pub fn new(payload: Vec<u8>, chunk_size: usize) -> Self {
        Self {
            payload,
            offset: 0,
            chunk_size: chunk_size.max(1),
            finished: false,
        }
    }

    /// Advertised lower-bound byte length carried by the initial `INCR` property value.
    pub fn total_bytes(&self) -> usize {
        self.payload.len()
    }

    /// Returns the next property chunk slice to send on `PropertyDelete`, ending with one final
    /// empty slice (`Some(&[])`) before returning `None`.
    pub fn next_chunk(&mut self) -> Option<&[u8]> {
        if self.finished {
            return None;
        }
        if self.offset >= self.payload.len() {
            self.finished = true;
            return Some(&[]);
        }
        let end = self
            .offset
            .saturating_add(self.chunk_size)
            .min(self.payload.len());
        let slice = &self.payload[self.offset..end];
        self.offset = end;
        Some(slice)
    }

    /// Returns `true` after the terminating empty chunk has been emitted.
    pub const fn is_finished(&self) -> bool {
        self.finished
    }
}

/// Side effects produced when registering a new `INCR` write transfer in [`X11IncrWriteTable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct X11IncrStartEffects<W> {
    /// External requestor window that transitioned from `0 -> 1` active transfers and needs
    /// `XSelectInput(..., PropertyChangeMask)` before advertising the initial `INCR` property.
    pub subscribe_window: Option<W>,
    /// Evicted external requestor windows that dropped to `0` active transfers and must be
    /// unsubscribed via `XSelectInput(..., 0)`.
    pub unsubscribe_windows: Vec<W>,
}

#[derive(Debug, Clone)]
struct ActiveIncrEntry<P, T> {
    prop_type: P,
    transfer: X11IncrWriteTransfer,
    last_activity: T,
}

/// Pure reference-counted state table for active X11 `INCR` write transfers and external
/// requestor `PropertyChangeMask` subscriptions.
///
/// Guarantees that:
/// 1. `self_window` is never subscribed/unsubscribed through this table;
/// 2. Every external requestor window is subscribed exactly once on its first concurrent transfer
///    and unsubscribed exactly once when its last active transfer ends (completion, timeout
///    eviction, capacity eviction, or selection claim/clear/loss);
/// 3. Active transfers never exceed `max_active`.
#[derive(Debug, Clone)]
pub struct X11IncrWriteTable<W, P, T> {
    self_window: W,
    max_active: usize,
    entries: BTreeMap<(W, P), ActiveIncrEntry<P, T>>,
    subscribed_counts: BTreeMap<W, usize>,
}

impl<W: Copy + Ord, P: Copy + Ord, T: Copy + Ord> X11IncrWriteTable<W, P, T> {
    /// Creates an empty transfer table anchored to the owner's own window `self_window` and
    /// bounded to at least 1 concurrent transfer.
    pub fn new(self_window: W, max_active: usize) -> Self {
        Self {
            self_window,
            max_active: max_active.max(1),
            entries: BTreeMap::new(),
            subscribed_counts: BTreeMap::new(),
        }
    }

    /// Returns `true` when there are no active `INCR` transfers.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of active `(requestor, property)` transfers.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Number of distinct external requestor windows currently subscribed to `PropertyChangeMask`.
    pub fn subscribed_window_count(&self) -> usize {
        self.subscribed_counts.len()
    }

    /// Returns `true` when `window` currently has at least one active external subscription.
    pub fn is_window_subscribed(&self, window: W) -> bool {
        self.subscribed_counts.contains_key(&window)
    }

    /// Registers or replaces an `INCR` transfer for `(requestor, property)` and returns exact
    /// subscribe/unsubscribe side effects for the X11 server.
    pub fn begin_transfer(
        &mut self,
        requestor: W,
        property: P,
        prop_type: P,
        transfer: X11IncrWriteTransfer,
        now: T,
    ) -> X11IncrStartEffects<W> {
        let key = (requestor, property);
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.prop_type = prop_type;
            existing.transfer = transfer;
            existing.last_activity = now;
            return X11IncrStartEffects {
                subscribe_window: None,
                unsubscribe_windows: Vec::new(),
            };
        }

        let mut evicted_unsub: Option<W> = None;
        if self.entries.len() >= self.max_active
            && let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_activity)
                .map(|(&k, _)| k)
        {
            evicted_unsub = self.remove_entry(oldest_key);
        }

        self.entries.insert(
            key,
            ActiveIncrEntry {
                prop_type,
                transfer,
                last_activity: now,
            },
        );

        let mut subscribe_window = None;
        if requestor != self.self_window {
            if evicted_unsub == Some(requestor) {
                // Reusing the exact window whose final transfer was just evicted keeps its
                // existing `PropertyChangeMask` subscription intact without redundant churn.
                self.subscribed_counts.insert(requestor, 1);
                evicted_unsub = None;
            } else {
                let count = self.subscribed_counts.entry(requestor).or_insert(0);
                if *count == 0 {
                    subscribe_window = Some(requestor);
                }
                *count = count.saturating_add(1);
            }
        }

        let mut unsubscribe_windows = Vec::new();
        if let Some(win) = evicted_unsub {
            unsubscribe_windows.push(win);
        }

        X11IncrStartEffects {
            subscribe_window,
            unsubscribe_windows,
        }
    }

    /// Advances `(requestor, property)` upon receiving `PropertyNotify(PropertyDelete)`, invokes
    /// `send_chunk(prop_type, chunk_bytes)` with the next chunk slice, and returns `Some(requestor)`
    /// if the transfer finished and `requestor` has no remaining active transfers.
    pub fn on_property_delete<F>(
        &mut self,
        requestor: W,
        property: P,
        now: T,
        mut send_chunk: F,
    ) -> Option<W>
    where
        F: FnMut(P, &[u8]),
    {
        let key = (requestor, property);
        let remove_done = {
            let entry = self.entries.get_mut(&key)?;
            if let Some(chunk) = entry.transfer.next_chunk() {
                send_chunk(entry.prop_type, chunk);
                entry.last_activity = now;
                entry.transfer.is_finished()
            } else {
                true
            }
        };
        if remove_done {
            self.remove_entry(key)
        } else {
            None
        }
    }

    /// Cancels an active `INCR` transfer for `(requestor, property)` (for example when a newer
    /// non-`INCR` or rejected `SelectionRequest` reuses the same property slot) and returns
    /// `Some(requestor)` when that external window drops to zero active transfers.
    pub fn cancel_transfer(&mut self, requestor: W, property: P) -> Option<W> {
        self.remove_entry((requestor, property))
    }

    /// Evicts every transfer for which `is_expired(last_activity)` returns `true`, returning all
    /// external requestor windows whose active count reached zero.
    pub fn evict_expired(&mut self, mut is_expired: impl FnMut(T) -> bool) -> Vec<W> {
        let expired_keys: Vec<(W, P)> = self
            .entries
            .iter()
            .filter_map(|(&key, entry)| is_expired(entry.last_activity).then_some(key))
            .collect();
        let mut unsub = Vec::new();
        for key in expired_keys {
            if let Some(win) = self.remove_entry(key) {
                unsub.push(win);
            }
        }
        unsub
    }

    /// Drops all active transfers (e.g. on `Claim`, `Clear`, or `SelectionClear`) and returns
    /// every subscribed external requestor window for immediate `XSelectInput(..., 0)` cleanup.
    pub fn clear_all(&mut self) -> Vec<W> {
        self.entries.clear();
        let windows: Vec<W> = self.subscribed_counts.keys().copied().collect();
        self.subscribed_counts.clear();
        windows
    }

    fn remove_entry(&mut self, key: (W, P)) -> Option<W> {
        self.entries.remove(&key)?;
        let requestor = key.0;
        if requestor == self.self_window {
            return None;
        }
        if let Some(count) = self.subscribed_counts.get_mut(&requestor) {
            if *count <= 1 {
                self.subscribed_counts.remove(&requestor);
                return Some(requestor);
            }
            *count -= 1;
        }
        None
    }
}

/// Dual-budget timeout clock for read-side ICCCM `INCR` transfers:
/// - Every received chunk refreshes the per-chunk idle window (`chunk_idle_timeout`);
/// - The overall transfer can never exceed `total_timeout` regardless of chunk cadence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct X11IncrReadClock {
    chunk_idle_timeout: Duration,
    total_timeout: Duration,
    last_chunk_elapsed: Duration,
}

impl X11IncrReadClock {
    /// Creates an `INCR` read clock with explicit per-chunk idle timeout and total transfer cap.
    pub const fn new(chunk_idle_timeout: Duration, total_timeout: Duration) -> Self {
        Self {
            chunk_idle_timeout,
            total_timeout,
            last_chunk_elapsed: Duration::ZERO,
        }
    }

    /// Creates an `INCR` read clock with production defaults (600ms inter-chunk idle, 5s total).
    pub const fn default_transfer() -> Self {
        Self::new(X11_INCR_CHUNK_IDLE_TIMEOUT, X11_INCR_READ_TOTAL_TIMEOUT)
    }

    /// Records receipt of a valid non-empty chunk at `elapsed` since entering `INCR`, refreshing
    /// the inter-chunk idle deadline monotonically.
    pub fn record_chunk_received(&mut self, elapsed: Duration) {
        if elapsed > self.last_chunk_elapsed {
            self.last_chunk_elapsed = elapsed;
        }
    }

    /// Computes remaining wait duration at `elapsed`, or `None` once either the inter-chunk idle
    /// budget or the overall transfer ceiling has expired.
    pub fn remaining_wait(&self, elapsed: Duration) -> Option<Duration> {
        let total_rem = self.total_timeout.checked_sub(elapsed)?;
        let chunk_deadline = self
            .last_chunk_elapsed
            .saturating_add(self.chunk_idle_timeout);
        let chunk_rem = chunk_deadline.checked_sub(elapsed)?;
        let rem = total_rem.min(chunk_rem);
        (!rem.is_zero()).then_some(rem)
    }
}

/// Outcome of feeding one X11 `INCR` property chunk into [`X11IncrReadAccumulator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum X11IncrReadStep {
    /// Chunk accepted within budget; keep reading until the terminating empty chunk arrives.
    Continue,
    /// Terminating zero-byte sentinel chunk received with the complete payload intact.
    Completed,
    /// Payload exceeded `max_bytes` while truncation is permitted (`reject_oversized == false`).
    Truncated,
    /// Payload exceeded `max_bytes` while `reject_oversized == true`; caller must abort fail-closed
    /// rather than ingesting truncated binary/image/markup data.
    OversizedRejected,
}

/// Pure read-side ICCCM `INCR` chunk accumulator enforcing byte ceilings, exact boundary handling
/// (waiting for the empty sentinel when reaching `max_bytes` cleanly without overflow), accurate
/// item accounting, and fail-closed rejection for non-truncatable payloads (images/HTML/RTF/raw).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct X11IncrReadAccumulator {
    max_bytes: usize,
    reject_oversized: bool,
    elem_type: u64,
    elem_format: i32,
    total_items: usize,
    bytes: Vec<u8>,
    rejected: bool,
}

impl X11IncrReadAccumulator {
    /// Creates an empty accumulator bounded to `max_bytes`.
    pub const fn new(max_bytes: usize, reject_oversized: bool) -> Self {
        Self {
            max_bytes,
            reject_oversized,
            elem_type: 0,
            elem_format: 8,
            total_items: 0,
            bytes: Vec::new(),
            rejected: false,
        }
    }

    /// Feeds one `PropertyNewValue` chunk (`bytes_after > 0` signals Xlib left unread trailing
    /// bytes on the server property because the single chunk already exceeded `max_bytes`).
    pub fn push_chunk(
        &mut self,
        elem_type: u64,
        elem_format: i32,
        unit_size: usize,
        chunk: &[u8],
        bytes_after: u64,
    ) -> X11IncrReadStep {
        if self.rejected {
            return X11IncrReadStep::OversizedRejected;
        }
        if chunk.is_empty() && bytes_after == 0 {
            return X11IncrReadStep::Completed;
        }
        let remaining_cap = self.max_bytes.saturating_sub(self.bytes.len());
        let exceeded = self.max_bytes == 0 || bytes_after > 0 || chunk.len() > remaining_cap;
        if exceeded && self.reject_oversized {
            self.bytes.clear();
            self.total_items = 0;
            self.rejected = true;
            return X11IncrReadStep::OversizedRejected;
        }
        self.elem_type = elem_type;
        self.elem_format = elem_format;
        let take = chunk.len().min(remaining_cap);
        if take > 0 {
            self.bytes.extend_from_slice(&chunk[..take]);
            let unit = unit_size.max(1);
            self.total_items = self.total_items.saturating_add(take / unit);
        }
        if exceeded {
            X11IncrReadStep::Truncated
        } else {
            X11IncrReadStep::Continue
        }
    }

    /// Finalizes the accumulated buffer, returning `None` if rejected or empty.
    pub fn finish(self) -> Option<(u64, i32, usize, Vec<u8>)> {
        if self.rejected || self.bytes.is_empty() {
            return None;
        }
        Some((
            self.elem_type,
            self.elem_format,
            self.total_items,
            self.bytes,
        ))
    }
}

/// Returns `true` when the X11 `CLIPBOARD` selection owner window changed between the start and
/// end of a multi-target read transaction, indicating a torn cross-application read.
pub const fn is_x11_selection_owner_torn(owner_before: u64, owner_after: u64) -> bool {
    owner_before != 0 && owner_before != owner_after
}

/// Truncates `bytes` back to the nearest valid UTF-8 code-point boundary when an oversized
/// byte-limited clipboard capture may have sliced through a multi-byte UTF-8 sequence.
///
/// Leaves valid UTF-8 buffers unchanged and only trims at most 3 trailing continuation/incomplete
/// leading bytes that would otherwise decode into trailing `U+FFFD` replacement characters.
pub fn trim_utf8_bytes_to_char_boundary(bytes: &mut Vec<u8>) {
    if bytes.is_empty() || std::str::from_utf8(bytes).is_ok() {
        return;
    }
    let trim_limit = bytes.len().min(3);
    for back in 1..=trim_limit {
        let candidate_len = bytes.len() - back;
        match std::str::from_utf8(&bytes[..candidate_len]) {
            Ok(_) => {
                bytes.truncate(candidate_len);
                return;
            }
            Err(err) if err.error_len().is_none() => continue,
            Err(_) => {
                // Interior invalid UTF-8 bytes exist; check only whether the tail cut a code point.
                let tail = &bytes[candidate_len..];
                if let Some(&first) = tail.first()
                    && (first & 0xC0) != 0x80
                    && std::str::from_utf8(tail).is_err()
                {
                    bytes.truncate(candidate_len);
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod utf8_boundary_tests {
    use super::*;

    #[test]
    fn counterexample_cjk_and_emoji_byte_slice_truncation_trims_to_clean_utf8_boundary() {
        let text = "中文测试🎉末尾";
        let raw = text.as_bytes();
        // Cut inside 3-byte CJK character and inside 4-byte emoji.
        for cut in 1..raw.len() {
            let mut sliced = raw[..cut].to_vec();
            trim_utf8_bytes_to_char_boundary(&mut sliced);
            let decoded = std::str::from_utf8(&sliced);
            assert!(
                decoded.is_ok(),
                "trimmed slice at cut={cut} must be valid UTF-8"
            );
            if let Ok(s) = decoded {
                assert!(!s.contains('\u{FFFD}'));
                assert!(text.starts_with(s));
            }
        }
    }

    #[test]
    fn property_trim_utf8_never_loses_more_than_three_bytes_and_preserves_valid_strings() {
        for sample in ["", "ascii-only", "café", "剪贴板X", "🚀✨🔥Rust"] {
            let full = sample.as_bytes();
            let mut unchanged = full.to_vec();
            trim_utf8_bytes_to_char_boundary(&mut unchanged);
            assert_eq!(unchanged, full);

            for cut in 0..=full.len() {
                let mut buf = full[..cut].to_vec();
                trim_utf8_bytes_to_char_boundary(&mut buf);
                assert!(cut.saturating_sub(buf.len()) <= 3);
                assert!(std::str::from_utf8(&buf).is_ok());
            }
        }
    }
}
