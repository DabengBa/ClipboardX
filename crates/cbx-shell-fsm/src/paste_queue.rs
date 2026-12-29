//! Pure-functional sequential paste queue state machine supporting both multi-select batch
//! enqueueing and continuous copy-capture enqueue mode with progress reporting for the
//! standby floating capsule and history chrome.

use cbx_domain::ClipItemId;

/// Snapshot of the current sequential paste queue state for lock-free UI rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PasteQueueSnapshot {
    /// Changes when pending slots are removed or replaced, even with the same first clip.
    pub head_generation: u64,
    /// Whether continuous copy-capture enqueue mode is currently armed.
    pub capture_recording: bool,
    /// Next slot, equal to `total` while recording waits for another capture.
    pub cursor: usize,
    /// Total number of items currently loaded in the queue.
    pub total: usize,
}

impl PasteQueueSnapshot {
    /// Returns `true` when the queue holds pending items or is actively recording new copies.
    pub const fn is_active(self) -> bool {
        self.capture_recording || (self.total > 0 && self.cursor < self.total)
    }

    /// Returns `true` when at least one unpasted item is ready to advance.
    pub const fn has_pending_items(self) -> bool {
        self.total > 0 && self.cursor < self.total
    }

    /// Returns 1-based `(next_slot, total)` for display badges such as `2/5` (or `(0, 0)` when empty).
    pub const fn badge_fraction(self) -> (usize, usize) {
        if self.total == 0 {
            (0, 0)
        } else {
            let next_one_based = if self.cursor < self.total {
                self.cursor + 1
            } else {
                self.total
            };
            (next_one_based, self.total)
        }
    }
}

/// Outcome returned when advancing the sequential paste queue by one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueAdvanceOutcome {
    /// Queue is empty; nothing to paste.
    Empty,
    /// Pasted an intermediate item; more items remain in the queue.
    Advanced {
        item_id: ClipItemId,
        snapshot_after: PasteQueueSnapshot,
    },
    /// Pasted the final item in the queue and automatically reset queue items
    /// (unless continuous recording mode is still armed).
    Completed {
        item_id: ClipItemId,
        completed_total: usize,
    },
}

/// Deterministic FIFO sequential paste queue state machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SequentialPasteQueue {
    items: Vec<ClipItemId>,
    head_generation: u64,
    cursor: usize,
    capture_recording: bool,
}

impl SequentialPasteQueue {
    pub const MAX_QUEUE_ITEMS: usize = 256;

    pub const fn new() -> Self {
        Self {
            items: Vec::new(),
            head_generation: 0,
            cursor: 0,
            capture_recording: false,
        }
    }

    /// Replaces the queue with an ordered batch of selected clip IDs and resets `cursor = 0`.
    pub fn load_batch(&mut self, ordered_ids: impl IntoIterator<Item = ClipItemId>) -> usize {
        self.head_generation = self.head_generation.wrapping_add(1);
        self.items.clear();
        self.items
            .extend(ordered_ids.into_iter().take(Self::MAX_QUEUE_ITEMS));
        self.cursor = 0;
        self.items.len()
    }

    /// Toggles continuous copy-capture enqueue mode, returning the new recording flag.
    pub fn set_capture_recording(&mut self, enabled: bool) -> bool {
        self.capture_recording = enabled;
        if !enabled && self.cursor == self.items.len() {
            self.clear();
        }
        self.capture_recording
    }

    /// Appends a newly captured clipboard item when `capture_recording` is active, suppressing
    /// immediate back-to-back duplicate IDs caused by multi-phase OS clipboard updates.
    pub fn on_captured_clip(&mut self, id: ClipItemId) -> bool {
        if !self.capture_recording || self.items.last().copied() == Some(id) {
            return false;
        }
        // Keep badge progress until the bounded buffer needs the consumed slots.
        if self.items.len() == Self::MAX_QUEUE_ITEMS {
            if self.cursor == 0 {
                return false;
            }
            self.items.drain(..self.cursor);
            self.cursor = 0;
        }
        self.items.push(id);
        true
    }

