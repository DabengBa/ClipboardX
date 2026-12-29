//! Non-blocking summon and first-paint projection loader for [`HistoryPanel`].
//!
//! Reads the lock-free, revocation-checked [`FirstScreenProjection`] and [`HistoryProjection`]
//! without ever calling `sync_barrier()` or blocking on the single-writer engine thread, so
//! summoning, typing, and dismissing stay responsive even while the writer is busy for seconds.

use std::rc::Rc;

use cbx_domain::{FilterTab, ProjectionRevision};
use gpui_kit::{Context, px};

use crate::preview_cache::{filter_vault_rows_for_accounts_tab, resolve_anchored_active_index};
use crate::{HistoryPanel, PanelRequest, RowEntry};

impl HistoryPanel {
    /// Populates the panel immediately from wait-free, revocation-checked projections without
    /// blocking on the single-writer engine thread.
    ///
    /// - When a confirmed matching snapshot or confirmed first-screen projection exists, renders
    ///   real rows immediately (`first_screen_confirmed = true`).
    /// - When no trusted confirmed projection exists (for example right after privacy tightening
    ///   or dataset reload while the writer is busy), renders a safe input-ready empty state
    ///   (`first_screen_confirmed = false`) and enqueues an asynchronous filter refresh.
    pub fn apply_nonblocking_summon_projection(
        &mut self,
        cx: &mut Context<'_, Self>,
        reset_scroll: bool,
    ) {
        self.apply_nonblocking_projection(cx, reset_scroll, true);
    }

    /// Clearing a query shows rows only when the complete replacement page is confirmed.
    pub(super) fn apply_search_clear_projection(&mut self, cx: &mut Context<'_, Self>) {
        self.apply_nonblocking_projection(cx, true, false);
    }

