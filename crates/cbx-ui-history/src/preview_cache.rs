//! Pure timeline-jump policy helpers, vault row filtering, bounded cold-preview LRU cache,
//! inline `data:image/*` decoding, and localized search placeholder lookup for `HistoryPanel`.

use std::collections::{HashMap, VecDeque};

use cbx_content::decode_image_to_bgra_for_gpu;
use cbx_content::parse_data_image_uri;
use cbx_content::parse_query;
use cbx_domain::{
    ClipItem, ClipItemId, ClipKind, ClipSummary, FilterTab, GroupId, SmartSubtype, VaultFilterTab,
    VaultRowMeta,
};
use gpui_kit::{ImageFormat, Pixels, Point};

use crate::preview::{
    PreparedPreview, decode_base64_bytes, format_bytes, slice_utf8_preview_window,
};
use cbx_ui_core::formatting::format_relative_time;
use cbx_ui_core::image_registry::CachedGpuImage;

use super::{INITIAL_FETCH_LIMIT, MAX_FETCH_LIMIT, RowEntry};

/// Maximum number of prepared clip preview pairs retained in [`BoundedPreviewCache`].
pub const MAX_ITEM_CACHE_ENTRIES: usize = 8;
/// Maximum total estimated RAM bytes retained across [`BoundedPreviewCache`] (`2 MiB`).
pub const MAX_ITEM_CACHE_BYTES: usize = 2 * 1024 * 1024;
/// Single items larger than `512 KiB` bypass preview caching so switching away frees their heap
/// payload immediately rather than pinning megabytes of raw logs or JSON in RAM.
pub const MAX_SINGLE_CACHED_ITEM_BYTES: usize = 512 * 1024;
/// Maximum encoded Base64 payload size accepted for inline `data:image/*` preview rendering.
const MAX_DATA_URI_IMAGE_CHARS: usize = 16 * 1024 * 1024;
/// Extra trailing rows loaded beyond a jumped clip so surrounding history context is immediately
/// scrollable below the focused item.
const TIMELINE_JUMP_TRAILING_BUFFER: usize = 40;

/// Encapsulates right-pane image inspection zoom, 1:1 mode, and drag-pan state bound to a
/// specific `(ClipItemId, content_hash)` pair.
///
/// Background list refreshes and metadata updates on the same clip preserve active inspection
/// state, whereas switching clips or replacing the underlying content hash resets cleanly.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageViewportState {
    bound_clip: Option<(ClipItemId, String)>,
    pub actual_size: bool,
    pub zoom_factor: f32,
    pub pan: (f32, f32),
    pub pan_drag: Option<(Point<Pixels>, (f32, f32))>,
}

impl Default for ImageViewportState {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageViewportState {
    pub const fn new() -> Self {
        Self {
            bound_clip: None,
            actual_size: false,
            zoom_factor: 1.0,
            pan: (0.0, 0.0),
            pan_drag: None,
        }
    }

    /// Reconciles the viewport binding with `(id, content_hash)`.
    ///
    /// Returns `true` when the binding changed and zoom/pan state was reset.
    pub fn sync_for_clip(&mut self, id: ClipItemId, content_hash: &str) -> bool {
        let same_content = self
            .bound_clip
            .as_ref()
            .is_some_and(|(bound_id, bound_hash)| *bound_id == id && bound_hash == content_hash);
        if same_content {
            return false;
        }
        self.reset_transform();
        self.bound_clip = Some((id, content_hash.to_owned()));
        true
    }

    /// Clears the clip binding and resets zoom, pan, and drag state back to fit-to-pane defaults.
    pub fn reset(&mut self) {
        self.bound_clip = None;
        self.reset_transform();
    }

    /// Toggles between fit-to-pane and `1:1` actual-size mode, clearing accumulated zoom/pan.
    pub fn toggle_actual_size(&mut self) {
        self.set_actual_size(!self.actual_size);
    }

    /// Sets fit-to-pane (`false`) or `1:1` actual-size (`true`) mode, clearing zoom/pan offsets.
    pub fn set_actual_size(&mut self, actual: bool) {
        self.actual_size = actual;
        self.zoom_factor = 1.0;
        self.pan = (0.0, 0.0);
        self.pan_drag = None;
    }

