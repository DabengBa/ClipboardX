//! Zero-GUI quick-paste slot resolution and delivery.
//!
//! Resolves 1-based clipboard history slots (`1..=9`, strictly excluding encrypted vault entries),
//! honors per-application plain-text rules and optional dual-channel image staging, writes under
//! self-write loop suppression, records usage, emits optional sound cues, and dispatches verified
//! native paste without spawning any UI window or GPU context.

use cbx_domain::QuickPasteTargetOverride;
use std::path::Path;
use std::sync::Arc;

use cbx_domain::{
    AppConfig, AppPasteFormatMode, ClipboardPayload, ClipboardWriteBatch, ClipboardXError,
    PasteActionMode, PlatformCapabilities, SoundCue, is_valid_quick_paste_slot,
};
use cbx_engine::{CoreEngineActor, ImagePasteStaging};
use cbx_platform::PlatformBundle;

use cbx_domain::{ForegroundWindowToken, PlatformError};

/// Outcome of a zero-GUI out-of-panel quick-paste slot invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadlessQuickPasteOutcome {
    /// Slot was out of `1..=9` range or history currently holds fewer than `slot` items.
    SlotEmpty,
    /// Clipboard was written; synthetic paste skipped (`CopyOnly` mode or unsupported display).
    CopiedOnly,
    /// Clipboard was written; synthetic paste skipped because OS Accessibility permission is absent.
    CopiedMissingAccessibility,
    /// Clipboard was written and native synthetic paste was enqueued onto the serial executor.
    Pasted,
}

/// Pure dispatch decision for Stage-2 synthetic auto-paste after Stage-1 clipboard write succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoPasteDispatch {
    /// Explicit copy-only invocation or user selected `CopyOnly` paste mode.
    SkipCopyOnly,
    /// Platform supports auto-paste right now; enqueue focus verification and keystroke emission.
    EnqueueVerifyAndPaste,
    /// Auto-paste is blocked solely because OS Accessibility permission has not been granted yet.
    BlockedMissingAccessibility,
    /// Auto-paste is unsupported by the display server (for example pure Wayland without EIS).
    DegradeSilentUnsupported,
}

/// Resolves which [`SoundCue`], if any, should play for an explicit clipboard copy or paste
/// invocation across keyboard shortcuts, mouse clicks, sequential queues, and drag-out actions.
pub const fn resolve_sound_cue_for_action(
    copy_only: bool,
    paste_mode: PasteActionMode,
    sound_on_copy: bool,
    sound_on_paste: bool,
) -> Option<SoundCue> {
    if copy_only || matches!(paste_mode, PasteActionMode::CopyOnly) {
        if sound_on_copy {
            Some(SoundCue::CopyCaptured)
        } else {
            None
        }
    } else if sound_on_paste {
        Some(SoundCue::PasteDispatched)
    } else {
        None
    }
}

/// Classifies how Stage-2 auto-paste should proceed without hiding missing Accessibility trust.
pub const fn classify_auto_paste_dispatch(
    copy_only: bool,
    paste_mode: PasteActionMode,
    caps: &PlatformCapabilities,
) -> AutoPasteDispatch {
    if copy_only || !matches!(paste_mode, PasteActionMode::AutoPaste) {
        AutoPasteDispatch::SkipCopyOnly
    } else if caps.auto_paste {
        AutoPasteDispatch::EnqueueVerifyAndPaste
    } else if caps.requires_accessibility_permission() {
        AutoPasteDispatch::BlockedMissingAccessibility
    } else {
        AutoPasteDispatch::DegradeSilentUnsupported
    }
}

/// Combines a matched per-application [`AppPasteFormatMode`] with the global plain-text default
/// and applies `shift_held` as an XOR temporary inversion override.
pub const fn resolve_app_rule_paste_plain_mode(
    app_format_mode: AppPasteFormatMode,
    global_plain_by_default: bool,
    shift_held: bool,
) -> bool {
    let base_plain = match app_format_mode {
        AppPasteFormatMode::FollowDefault => global_plain_by_default,
        AppPasteFormatMode::ForcePlainText => true,
        AppPasteFormatMode::PreferRichAndNative => false,
    };
    base_plain ^ shift_held
}

