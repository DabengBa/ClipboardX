//! Runtime orchestration for the sequential paste queue: batch loading from multi-select,
//! continuous copy-capture enqueueing, deletion synchronization, and step-by-step verified paste.

use cbx_domain::{
    ClipItemId, ClipboardWriteBatch, ClipboardXError, PasteActionMode, PlatformError,
};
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
            let hotkey = self.snapshot_config().portable.queue_paste_hotkey.clone();
            self.push_toast(
                cbx_config::t!("queue.enqueued_toast", total = total, hotkey = hotkey).into_owned(),
            );
            self.notify_ui(UiEvent::HistoryUpdated);
        }
        total
    }

    /// Toggles continuous copy-capture enqueue mode.
    pub fn toggle_sequential_queue_recording(&self) -> bool {
        let target = !self.paste_queue_snapshot().capture_recording;
        let next = self
            .paste_queue
            .lock()
            .map(|mut q| q.set_capture_recording(target))
            .unwrap_or(target);
        if next {
            let hotkey = self.snapshot_config().portable.queue_paste_hotkey.clone();
            self.push_toast(
                cbx_config::t!("queue.recording_on_toast", hotkey = hotkey).into_owned(),
            );
        }
        self.notify_ui(UiEvent::HistoryUpdated);
        next
    }

    /// Clears all items and disarms continuous recording on the sequential paste queue.
    pub fn clear_sequential_paste_queue(&self) {
        let snap = self.paste_queue_snapshot();
        let was_active = self
            .paste_queue
            .lock()
            .map(|mut q| {
                let active = q.snapshot().is_active();
                q.clear();
                active
            })
            .unwrap_or(snap.is_active());
        if was_active {
            self.push_toast(cbx_config::t!("queue.cleared_toast").into_owned());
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

    /// Commit progress only after both clipboard write and (when auto-paste is enabled) target
    /// paste delivery succeed, keeping the queue head intact for retry on any failure.
    pub fn advance_sequential_paste_queue(
        &self,
        expected: Option<cbx_ipc::host::QueuePasteGuard>,
    ) -> Result<QueueAdvanceOutcome, ClipboardXError> {
        let Some(guard) = expected else {
            // Badge snapshots default to empty on lock failure. Never treat that as a user action.
            if self.paste_queue.is_poisoned() {
                return Err(self.report_unavailable_queue());
            }
            return Ok(self.report_empty_queue());
        };
        self.advance_sequential_paste_queue_with(Some(guard), |batch| {
            self.write_clipboard_batch_checked(batch)
        })
    }

    fn report_unavailable_queue(&self) -> ClipboardXError {
        self.push_toast(cbx_config::t!("queue.unavailable_toast").into_owned());
        self.notify_ui(UiEvent::HistoryUpdated);
        ClipboardXError::validation("paste queue unavailable")
    }

    fn report_empty_queue(&self) -> QueueAdvanceOutcome {
        let hotkey = self.snapshot_config().portable.queue_paste_hotkey.clone();
        self.push_toast(cbx_config::t!("queue.empty_hint_toast", hotkey = hotkey).into_owned());
        self.notify_ui(UiEvent::HistoryUpdated);
        QueueAdvanceOutcome::Empty
    }

    pub fn advance_sequential_paste_queue_with(
        &self,
        expected: Option<cbx_ipc::host::QueuePasteGuard>,
        write: impl FnOnce(&ClipboardWriteBatch) -> Result<(), PlatformError>,
    ) -> Result<QueueAdvanceOutcome, ClipboardXError> {
        self.advance_sequential_paste_queue_with_ops(expected, write, |token, guard, current| {
            self.dispatch
                .dispatch_auto_paste_sync(token, guard, current)
        })
    }

    pub(super) fn advance_sequential_paste_queue_with_ops(
        &self,
        expected: Option<cbx_ipc::host::QueuePasteGuard>,
        write: impl FnOnce(&ClipboardWriteBatch) -> Result<(), PlatformError>,
        auto_paste: impl FnOnce(
            Option<cbx_domain::ForegroundWindowToken>,
            super::paste_executor::PasteSessionGuard,
            &dyn Fn() -> bool,
        ) -> Result<(), PlatformError>,
    ) -> Result<QueueAdvanceOutcome, ClipboardXError> {
        let queue = || self.paste_queue.lock().map_err(|_| ());
        // The UI owns the consumer. Capture may append or compact consumed slots during I/O.
        let head = queue()
            .map(|q| q.head())
            .map_err(|_| self.report_unavailable_queue())?;
        let origin = self.pending_paste_handoff();
        let cfg = self.snapshot_config();
        let cancelled = || {
            self.push_toast(cbx_config::t!("queue.cancelled_toast").into_owned());
            self.notify_ui(UiEvent::HistoryUpdated);
            ClipboardXError::validation("queue press superseded")
        };
        if expected.is_some_and(|guard| {
            head.map(|(_, generation)| generation) != Some(guard.head_generation)
                || guard.handoff != origin
                || cfg.portable.paste_mode != guard.mode
        }) {
            return Err(cancelled());
        }
        let Some((item_id, _)) = head else {
            return Ok(self.report_empty_queue());
        };
        let token = if cfg.portable.paste_mode == PasteActionMode::CopyOnly {
            None
        } else {
            let observed = self.platform.window_focus.observe_foreground();
            let live = match observed {
                super::ForegroundObservation::Own => self.current_foreground_target(),
                super::ForegroundObservation::External(target) => Some(target),
                super::ForegroundObservation::Unavailable => None,
            };
            if expected.is_some_and(|guard| guard.target != live) {
                return Err(cancelled());
            }
            self.remember_observation(observed);
            if self.current_foreground_target() != live {
                return Err(cancelled());
            }
            live
        };
        if expected.is_some_and(|guard| guard.target != token) {
            return Err(cancelled());
        }
        let current = || {
            queue().is_ok_and(|q| q.head() == head)
                && expected.is_none_or(|guard| {
                    if self.snapshot_config().portable.paste_mode != guard.mode {
                        return false;
                    }
                    if guard.mode == PasteActionMode::CopyOnly {
                        return true;
                    }
                    if self.platform.input.are_any_modifiers_held() {
                        return false;
                    }
                    match guard.target {
                        Some(target) => self.platform.window_focus.is_foreground_window(target),
                        None => {
                            let caps = self.capabilities();
                            !caps.auto_paste || (guard.immediate && !caps.foreground_window_capture)
                        }
                    }
                })
        };
        if !current() {
            return Err(cancelled());
        }
        let effective_plain = self.resolve_effective_paste_plain(&cfg, false, false);
        let handoff = self
            .engine
            .load_write_batch(
                item_id,
                effective_plain,
                Some(self.cached_capabilities.os_kind()),
            )
            .and_then(|mut batch| {
                attach_dual_channel_staged_image(
                    &mut batch,
                    cfg.portable.dual_channel_image_paste,
                    effective_plain,
                    &self.paths.data_dir.join("paste_staging"),
                );
                self.write_for_paste_handoff(origin, || {
                    if !current() {
                        return Err(super::paste_handoff::superseded_paste());
                    }
                    write(&batch)
                })
                .map_err(ClipboardXError::from)
            })
            .inspect_err(|err| {
                tracing::warn!(
                    error = %err,
                    item_id = item_id.0,
                    "sequential queue clipboard preparation failed"
                );
                self.push_toast(cbx_config::t!("queue.failed_toast").into_owned());
                self.notify_ui(UiEvent::HistoryUpdated);
            })?;

        if cfg.portable.paste_mode == PasteActionMode::AutoPaste && self.capabilities().auto_paste {
            // Loading and writing can outlive a queue replacement, even with the same first ID.
            if !current() {
                self.push_toast(cbx_config::t!("queue.cancelled_toast").into_owned());
                self.notify_ui(UiEvent::HistoryUpdated);
                return Err(ClipboardXError::validation(
                    "paste queue replaced before dispatch",
                ));
            }
            auto_paste(token, self.paste_guard(handoff), &current).inspect_err(|err| {
                tracing::warn!(
                    error = %err,
                    item_id = item_id.0,
                    "sequential queue auto-paste failed; keeping current slot"
                );
                let reason = super::config_persister::toast_message_for_platform_error(err)
                    .unwrap_or_else(|| cbx_config::t!("queue.cancelled_toast").into_owned());
                self.push_toast(
                    cbx_config::t!("queue.auto_paste_failed_toast", error = reason).into_owned(),
                );
                self.notify_ui(UiEvent::HistoryUpdated);
            })?;
        }

        let outcome = queue()
            .map_err(|()| ClipboardXError::validation("paste queue unavailable"))
            .and_then(|mut q| {
                if q.head() != head {
                    return Err(ClipboardXError::validation("paste queue head changed"));
                }
                Ok(q.advance())
            })
            .inspect_err(|_| {
                self.push_toast(cbx_config::t!("queue.unconfirmed_toast").into_owned());
                self.notify_ui(UiEvent::HistoryUpdated);
            })?;
        let _ = self.engine.record_paste_usage(
            item_id,
            self.last_foreground_app_name(),
            cfg.portable.move_to_top_on_use,
        );
        self.emit_paste_or_copy_sound_cue(&cfg, false);
        if let QueueAdvanceOutcome::Completed {
            completed_total, ..
        } = outcome
        {
            self.push_toast(
                cbx_config::t!("queue.completed_toast", total = completed_total).into_owned(),
            );
        }
        self.notify_ui(UiEvent::HistoryUpdated);
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{IsolatedTestDir, acquire_headless_ui_test_lock, ingest_text};

    fn with_queue(test: impl FnOnce(&AppRuntime)) -> Result<(), ClipboardXError> {
        let _guard = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("paste_queue");
        let rt = AppRuntime::new_for_headless_ui_test(dir.path())?;
        rt.update_config(|c| c.portable.paste_mode = PasteActionMode::CopyOnly);
        test(&rt);
        rt.shutdown_gracefully();
        rt.engine.shutdown();
        Ok(())
    }

    #[test]
    fn lost_commit_lock_never_reports_an_empty_queue_or_consumes_the_head()
    -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            ingest_text(rt, "pending delivery", "Editor", 1_700_000_202_000);
            let id = rt.render_snapshot().clips[0].id;
            rt.enqueue_sequential_paste(vec![id]);
            let _ = rt.take_pending_toast();
            let mut writes = 0;
            let result = rt.advance_sequential_paste_queue_with(None, |_| {
                writes += 1;
                let queue = std::sync::Arc::clone(&rt.paste_queue);
                assert!(
                    std::panic::catch_unwind(move || {
                        let _guard = queue.lock().expect("healthy queue before confirmation");
                        panic!("injected interruption during confirmation");
                    })
                    .is_err()
                );
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(writes, 1);
            assert_eq!(
                rt.take_pending_toast(),
                Some(cbx_config::t!("queue.unconfirmed_toast").into_owned())
            );
            assert!(!rt.paste_queue_snapshot().has_pending_items());
            assert!(rt.advance_sequential_paste_queue(None).is_err());
            assert_eq!(
                rt.take_pending_toast(),
                Some(cbx_config::t!("queue.unavailable_toast").into_owned())
            );
            assert!(rt.take_pending_toast().is_none());
            rt.paste_queue.clear_poison();
            assert_eq!(
                rt.paste_queue.lock().expect("restored test queue").peek(),
                Some(id)
            );
        })
    }

    #[test]
    fn empty_press_cannot_spend_a_new_capture_and_copy_cannot_turn_into_paste()
    -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            ingest_text(rt, "late capture", "Editor", 1_700_000_202_000);
            let id = rt.render_snapshot().clips[0].id;
            rt.enqueue_sequential_paste(vec![id]);
            let guard = cbx_ipc::host::QueuePasteGuard {
                mode: PasteActionMode::CopyOnly,
                immediate: true,
                head_generation: rt.paste_queue_snapshot().head_generation,
                handoff: rt.pending_paste_handoff(),
                target: None,
            };
            assert_eq!(
                rt.advance_sequential_paste_queue(None)
                    .expect("empty receipt"),
                QueueAdvanceOutcome::Empty
            );
            assert_eq!(
                rt.paste_queue_snapshot().head_generation,
                guard.head_generation
            );
            rt.update_config(|c| c.portable.paste_mode = PasteActionMode::AutoPaste);
            assert!(
                rt.advance_sequential_paste_queue_with_ops(
                    Some(guard),
                    |_| unreachable!("stale copy wrote clipboard"),
                    |_, _, _| unreachable!("stale copy sent input"),
                )
                .is_err()
            );
            assert!(rt.paste_queue_snapshot().has_pending_items());
            rt.update_config(|c| c.portable.paste_mode = PasteActionMode::CopyOnly);
            let copied = rt.advance_sequential_paste_queue_with_ops(
                Some(guard),
                |_| Ok(()),
                |_, _, _| unreachable!("copy sent input"),
            );
            assert!(
                matches!(copied, Ok(QueueAdvanceOutcome::Completed { item_id, .. }) if item_id == id)
            );
        })
    }

    #[test]
    fn deferred_queue_press_rejects_replaced_batch_and_new_session_before_writing()
    -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            rt.update_config(|c| c.portable.paste_mode = PasteActionMode::AutoPaste);
            ingest_text(rt, "first", "Editor", 1_700_000_101_000);
            let id = rt.render_snapshot().clips[0].id;
            rt.enqueue_sequential_paste(vec![id]);
            let mut guard = cbx_ipc::host::QueuePasteGuard {
                mode: PasteActionMode::AutoPaste,
                immediate: false,
                head_generation: rt.paste_queue_snapshot().head_generation,
                handoff: rt.pending_paste_handoff(),
                target: None,
            };
            rt.enqueue_sequential_paste(vec![id]);
            let reject = |guard| {
                let result = rt.advance_sequential_paste_queue_with_ops(
                    Some(guard),
                    |_| unreachable!("stale request wrote clipboard"),
                    |_, _, _| unreachable!("stale request sent input"),
                );
                assert!(result.is_err());
                assert!(rt.paste_queue_snapshot().has_pending_items());
            };
            reject(guard);
            guard.immediate = true;
            reject(guard);
            guard.head_generation = rt.paste_queue_snapshot().head_generation;
            rt.publish_input_session(guard.handoff.session.wrapping_add(1));
            reject(guard);
            guard.handoff = rt.pending_paste_handoff();
            rt.update_config(|c| c.portable.paste_mode = PasteActionMode::CopyOnly);
            reject(guard);
        })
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
            assert!(
                rt.engine
                    .execute_delete_item(cbx_domain::DeleteItemCommand::new(delete))
                    .is_committed()
            );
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
            let result = rt.advance_sequential_paste_queue_with(None, |_| unreachable!());
            assert_eq!(rt.paste_queue_snapshot().badge_fraction(), (1, 1));
            assert!(matches!(
                result,
                Err(ClipboardXError::Storage(
                    cbx_domain::StorageError::NotFound(_)
                ))
            ));
        })
    }

    #[test]
    fn replaced_queue_cannot_send_after_write_barrier() -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            rt.update_config(|c| c.portable.paste_mode = PasteActionMode::AutoPaste);
            ingest_text(rt, "handoff barrier", "Editor", 1_700_000_202_000);
            let id = rt.render_snapshot().clips[0].id;
            rt.enqueue_sequential_paste(vec![id]);
            let first = rt.paste_queue_snapshot().head_generation;
            let mut sends = 0;
            let result = rt.advance_sequential_paste_queue_with_ops(
                None,
                |_| {
                    rt.enqueue_sequential_paste(vec![id]);
                    Ok(())
                },
                |_, _, _| {
                    sends += 1;
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert_eq!(sends, 0);
            let replacement = rt.paste_queue_snapshot();
            assert_ne!(replacement.head_generation, first);
            assert_eq!(replacement.badge_fraction(), (1, 1));
            assert!(rt.take_pending_toast().is_some());
            assert!(rt.take_pending_toast().is_none());
            let retry = rt.advance_sequential_paste_queue_with_ops(
                None,
                |_| Ok(()),
                |_, _, _| {
                    sends += 1;
                    Ok(())
                },
            );
            assert!(matches!(retry, Ok(QueueAdvanceOutcome::Completed { .. })));
            assert_eq!(sends, usize::from(rt.capabilities().auto_paste));
            assert!(!rt.paste_queue_snapshot().has_pending_items());
        })
    }

    #[test]
    fn replacement_batch_with_same_first_id_is_not_consumed() -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            ingest_text(rt, "replacement", "Editor", 1_700_000_201_000);
            let id = rt.render_snapshot().clips[0].id;
            rt.enqueue_sequential_paste(vec![id]);
            let result = rt.advance_sequential_paste_queue_with(None, |_| {
                rt.enqueue_sequential_paste(vec![id]);
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(rt.paste_queue_snapshot().badge_fraction(), (1, 1));
            assert_eq!(
                rt.take_pending_toast(),
                Some(cbx_config::t!("queue.unconfirmed_toast").into_owned())
            );
        })
    }

    #[test]
    fn failed_write_preserves_queue_until_successful_retry() -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            ingest_text(rt, "alpha", "Editor", 1_700_000_101_000);
            let id = rt.render_snapshot().clips[0].id;
            rt.enqueue_sequential_paste(vec![id]);
            let failure = rt.advance_sequential_paste_queue_with(None, |_| {
                Err(PlatformError::clipboard("busy"))
            });
            assert_eq!(rt.paste_queue_snapshot().badge_fraction(), (1, 1));
            assert!(matches!(
                failure,
                Err(ClipboardXError::Platform(PlatformError::Clipboard(_)))
            ));
            assert_eq!(
                rt.take_pending_toast(),
                Some(cbx_config::t!("queue.failed_toast").into_owned())
            );
            let retry = rt.advance_sequential_paste_queue_with(None, |_| Ok(()));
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
            assert!(
                rt.advance_sequential_paste_queue_with(None, |_| Ok(()))
                    .is_ok()
            );
            let next = ClipItemId(20);
            let result = rt.advance_sequential_paste_queue_with(None, |_| {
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

    #[test]
    fn counterexample_empty_queue_hotkey_emits_workflow_guidance_toast()
    -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            let outcome = rt.advance_sequential_paste_queue_with_ops(
                None,
                |_| unreachable!("empty queue must not write clipboard"),
                |_, _, _| unreachable!("empty queue must not dispatch auto-paste"),
            );
            assert!(matches!(outcome, Ok(QueueAdvanceOutcome::Empty)));
            let hotkey = rt.snapshot_config().portable.queue_paste_hotkey.clone();
            let toast = rt.take_pending_toast().unwrap_or_default();
            assert!(
                toast.contains(&hotkey),
                "empty queue toast should guide user with active queue hotkey `{hotkey}`, got: {toast}"
            );
        })
    }

    #[test]
    fn counterexample_failed_auto_paste_preserves_queue_slot_and_skips_completed_toast()
    -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            rt.update_config(|c| c.portable.paste_mode = PasteActionMode::AutoPaste);
            ingest_text(rt, "queue-slot-one", "Editor", 1_700_000_201_000);
            let id = rt.render_snapshot().clips[0].id;
            rt.enqueue_sequential_paste(vec![id]);
            let _ = rt.take_pending_toast();

            if rt.capabilities().auto_paste {
                let err = rt.advance_sequential_paste_queue_with_ops(
                    None,
                    |_| Ok(()),
                    |_, _, _| Err(PlatformError::input_simulation("pipe closed")),
                );
                assert!(err.is_err());
                assert_eq!(rt.paste_queue_snapshot().badge_fraction(), (1, 1));
                let toast = rt.take_pending_toast().unwrap_or_default();
                assert!(!toast.contains("pipe closed"), "{toast}");
                assert!(
                    toast.contains(cbx_config::t!("toast.paste_not_confirmed").as_ref()),
                    "{toast}"
                );
                assert_ne!(
                    toast,
                    cbx_config::t!("queue.completed_toast", total = 1).into_owned()
                );

                let ok =
                    rt.advance_sequential_paste_queue_with_ops(None, |_| Ok(()), |_, _, _| Ok(()));
                assert!(matches!(
                    ok,
                    Ok(QueueAdvanceOutcome::Completed {
                        item_id,
                        completed_total: 1
                    }) if item_id == id
                ));
            }
        })
    }

    #[test]
    fn clear_queue_stops_recording_and_drops_captured_slots() -> Result<(), ClipboardXError> {
        with_queue(|rt| {
            ingest_text(rt, "recorded-slot", "Editor", 1_700_000_250_000);
            let id = rt.render_snapshot().clips[0].id;
            assert!(rt.toggle_sequential_queue_recording());
            assert!(
                rt.paste_queue
                    .lock()
                    .is_ok_and(|mut q| q.on_captured_clip(id))
            );
            let _ = rt.take_pending_toast();
            assert_eq!(rt.paste_queue_snapshot().badge_fraction(), (1, 1));

            rt.clear_sequential_paste_queue();
            let snap_after = rt.paste_queue_snapshot();
            assert!(!snap_after.capture_recording);
            assert_eq!(snap_after.total, 0);
            assert_eq!(
                rt.take_pending_toast(),
                Some(cbx_config::t!("queue.cleared_toast").into_owned())
            );
        })
    }
}