    pub const fn is_panning(&self) -> bool {
        self.pan_drag.is_some()
    }

    fn reset_transform(&mut self) {
        self.actual_size = false;
        self.zoom_factor = 1.0;
        self.pan = (0.0, 0.0);
        self.pan_drag = None;
    }
}

fn clean_summary_text(summary: &ClipSummary) -> String {
    if let Some(dt) = summary.derived_text.as_deref().filter(|s| !s.is_empty()) {
        let (window, _) = slice_utf8_preview_window(dt, 1024);
        let sanitized = cbx_content::sanitize_preview_text(window);
        if !sanitized.is_empty() {
            if sanitized.chars().count() > 180 {
                let mut truncated: String = sanitized.chars().take(180).collect();
                truncated.push('…');
                return truncated;
            }
            return sanitized;
        }
    }
    summary.preview_text.clone()
}

/// Resolves the display-time list row title and sensitivity flag for `summary`, applying dynamic
/// span-level redaction when `mask_sensitive` is active while keeping user aliases readable.
pub fn resolve_display_preview(summary: &ClipSummary, mask_sensitive: bool) -> (String, bool) {
    let raw = clean_summary_text(summary);
    let redaction = if matches!(summary.kind, ClipKind::Text | ClipKind::RichText) {
        cbx_content::redact_preview_text(&raw)
    } else {
        None
    };
    let is_sensitive = redaction.is_some();
    let alias_trimmed = summary.alias.trim();
    if !alias_trimmed.is_empty() {
        return (alias_trimmed.to_owned(), is_sensitive);
    }
    if mask_sensitive && let Some(redacted) = redaction {
        return (redacted.masked_text, true);
    }
    (raw, is_sensitive)
}

/// Resolves the concise `14px` micro-tag label placed at the start of a clip row's metadata line.
pub fn resolve_micro_type_tag_label(summary: &ClipSummary) -> String {
    if summary.kind == ClipKind::Image {
        let lower = summary.preview_text.to_ascii_lowercase();
        if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
            return "JPG".to_owned();
        }
        if lower.ends_with(".gif") {
            return "GIF".to_owned();
        }
        if lower.ends_with(".webp") {
            return "WEBP".to_owned();
        }
        return "PNG".to_owned();
    }
    if summary.kind == ClipKind::Files {
        return cbx_config::t!("row_tag.file").into_owned();
    }
    match summary.subtype {
        SmartSubtype::Url => "URL".to_owned(),
        SmartSubtype::Color => cbx_config::t!("row_tag.color").into_owned(),
        SmartSubtype::Jwt => "JWT".to_owned(),
        SmartSubtype::Timestamp => "TS".to_owned(),
        SmartSubtype::Json => "JSON".to_owned(),
        SmartSubtype::Code => {
            if let Some(lang) = summary.detected_lang.as_deref() {
                match lang.trim().to_ascii_lowercase().as_str() {
                    "sh" | "bash" | "zsh" | "shell" | "powershell" | "ps1" | "cmd" | "bat" => {
                        return "SH".to_owned();
                    }
                    "rust" | "rs" => return "RS".to_owned(),
                    "typescript" | "ts" | "tsx" => return "TS".to_owned(),
                    "javascript" | "js" | "jsx" => return "JS".to_owned(),
                    "python" | "py" => return "PY".to_owned(),
                    "go" | "golang" => return "GO".to_owned(),
                    "sql" => return "SQL".to_owned(),
                    "json" => return "JSON".to_owned(),
                    "yaml" | "yml" => return "YAML".to_owned(),
                    "toml" => return "TOML".to_owned(),
                    "html" | "xml" => return "HTML".to_owned(),
                    "css" | "scss" => return "CSS".to_owned(),
                    "c" | "cpp" | "c++" => return "C++".to_owned(),
                    "java" => return "JAVA".to_owned(),
                    _ => {}
                }
            }
            "CODE".to_owned()
        }
        SmartSubtype::Base64 => "B64".to_owned(),
        SmartSubtype::Plain => cbx_config::t!("row_tag.text").into_owned(),
    }
}

