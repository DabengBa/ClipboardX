//! Immutable UI render snapshots, bounded first-screen safe projections, and monotonic
//! dataset / vault / privacy / revision epochs.
//!
//! Snapshots hold only lightweight row projections ([`ClipSummary`], [`Group`] and password-free
//! [`VaultRowMeta`]) so the UI renders without locking storage or retaining vault secrets.

use std::sync::Arc;

use crate::{
    ClipSummary, DEFAULT_SNAPSHOT_QUERY_LIMIT, FilterTab, Group, GroupId, PendingEvictionStats,
    TagSummary, VaultRowMeta, ViewFilterState,
};

/// Maximum number of rows allowed in the default first-screen safe projection.
pub const FIRST_SCREEN_MAX_ITEMS: usize = 40;

/// Hard cumulative byte ceiling for all projected text and metadata in the first-screen snapshot.
pub const FIRST_SCREEN_MAX_BYTES: usize = 128 * 1024;

/// Maximum UTF-8 byte length of a single projected `preview_text` in the first-screen snapshot.
pub const FIRST_SCREEN_PREVIEW_TEXT_MAX_BYTES: usize = 512;

/// Maximum UTF-8 byte length of a projected alias in the first-screen snapshot.
pub const FIRST_SCREEN_ALIAS_MAX_BYTES: usize = 128;

/// Maximum UTF-8 byte length of projected OCR text in the first-screen snapshot.
pub const FIRST_SCREEN_OCR_TEXT_MAX_BYTES: usize = 256;

/// Maximum UTF-8 byte length of projected `meta_json` in the first-screen snapshot.
pub const FIRST_SCREEN_META_JSON_MAX_BYTES: usize = 512;

/// Maximum number of tags kept per row in the first-screen snapshot.
pub const FIRST_SCREEN_MAX_TAGS: usize = 6;

/// Maximum UTF-8 byte length of a single projected tag in the first-screen snapshot.
pub const FIRST_SCREEN_TAG_MAX_BYTES: usize = 32;

/// Monotonic generation identifying the active dataset instance (incremented on storage reload,
/// archive restore, or data-directory switch so stale projections from an old dataset are rejected).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct DatasetEpoch(pub u64);

/// Monotonic authorization epoch for the encrypted vault (incremented immediately on lock,
/// timeout, passphrase rotation, or reset so stale vault projections and callbacks become inert).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct VaultEpoch(pub u64);

/// Monotonic policy epoch incremented whenever display-time privacy rules tighten (for example
/// enabling sensitive preview masking, hiding favorites in All, or tightening OTP expiry).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct PrivacyEpoch(pub u64);

/// Monotonic commit sequence owned by the single-writer engine within the current [`DatasetEpoch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct DataRevision(pub u64);

/// Highest [`DataRevision`] covered by a published read projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ProjectionRevision(pub u64);

/// Monotonic identifier distinguishing separate UI view instances issuing asynchronous queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ViewInstanceId(pub u64);

/// Monotonic per-view sequence number identifying one logical query request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct QueryGeneration(pub u64);

/// Full normalized query request sent from a view to the history engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryRequest {
    pub view_id: ViewInstanceId,
    pub query_gen: QueryGeneration,
    pub filter: ViewFilterState,
    pub expected_dataset_epoch: Option<DatasetEpoch>,
    pub expected_privacy_epoch: Option<PrivacyEpoch>,
    pub expected_vault_epoch: Option<VaultEpoch>,
}

/// Explicit reason why a query request was rejected before execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryRejectReason {
    QueueFull,
    EngineClosed,
    InvalidRequest,
}

impl QueryRejectReason {
    /// Returns a concise, stable diagnostic label for UI feedback and logs.
    pub const fn label(self) -> &'static str {
        match self {
            Self::QueueFull => "query queue full",
            Self::EngineClosed => "history engine unavailable",
            Self::InvalidRequest => "invalid query request",
        }
    }
}

