//! Inputs and results of history, vault and archive operations shared by the engine, the host
//! and the UI.
use crate::{
    AutofillAction, ClipItem, ClipItemId, ClipSummary, ClipboardXError, DatasetEpoch, FilterTab,
    ForegroundWindowToken, FormatTier, GroupId, OsKind, PrivacyEpoch, StorageError, VaultEntryId,
    VaultEpoch,
};

/// Input representation row persisted inside `item_formats` (`1:N` per logical clip item).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFormatRecord {
    pub tier: FormatTier,
    pub os_kind: Option<OsKind>,
    pub format_name: String,
    pub inline_data: Option<Vec<u8>>,
    pub blob_hash: Option<String>,
    pub byte_size: u64,
}
impl NewFormatRecord {
    /// Constructs an inline canonical MIME representation.
    pub fn canonical_inline(format_name: impl Into<String>, bytes: Vec<u8>) -> Self {
        let byte_size = bytes.len() as u64;
        Self {
            tier: FormatTier::Canonical,
            os_kind: None,
            format_name: format_name.into(),
            inline_data: Some(bytes),
            blob_hash: None,
            byte_size,
        }
    }

    /// Constructs a CAS-blob-backed canonical MIME representation.
    pub fn canonical_blob(
        format_name: impl Into<String>,
        blob_hash: String,
        byte_size: u64,
    ) -> Self {
        Self {
            tier: FormatTier::Canonical,
            os_kind: None,
            format_name: format_name.into(),
            inline_data: None,
            blob_hash: Some(blob_hash),
            byte_size,
        }
    }

    /// Constructs an inline OS-specific raw clipboard representation.
    pub fn native_inline(os_kind: OsKind, format_name: impl Into<String>, bytes: Vec<u8>) -> Self {
        let byte_size = bytes.len() as u64;
        Self {
            tier: FormatTier::NativeRaw,
            os_kind: Some(os_kind),
            format_name: format_name.into(),
            inline_data: Some(bytes),
            blob_hash: None,
            byte_size,
        }
    }

    /// Constructs a CAS-blob-backed OS-specific raw clipboard representation.
    pub fn native_blob(
        os_kind: OsKind,
        format_name: impl Into<String>,
        blob_hash: String,
        byte_size: u64,
    ) -> Self {
        Self {
            tier: FormatTier::NativeRaw,
            os_kind: Some(os_kind),
            format_name: format_name.into(),
            inline_data: None,
            blob_hash: Some(blob_hash),
            byte_size,
        }
    }
}
/// Memory and item-count budget bounding in-memory undo snapshot capture during bulk deletions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UndoCaptureBudget {
    pub max_items: usize,
    pub max_single_blob_bytes: usize,
    pub max_total_blob_bytes: usize,
}
/// Lossless in-memory snapshot captured immediately before deleting a clip item so
/// short-lived undo can restore metadata, tags, `derived_text`, `1:N` formats, pin/group state,
/// and bounded CAS blob payloads.
#[derive(Debug, Clone)]
pub struct DeletedClipSnapshot {
    pub item: ClipItem,
    pub formats: Vec<NewFormatRecord>,
    pub format_blobs: Vec<(String, Vec<u8>)>,
    pub thumb_bytes: Option<Vec<u8>>,
}

impl DeletedClipSnapshot {
    /// Returns a conservative in-memory byte estimate covering text fields, inline format payloads,
    /// captured CAS blobs, thumbnail bytes, and structural overhead using saturating arithmetic.
    pub fn estimated_bytes(&self) -> usize {
        let mut total = std::mem::size_of::<Self>();
        let s = &self.item.summary;
        total = total
            .saturating_add(s.content_hash.len())
            .saturating_add(s.preview_text.len())
            .saturating_add(s.alias.len())
            .saturating_add(s.ocr_text.len())
            .saturating_add(s.thumb_ref.as_ref().map_or(0, String::len))
            .saturating_add(s.source_app_name.as_ref().map_or(0, String::len))
            .saturating_add(s.meta_json.len())
            .saturating_add(s.sync_uuid.len())
            .saturating_add(s.derived_text.as_ref().map_or(0, String::len))
            .saturating_add(s.match_snippet.as_ref().map_or(0, String::len))
            .saturating_add(self.item.full_text.len());
        for tag in &s.tags {
            total = total
                .saturating_add(std::mem::size_of::<String>())
                .saturating_add(tag.len());
        }
        for fmt in &self.item.formats {
            total = total
                .saturating_add(std::mem::size_of_val(fmt))
                .saturating_add(fmt.format_name.len())
                .saturating_add(fmt.blob_hash.as_ref().map_or(0, String::len));
        }
        for fmt in &self.formats {
            total = total
                .saturating_add(std::mem::size_of_val(fmt))
                .saturating_add(fmt.format_name.len())
                .saturating_add(fmt.inline_data.as_ref().map_or(0, Vec::len))
                .saturating_add(fmt.blob_hash.as_ref().map_or(0, String::len));
        }
        for (hash, bytes) in &self.format_blobs {
            total = total
                .saturating_add(std::mem::size_of::<(String, Vec<u8>)>())
                .saturating_add(hash.len())
                .saturating_add(bytes.len());
        }
        if let Some(thumb) = &self.thumb_bytes {
            total = total.saturating_add(thumb.len());
        }
        total
    }
}

