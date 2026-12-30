use super::*;
use cbx_domain::CapturedClipboardEvent;

#[test]
fn retry_backoff_and_deferred_image_helpers_behave_accurately() {
    let mut calls = 0usize;
    let ok = retry_clipboard_op_with(
        CLIPBOARD_LOCK_MAX_ATTEMPTS,
        Duration::ZERO,
        || {
            calls += 1;
            if calls < 3 { Err("busy") } else { Ok("ready") }
        },
        |_| {},
    );
    assert_eq!(ok, Ok("ready"));
    assert_eq!(calls, 3);

    assert_eq!(next_watcher_backoff_ms(0), 250);
    assert_eq!(next_watcher_backoff_ms(1), 500);
    assert_eq!(next_watcher_backoff_ms(2), 1_000);
    assert_eq!(next_watcher_backoff_ms(3), 2_000);

    assert_eq!(clipboard_backoff_ms_for_window(Some("mstsc.exe"), None), 80);
    assert!(is_clipboard_sequence_superseded(Some(10), Some(11)));
    assert!(!is_clipboard_sequence_superseded(Some(10), Some(10)));
    assert!(should_skip_deferred_image_read(
        false,
        &["Link Source".to_owned(), "ObjectLink".to_owned()]
    ));
    assert!(!should_skip_deferred_image_read(
        false,
        &["Adobe Photoshop Image".to_owned()]
    ));
    assert!(is_forbidden_native_raw_format("Adobe Photoshop Image"));
}

#[test]
fn counterexample_file_manager_copies_capture_bounded_files_by_default_and_respect_gate_opt_out() {
    let raw_fm = RawClipboardData {
        formats: vec!["CF_HDROP".to_owned()],
        files: vec![
            r"C:\Temp\report.pdf".to_owned(),
            r"C:\Temp\diagram.png".to_owned(),
        ],
        ..RawClipboardData::default()
    };
    let fm_out = classify_raw_clipboard_data(raw_fm, Some("explorer.exe"), None, || None, || None);
    assert!(matches!(
        fm_out,
        ClipboardReadOutcome::Captured(ClipboardPayload::Files { ref paths }, _)
            if paths.len() == 2
    ));

    let oversized_fm = RawClipboardData {
        formats: vec!["CF_HDROP".to_owned()],
        files: (0..=cbx_domain::AppConfig::MAX_CAPTURED_FILE_LIST_ENTRIES)
            .map(|idx| format!(r"C:\Temp\batch_{idx}.txt"))
            .collect(),
        ..RawClipboardData::default()
    };
    assert_eq!(
        classify_raw_clipboard_data(oversized_fm, Some("Finder"), None, || None, || None),
        ClipboardReadOutcome::Skipped
    );

    let raw_html = RawClipboardData {
        formats: vec!["HTML Format".to_owned()],
        html: Some("<div>Pure <b>HTML</b> Copy</div>".to_owned()),
        ..RawClipboardData::default()
    };
    let out = classify_raw_clipboard_data(raw_html, Some("Feishu"), None, || None, || None);
    assert!(matches!(
        out,
        ClipboardReadOutcome::Captured(ClipboardPayload::RichText { ref plain, .. }, _)
            if plain == "Pure HTML Copy"
    ));
}

#[test]
fn property_file_list_capture_gate_enforces_count_bounds_and_file_manager_toggle() {
    let max_entries = cbx_domain::AppConfig::MAX_CAPTURED_FILE_LIST_ENTRIES;
    for capture_enabled in [false, true] {
        for &(app_name, app_id, is_fm) in &[
            (Some("explorer.exe"), None, true),
            (Some("Finder"), Some("com.apple.finder"), true),
            (Some("Files"), Some("org.gnome.Nautilus"), true),
            (Some("Code.exe"), None, false),
            (None, None, false),
        ] {
            for count in [0_usize, 1, 8, max_entries, max_entries + 1, 512] {
                let skipped =
                    should_skip_file_list_capture(capture_enabled, count, app_name, app_id);
                let expected_skip =
                    count == 0 || count > max_entries || (!capture_enabled && is_fm);
                assert_eq!(skipped, expected_skip);
            }
        }
    }
}