/// Explicit terminal outcome of a view query execution.
///
/// Distinct variants prevent coalescing enqueue rejections, compute/storage failures, stale
/// out-of-order deliveries, and revoked epochs via `Result::or`.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryOutcome<S = RenderSnapshot> {
    /// Query executed cleanly and produced a revocation-checked snapshot matching the request.
    Applied(Arc<S>),
    /// Query was rejected before entering the engine queue (for example backpressure or shutdown).
    RejectedNotEnqueued { reason: QueryRejectReason },
    /// Query was enqueued and attempted execution, but storage or evaluation failed.
    ComputeFailed { message: String },
    /// Query completed after a newer generation superseded it for the same view.
    Stale { superseded_by: QueryGeneration },
    /// Dataset, vault, or privacy epoch advanced before or during query execution.
    Revoked {
        dataset_epoch: DatasetEpoch,
        vault_epoch: VaultEpoch,
        privacy_epoch: PrivacyEpoch,
    },
}

/// Query result exposed to ordinary history consumers.
pub type HistoryQueryOutcome = QueryOutcome<HistoryProjection>;

impl QueryOutcome<RenderSnapshot> {
    /// Projects a completed query without transferring any vault row metadata.
    pub fn into_history_projection(self) -> HistoryQueryOutcome {
        match self {
            Self::Applied(snapshot) => QueryOutcome::Applied(snapshot.history_projection()),
            Self::RejectedNotEnqueued { reason } => QueryOutcome::RejectedNotEnqueued { reason },
            Self::ComputeFailed { message } => QueryOutcome::ComputeFailed { message },
            Self::Stale { superseded_by } => QueryOutcome::Stale { superseded_by },
            Self::Revoked {
                dataset_epoch,
                vault_epoch,
                privacy_epoch,
            } => QueryOutcome::Revoked {
                dataset_epoch,
                vault_epoch,
                privacy_epoch,
            },
        }
    }
}

/// Truncates `raw` to at most `max_bytes` bytes on a valid UTF-8 character boundary.
pub fn truncate_utf8_bytes(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw[..end].to_owned()
}

/// Estimates the heap footprint (in bytes) contributed by a [`ClipSummary`]'s variable-length
/// fields so first-screen projections stay strictly within [`FIRST_SCREEN_MAX_BYTES`].
pub fn estimate_clip_summary_bytes(summary: &ClipSummary) -> usize {
    let base = std::mem::size_of::<ClipSummary>();
    let tags_bytes: usize = summary.tags.iter().map(String::len).sum();
    base.saturating_add(summary.content_hash.len())
        .saturating_add(summary.detected_lang.as_ref().map_or(0, String::len))
        .saturating_add(summary.preview_text.len())
        .saturating_add(summary.alias.len())
        .saturating_add(summary.ocr_text.len())
        .saturating_add(summary.thumb_ref.as_ref().map_or(0, String::len))
        .saturating_add(summary.source_app_name.as_ref().map_or(0, String::len))
        .saturating_add(summary.meta_json.len())
        .saturating_add(summary.sync_uuid.len())
        .saturating_add(summary.derived_text.as_ref().map_or(0, String::len))
        .saturating_add(tags_bytes)
        .saturating_add(summary.match_snippet.as_ref().map_or(0, String::len))
}

