//! Synchronous single-writer engine state machine ([`CoreEngine`]) coordinating [`HotIndex`],
//! SQLite FTS5 cold-storage fallback, and password-free [`RenderSnapshot`] publication.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use cbx_model::{
    AppConfig, CapturedClipboardEvent, ClipItemId, ClipSummary, ClipboardPayload,
    ClipboardWriteBatch, ClipboardXError, ColdClipDetail, FilterTab, Group, GroupId, OsKind,
    PendingEvictionStats, PinMoveDirection, StorageError, TagSummary, VaultEntryDraft,
    VaultEntryId, VaultRowMeta, VaultSecretDetail, VaultUnlockPolicy,
};
use zeroize::Zeroizing;

use crate::hot_index::{DEFAULT_HOT_INDEX_MAX_BYTES, DEFAULT_HOT_INDEX_SOFT_CAP, HotIndex};
use crate::ingest_coalesce::{TransientBorrowTracker, is_safe_to_retract_transient};
use crate::search::{SearchContext, parse_query};
use crate::service::{ClipboardService, DeletedClipSnapshot};
use crate::snapshot::{RenderSnapshot, SnapshotReadHandle};
use crate::vault_service::VaultService;

/// Default maximum number of clip rows materialized per [`RenderSnapshot`].
pub const DEFAULT_SNAPSHOT_QUERY_LIMIT: usize = 500;

/// Optional callback invoked with the newly published snapshot `revision` after each state update.
pub type EngineWakeup = Arc<dyn Fn(u64) + Send + Sync>;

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

/// Synchronous single-writer engine combining SoA [`HotIndex`] speed with seamless SQLite FTS5
/// cold-storage fallback and atomic [`RenderSnapshot`] publication.
pub struct CoreEngine {
    service: ClipboardService,
    vault: VaultService,
    hot_index: HotIndex,
    hot_soft_cap: usize,
    daemon_headless: bool,
    ui_visible: bool,
    snapshot_dirty: bool,
    vault_rows_cache: Arc<[VaultRowMeta]>,
    vault_cache_query: Option<String>,
    last_observed_data_version: i64,
    borrow_tracker: TransientBorrowTracker,
    view_filter: ViewFilterState,
    config: AppConfig,
    groups_cache: Arc<[Group]>,
    tags_cache: Arc<[TagSummary]>,
    pending_eviction_cache: PendingEvictionStats,
    snapshot_cell: Arc<ArcSwap<RenderSnapshot>>,
    revision: u64,
    wakeup: Option<EngineWakeup>,
}

impl CoreEngine {
    /// Bootstraps a [`CoreEngine`] with [`DEFAULT_HOT_INDEX_SOFT_CAP`] and publishes the initial snapshot.
    pub fn new(
        service: ClipboardService,
        vault: VaultService,
        config: AppConfig,
    ) -> Result<Self, ClipboardXError> {
        Self::with_options(service, vault, config, DEFAULT_HOT_INDEX_SOFT_CAP, None)
    }

    /// Bootstraps a [`CoreEngine`] with an explicit `hot_soft_cap` and optional `wakeup` callback.
    pub fn with_options(
        service: ClipboardService,
        vault: VaultService,
        config: AppConfig,
        hot_soft_cap: usize,
        wakeup: Option<EngineWakeup>,
    ) -> Result<Self, ClipboardXError> {
        vault.set_lock_config(config.vault_unlock_policy, config.vault_timeout_minutes);
        if config.vault_unlock_policy == VaultUnlockPolicy::TrustedDeviceNoPrompt {
            let _ = vault.try_unlock_trusted(config.vault_unlock_policy);
        }

        let groups_cache: Arc<[Group]> = Arc::from(service.list_groups()?);
        let tags_cache: Arc<[TagSummary]> = Arc::from(service.list_all_tags()?);
        let pending_eviction_cache = service.pending_eviction_stats()?;
        let hot_index = hydrate_hot_index_from_service(&service, hot_soft_cap)?;
        let last_observed_data_version = service.store().data_version().unwrap_or(0);
        let mut borrow_tracker = TransientBorrowTracker::new();
        seed_borrow_tracker_from_hot_index(&mut borrow_tracker, &hot_index);
        let snapshot_cell = Arc::new(ArcSwap::from_pointee(RenderSnapshot::empty()));

        let mut engine = Self {
            service,
            vault,
            hot_index,
            hot_soft_cap,
            daemon_headless: false,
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
            revision: 0,
            wakeup,
        };
        engine.publish_snapshot()?;
        Ok(engine)
    }

    /// Bootstraps a minimal headless [`CoreEngine`] for a thin background daemon with zero
    /// resident [`HotIndex`] preloading and zero snapshot materialization overhead.
    pub fn daemon_headless(
        service: ClipboardService,
        vault: VaultService,
        config: AppConfig,
        wakeup: Option<EngineWakeup>,
    ) -> Result<Self, ClipboardXError> {
        vault.set_lock_config(config.vault_unlock_policy, config.vault_timeout_minutes);
        let last_observed_data_version = service.store().data_version().unwrap_or(0);
        let snapshot_cell = Arc::new(ArcSwap::from_pointee(RenderSnapshot::empty()));
        service.shrink_memory();
        Ok(Self {
            service,
            vault,
            hot_index: HotIndex::new(0),
            hot_soft_cap: 0,
            daemon_headless: true,
            ui_visible: false,
            snapshot_dirty: false,
            vault_rows_cache: Arc::from([]),
            vault_cache_query: None,
            last_observed_data_version,
            borrow_tracker: TransientBorrowTracker::new(),
            view_filter: ViewFilterState::default(),
            config,
            groups_cache: Arc::from([]),
            tags_cache: Arc::from([]),
            pending_eviction_cache: PendingEvictionStats::default(),
            snapshot_cell,
            revision: 0,
            wakeup,
        })
    }

