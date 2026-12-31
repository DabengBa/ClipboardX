//! Shared native clipboard change processor, strongly typed capture outcome contract,
//! and pure-function sequence-number watchdog state machine.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cbx_domain::{
    ActiveWindowInfo, CapturedClipboardEvent, CapturedNativeFormat, ClipboardEventHandler,
    ClipboardPayload,
};

use super::gate::{CaptureGate, CapturePermit, SelfWriteSuppressor};
use super::image_io::{ClipboardReadOutcome, secondary_payload_fingerprint};
use super::privacy_markers::{has_delay_saving_format, is_private_browser_window_title};
use super::{
    ClipboardBackend, DELAY_SAVING_BACKOFF_MS, ForegroundWindowProbe, NativeClipboardProbe,
    SEQUENCE_SUPPRESS_TTL, clipboard_backoff_ms_for_window, is_clipboard_sequence_superseded,
    retry_clipboard_op, should_skip_file_list_capture,
};

/// Result of processing a single OS clipboard change notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardCaptureOutcome {
    /// A payload was read, accepted by privacy/suppression gates, and dispatched.
    Captured,
    /// The change was intentionally ignored by pause, self-write, privacy, or empty-state rules.
    SkippedByPolicy,
    /// All bounded lock/read retries failed transiently; callers may retry up to their quota.
    RetryableFailure,
}

/// Pure-function sequence-number reconciliation state machine for OS clipboard watchers.
///
/// Tracks the last settled sequence number and bounds retries per failing sequence number so
/// bursty cross-device writes, delayed rendering, or dropped OS change messages recover cleanly
/// without entering an unbounded retry loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardSequenceTracker {
    settled_seq: Option<u64>,
    settled_by_capture: bool,
    retrying_seq: Option<u64>,
    retry_count: u8,
    max_retries: u8,
}

impl ClipboardSequenceTracker {
    /// Creates a tracker initialized with the baseline OS sequence number observed at startup.
    pub const fn new(initial_seq: Option<u64>, max_retries: u8) -> Self {
        let settled_seq = match initial_seq {
            Some(0) => None,
            other => other,
        };
        Self {
            settled_seq,
            settled_by_capture: false,
            retrying_seq: None,
            retry_count: 0,
            max_retries: if max_retries == 0 { 1 } else { max_retries },
        }
    }

    /// Returns `true` when `observed_seq` is non-zero and has not yet been settled.
    pub const fn should_process(&self, observed_seq: Option<u64>) -> bool {
        let Some(seq) = observed_seq else {
            return false;
        };
        if seq == 0 {
            return false;
        }
        match self.settled_seq {
            Some(settled) => settled != seq,
            None => true,
        }
    }

    /// Advances or retains sequence tracking based on the capture outcome and post-read sequence.
    pub fn record_outcome(
        &mut self,
        observed_seq: Option<u64>,
        latest_seq: Option<u64>,
        outcome: ClipboardCaptureOutcome,
    ) {
        let observed = observed_seq.filter(|&s| s != 0);
        let latest = latest_seq.filter(|&s| s != 0);
        let effective = latest.or(observed);

        match outcome {
            ClipboardCaptureOutcome::Captured | ClipboardCaptureOutcome::SkippedByPolicy => {
                // Settle only on the sequence that was actually read. A newer `latest` was not
                // consumed and must remain unsettled for the next watchdog cycle; when
                // `observed` is None nothing was read, so never settle on `latest`.
                if let Some(seq) = observed {
                    self.settled_seq = Some(seq);
                    self.settled_by_capture = true;
                }
                self.retrying_seq = None;
                self.retry_count = 0;
            }
            ClipboardCaptureOutcome::RetryableFailure => {
                if let (Some(obs), Some(cur)) = (observed, latest)
                    && obs != cur
                {
                    // A newer clipboard write arrived while reading the stale sequence; leave the
                    // tracker unsettled so the next cycle captures the fresh sequence immediately.
                    self.retrying_seq = None;
                    self.retry_count = 0;
                    return;
                }
                let Some(seq) = effective else {
                    return;
                };
                if self.retrying_seq == Some(seq) {
                    self.retry_count = self.retry_count.saturating_add(1);
                } else {
                    self.retrying_seq = Some(seq);
                    self.retry_count = 1;
                }
                if self.retry_count >= self.max_retries {
                    tracing::warn!(
                        seq,
                        attempts = self.retry_count,
                        "clipboard sequence retry budget exhausted; settling sequence"
                    );
                    self.settled_seq = Some(seq);
                    self.settled_by_capture = false;
                    self.retrying_seq = None;
                    self.retry_count = 0;
                }
            }
        }
    }