/// Builds a bounded, display-safe [`ClipSummary`] for the default first-screen projection.
///
/// When `redacted_preview` is `Some(masked)`, sensitive/private plaintext is stripped from
/// `preview_text`, `derived_text`, `ocr_text`, `match_snippet`, and `meta_json`.
pub fn project_summary_for_first_screen(
    summary: &ClipSummary,
    redacted_preview: Option<&str>,
) -> ClipSummary {
    let is_redacted = redacted_preview.is_some();
    let preview_text = match redacted_preview {
        Some(masked) => truncate_utf8_bytes(masked, FIRST_SCREEN_PREVIEW_TEXT_MAX_BYTES),
        None => truncate_utf8_bytes(&summary.preview_text, FIRST_SCREEN_PREVIEW_TEXT_MAX_BYTES),
    };
    let alias = truncate_utf8_bytes(&summary.alias, FIRST_SCREEN_ALIAS_MAX_BYTES);
    let ocr_text = if is_redacted {
        String::new()
    } else {
        truncate_utf8_bytes(&summary.ocr_text, FIRST_SCREEN_OCR_TEXT_MAX_BYTES)
    };
    let derived_text = if is_redacted {
        None
    } else {
        summary
            .derived_text
            .as_deref()
            .map(|d| truncate_utf8_bytes(d, FIRST_SCREEN_PREVIEW_TEXT_MAX_BYTES))
    };
    let meta_json = if is_redacted {
        "{}".to_owned()
    } else if summary.meta_json.len() <= FIRST_SCREEN_META_JSON_MAX_BYTES {
        summary.meta_json.clone()
    } else {
        "{}".to_owned()
    };
    let tags = summary
        .tags
        .iter()
        .take(FIRST_SCREEN_MAX_TAGS)
        .map(|t| truncate_utf8_bytes(t, FIRST_SCREEN_TAG_MAX_BYTES))
        .collect();
    let match_snippet = if is_redacted {
        None
    } else {
        summary
            .match_snippet
            .as_deref()
            .map(|s| truncate_utf8_bytes(s, FIRST_SCREEN_PREVIEW_TEXT_MAX_BYTES))
    };

    ClipSummary {
        id: summary.id,
        content_hash: summary.content_hash.clone(),
        kind: summary.kind,
        subtype: summary.subtype,
        detected_lang: summary
            .detected_lang
            .as_deref()
            .map(|l| truncate_utf8_bytes(l, 32)),
        preview_text,
        alias,
        ocr_text,
        thumb_ref: summary.thumb_ref.clone(),
        source_app_name: summary
            .source_app_name
            .as_deref()
            .map(|s| truncate_utf8_bytes(s, 64)),
        is_favorite: summary.is_favorite,
        pin_order: summary.pin_order,
        group_id: summary.group_id,
        use_count: summary.use_count,
        byte_size: summary.byte_size,
        meta_json,
        created_at_ms: summary.created_at_ms,
        updated_at_ms: summary.updated_at_ms,
        sync_uuid: summary.sync_uuid.clone(),
        derived_text,
        has_native_formats: summary.has_native_formats,
        tags,
        match_snippet,
    }
}

/// Bounded, wait-free first-screen safe projection maintained incrementally even while hidden.
///
/// Guarantees `clips.len() <= FIRST_SCREEN_MAX_ITEMS` and `projected_bytes <= FIRST_SCREEN_MAX_BYTES`,
/// never holding raw full-res images, unbounded text payloads, or plaintext vault secrets.
#[derive(Debug, Clone, PartialEq)]
pub struct FirstScreenProjection {
    pub dataset_epoch: DatasetEpoch,
    pub vault_epoch: VaultEpoch,
    pub privacy_epoch: PrivacyEpoch,
    pub data_revision: DataRevision,
    pub projection_revision: ProjectionRevision,
    pub clips: Arc<[ClipSummary]>,
    pub projected_bytes: usize,
    pub total_clip_count: u64,
    /// `true` when this projection represents an engine-confirmed state (including a genuinely
    /// empty database); `false` for uninitialized placeholders or revoked fallback states.
    pub confirmed: bool,
    pub groups: Arc<[Group]>,
    pub all_tags: Arc<[TagSummary]>,
    pub pending_eviction: PendingEvictionStats,
    pub vault_exists: bool,
    pub vault_has_passphrase: bool,
    pub vault_unlocked: bool,
}

impl Default for FirstScreenProjection {
    fn default() -> Self {
        Self::unconfirmed_empty(
            DatasetEpoch(0),
            VaultEpoch(0),
            PrivacyEpoch(0),
            DataRevision(0),
        )
    }
}