/// Builds `(meta_body, rel_time, allow_highlights)` for the two-line row metadata bar:
/// - `meta_body` holds deduplicated source / size / OCR / group details that truncate gracefully.
/// - `rel_time` holds the compact relative timestamp pinned cleanly at the trailing edge.
pub fn build_two_line_meta_parts(
    summary: &ClipSummary,
    group_label: Option<&str>,
    mask_sensitive: bool,
    is_sensitive_row: bool,
) -> (String, String, bool) {
    let source = summary.source_app_name.as_deref().unwrap_or("System");
    let rel_time = format_relative_time(summary.updated_at_ms);

    if let Some(snippet) = summary.match_snippet.as_deref() {
        if !mask_sensitive {
            return (format!("{source} · {snippet}"), rel_time, true);
        }
        if let Some(redacted) = cbx_content::redact_preview_text(snippet) {
            return (
                format!("{source} · {}", redacted.masked_text),
                rel_time,
                false,
            );
        }
        if !is_sensitive_row {
            return (format!("{source} · {snippet}"), rel_time, true);
        }
    }

    if summary.kind == ClipKind::Image {
        let size_str = format_bytes(summary.byte_size);
        let body = if !summary.ocr_text.trim().is_empty() {
            format!("{size_str} · OCR")
        } else {
            size_str
        };
        return (body, rel_time, false);
    }

    if summary.kind == ClipKind::Files {
        let body = if summary.byte_size > 0 {
            format!("{} · {source}", format_bytes(summary.byte_size))
        } else {
            source.to_owned()
        };
        return (body, rel_time, false);
    }

    if let Some(gname) = group_label {
        return (format!("{gname} · {source}"), rel_time, false);
    }

    (source.to_owned(), rel_time, false)
}

/// Builds the combined two-line row subtitle and reports whether query highlights may safely
/// render over it without leaking redacted search snippets.
#[cfg(test)]
pub fn build_two_line_subtitle(
    summary: &ClipSummary,
    group_label: Option<&str>,
    mask_sensitive: bool,
    is_sensitive_row: bool,
) -> (String, bool) {
    let (body, rel_time, allow_hl) =
        build_two_line_meta_parts(summary, group_label, mask_sensitive, is_sensitive_row);
    let combined = if body.is_empty() {
        rel_time
    } else if rel_time.is_empty() {
        body
    } else {
        format!("{body} · {rel_time}")
    };
    (combined, allow_hl)
}

/// Determines which unfiltered timeline tab a clip item can jump to from the current view.
///
/// Returns `None` when the panel is already displaying that clip's unfiltered timeline so the
/// action stays hidden during ordinary browsing:
/// - Ordinary clips (and favorited clips when `hide_favorites_in_all == false`) jump to
///   `FilterTab::All` whenever the active tab is not `All`, a group filter is active, or the
///   search query (committed or pending) is non-empty.
/// - Favorited clips when `hide_favorites_in_all == true` are intentionally excluded from the
///   unfiltered `All` timeline, so they jump to the unfiltered `FilterTab::Favorites` timeline
///   only while a search query, group filter, or non-`Favorites` tab narrows the list.
pub fn resolve_timeline_jump_target(
    active_tab: FilterTab,
    active_group: Option<GroupId>,
    search_query: &str,
    pending_search_query: Option<&str>,
    clip_is_favorited: bool,
    hide_favorites_in_all: bool,
) -> Option<FilterTab> {
    let effective_query = pending_search_query.unwrap_or(search_query);
    let has_query = !effective_query.trim().is_empty();
    let has_group = active_group.is_some();
    let target_tab = if clip_is_favorited && hide_favorites_in_all {
        FilterTab::Favorites
    } else {
        FilterTab::All
    };
    if active_tab == target_tab && !has_group && !has_query {
        None
    } else {
        Some(target_tab)
    }
}

/// Returns `true` when `target_pos` lies inside the reachable `[0, MAX_FETCH_LIMIT)` history
/// timeline window so a jump can safely clear filters and focus the target clip.
pub const fn is_timeline_jump_within_fetch_ceiling(target_pos: usize) -> bool {
    target_pos < MAX_FETCH_LIMIT
}