    /// Controls whether the main UI panel is currently visible.
    ///
    /// While `visible == false`, background clipboard captures update [`HotIndex`] and mark the
    /// snapshot dirty in `O(1)` without sorting 200+ summaries or scanning `vault.db`; transitioning
    /// back to `visible == true` immediately materializes the latest snapshot once.
    pub fn set_ui_visible(&mut self, visible: bool) -> Result<(), ClipboardXError> {
        if self.daemon_headless {
            return Ok(());
        }
        let changed = self.ui_visible != visible;
        self.ui_visible = visible;
        if visible && self.snapshot_dirty {
            self.publish_snapshot()?;
        } else if !changed {
            return Ok(());
        }
        Ok(())
    }

    fn invalidate_vault_cache(&mut self) {
        self.vault_cache_query = None;
    }

    /// Expands the resident [`HotIndex`] capacity asynchronously after an ultra-fast initial
    /// first-screen hydration so startup stays instant while subsequent searches hit warm RAM.
    pub fn expand_hot_index(&mut self, new_soft_cap: usize) -> Result<(), ClipboardXError> {
        if self.daemon_headless || new_soft_cap <= self.hot_soft_cap {
            return Ok(());
        }
        self.hot_soft_cap = new_soft_cap;
        self.reload_hot_index()?;
        self.publish_snapshot()
    }

    /// Exports a zeroizing copy of the unlocked vault DEK without renewing idle expiration.
    pub fn export_vault_dek(&self) -> Option<Zeroizing<[u8; 32]>> {
        self.vault.export_unlocked_dek()
    }

    /// Registers lifecycle callbacks triggered on explicit user vault activity and timeout lock.
    pub fn set_vault_session_hooks(
        &self,
        on_active_activity: Arc<dyn Fn() + Send + Sync>,
        on_timeout_expired: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.vault
            .set_session_lifecycle_hooks(on_active_activity, on_timeout_expired);
    }

    /// Restores an unlocked vault session from a zeroizing DEK handed over by the thin daemon,
    /// preserving the remaining idle TTL without extending timeout expiration.
    pub fn restore_vault_dek(
        &mut self,
        dek: Zeroizing<[u8; 32]>,
        remaining_ttl_ms: Option<u64>,
    ) -> Result<(), ClipboardXError> {
        self.vault
            .restore_unlocked_session_with_dek(dek, remaining_ttl_ms)?;
        self.invalidate_vault_cache();
        if !self.daemon_headless {
            self.publish_snapshot()?;
        }
        Ok(())
    }

    /// Returns a lock-free [`SnapshotReadHandle`] for UI consumers.
    pub fn snapshot_handle(&self) -> SnapshotReadHandle {
        SnapshotReadHandle::new(Arc::clone(&self.snapshot_cell))
    }

    /// Returns the most recently published [`RenderSnapshot`].
    pub fn current_snapshot(&self) -> Arc<RenderSnapshot> {
        self.snapshot_cell.load_full()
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

    pub fn service(&self) -> &ClipboardService {
        &self.service
    }

    pub fn vault(&self) -> &VaultService {
        &self.vault
    }

    pub fn set_wakeup(&mut self, wakeup: Option<EngineWakeup>) {
        self.wakeup = wakeup;
    }

    /// Executes a hybrid hot/cold clip summary query without mutating engine state.
    ///
    /// A partial mirror may answer only a browse page known to precede all cold rows.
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
        let hide = self.config.hide_favorites_in_all;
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
        self.service
            .query_summaries_with_search_context(tab, group_id, query, hide, ctx, limit)
    }

    /// Resolves the exact 0-based index of `id` inside the unfiltered timeline for `tab`,
    /// answering in memory when [`HotIndex`] is a complete mirror and falling back to an indexed
    /// SQLite rank query for cold histories.
    pub fn locate_clip_timeline_index(
        &self,
        id: ClipItemId,
        tab: FilterTab,
    ) -> Result<Option<usize>, ClipboardXError> {
        if tab == FilterTab::Accounts {
            return Ok(None);
        }
        let hide = self.config.hide_favorites_in_all;
        if self.hot_index.is_complete_mirror() {
            return Ok(self.hot_index.locate_timeline_index(id, tab, hide));
        }
        let exclude_favorites = hide && tab == FilterTab::All;
        Ok(self
            .service
            .store()
            .locate_clip_timeline_index(id, tab, exclude_favorites)?)
    }

    pub fn set_filter(&mut self, next: ViewFilterState) -> Result<(), ClipboardXError> {
        // Explicit UI view-filter queries always prove a live foreground panel is reading snapshots,
        // so self-heal `ui_visible` and flush any deferred background mutations even when the
        // requested filter matches the last hidden filter.
        let was_dirty = self.snapshot_dirty;
        self.ui_visible = true;
        if self.view_filter == next && !was_dirty {
            return Ok(());
        }
        self.view_filter = next;
        self.publish_snapshot()
    }

    pub fn set_active_tab(&mut self, tab: FilterTab) -> Result<(), ClipboardXError> {
        let was_dirty = self.snapshot_dirty;
        self.ui_visible = true;
        if self.view_filter.active_tab == tab && !was_dirty {
            return Ok(());
        }
        self.view_filter.active_tab = tab;
        self.publish_snapshot()
    }

    pub fn set_active_group(&mut self, group_id: Option<GroupId>) -> Result<(), ClipboardXError> {
        let was_dirty = self.snapshot_dirty;
        self.ui_visible = true;
        if self.view_filter.active_group_id == group_id && !was_dirty {
            return Ok(());
        }
        self.view_filter.active_group_id = group_id;
        self.publish_snapshot()
    }

    pub fn set_search_query(&mut self, query: impl Into<String>) -> Result<(), ClipboardXError> {
        let query = query.into();
        let was_dirty = self.snapshot_dirty;
        self.ui_visible = true;
        if self.view_filter.search_query == query && !was_dirty {
            return Ok(());
        }
        self.view_filter.search_query = query;
        self.publish_snapshot()
    }