impl FirstScreenProjection {
    /// Returns an unconfirmed safe empty placeholder (never counts as a confirmed first screen).
    pub fn unconfirmed_empty(
        dataset_epoch: DatasetEpoch,
        vault_epoch: VaultEpoch,
        privacy_epoch: PrivacyEpoch,
        data_revision: DataRevision,
    ) -> Self {
        Self {
            dataset_epoch,
            vault_epoch,
            privacy_epoch,
            data_revision,
            projection_revision: ProjectionRevision(0),
            clips: Arc::from([]),
            projected_bytes: 0,
            total_clip_count: 0,
            confirmed: false,
            groups: Arc::from([]),
            all_tags: Arc::from([]),
            pending_eviction: PendingEvictionStats::default(),
            vault_exists: false,
            vault_has_passphrase: false,
            vault_unlocked: false,
        }
    }

    /// Projects candidate rows into a bounded first-screen slice enforcing both
    /// [`FIRST_SCREEN_MAX_ITEMS`] and [`FIRST_SCREEN_MAX_BYTES`].
    #[expect(
        clippy::too_many_arguments,
        reason = "projection assembly carries explicit epochs, revisions, rows, taxonomy metadata, and vault flags without hidden globals"
    )]
    pub fn build_bounded(
        dataset_epoch: DatasetEpoch,
        vault_epoch: VaultEpoch,
        privacy_epoch: PrivacyEpoch,
        data_revision: DataRevision,
        projection_revision: ProjectionRevision,
        projected_candidates: impl IntoIterator<Item = ClipSummary>,
        total_clip_count: u64,
        groups: Arc<[Group]>,
        all_tags: Arc<[TagSummary]>,
        pending_eviction: PendingEvictionStats,
        vault_exists: bool,
        vault_has_passphrase: bool,
        vault_unlocked: bool,
    ) -> Self {
        let mut clips = Vec::with_capacity(FIRST_SCREEN_MAX_ITEMS);
        let mut projected_bytes = 0usize;
        for row in projected_candidates {
            if clips.len() >= FIRST_SCREEN_MAX_ITEMS {
                break;
            }
            let row_bytes = estimate_clip_summary_bytes(&row);
            if projected_bytes.saturating_add(row_bytes) > FIRST_SCREEN_MAX_BYTES {
                break;
            }
            projected_bytes = projected_bytes.saturating_add(row_bytes);
            clips.push(row);
        }
        Self {
            dataset_epoch,
            vault_epoch,
            privacy_epoch,
            data_revision,
            projection_revision,
            clips: Arc::from(clips),
            projected_bytes,
            total_clip_count,
            confirmed: true,
            groups,
            all_tags,
            pending_eviction,
            vault_exists,
            vault_has_passphrase,
            vault_unlocked,
        }
    }

    /// Returns `true` when the projection represents a confirmed empty database.
    pub fn is_confirmed_empty(&self) -> bool {
        self.confirmed && self.clips.is_empty() && self.total_clip_count == 0
    }
}

/// Immutable history projection containing clip rows, taxonomy and non-secret vault status.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryProjection {
    pub revision: u64,
    pub dataset_epoch: DatasetEpoch,
    pub vault_epoch: VaultEpoch,
    pub privacy_epoch: PrivacyEpoch,
    pub data_revision: DataRevision,
    pub projection_revision: ProjectionRevision,
    pub projected_bytes: usize,
    pub confirmed: bool,
    pub active_tab: FilterTab,
    pub active_group_id: Option<GroupId>,
    pub search_query: Arc<str>,
    pub active_app: Option<Arc<str>>,
    pub query_limit: usize,
    pub clips: Arc<[ClipSummary]>,
    pub groups: Arc<[Group]>,
    pub all_tags: Arc<[TagSummary]>,
    pub pending_eviction: PendingEvictionStats,
    pub vault_exists: bool,
    pub vault_has_passphrase: bool,
    pub vault_unlocked: bool,
    pub total_clip_count: u64,
    pub hot_resident_count: usize,
    /// Non-`None` when `search_query` contained an invalid `/regex/` expression so the UI can
    /// distinguish syntax/size errors from genuine zero-hit searches.
    pub invalid_regex: Option<Arc<str>>,
    /// Non-`None` when publishing the snapshot for the current view filter encountered a storage
    /// error; `clips` is always empty in that case so stale rows from a previous filter cannot be
    /// displayed or activated by shortcuts.
    pub query_error: Option<Arc<str>>,
}