#[test]
fn default_batch_methods_and_change_processor_propagate_native_formats() {
    use std::sync::Mutex;

    use cbx_domain::{AppConfig, OsKind};

    #[derive(Default)]
    struct MockClip(Mutex<Option<ClipboardPayload>>);

    impl ClipboardBackend for MockClip {
        fn sequence_number(&self) -> Option<u64> {
            Some(42)
        }
        fn has_confidential_marker(&self) -> bool {
            false
        }
        fn native_png_format_name(&self) -> &'static str {
            "PNG"
        }
        fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
            Ok(self.0.lock().ok().and_then(|g| g.clone()))
        }
        fn write_payload(
            &self,
            payload: &ClipboardPayload,
            _suppressor: &SelfWriteSuppressor,
        ) -> Result<(), PlatformError> {
            if let Ok(mut g) = self.0.lock() {
                *g = Some(payload.clone());
            }
            Ok(())
        }
        fn clear(&self, _suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
            if let Ok(mut g) = self.0.lock() {
                *g = None;
            }
            Ok(())
        }
        fn start_watcher(
            &self,
            _gate: CaptureGate,
            _suppressor: SelfWriteSuppressor,
            _foreground_probe: ForegroundWindowProbe,
            _on_event: ClipboardEventHandler,
        ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
            Err(PlatformError::unsupported("mock".to_owned()))
        }
    }

    let backend = Arc::new(MockClip::default());
    let sup = SelfWriteSuppressor::new();
    let batch = ClipboardWriteBatch::with_native_formats(
        ClipboardPayload::Text {
            plain: "A1\tB1".to_owned(),
        },
        vec![CapturedNativeFormat {
            os_kind: OsKind::Windows,
            format_name: "Biff12".to_owned(),
            bytes: vec![0xB1, 0xFF],
        }],
    );
    assert_eq!(backend.write_batch(&batch, &sup), Ok(()));
    assert_eq!(
        backend.read_batch_snapshot(),
        Ok(Some(ClipboardWriteBatch::primary_only(
            batch.primary.clone()
        )))
    );

    let events: Arc<Mutex<Vec<CapturedClipboardEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_sink = Arc::clone(&events);
    let processor = NativeChangeProcessor::new(
        backend,
        CaptureGate::from_config(&AppConfig::default()),
        SelfWriteSuppressor::new(),
        Arc::new(|| ActiveWindowInfo {
            app_name: Some("EXCEL.EXE".to_owned()),
            app_id: None,
            window_title: None,
        }),
        Box::new(move |ev| {
            if let Ok(mut guard) = events_sink.lock() {
                guard.push(ev);
            }
        }),
    );

    processor.process_change(0, |_, _, _| {
        let payload = ClipboardPayload::Text {
            plain: "A1\tB1".to_owned(),
        };
        let hash = payload_hash(&payload);
        NativeClipboardProbe::Ready {
            formats: vec!["CF_UNICODETEXT".to_owned(), "Biff12".to_owned()],
            native_formats: vec![CapturedNativeFormat {
                os_kind: OsKind::Windows,
                format_name: "Biff12".to_owned(),
                bytes: vec![0x01, 0x02, 0x03],
            }],
            os_confidential: false,
            outcome: ClipboardReadOutcome::Captured(payload, hash),
        }
    });

    let captured = events.lock().map(|g| g.clone()).unwrap_or_default();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].native_formats.len(), 1);
    assert_eq!(captured[0].native_formats[0].format_name, "Biff12");
    assert_eq!(captured[0].native_formats[0].bytes, vec![0x01, 0x02, 0x03]);
}

