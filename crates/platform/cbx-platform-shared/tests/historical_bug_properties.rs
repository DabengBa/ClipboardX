//! Property-based invariant tests and explicit counterexample regression tests converting
//! historical cross-platform clipboard, URI encoding, self-write echo suppression, design-app
//! format filtering, privacy marker symmetry, and audio cue throttle bugs into permanent gates.

use std::collections::BTreeSet;
use std::time::Duration;

use cbx_model::{ClipboardPayload, ClipboardWriteBatch};
use cbx_platform_shared::{
    AUDIO_CUE_COOLDOWN_MS, AudioCueThrottle, CaptureGate, ClipboardBackend, ClipboardReadOutcome,
    ClipboardWatchSubscription, FALLBACK_FINGERPRINT_TTL, ForegroundWindowProbe,
    MACOS_FILE_URL_PASTEBOARD_TYPES, MACOS_HTML_PASTEBOARD_TYPES,
    MACOS_LEGACY_FILENAMES_PASTEBOARD_TYPES, MACOS_PLAIN_TEXT_PASTEBOARD_TYPES,
    MACOS_PNG_PASTEBOARD_TYPES, MACOS_RTF_PASTEBOARD_TYPES, MACOS_TIFF_PASTEBOARD_TYPES,
    MAX_CLIP_TEXT_BYTES, MacosBoundedReadOutcome, SEQUENCE_SUPPRESS_TTL, SelfWriteSuppressor,
    WaylandWatchStreamTracker, X11_INCR_CHUNK_IDLE_TIMEOUT, X11_INCR_READ_TOTAL_TIMEOUT,
    X11_INCR_WRITE_CHUNK_BYTES, X11IncrReadAccumulator, X11IncrReadClock, X11IncrReadStep,
    X11IncrWriteTable, X11IncrWriteTransfer, batch_fallback_suppression_ttl,
    collect_batch_suppression_fingerprints, collect_wayland_probe_mimes,
    encode_gnome_copied_files_paths, encode_local_path_to_file_uri, encode_rgba8_to_png,
    encode_uri_list_paths, extract_visible_text_from_html, is_forbidden_native_raw_format,
    is_heavy_deferred_design_format, is_linux_confidential_target_name,
    is_macos_confidential_pasteboard_type, is_macos_nsstring_within_byte_budget,
    is_windows_confidential_format_value, is_windows_style_file_path, is_x11_selection_owner_torn,
    linux_x11_emitted_confidential_markers, macos_emitted_confidential_markers,
    mime_matches_target, normalize_html_for_clipboard_write, parse_uri_list_paths, payload_hash,
    plan_macos_pasteboard_read, read_first_declared_macos_uti,
    resolve_clipboard_text_or_image_payload, secondary_payload_fingerprint, select_advertised_mime,
    select_advertised_mimes_in_priority_order, select_declared_macos_pasteboard_utis,
    should_fallback_to_macos_tiff, should_skip_win32_dib_fallback,
    windows_emitted_confidential_markers, wrap_windows_cf_html,
};
use proptest::prelude::*;

#[test]
fn counterexample_posix_backslashes_and_trailing_spaces_roundtrip_via_file_uri() {
    let tricky_posix = [
        "/tmp/dir\\with\\backslash/file.txt",
        "/tmp/trailing space   ",
        "/home/user/文档/a%20b\\c ",
    ];
    for path in tricky_posix {
        let Some(uri) = encode_local_path_to_file_uri(path) else {
            assert!(!path.is_empty(), "expected Some file URI for {path:?}");
            return;
        };
        assert!(
            uri.starts_with("file:///"),
            "unexpected URI prefix for {path:?}: {uri}"
        );
        if path.contains('\\') {
            assert!(
                uri.contains("%5C"),
                "POSIX literal backslash must be percent-encoded as %5C: {uri}"
            );
        }
        let decoded = parse_uri_list_paths(&format!("{uri}\r\n"));
        assert_eq!(decoded, vec![path.to_owned()]);
    }

    // Windows drive vs non-drive heuristic counterexamples.
    assert!(is_windows_style_file_path(r"C:\Users\demo\report.pdf"));
    assert!(is_windows_style_file_path(r"\\192.168.1.5\share\img.png"));
    assert!(!is_windows_style_file_path("1:/not-a-drive/file.txt"));
    assert!(!is_windows_style_file_path("/mnt/c/dir\\literal"));
}

#[test]
fn counterexample_design_app_selection_image_is_preserved_when_no_text_exists() {
    assert!(is_heavy_deferred_design_format("Adobe Photoshop Image"));
    assert!(is_heavy_deferred_design_format("8BPS"));
    assert!(is_heavy_deferred_design_format("AICB"));

    let (png, w, h) = encode_rgba8_to_png(2, 2, vec![255u8; 16]).unwrap_or_default();
    assert!(!png.is_empty());
    let expected = ClipboardPayload::Image {
        png_bytes: png.clone(),
        width: w,
        height: h,
    };
    let expected_fp = payload_hash(&expected);

    let resolved = resolve_clipboard_text_or_image_payload(
        None,
        None,
        None,
        true,
        false,
        MAX_CLIP_TEXT_BYTES,
        || Some((expected.clone(), expected_fp.clone())),
    );
    assert!(
        matches!(resolved, ClipboardReadOutcome::Captured(ref payload, _) if payload == &expected),
        "Photoshop selection image without text must be captured, got {resolved:?}"
    );
}

#[test]
fn counterexample_dual_channel_staged_png_echo_is_suppressed_by_secondary_fingerprint() {
    let (png, width, height) = encode_rgba8_to_png(4, 4, vec![128u8; 64]).unwrap_or_default();
    let img_payload = ClipboardPayload::Image {
        png_bytes: png,
        width,
        height,
    };
    let staged_files = ClipboardPayload::Files {
        paths: vec!["/tmp/clipboardx-paste-staging/clip_001.png".to_owned()],
    };
    let primary_fp = payload_hash(&img_payload);
    let staged_fp = payload_hash(&staged_files);

    let suppressor = SelfWriteSuppressor::new();
    suppressor.suppress_for(primary_fp.clone(), Duration::from_secs(5));
    suppressor.suppress_for(staged_fp.clone(), Duration::from_secs(5));

    assert!(suppressor.should_ignore(&primary_fp));
    assert!(suppressor.should_ignore(&staged_fp));
    assert!(!suppressor.should_ignore("external-unrelated-copy-hash"));

    // Secondary fingerprint helper never panics across all payload kinds.
    let _ = secondary_payload_fingerprint(&img_payload);
    let _ = secondary_payload_fingerprint(&staged_files);
}

#[test]
fn counterexample_emitted_confidential_markers_are_symmetrically_recognized_on_read_side() {
    for marker in windows_emitted_confidential_markers() {
        let dword_val = (marker.payload.len() == 4).then(|| {
            u32::from_le_bytes([
                marker.payload[0],
                marker.payload[1],
                marker.payload[2],
                marker.payload[3],
            ])
        });
        assert!(
            is_windows_confidential_format_value(marker.format_name, dword_val),
            "Windows emitted confidential marker {} was not detected on read side",
            marker.format_name
        );
    }

    for marker in macos_emitted_confidential_markers() {
        assert!(
            is_macos_confidential_pasteboard_type(marker.format_name),
            "macOS emitted confidential marker {} was not detected on read side",
            marker.format_name
        );
    }

    for marker in linux_x11_emitted_confidential_markers() {
        assert!(
            is_linux_confidential_target_name(marker.format_name),
            "Linux emitted confidential marker {} was not detected on read side",
            marker.format_name
        );
    }
}

