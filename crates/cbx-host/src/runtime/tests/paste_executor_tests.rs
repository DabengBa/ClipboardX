use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::runtime::components::PendingAutoPaste;
use crate::runtime::paste_handoff::{matches_handoff_target, take_pending_paste};
use cbx_domain::{ClipboardWriteBatch, PlatformCapabilities};

use super::*;

#[test]
fn deferred_handoff_cannot_take_a_newer_request_or_change_its_target() {
    let stale = PasteHandoff {
        session: 1,
        request: Some(9),
        target: Some(ForegroundWindowToken(15)),
        watermark: 10,
    };
    let target = Some(ForegroundWindowToken(15));
    let current = PasteHandoff {
        session: 2,
        request: Some(10),
        target,
        watermark: 11,
    };
    let mut queue = Some(PendingAutoPaste {
        handoff: current,
        label: "test paste",
    });
    assert!(take_pending_paste(&mut queue, stale).is_none());
    assert!(
        take_pending_paste(
            &mut queue,
            PasteHandoff {
                session: 2,
                request: Some(9),
                target,
                watermark: 10,
            },
        )
        .is_none()
    );
    let request = take_pending_paste(&mut queue, current).expect("current paste remains queued");
    assert!(!matches_handoff_target(
        &request,
        Some(ForegroundWindowToken(16))
    ));
    assert!(!matches_handoff_target(&request, None));
    assert!(matches_handoff_target(&request, target));
    let tokenless = PendingAutoPaste {
        handoff: PasteHandoff {
            target: None,
            ..request.handoff
        },
        ..request
    };
    assert!(matches_handoff_target(&tokenless, None));
    assert!(!matches_handoff_target(&tokenless, target));
    assert!(queue.is_none());
}

#[test]
fn paste_executor_serializes_rapid_back_to_back_jobs_without_interleaving() {
    let executor = PasteExecutor::new();
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));
    let completed_order = Arc::new(Mutex::new(Vec::<usize>::new()));
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);

    for seq in 0..12usize {
        let in_flight_ref = Arc::clone(&in_flight);
        let max_ref = Arc::clone(&max_concurrent);
        let order_ref = Arc::clone(&completed_order);
        let done_ref = (seq == 11).then(|| done_tx.clone());

        assert!(
            executor
                .enqueue(move || {
                    let active = in_flight_ref.fetch_add(1, Ordering::AcqRel) + 1;
                    max_ref.fetch_max(active, Ordering::AcqRel);
                    thread::sleep(Duration::from_millis(3));
                    if let Ok(mut list) = order_ref.lock() {
                        list.push(seq);
                    }
                    in_flight_ref.fetch_sub(1, Ordering::AcqRel);
                    if let Some(tx) = done_ref {
                        let _ = tx.send(());
                    }
                })
                .is_ok()
        );
    }

    assert!(done_rx.recv_timeout(Duration::from_secs(3)).is_ok());
    assert_eq!(max_concurrent.load(Ordering::Acquire), 1);
    let observed = completed_order
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    assert_eq!(observed, (0..12).collect::<Vec<_>>());
}

