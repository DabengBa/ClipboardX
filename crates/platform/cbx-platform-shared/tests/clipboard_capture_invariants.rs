//! Property-based invariant tests and explicit counterexample regressions for cross-platform
//! clipboard capture outcomes, Win32 sequence-number reconciliation, and privacy marker semantics.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cbx_domain::{
    ActiveWindowInfo, AppConfig, ClipboardPayload, ClipboardWriteBatch, PlatformError,
};
use cbx_platform_shared::{
    CaptureGate, ClipboardBackend, ClipboardCaptureOutcome, ClipboardReadOutcome,
    ClipboardSequenceTracker, ClipboardWatchSubscription, ForegroundWindowProbe,
    NativeChangeProcessor, NativeClipboardProbe, SelfWriteSuppressor,
    WIN_FORMAT_CAN_INCLUDE_IN_HISTORY, WIN_FORMAT_CAN_UPLOAD_TO_CLOUD,
    is_forbidden_native_raw_format, is_windows_confidential_format_value, payload_hash,
    windows_emitted_confidential_markers,
};
use proptest::prelude::*;

struct StubClipboardBackend {
    seq: AtomicU64,
}

impl StubClipboardBackend {
    fn new(initial: u64) -> Self {
        Self {
            seq: AtomicU64::new(initial),
        }
    }
}

impl ClipboardBackend for StubClipboardBackend {
    fn native_png_format_name(&self) -> &'static str {
        "PNG"
    }

    fn sequence_number(&self) -> Option<u64> {
        let value = self.seq.load(Ordering::Acquire);
        (value != 0).then_some(value)
    }

    fn has_confidential_marker(&self) -> bool {
        false
    }

    fn has_deferred_word_link_object(&self) -> bool {
        false
    }

    fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
        Ok(None)
    }

    fn write_payload(
        &self,
        _payload: &ClipboardPayload,
        _suppressor: &SelfWriteSuppressor,
    ) -> Result<(), PlatformError> {
        Ok(())
    }

    fn write_batch(
        &self,
        _batch: &ClipboardWriteBatch,
        _suppressor: &SelfWriteSuppressor,
    ) -> Result<(), PlatformError> {
        Ok(())
    }

    fn clear(&self, _suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
        Ok(())
    }

    fn start_watcher(
        &self,
        _gate: CaptureGate,
        _suppressor: SelfWriteSuppressor,
        _foreground_probe: ForegroundWindowProbe,
        _on_event: cbx_domain::ClipboardEventHandler,
    ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
        Err(PlatformError::clipboard("stub".to_owned()))
    }
}

#[derive(Debug, Clone)]
enum TrackerStep {
    Capture(u64),
    Skip(u64),
    FailSame(u64),
    FailSuperseded(u64, u64),
}

fn tracker_step_strategy() -> impl Strategy<Value = TrackerStep> {
    prop_oneof![
        (1u64..100).prop_map(TrackerStep::Capture),
        (1u64..100).prop_map(TrackerStep::Skip),
        (1u64..100).prop_map(TrackerStep::FailSame),
        ((1u64..100), (1u64..100)).prop_map(|(a, b)| TrackerStep::FailSuperseded(a, b)),
    ]
}