    /// Removes a deleted item ID from the queue while keeping `cursor` aligned.
    pub fn remove_deleted_item(&mut self, deleted_id: ClipItemId) -> bool {
        self.retain_items(|id| id != deleted_id)
    }

    /// Stable filtering keeps consumed and pending slots on their respective sides of the cursor.
    pub fn retain_items(&mut self, keep: impl Fn(ClipItemId) -> bool) -> bool {
        let old_pending = self.items.len() - self.cursor;
        let old_len = self.items.len();
        let mut index = 0;
        let old_cursor = self.cursor;
        self.items.retain(|&id| {
            let retain = keep(id);
            if index < old_cursor && !retain {
                self.cursor -= 1;
            }
            index += 1;
            retain
        });
        if self.cursor == self.items.len() && !self.capture_recording {
            self.clear();
        }
        if self.items.len() - self.cursor != old_pending {
            self.head_generation = self.head_generation.wrapping_add(1);
        }
        old_len != self.items.len()
    }

    /// Identifies a slot across I/O even when a replacement batch starts with the same clip.
    /// Appending captures or compacting consumed entries leaves the current slot intact.
    pub fn head(&self) -> Option<(ClipItemId, u64)> {
        self.peek().map(|id| (id, self.head_generation))
    }

    /// Inspects the next slot without consuming it before a fallible clipboard write.
    pub fn peek(&self) -> Option<ClipItemId> {
        self.items.get(self.cursor).copied()
    }

    /// Pops the current item at `cursor` and advances to the next slot.
    pub fn advance(&mut self) -> QueueAdvanceOutcome {
        self.head_generation = self.head_generation.wrapping_add(1);
        if self.cursor >= self.items.len() {
            if !self.capture_recording {
                self.clear();
            }
            return QueueAdvanceOutcome::Empty;
        }
        let item_id = self.items[self.cursor];
        self.cursor += 1;
        let total = self.items.len();

        if self.cursor >= total && !self.capture_recording {
            self.clear();
            QueueAdvanceOutcome::Completed {
                item_id,
                completed_total: total,
            }
        } else {
            QueueAdvanceOutcome::Advanced {
                item_id,
                snapshot_after: self.snapshot(),
            }
        }
    }

    /// Clears all queued items, resets `cursor`, and disarms continuous recording.
    pub fn clear(&mut self) {
        self.head_generation = self.head_generation.wrapping_add(1);
        self.items.clear();
        self.cursor = 0;
        self.capture_recording = false;
    }

    /// Returns a lightweight [`PasteQueueSnapshot`] for UI badges and capsule rendering.
    pub fn snapshot(&self) -> PasteQueueSnapshot {
        PasteQueueSnapshot {
            head_generation: if self.peek().is_some() {
                self.head_generation
            } else {
                0
            },
            capture_recording: self.capture_recording,
            cursor: self.cursor,
            total: self.items.len(),
        }
    }