    pub fn set_active_app(&mut self, app: Option<String>) -> Result<(), ClipboardXError> {
        let was_dirty = self.snapshot_dirty;
        self.ui_visible = true;
        if self.view_filter.active_app == app && !was_dirty {
            return Ok(());
        }
        self.view_filter.active_app = app;
        self.publish_snapshot()
    }

    pub fn ingest_event(
        &mut self,
        event: CapturedClipboardEvent,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        let captured_at_ms = event.captured_at_ms;
        let revert_hint: Option<(ClipItemId, String)> = self
            .borrow_tracker
            .revert_plain_target(captured_at_ms)
            .map(|(id, hash)| (id, hash.to_owned()));
        let revert_ref = revert_hint.as_ref().map(|(id, h)| (*id, h.as_str()));

        let maybe_outcome = self
            .service
            .ingest_event_detailed(event, &self.config, revert_ref)?;
        let Some(outcome) = maybe_outcome else {
            return Ok(None);
        };

        let id = outcome.id;
        if let Some(transient_id) = self.borrow_tracker.observe_ingest(&outcome)
            && transient_id != id
            && let Ok(transient_item) = self.service.get_item(transient_id)
            && is_safe_to_retract_transient(&transient_item.summary)
        {
            self.service.delete_item(transient_id)?;
            let _ = self.hot_index.remove(transient_id);
        }

        if self.daemon_headless {
            self.service.shrink_memory();
            self.notify_daemon_mutation();
            return Ok(Some(id));
        }

        self.upsert_hot_item_from_storage(id)?;
        self.hot_index
            .set_total_db_count(self.service.total_count()?);
        self.refresh_tags_and_eviction_cache()?;
        self.publish_background_snapshot()?;
        Ok(Some(id))
    }

    pub fn create_text_item(
        &mut self,
        text: &str,
        alias: &str,
        group_id: Option<GroupId>,
    ) -> Result<ClipItemId, ClipboardXError> {
        let id = self.service.create_text_item_with_options(
            text,
            alias,
            group_id,
            self.config.mask_sensitive_preview,
        )?;
        self.borrow_tracker
            .record_direct_active_mutation(id, Some(text), current_unix_ms());
        self.upsert_hot_item_from_storage(id)?;
        self.hot_index
            .set_total_db_count(self.service.total_count()?);
        self.publish_snapshot()?;
        Ok(id)
    }

    pub fn update_item_text(
        &mut self,
        id: ClipItemId,
        new_text: &str,
    ) -> Result<ClipItemId, ClipboardXError> {
        let was_top_pinned = self
            .hot_index
            .get_summary(id)
            .is_some_and(|s| s.is_top_pinned());
        let final_id = self.service.update_item_text_with_options(
            id,
            new_text,
            self.config.mask_sensitive_preview,
        )?;
        if final_id != id {
            let _ = self.hot_index.remove(id);
            self.borrow_tracker.forget_item(id);
            if was_top_pinned {
                self.refresh_pin_orders_in_hot_index()?;
            }
        }
        self.borrow_tracker.record_direct_active_mutation(
            final_id,
            Some(new_text),
            current_unix_ms(),
        );
        self.upsert_hot_item_from_storage(final_id)?;
        self.hot_index
            .set_total_db_count(self.service.total_count()?);
        self.refresh_tags_and_eviction_cache()?;
        self.publish_snapshot()?;
        Ok(final_id)
    }

    pub fn toggle_favorite(&mut self, id: ClipItemId) -> Result<bool, ClipboardXError> {
        let pinned = self.service.toggle_pin(id)?;
        if !self.hot_index.update_favorite(id, pinned) && pinned {
            self.upsert_hot_item_from_storage(id)?;
        }
        self.publish_snapshot()?;
        Ok(pinned)
    }

    pub fn pin_item(&mut self, id: ClipItemId) -> Result<i64, ClipboardXError> {
        let order = self.service.pin_item(id)?;
        self.refresh_pin_orders_in_hot_index()?;
        self.publish_snapshot()?;
        Ok(order)
    }

    pub fn unpin_item(&mut self, id: ClipItemId) -> Result<bool, ClipboardXError> {
        let changed = self.service.unpin_item(id)?;
        if changed {
            self.refresh_pin_orders_in_hot_index()?;
            self.publish_snapshot()?;
        }
        Ok(changed)
    }

    pub fn move_pinned_item(
        &mut self,
        id: ClipItemId,
        direction: PinMoveDirection,
    ) -> Result<Option<i64>, ClipboardXError> {
        let next = self.service.move_pinned_item(id, direction)?;
        if next.is_some() {
            self.refresh_pin_orders_in_hot_index()?;
            self.publish_snapshot()?;
        }
        Ok(next)
    }

    pub fn move_pinned_to(
        &mut self,
        id: ClipItemId,
        target_index: usize,
    ) -> Result<Option<i64>, ClipboardXError> {
        let next = self.service.move_pinned_to(id, target_index)?;
        if next.is_some() {
            self.refresh_pin_orders_in_hot_index()?;
            self.publish_snapshot()?;
        }
        Ok(next)
    }

    pub fn record_paste_usage(
        &mut self,
        id: ClipItemId,
        target_app_name: Option<&str>,
        move_to_top: bool,
    ) -> Result<bool, ClipboardXError> {
        let promoted = self
            .service
            .record_paste_usage(id, target_app_name, move_to_top)?;
        if self.hot_index.contains(id) || promoted {
            self.upsert_hot_item_from_storage(id)?;
        }
        self.publish_snapshot()?;
        Ok(promoted)
    }

    pub fn update_alias(&mut self, id: ClipItemId, alias: &str) -> Result<(), ClipboardXError> {
        self.service.update_alias(id, alias)?;
        let _ = self.hot_index.update_alias(id, alias);
        self.publish_snapshot()
    }

    pub fn set_derived_text(
        &mut self,
        id: ClipItemId,
        derived_text: Option<&str>,
    ) -> Result<(), ClipboardXError> {
        self.service.set_derived_text(id, derived_text)?;
        if self.hot_index.contains(id) {
            self.upsert_hot_item_from_storage(id)?;
        }
        self.publish_snapshot()
    }