#[test]
fn counterexample_x11_wayland_mime_matching_preserves_exact_case_and_charset_params() {
    let advertised = vec![
        "text/plain;charset=UTF-8".to_owned(),
        "TEXT/HTML; charset=utf-8".to_owned(),
        "Application/RTF".to_owned(),
        "IMAGE/PNG".to_owned(),
    ];

    // X11 atoms are case-sensitive: matching `text/plain;charset=utf-8` must return the exact
    // advertised `"text/plain;charset=UTF-8"` target rather than a lowercased literal.
    assert_eq!(
        select_advertised_mime(&advertised, &["UTF8_STRING", "text/plain;charset=utf-8"]),
        Some("text/plain;charset=UTF-8")
    );
    assert_eq!(
        select_advertised_mime(&advertised, &["text/html"]),
        Some("TEXT/HTML; charset=utf-8")
    );
    assert_eq!(
        select_advertised_mime(&advertised, &["text/rtf", "application/rtf"]),
        Some("Application/RTF")
    );
    assert_eq!(
        select_advertised_mime(&advertised, &["image/png"]),
        Some("IMAGE/PNG")
    );

    let probed = collect_wayland_probe_mimes(&advertised);
    assert_eq!(
        probed,
        vec!["text/plain", "text/html", "application/rtf", "image/png"]
    );
    assert!(mime_matches_target(
        "text/plain; charset=UTF-8",
        "text/plain;charset=utf-8"
    ));
    assert!(!mime_matches_target("text/html", "text/plain"));
}

#[test]
fn counterexample_gnome_copied_files_multi_entry_never_contains_carriage_return() {
    let paths = vec![
        "/tmp/first image.png".to_owned(),
        "/tmp/second_doc.pdf".to_owned(),
    ];
    let raw = encode_gnome_copied_files_paths(&paths);
    assert!(
        !raw.contains(&b'\r'),
        "x-special/gnome-copied-files must never contain CR bytes"
    );
    let text = String::from_utf8(raw).unwrap_or_default();
    assert_eq!(
        text,
        "copy\nfile:///tmp/first%20image.png\nfile:///tmp/second_doc.pdf"
    );
    assert!(encode_gnome_copied_files_paths(&["   ".to_owned()]).is_empty());
}

#[test]
fn counterexample_wayland_single_mime_richtext_write_suppresses_derived_html_echo() {
    let original = ClipboardPayload::RichText {
        plain: "Original Raw Plain".to_owned(),
        html: Some("Version:0.9\r\nStartHTML:00000097\r\nEndHTML:00000140\r\n<!--StartFragment--><b>Hello</b> <i>World</i><!--EndFragment-->".to_owned()),
        rtf: Some("{\\rtf1 Hello World}".to_owned()),
    };
    let batch = ClipboardWriteBatch::primary_only(original.clone());
    let fps = collect_batch_suppression_fingerprints(&batch);

    // Simulate Wayland single-MIME `wl-copy --type text/html` read back by `wl-paste`:
    // RTF is dropped and plain text is re-derived via `extract_visible_text_from_html`.
    let written_html = match &original {
        ClipboardPayload::RichText {
            html: Some(raw), ..
        } => normalize_html_for_clipboard_write(raw),
        _ => String::new(),
    };
    let derived_plain = extract_visible_text_from_html(&written_html).unwrap_or_default();
    let echoed = ClipboardPayload::RichText {
        plain: derived_plain,
        html: Some(written_html),
        rtf: None,
    };
    let echoed_hash = payload_hash(&echoed);
    assert!(
        fps.contains(&echoed_hash),
        "Wayland HTML-only echo hash {echoed_hash} must be suppressed; got {fps:?}"
    );
}

#[test]
fn counterexample_wayland_watch_stream_resyncs_on_pause_and_epoch_advance_while_capturing_empty_start()
 {
    // 1. Pause -> copy secret "S" -> fast resume (epoch advances 0 -> 1) before `wl-paste --watch`
    //    pipe line arrives: `is_paused` is already false, so epoch advance MUST force a silent
    //    baseline resync instead of capturing "S". Subsequent normal copy "B" is captured.
    let mut tracker = WaylandWatchStreamTracker::new_active(Some("A"), 0);
    assert!(!tracker.on_stream_event(false, 0, || Some("A")));
    assert!(!tracker.on_stream_event(false, 1, || Some("S")));
    assert!(!tracker.on_stream_event(false, 1, || Some("S")));
    assert!(tracker.on_stream_event(false, 1, || Some("B")));

    // 2. Event arrives while paused (`is_paused = true`, must NOT probe!), then after resuming a
    //    follow-up event observes the paused-period secret "S": MUST silently rebuild the baseline
    //    (returning false) rather than comparing `None != Some("S")` and capturing "S".
    let mut probed_while_paused = false;
    assert!(!tracker.on_stream_event(true, 1, || {
        probed_while_paused = true;
        Some("S")
    }));
    assert!(!probed_while_paused);
    assert!(!tracker.on_stream_event(false, 1, || Some("S")));
    assert!(tracker.on_stream_event(false, 1, || Some("AfterSecret")));

    // 3. Start paused -> first event after resume records baseline without capture -> next copy
    //    "C" is captured.
    let mut delayed = WaylandWatchStreamTracker::new_paused(0);
    assert!(!delayed.on_stream_event(false, 1, || Some("existing")));
    assert!(delayed.on_stream_event(false, 1, || Some("C")));

    // 4. Start active with empty clipboard (`new_active(None, 0)`) -> user's very first copy
    //    "First" MUST be captured immediately (both without and with an initial empty banner).
    let mut empty_start_no_banner = WaylandWatchStreamTracker::new_active(None, 0);
    assert!(empty_start_no_banner.on_stream_event(false, 0, || Some("First")));
    assert!(!empty_start_no_banner.on_stream_event(false, 0, || Some("First")));
    assert!(empty_start_no_banner.on_stream_event(false, 0, || Some("Second")));

    let mut empty_start_with_banner = WaylandWatchStreamTracker::new_active(None, 0);
    assert!(!empty_start_with_banner.on_stream_event(false, 0, || None));
    assert!(empty_start_with_banner.on_stream_event(false, 0, || Some("First")));
}

#[test]
fn counterexample_default_write_batch_preserves_staged_file_suppression_and_confidential_ttl() {
    struct SequenceLessStubBackend;
    impl ClipboardBackend for SequenceLessStubBackend {
        fn sequence_number(&self) -> Option<u64> {
            None
        }
        fn has_confidential_marker(&self) -> bool {
            false
        }
        fn native_png_format_name(&self) -> &'static str {
            "image/png"
        }
        fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, cbx_model::PlatformError> {
            Ok(None)
        }
        fn write_payload(
            &self,
            _payload: &ClipboardPayload,
            _suppressor: &SelfWriteSuppressor,
        ) -> Result<(), cbx_model::PlatformError> {
            Ok(())
        }
        fn clear(&self, _suppressor: &SelfWriteSuppressor) -> Result<(), cbx_model::PlatformError> {
            Ok(())
        }
        fn start_watcher(
            &self,
            _gate: CaptureGate,
            _suppressor: SelfWriteSuppressor,
            _foreground_probe: ForegroundWindowProbe,
            _on_event: cbx_model::ClipboardEventHandler,
        ) -> Result<Box<dyn ClipboardWatchSubscription>, cbx_model::PlatformError> {
            Err(cbx_model::PlatformError::Unsupported("stub".to_owned()))
        }
    }

    let staged = "/tmp/cbx_staging/img 01.png".to_owned();
    let img_batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
        png_bytes: vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
        width: 8,
        height: 8,
    })
    .with_staged_file_paths(vec![staged.clone()]);
    assert_eq!(
        batch_fallback_suppression_ttl(&img_batch),
        FALLBACK_FINGERPRINT_TTL
    );

    let suppressor = SelfWriteSuppressor::new();
    let backend = SequenceLessStubBackend;
    assert!(backend.write_batch(&img_batch, &suppressor).is_ok());
    let staged_files_fp = payload_hash(&ClipboardPayload::Files {
        paths: vec![staged],
    });
    assert!(
        suppressor.should_ignore(&staged_files_fp),
        "default write_batch must not drop staged_file_paths suppression fingerprints"
    );

    let conf_batch = ClipboardWriteBatch::confidential_text("vault-secret-xyz");
    assert_eq!(
        batch_fallback_suppression_ttl(&conf_batch),
        SEQUENCE_SUPPRESS_TTL
    );
    assert!(backend.write_batch(&conf_batch, &suppressor).is_ok());
    assert!(suppressor.should_ignore(&payload_hash(&conf_batch.primary)));
}