impl Default for HistoryProjection {
    fn default() -> Self {
        Self::empty()
    }
}

impl HistoryProjection {
    /// Returns an unconfirmed initial projection with revision zero.
    pub fn empty() -> Self {
        Self {
            revision: 0,
            dataset_epoch: DatasetEpoch(0),
            vault_epoch: VaultEpoch(0),
            privacy_epoch: PrivacyEpoch(0),
            data_revision: DataRevision(0),
            projection_revision: ProjectionRevision(0),
            projected_bytes: 0,
            confirmed: false,
            active_tab: FilterTab::All,
            active_group_id: None,
            search_query: Arc::from(""),
            active_app: None,
            query_limit: DEFAULT_SNAPSHOT_QUERY_LIMIT,
            clips: Arc::from([]),
            groups: Arc::from([]),
            all_tags: Arc::from([]),
            pending_eviction: PendingEvictionStats::default(),
            vault_exists: false,
            vault_has_passphrase: false,
            vault_unlocked: false,
            total_clip_count: 0,
            hot_resident_count: 0,
            invalid_regex: None,
            query_error: None,
        }
    }

    /// Returns `true` when this snapshot matches every dimension of `filter`, including source app
    /// context and pagination `limit`.
    pub fn matches_full_filter(&self, filter: &ViewFilterState) -> bool {
        self.active_tab == filter.active_tab
            && self.active_group_id == filter.active_group_id
            && &*self.search_query == filter.search_query.as_str()
            && self.active_app.as_deref() == filter.active_app.as_deref()
            && self.query_limit == filter.limit
    }

    /// Returns `true` when the snapshot belongs to the active dataset and privacy epochs.
    pub const fn matches_dataset_and_privacy(
        &self,
        dataset: DatasetEpoch,
        privacy: PrivacyEpoch,
    ) -> bool {
        self.dataset_epoch.0 == dataset.0 && self.privacy_epoch.0 == privacy.0
    }

    /// Checks the epoch of the vault status carried by this projection.
    pub const fn matches_vault_epoch(&self, vault: VaultEpoch) -> bool {
        self.vault_epoch.0 == vault.0
    }
}

/// Single authoritative engine publication. Only vault-capable host paths receive its row metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderSnapshot {
    history: Arc<HistoryProjection>,
    pub vault_rows: Arc<[VaultRowMeta]>,
}

impl Default for RenderSnapshot {
    fn default() -> Self {
        Self::empty()
    }
}

impl RenderSnapshot {
    pub fn new(history: HistoryProjection, vault_rows: Arc<[VaultRowMeta]>) -> Self {
        Self::from_projection(Arc::new(history), vault_rows)
    }

    pub fn from_projection(
        history: Arc<HistoryProjection>,
        vault_rows: Arc<[VaultRowMeta]>,
    ) -> Self {
        Self {
            history,
            vault_rows,
        }
    }

    pub fn empty() -> Self {
        Self::new(HistoryProjection::empty(), Arc::from([]))
    }

    pub fn history_projection(&self) -> Arc<HistoryProjection> {
        Arc::clone(&self.history)
    }
}

impl std::ops::Deref for RenderSnapshot {
    type Target = HistoryProjection;

    fn deref(&self) -> &Self::Target {
        &self.history
    }
}

