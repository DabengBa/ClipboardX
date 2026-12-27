//! Synchronous single-writer engine state machine ([`CoreEngine`]) coordinating [`HotIndex`],
//! SQLite FTS5 cold-storage fallback, declarative [`MutationEffects`] cache synchronization,
//! and password-free [`RenderSnapshot`] publication.

mod mutations;
mod vault;
mod write_commands;

use cbx_content::{detect_sensitive_credential, parse_query, redact_preview_text};
use cbx_domain::{
    DataRevision, DeletedClipSnapshot, FIRST_SCREEN_MAX_ITEMS, FirstScreenProjection,
    HistoryProjection, ProjectionHealth, ProjectionPendingKind, ProjectionRevision, QueryOutcome,
    QueryRequest, RenderSnapshot, ViewFilterState, detect_otp_code, estimate_clip_summary_bytes,
    project_summary_for_first_screen,
};
use std::ops::BitOr;
use std::sync::Arc;

use arc_swap::ArcSwap;
use cbx_domain::{
    AppConfig, ClipItem, ClipItemId, ClipKind, ClipSummary, ClipboardPayload, ClipboardWriteBatch,
    ClipboardXError, FilterTab, Group, GroupId, OsKind, PendingEvictionStats, StorageError,
    TagSummary, VaultRowMeta, VaultUnlockPolicy,
};
use cbx_storage::HistoryStore;

use crate::clip_ops::{self, current_unix_ms};
use crate::cold_query::query_summaries_with_search_context;
use crate::command_receipts::{CommandReceiptStore, ProjectionRebuildTracker};
use crate::hot_index::{DEFAULT_HOT_INDEX_MAX_BYTES, DEFAULT_HOT_INDEX_SOFT_CAP, HotIndex};
use crate::ingest_coalesce::TransientBorrowTracker;
use crate::search::SearchContext;
use crate::snapshot::{SnapshotReadHandle, SnapshotRevocationGate};
use crate::vault_service::VaultService;

/// Optional callback invoked with the newly published snapshot `revision` after each state update.
pub type EngineWakeup = Arc<dyn Fn(u64) + Send + Sync>;

/// Declarative cache-invalidation and snapshot-publication bitmask applied after every mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct MutationEffects(u8);

impl MutationEffects {
    pub(crate) const HOT_RELOAD: Self = Self(1 << 0);
    pub(crate) const TOTAL_COUNT: Self = Self(1 << 1);
    pub(crate) const PIN_ORDERS: Self = Self(1 << 2);
    pub(crate) const GROUPS: Self = Self(1 << 3);
    pub(crate) const TAGS_AND_EVICTION: Self = Self(1 << 4);
    pub(crate) const VAULT_CACHE: Self = Self(1 << 5);
    pub(crate) const SNAPSHOT: Self = Self(1 << 6);
    pub(crate) const BACKGROUND_SNAPSHOT: Self = Self(1 << 7);

    pub(crate) const VAULT_AND_SNAPSHOT: Self = Self(Self::VAULT_CACHE.0 | Self::SNAPSHOT.0);
    pub(crate) const ALL_STORAGE: Self = Self(
        Self::GROUPS.0
            | Self::TAGS_AND_EVICTION.0
            | Self::HOT_RELOAD.0
            | Self::VAULT_CACHE.0
            | Self::SNAPSHOT.0,
    );