/// Compact scalar summary stored in the in-process command deduplication receipt cache for batch
/// deletions without retaining any undo snapshot payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchDeleteSummary {
    pub deleted_count: usize,
    pub undo_captured_count: usize,
    pub undo_payload_bytes: usize,
}

pub type BatchDeleteOutcome = (usize, Vec<DeletedClipSnapshot>);

/// Per-item terminal disposition under partitioned batch undo restoration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreItemStatus {
    /// Newly restored or resurrected into active history with its live [`ClipItemId`].
    Restored { restored_id: ClipItemId },
    /// Already active in storage (restored by another operation or an earlier retry).
    AlreadyRestored { existing_id: ClipItemId },
    /// Skipped because an active version newer than the snapshot exists; never overwritten.
    SkippedNewerVersion {
        existing_id: ClipItemId,
        expected_updated_at_ms: i64,
        actual_updated_at_ms: i64,
    },
    /// Verification read or storage write failed for this item; retained for retry/reconciliation.
    Failed { reason: String },
    /// Not attempted because an earlier item failed; explicitly retained for retry.
    NotExecuted,
}

impl RestoreItemStatus {
    /// Returns `true` when this item still requires retry or reconciliation and must stay on the
    /// undo stack.
    pub const fn is_remaining(&self) -> bool {
        matches!(self, Self::Failed { .. } | Self::NotExecuted)
    }
}

/// Per-item audit record for one snapshot submitted to batch undo restoration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreItemOutcome {
    pub original_id: ClipItemId,
    pub content_hash: String,
    pub status: RestoreItemStatus,
}

/// Partitioned batch undo restoration outcome guaranteeing mutually exclusive and exhaustive
/// per-item accounting across restored, already-present, version-conflicted, failed, and
/// not-executed snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchRestoreOutcome {
    pub restored_count: usize,
    pub already_restored_count: usize,
    pub skipped_conflict_count: usize,
    pub failed_count: usize,
    pub not_executed_count: usize,
    pub first_restored_id: Option<ClipItemId>,
    pub items: Vec<RestoreItemOutcome>,
}

impl BatchRestoreOutcome {
    /// Builds a validated outcome summary from per-item outcomes in submission order.
    pub fn from_items(items: Vec<RestoreItemOutcome>) -> Self {
        let mut restored_count = 0usize;
        let mut already_restored_count = 0usize;
        let mut skipped_conflict_count = 0usize;
        let mut failed_count = 0usize;
        let mut not_executed_count = 0usize;
        let mut first_restored_id = None;
        for entry in &items {
            match entry.status {
                RestoreItemStatus::Restored { restored_id } => {
                    restored_count += 1;
                    if first_restored_id.is_none() {
                        first_restored_id = Some(restored_id);
                    }
                }
                RestoreItemStatus::AlreadyRestored { existing_id } => {
                    already_restored_count += 1;
                    if first_restored_id.is_none() {
                        first_restored_id = Some(existing_id);
                    }
                }
                RestoreItemStatus::SkippedNewerVersion { .. } => {
                    skipped_conflict_count += 1;
                }
                RestoreItemStatus::Failed { .. } => {
                    failed_count += 1;
                }
                RestoreItemStatus::NotExecuted => {
                    not_executed_count += 1;
                }
            }
        }
        Self {
            restored_count,
            already_restored_count,
            skipped_conflict_count,
            failed_count,
            not_executed_count,
            first_restored_id,
            items,
        }
    }

    /// Returns `true` when at least one item failed verification or persistence.
    pub const fn has_failures(&self) -> bool {
        self.failed_count > 0
    }