    /// Process an explicit change even when the counter can advance only during rendering.
    pub fn process_notification<P>(
        &mut self,
        processor: &NativeChangeProcessor,
        coalesced_ms: u64,
        mut probe: P,
    ) -> ClipboardCaptureOutcome
    where
        P: FnMut(
            bool,
            Option<&str>,
            Option<&str>,
            &mut ClipboardReadRevision,
        ) -> NativeClipboardProbe,
    {
        // A delayed write can start at the previous sequence. Deduplicate only after
        // materialization, without mistaking the startup baseline or exhausted retries for delivery.
        let (outcome, consumed) =
            processor.process_change_tracked(coalesced_ms, |check, name, id, revision| {
                let mut result = probe(check, name, id, revision);
                if self.settled_by_capture
                    && revision.current() == self.settled_seq
                    && let NativeClipboardProbe::Ready { outcome, .. } = &mut result
                    && matches!(outcome, ClipboardReadOutcome::Captured(..))
                {
                    *outcome = ClipboardReadOutcome::Skipped;
                }
                result
            });
        let latest = if outcome == ClipboardCaptureOutcome::RetryableFailure && consumed.is_some() {
            processor.backend.sequence_number()
        } else {
            consumed
        };
        self.record_outcome(consumed, latest, outcome);
        outcome
    }

    /// Returns the most recently settled non-zero sequence number, if any.
    pub const fn settled_seq(&self) -> Option<u64> {
        self.settled_seq
    }

    /// Returns the retry attempt counter for the currently failing sequence number.
    pub const fn retry_count(&self) -> u8 {
        self.retry_count
    }
}

/// Revision bound to one source and privacy decision. Only a continuous native
/// lock may advance it when a delayed format is materialized by the same owner.
#[derive(Debug, Default)]
pub struct ClipboardReadRevision(Option<u64>);

impl ClipboardReadRevision {
    pub fn current(&self) -> Option<u64> {
        self.0
    }

    pub fn accepts(&self, observed: Option<u64>) -> bool {
        self.0.is_none() || self.0 == observed
    }

    /// Call after checking the initial revision and before releasing the native lock.
    pub fn observe_locked(&mut self, observed: Option<u64>) {
        if let Some(seq) = observed.filter(|v| *v != 0) {
            self.0 = Some(seq);
        }
    }
}

/// Pure-safe change processor shared across native Win32, macOS, X11, and Wayland watcher threads.
#[derive(Clone)]
pub struct NativeChangeProcessor {
    pub backend: Arc<dyn ClipboardBackend>,
    pub gate: CaptureGate,
    pub suppressor: SelfWriteSuppressor,
    pub foreground_probe: ForegroundWindowProbe,
    pub on_event: Arc<ClipboardEventHandler>,
}

impl NativeChangeProcessor {
    pub fn new(
        backend: Arc<dyn ClipboardBackend>,
        gate: CaptureGate,
        suppressor: SelfWriteSuppressor,
        foreground_probe: ForegroundWindowProbe,
        on_event: ClipboardEventHandler,
    ) -> Self {
        Self {
            backend,
            gate,
            suppressor,
            foreground_probe,
            on_event: Arc::new(on_event),
        }
    }

    /// Processes an incoming OS clipboard notification using `probe_fn` to read formats and payload.
    ///
    /// `pre_coalesced_ms` specifies how many milliseconds the native watcher loop already waited
    /// to coalesce rapid consecutive clipboard updates (e.g. Excel / WPS multi-step writes).
    pub fn process_change<P>(
        &self,
        pre_coalesced_ms: u64,
        mut probe_fn: P,
    ) -> ClipboardCaptureOutcome
    where
        P: FnMut(bool, Option<&str>, Option<&str>) -> NativeClipboardProbe,
    {
        self.process_change_tracked(pre_coalesced_ms, |check, name, id, _| {
            probe_fn(check, name, id)
        })
        .0
    }

