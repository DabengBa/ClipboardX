#![forbid(unsafe_code)]
//! Pure content analysis for ClipboardX: streaming subtype inspection, color/URL/timestamp/
//! JWT/Base64/syntax parsers, semantic and sensitive-data detectors, layered preview redaction,
//! text hygiene and transforms, word segmentation, pinyin indexing, and the panic-isolation
//! bulkhead for untrusted payload parsers. No I/O and no storage access.
pub mod image_codec;
pub mod inspector;
pub mod isolation_bulkhead;
pub mod parsers;
pub mod password;
pub mod pinyin_index;
pub mod query;
pub mod redaction;
pub mod semantic;
pub mod text_hygiene;
pub mod text_transforms;
pub mod word_segmenter;
pub use image_codec::{BoundedBgraImage, decode_image_to_bgra_for_gpu};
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
pub use password::generate_strong_password;
pub use pinyin_index::build_pinyin_index;
pub use query::{
    MAX_HIGHLIGHT_RANGES, ParsedQuery, compile_safe_regex, compile_safe_regex_result,
    highlight_match_ranges, parse_query, tags_match_filter_groups, validate_query_regex,
};
pub use redaction::{
    DeterministicSpanDetector, LayeredPreviewRedactor, MAX_REDACTION_SCAN_BYTES, RedactionPolicy,
    SensitiveDetector, build_preview_redaction, has_high_confidence_secret,
    is_plausible_payment_card, is_valid_cn_national_id, mask_span_slice, redact_preview_text,
};
pub use semantic::{
    analyze_semantics, clean_url_tracking, detect_otp_code, detect_sensitive_credential, is_cidr,
    is_curl_command, is_email, is_ip_address, is_sql_statement, is_tracking_query_key,
    mask_sensitive_text, parse_cron_expression, shannon_entropy,
};
pub use text_hygiene::{
    MAX_REGEX_PATTERN_BYTES, extract_source_window_title_from_meta, format_bytes,
    is_high_confidence_secret_text, matches_any_ignore_regex, merge_plain_texts_in_order,
    sanitize_captured_source_window_title, sanitize_preview_text, validate_ignore_regex,
};
pub use text_transforms::{
    apply_text_transform, deduplicate_and_sort_lines, escape_string_quotes,
    merge_pdf_hard_wrapped_lines, split_identifier_words, unescape_string_quotes,
};
pub use word_segmenter::{
    MAX_WORD_EXPLODE_BYTES, MAX_WORD_EXPLODE_TOKENS, explode_text_tokens, join_exploded_tokens,
    join_selected_token_indices,
};