    pub fn items(&self) -> &[ClipItemId] {
        &self.items
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn batch_enqueue_advances_in_exact_order_and_auto_clears_on_completion() {
        let mut q = SequentialPasteQueue::new();
        assert_eq!(q.advance(), QueueAdvanceOutcome::Empty);
        assert_eq!(
            q.load_batch([ClipItemId(10), ClipItemId(20), ClipItemId(30)]),
            3
        );
        assert_eq!(q.snapshot().badge_fraction(), (1, 3));

        match q.advance() {
            QueueAdvanceOutcome::Advanced {
                item_id,
                snapshot_after,
            } => {
                assert_eq!(item_id, ClipItemId(10));
                assert_eq!(snapshot_after.badge_fraction(), (2, 3));
            }
            other => unreachable!("unexpected outcome: {other:?}"),
        }

        match q.advance() {
            QueueAdvanceOutcome::Advanced {
                item_id,
                snapshot_after,
            } => {
                assert_eq!(item_id, ClipItemId(20));
                assert_eq!(snapshot_after.badge_fraction(), (3, 3));
            }
            other => unreachable!("unexpected outcome: {other:?}"),
        }

        assert_eq!(
            q.advance(),
            QueueAdvanceOutcome::Completed {
                item_id: ClipItemId(30),
                completed_total: 3,
            }
        );
        assert!(!q.snapshot().is_active());
    }

    #[test]
    fn removing_a_future_slot_invalidates_a_burst_but_compaction_and_append_do_not() {
        let mut q = SequentialPasteQueue::new();
        q.load_batch([ClipItemId(1), ClipItemId(2), ClipItemId(3), ClipItemId(4)]);
        q.advance();
        let head = q.head();
        q.remove_deleted_item(ClipItemId(1));
        q.set_capture_recording(true);
        q.on_captured_clip(ClipItemId(5));
        assert_eq!(q.head(), head);
        q.remove_deleted_item(ClipItemId(3));
        assert_ne!(q.head(), head);
        assert_eq!(q.peek(), Some(ClipItemId(2)));
    }

    #[test]
    fn recording_reuses_consumed_capacity_at_every_cursor_without_replaying_items() {
        let cap = SequentialPasteQueue::MAX_QUEUE_ITEMS;
        let ids: Vec<_> = (0..cap * 2).map(|i| ClipItemId(i as i64)).collect();
        for consumed in 0..=cap {
            let mut q = SequentialPasteQueue::new();
            q.set_capture_recording(true);
            q.load_batch(ids[..cap].iter().copied());
            for _ in 0..consumed {
                q.advance();
            }
            assert!(!q.on_captured_clip(ids[cap - 1]));
            for &id in &ids[cap..cap + consumed] {
                assert!(q.on_captured_clip(id), "consumed={consumed}, id={id:?}");
            }
            assert!(!q.on_captured_clip(ClipItemId(-1)));
            assert_eq!(q.snapshot().total, cap);
            assert_eq!(
                &q.items()[q.snapshot().cursor..],
                &ids[consumed..cap + consumed]
            );
        }
    }

    #[test]
    fn stopping_after_drain_starts_a_clean_recording_session() {
        for size in 1..=SequentialPasteQueue::MAX_QUEUE_ITEMS {
            let mut q = SequentialPasteQueue::new();
            q.set_capture_recording(true);
            q.load_batch(std::iter::repeat_n(ClipItemId(1), size));
            for _ in 0..size {
                q.advance();
            }
            q.set_capture_recording(false);
            assert_eq!(q.snapshot(), PasteQueueSnapshot::default());
            q.set_capture_recording(true);
            assert!(q.on_captured_clip(ClipItemId(1)));
        }
    }

    proptest! {
        #[test]
        fn proptest_queue_cursor_never_exceeds_len_and_deletions_preserve_order(
            ops in proptest::collection::vec((0u8..5, 1i64..12), 1..80)
        ) {
            let mut q = SequentialPasteQueue::new();
            let mut pending = std::collections::VecDeque::new();
            for (kind, raw_id) in ops {
                let id = ClipItemId(raw_id);
                match kind {
                    0 => { q.set_capture_recording(true); }
                    1 => { q.set_capture_recording(false); }
                    2 => if q.on_captured_clip(id) { pending.push_back(id); },
                    3 => {
                        let pasted = match q.advance() {
                            QueueAdvanceOutcome::Empty => None,
                            QueueAdvanceOutcome::Advanced { item_id, .. }
                            | QueueAdvanceOutcome::Completed { item_id, .. } => Some(item_id),
                        };
                        prop_assert_eq!(pasted, pending.pop_front());
                    }
                    _ => {
                        q.remove_deleted_item(id);
                        pending.retain(|&queued| queued != id);
                    }
                }
                let snap = q.snapshot();
                prop_assert!(snap.cursor <= snap.total);
                prop_assert!(snap.total <= SequentialPasteQueue::MAX_QUEUE_ITEMS);
                prop_assert_eq!(&q.items()[snap.cursor..], pending.make_contiguous());
            }
        }
    }
}