    /// Like [`Self::process_change`], but also returns the exact OS clipboard sequence number
    /// observed within this attempt, including any locked render. Callers maintaining a
    /// [`ClipboardSequenceTracker`] must settle on this value rather than on a sequence observed
    /// before the call, which may already be stale and cause the watchdog to re-dispatch.
    pub fn process_change_tracked<P>(
        &self,
        pre_coalesced_ms: u64,
        mut probe_fn: P,
    ) -> (ClipboardCaptureOutcome, Option<u64>)
    where
        P: FnMut(
            bool,
            Option<&str>,
            Option<&str>,
            &mut ClipboardReadRevision,
        ) -> NativeClipboardProbe,
    {
        // Settle paused notifications by number without probing the owner or its data.
        let permit = self.gate.begin_capture();
        let entry_seq = self.backend.sequence_number();
        let Some(permit) = permit else {
            return (ClipboardCaptureOutcome::SkippedByPolicy, entry_seq);
        };
        if self.suppressor.should_ignore_sequence(entry_seq) {
            tracing::debug!(
                seq = ?entry_seq,
                "clipboard change ignored by self-write sequence suppressor"
            );
            return (ClipboardCaptureOutcome::SkippedByPolicy, entry_seq);
        }

        if self.gate.take_ignore_next_once() {
            if let Some(seq) = entry_seq {
                self.suppressor
                    .suppress_sequence(seq, SEQUENCE_SUPPRESS_TTL);
            }
            tracing::debug!(
                seq = ?entry_seq,
                "clipboard change ignored by one-shot ignore gate"
            );
            return (ClipboardCaptureOutcome::SkippedByPolicy, entry_seq);
        }

        let win_info = (self.foreground_probe)();
        if permit.policy.skips(
            win_info.app_name.as_deref(),
            win_info.app_id.as_deref(),
            win_info.window_title.as_deref(),
            &[],
            false,
        ) {
            return (ClipboardCaptureOutcome::SkippedByPolicy, entry_seq);
        }
        let static_backoff = clipboard_backoff_ms_for_window(
            win_info.app_name.as_deref(),
            win_info.app_id.as_deref(),
        );
        let quirk_backoff = self
            .gate
            .resolve_read_backoff_ms(win_info.app_name.as_deref(), win_info.app_id.as_deref());
        let app_backoff_ms = static_backoff.max(quirk_backoff);
        let remaining_backoff_ms = app_backoff_ms.saturating_sub(pre_coalesced_ms);
        if remaining_backoff_ms > 0 {
            thread::sleep(Duration::from_millis(remaining_backoff_ms));
            let after_seq = self.backend.sequence_number();
            if self.suppressor.should_ignore_sequence(after_seq) {
                return (ClipboardCaptureOutcome::SkippedByPolicy, entry_seq);
            }
            if is_clipboard_sequence_superseded(entry_seq, after_seq) {
                tracing::debug!(
                    entry_seq = ?entry_seq,
                    after_seq = ?after_seq,
                    "clipboard sequence superseded during app backoff"
                );
                return (ClipboardCaptureOutcome::RetryableFailure, entry_seq);
            }
        }

        let mut delay_saving_backed_off =
            app_backoff_ms > 0 || pre_coalesced_ms >= DELAY_SAVING_BACKOFF_MS;
        let check_confidential = permit.policy.ignore_confidential;
        let mut last_format_count = 0usize;
        let mut superseded = false;
        let mut revision = ClipboardReadRevision(entry_seq);
        let mut retrying = false;

        let captured = retry_clipboard_op(|| {
            if !self.gate.accepts(&permit) {
                return Ok(None);
            }
            // A new owner must go through source policy again on the next notification.
            if retrying
                && revision.current().is_some()
                && !revision.accepts(self.backend.sequence_number())
            {
                superseded = true;
                return Ok(None);
            }
            if retrying && self.suppressor.should_ignore_sequence(revision.current()) {
                return Ok(None);
            }
            retrying = true;
            match probe_fn(
                check_confidential,
                win_info.app_name.as_deref(),
                win_info.app_id.as_deref(),
                &mut revision,
            ) {
                NativeClipboardProbe::ConfidentialBlocked => {
                    tracing::debug!(
                        seq = ?entry_seq,
                        "clipboard change blocked by OS confidential marker"
                    );
                    Ok(None)
                }
                NativeClipboardProbe::Busy(reason) => Err(reason),
                NativeClipboardProbe::Ready {
                    formats,
                    native_formats,
                    os_confidential,
                    outcome,
                } => {
                    last_format_count = formats.len();
                    if !delay_saving_backed_off && has_delay_saving_format(&formats) {
                        delay_saving_backed_off = true;
                        thread::sleep(Duration::from_millis(DELAY_SAVING_BACKOFF_MS));
                        let after_seq = self.backend.sequence_number();
                        if self.suppressor.should_ignore_sequence(after_seq) {
                            return Ok(None);
                        }
                        if !revision.accepts(after_seq) {
                            superseded = true;
                            return Ok(None);
                        }
                        return Err("delay-saving clipboard format backoff".to_owned());
                    }
                    if !self.gate.accepts(&permit)
                        || permit.policy.skips_marker(&formats, os_confidential)
                    {
                        tracing::debug!(
                            seq = ?entry_seq,
                            format_count = formats.len(),
                            "clipboard change skipped by capture gate"
                        );
                        return Ok(None);
                    }
                    match outcome {
                        ClipboardReadOutcome::Captured(payload, hash) => {
                            if let ClipboardPayload::Files { ref paths } = payload
                                && should_skip_file_list_capture(
                                    permit.policy.capture_file_manager_files,
                                    paths.len(),
                                    win_info.app_name.as_deref(),
                                    win_info.app_id.as_deref(),
                                )
                            {
                                tracing::debug!(
                                    seq = ?entry_seq,
                                    file_count = paths.len(),
                                    "clipboard file list skipped by file-manager policy"
                                );
                                return Ok(None);
                            }
                            Ok(Some((payload, hash, native_formats)))
                        }
                        ClipboardReadOutcome::Skipped => {
                            tracing::debug!(
                                seq = ?entry_seq,
                                format_count = formats.len(),
                                "clipboard payload skipped during resolution"
                            );
                            Ok(None)
                        }
                        ClipboardReadOutcome::TransientFailure => {
                            Err("transient atomic clipboard snapshot drift".to_owned())
                        }
                        ClipboardReadOutcome::Empty => {
                            if !formats.is_empty() {
                                Err("transient empty clipboard read while formats advertised"
                                    .to_owned())
                            } else {
                                Ok(None)
                            }
                        }
                    }
                }
            }
        });

        let read_seq = revision.current();
        let (payload, hash, native_formats) = match captured {
            Ok(Some(item)) => item,
            Ok(None) => {
                return (
                    if superseded {
                        ClipboardCaptureOutcome::RetryableFailure
                    } else {
                        ClipboardCaptureOutcome::SkippedByPolicy
                    },
                    read_seq,
                );
            }
            Err(_) => {
                tracing::warn!(
                    seq = ?read_seq,
                    format_count = last_format_count,
                    "clipboard capture retries exhausted"
                );
                return (ClipboardCaptureOutcome::RetryableFailure, read_seq);
            }
        };

        self.finish_captured_clipboard_event(
            payload,
            native_formats,
            hash,
            read_seq,
            win_info,
            &permit,
        )
    }
    /// Re-checks pause/self-write state, filters private window titles, and dispatches the event.
    fn finish_captured_clipboard_event(
        &self,
        payload: ClipboardPayload,
        native_formats: Vec<CapturedNativeFormat>,
        hash: String,
        read_seq: Option<u64>,
        win_info: ActiveWindowInfo,
        permit: &CapturePermit,
    ) -> (ClipboardCaptureOutcome, Option<u64>) {
        if self.gate.is_paused()
            || self.suppressor.should_ignore_sequence(read_seq)
            || self
                .suppressor
                .should_ignore_sequence(self.backend.sequence_number())
        {
            return (ClipboardCaptureOutcome::SkippedByPolicy, read_seq);
        }
        let secondary_fp = secondary_payload_fingerprint(&payload);
        let ignored = match secondary_fp.as_deref() {
            Some(sec) => self.suppressor.should_ignore_any(&[hash.as_str(), sec]),
            None => self.suppressor.should_ignore(&hash),
        };
        if ignored {
            tracing::debug!(
                seq = ?read_seq,
                "clipboard change ignored by self-write fingerprint suppressor"
            );
            return (ClipboardCaptureOutcome::SkippedByPolicy, read_seq);
        }

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        let safe_window_title = win_info.window_title.filter(|title| {
            let private_by_name = win_info
                .app_name
                .as_deref()
                .is_some_and(|name| is_private_browser_window_title(name, Some(title)));
            let private_by_id = win_info
                .app_id
                .as_deref()
                .is_some_and(|id| is_private_browser_window_title(id, Some(title)));
            let private_generic = is_private_browser_window_title("", Some(title));
            !(private_by_name || private_by_id || private_generic)
        });

        if !self.gate.accepts(permit) {
            return (ClipboardCaptureOutcome::SkippedByPolicy, read_seq);
        }
        (self.on_event)(CapturedClipboardEvent {
            payload,
            native_formats,
            source_app_name: win_info.app_name,
            source_app_id: win_info.app_id,
            source_window_title: safe_window_title,
            captured_at_ms: now_ms,
        });
        (ClipboardCaptureOutcome::Captured, read_seq)
    }
}