#[test]
fn counterexample_photoshop_and_illustrator_image_selections_are_captured_not_skipped() {
    let Some((png_bytes, w, h)) = encode_rgba8_to_png(2, 2, [255u8, 0, 128, 180].repeat(4)) else {
        return;
    };

    // 1. Photoshop selection with native PNG + "Adobe Photoshop Image" + "8BPS" (no text).
    let raw_ps_png = RawClipboardData {
        formats: vec![
            "Adobe Photoshop Image".to_owned(),
            "8BPS".to_owned(),
            "PNG".to_owned(),
        ],
        has_image: true,
        native_png: Some(png_bytes.clone()),
        ..RawClipboardData::default()
    };
    assert!(matches!(
        classify_raw_clipboard_data(raw_ps_png, Some("Photoshop.exe"), None, || None, || None),
        ClipboardReadOutcome::Captured(ClipboardPayload::Image { width, height, .. }, _)
            if (width, height) == (w, h)
    ));

    // 2. Photoshop / Illustrator selection exposing only CF_DIB / TIFF fallback without PNG.
    let fb_png = png_bytes.clone();
    let raw_ps_dib = RawClipboardData {
        formats: vec!["8BPS".to_owned(), "CF_DIB".to_owned()],
        has_image: true,
        native_png: None,
        ..RawClipboardData::default()
    };
    assert!(matches!(
        classify_raw_clipboard_data(
            raw_ps_dib,
            Some("Photoshop.exe"),
            None,
            || None,
            move || Some((fb_png, w, h)),
        ),
        ClipboardReadOutcome::Captured(ClipboardPayload::Image { width, height, .. }, _)
            if (width, height) == (w, h)
    ));
}

#[test]
fn property_word_link_and_design_text_skip_fallback_raster_while_pure_images_succeed() {
    let Some((png_bytes, w, h)) = encode_rgba8_to_png(1, 1, vec![10, 20, 30, 255]) else {
        return;
    };

    for has_word_link in [false, true] {
        for has_design_fmt in [false, true] {
            for has_text in [false, true] {
                let mut formats = vec!["CF_DIB".to_owned()];
                if has_word_link {
                    formats.push("Link Source".to_owned());
                    formats.push("ObjectLink".to_owned());
                }
                if has_design_fmt {
                    formats.push("AICB".to_owned());
                }
                let fallback_invoked = Arc::new(AtomicBool::new(false));
                let flag = Arc::clone(&fallback_invoked);
                let fb = png_bytes.clone();
                let raw = RawClipboardData {
                    formats,
                    plain_text: has_text.then(|| "Design paragraph".to_owned()),
                    has_image: true,
                    native_png: None,
                    ..RawClipboardData::default()
                };
                let out = classify_raw_clipboard_data(
                    raw,
                    Some("DesignSuite"),
                    None,
                    || None,
                    move || {
                        flag.store(true, Ordering::Release);
                        Some((fb, w, h))
                    },
                );
                if has_word_link || (has_design_fmt && has_text) {
                    assert!(
                        !fallback_invoked.load(Ordering::Acquire),
                        "fallback rasterization must be skipped when word_link={has_word_link}, design={has_design_fmt}, text={has_text}"
                    );
                } else if !has_text {
                    assert!(matches!(
                        out,
                        ClipboardReadOutcome::Captured(ClipboardPayload::Image { .. }, _)
                    ));
                }
            }
        }
    }
}