    pub fn update_ocr_text(
        &mut self,
        id: ClipItemId,
        ocr_text: &str,
    ) -> Result<(), ClipboardXError> {
        self.service.update_ocr_text(id, ocr_text)?;
        if self.daemon_headless {
            self.service.shrink_memory();
            self.notify_daemon_mutation();
            return Ok(());
        }
        let _ = self.hot_index.update_ocr_text(id, ocr_text);
        self.publish_background_snapshot()
    }

    pub fn create_group(&mut self, name: &str) -> Result<GroupId, ClipboardXError> {
        let gid = self.service.create_group(name)?;
        self.groups_cache = Arc::from(self.service.list_groups()?);
        self.publish_snapshot()?;
        Ok(gid)
    }

    pub fn rename_group(&mut self, id: GroupId, new_name: &str) -> Result<String, ClipboardXError> {
        let renamed = self.service.rename_group(id, new_name)?;
        self.groups_cache = Arc::from(self.service.list_groups()?);
        self.publish_snapshot()?;
        Ok(renamed)
    }

    pub fn delete_group(&mut self, id: GroupId) -> Result<(), ClipboardXError> {
        self.service.delete_group(id)?;
        if self.view_filter.active_group_id == Some(id) {
            self.view_filter.active_group_id = None;
        }
        self.hot_index.clear_deleted_group(id);
        self.groups_cache = Arc::from(self.service.list_groups()?);
        self.publish_snapshot()
    }

    pub fn assign_group(
        &mut self,
        item_id: ClipItemId,
        group_id: Option<GroupId>,
    ) -> Result<(), ClipboardXError> {
        self.service.assign_group(item_id, group_id)?;
        if !self.hot_index.update_group(item_id, group_id) && group_id.is_some() {
            self.upsert_hot_item_from_storage(item_id)?;
        }
        self.publish_snapshot()
    }

    pub fn assign_group_batch(
        &mut self,
        ids: &[ClipItemId],
        group_id: Option<GroupId>,
    ) -> Result<usize, ClipboardXError> {
        let updated = self.service.assign_group_batch(ids, group_id)?;
        if updated > 0 {
            for &item_id in ids {
                if !self.hot_index.update_group(item_id, group_id)
                    && group_id.is_some()
                    && let Ok(cand) = self.service.load_hot_candidate_by_id(item_id)
                {
                    self.hot_index.upsert(cand);
                }
            }
            self.publish_snapshot()?;
        }
        Ok(updated)
    }

    pub fn add_item_tag(
        &mut self,
        id: ClipItemId,
        tag: impl AsRef<str>,
    ) -> Result<Vec<String>, ClipboardXError> {
        let tags = self.service.add_item_tag(id, tag.as_ref())?;
        if !self.hot_index.update_tags(id, tags.clone()) && !tags.is_empty() {
            self.upsert_hot_item_from_storage(id)?;
        }
        self.refresh_tags_and_eviction_cache()?;
        self.publish_snapshot()?;
        Ok(tags)
    }

    pub fn remove_item_tag(
        &mut self,
        id: ClipItemId,
        tag: impl AsRef<str>,
    ) -> Result<Vec<String>, ClipboardXError> {
        let tags = self.service.remove_item_tag(id, tag.as_ref())?;
        let _ = self.hot_index.update_tags(id, tags.clone());
        self.refresh_tags_and_eviction_cache()?;
        self.publish_snapshot()?;
        Ok(tags)
    }

    pub fn set_item_tags(
        &mut self,
        id: ClipItemId,
        tags: Vec<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        let final_tags = self.service.set_item_tags(id, &tags)?;
        if !self.hot_index.update_tags(id, final_tags.clone()) && !final_tags.is_empty() {
            self.upsert_hot_item_from_storage(id)?;
        }
        self.refresh_tags_and_eviction_cache()?;
        self.publish_snapshot()?;
        Ok(final_tags)
    }

    pub fn delete_item(&mut self, id: ClipItemId) -> Result<(), ClipboardXError> {
        let was_top_pinned = self
            .hot_index
            .get_summary(id)
            .map(|s| s.is_top_pinned())
            .or_else(|| {
                self.service
                    .get_item(id)
                    .ok()
                    .map(|it| it.summary.is_top_pinned())
            })
            .unwrap_or(false);
        self.service.delete_item(id)?;
        let _ = self.hot_index.remove(id);
        self.borrow_tracker.forget_item(id);
        if was_top_pinned {
            self.refresh_pin_orders_in_hot_index()?;
        }
        self.hot_index
            .set_total_db_count(self.service.total_count()?);
        self.refresh_tags_and_eviction_cache()?;
        self.publish_snapshot()
    }

    pub fn restore_deleted_item(
        &mut self,
        snapshot: &DeletedClipSnapshot,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        let restored = self.service.restore_deleted_item(snapshot)?;
        if let Some(id) = restored {
            self.upsert_hot_item_from_storage(id)?;
            if snapshot.item.summary.pin_order.is_some() {
                self.refresh_pin_orders_in_hot_index()?;
            }
            self.hot_index
                .set_total_db_count(self.service.total_count()?);
            self.refresh_tags_and_eviction_cache()?;
            self.publish_snapshot()?;
        }
        Ok(restored)
    }