proptest! {
    #[test]
    fn prop_sequence_tracker_settles_and_bounds_retries(
        initial_seq in prop::option::of(0u64..50),
        max_retries in 1u8..=8,
        steps in prop::collection::vec(tracker_step_strategy(), 1..40),
    ) {
        let mut tracker = ClipboardSequenceTracker::new(initial_seq, max_retries);
        prop_assert!(!tracker.should_process(None));
        prop_assert!(!tracker.should_process(Some(0)));

        for step in steps {
            match step {
                TrackerStep::Capture(seq) => {
                    tracker.record_outcome(Some(seq), Some(seq), ClipboardCaptureOutcome::Captured);
                    prop_assert_eq!(tracker.settled_seq(), Some(seq));
                    prop_assert_eq!(tracker.retry_count(), 0);
                    prop_assert!(!tracker.should_process(Some(seq)));
                }
                TrackerStep::Skip(seq) => {
                    tracker.record_outcome(Some(seq), Some(seq), ClipboardCaptureOutcome::SkippedByPolicy);
                    prop_assert_eq!(tracker.settled_seq(), Some(seq));
                    prop_assert_eq!(tracker.retry_count(), 0);
                    prop_assert!(!tracker.should_process(Some(seq)));
                }
                TrackerStep::FailSame(seq) => {
                    let prev_settled = tracker.settled_seq();
                    tracker.record_outcome(Some(seq), Some(seq), ClipboardCaptureOutcome::RetryableFailure);
                    prop_assert!(tracker.retry_count() < max_retries);
                    if prev_settled != Some(seq) && tracker.settled_seq() != Some(seq) {
                        prop_assert!(tracker.should_process(Some(seq)));
                    }
                }
                TrackerStep::FailSuperseded(obs, cur) => {
                    tracker.record_outcome(Some(obs), Some(cur), ClipboardCaptureOutcome::RetryableFailure);
                    if obs != cur {
                        prop_assert_eq!(tracker.retry_count(), 0);
                    }
                }
            }
        }
    }

    #[test]
    fn prop_windows_cloud_upload_flag_never_blocks_local_capture_while_emitted_markers_stay_complete(
        dword in any::<u32>(),
    ) {
        prop_assert!(!is_windows_confidential_format_value(
            WIN_FORMAT_CAN_UPLOAD_TO_CLOUD,
            Some(dword),
        ));
        prop_assert!(!is_windows_confidential_format_value(
            "canuploadtocloudclipboard",
            Some(dword),
        ));
        prop_assert!(is_forbidden_native_raw_format(WIN_FORMAT_CAN_UPLOAD_TO_CLOUD));
        prop_assert_eq!(
            is_windows_confidential_format_value(WIN_FORMAT_CAN_INCLUDE_IN_HISTORY, Some(dword)),
            dword == 0,
        );
        let emitted = windows_emitted_confidential_markers();
        prop_assert_eq!(emitted.len(), 4);
        prop_assert!(emitted.iter().any(|m| m.format_name == WIN_FORMAT_CAN_UPLOAD_TO_CLOUD));
        prop_assert!(emitted.iter().any(|m| m.format_name == WIN_FORMAT_CAN_INCLUDE_IN_HISTORY));
    }
}

#[test]
fn counterexample_cross_device_burst_seq_16283_to_16292_recovers_after_transient_busy() {
    let mut tracker = ClipboardSequenceTracker::new(Some(16_283), 5);
    assert!(!tracker.should_process(Some(16_283)));

    // Cross-device phone sync advances Win32 clipboard sequence by +9 (16283 -> 16292).
    assert!(tracker.should_process(Some(16_292)));

    // First attempt fails transiently (e.g. burst contention / delayed render not ready yet).
    tracker.record_outcome(
        Some(16_292),
        Some(16_292),
        ClipboardCaptureOutcome::RetryableFailure,
    );
    assert_eq!(tracker.settled_seq(), Some(16_283));
    assert_eq!(tracker.retry_count(), 1);
    assert!(tracker.should_process(Some(16_292)));

    // Watchdog picks up the unsettled sequence and captures the payload cleanly.
    tracker.record_outcome(
        Some(16_292),
        Some(16_292),
        ClipboardCaptureOutcome::Captured,
    );
    assert_eq!(tracker.settled_seq(), Some(16_292));
    assert_eq!(tracker.retry_count(), 0);
    assert!(!tracker.should_process(Some(16_292)));

    // A permanently failing sequence still settles once retries hit max_retries (no hot loop).
    for attempt in 1..=4 {
        assert!(tracker.should_process(Some(16_300)));
        tracker.record_outcome(
            Some(16_300),
            Some(16_300),
            ClipboardCaptureOutcome::RetryableFailure,
        );
        assert_eq!(tracker.retry_count(), attempt);
        assert_eq!(tracker.settled_seq(), Some(16_292));
    }
    tracker.record_outcome(
        Some(16_300),
        Some(16_300),
        ClipboardCaptureOutcome::RetryableFailure,
    );
    assert_eq!(tracker.settled_seq(), Some(16_300));
    assert!(!tracker.should_process(Some(16_300)));
}

