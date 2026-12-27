//! Schedules conditional cleanup for host-owned confidential clipboard writes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use cbx_domain::{DatasetEpoch, PlatformError, VaultEpoch};
use cbx_platform::{CONFIDENTIAL_CLIPBOARD_TTL, ClipboardWriteReceipt, PlatformBundle};

const RETRY_BACKOFF: Duration = Duration::from_secs(2);
const MAX_RETRIES: u8 = 5;
const SHUTDOWN_CLEANUP_WAIT: Duration = Duration::from_millis(120);

struct PendingScrub {
    receipt: ClipboardWriteReceipt,
    epochs: (DatasetEpoch, VaultEpoch),
    deadline: Instant,
    wall_deadline: SystemTime,
    retries: u8,
}

impl PendingScrub {
    fn remaining(&self, now: Instant, wall_now: SystemTime) -> Duration {
        self.deadline.saturating_duration_since(now).min(
            self.wall_deadline
                .duration_since(wall_now)
                .unwrap_or_default(),
        )
    }
}

/// Serializes host writes, timer updates, and revocation, without storing secret material.
#[derive(Clone, Default)]
pub struct ConfidentialClipboardScrubber {
    pending: Arc<Mutex<Option<PendingScrub>>>,
    closing: Arc<AtomicBool>,
}

