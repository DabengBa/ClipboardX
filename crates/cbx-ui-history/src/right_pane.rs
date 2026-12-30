//! Right-pane dispatcher and password-isolated vault unlock, edit, single-field copy,
//! live TOTP evaluation, and reveal handlers for [`HistoryPanel`].

use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_domain::{
    AppConfig, ClipItemId, ClipboardPayload, FilterTab, TotpSnapshot, VaultEntryId,
    evaluate_totp_at,
};
use cbx_ui_primitives::{ThemePalette, selected_textarea_snippet, was_blind_drag_consumed};
use gpui_kit::{AnyElement, Context, IntoElement, Window, div};
use zeroize::Zeroizing;

use crate::preview::media_file::{clamp_preview_image_pan, step_preview_image_zoom};
use crate::preview::{
    AppAction, BoolAppAction, ClipWindowAction, FloatAppAction, PointAppAction, PreviewCallbacks,
    PreviewPasteAction, PreviewRenderProps, SaveImageAction, SnippetCopyAction, StringAction,
    ToggleTopPinAction, WindowAction, render_preview_card,
};
use cbx_ipc::host::UiEvent;
use cbx_ui_core::image_registry::CachedGpuImage;
use cbx_ui_vault::{VaultAction, VaultActionHandler, VaultPaneProps, render_vault_right_pane};

use super::{HistoryPanel, PanelRequest, RowEntry};

fn current_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Estimates the logical `(width, height)` of the right-pane image preview viewport from the
/// live pane width, total panel height, and `ui_scale`, eliminating fixed `210.0` height guesses.
pub(crate) fn estimate_preview_image_viewport(
    right_pane_width: f32,
    panel_height: f32,
    ui_scale: f32,
) -> (f32, f32) {
    let s = if ui_scale.is_finite() {
        ui_scale.clamp(0.75, 2.0)
    } else {
        1.0
    };
    let w = if right_pane_width.is_finite() {
        (right_pane_width - 44.0 * s).max(120.0)
    } else {
        260.0
    };
    let h = if panel_height.is_finite() {
        (panel_height - 220.0 * s).max(160.0)
    } else {
        240.0
    };
    (w, h)
}

/// Clipboard and URI/file callbacks for the history preview island.
struct PreviewClipboardCallbacks {
    on_paste: PreviewPasteAction,
    on_copy_snippet: SnippetCopyAction,
    on_open_url: StringAction,
    on_reveal_file: StringAction,
}

/// Image viewer zoom, fit-mode, save, and pan callbacks for the history preview island.
struct PreviewImageCallbacks {
    on_save_image: SaveImageAction,
    on_toggle_image_scale: AppAction,
    on_set_image_fit_mode: BoolAppAction,
    on_wheel_image_zoom: FloatAppAction,
    on_image_pan_start: PointAppAction,
    on_image_pan_move: PointAppAction,
    on_image_pan_end: AppAction,
}

/// OCR, favorite, pin, and timeline callbacks for the history preview island.
struct PreviewClipOpCallbacks {
    on_run_ocr: Rc<dyn Fn(ClipItemId)>,
    on_toggle_pin: Rc<dyn Fn(ClipItemId)>,
    on_toggle_top_pin: ToggleTopPinAction,
    on_pin_to_screen: Rc<dyn Fn(ClipItemId)>,
    on_jump_to_timeline: ClipWindowAction,
}

/// Edit, restore, external editor, cleanup, delete, and reveal callbacks for the preview island.
struct PreviewEditCallbacks {
    on_edit_alias: WindowAction,
    on_edit_group: WindowAction,
    on_edit_content: WindowAction,
    on_restore_original: ClipWindowAction,
    on_open_external_editor: Rc<dyn Fn(ClipItemId)>,
    on_toggle_text_clean: AppAction,
    on_delete: SaveImageAction,
    on_toggle_reveal_sensitive: AppAction,
}

impl HistoryPanel {
    /// Clears sensitive vault editor buffers, in-flight auth tasks, and any revealed secret
    /// immediately when the vault is locked externally (for example via Settings -> Account Vault
    /// -> Lock Now).
    pub fn clear_vault_editor_if_locked(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.cancel_in_flight_vault_auth();
        self.selected_vault = None;
        self.revealed_vault_secret = None;
        *self.vault_totp_cache.get_mut() = None;
        self.vault_ui.reveal_password = false;
        self.vault_ui.confirm_delete_id = None;
        self.vault_ui.unlock_error = None;
        self.vault_ui.unlock_key_mismatch = false;
        self.vault_ui.clear_sensitive_editor(window, cx);
        let epochs = self.ports.query().live_epochs();
        self.undo_stack.invalidate_for_epochs(epochs);
        if self
            .toast_banner
            .as_ref()
            .is_some_and(|banner| banner.undoable)
        {
            self.toast_banner = None;
        }
        if self.active_tab == FilterTab::Accounts {
            self.rows = Rc::from([]);
            self.total_count = 0;
            self.active_index = None;
            let cfg = self.ports.config().snapshot_config();
            let stride = self.current_list_row_stride(&cfg);
            self.list_state
                .reset_with_uniform_height(0, gpui_kit::px(stride));
        }
        cx.notify();
    }

