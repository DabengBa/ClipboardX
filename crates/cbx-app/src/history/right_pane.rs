//! Right-pane dispatcher and password-isolated vault unlock, edit, single-field copy,
//! live TOTP evaluation, and reveal handlers for [`HistoryPanel`].

use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cbx_model::{
    AppConfig, ClipboardPayload, FilterTab, TotpSnapshot, VaultEntryId, VaultUnlockPolicy,
    evaluate_totp_at,
};
use cbx_ui_primitives::{ThemePalette, selected_textarea_snippet, was_blind_drag_consumed};
use gpui_kit::{AnyElement, Context, Window};
use zeroize::Zeroizing;

use crate::history::preview::media_file::{clamp_preview_image_pan, step_preview_image_zoom};
use crate::history::preview::{PreviewCallbacks, PreviewRenderProps, render_preview_card};
use crate::image_registry::CachedGpuImage;
use crate::platform_bridge::supports_trusted_vault_keyring;
use crate::runtime::UiEvent;
use crate::vault::{VaultCallbacks, VaultPaneProps, render_vault_right_pane};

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

impl HistoryPanel {
    /// Clears sensitive vault editor buffers and any revealed secret immediately when the vault
    /// is locked externally (for example via Settings -> Account Vault -> Lock Now).
    pub fn clear_vault_editor_if_locked(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.selected_vault = None;
        self.revealed_vault_secret = None;
        self.vault_ui.clear_sensitive_editor(window, cx);
        if self.active_tab == FilterTab::Accounts {
            self.rows = Rc::from([]);
            self.total_count = 0;
            self.active_index = None;
            let cfg = self.runtime.snapshot_config();
            let stride = self.current_list_row_stride(&cfg);
            self.list_state
                .reset_with_uniform_height(0, gpui_kit::px(stride));
        }
        cx.notify();
    }

    pub(super) fn lock_vault_now(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let _ = self.runtime.engine.lock_vault();
        self.runtime.notify_daemon_vault_locked();
        let _ = self.runtime.engine.sync_barrier();
        self.selected_vault = None;
        self.revealed_vault_secret = None;
        self.vault_ui.clear_sensitive_editor(window, cx);
        self.refresh_items(cx);
    }

    pub(super) fn copy_vault_username_by_id(
        &mut self,
        id: VaultEntryId,
        cx: &mut Context<'_, Self>,
    ) {
        let username_opt = self
            .selected_vault
            .as_ref()
            .filter(|v| v.id == id)
            .map(|v| v.username.clone())
            .or_else(|| {
                self.rows.iter().find_map(|r| match r {
                    RowEntry::Vault(v) if v.id == id => Some(v.username.clone()),
                    _ => None,
                })
            })
            .or_else(|| {
                self.runtime
                    .engine
                    .load_vault_secret(id)
                    .ok()
                    .map(|s| s.username.clone())
            });
        if let Some(username) = username_opt.filter(|u| !u.is_empty()) {
            let payload = ClipboardPayload::Text { plain: username };
            if self.runtime.write_clipboard_with_copy_cue(&payload).is_ok() {
                self.show_toast(crate::t!("preview.copied").to_string(), cx);
            }
        }
    }

    pub(super) fn copy_vault_password_by_id(
        &mut self,
        id: VaultEntryId,
        cx: &mut Context<'_, Self>,
    ) {
        if let Ok(secret) = self.runtime.engine.load_vault_secret(id)
            && !secret.password.is_empty()
            && self
                .runtime
                .write_vault_secret_to_clipboard(&secret.password)
                .is_ok()
        {
            self.show_toast(crate::t!("preview.copied").to_string(), cx);
        }
    }

    pub(super) fn copy_vault_totp_by_id(&mut self, id: VaultEntryId, cx: &mut Context<'_, Self>) {
        if let Ok(secret) = self.runtime.engine.load_vault_secret(id)
            && let Some(totp) = evaluate_totp_at(&secret.totp_secret, current_unix_seconds())
            && self
                .runtime
                .write_vault_secret_to_clipboard(&totp.digits)
                .is_ok()
        {
            self.show_toast(crate::t!("preview.copied").to_string(), cx);
        }
    }