impl std::ops::DerefMut for RenderSnapshot {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.history)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClipItemId, ClipKind, SmartSubtype};

    fn synthetic_summary(id: i64, text: &str, ocr: &str, meta: &str) -> ClipSummary {
        ClipSummary {
            id: ClipItemId(id),
            content_hash: format!("hash-{id}"),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: Some("rust".to_owned()),
            preview_text: text.to_owned(),
            alias: format!("alias-{id}"),
            ocr_text: ocr.to_owned(),
            thumb_ref: None,
            source_app_name: Some("Editor".to_owned()),
            is_favorite: false,
            pin_order: None,
            group_id: None,
            use_count: 1,
            byte_size: text.len() as u64,
            meta_json: meta.to_owned(),
            created_at_ms: 1_700_000_000_000 + id,
            updated_at_ms: 1_700_000_000_000 + id,
            sync_uuid: format!("uuid-{id}"),
            derived_text: Some(format!("derived-{text}")),
            has_native_formats: false,
            tags: (0..12)
                .map(|i| format!("tag-{i}-{}", "x".repeat(40)))
                .collect(),
            match_snippet: Some(format!("snippet-{text}")),
        }
    }

    #[test]
    fn counterexample_redacted_first_screen_summary_strips_all_private_fields() {
        let secret = "sk-live-SUPER_SECRET_TOKEN_1234567890";
        let raw = synthetic_summary(
            42,
            secret,
            "ocr-secret-9999",
            "{\"source_window_title\":\"Private Bank\"}",
        );
        let projected = project_summary_for_first_screen(&raw, Some("sk-••••7890"));
        assert_eq!(projected.id, ClipItemId(42));
        assert!(!projected.preview_text.contains(secret));
        assert!(projected.ocr_text.is_empty());
        assert!(projected.derived_text.is_none());
        assert!(projected.match_snippet.is_none());
        assert_eq!(projected.meta_json, "{}");
        assert!(projected.tags.len() <= FIRST_SCREEN_MAX_TAGS);
    }

    #[test]
    fn property_first_screen_projection_enforces_item_and_byte_ceilings_on_extreme_inputs() {
        // 1. Empty store produces confirmed empty projection with zero bytes.
        let empty = FirstScreenProjection::build_bounded(
            DatasetEpoch(1),
            VaultEpoch(1),
            PrivacyEpoch(1),
            DataRevision(0),
            ProjectionRevision(0),
            Vec::new(),
            0,
            Arc::from([]),
            Arc::from([]),
            PendingEvictionStats::default(),
            false,
            false,
            false,
        );
        assert!(empty.is_confirmed_empty());
        assert_eq!(empty.projected_bytes, 0);

        // 2. 100 oversized UTF-8 rows (multi-byte CJK + huge metadata) never exceed 40 items or 128 KiB.
        let huge_cjk = "密".repeat(20_000);
        let huge_meta = format!("{{\"blob\":\"{}\"}}", "a".repeat(16_000));
        let candidates: Vec<ClipSummary> = (1..=100)
            .map(|id| {
                let raw = synthetic_summary(id, &huge_cjk, &huge_cjk, &huge_meta);
                project_summary_for_first_screen(&raw, None)
            })
            .collect();
        let proj = FirstScreenProjection::build_bounded(
            DatasetEpoch(2),
            VaultEpoch(1),
            PrivacyEpoch(1),
            DataRevision(100),
            ProjectionRevision(100),
            candidates,
            100,
            Arc::from([]),
            Arc::from([]),
            PendingEvictionStats::default(),
            true,
            true,
            false,
        );
        assert!(proj.confirmed);
        assert!(proj.clips.len() <= FIRST_SCREEN_MAX_ITEMS);
        assert!(proj.projected_bytes <= FIRST_SCREEN_MAX_BYTES);
        for row in proj.clips.iter() {
            assert!(row.preview_text.len() <= FIRST_SCREEN_PREVIEW_TEXT_MAX_BYTES);
            assert!(row.ocr_text.len() <= FIRST_SCREEN_OCR_TEXT_MAX_BYTES);
            assert!(row.meta_json.len() <= FIRST_SCREEN_META_JSON_MAX_BYTES);
            assert!(row.tags.len() <= FIRST_SCREEN_MAX_TAGS);
            assert!(
                row.tags
                    .iter()
                    .all(|t| t.len() <= FIRST_SCREEN_TAG_MAX_BYTES)
            );
        }
    }
}