#[test]
fn counterexample_wayland_rtf_only_imageless_html_and_plain_fallback_echoes_are_suppressed() {
    // 1. RTF-only write via `wl-copy --type text/rtf` echoes back with empty `plain`.
    let rtf_rich = ClipboardPayload::RichText {
        plain: "Secret Heading".to_owned(),
        html: None,
        rtf: Some("{\\rtf1 Secret Heading}".to_owned()),
    };
    let rtf_fps = collect_batch_suppression_fingerprints(&ClipboardWriteBatch::primary_only(
        rtf_rich.clone(),
    ));
    let rtf_echo = ClipboardPayload::RichText {
        plain: String::new(),
        html: None,
        rtf: Some("{\\rtf1 Secret Heading}".to_owned()),
    };
    assert!(
        rtf_fps.contains(&payload_hash(&rtf_echo)),
        "RTF-only echo with empty plain must be suppressed"
    );

    // 2. HTML without extractable visible text (`<hr><img ...>`) echoes back with empty `plain`.
    let img_html_rich = ClipboardPayload::RichText {
        plain: "Image Caption".to_owned(),
        html: Some("<hr><img src=\"x.png\">".to_owned()),
        rtf: None,
    };
    let html_fps =
        collect_batch_suppression_fingerprints(&ClipboardWriteBatch::primary_only(img_html_rich));
    let empty_plain_html_echo = ClipboardPayload::RichText {
        plain: String::new(),
        html: Some("<hr><img src=\"x.png\">".to_owned()),
        rtf: None,
    };
    assert!(
        html_fps.contains(&payload_hash(&empty_plain_html_echo)),
        "HTML-only echo with no extractable visible text must be suppressed"
    );

    // 3. RichText whose HTML normalizes empty degrades to plain-text write and echoes as `Text`.
    let plain_fallback_rich = ClipboardPayload::RichText {
        plain: "Fallback Plain".to_owned(),
        html: Some("   ".to_owned()),
        rtf: None,
    };
    let plain_fps = collect_batch_suppression_fingerprints(&ClipboardWriteBatch::primary_only(
        plain_fallback_rich,
    ));
    let plain_echo = ClipboardPayload::Text {
        plain: "Fallback Plain".to_owned(),
    };
    assert!(
        plain_fps.contains(&payload_hash(&plain_echo)),
        "Plain-text fallback echo from RichText must be suppressed"
    );
}

#[test]
fn counterexample_mime_priority_fallback_quoted_charset_and_utf16_rejection() {
    // RFC 2045 quoted + spaced charset parameters must match, UTF-16 must not hijack `text/plain`
    // ahead of `STRING`, and priority-ordered lists must retain fallback candidates.
    let advertised = vec![
        "text/plain;charset=utf-16".to_owned(),
        "UTF8_STRING".to_owned(),
        "text/plain; charset = \"UTF-8\"".to_owned(),
        "STRING".to_owned(),
    ];
    assert!(mime_matches_target(
        "text/plain; charset = \"UTF-8\"",
        "text/plain;charset=utf-8"
    ));
    assert!(!mime_matches_target(
        "text/plain;charset=utf-16",
        "text/plain"
    ));
    let ordered = select_advertised_mimes_in_priority_order(
        &advertised,
        &[
            "UTF8_STRING",
            "text/plain;charset=utf-8",
            "text/plain",
            "STRING",
        ],
    );
    assert_eq!(
        ordered,
        vec!["UTF8_STRING", "text/plain; charset = \"UTF-8\"", "STRING",]
    );
}

#[test]
fn counterexample_x11_incr_write_transfer_and_owner_tear_detection() {
    assert!(!X11IncrWriteTransfer::needs_incr(
        X11_INCR_WRITE_CHUNK_BYTES,
        X11_INCR_WRITE_CHUNK_BYTES
    ));
    assert!(X11IncrWriteTransfer::needs_incr(
        X11_INCR_WRITE_CHUNK_BYTES + 1,
        X11_INCR_WRITE_CHUNK_BYTES
    ));

    let payload: Vec<u8> = (0u8..=255).cycle().take(500 * 1024 + 17).collect();
    let mut tx = X11IncrWriteTransfer::new(payload.clone(), X11_INCR_WRITE_CHUNK_BYTES);
    assert_eq!(tx.total_bytes(), payload.len());
    let mut rebuilt = Vec::new();
    let mut chunks = 0usize;
    let mut saw_empty_sentinel = false;
    while let Some(chunk) = tx.next_chunk() {
        assert!(chunk.len() <= X11_INCR_WRITE_CHUNK_BYTES);
        if chunk.is_empty() {
            saw_empty_sentinel = true;
            assert!(tx.is_finished());
        } else {
            assert!(!saw_empty_sentinel);
            rebuilt.extend_from_slice(chunk);
        }
        chunks += 1;
    }
    assert!(saw_empty_sentinel);
    assert_eq!(chunks, 4);
    assert_eq!(rebuilt, payload);
    assert_eq!(tx.next_chunk(), None);

    assert!(!is_x11_selection_owner_torn(0x1001, 0x1001));
    assert!(is_x11_selection_owner_torn(0x1001, 0x2002));
    assert!(is_x11_selection_owner_torn(0x1001, 0));
    assert!(!is_x11_selection_owner_torn(0, 0x2002));
}

#[test]
fn counterexample_x11_icccm_side_effect_targets_are_forbidden_from_native_capture() {
    for target in [
        "DELETE",
        "delete",
        "INSERT_SELECTION",
        "INSERT_PROPERTY",
        "x-special/gnome-copied-files",
        "x-special/gnome-copied-files;charset=utf-8",
        "text/uri-list;charset=utf-8",
        "text/rtf;charset=utf-8",
        "application/rtf; charset=utf-8",
        "image/png;quality=90",
        "NeXT TIFF v4.0 pasteboard type",
        "com.apple.pict",
        "TARGETS",
        "TIMESTAMP",
        "MULTIPLE",
    ] {
        assert!(
            is_forbidden_native_raw_format(target),
            "target `{target}` must never be captured as raw native format"
        );
    }
}