    /// Captures bounded undo snapshots (when `undo_budget` is provided and `ids.len()` fits),
    /// deletes `ids` atomically in a single SQLite transaction, updates [`HotIndex`], and publishes
    /// at most one [`RenderSnapshot`].
    pub fn delete_items_batch(
        &mut self,
        ids: &[ClipItemId],
        undo_budget: Option<crate::service::UndoCaptureBudget>,
    ) -> Result<(usize, Vec<DeletedClipSnapshot>), ClipboardXError> {
        if ids.is_empty() {
            return Ok((0, Vec::new()));
        }
        let snapshots = undo_budget
            .map(|b| self.service.capture_items_for_undo_bounded(ids, b))
            .unwrap_or_default();
        let was_complete = self.hot_index.is_complete_mirror();
        let any_top_pinned = ids.iter().any(|&id| {
            self.hot_index
                .get_summary(id)
                .is_some_and(|s| s.is_top_pinned())
        }) || snapshots.iter().any(|s| s.item.summary.is_top_pinned());

        let deleted = self.service.delete_items_batch(ids)?;
        if deleted > 0 {
            self.hot_index.remove_many(ids);
            for &id in ids {
                self.borrow_tracker.forget_item(id);
            }
            if !was_complete && self.hot_index.len() < self.hot_index.soft_cap() {
                self.reload_hot_index()?;
            } else {
                if any_top_pinned {
                    self.refresh_pin_orders_in_hot_index()?;
                }
                self.hot_index
                    .set_total_db_count(self.service.total_count()?);
            }
            self.refresh_tags_and_eviction_cache()?;
            self.publish_snapshot()?;
        }
        Ok((deleted, snapshots))
    }

    /// Restores a batch of deleted clip snapshots and publishes a single [`RenderSnapshot`] update.
    pub fn restore_deleted_items_batch(
        &mut self,
        snapshots: &[DeletedClipSnapshot],
    ) -> Result<(usize, Option<ClipItemId>), ClipboardXError> {
        let mut restored_first = None;
        let mut restored_count = 0usize;
        let mut any_top_pinned = false;
        for snap in snapshots {
            if let Some(id) = self.service.restore_deleted_item(snap)? {
                restored_count += 1;
                if restored_first.is_none() {
                    restored_first = Some(id);
                }
                any_top_pinned |= snap.item.summary.pin_order.is_some();
                self.upsert_hot_item_from_storage(id)?;
            }
        }
        if restored_count > 0 {
            if any_top_pinned {
                self.refresh_pin_orders_in_hot_index()?;
            }
            self.hot_index
                .set_total_db_count(self.service.total_count()?);
            self.refresh_tags_and_eviction_cache()?;
            self.publish_snapshot()?;
        }
        Ok((restored_count, restored_first))
    }

    pub fn clear_unpinned(&mut self) -> Result<usize, ClipboardXError> {
        let was_complete = self.hot_index.is_complete_mirror();
        let deleted = self.service.clear_unpinned()?;
        self.borrow_tracker.reset();
        if was_complete {
            self.hot_index.clear_unpinned();
            self.hot_index
                .set_total_db_count(self.service.total_count()?);
            seed_borrow_tracker_from_hot_index(&mut self.borrow_tracker, &self.hot_index);
        } else {
            self.reload_hot_index()?;
        }
        self.refresh_tags_and_eviction_cache()?;
        self.publish_snapshot()?;
        Ok(deleted)
    }

    pub fn update_config(&mut self, config: AppConfig) -> Result<(), ClipboardXError> {
        let prev = self.config.clone();
        self.config = config;
        let _ = self.vault.set_lock_config(
            self.config.vault_unlock_policy,
            self.config.vault_timeout_minutes,
        );
        if self.config.vault_unlock_policy == VaultUnlockPolicy::TrustedDeviceNoPrompt
            && prev.vault_unlock_policy != VaultUnlockPolicy::TrustedDeviceNoPrompt
        {
            let _ = self
                .vault
                .try_unlock_trusted(self.config.vault_unlock_policy);
        }
        if should_prune_retention_on_config_change(&prev, &self.config) {
            let _ = self.prune_retention();
        }
        if should_purge_otp_on_config_change(&prev, &self.config) {
            let _ = self.purge_expired_otp();
        }
        self.publish_snapshot()
    }