#[test]
fn counterexample_x11_dual_channel_image_batch_suppresses_staged_temp_png_file_echo() {
    struct SequenceLessX11Mock;
    impl ClipboardBackend for SequenceLessX11Mock {
        fn sequence_number(&self) -> Option<u64> {
            None
        }
        fn has_confidential_marker(&self) -> bool {
            false
        }
        fn native_png_format_name(&self) -> &'static str {
            "image/png"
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
        fn clear(&self, _suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
            Ok(())
        }
        fn start_watcher(
            &self,
            _gate: CaptureGate,
            _suppressor: SelfWriteSuppressor,
            _foreground_probe: ForegroundWindowProbe,
            _on_event: ClipboardEventHandler,
        ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
            Err(PlatformError::unsupported("mock".to_owned()))
        }
    }

    let Some((png_bytes, w, h)) = encode_rgba8_to_png(2, 2, vec![255; 16]) else {
        return;
    };
    let staged_path = "/tmp/clipboardx_staging/clip_0042.png".to_owned();
    let batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
        png_bytes: png_bytes.clone(),
        width: w,
        height: h,
    })
    .with_staged_file_paths(vec![staged_path.clone()]);
    let suppressor = SelfWriteSuppressor::default();
    let backend = SequenceLessX11Mock;

    assert!(execute_suppressed_write_batch(&backend, &batch, &suppressor, || Ok(())).is_ok());

    // Simulate X11 watcher reading back both `image/png` and `text/uri-list` while `xterm` is
    // focused (not an IM chat app), so the classifier yields `ClipboardPayload::Files`.
    let raw = RawClipboardData {
        formats: vec!["image/png".to_owned(), "text/uri-list".to_owned()],
        files: vec![staged_path],
        native_png: Some(png_bytes),
        has_image: true,
        ..RawClipboardData::default()
    };
    let outcome = classify_raw_clipboard_data(raw, Some("xterm"), Some("xterm"), || None, || None);
    let read_back_hash = match outcome {
        ClipboardReadOutcome::Captured(ClipboardPayload::Files { .. }, hash) => Some(hash),
        _ => None,
    };
    assert!(
        read_back_hash
            .as_deref()
            .is_some_and(|h| suppressor.should_ignore(h)),
        "staged temp PNG file list read back from our own dual-channel X11 write must be suppressed"
    );
}

#[test]
fn counterexample_internal_paste_staging_files_are_permanently_immune_from_recapture() {
    let staging_paths = [
        "/home/alice/.local/share/clipboardx/paste_staging/clipboardx-0123456789abcdef.png",
        r"C:\Users\alice\AppData\Roaming\ClipboardX\paste_staging\clipboardx-fedcba9876543210.png",
        "file:///home/alice/.local/share/clipboardx/paste_staging/clipboardx-0123456789abcdef.png",
    ];
    for path in staging_paths {
        assert!(is_internal_paste_staging_path(path));
        let raw = RawClipboardData {
            formats: vec!["image/png".to_owned(), "text/uri-list".to_owned()],
            files: vec![path.to_owned()],
            has_image: true,
            ..RawClipboardData::default()
        };
        assert!(matches!(
            classify_raw_clipboard_data(raw, Some("nautilus"), Some("nautilus"), || None, || None),
            ClipboardReadOutcome::Skipped
        ));
    }

    // Ordinary user PNG files outside `paste_staging/clipboardx-<16-hex>.png` remain capturable.
    assert!(!is_internal_paste_staging_path(
        "/home/alice/Pictures/clipboardx-0123456789abcdef.png"
    ));
    assert!(!is_internal_paste_staging_path(
        "/home/alice/paste_staging/vacation.png"
    ));
}

#[test]
fn property_suppressed_write_batch_covers_primary_and_staged_file_representations() {
    const SAMPLE_PATHS: &[&str] = &[
        "/tmp/cbx/clip 1.png",
        r"/tmp/cbx/a\b.png",
        "/home/user/.cache/clipboardx/paste_staging/shot_99.png",
        "file:///tmp/cbx/pre_encoded%20img.png",
    ];

    for (idx, &sample_path) in SAMPLE_PATHS.iter().enumerate() {
        let batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
            png_bytes: vec![0x89, b'P', b'N', b'G', idx as u8],
            width: 4,
            height: 4,
        })
        .with_staged_file_paths(vec![sample_path.to_owned()]);
        let fps = collect_batch_suppression_fingerprints(&batch);
        let primary_fp = payload_hash(&batch.primary);
        assert!(fps.contains(&primary_fp));

        let uri_list = encode_uri_list_paths(&batch.staged_file_paths);
        let parsed_paths = parse_uri_list_paths(&uri_list);
        let files_fp = payload_hash(&ClipboardPayload::Files {
            paths: parsed_paths,
        });
        assert!(
            fps.contains(&files_fp),
            "missing URI-roundtripped Files fingerprint for staged path {sample_path}"
        );
    }
}