#[test]
fn property_parameterized_canonical_mimes_and_win32_dib_guard_invariants() {
    for base in [
        "text/plain",
        "text/html",
        "text/uri-list",
        "text/rtf",
        "application/rtf",
        "image/png",
        "x-special/gnome-copied-files",
    ] {
        for param in ["", ";charset=utf-8", "; charset=UTF-8", ";foo=bar"] {
            let full = format!("{base}{param}");
            assert!(
                is_forbidden_native_raw_format(&full),
                "parameterized canonical format `{full}` must stay excluded from raw capture"
            );
        }
    }

    for deferred_word in [false, true] {
        for has_png in [false, true] {
            for has_text in [false, true] {
                for has_design in [false, true] {
                    let mut formats = vec!["CF_DIB".to_owned()];
                    if has_design {
                        formats.push("Adobe Photoshop Image".to_owned());
                    }
                    let skip =
                        should_skip_win32_dib_fallback(&formats, deferred_word, has_png, has_text);
                    let expected = deferred_word || has_png || (has_design && has_text);
                    assert_eq!(skip, expected);
                }
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// Proves every valid single-line POSIX path (including backslashes, spaces, trailing spaces,
    /// percent signs, and CJK characters) roundtrips losslessly through `encode_uri_list_paths`
    /// and `parse_uri_list_paths`.
    #[test]
    fn property_posix_file_uri_list_roundtrips_losslessly(
        segments in prop::collection::vec("[a-zA-Z0-9._ \\\\#%中文]{1,12}", 1..4),
        trailing_spaces in 0usize..3,
    ) {
        let mut path = format!("/{}", segments.join("/"));
        for _ in 0..trailing_spaces {
            path.push(' ');
        }
        let encoded = encode_uri_list_paths(std::slice::from_ref(&path));
        let decoded = parse_uri_list_paths(&encoded);
        prop_assert_eq!(decoded, vec![path]);
    }

    /// Proves CF_HTML wrapping and arbitrary corrupted HTML extraction never panic and always
    /// strip dangerous `<script>`/`<style>` blocks.
    #[test]
    fn property_cf_html_wrap_and_visible_text_extraction_never_panic(
        body in "[a-zA-Z0-9 <>/=\"'&;\\n中文]{0,120}",
    ) {
        let wrapped = wrap_windows_cf_html(&body);
        prop_assert!(wrapped.contains("StartHTML:"));
        prop_assert!(wrapped.contains("EndHTML:"));
        if let Some(visible) = extract_visible_text_from_html(&wrapped) {
            prop_assert!(visible.len() <= wrapped.len() + 64);
        }

        let with_script = format!("<div>safe</div><script>alert('{body}')</script><style>body{{color:red}}</style>");
        let cleaned = extract_visible_text_from_html(&with_script).unwrap_or_default();
        prop_assert!(cleaned.contains("safe"));
        prop_assert!(!cleaned.contains("alert("));
    }

    /// Proves `AudioCueThrottle` enforces strict [`AUDIO_CUE_COOLDOWN_MS`] spacing across
    /// arbitrary monotonic timestamps.
    #[test]
    fn property_audio_cue_throttle_enforces_cooldown_window(
        deltas in prop::collection::vec(0u64..250, 1..40),
    ) {
        let throttle = AudioCueThrottle::new();
        let mut now = 1_000u64;
        let mut last_fired: Option<u64> = None;
        for d in deltas {
            now = now.saturating_add(d);
            let fired = throttle.try_acquire_at(now);
            let expected = last_fired
                .is_none_or(|prev| now.saturating_sub(prev) >= AUDIO_CUE_COOLDOWN_MS);
            prop_assert_eq!(fired, expected);
            if fired {
                last_fired = Some(now);
            }
        }
    }

    /// Proves `select_advertised_mime` always returns a verbatim member of `advertised` regardless
    /// of ASCII casing or `;charset=...` parameters.
    #[test]
    fn property_select_advertised_mime_returns_verbatim_advertised_entry(
        upper_base in any::<bool>(),
        upper_param in any::<bool>(),
        with_space in any::<bool>(),
        charset_param in prop::sample::select(vec!["", "charset=utf-8", "charset=UTF-8"]),
    ) {
        let base = if upper_base { "TEXT/HTML" } else { "text/html" };
        let sep = if with_space { "; " } else { ";" };
        let param = if upper_param {
            charset_param.to_ascii_uppercase()
        } else {
            charset_param.to_owned()
        };
        let advertised_entry = if param.is_empty() {
            base.to_owned()
        } else {
            format!("{base}{sep}{param}")
        };
        let advertised = vec!["application/octet-stream".to_owned(), advertised_entry.clone()];
        let picked = select_advertised_mime(&advertised, &["text/html"]);
        prop_assert_eq!(picked, Some(advertised_entry.as_str()));
    }

    /// Proves `encode_gnome_copied_files_paths` never emits `\r` and losslessly roundtrips every
    /// valid POSIX path via `parse_uri_list_paths`.
    #[test]
    fn property_gnome_copied_files_has_zero_cr_and_roundtrips_all_paths(
        names in prop::collection::vec("[a-zA-Z0-9._ -]{1,12}", 1..5),
    ) {
        let paths: Vec<String> = names.into_iter().map(|n| format!("/tmp/{n}")).collect();
        let bytes = encode_gnome_copied_files_paths(&paths);
        prop_assert!(!bytes.contains(&b'\r'));
        let text = String::from_utf8(bytes).unwrap_or_default();
        prop_assert!(text.starts_with("copy\n"));
        let decoded = parse_uri_list_paths(&text["copy\n".len()..]);
        prop_assert_eq!(decoded, paths);
    }

    /// Proves `WaylandWatchStreamTracker` never probes while paused, silently rebuilds its
    /// baseline on the first active event after any pause window or `resume_baseline_epoch`
    /// advance, and captures every distinct active non-empty change (including empty-start first copy).
    #[test]
    fn property_wayland_watch_stream_never_probes_while_paused_and_resyncs_every_epoch_or_pause(
        start_paused in any::<bool>(),
        initial_snap in prop::option::of(1u8..6),
        steps in prop::collection::vec((any::<bool>(), any::<bool>(), prop::option::of(1u8..6)), 1..40),
    ) {
        let mut epoch: u64 = 0;
        let mut tracker = if start_paused {
            WaylandWatchStreamTracker::new_paused(epoch)
        } else {
            WaylandWatchStreamTracker::new_active(initial_snap, epoch)
        };
        let mut expected_needs_resync = start_paused;
        let mut expected_epoch = epoch;
        let mut expected_last = if start_paused { None } else { initial_snap };

        for (paused, bump_epoch, payload) in steps {
            if bump_epoch {
                epoch = epoch.saturating_add(1);
            }
            let mut probed = false;
            let captured = tracker.on_stream_event(paused, epoch, || {
                probed = true;
                payload
            });
            if paused {
                prop_assert!(!probed, "watcher must never probe clipboard while paused");
                prop_assert!(!captured);
                expected_needs_resync = true;
                expected_epoch = epoch;
                expected_last = None;
            } else {
                prop_assert!(probed);
                let must_resync = expected_needs_resync || epoch != expected_epoch;
                expected_epoch = epoch;
                if must_resync {
                    prop_assert!(
                        !captured,
                        "first active event after pause/epoch advance must only resync baseline"
                    );
                    expected_needs_resync = false;
                    expected_last = payload;
                } else {
                    let expected_capture = payload.is_some() && payload != expected_last;
                    prop_assert_eq!(captured, expected_capture);
                    expected_last = payload;
                }
            }
        }
    }

    /// Proves `X11IncrWriteTransfer` slices arbitrary payloads strictly within `chunk_size`,
    /// terminates with exactly one empty sentinel chunk, and reassembles byte-for-byte identically.
    #[test]
    fn property_x11_incr_write_transfer_reassembles_exact_payload_within_chunk_cap(
        payload in prop::collection::vec(any::<u8>(), 0..4096),
        chunk_size in 1usize..512,
    ) {
        let mut transfer = X11IncrWriteTransfer::new(payload.clone(), chunk_size);
        let mut reassembled = Vec::with_capacity(payload.len());
        let mut empty_count = 0usize;
        while let Some(chunk) = transfer.next_chunk() {
            prop_assert!(chunk.len() <= chunk_size);
            if chunk.is_empty() {
                empty_count += 1;
                prop_assert!(transfer.is_finished());
            } else {
                prop_assert_eq!(empty_count, 0);
                reassembled.extend_from_slice(chunk);
            }
        }
        prop_assert_eq!(empty_count, 1);
        prop_assert_eq!(reassembled, payload);
        prop_assert_eq!(transfer.next_chunk(), None);
    }

    /// Proves `X11IncrWriteTable` keeps external requestor `PropertyChangeMask` subscriptions in
    /// exact 1:1 bijection with active non-self transfers across arbitrary interleavings of
    /// starts, chunk completions, timeouts, capacity evictions, and ownership clears.
    #[test]
    fn property_x11_incr_write_table_subscription_set_always_matches_active_external_requestors(
        max_active in 1usize..6,
        ops in prop::collection::vec((0u8..5, 0u64..6, 1u64..4, 1usize..12), 1..60),
    ) {
        const SELF_WIN: u64 = 0;
        let mut table: X11IncrWriteTable<u64, u64, u64> = X11IncrWriteTable::new(SELF_WIN, max_active);
        let mut server_subscribed: BTreeSet<u64> = BTreeSet::new();
        let mut now: u64 = 10;

        for (op_kind, win, prop_atom, payload_len) in ops {
            now += 10;
            match op_kind {
                0 => {
                    let fx = table.begin_transfer(
                        win,
                        prop_atom,
                        prop_atom + 100,
                        X11IncrWriteTransfer::new(vec![0xAB; payload_len], 4),
                        now,
                    );
                    for w in fx.unsubscribe_windows {
                        prop_assert_ne!(w, SELF_WIN);
                        prop_assert!(
                            server_subscribed.remove(&w),
                            "unsubscribed window {w} that was not subscribed"
                        );
                    }
                    if let Some(w) = fx.subscribe_window {
                        prop_assert_ne!(w, SELF_WIN);
                        prop_assert!(
                            server_subscribed.insert(w),
                            "double-subscribed external requestor window {w}"
                        );
                    }
                }
                1 => {
                    if let Some(w) = table.on_property_delete(win, prop_atom, now, |_, _| {}) {
                        prop_assert_ne!(w, SELF_WIN);
                        prop_assert!(
                            server_subscribed.remove(&w),
                            "completion unsubscribed non-subscribed window {w}"
                        );
                    }
                }
                2 => {
                    let cutoff = now.saturating_sub(35);
                    for w in table.evict_expired(|last| last <= cutoff) {
                        prop_assert_ne!(w, SELF_WIN);
                        prop_assert!(
                            server_subscribed.remove(&w),
                            "timeout eviction unsubscribed non-subscribed window {w}"
                        );
                    }
                }
                3 => {
                    let prev_len = table.len();
                    let unsub = table.cancel_transfer(win, prop_atom);
                    if let Some(w) = unsub {
                        prop_assert_ne!(w, SELF_WIN);
                        prop_assert!(
                            server_subscribed.remove(&w),
                            "cancel_transfer unsubscribed non-subscribed window {w}"
                        );
                        prop_assert!(table.len() < prev_len);
                    }
                    // After canceling `(win, prop_atom)`, subsequent PropertyDelete must be a no-op.
                    let mut stale_sent = false;
                    prop_assert_eq!(
                        table.on_property_delete(win, prop_atom, now, |_, _| stale_sent = true),
                        None
                    );
                    prop_assert!(!stale_sent, "canceled transfer still emitted a chunk");
                }
                _ => {
                    for w in table.clear_all() {
                        prop_assert_ne!(w, SELF_WIN);
                        prop_assert!(
                            server_subscribed.remove(&w),
                            "clear_all unsubscribed non-subscribed window {w}"
                        );
                    }
                    prop_assert!(server_subscribed.is_empty());
                }
            }

            prop_assert!(table.len() <= max_active);
            prop_assert_eq!(table.subscribed_window_count(), server_subscribed.len());
            for candidate_win in 0u64..6 {
                prop_assert_eq!(
                    table.is_window_subscribed(candidate_win),
                    server_subscribed.contains(&candidate_win)
                );
            }
            prop_assert!(!server_subscribed.contains(&SELF_WIN));
        }

        for w in table.clear_all() {
            prop_assert!(server_subscribed.remove(&w));
        }
        prop_assert!(server_subscribed.is_empty());
        prop_assert!(table.is_empty());
    }

    /// Proves `X11IncrReadClock` refreshes per-chunk idle timeout on every chunk while strictly
    /// enforcing both the idle window and the hard total transfer ceiling.
    #[test]
    fn property_x11_incr_read_clock_honors_idle_refresh_and_hard_total_ceiling(
        idle_ms in 50u64..1000,
        total_ms in 100u64..8000,
        deltas in prop::collection::vec(1u64..900, 1..20),
    ) {
        let idle = Duration::from_millis(idle_ms);
        let total = Duration::from_millis(total_ms);
        let mut clock = X11IncrReadClock::new(idle, total);
        let mut elapsed = Duration::ZERO;
        let mut last_chunk = Duration::ZERO;

        for step_ms in deltas {
            elapsed += Duration::from_millis(step_ms);
            let expected = total.checked_sub(elapsed).and_then(|tot_rem| {
                let idle_rem = last_chunk.saturating_add(idle).checked_sub(elapsed)?;
                let min_rem = tot_rem.min(idle_rem);
                (!min_rem.is_zero()).then_some(min_rem)
            });
            let actual = clock.remaining_wait(elapsed);
            prop_assert_eq!(actual, expected);
            if actual.is_some() {
                clock.record_chunk_received(elapsed);
                last_chunk = elapsed;
            }
        }
    }

    /// Proves `select_declared_macos_pasteboard_utis` returns only unique, verbatim advertised
    /// types in candidate priority order and stays 100% aligned with `plan_macos_pasteboard_read`.
    #[test]
    fn property_macos_declared_uti_selection_only_returns_declared_unique_types_in_priority_order(
        indices in prop::collection::vec(0usize..15, 0..16),
    ) {
        const POOL: &[&str] = &[
            "public.utf8-plain-text",
            "PUBLIC.UTF8-PLAIN-TEXT",
            "NSStringPboardType",
            "public.plain-text",
            "public.utf16-plain-text",
            "public.html",
            "Apple HTML pasteboard type",
            "public.rtf",
            "NeXT Rich Text Format v1.0 pasteboard type",
            "public.png",
            "public.tiff",
            "NeXT TIFF v4.0 pasteboard type",
            "public.file-url",
            "NSFilenamesPboardType",
            "com.example.custom-type",
        ];
        let advertised: Vec<String> = indices.into_iter().map(|i| POOL[i].to_owned()).collect();
        let trimmed_advertised: Vec<&str> = advertised.iter().map(|s| s.trim()).collect();

        let candidate_groups = [
            MACOS_PLAIN_TEXT_PASTEBOARD_TYPES,
            MACOS_HTML_PASTEBOARD_TYPES,
            MACOS_RTF_PASTEBOARD_TYPES,
            MACOS_PNG_PASTEBOARD_TYPES,
            MACOS_TIFF_PASTEBOARD_TYPES,
            MACOS_FILE_URL_PASTEBOARD_TYPES,
            MACOS_LEGACY_FILENAMES_PASTEBOARD_TYPES,
        ];

        for candidates in candidate_groups {
            let selected = select_declared_macos_pasteboard_utis(&advertised, candidates);
            let mut seen = BTreeSet::new();
            let mut last_rank = 0usize;
            for item in &selected {
                prop_assert!(
                    trimmed_advertised.contains(item),
                    "returned undeclared UTI {item:?} for advertised={advertised:?}"
                );
                prop_assert!(seen.insert(*item), "duplicate UTI returned: {item:?}");
                let rank = candidates
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(item))
                    .unwrap_or(usize::MAX);
                prop_assert!(rank >= last_rank, "candidate priority order violated");
                last_rank = rank;
            }
        }

        let plan = plan_macos_pasteboard_read(&advertised, false, false);
        prop_assert_eq!(
            plan.read_plain_text,
            !select_declared_macos_pasteboard_utis(&advertised, MACOS_PLAIN_TEXT_PASTEBOARD_TYPES)
                .is_empty()
        );
        prop_assert_eq!(
            plan.read_html,
            !select_declared_macos_pasteboard_utis(&advertised, MACOS_HTML_PASTEBOARD_TYPES)
                .is_empty()
        );
        prop_assert_eq!(
            plan.read_rtf,
            !select_declared_macos_pasteboard_utis(&advertised, MACOS_RTF_PASTEBOARD_TYPES)
                .is_empty()
        );
        prop_assert_eq!(
            plan.read_png,
            !select_declared_macos_pasteboard_utis(&advertised, MACOS_PNG_PASTEBOARD_TYPES)
                .is_empty()
        );
        prop_assert_eq!(
            plan.read_files,
            !select_declared_macos_pasteboard_utis(&advertised, MACOS_FILE_URL_PASTEBOARD_TYPES)
                .is_empty()
                || !select_declared_macos_pasteboard_utis(
                    &advertised,
                    MACOS_LEGACY_FILENAMES_PASTEBOARD_TYPES,
                )
                .is_empty()
        );
    }

    /// Proves the O(1) UTF-16 code-unit lower bound and exact UTF-8 byte check in
    /// `is_macos_nsstring_within_byte_budget` never falsely rejects valid Unicode strings and
    /// strictly enforces `max_bytes`.
    #[test]
    fn property_macos_nsstring_budget_matches_utf16_lower_bound_for_arbitrary_unicode(
        text in "\\PC{0,96}",
        max_bytes in 0usize..160,
    ) {
        let utf16_len = text.encode_utf16().count();
        let utf8_len = text.len();
        prop_assert!(utf8_len >= utf16_len);

        let precheck = is_macos_nsstring_within_byte_budget(utf16_len, None, max_bytes);
        let exact = is_macos_nsstring_within_byte_budget(utf16_len, Some(utf8_len), max_bytes);
        let expected = !text.is_empty() && utf8_len <= max_bytes;

        prop_assert_eq!(exact, expected);
        if expected {
            prop_assert!(precheck, "UTF-16 precheck falsely rejected in-budget string");
        }
    }

    /// Proves `X11IncrReadAccumulator` reassembles exact in-budget streams (including exact-cap
    /// transfers), rejects oversized binary streams fail-closed when `reject_oversized == true`,
    /// and preserves accurate item counts on bounded prefix truncation when `reject_oversized == false`.
    #[test]
    fn property_x11_incr_read_accumulator_enforces_exact_cap_and_fail_closed_oversized(
        chunks in prop::collection::vec(prop::collection::vec(any::<u8>(), 1..64), 1..12),
        max_bytes in 1usize..256,
        reject_oversized in any::<bool>(),
    ) {
        let full: Vec<u8> = chunks.iter().flatten().copied().collect();
        let mut acc = X11IncrReadAccumulator::new(max_bytes, reject_oversized);
        let mut terminal: Option<X11IncrReadStep> = None;

        for chunk in &chunks {
            let step = acc.push_chunk(77, 8, 1, chunk, 0);
            if step != X11IncrReadStep::Continue {
                terminal = Some(step);
                break;
            }
        }
        if terminal.is_none() {
            terminal = Some(acc.push_chunk(77, 8, 1, &[], 0));
        }

        if full.len() <= max_bytes {
            prop_assert_eq!(terminal, Some(X11IncrReadStep::Completed));
            let res = acc.finish();
            prop_assert_eq!(res, Some((77, 8, full.len(), full)));
        } else if reject_oversized {
            prop_assert_eq!(terminal, Some(X11IncrReadStep::OversizedRejected));
            prop_assert_eq!(acc.finish(), None);
        } else {
            prop_assert_eq!(terminal, Some(X11IncrReadStep::Truncated));
            let res = acc.finish();
            prop_assert_eq!(res, Some((77, 8, max_bytes, full[..max_bytes].to_vec())));
        }
    }

    /// Proves `read_first_declared_macos_uti` short-circuits immediately on either `Ready` or
    /// `Oversized` (never probing lower-priority alias UTIs after an oversized primary hit) and
    /// `should_fallback_to_macos_tiff` skips TIFF fallback whenever PNG succeeded or was oversized.
    #[test]
    fn property_macos_read_first_declared_uti_short_circuits_on_ready_or_oversized(
        outcomes in prop::collection::vec(0u8..3, 5..=5),
        allow_tiff in any::<bool>(),
    ) {
        let advertised: Vec<String> = MACOS_PLAIN_TEXT_PASTEBOARD_TYPES
            .iter()
            .map(|&s| s.to_owned())
            .collect();
        let mut probed: Vec<&str> = Vec::new();
        let result = read_first_declared_macos_uti(
            &advertised,
            MACOS_PLAIN_TEXT_PASTEBOARD_TYPES,
            |uti| {
                probed.push(uti);
                let idx = MACOS_PLAIN_TEXT_PASTEBOARD_TYPES
                    .iter()
                    .position(|&c| c == uti)
                    .unwrap_or(0);
                match outcomes[idx] {
                    0 => MacosBoundedReadOutcome::EmptyOrInvalid,
                    1 => MacosBoundedReadOutcome::Ready(idx),
                    _ => MacosBoundedReadOutcome::Oversized,
                }
            },
        );

        let first_terminal = outcomes.iter().position(|&code| code != 0);
        match first_terminal {
            None => {
                prop_assert_eq!(result.clone(), MacosBoundedReadOutcome::EmptyOrInvalid);
                prop_assert_eq!(probed.len(), MACOS_PLAIN_TEXT_PASTEBOARD_TYPES.len());
            }
            Some(pos) => {
                prop_assert_eq!(probed.len(), pos + 1);
                let expected = if outcomes[pos] == 1 {
                    MacosBoundedReadOutcome::Ready(pos)
                } else {
                    MacosBoundedReadOutcome::Oversized
                };
                prop_assert_eq!(result.clone(), expected);
            }
        }

        let expected_tiff = allow_tiff && matches!(result, MacosBoundedReadOutcome::EmptyOrInvalid);
        prop_assert_eq!(should_fallback_to_macos_tiff(allow_tiff, &result), expected_tiff);
    }
}

#[test]
fn counterexample_macos_oversized_uti_short_circuits_aliases_and_skips_tiff_fallback() {
    // 1. Oversized primary plain-text UTI must NOT trigger redundant Pasteboard Server fetches
    //    on lower-priority alias UTIs (`NSStringPboardType`, `public.plain-text`, UTF-16).
    let all_text_utis: Vec<String> = MACOS_PLAIN_TEXT_PASTEBOARD_TYPES
        .iter()
        .map(|&s| s.to_owned())
        .collect();
    let mut visited = Vec::new();
    let outcome =
        read_first_declared_macos_uti(&all_text_utis, MACOS_PLAIN_TEXT_PASTEBOARD_TYPES, |uti| {
            visited.push(uti);
            if uti == "public.utf8-plain-text" {
                MacosBoundedReadOutcome::Oversized
            } else {
                MacosBoundedReadOutcome::Ready("stale-alias-fallback")
            }
        });
    assert_eq!(outcome, MacosBoundedReadOutcome::Oversized);
    assert!(outcome.is_oversized());
    assert_eq!(visited, vec!["public.utf8-plain-text"]);

    // 2. Oversized `public.png` must block fallback TIFF rasterization (uncompressed TIFF is larger).
    assert!(!should_fallback_to_macos_tiff::<Vec<u8>>(
        true,
        &MacosBoundedReadOutcome::Oversized
    ));
    assert!(!should_fallback_to_macos_tiff(
        true,
        &MacosBoundedReadOutcome::Ready(vec![1])
    ));
    assert!(should_fallback_to_macos_tiff::<Vec<u8>>(
        true,
        &MacosBoundedReadOutcome::EmptyOrInvalid
    ));
    assert!(!should_fallback_to_macos_tiff::<Vec<u8>>(
        false,
        &MacosBoundedReadOutcome::EmptyOrInvalid
    ));

    // 3. `public.utf16-external-plain-text` is recognized as a canonical macOS plain-text UTI
    //    and every candidate in `MACOS_*_PASTEBOARD_TYPES` is excluded from raw native capture.
    let utf16_ext = vec!["public.utf16-external-plain-text".to_owned()];
    assert!(plan_macos_pasteboard_read(&utf16_ext, false, false).read_plain_text);
    assert_eq!(
        select_declared_macos_pasteboard_utis(&utf16_ext, MACOS_PLAIN_TEXT_PASTEBOARD_TYPES),
        vec!["public.utf16-external-plain-text"]
    );
    for group in [
        MACOS_FILE_URL_PASTEBOARD_TYPES,
        MACOS_LEGACY_FILENAMES_PASTEBOARD_TYPES,
        MACOS_PLAIN_TEXT_PASTEBOARD_TYPES,
        MACOS_HTML_PASTEBOARD_TYPES,
        MACOS_RTF_PASTEBOARD_TYPES,
        MACOS_PNG_PASTEBOARD_TYPES,
        MACOS_TIFF_PASTEBOARD_TYPES,
    ] {
        for &uti in group {
            assert!(
                is_forbidden_native_raw_format(uti),
                "canonical macOS UTI `{uti}` must stay excluded from raw native capture"
            );
        }
    }
}

#[test]
fn counterexample_macos_declared_uti_filter_and_nsstring_budget_prevent_undeclared_reads_and_oom() {
    // 1. Legacy app advertising only `NSStringPboardType` must NOT trigger `public.utf8-plain-text`.
    let legacy_text = vec!["NSStringPboardType".to_owned()];
    assert_eq!(
        select_declared_macos_pasteboard_utis(&legacy_text, MACOS_PLAIN_TEXT_PASTEBOARD_TYPES),
        vec!["NSStringPboardType"]
    );

    // 2. Priority order beats advertised order, and duplicate declarations are deduplicated.
    let reversed_text = vec![
        "public.plain-text".to_owned(),
        "public.utf8-plain-text".to_owned(),
        "public.plain-text".to_owned(),
    ];
    assert_eq!(
        select_declared_macos_pasteboard_utis(&reversed_text, MACOS_PLAIN_TEXT_PASTEBOARD_TYPES),
        vec!["public.utf8-plain-text", "public.plain-text"]
    );

    // 3. Legacy TIFF-only pasteboard must NOT probe undeclared `public.tiff`.
    let legacy_tiff = vec!["NeXT TIFF v4.0 pasteboard type".to_owned()];
    assert_eq!(
        select_declared_macos_pasteboard_utis(&legacy_tiff, MACOS_TIFF_PASTEBOARD_TYPES),
        vec!["NeXT TIFF v4.0 pasteboard type"]
    );

    // 4. Legacy `NSFilenamesPboardType` without `public.file-url` skips `public.file-url` entirely.
    let legacy_files = vec!["NSFilenamesPboardType".to_owned()];
    assert!(
        select_declared_macos_pasteboard_utis(&legacy_files, MACOS_FILE_URL_PASTEBOARD_TYPES)
            .is_empty()
    );
    assert_eq!(
        select_declared_macos_pasteboard_utis(
            &legacy_files,
            MACOS_LEGACY_FILENAMES_PASTEBOARD_TYPES
        ),
        vec!["NSFilenamesPboardType"]
    );

    // 5. `plain_text` length guard rejects empty, zero-budget, UTF-16-oversized, and UTF-8-oversized
    //    strings while accepting exact boundary fits.
    assert!(!is_macos_nsstring_within_byte_budget(0, Some(0), 1024));
    assert!(!is_macos_nsstring_within_byte_budget(1, Some(1), 0));
    assert!(!is_macos_nsstring_within_byte_budget(
        MAX_CLIP_TEXT_BYTES + 1,
        None,
        MAX_CLIP_TEXT_BYTES
    ));
    // 4 CJK chars = 4 UTF-16 code units, 12 UTF-8 bytes -> fails 10-byte cap, passes 12-byte cap.
    assert!(is_macos_nsstring_within_byte_budget(4, None, 10));
    assert!(!is_macos_nsstring_within_byte_budget(4, Some(12), 10));
    assert!(is_macos_nsstring_within_byte_budget(4, Some(12), 12));
}

#[test]
fn counterexample_x11_incr_write_table_unsubscribes_on_all_exit_paths_without_premature_drop() {
    const SELF_WIN: u64 = 0x10;
    const WIN_A: u64 = 0xA1;
    const WIN_B: u64 = 0xB2;
    const WIN_C: u64 = 0xC3;

    let mut table: X11IncrWriteTable<u64, u64, u64> = X11IncrWriteTable::new(SELF_WIN, 2);

    // 1. Concurrent transfers on the same external window subscribe once and only unsubscribe once
    //    both transfers finish.
    let fx1 = table.begin_transfer(WIN_A, 1, 10, X11IncrWriteTransfer::new(vec![1; 4], 4), 100);
    assert_eq!(fx1.subscribe_window, Some(WIN_A));
    assert!(fx1.unsubscribe_windows.is_empty());

    let fx2 = table.begin_transfer(WIN_A, 2, 11, X11IncrWriteTransfer::new(vec![2; 4], 4), 110);
    assert_eq!(fx2.subscribe_window, None);
    assert!(fx2.unsubscribe_windows.is_empty());

    // Finish property 1 (1 data chunk + 1 empty sentinel): WIN_A must stay subscribed for prop 2.
    assert_eq!(table.on_property_delete(WIN_A, 1, 120, |_, _| {}), None);
    assert_eq!(table.on_property_delete(WIN_A, 1, 130, |_, _| {}), None);
    assert!(table.is_window_subscribed(WIN_A));

    // Finish property 2: WIN_A drops to 0 active transfers and must be unsubscribed immediately.
    assert_eq!(table.on_property_delete(WIN_A, 2, 140, |_, _| {}), None);
    assert_eq!(
        table.on_property_delete(WIN_A, 2, 150, |_, _| {}),
        Some(WIN_A)
    );
    assert!(!table.is_window_subscribed(WIN_A));

    // 2. Capacity eviction unsubscribes evicted external requestor while subscribing newcomer.
    assert_eq!(
        table
            .begin_transfer(WIN_A, 1, 10, X11IncrWriteTransfer::new(vec![1; 8], 4), 200)
            .subscribe_window,
        Some(WIN_A)
    );
    assert_eq!(
        table
            .begin_transfer(WIN_B, 1, 10, X11IncrWriteTransfer::new(vec![1; 8], 4), 210)
            .subscribe_window,
        Some(WIN_B)
    );
    let evict_fx =
        table.begin_transfer(WIN_C, 1, 10, X11IncrWriteTransfer::new(vec![1; 8], 4), 220);
    assert_eq!(evict_fx.unsubscribe_windows, vec![WIN_A]);
    assert_eq!(evict_fx.subscribe_window, Some(WIN_C));
    assert!(!table.is_window_subscribed(WIN_A));

    // 3. Timeout eviction unsubscribes expired WIN_B while keeping active WIN_C subscribed.
    assert_eq!(table.evict_expired(|last| last <= 210), vec![WIN_B]);
    assert!(!table.is_window_subscribed(WIN_B));
    assert!(table.is_window_subscribed(WIN_C));

    // 4. Claim/Clear/SelectionClear (`clear_all`) unsubscribes all remaining external requestors.
    assert_eq!(table.clear_all(), vec![WIN_C]);
    assert_eq!(table.subscribed_window_count(), 0);

    // 5. Self-window requests never emit subscribe/unsubscribe side effects.
    let self_fx = table.begin_transfer(
        SELF_WIN,
        9,
        10,
        X11IncrWriteTransfer::new(vec![9; 4], 4),
        300,
    );
    assert_eq!(self_fx.subscribe_window, None);
    assert!(self_fx.unsubscribe_windows.is_empty());
    assert!(table.clear_all().is_empty());
}

#[test]
fn counterexample_x11_incr_read_clock_refreshes_on_chunks_and_caps_at_total_timeout() {
    let mut clock = X11IncrReadClock::default_transfer();
    assert_eq!(X11_INCR_CHUNK_IDLE_TIMEOUT, Duration::from_millis(600));
    assert_eq!(X11_INCR_READ_TOTAL_TIMEOUT, Duration::from_secs(5));

    // 1. Large PNG streaming one chunk every 350ms past 600ms total must NOT time out at 700ms.
    for chunk_idx in 1..=6u64 {
        let elapsed = Duration::from_millis(chunk_idx * 350);
        let rem = clock.remaining_wait(elapsed);
        assert!(
            rem.is_some(),
            "chunk {chunk_idx} at {elapsed:?} must not be truncated by fixed 600ms deadline"
        );
        clock.record_chunk_received(elapsed);
    }

    // 2. Stalling 600ms after the last chunk at 2100ms aborts at 2700ms instead of hanging 5s.
    assert_eq!(
        clock.remaining_wait(Duration::from_millis(2699)),
        Some(Duration::from_millis(1))
    );
    assert_eq!(clock.remaining_wait(Duration::from_millis(2700)), None);

    // 3. Slow-drip sender pacing every 400ms still hits the hard 5s overall ceiling.
    let mut slow_clock = X11IncrReadClock::default_transfer();
    for step in 1..=12u64 {
        let elapsed = Duration::from_millis(step * 400);
        assert!(slow_clock.remaining_wait(elapsed).is_some());
        slow_clock.record_chunk_received(elapsed);
    }
    // At 4800ms, only 200ms remain before the 5000ms overall ceiling (not 600ms idle).
    assert_eq!(
        slow_clock.remaining_wait(Duration::from_millis(4800)),
        Some(Duration::from_millis(200))
    );
    assert_eq!(slow_clock.remaining_wait(Duration::from_millis(5000)), None);
}

#[test]
fn counterexample_x11_incr_cancel_on_slot_reuse_and_fail_closed_oversized_binary_read() {
    // 1. Reusing `(WIN_A, prop=1)` for a non-INCR request cancels the stale INCR transfer and
    //    unsubscribes WIN_A immediately so subsequent PropertyDelete cannot overwrite prop=1.
    let mut table: X11IncrWriteTable<u64, u64, u64> = X11IncrWriteTable::new(0x10, 4);
    assert_eq!(
        table
            .begin_transfer(
                0xA1,
                1,
                99,
                X11IncrWriteTransfer::new(vec![0xFF; 16], 4),
                10
            )
            .subscribe_window,
        Some(0xA1)
    );
    assert_eq!(table.cancel_transfer(0xA1, 1), Some(0xA1));
    assert!(!table.is_window_subscribed(0xA1));
    let mut emitted_stale_chunk = false;
    assert_eq!(
        table.on_property_delete(0xA1, 1, 20, |_, _| emitted_stale_chunk = true),
        None
    );
    assert!(
        !emitted_stale_chunk,
        "canceled INCR transfer must not emit stale chunks on later PropertyDelete"
    );

    // 2. Non-truncatable binary/PNG/native-format INCR stream exceeding `max_bytes` (via multi-chunk
    //    overflow OR single-chunk `bytes_after > 0`) must fail-closed with `None`, while an exact
    //    `max_bytes` payload followed by an empty sentinel completes cleanly.
    let mut exact_png = X11IncrReadAccumulator::new(8, true);
    assert_eq!(
        exact_png.push_chunk(42, 8, 1, &[1, 2, 3, 4], 0),
        X11IncrReadStep::Continue
    );
    assert_eq!(
        exact_png.push_chunk(42, 8, 1, &[5, 6, 7, 8], 0),
        X11IncrReadStep::Continue
    );
    assert_eq!(
        exact_png.push_chunk(42, 8, 1, &[], 0),
        X11IncrReadStep::Completed
    );
    assert_eq!(
        exact_png.finish(),
        Some((42, 8, 8, vec![1, 2, 3, 4, 5, 6, 7, 8]))
    );

    let mut oversized_png = X11IncrReadAccumulator::new(8, true);
    assert_eq!(
        oversized_png.push_chunk(42, 8, 1, &[1; 6], 0),
        X11IncrReadStep::Continue
    );
    assert_eq!(
        oversized_png.push_chunk(42, 8, 1, &[2; 4], 0),
        X11IncrReadStep::OversizedRejected
    );
    assert_eq!(oversized_png.finish(), None);

    let mut single_chunk_after = X11IncrReadAccumulator::new(8, true);
    assert_eq!(
        single_chunk_after.push_chunk(42, 8, 1, &[9; 8], 136),
        X11IncrReadStep::OversizedRejected
    );
    assert_eq!(single_chunk_after.finish(), None);

    // 3. Truncatable plain-text INCR stream caps bytes AND keeps `total_items == bytes.len()`.
    let mut truncated_text = X11IncrReadAccumulator::new(8, false);
    assert_eq!(
        truncated_text.push_chunk(42, 8, 1, b"hello", 0),
        X11IncrReadStep::Continue
    );
    assert_eq!(
        truncated_text.push_chunk(42, 8, 1, b" world!!!", 0),
        X11IncrReadStep::Truncated
    );
    assert_eq!(
        truncated_text.finish(),
        Some((42, 8, 8, b"hello wo".to_vec()))
    );
}