    /// Passively checks whether the active vault session has timed out, zeroing its DEK and
    /// publishing a locked snapshot immediately when an unlocked session transitions to locked.
    pub fn expire_vault_if_timed_out(&mut self) -> Result<bool, ClipboardXError> {
        let expired = self.vault.expire_if_timed_out();
        if expired || (self.snapshot_cell.load().vault_unlocked && !self.vault.is_unlocked()) {
            self.invalidate_vault_cache();
            self.publish_snapshot()?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn purge_expired_otp(&mut self) -> Result<usize, ClipboardXError> {
        let deleted = self
            .service
            .purge_expired_otp(self.config.auto_expire_otp_seconds)?;
        if deleted > 0 {
            if self.daemon_headless {
                self.service.shrink_memory();
                self.notify_daemon_mutation();
            } else {
                self.reload_hot_index()?;
                self.refresh_tags_and_eviction_cache()?;
                self.publish_background_snapshot()?;
            }
        }
        Ok(deleted)
    }

    pub fn has_active_otp_items(&self) -> Result<bool, ClipboardXError> {
        self.service.has_active_otp_items()
    }

    pub fn prune_retention(&mut self) -> Result<usize, ClipboardXError> {
        let outcome = self
            .service
            .prune_retention_returning_ids(&self.config.retention)?;
        if outcome.affected_count > 0 {
            if self.daemon_headless {
                self.service.shrink_memory();
                self.notify_daemon_mutation();
            } else {
                if self.hot_index.is_complete_mirror() {
                    for id in outcome.removed_active_ids {
                        let _ = self.hot_index.remove(id);
                    }
                    self.hot_index
                        .set_total_db_count(self.service.total_count()?);
                } else {
                    self.reload_hot_index()?;
                }
                self.refresh_tags_and_eviction_cache()?;
                self.publish_background_snapshot()?;
            }
        }
        Ok(outcome.affected_count)
    }

    pub fn restore_all_pending_eviction(&mut self) -> Result<usize, ClipboardXError> {
        let restored = self.service.restore_all_pending_eviction()?;
        if restored > 0 {
            self.reload_from_storage()?;
        } else {
            self.refresh_tags_and_eviction_cache()?;
            self.publish_snapshot()?;
        }
        Ok(restored)
    }

    pub fn purge_pending_eviction_now(&mut self) -> Result<usize, ClipboardXError> {
        let purged = self.service.purge_pending_eviction_now()?;
        self.refresh_tags_and_eviction_cache()?;
        self.publish_snapshot()?;
        Ok(purged)
    }

    pub fn shrink_memory(&mut self) {
        self.hot_index.shrink_to_fit();
        self.service.shrink_memory();
        self.vault.shrink_memory();
    }

    pub fn reload_from_storage(&mut self) -> Result<(), ClipboardXError> {
        self.groups_cache = Arc::from(self.service.list_groups()?);
        self.refresh_tags_and_eviction_cache()?;
        self.reload_hot_index()?;
        self.invalidate_vault_cache();
        self.last_observed_data_version = self.service.store().data_version().unwrap_or(0);
        self.publish_snapshot()
    }

    /// Reloads hot state from SQLite only when another connection has committed changes since
    /// the last observed `PRAGMA data_version`, avoiding redundant full-table reloads on bursty
    /// cross-process `HistoryUpdated` notifications.
    pub fn reload_if_externally_modified(&mut self) -> Result<bool, ClipboardXError> {
        let current = self.service.store().data_version()?;
        if current == self.last_observed_data_version {
            return Ok(false);
        }
        self.reload_from_storage()?;
        Ok(true)
    }

    pub fn try_unlock_vault_trusted(&mut self) -> Result<bool, ClipboardXError> {
        let unlocked = self
            .vault
            .try_unlock_trusted(self.config.vault_unlock_policy)?;
        self.invalidate_vault_cache();
        self.publish_snapshot()?;
        Ok(unlocked)
    }

    pub fn init_vault_with_passphrase(
        &mut self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        self.vault.init_with_passphrase(passphrase, cache_trusted)?;
        self.invalidate_vault_cache();
        self.publish_snapshot()
    }

    pub fn unlock_vault_with_passphrase(
        &mut self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        self.vault
            .unlock_with_passphrase(passphrase, cache_trusted)?;
        self.invalidate_vault_cache();
        self.publish_snapshot()
    }

    pub fn lock_vault(&mut self) -> Result<(), ClipboardXError> {
        self.vault.lock();
        self.invalidate_vault_cache();
        self.publish_snapshot()
    }

    pub fn reset_vault(&mut self) -> Result<(), ClipboardXError> {
        self.vault.reset_vault()?;
        self.invalidate_vault_cache();
        self.publish_snapshot()
    }

    pub fn change_vault_passphrase(
        &mut self,
        current: &[u8],
        next: &[u8],
    ) -> Result<(), ClipboardXError> {
        self.vault.change_passphrase(current, next)?;
        self.invalidate_vault_cache();
        self.publish_snapshot()
    }

    fn sync_snapshot_if_vault_locked<T>(&mut self, res: &Result<T, ClipboardXError>) {
        if matches!(
            res,
            Err(ClipboardXError::Storage(StorageError::VaultLocked))
        ) && self.snapshot_cell.load().vault_unlocked
        {
            self.invalidate_vault_cache();
            let _ = self.publish_snapshot();
        }
    }

    pub fn attach_vault_passphrase_while_unlocked(
        &mut self,
        next: &[u8],
    ) -> Result<(), ClipboardXError> {
        let res = self.vault.attach_passphrase_while_unlocked(next);
        self.sync_snapshot_if_vault_locked(&res);
        res?;
        self.invalidate_vault_cache();
        self.publish_snapshot()
    }

    pub fn enable_vault_trusted_while_unlocked(&mut self) -> Result<(), ClipboardXError> {
        let res = self.vault.enable_trusted_while_unlocked();
        self.sync_snapshot_if_vault_locked(&res);
        res
    }

    pub fn clear_vault_trusted_cache(&mut self) -> Result<(), ClipboardXError> {
        self.vault.clear_trusted_cache()
    }

    pub fn create_vault_entry(
        &mut self,
        draft: &VaultEntryDraft,
    ) -> Result<VaultEntryId, ClipboardXError> {
        let res = self.vault.create_entry(draft);
        self.sync_snapshot_if_vault_locked(&res);
        let id = res?;
        self.invalidate_vault_cache();
        self.publish_snapshot()?;
        Ok(id)
    }

    pub fn update_vault_entry(
        &mut self,
        id: VaultEntryId,
        draft: &VaultEntryDraft,
    ) -> Result<(), ClipboardXError> {
        let res = self.vault.update_entry(id, draft);
        self.sync_snapshot_if_vault_locked(&res);
        res?;
        self.invalidate_vault_cache();
        self.publish_snapshot()
    }

    pub fn toggle_vault_auto_submit(&mut self, id: VaultEntryId) -> Result<bool, ClipboardXError> {
        let res = self.vault.toggle_auto_submit(id);
        self.sync_snapshot_if_vault_locked(&res);
        let next = res?;
        self.invalidate_vault_cache();
        self.publish_snapshot()?;
        Ok(next)
    }

    pub fn delete_vault_entry(&mut self, id: VaultEntryId) -> Result<(), ClipboardXError> {
        let res = self.vault.delete_entry(id);
        self.sync_snapshot_if_vault_locked(&res);
        res?;
        self.invalidate_vault_cache();
        self.publish_snapshot()
    }

    pub fn load_cold_clip(&self, id: ClipItemId) -> Result<ColdClipDetail, ClipboardXError> {
        self.service.get_item(id)
    }

    pub fn load_paste_payload(
        &self,
        id: ClipItemId,
        plain_text_only: bool,
    ) -> Result<ClipboardPayload, ClipboardXError> {
        self.service.load_payload_for_paste(id, plain_text_only)
    }

    pub fn load_write_batch(
        &self,
        id: ClipItemId,
        force_plain: bool,
        target_os: Option<OsKind>,
    ) -> Result<ClipboardWriteBatch, ClipboardXError> {
        self.service.load_write_batch(id, force_plain, target_os)
    }

    /// Audits that every resident entry inside [`HotIndex`] matches the authoritative SQLite
    /// `clip_items` record across active existence (`lifecycle_state == Active`), `is_pinned`,
    /// `pin_order`, `group_id`, `alias`, and `derived_text`, and that SoA invariants and total
    /// active item counts agree 100%.
    pub fn verify_hot_index_matches_sqlite(&self) -> Result<(), ClipboardXError> {
        self.hot_index
            .validate_invariants()
            .map_err(ClipboardXError::Validation)?;

        let db_total = self.service.total_count()?;
        if self.hot_index.total_db_count() != db_total {
            return Err(ClipboardXError::Validation(format!(
                "HotIndex total_db_count ({}) diverges from SQLite active count ({db_total})",
                self.hot_index.total_db_count()
            )));
        }

        for hot_sum in self.hot_index.resident_summaries() {
            let db_item = self.service.get_item(hot_sum.id).map_err(|_| {
                ClipboardXError::Validation(format!(
                    "HotIndex resident {:?} missing or non-active in SQLite",
                    hot_sum.id
                ))
            })?;
            let db_sum = &db_item.summary;
            if hot_sum.is_pinned != db_sum.is_pinned
                || hot_sum.pin_order != db_sum.pin_order
                || hot_sum.group_id != db_sum.group_id
                || hot_sum.alias != db_sum.alias
                || hot_sum.derived_text != db_sum.derived_text
                || hot_sum.tags != db_sum.tags
            {
                return Err(ClipboardXError::Validation(format!(
                    "HotIndex resident {:?} metadata drift vs SQLite: hot=(pinned={}, pin_order={:?}, group={:?}, alias={:?}, derived={:?}, tags={:?}) vs db=(pinned={}, pin_order={:?}, group={:?}, alias={:?}, derived={:?}, tags={:?})",
                    hot_sum.id,
                    hot_sum.is_pinned,
                    hot_sum.pin_order,
                    hot_sum.group_id,
                    hot_sum.alias,
                    hot_sum.derived_text,
                    hot_sum.tags,
                    db_sum.is_pinned,
                    db_sum.pin_order,
                    db_sum.group_id,
                    db_sum.alias,
                    db_sum.derived_text,
                    db_sum.tags,
                )));
            }
        }

        for (idx, pinned_id) in self.service.list_pinned_ids()?.into_iter().enumerate() {
            let expected_order = Some((idx + 1) as i64);
            let Some(hot_sum) = self.hot_index.get_summary(pinned_id) else {
                return Err(ClipboardXError::Validation(format!(
                    "SQLite top-pinned item {pinned_id:?} missing from HotIndex"
                )));
            };
            if hot_sum.pin_order != expected_order {
                return Err(ClipboardXError::Validation(format!(
                    "SQLite top-pinned item {pinned_id:?} has order {:?} in HotIndex, expected {expected_order:?}",
                    hot_sum.pin_order
                )));
            }
        }

        Ok(())
    }

    pub fn capture_undo_snapshot(
        &self,
        id: ClipItemId,
        max_blob_bytes: usize,
    ) -> Result<DeletedClipSnapshot, ClipboardXError> {
        self.service.capture_item_for_undo(id, max_blob_bytes)
    }

    pub fn load_vault_secret(
        &mut self,
        id: VaultEntryId,
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        let res = self.vault.get_secret_detail(id);
        self.sync_snapshot_if_vault_locked(&res);
        res
    }

    /// Passively loads a single decrypted vault entry for UI TOTP countdown rendering without
    /// renewing the session idle timer, immediately syncing a locked snapshot on timeout.
    pub fn load_vault_secret_passive(
        &mut self,
        id: VaultEntryId,
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        let res = self.vault.get_secret_detail_passive(id);
        self.sync_snapshot_if_vault_locked(&res);
        res
    }

    pub fn checkpoint_wal_passive(&self) {
        self.service.checkpoint_wal_passive();
        self.vault.checkpoint_wal_passive();
    }

    pub fn checkpoint_wal_truncate(&self) {
        self.service.checkpoint_wal_truncate();
        self.vault.checkpoint_wal_passive();
    }

    pub fn reclaim_disk_space(&self) -> Result<(), ClipboardXError> {
        Ok(self.service.store().reclaim_disk_space()?)
    }

    pub fn cas_thumb_bytes(&self) -> u64 {
        self.service
            .store()
            .distinct_thumb_refs()
            .unwrap_or_default()
            .iter()
            .map(|h| self.service.store().blobs().blob_file_len(h))
            .fold(0_u64, u64::saturating_add)
    }

    pub fn export_cbx(
        &self,
        path: &std::path::Path,
        passphrase: Option<&[u8]>,
    ) -> Result<crate::archive::CbxExportStats, ClipboardXError> {
        let vault_opt = self.vault.is_unlocked().then_some(&self.vault);
        crate::archive::CbxArchive::export_to_path_with_config(
            path,
            self.service.store(),
            vault_opt,
            Some(&self.config),
            passphrase,
        )
    }

    pub fn import_cbx(
        &mut self,
        path: &std::path::Path,
        passphrase: Option<&[u8]>,
    ) -> Result<(crate::archive::CbxImportStats, Option<AppConfig>), ClipboardXError> {
        let vault_opt = self.vault.is_unlocked().then_some(&self.vault);
        let outcome = crate::archive::CbxArchive::import_from_path_with_config(
            path,
            self.service.store(),
            vault_opt,
            passphrase,
        )?;
        self.reload_from_storage()?;
        Ok(outcome)
    }

    pub fn import_ditto(
        &mut self,
        ditto_db_path: &std::path::Path,
    ) -> Result<crate::ditto::DittoImportStats, ClipboardXError> {
        let stats = crate::ditto::import_ditto_database(self.service.store(), ditto_db_path)?;
        self.reload_from_storage()?;
        Ok(stats)
    }

    fn reload_hot_index(&mut self) -> Result<(), ClipboardXError> {
        self.hot_index = hydrate_hot_index_from_service(&self.service, self.hot_soft_cap)?;
        self.borrow_tracker.reset();
        seed_borrow_tracker_from_hot_index(&mut self.borrow_tracker, &self.hot_index);
        Ok(())
    }

    fn refresh_tags_and_eviction_cache(&mut self) -> Result<(), ClipboardXError> {
        self.tags_cache = Arc::from(self.service.list_all_tags()?);
        self.pending_eviction_cache = self.service.pending_eviction_stats()?;
        Ok(())
    }

    fn refresh_pin_orders_in_hot_index(&mut self) -> Result<(), ClipboardXError> {
        let pinned_ids = self.service.list_pinned_ids()?;
        let missing = self.hot_index.sync_pin_orders(&pinned_ids);
        for pid in missing {
            self.upsert_hot_item_from_storage(pid)?;
        }
        Ok(())
    }

    fn upsert_hot_item_from_storage(&mut self, id: ClipItemId) -> Result<(), ClipboardXError> {
        let candidate = self.service.load_hot_candidate_by_id(id)?;
        self.hot_index.upsert(candidate);
        Ok(())
    }

    fn notify_daemon_mutation(&mut self) {
        self.revision = self.revision.saturating_add(1);
        if let Some(cb) = &self.wakeup {
            cb(self.revision);
        }
    }

    /// Defers snapshot materialization while the panel is hidden so passive background captures,
    /// OCR completions, and maintenance purges avoid redundant hot-index sorting and `vault.db`
    /// scans, while notifying subscribers so the UI refreshes on next reveal.
    fn publish_background_snapshot(&mut self) -> Result<(), ClipboardXError> {
        if !self.ui_visible {
            self.snapshot_dirty = true;
            self.notify_daemon_mutation();
            return Ok(());
        }
        self.publish_snapshot()
    }

    /// Materializes and publishes an up-to-date [`RenderSnapshot`] immediately.
    ///
    /// Interactive view-filter queries, vault mutations/locks, and user-driven history edits always
    /// call this path directly so stale visibility flags can never freeze tab switches or hide
    /// newly created vault accounts.
    fn publish_snapshot(&mut self) -> Result<(), ClipboardXError> {
        self.snapshot_dirty = false;

        let clips = self.query_summaries_hybrid(
            self.view_filter.active_tab,
            self.view_filter.active_group_id,
            &self.view_filter.search_query,
            self.view_filter.active_app.as_deref(),
            self.view_filter.limit,
        )?;

        let vault_exists = self.vault.exists();
        let vault_has_passphrase = self.vault.has_passphrase_envelope();
        let mut vault_unlocked = self.vault.is_unlocked();

        let vault_rows: Arc<[VaultRowMeta]> = if vault_unlocked {
            let parsed = parse_query(&self.view_filter.search_query);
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
                        vault_unlocked = false;
                        self.vault_rows_cache = Arc::from([]);
                        self.vault_cache_query = None;
                    }
                    Err(err) => return Err(err),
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

        self.revision = self.revision.saturating_add(1);
        let next_revision = self.revision;
        let snap = RenderSnapshot {
            revision: next_revision,
            active_tab: self.view_filter.active_tab,
            active_group_id: self.view_filter.active_group_id,
            search_query: Arc::from(self.view_filter.search_query.as_str()),
            active_app: self.view_filter.active_app.as_deref().map(Arc::from),
            clips: Arc::from(clips),
            groups: Arc::clone(&self.groups_cache),
            all_tags: Arc::clone(&self.tags_cache),
            pending_eviction: self.pending_eviction_cache,
            vault_rows,
            vault_exists,
            vault_has_passphrase,
            vault_unlocked,
            total_clip_count: self.hot_index.total_db_count(),
            hot_resident_count: self.hot_index.len(),
        };
        self.snapshot_cell.store(Arc::new(snap));

        if let Some(cb) = &self.wakeup {
            cb(next_revision);
        }
        Ok(())
    }
}

fn hydrate_hot_index_from_service(
    service: &ClipboardService,
    soft_cap: usize,
) -> Result<HotIndex, ClipboardXError> {
    let total_count = service.total_count()?;
    let candidates = service.load_hot_candidates_budgeted(soft_cap, DEFAULT_HOT_INDEX_MAX_BYTES)?;
    if candidates.len() as u64 >= total_count {
        return Ok(HotIndex::from_candidates_with_byte_budget(
            candidates,
            total_count,
            soft_cap,
            DEFAULT_HOT_INDEX_MAX_BYTES,
        ));
    }
    let protected = service.store().load_protected_hot_candidates()?;
    Ok(HotIndex::from_prefix_with_byte_budget(
        candidates,
        protected,
        total_count,
        soft_cap,
        DEFAULT_HOT_INDEX_MAX_BYTES,
    ))
}

fn seed_borrow_tracker_from_hot_index(tracker: &mut TransientBorrowTracker, hot: &HotIndex) {
    if let Some(latest) = hot
        .resident_summaries()
        .max_by_key(|s| (s.updated_at_ms, s.id.0))
    {
        let plain_hash =
            (latest.kind == cbx_model::ClipKind::Text).then(|| latest.content_hash.clone());
        tracker.seed_initial_active(latest.id, plain_hash, latest.updated_at_ms);
    }
}

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Returns `true` when updating configuration tightened or newly enabled `retention.max_items`
/// or `retention.max_days`, requiring an immediate retention prune pass.
pub fn should_prune_retention_on_config_change(prev: &AppConfig, next: &AppConfig) -> bool {
    let items_tightened = next.retention.max_items > 0
        && (prev.retention.max_items == 0 || next.retention.max_items < prev.retention.max_items);
    let days_tightened = next.retention.max_days > 0
        && (prev.retention.max_days == 0 || next.retention.max_days < prev.retention.max_days);
    items_tightened || days_tightened
}

/// Returns `true` when updating configuration tightened or newly enabled `auto_expire_otp_seconds`,
/// requiring an immediate OTP purge pass.
pub fn should_purge_otp_on_config_change(prev: &AppConfig, next: &AppConfig) -> bool {
    next.auto_expire_otp_seconds > 0
        && (prev.auto_expire_otp_seconds == 0
            || next.auto_expire_otp_seconds < prev.auto_expire_otp_seconds)
}
