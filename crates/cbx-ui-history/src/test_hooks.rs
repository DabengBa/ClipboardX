//! Headless GPUI test inspection and driving helpers for [`HistoryPanel`].

use cbx_domain::{ClipItemId, ClipSummary, FilterTab};
use gpui_kit::{App, Context, Window};

use super::{HistoryPanel, RowEntry};

impl HistoryPanel {
    pub fn test_visible_row_count(&self) -> usize {
        self.rows.len()
    }

    pub fn test_first_screen_confirmed(&self) -> bool {
        self.first_screen_confirmed
    }

    pub fn test_active_tab(&self) -> FilterTab {
        self.active_tab
    }

    pub fn test_switch_filter_tab(&mut self, tab: FilterTab, cx: &mut Context<'_, Self>) {
        self.switch_filter_tab(tab, cx);
        self.run_single_flight_query_for_test(cx, true, None, false);
    }

    pub fn test_set_search_query(&mut self, query: &str, cx: &mut Context<'_, Self>) {
        self.search_query = query.to_owned();
        self.pending_search_query = None;
        self.search_debounce_task = None;
        self.run_single_flight_query_for_test(cx, true, None, false);
    }

    pub fn test_first_clip_id(&self) -> Option<ClipItemId> {
        self.rows.iter().find_map(|row| match row {
            RowEntry::Clip(summary) => Some(summary.id),
            RowEntry::Vault(_) => None,
        })
    }

    pub fn test_delete_clip_with_undo(&mut self, id: ClipItemId, cx: &mut Context<'_, Self>) {
        self.delete_clip_with_undo(id, cx);
    }

    pub fn test_undo_last_delete(&mut self, cx: &mut Context<'_, Self>) {
        self.undo_last_delete(cx);
    }

    pub fn test_has_undo_banner(&self) -> bool {
        self.toast_banner.as_ref().is_some_and(|b| b.undoable)
    }

    pub fn test_selected_vault_is_some(&self) -> bool {
        self.selected_vault.is_some()
    }

    pub fn test_begin_content_edit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.begin_content_edit(window, cx);
    }

    pub fn test_content_editor_value(&self, cx: &App) -> String {
        self.content_input.read(cx).value().to_string()
    }

    pub fn test_set_content_editor_value(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.content_input
            .update(cx, |s, cx| s.set_value(text.to_owned(), window, cx));
    }

    pub fn test_save_content_edit_in_place(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.save_content_edit(false, false, window, cx);
    }

    pub fn test_restore_original_content(
        &mut self,
        id: ClipItemId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.restore_original_content(id, window, cx);
    }

    pub fn test_select_all_visible_clips(&mut self, cx: &mut Context<'_, Self>) -> usize {
        self.multi_selection.clear();
        if self.is_slim || self.active_tab == FilterTab::Accounts {
            self.batch_manage_mode = false;
            cx.notify();
            return 0;
        }
        self.batch_manage_mode = true;
        for (idx, row) in self.rows.iter().enumerate() {
            if let RowEntry::Clip(summary) = row {
                self.multi_selection.toggle(summary.id, idx);
            }
        }
        cx.notify();
        self.multi_selection.len()
    }

    pub fn test_is_batch_manage_mode(&self) -> bool {
        self.is_dual_batch_mode()
    }

    pub fn test_visible_clip_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| matches!(r, RowEntry::Clip(_)))
            .count()
    }

    pub fn test_is_search_focused(&self, window: &Window, cx: &App) -> bool {
        self.is_search_focused(window, cx)
    }

    pub fn test_active_index(&self) -> Option<usize> {
        self.active_index
    }

    pub fn test_external_context_anchor_row(&self) -> Option<usize> {
        self.external_context_anchor_row
    }

    pub fn test_first_clip_summary(&self) -> Option<ClipSummary> {
        self.rows.iter().find_map(|r| match r {
            RowEntry::Clip(s) => Some((**s).clone()),
            RowEntry::Vault(_) => None,
        })
    }

    pub fn test_toast_message(&self) -> Option<String> {
        self.toast_banner.as_ref().map(|b| b.message.clone())
    }

    pub fn test_fetch_limit(&self) -> usize {
        self.fetch_limit
    }

    pub fn test_set_fetch_limit(&mut self, limit: usize, cx: &mut Context<'_, Self>) {
        self.fetch_limit = limit;
        self.run_single_flight_query_for_test(cx, false, None, false);
    }

    pub fn test_exit_batch_manage_mode(&mut self, cx: &mut Context<'_, Self>) {
        self.exit_batch_manage_mode(cx);
    }
}