    fn apply_nonblocking_projection(
        &mut self,
        cx: &mut Context<'_, Self>,
        reset_scroll: bool,
        allow_provisional_first_screen: bool,
    ) {
        let prev_scroll = self.list_state.logical_scroll_top();
        self.pending_activation = None;
        let cfg = self.ports.config().snapshot_config();
        let full_filter = self.current_view_filter();
        let tab = full_filter.active_tab;
        let query = full_filter.search_query.clone();
        let group = full_filter.active_group_id;

        self.pointer_hovered_index = None;
        self.pressed_clip_intent = None;
        self.row_icon_drag = None;
        self.cancel_all_async_cold_loads();

        let history = self.ports.query();
        let live_epochs = history.live_epochs();
        self.undo_stack
            .prune_and_invalidate_at(std::time::Instant::now(), live_epochs);
        if !self
            .undo_stack
            .has_valid_at(std::time::Instant::now(), live_epochs)
            && self.toast_banner.as_ref().is_some_and(|b| b.undoable)
        {
            self.toast_banner = None;
        }
        let raw_snap = history.render_snapshot();
        let snap = history.sanitize_stale_snapshot(&raw_snap);
        let first = history.first_screen_projection();
        let is_default_first_screen =
            tab == FilterTab::All && group.is_none() && query.trim().is_empty();

        // Evict any cached preview entries that are no longer authorized under live epochs or
        // single-item suppression before rendering or warming previews.
        self.item_cache
            .retain(|id| history.authorize_clip_access(id, live_epochs.0, live_epochs.2));

        let snap_epochs_ok = snap.matches_dataset_and_privacy(live_epochs.0, live_epochs.2);
        let snap_vault_ok = snap.matches_vault_epoch(live_epochs.1);
        let first_epochs_ok =
            first.dataset_epoch == live_epochs.0 && first.privacy_epoch == live_epochs.2;

        // Require exact full-context match (`tab`, `group`, `search_query`, `active_app`, `limit`)
        // before treating a retained HistoryProjection as confirmed for this summon.
        let snap_matches_full = snap.confirmed
            && snap_epochs_ok
            && (tab != FilterTab::Accounts || snap_vault_ok)
            && snap.matches_full_filter(&full_filter);
        let snap_is_at_least_as_fresh = snap.dataset_epoch == first.dataset_epoch
            && snap.privacy_epoch == first.privacy_epoch
            && snap.projection_revision >= first.projection_revision;

        let mut combined = Vec::new();
        let mut need_async_filter = false;

        if snap_matches_full
            && (!is_default_first_screen
                || !first.confirmed
                || !first_epochs_ok
                || snap_is_at_least_as_fresh)
        {
            self.groups = snap.groups.to_vec();
            let vault_unlocked = snap.vault_unlocked && snap_vault_ok;
            self.vault_initialized = snap.vault_exists;
            self.vault_has_passphrase = snap.vault_has_passphrase;
            if !vault_unlocked {
                self.selected_vault = None;
                self.revealed_vault_secret = None;
                self.vault_ui.reveal_password = false;
                self.vault_ui.confirm_delete_id = None;
            }
            self.list_invalid_regex = snap.invalid_regex.as_deref().map(str::to_owned);
            self.list_query_error = snap.query_error.as_deref().map(str::to_owned);
            self.first_screen_confirmed = self.list_query_error.is_none();

            if self.list_query_error.is_some() {
                self.total_count = 0;
            } else if tab == FilterTab::Accounts {
                if vault_unlocked {
                    let filtered = filter_vault_rows_for_accounts_tab(
                        &self.ports.vault_data().vault_rows_for(&snap),
                        self.vault_ui.active_category_tab,
                        &query,
                        200,
                    );
                    for entry in filtered {
                        if history.authorize_vault_access(entry.id, live_epochs.0, live_epochs.1) {
                            combined.push(RowEntry::Vault(entry));
                        }
                    }
                    self.total_count = combined.len() as u64;
                } else {
                    self.total_count = 0;
                }
            } else {
                for clip in snap.clips.iter().take(self.fetch_limit) {
                    if history.authorize_clip_access(clip.id, live_epochs.0, live_epochs.2) {
                        combined.push(RowEntry::Clip(Box::new(clip.clone())));
                    }
                }
                self.total_count = snap.total_clip_count;
            }

            if !need_async_filter && self.list_query_error.is_none() {
                // Exact full-context match: immediately confirmed with zero duplicate query storm
                // and cancel any superseded background query task from an earlier summon.
                self.query_task = None;
                self.query_coordinator
                    .note_direct_snapshot(&snap, full_filter.clone());
            } else {
                self.query_coordinator.note_provisional_projection(
                    snap.dataset_epoch,
                    snap.vault_epoch,
                    snap.privacy_epoch,
                    snap.projection_revision,
                );
            }
        } else if allow_provisional_first_screen
            && is_default_first_screen
            && first.confirmed
            && first_epochs_ok
        {
            // Instant bounded context-independent first-screen safe projection (`<= 40` rows,
            // `<= 128 KiB`): rendered immediately as provisional until the full-context cold query
            // confirms pagination limit and source-app context.
            self.query_coordinator.note_provisional_projection(
                first.dataset_epoch,
                first.vault_epoch,
                first.privacy_epoch,
                first.projection_revision,
            );
            self.groups = first.groups.to_vec();
            self.vault_initialized = first.vault_exists;
            self.vault_has_passphrase = first.vault_has_passphrase;
            if !first.vault_unlocked || first.vault_epoch != live_epochs.1 {
                self.selected_vault = None;
                self.revealed_vault_secret = None;
                self.vault_ui.reveal_password = false;
                self.vault_ui.confirm_delete_id = None;
            }
            self.list_invalid_regex = None;
            self.list_query_error = None;
            self.first_screen_confirmed = true;
            for clip in first.clips.iter().take(self.fetch_limit) {
                if history.authorize_clip_access(clip.id, live_epochs.0, live_epochs.2) {
                    combined.push(RowEntry::Clip(Box::new(clip.clone())));
                }
            }
            self.total_count = first.total_clip_count;
            need_async_filter = true;
        } else {
            // No trusted confirmed projection matches the full context (e.g. active_app changed,
            // pagination limit changed, or epochs advanced): render a safe input-ready unconfirmed
            // state and enqueue an asynchronous full-context engine query without blocking UI.
            let (ds, _vault, priv_ep) = live_epochs;
            let minimum_revision = if is_default_first_screen && first.confirmed && first_epochs_ok
            {
                first.projection_revision
            } else {
                ProjectionRevision(0)
            };
            self.query_coordinator.note_provisional_projection(
                ds,
                cbx_domain::VaultEpoch(0),
                priv_ep,
                minimum_revision,
            );
            self.groups = Vec::new();
            self.vault_initialized = snap.vault_exists || first.vault_exists;
            self.vault_has_passphrase = snap.vault_has_passphrase || first.vault_has_passphrase;
            self.selected_vault = None;
            self.revealed_vault_secret = None;
            self.vault_ui.reveal_password = false;
            self.vault_ui.confirm_delete_id = None;
            self.list_invalid_regex = None;
            self.list_query_error = None;
            self.total_count = 0;
            self.first_screen_confirmed = false;
            need_async_filter = true;
        }

        if need_async_filter && allow_provisional_first_screen {
            self.schedule_single_flight_query(cx, reset_scroll, None, false);
        }

        self.rows = Rc::from(combined);
        self.multi_selection.retain_in_rows(&self.rows);
        let row_stride = self.current_list_row_stride(&cfg);
        self.list_state
            .reset_with_uniform_height(self.rows.len(), px(row_stride));
        if !reset_scroll
            && !self.rows.is_empty()
            && (prev_scroll.item_ix > 0 || f32::from(prev_scroll.offset_in_item) > 0.5)
        {
            let mut clamped_scroll = prev_scroll;
            clamped_scroll.item_ix = clamped_scroll.item_ix.min(self.rows.len() - 1);
            self.list_state.scroll_to(clamped_scroll);
        }

        if self.rows.is_empty() {
            self.active_index = None;
            self.pointer_hovered_index = None;
            self.replace_selected_item(None);
            self.prepared_preview = None;
            self.selected_vault = None;
            self.revealed_vault_secret = None;
            self.vault_ui.reveal_password = false;
            if self.cached_image_full_res {
                for img in self.images.drain_full_image_cache() {
                    self.images.enqueue_evicted_gpu_image(img);
                }
            }
            self.replace_cached_image(None, false);
            self.image_viewport.reset();
            if self.is_slim {
                (self.on_request)(PanelRequest::HoverPreview(None));
            }
        } else {
            self.active_index = resolve_anchored_active_index(&self.rows, self.active_index, None);
            self.warm_visible_thumbnails(0, cx);
            self.populate_summon_preview_nonblocking(cx);
        }
        if need_async_filter && !allow_provisional_first_screen {
            self.enqueue_single_flight_query(
                cx,
                full_filter,
                live_epochs,
                reset_scroll,
                None,
                false,
            );
        }
        cx.notify();
    }

    /// Populates the right-pane preview for the active row without blocking on SQLite: reuses
    /// warm in-memory caches immediately or renders a lightweight summary preview while hydrating
    /// full cold text and image handles asynchronously off the UI thread.
    fn populate_summon_preview_nonblocking(&mut self, cx: &mut Context<'_, Self>) {
        if self.is_slim {
            return;
        }
        self.load_preview_entry(cx);
    }
}