struct NoopClip;
impl ClipboardBackend for NoopClip {
    fn sequence_number(&self) -> Option<u64> {
        Some(100)
    }
    fn has_confidential_marker(&self) -> bool {
        false
    }
    fn native_png_format_name(&self) -> &'static str {
        "PNG"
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
    fn clear(&self, _suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
        Ok(())
    }
    fn start_watcher(
        &self,
        _gate: CaptureGate,
        _suppressor: SelfWriteSuppressor,
        _foreground_probe: ForegroundWindowProbe,
        _on_event: ClipboardEventHandler,
    ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
        Err(PlatformError::unsupported("mock".to_owned()))
    }
}

#[test]
fn counterexample_native_change_processor_forwards_safe_window_title_and_strips_private_browsing_title()
 {
    use std::sync::Mutex;

    use cbx_domain::AppConfig;

    for (app, raw_title, expected_forwarded) in [
        (
            "chrome.exe",
            "Issue #12 · ClipboardX - Google Chrome",
            Some("Issue #12 · ClipboardX - Google Chrome"),
        ),
        (
            "msedge.exe",
            "Bank Portal - InPrivate - Microsoft Edge",
            None,
        ),
        (
            "chrome.exe",
            "Private Search - Incognito - Google Chrome",
            None,
        ),
        (
            "firefox.exe",
            "Account Page - 隐私浏览 - Mozilla Firefox",
            None,
        ),
    ] {
        let backend = Arc::new(NoopClip);
        let events: Arc<Mutex<Vec<CapturedClipboardEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sink = Arc::clone(&events);
        let mut cfg = AppConfig::default();
        cfg.portable.ignore_private_browsing = false;
        let app_owned = app.to_owned();
        let title_owned = raw_title.to_owned();
        let processor = NativeChangeProcessor::new(
            backend,
            CaptureGate::from_config(&cfg),
            SelfWriteSuppressor::new(),
            Arc::new(move || ActiveWindowInfo {
                app_name: Some(app_owned.clone()),
                app_id: None,
                window_title: Some(title_owned.clone()),
            }),
            Box::new(move |ev| {
                if let Ok(mut guard) = events_sink.lock() {
                    guard.push(ev);
                }
            }),
        );
        processor.process_change(0, |_, _, _| {
            let payload = ClipboardPayload::Text {
                plain: "ordinary text".to_owned(),
            };
            let hash = payload_hash(&payload);
            NativeClipboardProbe::Ready {
                formats: vec!["CF_UNICODETEXT".to_owned()],
                native_formats: Vec::new(),
                os_confidential: false,
                outcome: ClipboardReadOutcome::Captured(payload, hash),
            }
        });
        let captured = events.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(captured.len(), 1);
        assert_eq!(
            captured[0].source_window_title.as_deref(),
            expected_forwarded,
            "unexpected forwarded window title for app={app} raw={raw_title}"
        );
    }
}

fn private_browser_capture(gate: CaptureGate, browser: &'static str) -> NativeChangeProcessor {
    NativeChangeProcessor::new(
        Arc::new(NoopClip),
        gate,
        SelfWriteSuppressor::new(),
        Arc::new(move || ActiveWindowInfo {
            app_name: Some(browser.to_owned()),
            app_id: None,
            window_title: Some("Synthetic - Incognito - InPrivate".to_owned()),
        }),
        Box::new(|event| assert!(event.source_window_title.is_none())),
    )
}

fn ordinary_probe() -> NativeClipboardProbe {
    let payload = ClipboardPayload::Text {
        plain: "ordinary text".to_owned(),
    };
    let hash = payload_hash(&payload);
    NativeClipboardProbe::Ready {
        formats: vec!["CF_UNICODETEXT".to_owned()],
        native_formats: Vec::new(),
        os_confidential: false,
        outcome: ClipboardReadOutcome::Captured(payload, hash),
    }
}