    pub(super) fn submit_vault_unlock_passphrase(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let pass = Zeroizing::new(self.vault_ui.passphrase_input.read(cx).value().to_string());
        if pass.len() < 4 {
            self.vault_ui.unlock_key_mismatch = false;
            self.vault_ui.unlock_error = Some(crate::t!("vault.passphrase_too_short").to_string());
            cx.notify();
            return;
        }

        let cfg = self.runtime.snapshot_config();
        let snap = self.runtime.render_snapshot();
        let cache_trusted = supports_trusted_vault_keyring()
            && cfg.vault_unlock_policy == VaultUnlockPolicy::TrustedDeviceNoPrompt;

        let res = if !snap.vault_exists || !snap.vault_has_passphrase {
            if snap.vault_unlocked {
                self.runtime
                    .engine
                    .attach_vault_passphrase_while_unlocked(pass.as_bytes())
            } else {
                self.runtime
                    .engine
                    .init_vault_with_passphrase(pass.as_bytes(), cache_trusted)
            }
        } else {
            self.runtime
                .engine
                .unlock_vault_with_passphrase(pass.as_bytes(), cache_trusted)
        };

        match res {
            Ok(()) => {
                self.runtime.sync_daemon_vault_dek_after_unlock();
                self.vault_ui.unlock_error = None;
                self.vault_ui.unlock_key_mismatch = false;
                self.vault_ui
                    .passphrase_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.focus_for_trigger(
                    cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
                    window,
                    cx,
                );
                self.refresh_items(cx);
            }
            Err(err) => {
                let msg = err.to_string();
                tracing::warn!(error = %msg, "vault passphrase unlock failed");
                let is_mismatch = msg.contains("verify vault.db key failed")
                    || msg.contains("unlock encrypted vault.db failed");
                self.vault_ui.unlock_key_mismatch = is_mismatch;
                self.vault_ui.unlock_error = Some(if is_mismatch {
                    crate::t!("vault.key_mismatch").to_string()
                } else {
                    crate::t!("vault.wrong_passphrase").to_string()
                });
                cx.notify();
            }
        }
    }