    /// Returns `true` when any failed or not-executed items remain eligible for follow-up retry.
    pub const fn has_remaining(&self) -> bool {
        self.failed_count > 0 || self.not_executed_count > 0
    }

    /// Returns indices into the submitted snapshot slice for items that remain uncompleted.
    pub fn remaining_indices(&self) -> Vec<usize> {
        self.items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| item.status.is_remaining().then_some(idx))
            .collect()
    }

    /// Total number of items accounted for across all mutually exclusive status buckets.
    pub const fn total_accounted(&self) -> usize {
        self.restored_count
            + self.already_restored_count
            + self.skipped_conflict_count
            + self.failed_count
            + self.not_executed_count
    }
}
/// Active UI filter criteria driving [`CoreEngine`] snapshot materialization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewFilterState {
    pub active_tab: FilterTab,
    pub active_group_id: Option<GroupId>,
    pub search_query: String,
    pub active_app: Option<String>,
    pub limit: usize,
}
impl Default for ViewFilterState {
    fn default() -> Self {
        Self {
            active_tab: FilterTab::All,
            active_group_id: None,
            search_query: String::new(),
            active_app: None,
            limit: DEFAULT_SNAPSHOT_QUERY_LIMIT,
        }
    }
}
/// Summary counts returned after exporting a `.cbx` migration package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CbxExportStats {
    pub history_exported: usize,
    pub groups_exported: usize,
    pub vault_exported: usize,
    pub vault_skipped_unencrypted: bool,
    pub vault_skipped_locked: bool,
    pub blobs_exported: usize,
    pub encrypted: bool,
    pub config_exported: bool,
}
/// Summary counts returned after importing a `.cbx` migration package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CbxImportStats {
    pub history_imported: usize,
    pub history_skipped_duplicates: usize,
    pub groups_created: usize,
    pub vault_imported: usize,
    pub vault_skipped_duplicates: usize,
    pub encrypted: bool,
    pub config_imported: bool,
    pub source_os: Option<OsKind>,
    /// Count of `thumb_ref`/format `blob_hash` references that pointed at blobs absent from both
    /// the archive and the local CAS and were therefore cleared during import.
    pub dangling_blob_refs_cleared: usize,
}
/// Summary statistics returned after importing a Ditto SQLite database.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DittoImportStats {
    pub imported_items: usize,
    pub skipped_duplicates: usize,
    pub groups_created: usize,
    pub skipped_unsupported: usize,
}

/// Outcome of one [`DittoImportRun::step`] or [`DittoImportRun::cancel`] batch receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DittoImportStep {
    /// One bounded batch has been committed; explicitly distinguishes scanned/processed source
    /// rows from actual persisted commitments and remaining source rows.
    Progress {
        processed: usize,
        total: usize,
        remaining: usize,
        committed_items: usize,
        committed_groups: usize,
        skipped_duplicates: usize,
        skipped_unsupported: usize,
    },
    /// All source batches completed and projections were reconciled (or marked pending).
    Finished(DittoImportStats),
    /// Import was cancelled cleanly between batches; all prior committed batches remain durable.
    Cancelled {
        stats: DittoImportStats,
        processed: usize,
        total: usize,
        remaining: usize,
    },
}

/// Incremental Ditto import: every step commits one bounded batch through the single writer and
/// returns an authoritative [`crate::BatchCommitStepReceipt`].
pub trait DittoImportRun: Send {
    fn step(&mut self) -> crate::BatchCommitStepReceipt<DittoImportStep>;
    fn cancel(&mut self) -> crate::BatchCommitStepReceipt<DittoImportStep>;
}
/// Structured classification for vault unlock, initialization, and passphrase-rotation failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultFailureKind {
    PassphraseTooShort,
    WrongPassphrase,
    KeyMismatch,
    Locked,
    Other(String),
}
impl VaultFailureKind {
    /// Classifies a [`ClipboardXError`] returned by vault operations without substring matching.
    pub fn classify(err: &ClipboardXError) -> Self {
        match err {
            ClipboardXError::Storage(StorageError::VaultPassphraseTooShort) => {
                Self::PassphraseTooShort
            }
            ClipboardXError::Storage(StorageError::InvalidMasterPassword) => Self::WrongPassphrase,
            ClipboardXError::Storage(StorageError::VaultKeyMismatch(_)) => Self::KeyMismatch,
            ClipboardXError::Storage(StorageError::VaultLocked) => Self::Locked,
            other => Self::Other(other.to_string()),
        }
    }
}
/// Default maximum number of clip rows materialized per [`RenderSnapshot`].
pub const DEFAULT_SNAPSHOT_QUERY_LIMIT: usize = 500;
/// `Send`-safe plan capturing which vault passphrase mutation to run on a background thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VaultPassphraseChangePlan {
    pub has_passphrase: bool,
    pub unlocked: bool,
    pub cache_trusted: bool,
}
/// Legacy minimum accepted only when opening data written before the stricter policy.
pub const MIN_LEGACY_AEAD_PASSPHRASE_BYTES: usize = 4;