/// Stages a PNG file alongside an image clipboard batch when dual-channel image paste is enabled.
pub fn attach_dual_channel_staged_image(
    batch: &mut ClipboardWriteBatch,
    dual_channel_enabled: bool,
    effective_plain: bool,
    staging_dir: &Path,
) {
    if !dual_channel_enabled || effective_plain {
        return;
    }
    let ClipboardPayload::Image { ref png_bytes, .. } = batch.primary else {
        return;
    };
    match ImagePasteStaging::stage_png(staging_dir, png_bytes) {
        Ok(staged_path) => {
            batch
                .staged_file_paths
                .push(staged_path.to_string_lossy().into_owned());
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "dual-channel image paste staging failed; continuing with image-only clipboard write"
            );
        }
    }
}

/// Executes an out-of-panel `1..=9` history slot paste completely headless (zero GPU/UI).
#[expect(
    clippy::too_many_arguments,
    reason = "headless quick-paste coordinates engine, platform, guarded write and dispatch, config, staging dir, slot, target override, and mutation hook"
)]
pub fn execute_headless_quick_paste_slot<G>(
    engine: &CoreEngineActor,
    platform: &Arc<PlatformBundle>,
    write: impl FnOnce(&ClipboardWriteBatch) -> Result<G, PlatformError>,
    dispatch: impl FnOnce(Option<ForegroundWindowToken>, G) -> bool,
    cfg: &AppConfig,
    paste_staging_dir: &Path,
    slot: u8,
    target_override: Option<QuickPasteTargetOverride>,
    on_history_mutated: impl FnOnce(),
) -> Result<HeadlessQuickPasteOutcome, ClipboardXError> {
    if !is_valid_quick_paste_slot(slot) {
        return Ok(HeadlessQuickPasteOutcome::SlotEmpty);
    }
    let Some(clip_id) = engine.resolve_quick_paste_slot_clip_id(slot)? else {
        return Ok(HeadlessQuickPasteOutcome::SlotEmpty);
    };

    let caps = platform.capabilities();
    let (target_window, active_app) = match target_override {
        Some(ov) => (ov.window, ov.app_name),
        None => {
            if platform.window_focus.is_own_process_foreground() {
                (None, None)
            } else {
                let win = platform.window_focus.capture_foreground_window();
                let info = platform.window_focus.query_active_window_info();
                let app = info
                    .app_name
                    .or(info.app_id)
                    .filter(|name| !name.trim().is_empty());
                (win, app)
            }
        }
    };

    let app_format = platform
        .resolve_foreground_app_paste_format(&cfg.portable.app_paste_rules, active_app.as_deref());
    let effective_plain = resolve_app_rule_paste_plain_mode(
        app_format,
        cfg.portable.paste_plain_text_by_default,
        false,
    );

    let mut batch = engine.load_write_batch(clip_id, effective_plain, Some(caps.os_kind()))?;
    attach_dual_channel_staged_image(
        &mut batch,
        cfg.portable.dual_channel_image_paste,
        effective_plain,
        paste_staging_dir,
    );
    let guard = write(&batch)?;

    if engine
        .record_paste_usage(clip_id, active_app, cfg.portable.move_to_top_on_use)
        .unwrap_or(false)
    {
        on_history_mutated();
    }

    if let Some(cue) = resolve_sound_cue_for_action(
        false,
        cfg.portable.paste_mode,
        cfg.portable.sound_on_copy,
        cfg.portable.sound_on_paste,
    ) {
        platform.system.play_sound_cue(cue);
    }

    match classify_auto_paste_dispatch(false, cfg.portable.paste_mode, &caps) {
        AutoPasteDispatch::SkipCopyOnly | AutoPasteDispatch::DegradeSilentUnsupported => {
            Ok(HeadlessQuickPasteOutcome::CopiedOnly)
        }
        AutoPasteDispatch::BlockedMissingAccessibility => {
            Ok(HeadlessQuickPasteOutcome::CopiedMissingAccessibility)
        }
        AutoPasteDispatch::EnqueueVerifyAndPaste => {
            if (target_window.is_some() || !caps.foreground_window_capture)
                && dispatch(target_window, guard)
            {
                Ok(HeadlessQuickPasteOutcome::Pasted)
            } else {
                Ok(HeadlessQuickPasteOutcome::CopiedOnly)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use cbx_domain::{ClipboardWatchMode, VaultEntryDraft};

    use super::*;

    fn test_temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "cbx_quick_paste_{tag}_{}_{nanos}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn counterexample_quick_paste_slot_resolution_honors_pin_order_and_never_exposes_vault()
    -> Result<(), ClipboardXError> {
        let dir = test_temp_dir("order_vault");
        let paths = cbx_config::AppPaths::from_root(dir.clone());
        let cfg = AppConfig::default();
        let (engine, _creds) = crate::host::storage_worker::spawn_engine_actor(
            &paths,
            cfg,
            &PlatformCapabilities::windows_desktop(),
            true,
            None,
            || Ok(()),
        )?;

        // Populate encrypted vault first; quick-paste must strictly ignore vault entries.
        engine.init_vault_with_passphrase(b"test-vault-pass", false)?;
        let _ = engine.create_vault_entry(VaultEntryDraft {
            title: "Production Root".to_owned(),
            username: "root".to_owned(),
            password: "super-secret-password".to_owned(),
            login_url: String::new(),
            category: cbx_domain::VaultCategory::default(),
            note: String::new(),
            totp_secret: String::new(),
            auto_submit: false,
        })?;
        assert_eq!(engine.resolve_quick_paste_slot_clip_id(1)?, None);

        // Insert three clips and pin the oldest one so it must take slot 1.
        let id1 = engine.create_text_item("oldest-pinned", "", None)?;
        std::thread::sleep(std::time::Duration::from_millis(2));
        let id2 = engine.create_text_item("middle-item", "", None)?;
        std::thread::sleep(std::time::Duration::from_millis(2));
        let id3 = engine.create_text_item("newest-item", "", None)?;
        let _ = engine.pin_item(id1)?;

        assert_eq!(engine.resolve_quick_paste_slot_clip_id(1)?, Some(id1));
        assert_eq!(engine.resolve_quick_paste_slot_clip_id(2)?, Some(id3));
        assert_eq!(engine.resolve_quick_paste_slot_clip_id(3)?, Some(id2));
        assert_eq!(engine.resolve_quick_paste_slot_clip_id(4)?, None);
        assert_eq!(engine.resolve_quick_paste_slot_clip_id(0)?, None);
        assert_eq!(engine.resolve_quick_paste_slot_clip_id(10)?, None);

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn property_classify_auto_paste_dispatch_matches_capabilities_and_mode() {
        let caps_matrix = [
            PlatformCapabilities::windows_desktop(),
            PlatformCapabilities::macos_cocoa(true),
            PlatformCapabilities::macos_cocoa(false),
            PlatformCapabilities::linux_x11(),
            PlatformCapabilities::linux_wayland(
                true,
                ClipboardWatchMode::WaylandDataControlEventStream,
            ),
            PlatformCapabilities::linux_wayland(
                false,
                ClipboardWatchMode::WaylandDataControlEventStream,
            )
            .with_wayland_portal_auto_paste(true),
        ];

        for caps in &caps_matrix {
            for mode in [PasteActionMode::AutoPaste, PasteActionMode::CopyOnly] {
                for copy_only in [false, true] {
                    let decision = classify_auto_paste_dispatch(copy_only, mode, caps);
                    if copy_only || mode == PasteActionMode::CopyOnly {
                        assert_eq!(decision, AutoPasteDispatch::SkipCopyOnly);
                    } else if caps.auto_paste {
                        assert_eq!(decision, AutoPasteDispatch::EnqueueVerifyAndPaste);
                    } else if caps.requires_accessibility_permission() {
                        assert_eq!(decision, AutoPasteDispatch::BlockedMissingAccessibility);
                    } else {
                        assert_eq!(decision, AutoPasteDispatch::DegradeSilentUnsupported);
                    }
                }
            }
        }
    }
}