#[test]
fn capture_policy_change_during_probe_revokes_unchecked_payload() {
    let mut config = cbx_domain::AppConfig::default();
    config.portable.ignore_private_browsing = false;
    config.portable.ignore_confidential_clipboard = false;
    let gate = CaptureGate::from_config(&config);
    let processor = private_browser_capture(gate.clone(), "chrome.exe");
    let outcome = processor.process_change(0, |check, _, _| {
        assert!(!check);
        config.portable.ignore_confidential_clipboard = true;
        gate.update_from_config(&config);
        ordinary_probe()
    });
    assert_eq!(outcome, ClipboardCaptureOutcome::SkippedByPolicy);
    assert_eq!(
        processor.process_change(0, |check, _, _| {
            assert!(check);
            NativeClipboardProbe::ConfidentialBlocked
        }),
        ClipboardCaptureOutcome::SkippedByPolicy
    );
}

#[test]
fn capture_policy_rejects_reopened_privacy_window() {
    let mut config = cbx_domain::AppConfig::default();
    config.portable.ignore_private_browsing = false;
    let gate = CaptureGate::from_config(&config);
    let processor = private_browser_capture(gate.clone(), "msedge.exe");
    let outcome = processor.process_change(0, |_, _, _| {
        config.portable.ignore_private_browsing = true;
        gate.update_from_config(&config);
        config.portable.ignore_private_browsing = false;
        gate.update_from_config(&config);
        ordinary_probe()
    });
    assert_eq!(outcome, ClipboardCaptureOutcome::SkippedByPolicy);
}

#[test]
fn capture_policy_hot_reload_respects_both_switches_and_redacts_titles() {
    for browser in ["msedge.exe", "chrome.exe"] {
        let mut config = cbx_domain::AppConfig::default();
        let gate = CaptureGate::from_config(&config);
        let processor = private_browser_capture(gate.clone(), browser);
        for private in [true, false, true] {
            for confidential in [true, false] {
                config.portable.ignore_private_browsing = private;
                config.portable.ignore_confidential_clipboard = confidential;
                gate.update_from_config(&config);
                for marked in [true, false] {
                    let result = processor.process_change(0, |check, _, _| {
                        assert!(!private);
                        assert_eq!(check, confidential);
                        gate.update_from_config(&config);
                        if check && marked {
                            NativeClipboardProbe::ConfidentialBlocked
                        } else {
                            ordinary_probe()
                        }
                    });
                    let expected = if private || (confidential && marked) {
                        ClipboardCaptureOutcome::SkippedByPolicy
                    } else {
                        ClipboardCaptureOutcome::Captured
                    };
                    assert_eq!(result, expected);
                }
            }
        }
    }
}

#[test]
fn capture_policy_change_stops_busy_retries_before_reading_again() {
    let mut config = cbx_domain::AppConfig::default();
    config.portable.ignore_private_browsing = false;
    let gate = CaptureGate::from_config(&config);
    let processor = private_browser_capture(gate.clone(), "chrome.exe");
    let mut attempts = 0;
    let result = processor.process_change(0, |_, _, _| {
        attempts += 1;
        if attempts == 1 {
            config.portable.app_blacklist.push("chrome.exe".to_owned());
            gate.update_from_config(&config);
            return NativeClipboardProbe::Busy("fixture".to_owned());
        }
        ordinary_probe()
    });
    assert_eq!(result, ClipboardCaptureOutcome::SkippedByPolicy);
    assert_eq!(attempts, 1);
}

#[test]
fn capture_policy_pause_and_resume_during_probe_discards_pre_pause_result() {
    let mut config = cbx_domain::AppConfig::default();
    config.portable.ignore_private_browsing = false;
    let gate = CaptureGate::from_config(&config);
    let processor = private_browser_capture(gate.clone(), "msedge.exe");
    let result = processor.process_change(0, |_, _, _| {
        gate.pause_indefinitely();
        gate.resume();
        ordinary_probe()
    });
    assert_eq!(result, ClipboardCaptureOutcome::SkippedByPolicy);
    assert_eq!(
        processor.process_change(0, |_, _, _| ordinary_probe()),
        ClipboardCaptureOutcome::Captured
    );
}
