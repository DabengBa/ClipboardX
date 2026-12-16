#![forbid(unsafe_code)]

//! Pure-safe core search, content inspection, SoA hot-index, and single-writer actor engine
//! for ClipboardX:
//! - Capability-driven OS directory resolution ([`AppPaths`]) and atomic TOML [`ConfigStore`]
//! - Offline `O(1)` streaming subtype inspection, color/URL/timestamp/JWT/Base64/syntax parsers,
//!   semantic detectors, and panic-isolated untrusted payload bulkheads
//! - Hybrid frecency + foreground-app search fusion, pinyin indexing, and bounded regex evaluation
//! - Structure-of-Arrays [`HotIndex`] with `u64` character-bitmask pre-filtering, wait-free
//!   [`RenderSnapshot`] publishing, and [`CoreEngineActor`]
//! - Password-free vault row projections, Ditto streaming migration, and encrypted `.cbx` archives

pub mod actor;
pub mod archive;
pub mod coalescer;
pub mod config;
pub mod ditto;
pub mod engine;
pub mod hot_index;
pub mod image_staging;
pub mod ingest_coalesce;
pub mod inspector;
pub mod isolation_bulkhead;
pub mod parsers;
pub mod paths;
pub mod pinyin_index;
pub mod redaction;
pub mod search;
mod search_match;
pub mod semantic;
pub mod service;
mod service_ingest;
#[cfg(feature = "sync")]
pub mod service_sync;
pub mod service_tags;
pub mod snapshot;
pub mod storage_migration;
pub mod text_hygiene;
pub mod text_transforms;
pub mod vault_service;
pub mod word_segmenter;

pub use actor::{CoreEngineActor, EngineCommand};
pub use archive::{
    CbxArchive, CbxExportStats, CbxImportStats, merge_imported_config_for_os,
    sanitize_config_for_archive,
};
pub use cbx_storage::detect_default_ditto_db_path;
#[cfg(feature = "sync")]
pub use cbx_sync::{
    E2eeSyncCoordinator, InMemorySyncTransport, LanDropConfig, LanDropServer, LanReceivedItem,
    LanSharedClip, QrEcLevel, QrMatrix, SyncError, SyncRunReport, SyncTransport, WebDavTransport,
    encode_qr_code,
};
pub use coalescer::{ClipboardCoalescer, CoalesceDecision};
pub use config::ConfigStore;
pub use ditto::{DittoImportStats, convert_dib_to_png_isolated, import_ditto_database};
pub use engine::{
    CoreEngine, DEFAULT_SNAPSHOT_QUERY_LIMIT, EngineWakeup, ViewFilterState,
    should_prune_retention_on_config_change, should_purge_otp_on_config_change,
};
pub use hot_index::{
    DEFAULT_HOT_INDEX_MAX_BYTES, DEFAULT_HOT_INDEX_SOFT_CAP, HotIndex, compute_haystack_char_mask,
    compute_query_required_mask, estimate_candidate_bytes,
};
pub use image_staging::{
    DEFAULT_IMAGE_STAGING_MAX_BYTES, DEFAULT_IMAGE_STAGING_MAX_FILES,
    DEFAULT_IMAGE_STAGING_MIN_AGE_SECS, ImagePasteStaging,
};
pub use ingest_coalesce::{
    IngestEventOutcome, TRANSIENT_BORROW_MAX_MS, TransientBorrowTracker,
    is_safe_to_retract_transient,
};
pub use inspector::{
    INSPECT_PREFIX_WINDOW_BYTES, InspectionResult, inspect_text, parse_data_image_uri,
    parse_hex_color_normalized, strip_tracking_params,
};
pub use isolation_bulkhead::run_isolated_parser;
pub use parsers::{
    ColorFormats, JwtParts, SyntaxTokenKind, TimestampFormats, UrlParts, compute_color_formats,
    decode_base64_bytes, decode_base64_utf8, decode_jwt, format_unix_timestamp,
    format_unix_timestamp_with_offset, parse_url_parts, tokenize_syntax,
};
pub use paths::{
    AppPaths, DataDirSource, PORTABLE_DATA_SUBDIR, PORTABLE_MARKER_FILES,
    STORAGE_LOCATION_POINTER_FILE, detect_portable_data_dir, extract_cli_data_dir_arg,
};
pub use pinyin_index::build_pinyin_index;
pub use redaction::{
    DeterministicSpanDetector, LayeredPreviewRedactor, MAX_REDACTION_SCAN_BYTES, RedactionPolicy,
    SensitiveDetector, build_preview_redaction, is_plausible_payment_card, is_valid_cn_national_id,
    mask_span_slice, redact_preview_text,
};
pub use search::{
    MAX_HIGHLIGHT_RANGES, MAX_REGEX_PATTERN_BYTES, ParsedQuery, SearchContext,
    columns_match_filter_tab, filter_and_rank_candidates, filter_and_rank_candidates_with_context,
    highlight_match_ranges, matches_filter_tab, parse_query, tags_match_filter_groups,
};
pub use semantic::{
    analyze_semantics, clean_url_tracking, detect_otp_code, detect_sensitive_credential, is_cidr,
    is_curl_command, is_email, is_ip_address, is_sql_statement, is_tracking_query_key,
    mask_sensitive_text, parse_cron_expression, shannon_entropy,
};
pub use service::{ClipboardService, DeletedClipSnapshot, UndoCaptureBudget};
#[cfg(feature = "sync")]
pub use service_sync::LAN_QUICK_DROP_SOURCE_APP;
pub use snapshot::{RenderSnapshot, SnapshotReadHandle};
pub use storage_migration::{
    MigrationNotice, MigrationNoticeKind, PendingStorageMigration, PlannedStorageSwitch,
    StorageLocationConfig, StorageSwitchMode, StorageSwitchValidationError,
    directory_contains_existing_dataset, estimate_migratable_bytes,
    inspect_and_plan_storage_switch, load_storage_location_config, plan_restore_default_storage,
    reconcile_pending_storage_migration_in, save_storage_location_config_atomic,
    stage_pending_storage_switch, storage_location_pointer_path, take_last_migration_notice,
};
pub use text_hygiene::{
    extract_source_window_title_from_meta, format_bytes, is_high_confidence_secret_text,
    matches_any_ignore_regex, merge_plain_texts_in_order, sanitize_captured_source_window_title,
    sanitize_preview_text, validate_ignore_regex,
};
pub use text_transforms::{
    apply_text_transform, deduplicate_and_sort_lines, escape_string_quotes,
    merge_pdf_hard_wrapped_lines, split_identifier_words, unescape_string_quotes,
};
pub use vault_service::VaultService;
pub use word_segmenter::{
    MAX_WORD_EXPLODE_BYTES, MAX_WORD_EXPLODE_TOKENS, explode_text_tokens, join_exploded_tokens,
    join_selected_token_indices,
};