impl ConfidentialClipboardScrubber {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> Result<MutexGuard<'_, Option<PendingScrub>>, PlatformError> {
        self.pending.lock().map_err(|_| {
            PlatformError::clipboard("confidential clipboard tracker unavailable".to_owned())
        })
    }

    pub fn write_and_arm(
        &self,
        epochs: (DatasetEpoch, VaultEpoch),
        write: impl FnOnce() -> Result<ClipboardWriteReceipt, PlatformError>,
        notify: impl FnOnce() -> Result<(), PlatformError>,
        cleanup: impl FnOnce(ClipboardWriteReceipt) -> Result<bool, PlatformError>,
    ) -> Result<ClipboardWriteReceipt, PlatformError> {
        let mut slot = self.lock()?;
        self.check_open()?;
        let receipt = write()?;
        *slot = Some(PendingScrub {
            receipt,
            epochs,
            deadline: Instant::now() + CONFIDENTIAL_CLIPBOARD_TTL,
            wall_deadline: SystemTime::now() + CONFIDENTIAL_CLIPBOARD_TTL,
            retries: 0,
        });
        let Err(notify_error) = self.check_open().and_then(|()| notify()) else {
            return Ok(receipt);
        };
        // Preserve the receipt for recovery if the clipboard is temporarily unavailable.
        if cleanup(receipt).is_ok() {
            *slot = None;
            return Err(notify_error);
        }
        if let Some(pending) = slot.as_mut() {
            pending.deadline = Instant::now();
            pending.wall_deadline = SystemTime::now();
        }
        Err(PlatformError::clipboard(
            "confidential clipboard auto-clear unavailable. Clear the clipboard manually if the copied field is still present".to_owned(),
        ))
    }

    pub(crate) fn check_open(&self) -> Result<(), PlatformError> {
        if self.closing.load(Ordering::Acquire) {
            return Err(PlatformError::clipboard(
                "confidential clipboard is closing".to_owned(),
            ));
        }
        Ok(())
    }

    pub fn shutdown(&self, platform: &Arc<PlatformBundle>) -> Result<(), PlatformError> {
        let platform = Arc::clone(platform);
        self.shutdown_with(SHUTDOWN_CLEANUP_WAIT, move |receipt| {
            platform.finish_confidential_write(receipt, None)
        })
    }

    pub(crate) fn begin_shutdown(&self) {
        self.closing.store(true, Ordering::Release);
    }

    fn shutdown_with(
        &self,
        wait: Duration,
        cleanup: impl FnOnce(ClipboardWriteReceipt) -> Result<bool, PlatformError> + Send + 'static,
    ) -> Result<(), PlatformError> {
        self.begin_shutdown();
        if self
            .pending
            .try_lock()
            .is_ok_and(|pending| pending.is_none())
        {
            return Ok(());
        }
        // Leave the synchronous OS callback bounded even if a foreign clipboard owner stalls.
        let tracker = self.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("cbx-clipboard-shutdown".to_owned())
            .spawn(move || {
                let result = tracker.scrub_with(
                    Instant::now(),
                    SystemTime::now(),
                    true,
                    |_| true,
                    cleanup,
                );
                if let Err(err) = tx.send(result)
                    && let Err(cleanup_error) = err.0
                {
                    tracing::warn!(error = %cleanup_error, "late confidential clipboard shutdown cleanup failed");
                }
            })
            .map_err(|err| {
                PlatformError::clipboard(format!("confidential clipboard shutdown worker unavailable: {err}"))
            })?;
        rx.recv_timeout(wait)
            .map_err(|_| {
                PlatformError::clipboard(
                    "confidential clipboard shutdown cleanup was not confirmed".to_owned(),
                )
            })?
            .map(|_| ())
    }

    pub fn time_until_due(&self, now: Instant) -> Option<Duration> {
        let slot = self.lock().ok()?;
        let pending = slot.as_ref()?;
        if pending.retries == 0 && self.closing.load(Ordering::Acquire) {
            return Some(Duration::ZERO);
        }
        Some(pending.remaining(now, SystemTime::now()))
    }

    pub fn poll_and_scrub_due(
        &self,
        platform: &PlatformBundle,
        current: impl FnOnce() -> (DatasetEpoch, VaultEpoch),
    ) -> Result<bool, PlatformError> {
        self.scrub_with(
            Instant::now(),
            SystemTime::now(),
            false,
            |epochs| self.closing.load(Ordering::Acquire) || epochs != current(),
            |receipt| platform.finish_confidential_write(receipt, None),
        )
    }

    pub fn revoke(&self, platform: &PlatformBundle) -> Result<bool, PlatformError> {
        self.scrub_with(
            Instant::now(),
            SystemTime::now(),
            true,
            |_| true,
            |receipt| platform.finish_confidential_write(receipt, None),
        )
    }

    fn scrub_with(
        &self,
        now: Instant,
        wall_now: SystemTime,
        force: bool,
        revoke: impl FnOnce((DatasetEpoch, VaultEpoch)) -> bool,
        cleanup: impl FnOnce(ClipboardWriteReceipt) -> Result<bool, PlatformError>,
    ) -> Result<bool, PlatformError> {
        let mut slot = self.lock()?;
        let Some(pending) = slot.as_mut() else {
            return Ok(false);
        };
        let immediately = force || (pending.retries == 0 && revoke(pending.epochs));
        if !immediately && !pending.remaining(now, wall_now).is_zero() {
            return Ok(false);
        }
        match cleanup(pending.receipt) {
            Ok(cleared) => {
                *slot = None;
                Ok(cleared)
            }
            Err(err) => {
                if pending.retries < MAX_RETRIES {
                    pending.retries += 1;
                    pending.deadline = now + RETRY_BACKOFF;
                    pending.wall_deadline = wall_now + RETRY_BACKOFF;
                } else {
                    *slot = None;
                }
                tracing::warn!(error = %err, retry_scheduled = slot.is_some(), "confidential clipboard cleanup failed");
                if immediately || slot.is_none() {
                    return Err(PlatformError::clipboard(
                        "confidential clipboard cleanup failed. Clear the clipboard manually if the copied field is still present".to_owned(),
                    ));
                }
                Ok(false)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPOCHS: (DatasetEpoch, VaultEpoch) = (DatasetEpoch(1), VaultEpoch(1));

    fn receipt(sequence: u64) -> ClipboardWriteReceipt {
        ClipboardWriteReceipt { sequence, owner: 1 }
    }

    #[test]
    fn cleans_only_receipt_at_thirty_seconds_even_after_sleep() -> Result<(), PlatformError> {
        let scrubber = ConfidentialClipboardScrubber::new();
        let start = Instant::now();
        let wall_start = SystemTime::now();
        scrubber.write_and_arm(
            EPOCHS,
            || Ok(receipt(7)),
            || Ok(()),
            |_| panic!("worker is available"),
        )?;
        assert!(!scrubber.scrub_with(
            start + Duration::from_secs(29),
            wall_start + Duration::from_secs(29),
            false,
            |_| false,
            |_| panic!("early cleanup"),
        )?);
        assert!(scrubber.scrub_with(
            start,
            wall_start + Duration::from_secs(31),
            false,
            |_| false,
            |actual| {
                assert_eq!(actual, receipt(7));
                Ok(true)
            }
        )?);
        assert!(scrubber.time_until_due(start).is_none());
        Ok(())
    }

    #[test]
    fn failed_worker_signal_attempts_only_conditional_cleanup() {
        let scrubber = ConfidentialClipboardScrubber::new();
        let error = scrubber.write_and_arm(
            EPOCHS,
            || Ok(receipt(7)),
            || Err(PlatformError::clipboard("worker failed".to_owned())),
            |actual| {
                assert_eq!(actual, receipt(7));
                Ok(false)
            },
        );
        assert!(error.is_err());
        assert!(scrubber.time_until_due(Instant::now()).is_none());
    }

    #[test]
    fn os_shutdown_prevents_late_writes_and_releases_only_its_receipt() -> Result<(), PlatformError>
    {
        let tracker = ConfidentialClipboardScrubber::new();
        tracker.write_and_arm(
            EPOCHS,
            || Ok(receipt(7)),
            || Ok(()),
            |_| panic!("worker is available"),
        )?;
        tracker.shutdown_with(Duration::from_secs(2), |expected| {
            assert_eq!(expected, receipt(7));
            // A simulated user write has already replaced the owned selection.
            Ok(false)
        })?;
        assert!(tracker.time_until_due(Instant::now()).is_none());
        assert!(
            tracker
                .write_and_arm(
                    EPOCHS,
                    || panic!("shutdown must reject publication"),
                    || panic!("shutdown must reject notification"),
                    |_| panic!("no write to undo"),
                )
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn os_shutdown_returns_within_budget_when_cleanup_blocks() -> Result<(), PlatformError> {
        let tracker = ConfidentialClipboardScrubber::new();
        tracker.write_and_arm(
            EPOCHS,
            || Ok(receipt(7)),
            || Ok(()),
            |_| panic!("worker is available"),
        )?;
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let (finished_tx, finished_rx) = mpsc::sync_channel(1);
        let result = tracker.shutdown_with(Duration::ZERO, move |expected| {
            assert_eq!(expected, receipt(7));
            assert!(release_rx.recv_timeout(Duration::from_secs(2)).is_ok());
            assert!(finished_tx.send(()).is_ok());
            Ok(true)
        });
        assert!(result.is_err());
        assert!(tracker.check_open().is_err());
        assert!(release_tx.send(()).is_ok());
        assert!(finished_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(tracker.time_until_due(Instant::now()).is_none());
        Ok(())
    }

    #[test]
    fn shutdown_racing_publication_rolls_back_by_receipt() {
        let tracker = ConfidentialClipboardScrubber::new();
        let result = tracker.write_and_arm(
            EPOCHS,
            || {
                tracker.begin_shutdown();
                Ok(receipt(7))
            },
            || panic!("shutdown must stop further publication"),
            |expected| {
                assert_eq!(expected, receipt(7));
                Ok(true)
            },
        );
        assert!(result.is_err());
        assert!(tracker.time_until_due(Instant::now()).is_none());
    }

    #[test]
    fn revocation_releases_only_old_epoch_after_reunlock() -> Result<(), PlatformError> {
        let scrubber = ConfidentialClipboardScrubber::new();
        let new = (EPOCHS.0, VaultEpoch(EPOCHS.1.0 + 1));
        scrubber.write_and_arm(
            EPOCHS,
            || Ok(receipt(7)),
            || Ok(()),
            |_| panic!("worker is available"),
        )?;
        scrubber.write_and_arm(
            new,
            || Ok(receipt(8)),
            || Ok(()),
            |_| panic!("worker is available"),
        )?;
        assert!(!scrubber.scrub_with(
            Instant::now(),
            SystemTime::now(),
            false,
            |epochs| epochs != new,
            |_| {
                panic!("current epoch must keep its receipt");
            }
        )?);
        assert!(scrubber.scrub_with(
            Instant::now(),
            SystemTime::now(),
            false,
            |epochs| epochs != EPOCHS,
            |actual| {
                assert_eq!(actual, receipt(8));
                Ok(true)
            }
        )?);
        Ok(())
    }

    #[test]
    fn expired_or_revoked_receipts_never_erase_a_newer_copy_and_retry_contention()
    -> Result<(), PlatformError> {
        let scrubber = ConfidentialClipboardScrubber::new();
        let now = Instant::now();
        let wall_now = SystemTime::now();
        scrubber.write_and_arm(
            EPOCHS,
            || Ok(receipt(7)),
            || Ok(()),
            |_| panic!("worker is available"),
        )?;
        let fail = scrubber.scrub_with(
            now,
            wall_now,
            false,
            |_| true,
            |_| Err(PlatformError::clipboard("simulated contention".to_owned())),
        );
        assert!(fail.is_err());
        assert!(scrubber.time_until_due(now).is_some());

        // An external write increments the native generation even when its text is identical.
        let current = receipt(8);
        assert!(!scrubber.scrub_with(
            now + RETRY_BACKOFF,
            wall_now + RETRY_BACKOFF,
            false,
            |_| false,
            |expected| {
                assert_eq!(expected, receipt(7));
                Ok(current == expected)
            }
        )?);
        assert!(scrubber.time_until_due(now).is_none());
        Ok(())
    }
}
