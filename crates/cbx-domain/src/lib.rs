#![forbid(unsafe_code)]

//! Single Source of Truth (SSOT) domain contract layer for ClipboardX.
//!
//! Centralizes domain models, hot/cold storage projections, strongly typed IDs,
//! theme semantic tokens, layout constants, shortcut actions, application settings,
//! multi-monitor display geometry, window roles,
//! standardized domain errors, and cross-subsystem event contracts.

pub mod autofill;
pub mod base64;
pub mod capabilities;
pub mod clip;
mod clip_title;
pub mod display_space;
pub mod error;
pub mod events;
pub mod hotkey_capture;
pub mod html_text;
pub mod image_budget;
pub mod interaction;
pub mod lan_drop;
pub mod native_drag;
pub mod ocr_plugin;
pub mod operations;
pub mod quick_paste;
pub mod redaction;
pub mod render_snapshot;
pub mod settings;
pub mod shortcuts;
pub mod sync_primitives;
pub mod sync_schedule;
pub mod sync_status;
pub mod theme;
pub mod tooling;
pub mod totp;
pub mod window_roles;
pub mod workflow;
pub mod write_receipt;

// Explicit root re-exports: every name below is intentionally part of the crate facade.
pub use autofill::{AutofillAction, VaultCopyField};
pub use base64::{
    decode_base64_bytes, decode_base64_strict, decode_base64_utf8, encode_base64_standard,
};
pub use capabilities::{
    CUSTOM_SHADOW_MARGIN_LOGICAL, CapabilityBlockReason, CapabilityDegradeReason, CapabilitySet,
    CapabilityState, ClipboardAccessPermission, ClipboardWatchMode, CompanionBridgeInstallReport,
    DesktopCompanionBridgeStatus, DisplaySession, HoverPopupSurfaceStrategy, InputCapabilitySource,
    OsKind, PlatformCapabilities, RESIZE_HANDLE_OUTER_HIT_SLOP_LOGICAL, RuntimeCapabilityState,
    SecretStorePolicy, SelfUpdateStrategy, ShellPolicy, VaultAutofillBlock, VaultAutofillPlan,
    current_release_platform_key, release_platform_key_for,
};
pub use clip::{
    BadgeTone, CANONICAL_MIME_IMAGE_PNG, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN,
    CANONICAL_MIME_TEXT_RTF, CANONICAL_MIME_URI_LIST, CapturedClipboardEvent, CapturedNativeFormat,
    ClipFormatDescriptor, ClipItem, ClipItemId, ClipKind, ClipSummary, ClipboardPayload,
    ClipboardSensitivity, ClipboardWriteBatch, CronDescription, FilterTab, FormatTier, Group,
    GroupId, MAX_GROUP_NAME_CHARS, MAX_SINGLE_NATIVE_FORMAT_BYTES, MAX_SOURCE_WINDOW_TITLE_CHARS,
    MAX_TOTAL_NATIVE_BATCH_BYTES, META_KEY_SOURCE_WINDOW_TITLE, PinMoveDirection, SemanticInsights,
    SemanticKind, SensitiveMatch, SmartSubtype, VaultCategory, VaultEntry, VaultEntryDraft,
    VaultEntryId, VaultFilterTab, VaultRowMeta, VaultSecretDetail, normalize_source_window_title,
    resolve_clip_badge, resolve_vault_monogram,
};
pub use display_space::{
    ActiveWindowInfo, BASE_DPI, HOVER_PREVIEW_FALLBACK_WORK_AREA, HoverPopupPlacement, RoundedBox,
    ScreenPoint, ScreenRect, WindowResizeEdge, clamp_origin_in_work_area,
    compute_hover_popup_layout, compute_transient_popup_origin, intersect_monitor_with_workarea,
    logical_x100_to_phys, phys_to_logical_x100, point_in_rect, rect_covers_display,
    select_work_area_for_point, work_span_bounds,
};
pub use error::{
    ArchiveError, ClipboardXError, ErrorCode, ErrorDetail, OcrError, PlatformError, Result,
    StorageError, UpdaterError,
};
pub use events::{
    BlobLifecycleLease, BlobStorePort, ClipboardEventHandler, DiskReclaimOutcome,
    ForegroundWindowToken, HotkeyEventKind, NativeTrayLabels, OcrOutput, OcrProvider, SecretStore,
    SimulatedKey, SingleInstanceWakeup, TrayAction, UpdateClient, UpdateReleaseInfo,
};
pub use hotkey_capture::{CapturedHotkeyEvent, HotkeyCaptureSubscription};
pub use html_text::{
    extract_visible_text_from_html, is_cf_html_header_line, normalize_html_for_clipboard_write,
};
pub use interaction::{
    BLIND_DRAG_THRESHOLD_LOGICAL_PX, BLIND_DRAG_THRESHOLD_SQ_F32, BlindDragMoveDecision,
    BlindDragOrigin, HotkeyKeyDecision, WindowInputArbiter, WindowInputPhase,
    blind_drag_threshold_sq_phys, extract_hotkey_main_key_lower, is_modifier_key_token,
};
pub use lan_drop::{DEFAULT_LAN_DROP_TTL_SECS, LanDropConfig, LanSharedClip};
pub use native_drag::{NativeDragBadgeVisual, NativeDragData, NativeDragOutcome};
pub use ocr_plugin::{InstalledOcrPlugin, OcrPluginManifest, OcrPluginProtocol};
pub use operations::{
    ActivationCancelReason, ActivationOutcome, ActivationPrecondition, BatchDeleteOutcome,
    BatchDeleteSummary, BatchRestoreOutcome, CbxExportStats, CbxImportStats, CheckedActivationKind,
    ClipVersionFingerprint, DEFAULT_SNAPSHOT_QUERY_LIMIT, DeletedClipSnapshot, DittoImportRun,
    DittoImportStats, DittoImportStep, MIN_LEGACY_AEAD_PASSPHRASE_BYTES, NewFormatRecord,
    RestoreItemOutcome, RestoreItemStatus, UndoCaptureBudget, VaultFailureKind,
    VaultPassphraseChangePlan, ViewFilterState,
};
pub use quick_paste::{
    QUICK_PASTE_SLOT_COUNT, QUICK_PASTE_SLOT_MAX, QUICK_PASTE_SLOT_MIN, QuickPasteHotkeyPrefix,
    QuickPasteTargetOverride, is_valid_quick_paste_slot, parse_quick_paste_slot,
};
pub use redaction::{
    PreviewRedaction, RedactionLayer, RedactionSpan, SensitiveKind, detect_otp_code,
};
pub use render_snapshot::{
    DataRevision, DatasetEpoch, FIRST_SCREEN_ALIAS_MAX_BYTES, FIRST_SCREEN_MAX_BYTES,
    FIRST_SCREEN_MAX_ITEMS, FIRST_SCREEN_MAX_TAGS, FIRST_SCREEN_META_JSON_MAX_BYTES,
    FIRST_SCREEN_OCR_TEXT_MAX_BYTES, FIRST_SCREEN_PREVIEW_TEXT_MAX_BYTES,
    FIRST_SCREEN_TAG_MAX_BYTES, FirstScreenProjection, HistoryProjection, HistoryQueryOutcome,
    PrivacyEpoch, ProjectionRevision, QueryGeneration, QueryOutcome, QueryRejectReason,
    QueryRequest, RenderSnapshot, VaultEpoch, ViewInstanceId, estimate_clip_summary_bytes,
    project_summary_for_first_screen, truncate_utf8_bytes,
};
pub use settings::{
    AppConfig, CapsuleExpandTrigger, HotkeyTriggerMode, ListItemStyle, LocalMachineConfig, Locale,
    OcrLanguageStrategy, PasteActionMode, PortablePreferences, RenderPreference, RetentionPolicy,
    SavedCapsule, SavedCapsuleAnchor, SettingsTab, SoundCue, UpdateChannel, VaultAuthOrigin,
    VaultAuthTicket, VaultLockReason, VaultPolicyChangeOutcome, VaultTrustedUnlockOrigin,
    VaultUnlockPolicy, WebDavSyncCadence, WindowBlurBehavior, WindowGeometryState,
    WindowPopupPosition,
};
pub use shortcuts::{
    FOOTER_HINTS_DUAL, FOOTER_HINTS_SLIM, FooterHintSpec, PassivePanelKeyEvent, SHORTCUT_SPECS,
    ShortcutAction, ShortcutSpec, cheatsheet_delete_and_undo_label,
    cheatsheet_edit_content_and_alias_label, cheatsheet_enter_pair_label,
    cheatsheet_extend_selection_label, cheatsheet_filter_tab_cycle_label,
    cheatsheet_group_assign_and_filter_label, cheatsheet_pin_and_favorite_label,
    cheatsheet_pin_reorder_label, cheatsheet_quick_paste_range_label,
    cheatsheet_search_and_compact_label, classify_passive_overlay_key,
    classify_passive_overlay_key_with_residual, is_passive_navigation_or_control_key,
    resolve_panel_shortcut,
};
pub use sync_primitives::{
    ClipLifecycleState, HlcClock, HlcTimestamp, SyncOpKind, UuidV7, local_hlc_node_id,
};
pub use sync_schedule::{AutoSyncTriggerKind, AutoWebDavSyncScheduler};
pub use sync_status::{
    SyncCompletionStatus, SyncDirection, SyncRunReport, WebDavSyncStatusRecord, WebDavSyncTrigger,
};
pub use theme::{
    CATPPUCCIN_LATTE_TOKENS, CATPPUCCIN_MOCHA_TOKENS, DsRadius, DsType, LayoutSpec,
    MINIMAL_LIGHT_TOKENS, ONE_DARK_TOKENS, RgbColor, ThemeId, ThemeMode, ThemeSignature,
    ThemeTokens,
};
pub use tooling::{
    DEFAULT_COLOR_PICKER_GRID_RADIUS, ExplodedWordResult, ExplodedWordToken,
    MAX_COLOR_PICKER_GRID_RADIUS, PendingEvictionStats, ScreenPixelGrid, TagSummary,
    WordExplodeJoinMode, WordExplodeMode, WordTokenKind,
};
pub use totp::{TotpSnapshot, evaluate_totp_at, has_valid_totp_secret};
pub use window_roles::{
    OVERLAY_CARD_SHADOW_MARGIN, WAYLAND_DESKTOP_APP_ID, WindowDecoration, WindowLayer, WindowRole,
    WindowSpec,
};
pub use workflow::{
    AppPasteFormatMode, AppPasteRule, AppPasteShortcutMode, MouseTriggerButton, TextTransformKind,
};
pub use write_receipt::{
    BatchCommitStepReceipt, BatchDeleteCommand, CommandId, CreateTextCommand,
    CreateVaultEntryCommand, DeleteItemCommand, DeleteItemSummary, DeleteVaultEntryCommand,
    PinItemCommand, ProjectionHealth, ProjectionPendingKind, RestoreDeletedBatchCommand,
    SyncApplyReceipt, SyncEventApplyOutcome, SyncEventApplyStatus, UpdateItemTextCommand,
    UpdateVaultEntryCommand, WriteOutcome, WriteRejectReason,
};