#[cfg(test)]
mod regression_tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use cbx_domain::{ClipItemId, FilterTab};
    use cbx_shell_fsm::FocusTarget;
    use gpui_kit::{AppContext, Entity, VisualTestContext, px, size};

    use super::*;
    use crate::{ActiveOverlay, preview_text_fingerprint};
    use cbx_host::runtime::AppRuntime;
    use cbx_host::test_support::{IsolatedTestDir, ingest_text};
    use cbx_ui_core::test_support::acquire_headless_ui_test_lock;

    #[test]
    fn preview_text_fingerprint_is_content_addressed_not_pointer_addressed() {
        let a = String::from("identical preview text payload");
        let b = a.clone();
        assert_ne!(a.as_ptr(), b.as_ptr());
        assert_eq!(preview_text_fingerprint(&a), preview_text_fingerprint(&b));
        assert_ne!(
            preview_text_fingerprint(&a),
            preview_text_fingerprint("different preview text payload")
        );
        assert_eq!(ActiveOverlay::None.focus_target(), None);
        assert_eq!(
            ActiveOverlay::LanDrop.focus_target(),
            Some(FocusTarget::ModalEditor)
        );
        assert_eq!(
            ActiveOverlay::ToolboxPopover.focus_target(),
            Some(FocusTarget::ContextPopover)
        );
    }

    #[gpui_kit::test]
    fn counterexample_select_index_and_select_tab_clear_stale_inline_editors(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("history_inline_editors");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_paths(paths) else {
            return;
        };
        ingest_text(&runtime, "first-clip", "Notes", 1_700_000_001_000);
        ingest_text(&runtime, "second-clip", "Editor", 1_700_000_002_000);

        let slot: Rc<RefCell<Option<Entity<HistoryPanel>>>> = Rc::new(RefCell::new(None));
        let capture = Rc::clone(&slot);
        let rt = runtime.clone();
        let handle = cx.open_window(size(px(760.0), px(520.0)), move |window, cx| {
            let panel = cx.new(|cx| {
                let host = cbx_client::Host::new(rt.clone());
                HistoryPanel::new(
                    crate::ports::test_ports_from_host(&host),
                    Rc::new(cbx_ui_core::image_registry::ImageRegistry::new(
                        host.query_capability().history(),
                        host.desktop(),
                    )),
                    Rc::new(|_| {}),
                    window,
                    cx,
                )
            });
            *capture.borrow_mut() = Some(panel.clone());
            cbx_ui_primitives::BorderlessWindowRoot::new(panel, window, cx)
        });
        let mut vcx = VisualTestContext::from_window(handle.into(), cx);
        let Some(panel) = slot.borrow().clone() else {
            return;
        };

        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.refresh_items(cx);
                p.group_editing_id = Some(ClipItemId(1));
                p.sync_focus_stack();
                assert_eq!(p.focus_stack.current(), FocusTarget::ModalEditor);
                p.select_index(1, cx);
                assert_eq!(
                    p.group_editing_id, None,
                    "selecting another row must close stale group_editing_id"
                );
                p.content_editing_id = Some(ClipItemId(2));
                p.switch_filter_tab(FilterTab::Text, cx);
                assert_eq!(
                    p.content_editing_id, None,
                    "switching tabs must close stale content_editing_id"
                );
                p.sync_focus_stack();
                assert_eq!(p.focus_stack.current(), FocusTarget::ClipList);
            });
        });
    }

    #[gpui_kit::test]
    fn counterexample_ui_revocation_blocks_async_direct_first_screen_cache_and_activation(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::PanelRequest;
        use std::sync::Arc;

        let _serial_guard = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("rev01_ui_boundary");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let runtime = AppRuntime::new_for_headless_ui_test_with_paths(paths)
            .expect("isolated vault UI runtime");
        let Ok(public_id) = runtime.history().create_text_item(
            "Canary public clip row".to_owned(),
            String::new(),
            None,
        ) else {
            panic!("failed to create public clip");
        };
        let Ok(doomed_id) = runtime.history().create_text_item(
            "Canary doomed secret clip".to_owned(),
            String::new(),
            None,
        ) else {
            panic!("failed to create doomed clip");
        };
        assert!(
            runtime
                .history()
                .init_vault_with_passphrase(b"rev01-ui-passphrase", false)
                .is_ok()
        );
        let vault_id = runtime
            .history()
            .create_vault_entry(cbx_domain::VaultEntryDraft {
                title: "Canary Vault Entry".to_owned(),
                username: "canary@example.com".to_owned(),
                password: "vault-secret-value".to_owned(),
                login_url: "https://canary.example".to_owned(),
                note: String::new(),
                totp_secret: String::new(),
                category: cbx_domain::VaultCategory::Server,
                auto_submit: false,
            })
            .ok();
        assert!(vault_id.is_some());
        assert!(runtime.history().sync_barrier().is_ok());

        let after_paste_count = Rc::new(std::cell::Cell::new(0usize));
        let after_paste_cb = Rc::clone(&after_paste_count);
        let slot: Rc<RefCell<Option<Entity<HistoryPanel>>>> = Rc::new(RefCell::new(None));
        let capture = Rc::clone(&slot);
        let rt = runtime.clone();
        let handle = cx.open_window(size(px(820.0), px(540.0)), move |window, cx| {
            let panel = cx.new(|cx| {
                let host = cbx_client::Host::new(rt.clone());
                HistoryPanel::new(
                    crate::ports::test_ports_from_host(&host),
                    Rc::new(cbx_ui_core::image_registry::ImageRegistry::new(
                        host.query_capability().history(),
                        host.desktop(),
                    )),
                    Rc::new(move |req| {
                        if matches!(req, PanelRequest::AfterPaste) {
                            after_paste_cb.set(after_paste_cb.get() + 1);
                        }
                    }),
                    window,
                    cx,
                )
            });
            *capture.borrow_mut() = Some(panel.clone());
            cbx_ui_primitives::BorderlessWindowRoot::new(panel, window, cx)
        });
        let mut vcx = VisualTestContext::from_window(handle.into(), cx);
        let Some(panel) = slot.borrow().clone() else {
            return;
        };

        // 1. Accounts tab: capture unlocked snapshot, lock vault, then replay via async finish,
        //    direct snapshot apply, and summon projection. Zero vault rows/preview/activation may pass.
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.test_switch_filter_tab(FilterTab::Accounts, cx);
                assert_eq!(
                    p.rows
                        .iter()
                        .filter(|r| matches!(r, RowEntry::Vault(_)))
                        .count(),
                    1,
                    "positive control: unlocked Accounts tab shows the vault entry"
                );
                let frozen_unlocked = p.ports.query().render_snapshot();
                let frozen_rows = Rc::clone(&p.rows);
                assert!(frozen_unlocked.vault_unlocked);

                // Select the vault entry before locking.
                p.select_index(0, cx);
                assert!(p.selected_vault.is_some());

                // Lock vault: VaultEpoch advances.
                assert!(p.ports.vault().lock_vault_session().is_ok());

                // Attempt keyboard activation of still-held row after lock -> must be rejected.
                let before_act = after_paste_count.get();
                p.activate_selected(false, cx);
                assert_eq!(
                    after_paste_count.get(),
                    before_act,
                    "keyboard activation of revoked vault row must be blocked"
                );

                // Replay frozen unlocked snapshot directly through apply_snapshot_rows.
                p.apply_snapshot_rows(&frozen_unlocked, true, None, false, cx);
                assert!(
                    p.rows.is_empty(),
                    "Accounts tab must reject stale unlocked vault rows on direct apply"
                );
                assert!(p.selected_vault.is_none());
                assert!(p.revealed_vault_secret.is_none());

                // Replay via non-blocking summon projection.
                p.apply_nonblocking_summon_projection(cx, true);
                assert!(p.rows.is_empty());
                assert!(p.selected_vault.is_none());

                // Replay via async finish_query_dispatch.
                let stale_filter = p.current_view_filter();
                let stale_epochs = (
                    frozen_unlocked.dataset_epoch,
                    frozen_unlocked.vault_epoch,
                    frozen_unlocked.privacy_epoch,
                );
                if let Some(disp) = p
                    .query_coordinator
                    .submit(stale_filter, stale_epochs, true, None, false)
                {
                    p.finish_query_dispatch(
                        disp.request.query_gen,
                        cbx_domain::HistoryQueryOutcome::Applied(Arc::clone(&frozen_unlocked)),
                        true,
                        None,
                        false,
                        cx,
                    );
                }
                assert!(
                    !p.rows.iter().any(|r| matches!(r, RowEntry::Vault(_))),
                    "async completion with stale VaultEpoch must not backfill vault rows"
                );
                assert!(p.selected_vault.is_none());

                // Re-unlock vault: old frozen snapshot from epoch 1 must STILL be rejected;
                // only a fresh authorized query restores the vault row.
                assert!(
                    runtime
                        .engine
                        .unlock_vault_with_passphrase(b"rev01-ui-passphrase", false)
                        .is_ok()
                );
                p.rows = frozen_rows;
                let retained_id = vault_id.expect("synthetic vault entry");
                assert!(
                    p.resolve_hover_preview_content(crate::HoverPreviewTarget::Vault(retained_id), cx)
                        .is_none(),
                    "hover hydration must reject the retained row even when its ID is valid again"
                );
                p.apply_snapshot_rows(&frozen_unlocked, true, None, false, cx);
                assert!(
                    !p.rows.iter().any(|r| matches!(r, RowEntry::Vault(_))),
                    "old unlocked snapshot from pre-lock VaultEpoch must not backfill after re-unlock"
                );
                p.run_single_flight_query_for_test(cx, true, None, false);
                assert_eq!(
                    p.rows
                        .iter()
                        .filter(|r| matches!(r, RowEntry::Vault(_)))
                        .count(),
                    1,
                    "freshly authorized query after re-unlock must restore vault entry"
                );
            });
        });

        // 2. All tab search + single-item same-epoch deletion suppression:
        //    item_cache, preview, direct apply, summon projection, and mouse/keyboard activation
        //    must all drop `doomed_id` while keeping `public_id` usable.
        let frozen_all_search = vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.test_switch_filter_tab(FilterTab::All, cx);
                p.test_set_search_query("Canary", cx);
                let snap = p.ports.query().render_snapshot();
                assert!(
                    p.rows
                        .iter()
                        .any(|r| matches!(r, RowEntry::Clip(c) if c.id == doomed_id))
                );
                assert!(
                    p.rows
                        .iter()
                        .any(|r| matches!(r, RowEntry::Clip(c) if c.id == public_id))
                );

                // Warm preview cache for `doomed_id` asynchronously.
                if let Some(idx) = p
                    .rows
                    .iter()
                    .position(|r| matches!(r, RowEntry::Clip(c) if c.id == doomed_id))
                {
                    p.select_index(idx, cx);
                }
                snap
            })
        });
        vcx.run_until_parked();
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                assert!(p.item_cache.get(&doomed_id).is_some());

                // Delete `doomed_id` (same dataset/privacy epoch, suppressed by ID).
                let del = p
                    .ports
                    .commands()
                    .execute_delete_item(cbx_domain::DeleteItemCommand::new(doomed_id));
                assert!(del.is_committed());

                // Mouse click activation by ID for revoked `doomed_id` must be rejected.
                let before_click = after_paste_count.get();
                assert!(
                    p.capture_clip_intent_for_id(doomed_id).is_none(),
                    "suppressed clip ID must not produce an activation intent"
                );
                assert_eq!(
                    after_paste_count.get(),
                    before_click,
                    "click activation of suppressed clip ID must be blocked"
                );

                // Replay frozen All-tab snapshot: `doomed_id` must be stripped and evicted from
                // `item_cache`, while `public_id` stays visible.
                p.apply_snapshot_rows(&frozen_all_search, true, None, false, cx);
                assert!(
                    !p.rows
                        .iter()
                        .any(|r| matches!(r, RowEntry::Clip(c) if c.id == doomed_id))
                );
                assert!(
                    p.rows
                        .iter()
                        .any(|r| matches!(r, RowEntry::Clip(c) if c.id == public_id))
                );
                assert!(
                    p.item_cache.get(&doomed_id).is_none(),
                    "suppressed clip ID must be evicted from preview item_cache"
                );

                // Non-blocking summon projection must also exclude `doomed_id`.
                p.apply_nonblocking_summon_projection(cx, true);
                assert!(
                    !p.rows
                        .iter()
                        .any(|r| matches!(r, RowEntry::Clip(c) if c.id == doomed_id))
                );
                assert!(
                    p.rows
                        .iter()
                        .any(|r| matches!(r, RowEntry::Clip(c) if c.id == public_id))
                );
            });
        });
    }
}