    pub(super) fn save_vault_editor(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let draft = self.vault_ui.read_draft(cx);
        if draft.title.trim().is_empty() || draft.username.trim().is_empty() {
            let is_zh = crate::i18n::current_locale()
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

        let res = if let Some(id) = self.vault_ui.editing_id {
            self.runtime.engine.update_vault_entry(id, draft)
        } else {
            self.runtime.engine.create_vault_entry(draft).map(|_| ())
        };

        match res {
            Ok(()) => {
                self.vault_ui.editor_open = false;
                self.vault_ui.editing_id = None;
                self.vault_ui.editor_error = None;
                self.revealed_vault_secret = None;
                self.vault_ui.reveal_password = false;
                self.focus_for_trigger(
                    cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
                    window,
                    cx,
                );
                self.refresh_items(cx);
            }
            Err(err) => {
                self.vault_ui.editor_error = Some(err.to_string());
                cx.notify();
            }
        }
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

        let runtime_copy = Rc::clone(&self.runtime);
        let on_req_copy = Rc::clone(&self.on_request);
        let runtime_snippet = Rc::clone(&self.runtime);
        let runtime_url = Rc::clone(&self.runtime);
        let runtime_reveal = Rc::clone(&self.runtime);
        let runtime_ocr = Rc::clone(&self.runtime);
        let runtime_pin = Rc::clone(&self.runtime);
        let weak_del = cx.weak_entity();
        let weak_snippet = cx.weak_entity();
        let weak_save_img = cx.weak_entity();
        let weak_alias = cx.weak_entity();
        let weak_group = cx.weak_entity();
        let weak_scale = cx.weak_entity();

        let group_name = self.selected_item.as_ref().and_then(|item| {
            item.summary.group_id.and_then(|gid| {
                self.groups
                    .iter()
                    .find(|g| g.id == gid)
                    .map(|g| g.name.as_str())
            })
        });

        let callbacks = PreviewCallbacks {
            on_copy: Rc::new(move |id, plain| {
                if was_blind_drag_consumed() {
                    return;
                }
                let res = if plain {
                    runtime_copy.execute_paste_with_mode(id, true, false)
                } else {
                    runtime_copy.execute_paste(id, false, false)
                };
                if let Err(err) = res {
                    tracing::warn!(error = %err, "preview paste action failed");
                }
                (on_req_copy)(PanelRequest::AfterPaste);
            }),
            on_copy_snippet: Rc::new(move |key, text, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let payload = ClipboardPayload::Text { plain: text };
                let _ = runtime_snippet.write_clipboard_with_copy_cue(&payload);
                let _ = weak_snippet.update(cx, |panel, cx| {
                    panel.record_copied_feedback(key.to_string(), cx);
                });
            }),
            on_open_url: Rc::new(move |url| {
                if was_blind_drag_consumed() {
                    return;
                }
                if let Err(err) = runtime_url.platform.system.open_external_url(&url) {
                    tracing::warn!(error = %err, "open external URL failed");
                }
            }),
            on_reveal_file: Rc::new(move |path| {
                if was_blind_drag_consumed() {
                    return;
                }
                if let Err(err) = runtime_reveal.platform.system.reveal_file_in_os(&path) {
                    tracing::warn!(error = %err, "reveal file in OS failed");
                }
            }),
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
                    p.sync_active_image_resolution();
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
                        p.sync_active_image_resolution();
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
                        p.sync_active_image_resolution();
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
            on_run_ocr: Rc::new(move |id| {
                if was_blind_drag_consumed() {
                    return;
                }
                runtime_ocr.trigger_ocr_now(id);
            }),
            on_toggle_pin: Rc::new({
                let filtered_when_favorited = self.active_tab == cbx_model::FilterTab::All
                    && self.active_group.is_none()
                    && self.search_query.trim().is_empty();
                move |id| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    if let Ok(now_favorited) = runtime_pin.engine.toggle_favorite(id)
                        && super::batch_actions::should_notify_moved_to_favorites(
                            now_favorited,
                            runtime_pin.snapshot_config().hide_favorites_in_all,
                            !filtered_when_favorited,
                        )
                    {
                        runtime_pin.push_toast(crate::t!("toast.moved_to_favorites").into_owned());
                    }
                    runtime_pin.notify_ui(UiEvent::HistoryUpdated);
                }
            }),
            on_toggle_top_pin: Rc::new({
                let weak_top_pin = cx.weak_entity();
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
                let weak_jump = cx.weak_entity();
                move |id, window, cx| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    let _ = weak_jump.update(cx, |panel, cx| {
                        let _ = panel.jump_to_clip_in_timeline(id, window, cx);
                    });
                }
            }),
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
                let runtime_ext = Rc::clone(&self.runtime);
                move |id| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    runtime_ext.open_in_external_editor(id);
                }
            }),
            on_toggle_text_clean: Rc::new({
                let weak_clean = cx.weak_entity();
                move |cx| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    let _ = weak_clean.update(cx, |panel, cx| {
                        let will_open = !panel.text_clean_popover_open;
                        panel.close_transient_overlays_for_open();
                        panel.text_clean_popover_open = will_open;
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
                let weak_rev = cx.weak_entity();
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
        };

        let active_ocr_tag = self.runtime.active_ocr_short_name();
        let ocr_running = self
            .selected_item
            .as_ref()
            .is_some_and(|it| self.runtime.is_ocr_running(it.summary.id));

        let selected_snippet = selected_textarea_snippet(&self.preview_textarea, cx);
        let reveal_sensitive = self
            .selected_item
            .as_ref()
            .is_some_and(|it| self.revealed_sensitive_id == Some(it.summary.id));
        let show_jump_to_timeline = self
            .selected_item
            .as_ref()
            .is_some_and(|it| self.can_jump_clip_to_timeline(it.summary.is_pinned));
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
                ocr_engine_available: self.runtime.has_available_ocr_engine(),
                ocr_running,
                search_query: &self.search_query,
                ui_scale: cfg.ui_scale_factor(),
                right_pane_width,
                selectable_textarea: Some(&self.preview_textarea),
                selected_snippet,
                mask_sensitive: cfg.mask_sensitive_preview,
                reveal_sensitive,
                show_jump_to_timeline,
                custom_bottom_dock,
            },
            palette,
            &callbacks,
        )
    }

    fn build_vault_right_pane(
        &self,
        vault_unlocked: bool,
        cfg: &AppConfig,
        right_pane_width: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let weak_unlock = cx.weak_entity();
        let weak_trusted = cx.weak_entity();
        let weak_reset = cx.weak_entity();
        let weak_lock = cx.weak_entity();
        let weak_reveal = cx.weak_entity();
        let weak_submit = cx.weak_entity();
        let weak_edit = cx.weak_entity();
        let weak_del = cx.weak_entity();
        let weak_save = cx.weak_entity();
        let weak_cancel = cx.weak_entity();
        let weak_ed_sub = cx.weak_entity();
        let weak_set_cat = cx.weak_entity();
        let weak_copy_u = cx.weak_entity();
        let weak_copy_p = cx.weak_entity();
        let weak_copy_t = cx.weak_entity();
        let rt_autofill = Rc::clone(&self.runtime);
        let req_hide = Rc::clone(&self.on_request);

        let callbacks = VaultCallbacks {
            on_unlock_passphrase: Rc::new(move |window, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_unlock.update(cx, |p, cx| {
                    p.submit_vault_unlock_passphrase(window, cx);
                });
            }),
            on_unlock_trusted: Rc::new(move |window, cx| {
                if was_blind_drag_consumed() || !supports_trusted_vault_keyring() {
                    return;
                }
                let _ = weak_trusted.update(cx, |p, cx| {
                    p.runtime.update_config(|c| {
                        c.vault_unlock_policy = VaultUnlockPolicy::TrustedDeviceNoPrompt
                    });
                    match p.runtime.engine.try_unlock_vault_trusted() {
                        Ok(true) => {
                            p.runtime.sync_daemon_vault_dek_after_unlock();
                            p.vault_ui.unlock_error = None;
                            p.vault_ui.unlock_key_mismatch = false;
                            p.focus_for_trigger(
                                cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
                                window,
                                cx,
                            );
                            p.refresh_items(cx);
                        }
                        Ok(false) => {
                            let snap = p.runtime.render_snapshot();
                            p.vault_has_passphrase = snap.vault_has_passphrase;
                            if !snap.vault_exists {
                                p.vault_ui.unlock_key_mismatch = false;
                                p.vault_ui.unlock_error =
                                    Some(crate::t!("vault.init_hint").to_string());
                            } else {
                                p.vault_ui.unlock_key_mismatch = !p.vault_has_passphrase;
                                p.vault_ui.unlock_error = Some(if p.vault_ui.unlock_key_mismatch {
                                    crate::t!("vault.key_mismatch").to_string()
                                } else {
                                    crate::t!("vault.unlock_hint").to_string()
                                });
                            }
                            cx.notify();
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            tracing::warn!(error = %msg, "trusted vault unlock failed");
                            p.vault_ui.unlock_key_mismatch = true;
                            p.vault_ui.unlock_error =
                                Some(crate::t!("vault.key_mismatch").to_string());
                            cx.notify();
                        }
                    }
                });
            }),
            on_reset_vault: Rc::new(move |window, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_reset.update(cx, |p, cx| {
                    if let Err(err) = p.runtime.engine.reset_vault() {
                        tracing::warn!(error = %err, "vault reset failed");
                        p.vault_ui.unlock_error = Some(err.to_string());
                        cx.notify();
                        return;
                    }
                    p.runtime.notify_daemon_vault_locked();
                    p.revealed_vault_secret = None;
                    p.vault_ui.unlock_error = None;
                    p.vault_ui.unlock_key_mismatch = false;
                    p.vault_ui
                        .passphrase_input
                        .update(cx, |s, cx| s.set_value("", window, cx));
                    p.refresh_items(cx);
                });
            }),
            on_lock: Rc::new(move |window, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_lock.update(cx, |p, cx| {
                    p.lock_vault_now(window, cx);
                });
            }),
            on_autofill: Rc::new(move |id, action| {
                if was_blind_drag_consumed() {
                    return;
                }
                rt_autofill.execute_vault_autofill(id, action);
                req_hide(PanelRequest::AfterPaste);
            }),
            on_toggle_reveal: Rc::new(move |cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_reveal.update(cx, |p, cx| {
                    if p.vault_ui.reveal_password {
                        p.vault_ui.reveal_password = false;
                        p.revealed_vault_secret = None;
                        cx.notify();
                    } else if let Some(id) = p.selected_vault.as_ref().map(|e| e.id) {
                        match p.runtime.engine.load_vault_secret(id) {
                            Ok(secret) => {
                                p.revealed_vault_secret =
                                    Some((id, Zeroizing::new(secret.password.clone())));
                                p.vault_ui.reveal_password = true;
                                cx.notify();
                            }
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "on-demand vault secret reveal failed"
                                );
                                p.vault_ui.reveal_password = false;
                                p.revealed_vault_secret = None;
                                p.refresh_items(cx);
                            }
                        }
                    }
                });
            }),
            on_toggle_entry_submit: Rc::new(move |id: VaultEntryId, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_submit.update(cx, |p, cx| {
                    let _ = p.runtime.engine.toggle_vault_auto_submit(id);
                    p.refresh_items(cx);
                });
            }),
            on_edit_entry: Rc::new(move |id, window, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_edit.update(cx, |p, cx| {
                    let row_opt = p
                        .selected_vault
                        .as_ref()
                        .filter(|e| e.id == id)
                        .cloned()
                        .or_else(|| {
                            p.rows.iter().find_map(|r| match r {
                                RowEntry::Vault(v) if v.id == id => Some(v.clone()),
                                _ => None,
                            })
                        });
                    let Some(row_meta) = row_opt else {
                        return;
                    };
                    match p.runtime.engine.load_vault_secret(id) {
                        Ok(secret) => {
                            p.vault_ui.open_edit(&row_meta, &secret, window, cx);
                            cx.notify();
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "load vault secret for editor failed");
                            p.revealed_vault_secret = None;
                            p.refresh_items(cx);
                        }
                    }
                });
            }),
            on_delete_entry: Rc::new(move |id, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_del.update(cx, |p, cx| {
                    if p.vault_ui.confirm_delete_id == Some(id) {
                        p.vault_ui.confirm_delete_id = None;
                        p.vault_delete_confirm_task = None;
                        let _ = p.runtime.engine.delete_vault_entry(id);
                        if p.revealed_vault_secret
                            .as_ref()
                            .is_some_and(|(vid, _)| *vid == id)
                        {
                            p.revealed_vault_secret = None;
                        }
                        p.refresh_items(cx);
                    } else {
                        p.vault_ui.confirm_delete_id = Some(id);
                        cx.notify();
                        p.vault_delete_confirm_task = Some(cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(Duration::from_secs(3)).await;
                            let _ = this.update(cx, |panel, cx| {
                                if panel.vault_ui.confirm_delete_id == Some(id) {
                                    panel.vault_ui.confirm_delete_id = None;
                                    cx.notify();
                                }
                            });
                        }));
                    }
                });
            }),
            on_save_editor: Rc::new(move |window, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_save.update(cx, |p, cx| {
                    p.save_vault_editor(window, cx);
                });
            }),
            on_cancel_editor: Rc::new(move |window, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_cancel.update(cx, |p, cx| {
                    p.vault_ui.clear_sensitive_editor(window, cx);
                    p.focus_for_trigger(
                        cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
                        window,
                        cx,
                    );
                    cx.notify();
                });
            }),
            on_toggle_editor_submit: Rc::new(move |cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_ed_sub.update(cx, |p, cx| {
                    p.vault_ui.editor_auto_submit = !p.vault_ui.editor_auto_submit;
                    cx.notify();
                });
            }),
            on_toggle_passphrase_mask: Rc::new({
                let weak_pm = cx.weak_entity();
                move |window, cx| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    let _ = weak_pm.update(cx, |p, cx| {
                        p.vault_ui.toggle_passphrase_mask(window, cx);
                        cx.notify();
                    });
                }
            }),
            on_toggle_editor_pass_mask: Rc::new({
                let weak_em = cx.weak_entity();
                move |window, cx| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    let _ = weak_em.update(cx, |p, cx| {
                        p.vault_ui.toggle_editor_pass_mask(window, cx);
                        cx.notify();
                    });
                }
            }),
            on_generate_password: Rc::new({
                let weak_gen = cx.weak_entity();
                move |window, cx| {
                    if was_blind_drag_consumed() {
                        return;
                    }
                    let _ = weak_gen.update(cx, |p, cx| {
                        p.vault_ui.fill_generated_password(window, cx);
                        cx.notify();
                    });
                }
            }),
            on_set_editor_category: Rc::new(move |category, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_set_cat.update(cx, |p, cx| {
                    p.vault_ui.editor_category = category;
                    cx.notify();
                });
            }),
            on_copy_username: Rc::new(move |id, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_copy_u.update(cx, |p, cx| {
                    p.copy_vault_username_by_id(id, cx);
                });
            }),
            on_copy_password: Rc::new(move |id, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_copy_p.update(cx, |p, cx| {
                    p.copy_vault_password_by_id(id, cx);
                });
            }),
            on_copy_totp: Rc::new(move |id, cx| {
                if was_blind_drag_consumed() {
                    return;
                }
                let _ = weak_copy_t.update(cx, |p, cx| {
                    p.copy_vault_totp_by_id(id, cx);
                });
            }),
        };

        let editor_password_snapshot = self.vault_ui.pass_input.read(cx).value().to_string();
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
                    let secret = self.runtime.engine.load_vault_secret_passive(sel.id).ok()?;
                    evaluate_totp_at(&secret.totp_secret, current_unix_seconds())
                })
        } else {
            None
        };

        render_vault_right_pane(
            VaultPaneProps {
                vault_unlocked,
                vault_initialized: self.vault_initialized,
                has_passphrase: self.vault_has_passphrase,
                policy: cfg.vault_unlock_policy,
                supports_trusted_keyring: supports_trusted_vault_keyring(),
                selected_entry: self.selected_vault.as_ref(),
                revealed_password,
                editor_password_value: &editor_password_snapshot,
                active_totp,
                ui_scale: cfg.ui_scale_factor(),
                right_pane_width,
            },
            &self.vault_ui,
            palette,
            &callbacks,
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