#[test]
fn counterexample_native_processor_returns_retryable_failure_when_busy_and_captured_on_recovery() {
    let backend = Arc::new(StubClipboardBackend::new(16_292));
    let gate = CaptureGate::from_config(&AppConfig::default());
    let suppressor = SelfWriteSuppressor::new();
    let foreground: ForegroundWindowProbe = Arc::new(ActiveWindowInfo::default);
    let captured_texts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured_texts);

    let processor = NativeChangeProcessor::new(
        backend,
        gate.clone(),
        suppressor,
        foreground,
        Box::new(move |ev| {
            if let ClipboardPayload::Text { plain } = ev.payload
                && let Ok(mut guard) = captured_clone.lock()
            {
                guard.push(plain);
            }
        }),
    );

    let busy_outcome = processor.process_change(0, |_, _, _| {
        NativeClipboardProbe::Busy("contended".to_owned())
    });
    assert_eq!(busy_outcome, ClipboardCaptureOutcome::RetryableFailure);

    let payload = ClipboardPayload::Text {
        plain: "phone_new".to_owned(),
    };
    let hash = payload_hash(&payload);
    let ok_outcome = processor.process_change(0, |_, _, _| NativeClipboardProbe::Ready {
        formats: vec!["CF_UNICODETEXT".to_owned()],
        native_formats: Vec::new(),
        os_confidential: false,
        outcome: ClipboardReadOutcome::Captured(payload.clone(), hash.clone()),
    });
    assert_eq!(ok_outcome, ClipboardCaptureOutcome::Captured);
    assert_eq!(
        captured_texts.lock().map(|g| g.clone()).unwrap_or_default(),
        vec!["phone_new".to_owned()]
    );

    gate.pause_indefinitely();
    let paused_outcome = processor.process_change(0, |_, _, _| NativeClipboardProbe::Ready {
        formats: vec!["CF_UNICODETEXT".to_owned()],
        native_formats: Vec::new(),
        os_confidential: false,
        outcome: ClipboardReadOutcome::Captured(payload.clone(), hash.clone()),
    });
    assert_eq!(paused_outcome, ClipboardCaptureOutcome::SkippedByPolicy);
}

#[test]
fn counterexample_processor_tracked_entry_seq_settles_actually_read_sequence_not_stale_observed() {
    // Sequence advances between the caller's pre-read observation and the processor entry.
    let backend = Arc::new(StubClipboardBackend::new(21));
    let gate = CaptureGate::from_config(&AppConfig::default());
    let suppressor = SelfWriteSuppressor::new();
    let foreground: ForegroundWindowProbe = Arc::new(ActiveWindowInfo::default);
    let processor =
        NativeChangeProcessor::new(backend, gate, suppressor, foreground, Box::new(|_| {}));

    // Caller observed 20 (stale); processor actually reads 21.
    let observed = Some(20u64);
    let (outcome, read_seq) =
        processor.process_change_tracked(0, |_, _, _, _| NativeClipboardProbe::Ready {
            formats: vec!["CF_UNICODETEXT".to_owned()],
            native_formats: Vec::new(),
            os_confidential: false,
            outcome: ClipboardReadOutcome::Captured(
                ClipboardPayload::Text {
                    plain: "newer-than-observed".to_owned(),
                },
                payload_hash(&ClipboardPayload::Text {
                    plain: "newer-than-observed".to_owned(),
                }),
            ),
        });
    assert_eq!(outcome, ClipboardCaptureOutcome::Captured);
    assert_eq!(read_seq, Some(21));
    assert!(read_seq != observed);

    let mut tracker = ClipboardSequenceTracker::new(Some(19), 3);
    // Settling only on the stale `observed` would leave 21 unsettled and let the watchdog
    // re-dispatch an already-captured sequence.
    tracker.record_outcome(observed, read_seq, outcome);
    assert_eq!(tracker.settled_seq(), observed);
    assert!(
        tracker.should_process(Some(21)),
        "stale observed settlement leaves the actually-read sequence unsettled"
    );

    // Settling on the tracked sequence consumed closes the gap and prevents re-dispatch.
    let mut fixed = ClipboardSequenceTracker::new(Some(19), 3);
    fixed.record_outcome(read_seq, read_seq, outcome);
    assert_eq!(fixed.settled_seq(), Some(21));
    assert!(
        !fixed.should_process(Some(21)),
        "watchdog must not re-dispatch a sequence already consumed"
    );

    // An observed None with a newer latest must not settle latest on success either.
    let mut none_observed = ClipboardSequenceTracker::new(Some(30), 3);
    none_observed.record_outcome(None, Some(31), ClipboardCaptureOutcome::Captured);
    assert_eq!(none_observed.settled_seq(), Some(30));
    assert!(none_observed.should_process(Some(31)));
}