/// Computes the list fetch limit needed so a clip at 0-based `target_pos` is loaded along with
/// trailing timeline context rows.
pub fn compute_timeline_jump_fetch_limit(target_pos: Option<usize>, current_limit: usize) -> usize {
    match target_pos {
        Some(pos) => pos
            .saturating_add(1)
            .saturating_add(TIMELINE_JUMP_TRAILING_BUFFER)
            .clamp(INITIAL_FETCH_LIMIT, MAX_FETCH_LIMIT),
        None => current_limit.clamp(INITIAL_FETCH_LIMIT, MAX_FETCH_LIMIT),
    }
}

/// Computes the top row index that centers `target_idx` within a viewport showing `visible_rows`
/// rows without overscrolling past the tail of `total_rows`.
pub fn compute_centered_scroll_top_index(
    target_idx: usize,
    total_rows: usize,
    visible_rows: usize,
) -> usize {
    if total_rows == 0 {
        return 0;
    }
    let visible = visible_rows.max(1);
    let max_top = total_rows.saturating_sub(visible);
    target_idx.saturating_sub(visible / 2).min(max_top)
}

/// Estimates the heap footprint in bytes of a cached `(ClipItem, PreparedPreview)` pair.
pub fn estimate_cached_preview_bytes(item: &ClipItem, prep: &PreparedPreview) -> usize {
    let format_bytes: usize = item
        .formats
        .iter()
        .map(|f| {
            f.format_name
                .len()
                .saturating_add(f.blob_hash.as_deref().map_or(0, str::len))
                .saturating_add(64)
        })
        .sum();
    item.full_text
        .len()
        .saturating_add(format_bytes)
        .saturating_add(item.summary.preview_text.len())
        .saturating_add(item.summary.ocr_text.len())
        .saturating_add(item.summary.meta_json.len())
        .saturating_add(prep.plain_truncated.len())
        .saturating_add(prep.code_formatted.len())
        .saturating_add(prep.code_visible.len())
        .saturating_add(prep.json_minified.as_deref().map_or(0, str::len))
        .saturating_add(prep.base64_decoded_full.as_deref().map_or(0, str::len))
        .saturating_add(512)
}

/// Dual-bounded (entry count + estimated byte budget) LRU cache for cold clip previews.
/// Oversized single payloads (`> MAX_SINGLE_CACHED_ITEM_BYTES`) are intentionally not cached.
pub struct BoundedPreviewCache {
    entries: HashMap<ClipItemId, (ClipItem, PreparedPreview, usize)>,
    order: VecDeque<ClipItemId>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    max_single_bytes: usize,
}

impl BoundedPreviewCache {
    pub(super) fn new() -> Self {
        Self::with_limits(
            MAX_ITEM_CACHE_ENTRIES,
            MAX_ITEM_CACHE_BYTES,
            MAX_SINGLE_CACHED_ITEM_BYTES,
        )
    }