    /// Clears data owned by the prior vault generation, including a lock followed by unlock
    /// before the UI observes either transition.
    pub fn sync_vault_view_epoch(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let (dataset, vault, _) = self.ports.query().live_epochs();
        if self.vault_view_epoch == (dataset, vault) {
            return;
        }
        self.vault_view_epoch = (dataset, vault);
        self.clear_vault_editor_if_locked(window, cx);
        if self.active_tab == FilterTab::Accounts
            || cbx_content::parse_query(&self.search_query).type_filter == Some(FilterTab::Accounts)
            || self.pending_search_query.as_deref().is_some_and(|query| {
                cbx_content::parse_query(query).type_filter == Some(FilterTab::Accounts)
            })
        {
            self.search_debounce_task = None;
            zeroize::Zeroize::zeroize(&mut self.pending_search_query);
            zeroize::Zeroize::zeroize(&mut self.search_query);
            self.search_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.refresh_items(cx);
        }
    }

    pub(super) fn lock_vault_now(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Err(err) = self.ports.vault().lock_vault_session() {
            tracing::warn!(error = %err, "lock_vault_now failed");
            self.show_toast(err.to_string(), cx);
        }
        self.sync_vault_view_epoch(window, cx);
        self.refresh_items(cx);
    }

    pub(super) fn copy_vault_username_by_id(
        &mut self,
        id: VaultEntryId,
        cx: &mut Context<'_, Self>,
    ) {
        let (dataset, vault, _) = self.query_coordinator.applied_epochs();
        let result = self.ports.paste().write_vault_secret_to_clipboard(
            id,
            cbx_domain::VaultCopyField::Username,
            (dataset, vault),
        );
        let _ = self.finish_vault_copy(result, cx);
    }

    pub(super) fn copy_vault_password_by_id(
        &mut self,
        id: VaultEntryId,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let (dataset, vault, _) = self.query_coordinator.applied_epochs();
        let result = self.ports.paste().write_vault_secret_to_clipboard(
            id,
            cbx_domain::VaultCopyField::Password,
            (dataset, vault),
        );
        self.finish_vault_copy(result, cx)
    }

    pub(super) fn copy_vault_totp_by_id(
        &mut self,
        id: VaultEntryId,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let (dataset, vault, _) = self.query_coordinator.applied_epochs();
        let result = self.ports.paste().write_vault_secret_to_clipboard(
            id,
            cbx_domain::VaultCopyField::Totp,
            (dataset, vault),
        );
        self.finish_vault_copy(result, cx)
    }

    fn finish_vault_copy(
        &mut self,
        result: Result<bool, cbx_domain::ClipboardXError>,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        match result {
            Ok(true) => {
                self.show_toast(cbx_config::t!("preview.copied").to_string(), cx);
                true
            }
            Ok(false) => false,
            Err(err) => {
                self.show_toast(
                    cbx_config::t!("preview.copy_failed_toast", error = err.to_string())
                        .into_owned(),
                    cx,
                );
                false
            }
        }
    }