    #[inline]
    pub(crate) const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for MutationEffects {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// Synchronous single-writer engine combining SoA [`HotIndex`] speed with seamless SQLite FTS5
/// cold-storage fallback and atomic [`RenderSnapshot`] publication.
pub struct CoreEngine {
    pub(super) store: HistoryStore,
    pub(super) vault: VaultService,
    pub(super) hot_index: HotIndex,
    pub(super) hot_soft_cap: usize,
    pub(super) ui_visible: bool,
    pub(super) snapshot_dirty: bool,
    pub(super) vault_rows_cache: Arc<[VaultRowMeta]>,
    pub(super) vault_cache_query: Option<String>,
    pub(super) last_observed_data_version: i64,
    pub(super) borrow_tracker: TransientBorrowTracker,
    pub(super) view_filter: ViewFilterState,
    pub(super) config: AppConfig,
    pub(super) groups_cache: Arc<[Group]>,
    pub(super) tags_cache: Arc<[TagSummary]>,
    pub(super) pending_eviction_cache: PendingEvictionStats,
    pub(super) snapshot_cell: Arc<ArcSwap<RenderSnapshot>>,
    pub(super) first_screen_cell: Arc<ArcSwap<FirstScreenProjection>>,
    pub(super) revocation_gate: Arc<SnapshotRevocationGate>,
    pub(super) data_revision: u64,
    pub(super) revision: u64,
    pub(super) command_receipts: CommandReceiptStore,
    pub(super) projection_tracker: ProjectionRebuildTracker,
    pub(super) sync_apply_batch_hits: u64,
    pub(super) wakeup: Option<EngineWakeup>,
}

impl CoreEngine {
    /// Bootstraps a [`CoreEngine`] with [`DEFAULT_HOT_INDEX_SOFT_CAP`] and publishes the initial snapshot.
    pub fn new(
        store: HistoryStore,
        vault: VaultService,
        config: AppConfig,
    ) -> Result<Self, ClipboardXError> {
        Self::with_options(store, vault, config, DEFAULT_HOT_INDEX_SOFT_CAP, None)
    }

    /// Bootstraps a [`CoreEngine`] with an explicit `hot_soft_cap` and optional `wakeup` callback.
    pub fn with_options(
        store: HistoryStore,
        vault: VaultService,
        config: AppConfig,
        hot_soft_cap: usize,
        wakeup: Option<EngineWakeup>,
    ) -> Result<Self, ClipboardXError> {
        vault.set_lock_config(
            config.local.vault_unlock_policy,
            config.local.vault_timeout_minutes,
        );
        if config.local.vault_unlock_policy == VaultUnlockPolicy::TrustedDeviceNoPrompt {
            let _ = vault.try_unlock_trusted(config.local.vault_unlock_policy);
        }

        let groups_cache: Arc<[Group]> = Arc::from(store.taxonomy().list_groups()?);
        let tags_cache: Arc<[TagSummary]> = Arc::from(store.taxonomy().list_all_tags()?);
        let pending_eviction_cache = store.retention().pending_eviction_stats()?;
        let hot_index = hydrate_hot_index_from_store(&store, hot_soft_cap)?;
        let last_observed_data_version = store.data_version().unwrap_or(0);
        let mut borrow_tracker = TransientBorrowTracker::new();
        seed_borrow_tracker_from_hot_index(&mut borrow_tracker, &hot_index);
        let revocation_gate = Arc::new(SnapshotRevocationGate::new());
        let init_epochs = revocation_gate.current_epochs();
        let snapshot_cell = Arc::new(ArcSwap::from_pointee(RenderSnapshot::empty()));
        let first_screen_cell = Arc::new(ArcSwap::from_pointee(
            FirstScreenProjection::unconfirmed_empty(
                init_epochs.dataset,
                init_epochs.vault,
                init_epochs.privacy,
                DataRevision(0),
            ),
        ));

        let mut engine = Self {
            store,
            vault,
            hot_index,
            hot_soft_cap,
            ui_visible: true,
            snapshot_dirty: false,
            vault_rows_cache: Arc::from([]),
            vault_cache_query: None,
            last_observed_data_version,
            borrow_tracker,
            view_filter: ViewFilterState::default(),
            config,
            groups_cache,
            tags_cache,
            pending_eviction_cache,
            snapshot_cell,
            first_screen_cell,
            revocation_gate,
            data_revision: 0,
            revision: 0,
            command_receipts: CommandReceiptStore::new(),
            projection_tracker: ProjectionRebuildTracker::default(),
            sync_apply_batch_hits: 0,
            wakeup,
        };
        engine.publish_snapshot()?;
        Ok(engine)
    }

    /// Controls whether the main UI panel is currently visible.
    ///
    /// While `visible == false`, background clipboard captures update [`HotIndex`] and mark the
    /// snapshot dirty in `O(1)`; transitioning back to `visible == true` immediately materializes
    /// the latest snapshot once.
    pub fn set_ui_visible(&mut self, visible: bool) -> Result<(), ClipboardXError> {
        let changed = self.ui_visible != visible;
        self.ui_visible = visible;
        if visible && self.snapshot_dirty {
            self.publish_snapshot()?;
        } else if !changed {
            return Ok(());
        }
        Ok(())
    }

    /// Returns whether the single-writer engine currently treats the UI panel as visible.
    pub const fn is_ui_visible(&self) -> bool {
        self.ui_visible
    }

    /// Returns a lock-free [`SnapshotReadHandle`] for UI consumers.
    pub fn snapshot_handle(&self) -> SnapshotReadHandle {
        SnapshotReadHandle::new(
            Arc::clone(&self.snapshot_cell),
            Arc::clone(&self.first_screen_cell),
            Arc::clone(&self.revocation_gate),
        )
    }

    /// Returns the most recently published [`RenderSnapshot`], filtered through the revocation gate.
    pub fn current_snapshot(&self) -> Arc<RenderSnapshot> {
        let raw = self.snapshot_cell.load_full();
        self.revocation_gate.sanitize_render_snapshot(&raw)
    }

    /// Returns the bounded default first-screen safe projection, filtered through the revocation gate.
    pub fn current_first_screen(&self) -> Arc<FirstScreenProjection> {
        let raw = self.first_screen_cell.load_full();
        self.revocation_gate.sanitize_first_screen(&raw)
    }

    /// Returns the shared revocation gate governing epoch and ID-suppression checks.
    pub fn revocation_gate(&self) -> &Arc<SnapshotRevocationGate> {
        &self.revocation_gate
    }

    pub fn hot_index(&self) -> &HotIndex {
        &self.hot_index
    }

    pub fn view_filter(&self) -> &ViewFilterState {
        &self.view_filter
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub fn store(&self) -> &HistoryStore {
        &self.store
    }

    pub fn vault(&self) -> &VaultService {
        &self.vault
    }

    pub fn set_wakeup(&mut self, wakeup: Option<EngineWakeup>) {
        self.wakeup = wakeup;
    }

    /// Returns how many times remote synchronization batches have been applied through the
    /// authoritative [`CoreEngine::execute_sync_apply_batch`] receipt boundary.
    pub const fn sync_apply_batch_hits(&self) -> u64 {
        self.sync_apply_batch_hits
    }

    /// Executes a hybrid hot/cold clip summary query without mutating engine state.
    pub fn query_summaries_hybrid(
        &self,
        tab: FilterTab,
        group_id: Option<GroupId>,
        query: &str,
        active_app: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ClipSummary>, ClipboardXError> {
        if limit == 0 || tab == FilterTab::Accounts {
            return Ok(Vec::new());
        }

        let ctx = SearchContext {
            active_app,
            now_ms: current_unix_ms(),
        };
        let hide = self.config.portable.hide_favorites_in_all;
        let complete = self.hot_index.is_complete_mirror();
        if complete
            || (query.trim().is_empty() && group_id.is_none() && tab != FilterTab::Favorites)
        {
            let page = self.hot_index.query(tab, group_id, query, hide, ctx, limit);
            if complete
                || (page.len() == limit
                    && page
                        .last()
                        .is_some_and(|end| self.hot_index.covers_page_end(end)))
            {
                return Ok(page);
            }
        }
        query_summaries_with_search_context(&self.store, tab, group_id, query, hide, ctx, limit)
    }

    /// Returns all unprotected (neither favorited nor top-pinned) clip IDs matching `filter`
    /// without altering the engine's active [`ViewFilterState`] or publishing a snapshot.
    pub fn query_unprotected_ids_for_filter(
        &self,
        filter: &ViewFilterState,
    ) -> Result<Vec<ClipItemId>, ClipboardXError> {
        if filter.active_tab == FilterTab::Accounts || filter.active_tab == FilterTab::Favorites {
            return Ok(Vec::new());
        }
        let rows = self.query_summaries_hybrid(
            filter.active_tab,
            filter.active_group_id,
            &filter.search_query,
            filter.active_app.as_deref(),
            filter.limit,
        )?;
        Ok(rows
            .into_iter()
            .filter(|clip| !clip.is_favorite && !clip.is_top_pinned())
            .map(|clip| clip.id)
            .collect())
    }

    /// Resolves a 1-based history quick-paste slot (`1..=9`) into its [`ClipItemId`] using the
    /// canonical unfiltered `FilterTab::All` order (top-pinned first, then newest history),
    /// strictly excluding encrypted vault entries.
    pub fn resolve_quick_paste_slot_clip_id(
        &self,
        slot: u8,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        if !cbx_domain::is_valid_quick_paste_slot(slot) {
            return Ok(None);
        }
        let idx = usize::from(slot - 1);
        let rows =
            self.query_summaries_hybrid(FilterTab::All, None, "", None, usize::from(slot))?;
        Ok(rows.get(idx).map(|clip| clip.id))
    }

    /// Resolves the exact 0-based index of `id` inside the unfiltered timeline for `tab`.
    pub fn locate_clip_timeline_index(
        &self,
        id: ClipItemId,
        tab: FilterTab,
    ) -> Result<Option<usize>, ClipboardXError> {
        if tab == FilterTab::Accounts {
            return Ok(None);
        }
        let hide = self.config.portable.hide_favorites_in_all;
        if self.hot_index.is_complete_mirror() {
            return Ok(self.hot_index.locate_timeline_index(id, tab, hide));
        }
        let exclude_favorites = hide && tab == FilterTab::All;
        Ok(self
            .store
            .clips()
            .locate_clip_timeline_index(id, tab, exclude_favorites)?)
    }

    fn apply_view_filter_change(
        &mut self,
        mutate: impl FnOnce(&mut ViewFilterState) -> bool,
    ) -> Result<(), ClipboardXError> {
        // Explicit UI view-filter queries always prove a live foreground panel is reading snapshots,
        // so self-heal `ui_visible` and flush any deferred background mutations.
        let was_dirty = self.snapshot_dirty;
        self.ui_visible = true;
        let changed = mutate(&mut self.view_filter);
        if !changed && !was_dirty {
            return Ok(());
        }
        self.publish_snapshot()
    }

    pub fn set_filter(&mut self, next: ViewFilterState) -> Result<(), ClipboardXError> {
        self.apply_view_filter_change(|vf| {
            if *vf == next {
                return false;
            }
            *vf = next;
            true
        })
    }

    /// Executes an explicit [`QueryRequest`] and returns a terminal [`QueryOutcome`].
    ///
    /// Always checks live revocation epochs before returning `Applied` and publishes a cleared
    /// error snapshot when query evaluation fails so stale rows are never reused across filters.
    pub fn execute_query(&mut self, request: &QueryRequest) -> QueryOutcome {
        let pre_epochs = self.revocation_gate.current_epochs();
        if let Some(expected_ds) = request.expected_dataset_epoch
            && expected_ds != pre_epochs.dataset
        {
            return QueryOutcome::Revoked {
                dataset_epoch: pre_epochs.dataset,
                vault_epoch: pre_epochs.vault,
                privacy_epoch: pre_epochs.privacy,
            };
        }
        if request
            .expected_privacy_epoch
            .is_some_and(|expected| expected != pre_epochs.privacy)
            || request
                .expected_vault_epoch
                .is_some_and(|expected| expected != pre_epochs.vault)
        {
            return QueryOutcome::Revoked {
                dataset_epoch: pre_epochs.dataset,
                vault_epoch: pre_epochs.vault,
                privacy_epoch: pre_epochs.privacy,
            };
        }

        let current_snap = self.snapshot_cell.load_full();
        let needs_publish = self.snapshot_dirty
            || !current_snap.confirmed
            || current_snap.query_error.is_some()
            || !current_snap.matches_full_filter(&request.filter)
            || !current_snap.matches_dataset_and_privacy(pre_epochs.dataset, pre_epochs.privacy)
            || !current_snap.matches_vault_epoch(pre_epochs.vault);

        self.ui_visible = true;
        self.view_filter = request.filter.clone();

        if needs_publish && let Err(err) = self.publish_snapshot() {
            return QueryOutcome::ComputeFailed {
                message: err.to_string(),
            };
        }

        let post_epochs = self.revocation_gate.current_epochs();
        if let Some(expected_ds) = request.expected_dataset_epoch
            && expected_ds != post_epochs.dataset
        {
            return QueryOutcome::Revoked {
                dataset_epoch: post_epochs.dataset,
                vault_epoch: post_epochs.vault,
                privacy_epoch: post_epochs.privacy,
            };
        }
        if request
            .expected_privacy_epoch
            .is_some_and(|expected| expected != post_epochs.privacy)
            || request
                .expected_vault_epoch
                .is_some_and(|expected| expected != post_epochs.vault)
        {
            return QueryOutcome::Revoked {
                dataset_epoch: post_epochs.dataset,
                vault_epoch: post_epochs.vault,
                privacy_epoch: post_epochs.privacy,
            };
        }

        let sanitized = self
            .revocation_gate
            .sanitize_render_snapshot(&self.snapshot_cell.load_full());
        if !sanitized.confirmed || !sanitized.matches_full_filter(&request.filter) {
            return QueryOutcome::Revoked {
                dataset_epoch: post_epochs.dataset,
                vault_epoch: post_epochs.vault,
                privacy_epoch: post_epochs.privacy,
            };
        }
        QueryOutcome::Applied(sanitized)
    }

    pub fn set_active_tab(&mut self, tab: FilterTab) -> Result<(), ClipboardXError> {
        self.apply_view_filter_change(|vf| {
            if vf.active_tab == tab {
                return false;
            }
            vf.active_tab = tab;
            true
        })
    }

    pub fn set_active_group(&mut self, group_id: Option<GroupId>) -> Result<(), ClipboardXError> {
        self.apply_view_filter_change(|vf| {
            if vf.active_group_id == group_id {
                return false;
            }
            vf.active_group_id = group_id;
            true
        })
    }

    pub fn set_search_query(&mut self, query: impl Into<String>) -> Result<(), ClipboardXError> {
        let query = query.into();
        self.apply_view_filter_change(|vf| {
            if vf.search_query == query {
                return false;
            }
            vf.search_query = query;
            true
        })
    }

    pub fn set_active_app(&mut self, app: Option<String>) -> Result<(), ClipboardXError> {
        self.apply_view_filter_change(|vf| {
            if vf.active_app == app {
                return false;
            }
            vf.active_app = app;
            true
        })
    }

    pub fn update_config(&mut self, config: AppConfig) -> Result<(), ClipboardXError> {
        let prev = self.config.clone();
        self.config = config;
        if should_bump_privacy_epoch_on_config_change(&prev, &self.config) {
            self.revocation_gate.bump_privacy_epoch();
        }
        let _ = self.vault.set_lock_config(
            self.config.local.vault_unlock_policy,
            self.config.local.vault_timeout_minutes,
        );
        if should_prune_retention_on_config_change(&prev, &self.config) {
            let _ = self.prune_retention();
        }
        if should_purge_otp_on_config_change(&prev, &self.config) {
            let _ = self.purge_expired_otp();
        }
        self.publish_snapshot()
    }

    pub fn shrink_memory(&mut self) {
        self.hot_index.shrink_to_fit();
        self.store.shrink_memory();
        self.vault.shrink_memory();
    }

    pub fn reload_from_storage(&mut self) -> Result<(), ClipboardXError> {
        self.revocation_gate.bump_dataset_epoch();
        self.revocation_gate.bump_vault_epoch();
        self.vault.lock();
        self.command_receipts.clear();
        self.data_revision = 0;
        self.last_observed_data_version = self.store.data_version().unwrap_or(0);
        let res = self.apply_effects(MutationEffects::ALL_STORAGE);
        if res.is_ok() {
            self.projection_tracker.record_rebuild_success();
        }
        res
    }

    /// Returns the current derived projection-rebuild health and degraded status.
    pub fn projection_health(&self) -> ProjectionHealth {
        self.projection_tracker.health()
    }

    /// Rebuilds all derived read models (`HotIndex`, groups, tags, pending eviction stats, and
    /// snapshots) from authoritative SQLite state without mutating persisted data.
    pub fn rebuild_projections_from_authority(
        &mut self,
    ) -> Result<ProjectionRevision, ClipboardXError> {
        match self.apply_effects(MutationEffects::ALL_STORAGE) {
            Ok(()) => {
                self.projection_tracker.record_rebuild_success();
                Ok(ProjectionRevision(self.data_revision))
            }
            Err(err) => {
                self.projection_tracker
                    .record_rebuild_failure(err.to_string());
                self.snapshot_dirty = true;
                self.publish_first_screen_projection();
                Err(err)
            }
        }
    }

    pub fn has_active_otp_items(&self) -> Result<bool, ClipboardXError> {
        Ok(self.store.retention().has_active_otp_items()?)
    }

    pub fn load_cold_clip(&self, id: ClipItemId) -> Result<ClipItem, ClipboardXError> {
        Ok(self.store.clips().get_item(id)?)
    }

    pub fn load_paste_payload(
        &self,
        id: ClipItemId,
        plain_text_only: bool,
    ) -> Result<ClipboardPayload, ClipboardXError> {
        Ok(self
            .store
            .clips()
            .load_write_batch(id, plain_text_only, None)?
            .primary)
    }

    pub fn load_write_batch(
        &self,
        id: ClipItemId,
        force_plain: bool,
        target_os: Option<OsKind>,
    ) -> Result<ClipboardWriteBatch, ClipboardXError> {
        Ok(self
            .store
            .clips()
            .load_write_batch(id, force_plain, target_os)?)
    }

    pub fn capture_undo_snapshot(
        &self,
        id: ClipItemId,
        max_blob_bytes: usize,
    ) -> Result<Option<DeletedClipSnapshot>, ClipboardXError> {
        clip_ops::capture_item_for_undo(&self.store, id, max_blob_bytes)
    }

    pub fn checkpoint_wal_passive(&self) {
        self.store.checkpoint_wal_passive();
        self.vault.checkpoint_wal_passive();
    }

    pub fn checkpoint_wal_truncate(&self) {
        self.store.checkpoint_wal_truncate();
        self.vault.checkpoint_wal_passive();
    }

    pub fn reclaim_disk_space(&self) -> Result<cbx_domain::DiskReclaimOutcome, ClipboardXError> {
        Ok(self.store.reclaim_disk_space()?)
    }

    pub fn cas_thumb_bytes(&self) -> u64 {
        self.store
            .clips()
            .distinct_thumb_refs()
            .unwrap_or_default()
            .iter()
            .map(|h| self.store.blobs().blob_file_len(h))
            .fold(0_u64, u64::saturating_add)
    }

    /// Audits that every resident entry inside [`HotIndex`] matches the authoritative SQLite
    /// `clip_items` record across active existence, metadata, pin order, and total active count.
    pub fn verify_hot_index_matches_sqlite(&self) -> Result<(), ClipboardXError> {
        self.hot_index
            .validate_invariants()
            .map_err(ClipboardXError::validation)?;

        let clips = self.store.clips();
        let db_total = clips.total_count()?;
        if self.hot_index.total_db_count() != db_total {
            return Err(ClipboardXError::validation(format!(
                "HotIndex total_db_count ({}) diverges from SQLite active count ({db_total})",
                self.hot_index.total_db_count()
            )));
        }

        for hot_sum in self.hot_index.resident_summaries() {
            let db_item = clips.get_item(hot_sum.id).map_err(|_| {
                ClipboardXError::validation(format!(
                    "HotIndex resident {:?} missing or non-active in SQLite",
                    hot_sum.id
                ))
            })?;
            let db_sum = &db_item.summary;
            if hot_sum.is_favorite != db_sum.is_favorite
                || hot_sum.pin_order != db_sum.pin_order
                || hot_sum.group_id != db_sum.group_id
                || hot_sum.alias != db_sum.alias
                || hot_sum.derived_text != db_sum.derived_text
                || hot_sum.tags != db_sum.tags
            {
                return Err(ClipboardXError::validation(format!(
                    "HotIndex resident {:?} metadata drift vs SQLite: hot=(favorite={}, pin_order={:?}, group={:?}, alias={:?}, derived={:?}, tags={:?}) vs db=(favorite={}, pin_order={:?}, group={:?}, alias={:?}, derived={:?}, tags={:?})",
                    hot_sum.id,
                    hot_sum.is_favorite,
                    hot_sum.pin_order,
                    hot_sum.group_id,
                    hot_sum.alias,
                    hot_sum.derived_text,
                    hot_sum.tags,
                    db_sum.is_favorite,
                    db_sum.pin_order,
                    db_sum.group_id,
                    db_sum.alias,
                    db_sum.derived_text,
                    db_sum.tags,
                )));
            }
        }

        for (idx, pinned_id) in clips.list_pinned_ids()?.into_iter().enumerate() {
            let expected_order = Some((idx + 1) as i64);
            let Some(hot_sum) = self.hot_index.get_summary(pinned_id) else {
                return Err(ClipboardXError::validation(format!(
                    "SQLite top-pinned item {pinned_id:?} missing from HotIndex"
                )));
            };
            if hot_sum.pin_order != expected_order {
                return Err(ClipboardXError::validation(format!(
                    "SQLite top-pinned item {pinned_id:?} has order {:?} in HotIndex, expected {expected_order:?}",
                    hot_sum.pin_order
                )));
            }
        }

        Ok(())
    }

    pub(super) fn apply_effects_classified(
        &mut self,
        effects: MutationEffects,
    ) -> Result<ProjectionRevision, (ProjectionPendingKind, ClipboardXError)> {
        if effects.contains(MutationEffects::GROUPS) {
            match self.store.taxonomy().list_groups() {
                Ok(groups) => self.groups_cache = Arc::from(groups),
                Err(err) => {
                    let wrapped = ClipboardXError::from(err);
                    self.record_post_commit_projection_failure(
                        ProjectionPendingKind::Groups,
                        &wrapped,
                    );
                    return Err((ProjectionPendingKind::Groups, wrapped));
                }
            }
        }
        if effects.contains(MutationEffects::TAGS_AND_EVICTION) {
            match self.store.taxonomy().list_all_tags() {
                Ok(tags) => self.tags_cache = Arc::from(tags),
                Err(err) => {
                    let wrapped = ClipboardXError::from(err);
                    self.record_post_commit_projection_failure(
                        ProjectionPendingKind::TagsAndEviction,
                        &wrapped,
                    );
                    return Err((ProjectionPendingKind::TagsAndEviction, wrapped));
                }
            }
            match self.store.retention().pending_eviction_stats() {
                Ok(stats) => self.pending_eviction_cache = stats,
                Err(err) => {
                    let wrapped = ClipboardXError::from(err);
                    self.record_post_commit_projection_failure(
                        ProjectionPendingKind::TagsAndEviction,
                        &wrapped,
                    );
                    return Err((ProjectionPendingKind::TagsAndEviction, wrapped));
                }
            }
        }
        if effects.contains(MutationEffects::HOT_RELOAD) {
            if let Err(err) = self.reload_hot_index() {
                self.record_post_commit_projection_failure(
                    ProjectionPendingKind::HotIndexReload,
                    &err,
                );
                return Err((ProjectionPendingKind::HotIndexReload, err));
            }
        } else {
            if effects.contains(MutationEffects::PIN_ORDERS)
                && let Err(err) = self.refresh_pin_orders_in_hot_index()
            {
                self.record_post_commit_projection_failure(ProjectionPendingKind::PinOrders, &err);
                return Err((ProjectionPendingKind::PinOrders, err));
            }
            if effects.contains(MutationEffects::TOTAL_COUNT) {
                match self.store.clips().total_count() {
                    Ok(total) => self.hot_index.set_total_db_count(total),
                    Err(err) => {
                        let wrapped = ClipboardXError::from(err);
                        self.record_post_commit_projection_failure(
                            ProjectionPendingKind::TotalCount,
                            &wrapped,
                        );
                        return Err((ProjectionPendingKind::TotalCount, wrapped));
                    }
                }
            }
        }
        if effects.contains(MutationEffects::VAULT_CACHE) {
            self.vault_cache_query = None;
        }
        if effects.contains(MutationEffects::SNAPSHOT) {
            if let Err(err) = self.publish_snapshot() {
                self.record_post_commit_projection_failure(
                    ProjectionPendingKind::SnapshotPublish,
                    &err,
                );
                return Err((ProjectionPendingKind::SnapshotPublish, err));
            }
        } else if effects.contains(MutationEffects::BACKGROUND_SNAPSHOT)
            && let Err(err) = self.publish_background_snapshot()
        {
            self.record_post_commit_projection_failure(
                ProjectionPendingKind::SnapshotPublish,
                &err,
            );
            return Err((ProjectionPendingKind::SnapshotPublish, err));
        }
        Ok(ProjectionRevision(self.data_revision))
    }

    fn record_post_commit_projection_failure(
        &mut self,
        kind: ProjectionPendingKind,
        err: &ClipboardXError,
    ) {
        self.snapshot_dirty = true;
        self.projection_tracker.mark_pending(kind, err.to_string());
        // Always refresh the wait-free first-screen projection from in-memory HotIndex and
        // push a revocation-filtered snapshot so committed deletions never reappear in the UI.
        self.publish_first_screen_projection();
        let current = self.snapshot_cell.load_full();
        let cleaned = self.revocation_gate.sanitize_render_snapshot(&current);
        self.snapshot_cell.store(cleaned);
        self.bump_revision_and_wake();
    }

    pub(super) fn apply_effects(
        &mut self,
        effects: MutationEffects,
    ) -> Result<(), ClipboardXError> {
        self.apply_effects_classified(effects)
            .map(|_| ())
            .map_err(|(_, err)| err)
    }

    pub(super) fn reload_hot_index(&mut self) -> Result<(), ClipboardXError> {
        self.hot_index = hydrate_hot_index_from_store(&self.store, self.hot_soft_cap)?;
        self.borrow_tracker.reset();
        seed_borrow_tracker_from_hot_index(&mut self.borrow_tracker, &self.hot_index);
        Ok(())
    }

    pub(super) fn refresh_pin_orders_in_hot_index(&mut self) -> Result<(), ClipboardXError> {
        let pinned_ids = self.store.clips().list_pinned_ids()?;
        let missing = self.hot_index.sync_pin_orders(&pinned_ids);
        let mut candidates = Vec::with_capacity(missing.len());
        for pid in missing {
            candidates.push(self.store.clips().load_hot_candidate_by_id(pid)?);
        }
        self.hot_index.upsert_batch(candidates);
        Ok(())
    }

    pub(super) fn upsert_hot_item_from_storage(
        &mut self,
        id: ClipItemId,
    ) -> Result<(), ClipboardXError> {
        let candidate = self.store.clips().load_hot_candidate_by_id(id)?;
        self.hot_index.upsert(candidate);
        Ok(())
    }

    pub(super) fn bump_revision_and_wake(&mut self) {
        self.revision = self.revision.saturating_add(1);
        if let Some(cb) = &self.wakeup {
            cb(self.revision);
        }
    }

    pub(super) fn advance_data_revision(&mut self) {
        self.data_revision = self.data_revision.saturating_add(1);
    }

    /// Incrementally publishes the bounded default first-screen safe projection (`<= 40` rows,
    /// `<= 128 KiB`) directly from in-memory [`HotIndex`] without touching SQLite so hidden-mode
    /// captures keep the instant summon projection fresh and redacted.
    pub(super) fn publish_first_screen_projection(&mut self) {
        let pre_vault_epoch = self.revocation_gate.current_epochs().vault;
        let hide_favorites = self.config.portable.hide_favorites_in_all;
        let mask_sensitive = self.config.portable.mask_sensitive_preview;
        let ctx = SearchContext {
            active_app: None,
            now_ms: current_unix_ms(),
        };
        let raw_rows = self.hot_index.query(
            FilterTab::All,
            None,
            "",
            hide_favorites,
            ctx,
            FIRST_SCREEN_MAX_ITEMS,
        );
        let projected_iter = raw_rows.into_iter().filter_map(|summary| {
            if self.revocation_gate.is_clip_suppressed(summary.id) {
                return None;
            }
            let redacted = redact_summary_if_sensitive(&summary, mask_sensitive);
            Some(project_summary_for_first_screen(
                &summary,
                redacted.as_deref(),
            ))
        });
        let data_rev = DataRevision(self.data_revision);
        let vault_exists = self.vault.exists();
        let vault_has_passphrase = self.vault.has_passphrase_envelope();
        let raw_vault_unlocked = self.vault.is_unlocked();
        let mut proj = FirstScreenProjection::build_bounded(
            self.revocation_gate.current_epochs().dataset,
            pre_vault_epoch,
            self.revocation_gate.current_epochs().privacy,
            data_rev,
            ProjectionRevision(self.data_revision),
            projected_iter,
            self.hot_index.total_db_count(),
            Arc::clone(&self.groups_cache),
            Arc::clone(&self.tags_cache),
            self.pending_eviction_cache,
            vault_exists,
            vault_has_passphrase,
            raw_vault_unlocked,
        );
        let revoked_during_build = self.revocation_gate.with_vault_transition_lock(|| {
            let live = self.revocation_gate.current_epochs();
            proj.dataset_epoch = live.dataset;
            proj.privacy_epoch = live.privacy;
            if raw_vault_unlocked && live.vault != pre_vault_epoch {
                proj.vault_epoch = live.vault;
                proj.vault_unlocked = false;
                self.first_screen_cell.store(Arc::new(proj));
                true
            } else {
                proj.vault_epoch = live.vault;
                self.first_screen_cell.store(Arc::new(proj));
                false
            }
        });
        if revoked_during_build {
            self.vault.lock();
            self.vault_rows_cache = Arc::from([]);
            self.vault_cache_query = None;
        }
    }

    fn publish_background_snapshot(&mut self) -> Result<(), ClipboardXError> {
        self.publish_first_screen_projection();
        if !self.ui_visible {
            self.snapshot_dirty = true;
            self.bump_revision_and_wake();
            return Ok(());
        }
        self.publish_snapshot()
    }

    fn publish_query_error_snapshot(&mut self, err: &ClipboardXError) {
        self.snapshot_dirty = true;
        self.revision = self.revision.saturating_add(1);
        let next_revision = self.revision;
        let epochs = self.revocation_gate.current_epochs();
        let snap = RenderSnapshot::new(
            HistoryProjection {
                revision: next_revision,
                dataset_epoch: epochs.dataset,
                vault_epoch: epochs.vault,
                privacy_epoch: epochs.privacy,
                data_revision: DataRevision(self.data_revision),
                projection_revision: ProjectionRevision(self.data_revision),
                projected_bytes: 0,
                confirmed: false,
                active_tab: self.view_filter.active_tab,
                active_group_id: self.view_filter.active_group_id,
                search_query: Arc::from(self.view_filter.search_query.as_str()),
                active_app: self.view_filter.active_app.as_deref().map(Arc::from),
                query_limit: self.view_filter.limit,
                clips: Arc::from([]),
                groups: Arc::clone(&self.groups_cache),
                all_tags: Arc::clone(&self.tags_cache),
                pending_eviction: self.pending_eviction_cache,
                vault_exists: self.vault.exists(),
                vault_has_passphrase: self.vault.has_passphrase_envelope(),
                vault_unlocked: self.vault.is_unlocked(),
                total_clip_count: self.hot_index.total_db_count(),
                hot_resident_count: self.hot_index.len(),
                invalid_regex: None,
                query_error: Some(Arc::from(err.to_string())),
            },
            Arc::from([]),
        );
        self.snapshot_cell.store(Arc::new(snap));
        if let Some(cb) = &self.wakeup {
            cb(next_revision);
        }
    }

    /// Builds a complete [`RenderSnapshot`] in memory without storing it into `snapshot_cell`.
    ///
    /// Used both by [`Self::publish_snapshot`] and by guarded vault unlock publication so the
    /// final `ArcSwap::store` can be linearized inside `vault_transition_lock`.
    pub(crate) fn build_render_snapshot_without_storing(
        &mut self,
    ) -> Result<(RenderSnapshot, cbx_domain::VaultEpoch), ClipboardXError> {
        let pre_vault_epoch = self.revocation_gate.current_epochs().vault;
        let parsed = parse_query(&self.view_filter.search_query);
        let invalid_regex = cbx_content::validate_query_regex(&parsed)
            .err()
            .map(Arc::<str>::from);

        let clips = if invalid_regex.is_some() {
            Vec::new()
        } else {
            match self.query_summaries_hybrid(
                self.view_filter.active_tab,
                self.view_filter.active_group_id,
                &self.view_filter.search_query,
                self.view_filter.active_app.as_deref(),
                self.view_filter.limit,
            ) {
                Ok(rows) => rows,
                Err(err) => {
                    self.publish_query_error_snapshot(&err);
                    return Err(err);
                }
            }
        };

        let vault_exists = self.vault.exists();
        let vault_has_passphrase = self.vault.has_passphrase_envelope();
        let mut vault_unlocked = self.vault.is_unlocked();
        let revoked_on_expiry = !vault_unlocked && {
            let prior = self.snapshot_cell.load();
            prior.vault_unlocked && prior.vault_epoch == self.revocation_gate.current_epochs().vault
        };
        if revoked_on_expiry {
            self.revocation_gate.bump_vault_epoch();
            self.clear_vault_rows_cache();
        }

        let vault_rows: Arc<[VaultRowMeta]> = if vault_unlocked {
            let vault_query = if self.view_filter.active_tab == FilterTab::Accounts
                || parsed.type_filter == Some(FilterTab::Accounts)
            {
                if parsed.type_filter == Some(FilterTab::Accounts) {
                    parsed.free_text.as_str()
                } else {
                    self.view_filter.search_query.as_str()
                }
            } else {
                ""
            };
            if self.vault_cache_query.as_deref() != Some(vault_query) {
                match self.vault.list_row_metas(vault_query) {
                    Ok(rows) => {
                        self.vault_rows_cache = Arc::from(rows);
                        self.vault_cache_query = Some(vault_query.to_owned());
                    }
                    Err(ClipboardXError::Storage(StorageError::VaultLocked)) => {
                        self.revocation_gate.bump_vault_epoch();
                        vault_unlocked = false;
                        self.clear_vault_rows_cache();
                    }
                    Err(err) => {
                        self.publish_query_error_snapshot(&err);
                        return Err(err);
                    }
                }
            }
            Arc::clone(&self.vault_rows_cache)
        } else {
            if !self.vault_rows_cache.is_empty() || self.vault_cache_query.is_some() {
                self.vault_rows_cache = Arc::from([]);
                self.vault_cache_query = None;
            }
            Arc::clone(&self.vault_rows_cache)
        };

        let next_revision = self.revision.saturating_add(1);
        let epochs = self.revocation_gate.current_epochs();
        let projected_bytes = clips.iter().map(estimate_clip_summary_bytes).sum();
        let snap = RenderSnapshot::new(
            HistoryProjection {
                revision: next_revision,
                dataset_epoch: epochs.dataset,
                vault_epoch: pre_vault_epoch,
                privacy_epoch: epochs.privacy,
                data_revision: DataRevision(self.data_revision),
                projection_revision: ProjectionRevision(self.data_revision),
                projected_bytes,
                confirmed: true,
                active_tab: self.view_filter.active_tab,
                active_group_id: self.view_filter.active_group_id,
                search_query: Arc::from(self.view_filter.search_query.as_str()),
                active_app: self.view_filter.active_app.as_deref().map(Arc::from),
                query_limit: self.view_filter.limit,
                clips: Arc::from(clips),
                groups: Arc::clone(&self.groups_cache),
                all_tags: Arc::clone(&self.tags_cache),
                pending_eviction: self.pending_eviction_cache,
                vault_exists,
                vault_has_passphrase,
                vault_unlocked,
                total_clip_count: self.hot_index.total_db_count(),
                hot_resident_count: self.hot_index.len(),
                invalid_regex,
                query_error: None,
            },
            vault_rows,
        );
        Ok((snap, pre_vault_epoch))
    }

    /// Commits a pre-built snapshot directly into `snapshot_cell` while the caller already holds
    /// the vault transition lock, returning the committed revision for post-lock wakeup dispatch.
    pub(crate) fn commit_prebuilt_snapshot_locked(&mut self, snap: RenderSnapshot) -> u64 {
        let rev = snap.revision;
        self.snapshot_dirty = false;
        self.revision = rev;
        self.snapshot_cell.store(Arc::new(snap));
        rev
    }

    /// Dispatches the optional UI wakeup callback and updates the bounded first-screen projection
    /// after releasing the vault transition lock.
    pub(crate) fn finish_published_snapshot_wakeup(&mut self, revision: u64) {
        self.publish_first_screen_projection();
        if let Some(cb) = &self.wakeup {
            cb(revision);
        }
    }

    pub(super) fn publish_snapshot(&mut self) -> Result<(), ClipboardXError> {
        self.publish_first_screen_projection();
        let (mut snap, pre_vault_epoch) = self.build_render_snapshot_without_storing()?;
        let gate = Arc::clone(&self.revocation_gate);
        let (next_revision, revoked_during_build) = gate.with_vault_transition_lock(|| {
            let live = gate.current_epochs();
            snap.dataset_epoch = live.dataset;
            snap.privacy_epoch = live.privacy;
            let revoked = snap.vault_unlocked && live.vault != pre_vault_epoch;
            if revoked {
                snap.vault_unlocked = false;
                snap.vault_rows = Arc::from([]);
            }
            snap.vault_epoch = live.vault;
            let rev = self.commit_prebuilt_snapshot_locked(snap);
            (rev, revoked)
        });

        if revoked_during_build {
            self.vault.lock();
            self.vault_rows_cache = Arc::from([]);
            self.vault_cache_query = None;
            self.publish_first_screen_projection();
        }

        if let Some(cb) = &self.wakeup {
            cb(next_revision);
        }
        Ok(())
    }
}

pub(super) fn hydrate_hot_index_from_store(
    store: &HistoryStore,
    soft_cap: usize,
) -> Result<HotIndex, ClipboardXError> {
    let clips = store.clips();
    let total_count = clips.total_count()?;
    let candidates = clips.load_hot_candidates_budgeted(soft_cap, DEFAULT_HOT_INDEX_MAX_BYTES)?;
    if candidates.len() as u64 >= total_count {
        return Ok(HotIndex::from_candidates_with_byte_budget(
            candidates,
            total_count,
            soft_cap,
            DEFAULT_HOT_INDEX_MAX_BYTES,
        ));
    }
    let protected = clips.load_protected_hot_candidates()?;
    Ok(HotIndex::from_prefix_with_byte_budget(
        candidates,
        protected,
        total_count,
        soft_cap,
        DEFAULT_HOT_INDEX_MAX_BYTES,
    ))
}

pub(super) fn seed_borrow_tracker_from_hot_index(
    tracker: &mut TransientBorrowTracker,
    hot: &HotIndex,
) {
    if let Some(latest) = hot
        .resident_summaries()
        .max_by_key(|s| (s.updated_at_ms, s.id.0))
    {
        let plain_hash = (latest.kind == ClipKind::Text).then(|| latest.content_hash.clone());
        tracker.seed_initial_active(latest.id, plain_hash, latest.updated_at_ms);
    }
}

/// Returns `true` when updating configuration tightened or newly enabled `retention.max_items`
/// or `retention.max_days`, requiring an immediate retention prune pass.
pub fn should_prune_retention_on_config_change(prev: &AppConfig, next: &AppConfig) -> bool {
    let items_tightened = next.portable.retention.max_items > 0
        && (prev.portable.retention.max_items == 0
            || next.portable.retention.max_items < prev.portable.retention.max_items);
    let days_tightened = next.portable.retention.max_days > 0
        && (prev.portable.retention.max_days == 0
            || next.portable.retention.max_days < prev.portable.retention.max_days);
    items_tightened || days_tightened
}

/// Returns `true` when updating configuration tightened or newly enabled `auto_expire_otp_seconds`,
/// requiring an immediate OTP purge pass.
pub fn should_purge_otp_on_config_change(prev: &AppConfig, next: &AppConfig) -> bool {
    next.portable.auto_expire_otp_seconds > 0
        && (prev.portable.auto_expire_otp_seconds == 0
            || next.portable.auto_expire_otp_seconds < prev.portable.auto_expire_otp_seconds)
}

/// Returns `true` when updating configuration tightened display-time privacy policies so all
/// previously published snapshots and cached views must be invalidated immediately.
pub fn should_bump_privacy_epoch_on_config_change(prev: &AppConfig, next: &AppConfig) -> bool {
    (!prev.portable.mask_sensitive_preview && next.portable.mask_sensitive_preview)
        || (!prev.portable.hide_favorites_in_all && next.portable.hide_favorites_in_all)
        || should_purge_otp_on_config_change(prev, next)
        || (next.portable.app_blacklist.len() > prev.portable.app_blacklist.len())
        || (next.portable.app_blacklist != prev.portable.app_blacklist
            && !next.portable.app_blacklist.is_empty())
}

/// Computes a display-safe masked preview string when privacy masking is active and `summary`
/// carries sensitive credentials, tokens, or OTP codes so raw secrets never enter first-screen
/// projections.
fn redact_summary_if_sensitive(summary: &ClipSummary, mask_sensitive: bool) -> Option<String> {
    if !mask_sensitive {
        return None;
    }
    let effective = summary
        .derived_text
        .as_deref()
        .unwrap_or(summary.preview_text.as_str());
    if let Some(redacted) = redact_preview_text(effective) {
        return Some(redacted.masked_text);
    }
    if detect_sensitive_credential(effective).is_some() || detect_otp_code(effective).is_some() {
        return Some("••••••••".to_owned());
    }
    None
}
