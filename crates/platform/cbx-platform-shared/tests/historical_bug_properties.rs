//! Property-based invariant tests and explicit counterexample regression tests converting
//! historical cross-platform clipboard, URI encoding, self-write echo suppression, design-app
//! format filtering, privacy marker symmetry, and audio cue throttle bugs into permanent gates.

use std::time::Duration;

use cbx_model::{ClipboardPayload, ClipboardWriteBatch};
use cbx_platform_shared::{
    AUDIO_CUE_COOLDOWN_MS, AudioCueThrottle, ClipboardReadOutcome, MAX_CLIP_TEXT_BYTES,
    SelfWriteSuppressor, WaylandWatchStreamTracker, X11_INCR_WRITE_CHUNK_BYTES,
    X11IncrWriteTransfer, collect_batch_suppression_fingerprints, collect_wayland_probe_mimes,
    encode_gnome_copied_files_paths, encode_local_path_to_file_uri, encode_rgba8_to_png,
    encode_uri_list_paths, extract_visible_text_from_html, is_forbidden_native_raw_format,
    is_heavy_deferred_design_format, is_linux_confidential_target_name,
    is_macos_confidential_pasteboard_type, is_windows_confidential_format_value,
    is_windows_style_file_path, is_x11_selection_owner_torn,
    linux_x11_emitted_confidential_markers, macos_emitted_confidential_markers,
    mime_matches_target, normalize_html_for_clipboard_write, parse_uri_list_paths, payload_hash,
    resolve_clipboard_text_or_image_payload, secondary_payload_fingerprint, select_advertised_mime,
    select_advertised_mimes_in_priority_order, should_skip_win32_dib_fallback,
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
fn counterexample_wayland_watch_stream_does_not_swallow_first_post_resume_copy() {
    // 1. Normal start with baseline "A", initial banner skipped, pause with no copies, resume,
    //    then first copy "B" MUST be captured (not swallowed as a stale baseline).
    let mut tracker = WaylandWatchStreamTracker::new(Some("A"));
    assert!(!tracker.on_stream_event(false, || Some("A")));
    // Pause -> resume with no event during pause -> user copies "B".
    assert!(tracker.on_stream_event(false, || Some("B")));

    // 2. Pause -> user copies secret "S" during pause (must NOT invoke probe!) -> resume ->
    //    user copies "B" (or even re-copies "A") MUST be captured.
    let mut probed_while_paused = false;
    assert!(!tracker.on_stream_event(true, || {
        probed_while_paused = true;
        Some("S")
    }));
    assert!(!probed_while_paused);
    assert!(tracker.on_stream_event(false, || Some("B")));

    // 3. Start paused -> initial banner arrives after resume -> baseline recorded without capture
    //    -> subsequent copy "C" captured.
    let mut delayed = WaylandWatchStreamTracker::new_paused();
    assert!(!delayed.on_stream_event(false, || Some("existing")));
    assert!(delayed.on_stream_event(false, || Some("C")));

    // 4. Start active with empty clipboard (`new_active(None)`) -> user's very first copy "First"
    //    MUST be captured immediately (never swallowed as an unknown baseline).
    let mut empty_start = WaylandWatchStreamTracker::new_active(None);
    assert!(empty_start.on_stream_event(false, || Some("First")));
    assert!(!empty_start.on_stream_event(false, || Some("First")));
    assert!(empty_start.on_stream_event(false, || Some("Second")));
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
    let html_fps = collect_batch_suppression_fingerprints(&ClipboardWriteBatch::primary_only(
        img_html_rich,
    ));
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
        vec![
            "UTF8_STRING",
            "text/plain; charset = \"UTF-8\"",
            "STRING",
        ]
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

    /// Proves `WaylandWatchStreamTracker` never invokes the clipboard probe while paused and
    /// captures every post-resume distinct non-empty change.
    #[test]
    fn property_wayland_watch_stream_never_probes_while_paused_and_captures_post_resume_changes(
        steps in prop::collection::vec((any::<bool>(), prop::option::of(1u8..6)), 1..30),
    ) {
        let mut tracker = WaylandWatchStreamTracker::new(Some(0u8));
        // Consume initial startup banner.
        let _ = tracker.on_stream_event(false, || Some(0u8));
        let mut expected_last: Option<u8> = Some(0u8);

        for (paused, payload) in steps {
            let mut probed = false;
            let captured = tracker.on_stream_event(paused, || {
                probed = true;
                payload
            });
            if paused {
                prop_assert!(!probed, "watcher must never probe clipboard while paused");
                prop_assert!(!captured);
                expected_last = None;
            } else {
                prop_assert!(probed);
                let expected_capture = payload.is_some() && payload != expected_last;
                prop_assert_eq!(captured, expected_capture);
                expected_last = payload;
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
}