    pub fn with_limits(max_entries: usize, max_bytes: usize, max_single_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            max_single_bytes,
        }
    }

    pub(super) fn get(&mut self, id: &ClipItemId) -> Option<(&ClipItem, &PreparedPreview)> {
        if !self.entries.contains_key(id) {
            return None;
        }
        if self.order.back() != Some(id) {
            self.order.retain(|x| x != id);
            self.order.push_back(*id);
        }
        self.entries.get(id).map(|(it, prep, _)| (it, prep))
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(ClipItemId) -> bool) {
        let mut to_remove = Vec::new();
        for &id in self.entries.keys() {
            if !keep(id) {
                to_remove.push(id);
            }
        }
        for id in to_remove {
            self.remove(&id);
        }
    }

    pub(super) fn insert(&mut self, id: ClipItemId, value: (ClipItem, PreparedPreview)) {
        let est = estimate_cached_preview_bytes(&value.0, &value.1);
        if est > self.max_single_bytes || est > self.max_bytes {
            self.remove(&id);
            return;
        }
        self.remove(&id);
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries
                || self.total_bytes.saturating_add(est) > self.max_bytes)
        {
            if let Some(old_id) = self.order.pop_front() {
                if let Some((_, _, old_bytes)) = self.entries.remove(&old_id) {
                    self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
                }
            } else {
                break;
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(est);
        self.entries.insert(id, (value.0, value.1, est));
        self.order.push_back(id);
    }

    pub(super) fn remove(&mut self, id: &ClipItemId) {
        if let Some((_, _, old_bytes)) = self.entries.remove(id) {
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
            self.order.retain(|x| x != id);
        }
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    pub(super) fn shrink_to_fit(&mut self) {
        self.entries.shrink_to_fit();
        self.order.shrink_to_fit();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// Resolves the active row index after a list refresh while locking onto `anchored_clip_id`
/// whenever present (so `move_to_top_on_use` or background reorders never silently shift focus
/// onto an unrelated entry).
pub fn resolve_anchored_active_index(
    rows: &[RowEntry],
    prev_index: Option<usize>,
    anchored_clip_id: Option<ClipItemId>,
) -> Option<usize> {
    if rows.is_empty() {
        return None;
    }
    if let Some(target_id) = anchored_clip_id
        && let Some(pos) = rows
            .iter()
            .position(|row| matches!(row, RowEntry::Clip(summary) if summary.id == target_id))
    {
        return Some(pos);
    }
    match prev_index {
        None => Some(0),
        Some(idx) if idx >= rows.len() => Some(rows.len() - 1),
        Some(idx) => Some(idx),
    }
}

fn vault_row_matches_tokens(row: &VaultRowMeta, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let title = row.title.to_lowercase();
    let user = row.username.to_lowercase();
    let url = row.login_url.to_lowercase();
    let note = row.note.to_lowercase();
    let py = row.pinyin_index.to_lowercase();
    tokens.iter().all(|tok| {
        title.contains(tok)
            || user.contains(tok)
            || url.contains(tok)
            || note.contains(tok)
            || py.contains(tok)
    })
}

/// Filters password-free [`VaultRowMeta`] entries inside the `Accounts` tab by category tab
/// (`All / Common / Work / Server`) and optional search query tokens.
pub fn filter_vault_rows_for_accounts_tab(
    vault_rows: &[VaultRowMeta],
    category_tab: VaultFilterTab,
    raw_query: &str,
    limit: usize,
) -> Vec<VaultRowMeta> {
    if limit == 0 || vault_rows.is_empty() {
        return Vec::new();
    }
    let trimmed = raw_query.trim();
    let tokens: Vec<String> = if trimmed.is_empty() {
        Vec::new()
    } else {
        let parsed = parse_query(trimmed);
        let src = if parsed.type_filter == Some(FilterTab::Accounts) {
            parsed.free_text.trim()
        } else {
            trimmed
        };
        src.split_whitespace().map(str::to_lowercase).collect()
    };

    vault_rows
        .iter()
        .filter(|row| category_tab.matches(row.category) && vault_row_matches_tokens(row, &tokens))
        .take(limit)
        .cloned()
        .collect()
}

/// Filters password-free [`VaultRowMeta`] entries against the `All`-tab search query
/// (case-insensitive across `title`, `username`, `login_url`, `note`, and `pinyin_index`),
/// returning up to `limit` hits.
pub fn filter_vault_rows_for_all_tab(
    vault_rows: &[VaultRowMeta],
    raw_query: &str,
    limit: usize,
) -> Vec<VaultRowMeta> {
    let trimmed = raw_query.trim();
    if trimmed.is_empty() || limit == 0 || vault_rows.is_empty() {
        return Vec::new();
    }
    let parsed = parse_query(trimmed);
    if let Some(tf) = parsed.type_filter
        && tf != FilterTab::Accounts
    {
        return Vec::new();
    }
    let needle_src = if parsed.type_filter == Some(FilterTab::Accounts) {
        parsed.free_text.trim()
    } else {
        trimmed
    };
    if needle_src.is_empty() {
        return vault_rows.iter().take(limit).cloned().collect();
    }
    let tokens: Vec<String> = needle_src
        .split_whitespace()
        .map(str::to_lowercase)
        .collect();
    vault_rows
        .iter()
        .filter(|row| vault_row_matches_tokens(row, &tokens))
        .take(limit)
        .cloned()
        .collect()
}

pub fn is_embedded_image_preview(item: &ClipItem) -> bool {
    item.summary.subtype == SmartSubtype::Base64
        && [&item.summary.preview_text, &item.full_text]
            .iter()
            .any(|text| text.trim_start().starts_with("data:image/"))
}

pub fn load_data_uri_image(raw: &str, max_edge: u32) -> Option<(CachedGpuImage, u32, u32)> {
    if raw.len() > MAX_DATA_URI_IMAGE_CHARS {
        return None;
    }
    let (mime_sub, b64) = parse_data_image_uri(raw)?;
    let bytes = decode_base64_bytes(b64)?;
    let gif = matches!(bytes.get(..6), Some(b"GIF87a" | b"GIF89a"));
    if !matches!(mime_sub, "png" | "jpeg" | "jpg" | "webp" | "gif") || gif != (mime_sub == "gif") {
        return None;
    }
    let bounded = decode_image_to_bgra_for_gpu(&bytes, max_edge)?;
    let image = if gif && !bounded.was_resized {
        CachedGpuImage::from_encoded_bytes(ImageFormat::Gif, bytes)
    } else {
        CachedGpuImage::from_bgra_image(bounded.out_w, bounded.out_h, bounded.bgra)?
    };
    Some((image, bounded.orig_w, bounded.orig_h))
}

/// Returns the localized top search input placeholder string matching `tab`.
pub(super) fn search_placeholder_for_tab(tab: FilterTab) -> String {
    search_placeholder_in_locale(tab, cbx_config::i18n::current_locale())
}

fn search_placeholder_in_locale(tab: FilterTab, locale: &str) -> String {
    let key = if matches!(tab, FilterTab::Accounts) {
        "vault.search_placeholder"
    } else {
        "search.placeholder_slim"
    };
    cbx_config::i18n::translate_in_locale(locale, key).into_owned()
}

#[cfg(test)]
mod tests {
    use cbx_domain::{ClipKind, ClipSummary, SmartSubtype, VaultCategory, VaultEntryId};

    use super::*;

    #[test]
    fn embedded_gif_keeps_animation_only_inside_the_pixel_budget() {
        let raw = "data:image/gif;base64,R0lGODlhAgABAIAAAAAAAP///ywAAAAAAgABAAACAkQKADs=";
        assert!(matches!(
            load_data_uri_image(raw, 2),
            Some((CachedGpuImage::Encoded(_), 2, 1))
        ));
        let Some((CachedGpuImage::Render(image), 2, 1)) = load_data_uri_image(raw, 1) else {
            panic!("expected a bounded static frame");
        };
        assert_eq!(image.size(0).width.0, 1);
        assert!(load_data_uri_image(raw, 0).is_none());
        assert!(load_data_uri_image(&raw.replace("gif", "png"), 2).is_none());
        assert!(load_data_uri_image("data:image/png;base64,iVBORw0KGgo=", 768).is_none());
    }

    #[test]
    fn anchored_active_index_tracks_clip_id_across_move_to_top_reorder() {
        let make_row = |id: i64| {
            RowEntry::Clip(Box::new(ClipSummary {
                id: ClipItemId(id),
                content_hash: format!("h-{id}"),
                kind: ClipKind::Text,
                subtype: SmartSubtype::Plain,
                detected_lang: None,
                preview_text: format!("clip-{id}"),
                alias: String::new(),
                ocr_text: String::new(),
                thumb_ref: None,
                source_app_name: None,
                is_favorite: false,
                pin_order: None,
                group_id: None,
                use_count: 1,
                byte_size: 6,
                meta_json: String::new(),
                created_at_ms: 0,
                updated_at_ms: 0,
                sync_uuid: String::new(),
                derived_text: None,
                has_native_formats: false,
                tags: Vec::new(),
                match_snippet: None,
            }))
        };
        let reordered = vec![make_row(42), make_row(10), make_row(11)];
        assert_eq!(
            resolve_anchored_active_index(&reordered, Some(2), Some(ClipItemId(42))),
            Some(0)
        );
        assert_eq!(
            resolve_anchored_active_index(&reordered, Some(5), Some(ClipItemId(999))),
            Some(2)
        );
        assert_eq!(resolve_anchored_active_index(&[], Some(0), None), None);
    }

    #[test]
    fn filter_vault_rows_matches_categories_and_search_tokens() {
        let rows: Vec<VaultRowMeta> = (1..=8)
            .map(|i| VaultRowMeta {
                id: VaultEntryId(i),
                title: format!("GitHub Org {i}"),
                username: format!("dev{i}@example.com"),
                login_url: "https://github.com/login".to_owned(),
                category: if i % 2 == 0 {
                    VaultCategory::Work
                } else {
                    VaultCategory::Server
                },
                has_totp: i == 1,
                note: "production token".to_owned(),
                auto_submit: false,
                pinyin_index: "github".to_owned(),
                updated_at_ms: i * 100,
            })
            .collect();
        assert_eq!(
            filter_vault_rows_for_all_tab(&rows, "GITHUB prod", 5).len(),
            5
        );
        assert_eq!(
            filter_vault_rows_for_all_tab(&rows, "dev3@EXAMPLE", 5).len(),
            1
        );
        assert!(filter_vault_rows_for_all_tab(&rows, "type:code github", 5).is_empty());
        assert_eq!(
            filter_vault_rows_for_all_tab(&rows, "type:accounts dev4", 5).len(),
            1
        );
        assert_eq!(
            filter_vault_rows_for_accounts_tab(&rows, VaultFilterTab::Work, "", 200).len(),
            4
        );
        assert_eq!(
            filter_vault_rows_for_accounts_tab(&rows, VaultFilterTab::Server, "dev1", 200).len(),
            1
        );
    }

    #[test]
    fn counterexample_search_placeholder_syncs_across_accounts_and_history_tabs() {
        for &locale in cbx_config::i18n::available_locales() {
            let vault = cbx_config::i18n::translate_in_locale(locale, "vault.search_placeholder");
            let history = cbx_config::i18n::translate_in_locale(locale, "search.placeholder_slim");
            assert_ne!(vault, history);
            for &tab in FilterTab::ALL_FULL {
                let expected = if tab == FilterTab::Accounts {
                    &vault
                } else {
                    &history
                };
                assert_eq!(search_placeholder_in_locale(tab, locale), expected.as_ref());
            }
        }
    }

    #[test]
    fn counterexample_timeline_jump_ceiling_matches_pagination_ceiling() {
        assert!(is_timeline_jump_within_fetch_ceiling(0));
        assert!(is_timeline_jump_within_fetch_ceiling(MAX_FETCH_LIMIT - 1));
        assert!(!is_timeline_jump_within_fetch_ceiling(MAX_FETCH_LIMIT));
        assert!(!is_timeline_jump_within_fetch_ceiling(
            MAX_FETCH_LIMIT + 500
        ));
        assert_eq!(
            compute_timeline_jump_fetch_limit(Some(5000), INITIAL_FETCH_LIMIT),
            5041
        );
        assert_eq!(
            compute_timeline_jump_fetch_limit(Some(MAX_FETCH_LIMIT - 1), INITIAL_FETCH_LIMIT),
            MAX_FETCH_LIMIT
        );
    }

    fn dummy_clip_item(id: i64, text_len: usize) -> ClipItem {
        let text = "x".repeat(text_len);
        ClipItem {
            summary: cbx_domain::ClipSummary {
                id: ClipItemId(id),
                content_hash: format!("h_{id}"),
                kind: ClipKind::Text,
                subtype: SmartSubtype::Plain,
                detected_lang: None,
                preview_text: "preview".to_owned(),
                alias: String::new(),
                ocr_text: String::new(),
                meta_json: "{}".to_owned(),
                thumb_ref: None,
                source_app_name: None,
                use_count: 0,
                byte_size: text_len as u64,
                is_favorite: false,
                pin_order: None,
                group_id: None,
                created_at_ms: id,
                updated_at_ms: id,
                sync_uuid: String::new(),
                derived_text: None,
                has_native_formats: false,
                tags: Vec::new(),
                match_snippet: None,
            },
            full_text: text,
            formats: Vec::new(),
        }
    }

    #[test]
    fn counterexample_bounded_preview_cache_rejects_oversized_item_and_evicts_by_byte_budget() {
        let mut cache = BoundedPreviewCache::with_limits(
            MAX_ITEM_CACHE_ENTRIES,
            MAX_ITEM_CACHE_BYTES,
            MAX_SINGLE_CACHED_ITEM_BYTES,
        );

        let huge = dummy_clip_item(1, 600 * 1024);
        let huge_prep = PreparedPreview::from_item(&huge);
        cache.insert(ClipItemId(1), (huge, huge_prep));
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_bytes(), 0);

        for id in 2..=10 {
            let item = dummy_clip_item(id, 350 * 1024);
            let prep = PreparedPreview::from_item(&item);
            cache.insert(ClipItemId(id), (item, prep));
            assert!(cache.len() <= MAX_ITEM_CACHE_ENTRIES);
            assert!(cache.total_bytes() <= MAX_ITEM_CACHE_BYTES);
        }
        assert!(cache.get(&ClipItemId(2)).is_none());
        assert!(cache.get(&ClipItemId(10)).is_some());
    }

    #[test]
    fn property_bounded_preview_cache_never_exceeds_count_or_byte_budget() {
        let mut cache = BoundedPreviewCache::with_limits(4, 160 * 1024, 64 * 1024);
        for step in 1..=30_i64 {
            let payload_len = match step % 5 {
                0 => 80 * 1024,
                1 => 40 * 1024,
                2 => 20 * 1024,
                3 => 10 * 1024,
                _ => 50 * 1024,
            };
            let item = dummy_clip_item(step, payload_len);
            let prep = PreparedPreview::from_item(&item);
            cache.insert(ClipItemId(step), (item, prep));
            assert!(cache.len() <= 4);
            assert!(cache.total_bytes() <= 160 * 1024);
            if step % 3 == 0 {
                cache.remove(&ClipItemId(step - 1));
            }
        }
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn image_viewport_state_preserves_same_clip_and_resets_on_clip_or_hash_change() {
        let mut vp = ImageViewportState::new();
        assert!(vp.sync_for_clip(ClipItemId(1), "hash-a"));
        vp.actual_size = true;
        vp.zoom_factor = 1.75;
        vp.pan = (24.0, -12.0);

        // Background refresh on the same clip + content hash keeps inspection state intact.
        assert!(!vp.sync_for_clip(ClipItemId(1), "hash-a"));
        assert!(vp.actual_size);
        assert_eq!(vp.zoom_factor, 1.75);
        assert_eq!(vp.pan, (24.0, -12.0));

        // Same clip ID with mutated content hash resets cleanly.
        assert!(vp.sync_for_clip(ClipItemId(1), "hash-b"));
        assert!(!vp.actual_size);
        assert_eq!(vp.zoom_factor, 1.0);
        assert_eq!(vp.pan, (0.0, 0.0));

        // Switching to a different clip resets cleanly.
        vp.actual_size = true;
        vp.zoom_factor = 2.0;
        vp.pan = (10.0, 10.0);
        assert!(vp.sync_for_clip(ClipItemId(2), "hash-b"));
        assert!(!vp.actual_size);
        assert_eq!(vp.zoom_factor, 1.0);
        assert_eq!(vp.pan, (0.0, 0.0));
    }

    #[test]
    fn dynamic_redaction_toggles_cleanly_and_protects_search_snippets() {
        let secret = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz1234567890";
        let mut row = dummy_clip_item(1, 0).summary;
        row.preview_text = secret.to_owned();
        row.source_app_name = Some("Terminal".to_owned());
        row.match_snippet = Some("…IjKlMnOpQrSt…".to_owned());

        let (masked_title, is_sens) = resolve_display_preview(&row, true);
        assert!(is_sens);
        assert_eq!(masked_title, "ghp_••••7890");
        let (masked_sub, allow_hl) = build_two_line_subtitle(&row, None, true, is_sens);
        assert!(!allow_hl);
        assert!(!masked_sub.contains("IjKlMnOpQrSt"));

        let (plain_title, _) = resolve_display_preview(&row, false);
        assert_eq!(plain_title, secret);
        let (plain_sub, allow_plain_hl) = build_two_line_subtitle(&row, None, false, is_sens);
        assert!(allow_plain_hl);
        assert!(plain_sub.contains("IjKlMnOpQrSt"));

        let mut derived_row = dummy_clip_item(2, 0).summary;
        derived_row.preview_text = "plain note".to_owned();
        derived_row.derived_text = Some("联系手机 13812345678".to_owned());
        assert_eq!(
            resolve_display_preview(&derived_row, true).0,
            "联系手机 138••••5678"
        );
        assert_eq!(
            resolve_display_preview(&derived_row, false).0,
            "联系手机 13812345678"
        );
    }
}
