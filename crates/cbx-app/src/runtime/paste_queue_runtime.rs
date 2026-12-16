//! Runtime orchestration for the sequential paste queue: batch loading from multi-select,
//! continuous copy-capture enqueueing, deletion synchronization, and step-by-step verified paste.

use std::sync::Arc;

use cbx_model::{ClipItemId, ClipboardWriteBatch, ClipboardXError, PasteActionMode, PlatformError};
use cbx_shell_fsm::{PasteQueueSnapshot, QueueAdvanceOutcome};

use super::paste_executor::attach_dual_channel_staged_image;
use super::{AppRuntime, UiEvent};

impl AppRuntime {
    /// Returns a point-in-time snapshot of the sequential paste queue for history chrome
    /// and standby floating capsule progress badges.
    pub fn paste_queue_snapshot(&self) -> PasteQueueSnapshot {
        self.paste_queue
            .lock()
            .map(|q| q.snapshot())
            .unwrap_or_default()
    }

    /// Loads an ordered batch of clip IDs into the sequential paste queue, resets the cursor to
    /// the first slot, displays an instructional Toast, and notifies open UI surfaces.
    pub fn enqueue_sequential_paste(&self, ordered_ids: Vec<ClipItemId>) -> usize {
        if ordered_ids.is_empty() {
            return 0;
        }
        let total = self
            .paste_queue
            .lock()
            .map(|mut q| q.load_batch(ordered_ids))
            .unwrap_or(0);
        if total > 0 {
            let hotkey = self.snapshot_config().queue_paste_hotkey.clone();
            self.push_toast(
                crate::t!("queue.enqueued_toast", total = total, hotkey = hotkey).into_owned(),
            );
            self.notify_ui(UiEvent::HistoryUpdated);
        }
        total
    }

    /// Toggles continuous copy-capture enqueue mode, returning the new recording flag.
    pub fn toggle_sequential_queue_recording(&self) -> bool {
        let next = self
            .paste_queue
            .lock()
            .map(|mut q| {
                let target = !q.snapshot().capture_recording;
                q.set_capture_recording(target)
            })
            .unwrap_or(false);
        if let Some(ipc) = self.worker_ipc.as_ref() {
            ipc.set_paste_queue_recording(next);
        }
        if next {
            self.push_toast(crate::t!("queue.recording_on_toast").into_owned());
        }
        self.notify_ui(UiEvent::HistoryUpdated);
        next
    }

    /// Appends a clip captured by the resident thin daemon while sequential queue recording is
    /// active in dual-process mode.
    pub fn enqueue_captured_clip_for_queue(&self, id: ClipItemId) -> bool {
        let added = self
            .paste_queue
            .lock()
            .map(|mut q| q.on_captured_clip(id))
            .unwrap_or(false);
        if added {
            self.notify_ui(UiEvent::HistoryUpdated);
        }
        added
    }

    /// Clears all items and disarms continuous recording on the sequential paste queue.
    pub fn clear_sequential_paste_queue(&self) {
        let was_active = self
            .paste_queue
            .lock()
            .map(|mut q| {
                let active = q.snapshot().is_active();
                q.clear();
                active
            })
            .unwrap_or(false);
        if let Some(ipc) = self.worker_ipc.as_ref() {
            ipc.set_paste_queue_recording(false);
            ipc.notify_paste_queue_changed(0);
        }
        if was_active {
            self.push_toast(crate::t!("queue.cleared_toast").into_owned());
        }
        self.notify_ui(UiEvent::HistoryUpdated);
    }

    /// Removes a deleted clip ID from the sequential paste queue while keeping its cursor aligned.
    pub fn notify_clip_deleted_for_queue(&self, id: ClipItemId) {
        let changed = self
            .paste_queue
            .lock()
            .map(|mut q| q.remove_deleted_item(id))
            .unwrap_or(false);
        if changed {
            self.notify_ui(UiEvent::HistoryUpdated);
        }
    }