/// Persisted clip identity and version fingerprint preventing cross-dataset ID reuse or
/// stale-version activation.
#[derive(Clone, PartialEq, Eq)]
pub struct ClipVersionFingerprint {
    pub id: ClipItemId,
    pub updated_at_ms: i64,
    pub content_hash: String,
    sync_uuid: String,
    kind: crate::ClipKind,
    derived_text: Option<std::sync::Arc<str>>,
}

impl std::fmt::Debug for ClipVersionFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipVersionFingerprint")
            .field("id", &self.id)
            .field("updated_at_ms", &self.updated_at_ms)
            .finish_non_exhaustive()
    }
}

impl ClipVersionFingerprint {
    /// Captures the version fingerprint from a displayed [`ClipSummary`].
    pub fn from_summary(summary: &ClipSummary) -> Self {
        Self {
            id: summary.id,
            updated_at_ms: summary.updated_at_ms,
            content_hash: summary.content_hash.clone(),
            sync_uuid: summary.sync_uuid.clone(),
            kind: summary.kind,
            derived_text: summary.derived_text.as_deref().map(std::sync::Arc::from),
        }
    }

    pub fn matches_summary(&self, summary: &ClipSummary) -> bool {
        self.id == summary.id
            && self.updated_at_ms == summary.updated_at_ms
            && self.matches_payload(
                &summary.content_hash,
                &summary.sync_uuid,
                summary.kind,
                summary.derived_text.as_deref(),
            )
    }

    /// Usage can promote a row without changing its payload. An edit can do the opposite.
    pub fn matches_payload(
        &self,
        content_hash: &str,
        sync_uuid: &str,
        kind: crate::ClipKind,
        derived_text: Option<&str>,
    ) -> bool {
        self.content_hash == content_hash
            && self.sync_uuid == sync_uuid
            && self.kind == kind
            && self.derived_text.as_deref() == derived_text
    }
}

/// Activation action kind routed through the unified checked activation pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckedActivationKind {
    /// Regular or Shift-inverted paste (or copy-only) of a persisted clip item.
    Clip {
        version: ClipVersionFingerprint,
        shift_held: bool,
        explicit_plain: Option<bool>,
        transform: Option<crate::TextTransformKind>,
        copy_only: bool,
    },
    /// Extracted image OCR plain-text paste or copy-only bound to its source clip version.
    ClipOcrText {
        version: ClipVersionFingerprint,
        ocr_text: String,
        copy_only: bool,
    },
    /// Encrypted vault entry autofill bound to its entry version and active vault session epoch.
    VaultAutofill {
        id: VaultEntryId,
        updated_at_ms: i64,
        action: AutofillAction,
    },
}

/// Authorization and target preconditions verified before any external clipboard write, usage
/// commit, or synthetic keystroke injection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationPrecondition {
    pub dataset_epoch: DatasetEpoch,
    pub vault_epoch: VaultEpoch,
    pub privacy_epoch: PrivacyEpoch,
    pub expected_foreground: Option<ForegroundWindowToken>,
}

/// Structured reason an activation intent was cancelled before performing any external side effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationCancelReason {
    QueryUnsettled,
    ViewOrQueryGenerationMismatch,
    ItemMissingFromCurrentView,
    ItemVersionMismatch,
    AuthorizationRevoked,
    ForegroundTargetChanged,
}

/// Receipt returned by unified checked activation distinguishing pre-write cancellation from
/// already-executed external side effects (which must never be auto-replayed or misreported).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationOutcome {
    /// Preconditions held and the clipboard write (and optional Stage-2 paste enqueue) ran.
    Executed { stage2_enqueued: bool },
    /// Precondition failed prior to any clipboard write, usage commit, or keystroke injection.
    CancelledBeforeWrite { reason: ActivationCancelReason },
    /// External write failed before committing usage or dispatching Stage-2.
    FailedBeforeWrite { error: String },
}

impl ActivationOutcome {
    /// Returns `true` when the external side effect actually executed.
    pub const fn is_executed(&self) -> bool {
        matches!(self, Self::Executed { .. })
    }
}
