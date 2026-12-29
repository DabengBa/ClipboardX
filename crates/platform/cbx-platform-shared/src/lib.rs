#![forbid(unsafe_code)]

//! Unified pure-safe OS platform contracts, clipboard codecs, privacy markers, drag-out encoders,
//! keycode tables, hotkey slot planning, single-instance locks, and desktop capability traits.

pub mod audio_cue;
pub mod clipboard;
pub mod desktop;
pub mod display;
pub mod drag;
pub mod input;
pub mod system;
pub mod unc_path;
pub mod window_focus;
pub mod window_frame;
pub mod window_identity;
pub mod window_state;

// Explicit root re-exports: every name below is intentionally part of the crate facade.
pub use audio_cue::{
    AUDIO_CUE_COOLDOWN_MS, AUDIO_CUE_SAMPLE_RATE_HZ, AUDIO_CUE_WAKEUP_PILOT_MS, AudioCueThrottle,
    sound_cue_pcm_bytes, sound_cue_wav_bytes, try_acquire_global_audio_cue_slot,
};
pub use clipboard::ConfidentialWrite;
pub use clipboard::OWNED_CONFIDENTIAL_CLIPBOARD_FORMAT;
pub use clipboard::{
    AtomicClipboardTextSnapshot, AtomicTextResolution, AtomicTextSnapshotResult,
    AutofillTargetDriver, CANONICAL_HANDLED_CLIPBOARD_FORMATS, CLIPBOARD_LOCK_MAX_ATTEMPTS,
    CLIPBOARD_LOCK_RETRY_DELAY, CaptureGate, ClipboardBackend, ClipboardCaptureOutcome,
    ClipboardReadOutcome, ClipboardSequenceTracker, ClipboardWatchSubscription,
    DELAY_SAVING_BACKOFF_MS, EmittedConfidentialMarker, EncodedImageFormat,
    FALLBACK_FINGERPRINT_TTL, ForegroundWindowProbe, HAZARDOUS_NATIVE_CLIPBOARD_FORMATS,
    LINUX_CONFIDENTIAL_TARGET_NAMES, LINUX_KDE_PASSWORD_MANAGER_HINT_TARGET,
    LINUX_KDE_PASSWORD_MANAGER_HINT_VALUE, MACOS_CONFIDENTIAL_PASTEBOARD_TYPES,
    MACOS_EMITTED_CONFIDENTIAL_PASTEBOARD_TYPES, MACOS_FILE_URL_PASTEBOARD_TYPES,
    MACOS_HTML_PASTEBOARD_TYPES, MACOS_LEGACY_FILENAMES_PASTEBOARD_TYPES,
    MACOS_PLAIN_TEXT_PASTEBOARD_TYPES, MACOS_PNG_PASTEBOARD_TYPES, MACOS_RTF_PASTEBOARD_TYPES,
    MACOS_TIFF_PASTEBOARD_TYPES, MAX_CLIP_TEXT_BYTES, MAX_IMAGE_DECODE_DIMENSION,
    MAX_IMAGE_DECODE_PIXELS, MAX_IMAGE_FILE_READ_BYTES, MacosBoundedReadOutcome,
    MacosPasteboardReadPlan, NativeChangeProcessor, NativeClipboardProbe,
    NativeFormatBudgetCollector, PNG_MAGIC_HEADER, PreviewableImageFile, RawClipboardData,
    SEQUENCE_SUPPRESS_TTL, SelfWriteInProgressGuard, SelfWriteSuppressor,
    WIN_FORMAT_CAN_INCLUDE_IN_HISTORY, WIN_FORMAT_CAN_UPLOAD_TO_CLOUD,
    WIN_FORMAT_CLIPBOARD_VIEWER_IGNORE, WIN_FORMAT_EXCLUDE_MONITOR,
    WINDOWS_DWORD_FLAG_CONFIDENTIAL_FORMATS, WINDOWS_PRESENCE_CONFIDENTIAL_FORMATS,
    WaylandImagePollThrottle, WaylandWatchStreamTracker, WindowsPlainTextCorruption,
    WindowsPrivacyRuleKind, autofill, batch_fallback_suppression_ttl, classify_raw_clipboard_data,
    clipboard_backoff_ms_for_window, clipboard_read_backoff_ms_for_app,
    collect_batch_suppression_fingerprints, collect_wayland_probe_mimes,
    compute_wayland_formats_hash, compute_wayland_probe_fingerprint, corruption,
    decode_file_uri_path, decode_macos_utf16_pasteboard_bytes, decode_win32_dib_to_png,
    detect_corrupted_windows_plain_text, dimensions_within_decode_budget,
    encode_gnome_copied_files_paths, encode_local_path_to_file_uri, encode_png_to_win32_dib,
    encode_rgba8_to_png, encode_uri_list_paths, execute_account_autofill, execute_secret_autofill,
    execute_secret_autofill_guarded, execute_suppressed_clear, execute_suppressed_write,
    execute_suppressed_write_batch, extract_visible_text_from_html, gate,
    has_deferred_word_link_formats, has_delay_saving_format, has_substantive_html,
    has_substantive_rtf, html_codec, image_io, is_clipboard_sequence_superseded,
    is_file_manager_app, is_forbidden_native_raw_format, is_heavy_deferred_design_format,
    is_internal_paste_staging_path, is_linux_confidential_target_name,
    is_macos_confidential_pasteboard_type, is_macos_nsstring_within_byte_budget,
    is_macos_utf16_pasteboard_uti, is_pasteboard_change_count_torn,
    is_private_browser_window_title, is_supported_image_file_path,
    is_windows_confidential_format_value, is_windows_dword_flag_confidential_format,
    is_windows_presence_confidential_format, is_windows_style_file_path,
    linux_x11_emitted_confidential_markers, load_image_file_as_png_bytes,
    load_image_file_as_png_with_dims, macos_emitted_confidential_markers,
    macos_utf16_raw_byte_budget, mime_matches_target, next_watcher_backoff_ms,
    normalize_html_for_clipboard_write, parse_uri_list_paths, payload_hash,
    plan_macos_pasteboard_read, prefer_rich_text_over_image, privacy_markers,
    probe_previewable_image_file, read_bounded_image_file_bytes, read_first_declared_macos_uti,
    read_png_ihdr_dimensions, require_vault_autofill_plan, resolve_atomic_text_snapshot,
    resolve_clipboard_image_payload, resolve_clipboard_text_or_image_payload, retry_clipboard_op,
    retry_clipboard_op_with, secondary_payload_fingerprint, select_advertised_mime,
    select_advertised_mimes_in_priority_order, select_declared_macos_pasteboard_utis,
    should_fallback_to_macos_tiff, should_promote_image_file_to_image,
    should_resync_wayland_baseline, should_skip_deferred_image_read, should_skip_file_list_capture,
    should_skip_win32_dib_fallback, single_image_file_path_from_payload, sleep_interruptible,
    trim_utf8_bytes_to_char_boundary, utf8, validate_macos_richtext_write_outcome, watcher,
    windows_emitted_confidential_markers, windows_privacy_rule_kind, wrap_windows_cf_html,
};
pub use clipboard::{CONFIDENTIAL_CLIPBOARD_TTL, ClipboardWriteReceipt};
pub use desktop::{
    BRAND_TRAY_ICON_PNG, BRAND_TRAY_TEMPLATE_PNG, DesktopBackend, DesktopCapabilityChangeSink,
    DesktopCapabilitySubscription, FileSingleInstanceLock, SINGLE_INSTANCE_LOCK_FILE_NAME,
    ShutdownFlushHook, ShutdownFlushSlot, ShutdownHookGuard, SingleInstanceLockError,
    TRAY_APP_TITLE, TRAY_ICON_ID, TrayCallbackDispatchSlot, TrayController, WinVTakeover,
    clear_stale_single_instance_wakeup, current_explicit_data_dir, data_dir_instance_hash,
    explicit_data_dir_from, format_autostart_app_path, format_freedesktop_desktop_exec_arg,
    is_explorer_win_v_disabled_in_value, is_windows_startup_approved_bytes, lock_path_for_data_dir,
    poll_single_instance_wakeup, resolve_autostart_executable_path,
    resolve_single_instance_lock_path_with_env, send_single_instance_wakeup,
    sync_launch_at_startup_for_os, update_explorer_disabled_hotkeys_value,
    validate_autostart_executable_path,
};
pub use display::{
    DisplayBackend, NoopDisplayBackend, RootClippedGridRegion, clamp_color_picker_grid_radius,
    compute_root_clipped_grid_region, compute_virtual_desktop_clipped_grid_region,
    decode_bgra32_grid_to_rgb, decode_rgba32_grid_to_rgb, extract_masked_pixel_rgb, is_wayland_env,
    is_wayland_env_from_process, max_scale_factor_across_monitors, parse_net_workarea_quads,
    parse_wm_class_bytes, should_use_linux_wayland_backends,
    should_use_linux_wayland_backends_from_process, should_use_x11_own_window_bridge,
    x11_moveresize_direction,
};
pub use drag::{
    ActiveNativeDragGuard, DRAG_BADGE_BITMAP_DIM, DROPFILES_HEADER_BYTES, DragBackend,
    NATIVE_DRAG_STALE_TIMEOUT_MS, cleanup_stale_temp_drag_pngs, cleanup_temp_drag_dir_older_than,
    encode_drop_files, encode_unicode_text, encode_uri_list, is_drag_timestamp_stale, is_http_url,
    is_native_drag_active, mark_native_drag_finished, mark_native_drag_started,
    rasterize_drag_badge_bgra, rasterize_drag_badge_rgba, temp_drag_dir, write_temp_drag_png,
    write_temp_drag_png_in,
};
pub use input::{
    BUILTIN_CTRL_SHIFT_V_TERMINALS, CanonicalKey, ChordKey, ChordKeyStep, DrainProgress,
    GlobalHotkeyDispatchSlot, GlobalHotkeySlots, HANDOFF_QUEUE_CAP, HandoffPhase, HeldKey,
    HeldModifierKeys, HeldVerdict, HookStreamModifierTracker, HotkeyDispatchGenerationGuard,
    HotkeyModifiers, HotkeyRegistrationIssue, HotkeyRegistrationIssueCallback, HotkeyReleaseEvent,
    HotkeyReleaseSink, HotkeySubscription, HotkeyTriggerStateMachine, ImeTextState, InputBackend,
    KeystrokeHandoffGate, MACOS_VK_ANSI_V, MACOS_VK_ESCAPE, MACOS_VK_RETURN, MACOS_VK_SPACE,
    MACOS_VK_TAB, OrdinaryPasteDispatch, PASSIVE_SUMMON_VISIBILITY_GRACE_MS, ParsedGlobalHotkey,
    ParsedHotkeySpec, PassiveHookSessionEval, PassiveOverlayEpoch, PassiveOverlaySession,
    PassiveOverlayWakeupCallback, PassiveSessionPhase, PasteShortcut, PlannedHookBinding,
    PointerButton, PointerButtonEvent, PointerButtonSink, PointerMotionSink, QuirkAction,
    QuirkEngine, QuirkOsFilter, QuirkPlan, QuirkRule, RECENT_SUMMON_MODIFIER_INHERIT_MS,
    SlotRegistrationPlan, TriggerOutcome, TriggerSessionId, XK_ALT_L, XK_ALT_R, XK_CONTROL_L,
    XK_CONTROL_R, XK_SHIFT_L, XK_SHIFT_R, XK_SUPER_L, XK_SUPER_R, decode_hotkey_modifiers,
    encode_hotkey_modifiers, has_conflicting_paste_modifiers, is_reserved_system_hotkey,
    is_reserved_system_hotkey_for_os, is_reserved_system_key, is_reserved_system_key_for_os,
    is_safe_posix_override_mode, keymap, macos_virtual_keycode, normalize_quirk_app_id,
    orphaned_modifier_keyups, panel_text_input_ready, parse_global_hotkey_spec, parse_hotkey,
    parse_hotkey_spec, passive_session, paste_chord, plan_and_register_global_hotkeys,
    plan_modifier_aware_paste_steps, preferred_paste_shortcut_for_app, quirks,
    requires_native_text_input, resolve_hotkey_event, resolve_user_app_paste_format,
    split_hotkey_spec, user_pattern_matches_app, validate_global_hotkey_slots,
    validate_hotkey_policy, windows_vk_for_key, x11_keymap_has_keycode, x11_keysym_for_key,
};
pub use system::{
    CBX_APPIMAGE_LD_GUARD_ENV, CBX_APPIMAGE_LIB_DIR_ENV, CBX_HOST_LD_LIBRARY_PATH_ENV,
    CBX_HOST_LD_LIBRARY_PATH_SET_ENV, CleanRoomChildEnvPlan, CleanRoomLdAction, SystemBackend,
    UNIX_UTC_OFFSET_CACHE_TTL, UnavailableNativeOcrProvider, UtcOffsetCache,
    apply_clean_room_external_child_env, apply_clean_room_plan_to_command,
    build_configured_editor_invocation, is_async_launcher_editor, normalize_unix_shell_path_arg,
    parse_editor_command_tokens, parse_utc_offset_z, parse_utc_offset_z_checked,
    plan_clean_room_child_env, query_unix_utc_offset_seconds, resolve_linux_default_editor_command,
    spawn_detached_shell_command, swap_directories_with_rollback, validate_external_http_url,
    validate_reveal_path, write_private_scratch_file,
};
pub use unc_path::is_network_unc_path;
pub use window_focus::{
    FocusVerifyTiming, ForegroundChange, ForegroundChangeSink, ForegroundObservation,
    FullscreenChange, FullscreenChangeSink, WindowFocusBackend, restore_and_verify_foreground,
    verify_foreground_active,
};
pub use window_frame::{AtomicWindowTransitionGuard, WindowFrameBackend};
pub use window_identity::{KeyInjectionKind, NativeWindowHandle, wayland_window_app_id};
pub use window_state::{
    ResizeHandleLayout, SizeMoveEndSink, WindowChromeMetrics, WindowRoleRegistry,
    compute_min_track_outer_size, compute_resize_handle_layout,
    expand_visual_bounds_by_shadow_margin, global_window_chrome, global_window_roles,
    inset_visual_rect_by_shadow_margin, main_window_interactive_box, register_pin_sticker_in,
};