#[test]
fn privacy_gates_stop_synthetic_image_materialization_and_delivery() {
    let mut config = AppConfig::default();
    config.portable.app_blacklist = vec!["V01-Blocked-App".to_owned()];
    config.portable.ignore_private_browsing = true;
    config.portable.ignore_confidential_clipboard = true;
    let Some((png_bytes, _, _)) =
        cbx_platform_shared::encode_rgba8_to_png(1, 1, vec![1, 2, 3, 255])
    else {
        panic!("synthetic image fixture must encode");
    };
    let payload = ClipboardPayload::Image {
        png_bytes,
        width: 1,
        height: 1,
    };
    for scenario in [
        "paused",
        "private",
        "source",
        "once",
        "confidential",
        "override",
        "public",
    ] {
        config.portable.ignore_confidential_clipboard = scenario != "override";
        let gate = CaptureGate::from_config(&config);
        if scenario == "paused" {
            gate.pause_indefinitely();
        }
        if scenario == "once" {
            gate.ignore_next_once();
        }
        let foreground = match scenario {
            "private" => ActiveWindowInfo {
                app_name: Some("Google Chrome".to_owned()),
                window_title: Some("New Tab - Google Chrome (Incognito)".to_owned()),
                ..Default::default()
            },
            "source" => ActiveWindowInfo {
                app_name: Some("V01-Blocked-App".to_owned()),
                ..Default::default()
            },
            _ => ActiveWindowInfo::default(),
        };
        let deliveries = Arc::new(AtomicU64::new(0));
        let delivered = Arc::clone(&deliveries);
        let processor = NativeChangeProcessor::new(
            Arc::new(StubClipboardBackend::new(1)),
            gate.clone(),
            SelfWriteSuppressor::new(),
            Arc::new(move || foreground.clone()),
            Box::new(move |event| {
                assert!(matches!(event.payload, ClipboardPayload::Image { .. }));
                delivered.fetch_add(1, Ordering::Relaxed);
            }),
        );
        let mut reads = 0;
        let marked = matches!(scenario, "confidential" | "override");
        let mut probe = |check_confidential: bool, _: Option<&str>, _: Option<&str>| {
            if check_confidential && marked {
                return NativeClipboardProbe::ConfidentialBlocked;
            }
            reads += 1;
            NativeClipboardProbe::Ready {
                formats: vec!["image/png".to_owned()],
                native_formats: Vec::new(),
                os_confidential: marked,
                outcome: ClipboardReadOutcome::Captured(payload.clone(), payload_hash(&payload)),
            }
        };
        let outcome = processor.process_change(0, &mut probe);
        let allowed = matches!(scenario, "override" | "public");
        assert_eq!(reads, u64::from(allowed), "{scenario}");
        assert_eq!(
            deliveries.load(Ordering::Relaxed),
            u64::from(allowed),
            "{scenario}"
        );
        assert_eq!(
            outcome,
            if allowed {
                ClipboardCaptureOutcome::Captured
            } else {
                ClipboardCaptureOutcome::SkippedByPolicy
            },
            "{scenario}"
        );
        assert!(!gate.is_ignore_next_once_armed());
    }
}