    pub(super) fn save_vault_editor(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.vault_ui.save_in_flight {
            return;
        }
        let Some(draft) = self.vault_ui.read_draft(cx) else {
            return;
        };
        if draft.title.trim().is_empty() || draft.username.trim().is_empty() {
            let is_zh = cbx_config::i18n::current_locale()
                .to_ascii_lowercase()
                .starts_with("zh");
            self.vault_ui.editor_error = Some(if is_zh {
                "请输入站点名称与账号".to_owned()
            } else {
                "Title and username are required".to_owned()
            });
            cx.notify();
            return;
        }

        let (dataset_epoch, vault_epoch) = self.vault_view_epoch;
        let session_id = self.vault_ui.editor_session_id;
        let editing_id = self.vault_ui.editing_id;
        let expected_updated_at_ms = self.vault_ui.editing_updated_at_ms;
        self.vault_ui.save_in_flight = true;
        self.vault_ui.editor_error = None;
        cx.notify();

        let history = self.ports.vault_data();
        cx.spawn_in(window, async move |weak, cx| {
            let outcome: cbx_domain::WriteOutcome<()> = cx
                .background_executor()
                .spawn(async move {
                    if let Some(id) = editing_id {
                        let mut cmd = cbx_domain::UpdateVaultEntryCommand::new(id, draft)
                            .with_epochs(dataset_epoch, vault_epoch);
                        if let Some(ts) = expected_updated_at_ms {
                            cmd = cmd.with_expected_updated_at_ms(ts);
                        }
                        history.execute_update_vault_entry(cmd)
                    } else {
                        let cmd = cbx_domain::CreateVaultEntryCommand::new(draft)
                            .with_epochs(dataset_epoch, vault_epoch);
                        history.execute_create_vault_entry(cmd).map_value(|_| ())
                    }
                })
                .await;

            let _ = weak.update_in(cx, |panel, window, cx| {
                let (live_ds, live_vault, _) = panel.ports.query().live_epochs();
                let auth_still_valid = live_ds == dataset_epoch && live_vault == vault_epoch;
                let session_still_active =
                    panel.vault_ui.editor_session_id == session_id && panel.vault_ui.editor_open;

                if !auth_still_valid || !session_still_active {
                    // Late result after cancel, vault lock, dataset switch, or a newer edit session:
                    // never resurrect the closed editor, never clear a newer session, and never
                    // misreport an already-committed mutation as cancelled.
                    if let cbx_domain::WriteOutcome::CommittedProjectionPending {
                        pending,
                        error,
                        ..
                    } = &outcome
                    {
                        tracing::warn!(
                            ?pending,
                            error = %error,
                            "background vault save committed with pending projection after session change; rebuilding"
                        );
                        let rebuild_history = panel.ports.rebuild_projections_fn();
                        cx.spawn(async move |weak, cx| {
                            let _ = cx
                                .background_executor()
                                .spawn(async move { rebuild_history() })
                                .await;
                            let _ = weak.update(cx, |panel, cx| panel.refresh_items(cx));
                        })
                        .detach();
                    } else if outcome.is_committed() && auth_still_valid {
                        panel.refresh_items(cx);
                    }
                    return;
                }

                panel.vault_ui.save_in_flight = false;
                match outcome {
                    cbx_domain::WriteOutcome::Committed { .. } => {
                        panel.vault_ui.clear_sensitive_editor(window, cx);
                        panel.revealed_vault_secret = None;
                        panel.focus_for_trigger(
                            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
                            window,
                            cx,
                        );
                        panel.refresh_items(cx);
                    }
                    cbx_domain::WriteOutcome::CommittedProjectionPending {
                        pending, error, ..
                    } => {
                        tracing::warn!(
                            ?pending,
                            error = %error,
                            "vault editor save committed with pending projection refresh; rebuilding"
                        );
                        panel.vault_ui.clear_sensitive_editor(window, cx);
                        panel.revealed_vault_secret = None;
                        panel.focus_for_trigger(
                            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
                            window,
                            cx,
                        );
                        let rebuild_history = panel.ports.rebuild_projections_fn();
                        cx.spawn(async move |weak, cx| {
                            let _ = cx
                                .background_executor()
                                .spawn(async move { rebuild_history() })
                                .await;
                            let _ = weak.update(cx, |panel, cx| panel.refresh_items(cx));
                        })
                        .detach();
                    }
                    cbx_domain::WriteOutcome::Rejected { reason, .. } => {
                        panel.vault_ui.editor_error = Some(reason.description());
                        cx.notify();
                    }
                    cbx_domain::WriteOutcome::NotCommitted { reason, .. } => {
                        panel.vault_ui.editor_error = Some(reason);
                        cx.notify();
                    }
                    cbx_domain::WriteOutcome::UnknownOutcome { reason, .. } => {
                        panel.vault_ui.editor_error = Some(reason);
                        panel.refresh_items(cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "right pane builder routes across inline content editor, vault surface, and history preview island"
    )]
    pub(super) fn build_right_pane(
        &self,
        vault_unlocked: bool,
        cfg: &AppConfig,
        right_pane_width: f32,
        cached_image: Option<CachedGpuImage>,
        copied_badge: Option<&str>,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        if self.content_editing_id.is_some() {
            return self.render_content_editor_card(palette, cx);
        }

        let is_vault_context = self.active_tab == FilterTab::Accounts
            || self.vault_ui.editor_open
            || self.selected_vault.is_some();

        if is_vault_context {
            return self.build_vault_right_pane(vault_unlocked, cfg, right_pane_width, palette, cx);
        }
        if self.rows.is_empty() && self.is_waiting_for_confirmed_rows() {
            return div().into_any_element();
        }

        let callbacks = self.build_preview_callbacks(right_pane_width, cfg, cx);
        let group_name = self.selected_item.as_ref().and_then(|item| {
            item.summary.group_id.and_then(|gid| {
                self.groups
                    .iter()
                    .find(|g| g.id == gid)
                    .map(|g| g.name.as_str())
            })
        });

        let active_ocr_tag = self.ports.ocr().active_ocr_short_name();
        let ocr_running = self
            .selected_item
            .as_ref()
            .is_some_and(|it| self.ports.ocr().is_ocr_running(it.summary.id));

        let selected_snippet = selected_textarea_snippet(&self.preview_textarea, cx);
        let reveal_sensitive = self
            .selected_item
            .as_ref()
            .is_some_and(|it| self.revealed_sensitive_id == Some(it.summary.id));
        let show_jump_to_timeline = self
            .selected_item
            .as_ref()
            .is_some_and(|it| self.can_jump_clip_to_timeline(it.summary.is_favorite));
        let custom_bottom_dock =
            self.render_right_pane_batch_dock(cfg.ui_scale_factor(), right_pane_width, palette, cx);
        render_preview_card(
            PreviewRenderProps {
                item: self.selected_item.as_ref(),
                prepared: self.prepared_preview.as_ref(),
                has_items: !self.rows.is_empty(),
                image_preview: cached_image,
                image_actual_size: self.image_viewport.actual_size,
                image_zoom_factor: self.image_viewport.zoom_factor,
                image_pan: self.image_viewport.pan,
                image_panning: self.image_viewport.is_panning(),
                group_name,
                copied_badge,
                native_ocr_tag: &active_ocr_tag,
                ocr_engine_available: self.ports.ocr().has_available_ocr_engine(),
                ocr_running,
                search_query: &self.search_query,
                ui_scale: cfg.ui_scale_factor(),
                right_pane_width,
                selectable_textarea: Some(&self.preview_textarea),
                selected_snippet,
                mask_sensitive: cfg.portable.mask_sensitive_preview,
                reveal_sensitive,
                show_jump_to_timeline,
                custom_bottom_dock,
            },
            palette,
            &callbacks,
        )
    }

    /// Assembles all preview-island callbacks from focused per-concern builders.
    fn build_preview_callbacks(
        &self,
        right_pane_width: f32,
        cfg: &AppConfig,
        cx: &mut Context<'_, Self>,
    ) -> PreviewCallbacks {
        let clipboard = self.build_preview_clipboard_callbacks(cx);
        let image = self.build_preview_image_callbacks(right_pane_width, cfg, cx);
        let clip_ops = self.build_preview_clip_op_callbacks(cx);
        let edits = self.build_preview_edit_callbacks(cx);
        PreviewCallbacks {
            on_paste: clipboard.on_paste,
            on_copy_snippet: clipboard.on_copy_snippet,
            on_open_url: clipboard.on_open_url,
            on_reveal_file: clipboard.on_reveal_file,
            on_save_image: image.on_save_image,
            on_toggle_image_scale: image.on_toggle_image_scale,
            on_set_image_fit_mode: image.on_set_image_fit_mode,
            on_wheel_image_zoom: image.on_wheel_image_zoom,
            on_image_pan_start: image.on_image_pan_start,
            on_image_pan_move: image.on_image_pan_move,
            on_image_pan_end: image.on_image_pan_end,
            on_run_ocr: clip_ops.on_run_ocr,
            on_toggle_pin: clip_ops.on_toggle_pin,
            on_toggle_top_pin: clip_ops.on_toggle_top_pin,
            on_pin_to_screen: clip_ops.on_pin_to_screen,
            on_jump_to_timeline: clip_ops.on_jump_to_timeline,
            on_edit_alias: edits.on_edit_alias,
            on_edit_group: edits.on_edit_group,
            on_edit_content: edits.on_edit_content,
            on_restore_original: edits.on_restore_original,
            on_open_external_editor: edits.on_open_external_editor,
            on_toggle_text_clean: edits.on_toggle_text_clean,
            on_delete: edits.on_delete,
            on_toggle_reveal_sensitive: edits.on_toggle_reveal_sensitive,
        }
    }

    pub(super) fn preview_paste_action(&self, cx: &mut Context<'_, Self>) -> PreviewPasteAction {
        let weak = cx.weak_entity();
        let intent = self.selected_item.as_ref().map(|item| {
            let version = self
                .preview_version
                .get_or_init(|| cbx_domain::ClipVersionFingerprint::from_summary(&item.summary));
            self.bind_clip_intent(version.clone(), self.query_coordinator.applied_epochs())
        });
        Rc::new(move |id, plain, cx| {
            let Some(intent) = intent.as_ref() else {
                return;
            };
            if was_blind_drag_consumed() || id != intent.version.id {
                return;
            }
            let _ = weak.update(cx, |panel, cx| {
                if !panel.selected_item.as_ref().is_some_and(|item| intent.version.matches_summary(&item.summary))
                    || !matches!(panel.active_index.and_then(|i| panel.rows.get(i)), Some(crate::RowEntry::Clip(row)) if row.id == id)
                {
                    return;
                }
                panel.activate_captured_clip_intent(intent.clone(), false, plain.then_some(true), false, cx);
            });
        })
    }

    fn build_preview_clipboard_callbacks(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> PreviewClipboardCallbacks {
        let runtime_snippet = self.ports.clone();
        let runtime_url = self.ports.clone();
        let runtime_reveal = self.ports.clone();
        let weak_snippet = cx.weak_entity();
        PreviewClipboardCallbacks {
            on_paste: self.preview_paste_action(cx),
            on_copy_snippet: Rc::new(move |key, text, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let payload = ClipboardPayload::Text { plain: text };
                match runtime_snippet
                    .paste()
                    .write_clipboard_with_copy_cue(&payload)
                {
                    Ok(()) => {
                        let _ = weak_snippet.update(cx, |panel, cx| {
                            panel.record_copied_feedback(key.to_string(), cx);
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "preview snippet clipboard write failed");
                        let _ = weak_snippet.update(cx, |panel, cx| {
                            panel.show_toast(
                                cbx_config::t!(
                                    "preview.copy_failed_toast",
                                    error = err.to_string()
                                )
                                .into_owned(),
                                cx,
                            );
                        });
                    }
                }
            }),
            on_open_url: Rc::new(move |url| {
                if was_blind_drag_consumed() {
                    return;
                }
                if let Err(err) = runtime_url.desktop().open_external_url(&url) {
                    tracing::warn!(error = %err, "open external URL failed");
                }
            }),
            on_reveal_file: Rc::new(move |path| {
                if was_blind_drag_consumed() {
                    return;
                }
                if let Err(err) = runtime_reveal.desktop().reveal_file_in_os(&path) {
                    tracing::warn!(error = %err, "reveal file in OS failed");
                }
            }),
        }
    }

    fn build_preview_image_callbacks(
        &self,
        right_pane_width: f32,
        cfg: &AppConfig,
        cx: &mut Context<'_, Self>,
    ) -> PreviewImageCallbacks {
        let weak_save_img = cx.weak_entity();
        let weak_scale = cx.weak_entity();
        PreviewImageCallbacks {
            on_save_image: Rc::new(move |id, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_save_img.update(cx, |panel, cx| {
                    panel.save_image_to_disk(id, cx);
                });
            }),
            on_toggle_image_scale: Rc::new(move |cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_scale.update(cx, |p, cx| {
                    p.image_viewport.toggle_actual_size();
                    p.sync_active_image_resolution(cx);
                    cx.notify();
                });
            }),
            on_set_image_fit_mode: Rc::new({
                let weak_fit = cx.weak_entity();
                move |actual, cx| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    let _ = weak_fit.update(cx, |p, cx| {
                        p.image_viewport.set_actual_size(actual);
                        p.sync_active_image_resolution(cx);
                        cx.notify();
                    });
                }
            }),
            on_wheel_image_zoom: Rc::new({
                let weak_wheel = cx.weak_entity();
                let approx_vp = estimate_preview_image_viewport(
                    right_pane_width,
                    self.last_panel_height,
                    cfg.ui_scale_factor(),
                );
                move |wheel_steps, cx| {
                    let _ = weak_wheel.update(cx, |p, cx| {
                        let orig_dims = p
                            .prepared_preview
                            .as_ref()
                            .map_or((0, 0), |prep| prep.image_dims);
                        let (next_actual, next_zoom) = step_preview_image_zoom(
                            p.image_viewport.actual_size,
                            p.image_viewport.zoom_factor,
                            wheel_steps,
                            orig_dims,
                            approx_vp,
                        );
                        p.image_viewport.actual_size = next_actual;
                        p.image_viewport.zoom_factor = next_zoom;
                        p.sync_active_image_resolution(cx);
                        if !next_actual {
                            p.image_viewport.pan = (0.0, 0.0);
                            p.image_viewport.pan_drag = None;
                        } else if orig_dims.0 > 0 && orig_dims.1 > 0 {
                            let scaled = (
                                orig_dims.0 as f32 * next_zoom,
                                orig_dims.1 as f32 * next_zoom,
                            );
                            p.image_viewport.pan =
                                clamp_preview_image_pan(p.image_viewport.pan, scaled, approx_vp);
                        }
                        cx.notify();
                    });
                }
            }),
            on_image_pan_start: Rc::new({
                let weak_pan_s = cx.weak_entity();
                move |pos, cx| {
                    let _ = weak_pan_s.update(cx, |p, cx| {
                        p.image_viewport.pan_drag = Some((pos, p.image_viewport.pan));
                        cx.notify();
                    });
                }
            }),
            on_image_pan_move: Rc::new({
                let weak_pan_m = cx.weak_entity();
                let approx_vp = estimate_preview_image_viewport(
                    right_pane_width,
                    self.last_panel_height,
                    cfg.ui_scale_factor(),
                );
                move |pos, cx| {
                    let _ = weak_pan_m.update(cx, |p, cx| {
                        let Some((start_pos, start_pan)) = p.image_viewport.pan_drag else {
                            return;
                        };
                        let dx = f32::from(pos.x) - f32::from(start_pos.x);
                        let dy = f32::from(pos.y) - f32::from(start_pos.y);
                        let raw = (start_pan.0 + dx, start_pan.1 + dy);
                        let orig_dims = p
                            .prepared_preview
                            .as_ref()
                            .map_or((0, 0), |prep| prep.image_dims);
                        p.image_viewport.pan = if orig_dims.0 > 0 && orig_dims.1 > 0 {
                            clamp_preview_image_pan(
                                raw,
                                (
                                    orig_dims.0 as f32 * p.image_viewport.zoom_factor,
                                    orig_dims.1 as f32 * p.image_viewport.zoom_factor,
                                ),
                                approx_vp,
                            )
                        } else {
                            raw
                        };
                        cx.notify();
                    });
                }
            }),
            on_image_pan_end: Rc::new({
                let weak_pan_e = cx.weak_entity();
                move |cx| {
                    let _ = weak_pan_e.update(cx, |p, cx| {
                        if p.image_viewport.pan_drag.take().is_some() {
                            cx.notify();
                        }
                    });
                }
            }),
        }
    }

    fn build_preview_clip_op_callbacks(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> PreviewClipOpCallbacks {
        let runtime_ocr = self.ports.clone();
        let runtime_pin = self.ports.clone();
        let weak_top_pin = cx.weak_entity();
        let weak_jump = cx.weak_entity();
        PreviewClipOpCallbacks {
            on_run_ocr: Rc::new(move |id| {
                if was_blind_drag_consumed() {
                    return;
                }
                runtime_ocr.ocr().trigger_ocr_now(id);
            }),
            on_toggle_pin: Rc::new({
                let filtered_when_favorited = self.active_tab == cbx_domain::FilterTab::All
                    && self.active_group.is_none()
                    && self.search_query.trim().is_empty();
                move |id| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    if let Ok(now_favorited) = runtime_pin.commands().toggle_favorite(id)
                        && super::batch_actions::should_notify_moved_to_favorites(
                            now_favorited,
                            runtime_pin
                                .config()
                                .snapshot_config()
                                .portable
                                .hide_favorites_in_all,
                            !filtered_when_favorited,
                        )
                    {
                        runtime_pin
                            .shell()
                            .push_toast(cbx_config::t!("toast.moved_to_favorites").into_owned());
                    }
                    runtime_pin.shell().notify_ui(UiEvent::HistoryUpdated);
                }
            }),
            on_toggle_top_pin: Rc::new({
                move |id, currently_pinned, cx| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    let _ = weak_top_pin.update(cx, |panel, cx| {
                        panel.toggle_top_pin_and_follow(id, currently_pinned, cx);
                    });
                }
            }),
            on_pin_to_screen: Rc::new({
                let on_req_pin_screen = Rc::clone(&self.on_request);
                move |id| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    (on_req_pin_screen)(PanelRequest::PinToScreen(id));
                }
            }),
            on_jump_to_timeline: Rc::new({
                move |id, window, cx| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    let _ = weak_jump.update(cx, |panel, cx| {
                        let _ = panel.jump_to_clip_in_timeline(id, window, cx);
                    });
                }
            }),
        }
    }

    fn build_preview_edit_callbacks(&self, cx: &mut Context<'_, Self>) -> PreviewEditCallbacks {
        let weak_alias = cx.weak_entity();
        let weak_group = cx.weak_entity();
        let weak_del = cx.weak_entity();
        let weak_rev = cx.weak_entity();
        PreviewEditCallbacks {
            on_edit_alias: Rc::new(move |window, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_alias.update(cx, |p, cx| {
                    p.begin_alias_edit(window, cx);
                });
            }),
            on_edit_group: Rc::new(move |window, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_group.update(cx, |p, cx| {
                    p.begin_group_edit(window, cx);
                });
            }),
            on_edit_content: Rc::new({
                let weak_content = cx.weak_entity();
                move |window, cx| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    let _ = weak_content.update(cx, |p, cx| {
                        p.begin_content_edit(window, cx);
                    });
                }
            }),
            on_restore_original: Rc::new({
                let weak_restore = cx.weak_entity();
                move |id, window, cx| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    let _ = weak_restore.update(cx, |panel, cx| {
                        panel.restore_original_content(id, window, cx);
                    });
                }
            }),
            on_open_external_editor: Rc::new({
                let runtime_ext = self.ports.clone();
                move |id| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    runtime_ext.shell().open_in_external_editor(id);
                }
            }),
            on_toggle_text_clean: Rc::new({
                let weak_clean = cx.weak_entity();
                move |cx| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    let _ = weak_clean.update(cx, |panel, cx| {
                        if panel.text_clean_session.is_some() {
                            panel.close_inline_popovers();
                        } else {
                            panel.open_text_clean_session();
                        }
                        cx.notify();
                    });
                }
            }),
            on_delete: Rc::new(move |id, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_del.update(cx, |panel, cx| {
                    panel.delete_clip_with_undo(id, cx);
                });
            }),
            on_toggle_reveal_sensitive: Rc::new({
                move |cx| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    let _ = weak_rev.update(cx, |panel, cx| {
                        if let Some(id) = panel.selected_item.as_ref().map(|it| it.summary.id) {
                            if panel.revealed_sensitive_id == Some(id) {
                                panel.revealed_sensitive_id = None;
                            } else {
                                panel.revealed_sensitive_id = Some(id);
                            }
                            cx.notify();
                        }
                    });
                }
            }),
        }
    }

    fn dispatch_vault_action(
        &mut self,
        action: VaultAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            VaultAction::UnlockPassphrase => self.submit_vault_unlock_passphrase(window, cx),
            VaultAction::UnlockTrusted => {
                self.schedule_explicit_trusted_vault_unlock(window, cx);
            }
            VaultAction::ResetVault => {
                self.cancel_in_flight_vault_auth();
                if let Err(err) = self.ports.vault().reset_vault_session() {
                    tracing::warn!(error = %err, "vault reset failed");
                    self.vault_ui.unlock_error = Some(err.to_string());
                    cx.notify();
                    return;
                }
                self.revealed_vault_secret = None;
                self.vault_ui.unlock_error = None;
                self.vault_ui.unlock_key_mismatch = false;
                self.vault_ui.clear_passphrase(window, cx);
                self.refresh_items(cx);
            }
            VaultAction::Lock => self.lock_vault_now(window, cx),
            VaultAction::Autofill(id, autofill) => {
                if let Some(entry) = self.selected_vault.clone().filter(|entry| entry.id == id) {
                    let _ = self.activate_vault_entry_checked(&entry, autofill, cx);
                }
            }
            VaultAction::ToggleReveal => {
                if self.vault_ui.reveal_password {
                    self.vault_ui.reveal_password = false;
                    self.revealed_vault_secret = None;
                    cx.notify();
                } else if let Some(id) = self.selected_vault.as_ref().map(|e| e.id) {
                    match self
                        .ports
                        .vault_data()
                        .load_vault_secret(id, self.vault_view_epoch)
                    {
                        Ok(secret) => {
                            self.revealed_vault_secret =
                                Some((id, Zeroizing::new(secret.password.clone())));
                            self.vault_ui.reveal_password = true;
                            cx.notify();
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "on-demand vault secret reveal failed");
                            self.vault_ui.reveal_password = false;
                            self.revealed_vault_secret = None;
                            self.refresh_items(cx);
                        }
                    }
                }
            }
            VaultAction::ToggleEntrySubmit(id) => {
                let (dataset_epoch, vault_epoch) = self.vault_view_epoch;
                let history = self.ports.vault_data();
                cx.spawn(async move |weak, cx| {
                    let res = cx
                        .background_executor()
                        .spawn(async move {
                            history.toggle_vault_auto_submit(id, (dataset_epoch, vault_epoch))
                        })
                        .await;
                    let _ = weak.update(cx, |panel, cx| {
                        let (live_ds, live_vault, _) = panel.ports.query().live_epochs();
                        if live_ds != dataset_epoch || live_vault != vault_epoch {
                            return;
                        }
                        if let Err(err) = res {
                            tracing::warn!(error = %err, "toggle vault auto-submit failed");
                            panel.show_toast(
                                cbx_config::t!(
                                    "settings.about.diag_action_failed_toast",
                                    error = err.to_string()
                                )
                                .into_owned(),
                                cx,
                            );
                            return;
                        }
                        panel.refresh_items(cx);
                    });
                })
                .detach();
            }
            VaultAction::EditEntry(id) => {
                let row_opt = self
                    .selected_vault
                    .as_ref()
                    .filter(|e| e.id == id)
                    .cloned()
                    .or_else(|| {
                        self.rows.iter().find_map(|r| match r {
                            RowEntry::Vault(v) if v.id == id => Some(v.clone()),
                            _ => None,
                        })
                    });
                let Some(row_meta) = row_opt else {
                    return;
                };
                match self
                    .ports
                    .vault_data()
                    .load_vault_secret(id, self.vault_view_epoch)
                {
                    Ok(secret) => {
                        self.ensure_vault_inputs(window, cx);
                        self.vault_ui.open_edit(&row_meta, &secret, window, cx);
                        cx.notify();
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "load vault secret for editor failed");
                        self.revealed_vault_secret = None;
                        self.refresh_items(cx);
                    }
                }
            }
            VaultAction::DeleteEntry(id) => {
                self.request_vault_delete(id, cx);
            }
            VaultAction::SaveEditor => self.save_vault_editor(window, cx),
            VaultAction::CancelEditor => {
                self.vault_ui.clear_sensitive_editor(window, cx);
                self.focus_for_trigger(
                    cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
                    window,
                    cx,
                );
                cx.notify();
            }
            VaultAction::ToggleEditorSubmit => {
                self.vault_ui.editor_auto_submit = !self.vault_ui.editor_auto_submit;
                cx.notify();
            }
            VaultAction::TogglePassphraseMask => {
                self.vault_ui.toggle_passphrase_mask(window, cx);
                cx.notify();
            }
            VaultAction::ToggleEditorPassMask => {
                self.vault_ui.toggle_editor_pass_mask(window, cx);
                cx.notify();
            }
            VaultAction::GeneratePassword => {
                self.vault_ui.fill_generated_password(window, cx);
                cx.notify();
            }
            VaultAction::SetEditorCategory(category) => {
                self.vault_ui.editor_category = category;
                cx.notify();
            }
            VaultAction::CopyUsername(id) => self.copy_vault_username_by_id(id, cx),
            VaultAction::CopyPassword(id) => {
                let _ = self.copy_vault_password_by_id(id, cx);
            }
            VaultAction::CopyTotp(id) => {
                let _ = self.copy_vault_totp_by_id(id, cx);
            }
        }
    }

    fn build_vault_right_pane(
        &self,
        vault_unlocked: bool,
        cfg: &AppConfig,
        right_pane_width: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let weak = cx.weak_entity();
        let epochs = self.vault_view_epoch;
        let on_action: VaultActionHandler = Rc::new(move |action, window, cx| {
            if was_blind_drag_consumed() {
                return;
            }
            let _ = weak.update(cx, |panel, cx| {
                let (dataset, vault, _) = panel.ports.query().live_epochs();
                if epochs == (dataset, vault) {
                    panel.dispatch_vault_action(action, window, cx);
                }
            });
        });

        let Some(inputs) = self.vault_ui.inputs() else {
            return div().into_any_element();
        };
        let editor_password_snapshot =
            Zeroizing::new(inputs.pass_input.read(cx).value().to_string());
        let revealed_password = if self.vault_ui.reveal_password {
            self.selected_vault.as_ref().and_then(|sel| {
                self.revealed_vault_secret
                    .as_ref()
                    .filter(|(vid, _)| *vid == sel.id)
                    .map(|(_, secret)| secret.as_str())
            })
        } else {
            None
        };

        let active_totp: Option<TotpSnapshot> = if vault_unlocked && !self.vault_ui.editor_open {
            self.selected_vault
                .as_ref()
                .filter(|v| v.has_totp)
                .and_then(|sel| {
                    let now = current_unix_seconds();
                    let window = now / 30;
                    let mut cache = self.vault_totp_cache.borrow_mut();
                    let cached = cache
                        .as_ref()
                        .filter(|(id, w, _)| *id == sel.id && *w == window)
                        .and_then(|(_, _, v)| v.clone());
                    let snapshot = match cached {
                        Some(snapshot) => Some(snapshot),
                        None => {
                            let next = self
                                .ports
                                .vault_data()
                                .load_vault_secret_passive(sel.id, self.vault_view_epoch)
                                .ok()
                                .and_then(|secret| evaluate_totp_at(&secret.totp_secret, now));
                            *cache = Some((sel.id, window, next.clone()));
                            next
                        }
                    };
                    snapshot.map(|mut snapshot| {
                        snapshot.remaining_secs = (30 - (now % 30)) as u8;
                        snapshot
                    })
                })
        } else {
            None
        };

        let (dataset, vault, _) = self.ports.query().live_epochs();
        let vault_unlocked = vault_unlocked && epochs == (dataset, vault);
        render_vault_right_pane(
            VaultPaneProps {
                vault_unlocked,
                vault_initialized: self.vault_initialized,
                has_passphrase: self.vault_has_passphrase,
                policy: cfg.local.vault_unlock_policy,
                supports_trusted_keyring: self.ports.vault().supports_trusted_vault_keyring(),
                selected_entry: self.selected_vault.as_ref().filter(|_| vault_unlocked),
                revealed_password: revealed_password.filter(|_| vault_unlocked),
                editor_password_value: if vault_unlocked {
                    &editor_password_snapshot
                } else {
                    ""
                },
                active_totp: active_totp.filter(|_| vault_unlocked),
                ui_scale: cfg.ui_scale_factor(),
                right_pane_width,
            },
            &self.vault_ui,
            palette,
            &on_action,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_preview_image_viewport_grows_with_panel_height_instead_of_pinning_210() {
        let (_, h_short) = estimate_preview_image_viewport(420.0, 480.0, 1.0);
        let (_, h_tall) = estimate_preview_image_viewport(420.0, 860.0, 1.0);
        assert!(h_tall > h_short + 300.0);
        assert!(h_tall > 500.0);
    }

    #[test]
    fn property_preview_image_viewport_is_positive_finite_and_monotone() {
        for &scale in &[0.85_f32, 1.0, 1.25, 1.5] {
            let mut prev_w = 0.0_f32;
            for &pane_w in &[120.0_f32, 240.0, 420.0, 720.0, 1200.0] {
                let (w, _) = estimate_preview_image_viewport(pane_w, 600.0, scale);
                assert!(w.is_finite() && w >= 120.0);
                assert!(w >= prev_w);
                prev_w = w;
            }
            let mut prev_h = 0.0_f32;
            for &panel_h in &[320.0_f32, 480.0, 640.0, 960.0] {
                let (_, h) = estimate_preview_image_viewport(420.0, panel_h, scale);
                assert!(h.is_finite() && h >= 160.0);
                assert!(h >= prev_h);
                prev_h = h;
            }
        }
        let (nan_w, nan_h) = estimate_preview_image_viewport(f32::NAN, f32::INFINITY, f32::NAN);
        assert!(nan_w >= 120.0 && nan_h >= 160.0);
    }
}