#[test]
fn dual_channel_image_paste_stages_png_when_enabled_and_degrades_cleanly_on_io_error() {
    let dir = std::env::temp_dir().join(format!(
        "cbx_paste_dual_img_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let staging_dir = dir.join("paste_staging");
    let sample_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();

    // Disabled toggle leaves `staged_file_paths` empty.
    let mut disabled_batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
        png_bytes: sample_png.clone(),
        width: 16,
        height: 16,
    });
    attach_dual_channel_staged_image(&mut disabled_batch, false, false, &staging_dir);
    assert!(disabled_batch.staged_file_paths.is_empty());

    // Plain-text mode leaves `staged_file_paths` empty.
    let mut plain_batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
        png_bytes: sample_png.clone(),
        width: 16,
        height: 16,
    });
    attach_dual_channel_staged_image(&mut plain_batch, true, true, &staging_dir);
    assert!(plain_batch.staged_file_paths.is_empty());

    // Enabled image paste populates `staged_file_paths` with a live on-disk PNG.
    let mut active_batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
        png_bytes: sample_png.clone(),
        width: 16,
        height: 16,
    });
    attach_dual_channel_staged_image(&mut active_batch, true, false, &staging_dir);
    assert_eq!(active_batch.staged_file_paths.len(), 1);
    assert!(Path::new(&active_batch.staged_file_paths[0]).is_file());

    // Blocking staging directory with a regular file degrades gracefully without panicking.
    let blocked_parent = dir.join("not_a_dir");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(&blocked_parent, b"file");
    let mut fallback_batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
        png_bytes: sample_png,
        width: 16,
        height: 16,
    });
    attach_dual_channel_staged_image(&mut fallback_batch, true, false, &blocked_parent);
    assert!(fallback_batch.staged_file_paths.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn app_rule_paste_plain_mode_honors_rule_override_and_shift_xor() {
    assert!(!AppRuntime::resolve_app_rule_paste_plain_mode(
        AppPasteFormatMode::FollowDefault,
        false,
        false,
    ));
    assert!(AppRuntime::resolve_app_rule_paste_plain_mode(
        AppPasteFormatMode::FollowDefault,
        true,
        false,
    ));
    assert!(AppRuntime::resolve_app_rule_paste_plain_mode(
        AppPasteFormatMode::ForcePlainText,
        false,
        false,
    ));
    assert!(!AppRuntime::resolve_app_rule_paste_plain_mode(
        AppPasteFormatMode::ForcePlainText,
        false,
        true,
    ));
    assert!(!AppRuntime::resolve_app_rule_paste_plain_mode(
        AppPasteFormatMode::PreferRichAndNative,
        true,
        false,
    ));
    assert!(AppRuntime::resolve_app_rule_paste_plain_mode(
        AppPasteFormatMode::PreferRichAndNative,
        true,
        true,
    ));
}

#[test]
fn counterexample_macos_untrusted_accessibility_emits_guidance_instead_of_silent_skip() {
    let macos_untrusted = PlatformCapabilities::macos_cocoa(false);
    assert!(!macos_untrusted.auto_paste);
    assert!(macos_untrusted.requires_accessibility_permission());
    assert_eq!(
        classify_auto_paste_dispatch(false, PasteActionMode::AutoPaste, &macos_untrusted),
        AutoPasteDispatch::BlockedMissingAccessibility,
    );
    assert!(
        toast_message_for_platform_error(&PlatformError::AccessibilityPermissionDenied).is_some()
    );
}

#[test]
fn property_auto_paste_dispatch_invariants_across_modes_and_capabilities() {
    let sessions = [
        PlatformCapabilities::windows_desktop(),
        PlatformCapabilities::macos_cocoa(true),
        PlatformCapabilities::macos_cocoa(false),
        PlatformCapabilities::linux_x11(),
        PlatformCapabilities::linux_wayland(
            false,
            cbx_domain::ClipboardWatchMode::WaylandDataControlEventStream,
        ),
        PlatformCapabilities::linux_wayland(
            false,
            cbx_domain::ClipboardWatchMode::WaylandDataControlEventStream,
        )
        .with_wayland_portal_auto_paste(true),
    ];
    for caps in &sessions {
        for copy_only in [false, true] {
            for paste_mode in [PasteActionMode::AutoPaste, PasteActionMode::CopyOnly] {
                let outcome = classify_auto_paste_dispatch(copy_only, paste_mode, caps);
                if copy_only || paste_mode == PasteActionMode::CopyOnly {
                    assert_eq!(outcome, AutoPasteDispatch::SkipCopyOnly);
                } else if caps.auto_paste {
                    assert_eq!(outcome, AutoPasteDispatch::EnqueueVerifyAndPaste);
                } else if caps.requires_accessibility_permission() {
                    assert_eq!(outcome, AutoPasteDispatch::BlockedMissingAccessibility);
                } else {
                    assert_eq!(outcome, AutoPasteDispatch::DegradeSilentUnsupported);
                }
            }
        }
    }
}

#[test]
fn counterexample_mouse_copy_only_and_paste_actions_emit_consistent_sound_cues() {
    assert_eq!(
        resolve_sound_cue_for_action(true, PasteActionMode::AutoPaste, true, false),
        Some(SoundCue::CopyCaptured)
    );
    assert_eq!(
        resolve_sound_cue_for_action(false, PasteActionMode::CopyOnly, true, true),
        Some(SoundCue::CopyCaptured)
    );
    assert_eq!(
        resolve_sound_cue_for_action(false, PasteActionMode::AutoPaste, false, true),
        Some(SoundCue::PasteDispatched)
    );
    assert_eq!(
        resolve_sound_cue_for_action(true, PasteActionMode::AutoPaste, false, true),
        None
    );
}

#[test]
fn property_sound_cue_resolution_is_total_and_respects_independent_toggles() {
    for copy_only in [false, true] {
        for paste_mode in [PasteActionMode::AutoPaste, PasteActionMode::CopyOnly] {
            for sound_on_copy in [false, true] {
                for sound_on_paste in [false, true] {
                    let cue = resolve_sound_cue_for_action(
                        copy_only,
                        paste_mode,
                        sound_on_copy,
                        sound_on_paste,
                    );
                    let is_copy_semantic = copy_only || paste_mode == PasteActionMode::CopyOnly;
                    if is_copy_semantic {
                        assert_eq!(cue, sound_on_copy.then_some(SoundCue::CopyCaptured));
                    } else {
                        assert_eq!(cue, sound_on_paste.then_some(SoundCue::PasteDispatched));
                    }
                }
            }
        }
    }
}

#[test]
fn counterexample_gnome_bridge_reports_no_foreground_capture_and_tokenless_route_pastes_directly() {
    use cbx_domain::{ClipboardWatchMode, DesktopCompanionBridgeStatus};
    // Model the real Linux classifier output: bridge Active + RemoteDesktop/EIS available.
    let bridged =
        PlatformCapabilities::linux_wayland(true, ClipboardWatchMode::WaylandGnomeShellBridge)
            .with_wayland_portal_auto_paste(true)
            .with_companion_bridge_status(DesktopCompanionBridgeStatus::Active);
    assert!(
        !bridged.foreground_window_capture,
        "GNOME companion bridge must not claim foreground token capture"
    );
    assert!(
        bridged.auto_paste,
        "RemoteDesktop/EIS enables synthetic input"
    );
    assert_eq!(
        resolve_auto_paste_route(&bridged, None),
        AutoPasteRoute::TokenlessDirect,
        "tokenless GNOME/EIS auto-paste must inject directly instead of silently skipping"
    );
    assert_eq!(
        resolve_auto_paste_route(&bridged, Some(ForegroundWindowToken(42))),
        AutoPasteRoute::Targeted(ForegroundWindowToken(42))
    );
    // Pure Wayland without auto_paste remains clipboard-only when no token exists.
    let restricted = PlatformCapabilities::linux_wayland(
        false,
        ClipboardWatchMode::WaylandDataControlEventStream,
    );
    assert!(!restricted.auto_paste);
    assert_eq!(
        resolve_auto_paste_route(&restricted, None),
        AutoPasteRoute::SkipNoTarget
    );
}

#[test]
fn counterexample_queued_paste_is_dropped_once_a_newer_session_starts() {
    let current = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(7));
    let guard = super::PasteSessionGuard {
        current: std::sync::Arc::clone(&current),
        requested: 7,
        owner: Arc::new(AutoPasteState::default()),
        watermark: 0,
    };
    assert!(
        guard.still_current("test"),
        "the requesting session may paste"
    );
    current.store(8, Ordering::Release);
    assert!(
        !guard.still_current("test"),
        "a re-summon before the worker runs must cancel the paste"
    );
}