#[test]
fn paused_change_settles_without_reading_or_replaying_on_resume() {
    let backend = Arc::new(StubClipboardBackend::new(42));
    let gate = CaptureGate::from_config(&AppConfig::default());
    gate.pause_indefinitely();
    let processor = NativeChangeProcessor::new(
        backend.clone(),
        gate.clone(),
        SelfWriteSuppressor::new(),
        Arc::new(ActiveWindowInfo::default),
        Box::new(|_| {}),
    );
    let mut tracker = ClipboardSequenceTracker::new(Some(41), 3);
    let mut probes = 0;
    let (outcome, observed) = processor.process_change_tracked(0, |_, _, _, _| {
        probes += 1;
        NativeClipboardProbe::ConfidentialBlocked
    });
    tracker.record_outcome(observed, backend.sequence_number(), outcome);
    gate.resume();
    assert_eq!(probes, 0);
    assert_eq!(outcome, ClipboardCaptureOutcome::SkippedByPolicy);
    assert!(!tracker.should_process(backend.sequence_number()));
    backend.seq.store(43, Ordering::Release);
    assert!(tracker.should_process(backend.sequence_number()));
}

#[test]
fn busy_retry_must_not_deliver_new_clipboard_under_previous_source() {
    let backend = Arc::new(StubClipboardBackend::new(42));
    let delivered = Arc::new(AtomicU64::new(0));
    let counter = delivered.clone();
    let processor = NativeChangeProcessor::new(
        backend.clone(),
        CaptureGate::from_config(&AppConfig::default()),
        SelfWriteSuppressor::new(),
        Arc::new(ActiveWindowInfo::default),
        Box::new(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        }),
    );
    let mut probes = 0;
    let (outcome, observed) = processor.process_change_tracked(0, |_, _, _, _| {
        probes += 1;
        if probes == 1 {
            backend.seq.store(43, Ordering::Release);
            return NativeClipboardProbe::Busy("busy".into());
        }
        let payload = ClipboardPayload::Text {
            plain: "new owner".into(),
        };
        NativeClipboardProbe::Ready {
            formats: vec!["CF_UNICODETEXT".into()],
            native_formats: Vec::new(),
            os_confidential: false,
            outcome: ClipboardReadOutcome::Captured(payload.clone(), payload_hash(&payload)),
        }
    });
    assert_eq!(delivered.load(Ordering::Relaxed), 0);
    assert_eq!(probes, 1);
    assert_eq!(
        (outcome, observed),
        (ClipboardCaptureOutcome::RetryableFailure, Some(42))
    );
}

#[test]
fn delayed_render_settles_once_and_leaves_the_next_owner_pending() {
    let backend = Arc::new(StubClipboardBackend::new(42));
    let delivered = Arc::new(AtomicU64::new(0));
    let counter = delivered.clone();
    let processor = NativeChangeProcessor::new(
        backend.clone(),
        CaptureGate::from_config(&AppConfig::default()),
        SelfWriteSuppressor::new(),
        Arc::new(|| ActiveWindowInfo {
            app_name: Some("rdpclip.exe".into()),
            ..Default::default()
        }),
        Box::new(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        }),
    );
    let mut tracker = ClipboardSequenceTracker::new(Some(42), 3);
    for (initial, rendered, latest, expected) in [
        (42, 51, 51, 1),
        (51, 51, 51, 1),
        (51, 52, 53, 2),
        (53, 53, 53, 3),
    ] {
        let before = delivered.load(Ordering::Relaxed);
        let outcome = tracker.process_notification(&processor, 90, |_, _, _, revision| {
            assert_eq!(revision.current(), Some(initial));
            assert!(revision.accepts(Some(initial)));
            assert!(!revision.accepts(None));
            assert!(!revision.accepts(Some(initial + 1)));
            revision.observe_locked(Some(rendered));
            backend.seq.store(latest, Ordering::Release);
            let payload = ClipboardPayload::Text {
                plain: "same template".into(),
            };
            NativeClipboardProbe::Ready {
                formats: vec!["CF_UNICODETEXT".into()],
                native_formats: Vec::new(),
                os_confidential: false,
                outcome: ClipboardReadOutcome::Captured(payload.clone(), payload_hash(&payload)),
            }
        });
        assert_eq!(delivered.load(Ordering::Relaxed), expected);
        assert_eq!(
            outcome == ClipboardCaptureOutcome::Captured,
            before != expected
        );
        assert_eq!(tracker.settled_seq(), Some(rendered));
        assert_eq!(tracker.should_process(Some(latest)), latest != rendered);
    }
}