    /// Only a confirmed deletion removes an item. Visible rows may be filtered or truncated.
    pub fn reconcile_paste_queue(&self) {
        let ids = {
            let Ok(queue) = self.paste_queue.lock() else {
                return;
            };
            if queue.items().is_empty() {
                return;
            }
            queue.items().iter().copied().collect()
        };
        let Ok(missing) = self.engine.missing_clip_ids(ids) else {
            tracing::warn!("could not verify paste queue membership");
            return;
        };
        if !missing.is_empty()
            && self
                .paste_queue
                .lock()
                .is_ok_and(|mut q| q.retain_items(|id| !missing.contains(&id)))
        {
            self.notify_ui(UiEvent::HistoryUpdated);
        }
    }

    /// Commit progress only after the clipboard accepts the batch. OS paste verification is asynchronous.
    pub fn advance_sequential_paste_queue(&self) -> Result<QueueAdvanceOutcome, ClipboardXError> {
        self.advance_sequential_paste_queue_with(|batch| self.write_clipboard_batch_checked(batch))
    }

    pub(crate) fn advance_sequential_paste_queue_with(
        &self,
        write: impl FnOnce(&ClipboardWriteBatch) -> Result<(), PlatformError>,
    ) -> Result<QueueAdvanceOutcome, ClipboardXError> {
        let queue = || {
            self.paste_queue
                .lock()
                .map_err(|_| ClipboardXError::Validation("paste queue unavailable".into()))
        };
        // The UI owns the consumer. Capture may append or compact consumed slots during I/O.
        let Some(item_id) = queue()?.peek() else {
            return Ok(QueueAdvanceOutcome::Empty);
        };
        let token = if !self.platform.window_focus.is_own_process_foreground() {
            let live_tok = self.platform.window_focus.capture_foreground_window();
            if live_tok.is_some()
                && let Ok(mut guard) = self.last_foreground.lock()
            {
                *guard = live_tok;
            }
            let app_info = self.platform.window_focus.query_active_window_info();
            if let Some(app_name) = app_info.app_name.filter(|name| !name.trim().is_empty())
                && let Ok(mut guard) = self.last_foreground_app.lock()
            {
                *guard = Some(app_name);
            }
            live_tok.or_else(|| self.current_foreground_target())
        } else {
            self.current_foreground_target()
        };
        let cfg = self.snapshot_config();
        let effective_plain = self.resolve_effective_paste_plain(&cfg, false, false);
        self.engine
            .load_write_batch(
                item_id,
                effective_plain,
                Some(self.cached_capabilities.os_kind()),
            )
            .and_then(|mut batch| {
                attach_dual_channel_staged_image(
                    &mut batch,
                    cfg.dual_channel_image_paste,
                    effective_plain,
                    &self.data_dir.join("paste_staging"),
                );
                write(&batch).map_err(ClipboardXError::from)
            })
            .inspect_err(|err| {
                tracing::warn!(
                    error = %err,
                    item_id = item_id.0,
                    "sequential queue clipboard preparation failed"
                );
                self.push_toast(crate::t!("queue.failed_toast").into_owned());
            })?;

        let outcome = {
            let mut q = queue()?;
            if q.peek() != Some(item_id) {
                tracing::debug!(
                    expected_item_id = item_id.0,
                    "sequential queue head changed before commit"
                );
                return Err(ClipboardXError::Validation(
                    "paste queue head changed".into(),
                ));
            }
            q.advance()
        };
        let _ = self.engine.record_paste_usage(
            item_id,
            self.last_foreground_app_name(),
            cfg.move_to_top_on_use,
        );
        self.emit_paste_or_copy_sound_cue(&cfg, false);
        if cfg.paste_mode == PasteActionMode::AutoPaste && self.capabilities().auto_paste {
            if let Some(ipc) = self.worker_ipc.as_ref() {
                ipc.auto_paste(token, "sequential-queue-paste");
            } else {
                self.paste_executor.enqueue_verify_and_paste(
                    Arc::clone(&self.platform),
                    token,
                    "sequential-queue-paste",
                    Arc::clone(&self.pending_toast),
                    self.ui_tx.clone(),
                    Arc::clone(&self.ui_wakeup),
                );
            }
        }
        if let QueueAdvanceOutcome::Completed {
            completed_total, ..
        } = outcome
        {
            self.push_toast(
                crate::t!("queue.completed_toast", total = completed_total).into_owned(),
            );
        }
        self.notify_ui(UiEvent::HistoryUpdated);
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless_ui_tests::{IsolatedTestDir, acquire_headless_ui_test_lock, ingest_text};

    fn with_queue(test: impl FnOnce(&AppRuntime)) -> Result<(), ClipboardXError> {
        let _guard = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("paste_queue");
        let rt = AppRuntime::new_for_headless_ui_test(dir.path())?;
        rt.update_config(|c| c.paste_mode = PasteActionMode::CopyOnly);
        test(&rt);
        rt.shutdown_gracefully();
        rt.engine.shutdown();
        Ok(())
    }

    #[test]
    fn filtered_and_deleted_clips_have_distinct_queue_membership() -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            ingest_text(rt, "alpha", "Editor", 1_700_000_101_000);
            ingest_text(rt, "beta", "Editor", 1_700_000_102_000);
            let rows = rt.render_snapshot();
            let keep = rows.clips[0].id;
            let delete = rows.clips[1].id;
            rt.enqueue_sequential_paste(vec![delete, keep, delete]);
            assert!(rt.engine.set_search_query("unmatched").is_ok());
            assert!(rt.engine.delete_item(delete).is_ok());
            assert!(rt.render_snapshot().clips.is_empty());
            rt.reconcile_paste_queue();
            let remaining = rt.paste_queue.lock().map(|q| q.items().to_vec()).ok();
            assert_eq!(remaining, Some(vec![keep]));
        })
    }

    #[test]
    fn unavailable_engine_does_not_imply_deleted_items() -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            rt.enqueue_sequential_paste(vec![ClipItemId(10), ClipItemId(20)]);
            rt.engine.shutdown();
            rt.reconcile_paste_queue();
            assert_eq!(rt.paste_queue_snapshot().badge_fraction(), (1, 2));
        })
    }

    #[test]
    fn failed_load_leaves_last_queue_slot_for_retry() -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            rt.enqueue_sequential_paste(vec![ClipItemId(123)]);
            let result = rt.advance_sequential_paste_queue_with(|_| unreachable!());
            assert_eq!(rt.paste_queue_snapshot().badge_fraction(), (1, 1));
            assert!(matches!(
                result,
                Err(ClipboardXError::Storage(cbx_model::StorageError::NotFound(
                    _
                )))
            ));
        })
    }

    #[test]
    fn failed_write_preserves_queue_until_successful_retry() -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            ingest_text(rt, "alpha", "Editor", 1_700_000_101_000);
            let id = rt.render_snapshot().clips[0].id;
            rt.enqueue_sequential_paste(vec![id]);
            let failure = rt.advance_sequential_paste_queue_with(|_| {
                Err(PlatformError::Clipboard("busy".into()))
            });
            assert_eq!(rt.paste_queue_snapshot().badge_fraction(), (1, 1));
            assert!(matches!(
                failure,
                Err(ClipboardXError::Platform(PlatformError::Clipboard(_)))
            ));
            assert_eq!(
                rt.take_pending_toast(),
                Some(crate::t!("queue.failed_toast").into_owned())
            );
            let retry = rt.advance_sequential_paste_queue_with(|_| Ok(()));
            assert!(
                matches!(retry, Ok(QueueAdvanceOutcome::Completed { item_id, completed_total: 1 }) if item_id == id)
            );
        })
    }

    #[test]
    fn capture_during_write_can_compact_only_the_consumed_prefix() -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            ingest_text(rt, "alpha", "Editor", 1_700_000_101_000);
            let id = rt.render_snapshot().clips[0].id;
            let cap = cbx_shell_fsm::SequentialPasteQueue::MAX_QUEUE_ITEMS;
            rt.enqueue_sequential_paste(vec![id; cap]);
            rt.toggle_sequential_queue_recording();
            assert!(rt.advance_sequential_paste_queue_with(|_| Ok(())).is_ok());
            let next = ClipItemId(20);
            let result = rt.advance_sequential_paste_queue_with(|_| {
                assert!(
                    rt.paste_queue
                        .try_lock()
                        .is_ok_and(|mut q| q.on_captured_clip(next))
                );
                Ok(())
            });
            assert!(
                matches!(result, Ok(QueueAdvanceOutcome::Advanced { item_id, .. }) if item_id == id)
            );
            assert_eq!(rt.paste_queue_snapshot().badge_fraction(), (2, cap));
            assert!(
                rt.paste_queue
                    .lock()
                    .is_ok_and(|q| q.items().last() == Some(&next))
            );
        })
    }
}
