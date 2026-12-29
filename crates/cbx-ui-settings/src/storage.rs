//! Storage & Backup preferences page covering three-segment disk usage breakdown,
//! three-column retention policy selectors, prune/VACUUM/clear actions, local data directory
//! inspection, Argon2id `.cbx` encrypted archive export/import, and streaming `Ditto.db` migration.

use cbx_domain::{AppConfig, LayoutSpec, Locale, SettingsTab};
use cbx_ui_primitives::{ThemePalette, mono_font_family};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, FontWeight, Hsla, div, px};

use cbx_config::t;
use cbx_ipc::host::StorageBreakdown;
use cbx_ipc::host::UiEvent;
use cbx_ui_core::platform_bridge::ui_weight_bold;

use super::SettingsView;
use super::shared::{
    SettingsTitleStyle, SettingsTypography, bento_subcard, card_action_btn, recessed_input_slot,
    sec_head, spx, status_banner, title_subtitle_stack, tone_badge,
};

impl SettingsView {
    pub(super) fn set_storage_feedback(
        &mut self,
        msg: String,
        is_err: bool,
        also_retention: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if also_retention {
            self.storage.retention_action_status = Some((msg.clone(), is_err));
        }
        self.storage.status = Some((msg.clone(), is_err));
        self.show_feedback_toast(msg, is_err, cx);
    }

    pub(super) fn open_cbx_export_picker(&mut self, cx: &mut Context<'_, Self>) {
        let backup_dir = self.ports.data().backup_dir();
        let modal_guard = self.ports.shell().enter_modal_dialog();
        let rx = cx.prompt_for_new_path(&backup_dir, Some("clipboardx-backup.cbx"));
        cx.spawn(async move |this, cx| {
            let _modal_guard = modal_guard;
            if let Ok(Ok(Some(path))) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    let pass_str =
                        zeroize::Zeroizing::new(view.storage.cbx_pass_input.read(cx).value().to_string());
                    let engine = view.ports.maintenance();
                    view.run_settings_background_job(
                        cx,
                        move || {
                            let pass_opt = (!pass_str.is_empty()).then_some(pass_str.as_bytes());
                            engine.export_cbx(&path, pass_opt)
                        },
                        |view, result, cx| match result {
                            Ok(stats) => {
                                let key = match (
                                    stats.vault_skipped_locked,
                                    stats.vault_skipped_unencrypted,
                                    stats.config_exported,
                                ) {
                                    (true, _, true) => {
                                        "settings.storage.cbx_export_locked_skipped_vault_with_config_ok"
                                    }
                                    (true, _, false) => {
                                        "settings.storage.cbx_export_locked_skipped_vault_ok"
                                    }
                                    (false, true, true) => {
                                        "settings.storage.cbx_export_plain_skipped_vault_with_config_ok"
                                    }
                                    (false, true, false) => {
                                        "settings.storage.cbx_export_plain_skipped_vault_ok"
                                    }
                                    (false, false, true) => {
                                        "settings.storage.cbx_export_with_config_ok"
                                    }
                                    (false, false, false) => "settings.storage.cbx_export_ok",
                                };
                                let msg = t!(
                                    key,
                                    clips = stats.history_exported,
                                    groups = stats.groups_exported,
                                    vault = stats.vault_exported
                                )
                                .into_owned();
                                view.set_storage_feedback(msg, false, false, cx);
                            }
                            Err(err) => {
                                view.set_storage_feedback(err.to_string(), true, false, cx);
                            }
                        },
                    );
                });
            }
        })
        .detach();
    }

    pub(super) fn open_cbx_import_picker(&mut self, cx: &mut Context<'_, Self>) {
        self.prompt_single_path(
            true,
            false,
            t!("settings.storage.cbx_choose_import").into_owned(),
            cx,
            |view, path, cx| {
                let pass_str = zeroize::Zeroizing::new(
                    view.storage.cbx_pass_input.read(cx).value().to_string(),
                );
                let engine = view.ports.maintenance();
                view.run_settings_background_job(
                    cx,
                    move || {
                        let pass_opt = (!pass_str.is_empty()).then_some(pass_str.as_bytes());
                        engine.import_cbx(&path, pass_opt)
                    },
                    |view, result, cx| match result {
                        Ok((stats, restored_cfg_opt)) => {
                            view.ports
                                .data()
                                .apply_imported_cbx_preferences(stats.source_os, restored_cfg_opt);
                            let msg = if stats.vault_skipped_duplicates > 0 {
                                let key = if stats.config_imported {
                                    "settings.storage.cbx_import_with_config_ok_with_vault_skipped"
                                } else {
                                    "settings.storage.cbx_import_ok_with_vault_skipped"
                                };
                                t!(
                                    key,
                                    imported = stats.history_imported,
                                    skipped = stats.history_skipped_duplicates,
                                    vault = stats.vault_imported,
                                    vault_skipped = stats.vault_skipped_duplicates
                                )
                                .into_owned()
                            } else {
                                let key = if stats.config_imported {
                                    "settings.storage.cbx_import_with_config_ok"
                                } else {
                                    "settings.storage.cbx_import_ok"
                                };
                                t!(
                                    key,
                                    imported = stats.history_imported,
                                    skipped = stats.history_skipped_duplicates,
                                    vault = stats.vault_imported
                                )
                                .into_owned()
                            };
                            view.refresh_tab_metrics(SettingsTab::StorageBackup);
                            view.set_storage_feedback(msg, false, false, cx);
                        }
                        Err(err) => view.set_storage_feedback(err.to_string(), true, false, cx),
                    },
                );
            },
        );
    }

    pub(super) fn open_ditto_import_picker(&mut self, cx: &mut Context<'_, Self>) {
        self.prompt_single_path(
            true,
            false,
            t!("settings.storage.ditto_choose_prompt").into_owned(),
            cx,
            |view, path, cx| view.run_ditto_import(path, cx),
        );
    }

    /// Renders the Storage & Backup settings page.
    pub(super) fn render_storage_backup(
        &self,
        cfg: &AppConfig,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = cfg.ui_scale_factor();
        let bold = ui_weight_bold();
        let count = self.storage.cached_total_count;
        let usage = self.storage.cached_usage;

        let usage_right = div()
            .font_family(mono_font_family())
            .text_size(px(spx(s, 10.0)))
            .line_height(px(spx(s, 14.0)))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.accent_blue)
            .child(format!(
                "{} · {}",
                format_storage_bytes(usage.total_bytes()),
                t!("search.count_items", count = format_thousands_u64(count))
            ))
            .into_any_element();

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 8.0)))
            .child(sec_head(
                &t!("settings.storage.total_usage"),
                Some(usage_right),
                s,
                palette,
            ))
            .child(render_storage_usage_card(usage, s, palette))
            .child(sec_head(
                &t!("settings.storage.retention_title"),
                None,
                s,
                palette,
            ))
            .child(self.render_retention_card(cfg, s, bold, palette, cx))
            .child(self.render_pending_eviction_pool_card(s, bold, palette, cx))
            .child(sec_head(
                &t!("settings.storage.data_dir_title"),
                None,
                s,
                palette,
            ))
            .child(self.render_data_dir_card(s, bold, palette, cx))
            .child(self.render_e2ee_webdav_sync_section(cfg, s, bold, palette, cx))
            .child(sec_head(
                &t!("settings.storage.archive_section_head"),
                None,
                s,
                palette,
            ))
            .child(self.render_cbx_archive_card(s, bold, palette, cx))
            .child(self.render_ditto_migration_card(cfg, s, bold, palette, cx))
            .when_some(self.storage.status.clone(), |el, (msg, is_err)| {
                let (bg, fg) = if is_err {
                    (palette.accent_red_soft, palette.accent_red)
                } else {
                    (palette.accent_green_soft, palette.accent_green_ink)
                };
                el.child(status_banner(msg, bg, fg, s, true))
            })
            .into_any_element()
    }

    /// Renders the prune-now retention button with its background job callback.
    pub(super) fn render_prune_now_button(
        &self,
        locale: Locale,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let rt_prune = self.ports.clone();
        card_action_btn(
            "settings-prune-now",
            &t!("settings.storage.prune_now"),
            26.0,
            10.0,
            9.5,
            palette.bg_control_secondary,
            palette.text_secondary,
            FontWeight::MEDIUM,
            false,
            false,
            s,
            cx.listener(move |this, _, _, cx| {
                let rt_bg = rt_prune.clone();
                let engine = rt_bg.maintenance();
                let prune_caches = rt_bg.data().transient_cache_pruner();
                this.run_settings_background_job(
                    cx,
                    move || {
                        let removed = engine.prune_retention()?;
                        match engine.reclaim_disk_space() {
                            Ok(outcome) if outcome.wal_checkpoint_busy => {
                                tracing::info!(
                                    "post-prune WAL truncation deferred due to active reader"
                                );
                            }
                            Ok(_) => {}
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "post-prune disk reclaim failed"
                                );
                            }
                        }
                        prune_caches();
                        Ok::<_, cbx_domain::ClipboardXError>(removed)
                    },
                    move |view, result, cx| match result {
                        Ok(removed) => {
                            view.refresh_tab_metrics(SettingsTab::StorageBackup);
                            let msg = format_prune_feedback_message(
                                locale,
                                removed,
                                view.storage.cached_total_count,
                                view.storage.cached_usage.total_bytes(),
                            );
                            rt_bg.shell().notify_ui(UiEvent::HistoryUpdated);
                            view.set_storage_feedback(msg, false, true, cx);
                        }
                        Err(err) => {
                            view.set_storage_feedback(err.to_string(), true, true, cx);
                        }
                    },
                );
            }),
        )
    }

    /// Renders the reclaim-disk-space button with its background job callback.
    pub(super) fn render_reclaim_space_button(
        &self,
        locale: Locale,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let rt_reclaim = self.ports.clone();
        card_action_btn(
            "settings-reclaim-disk-space",
            &t!("settings.storage.reclaim_space"),
            26.0,
            10.0,
            9.5,
            palette.bg_control_secondary,
            palette.text_secondary,
            FontWeight::MEDIUM,
            false,
            false,
            s,
            cx.listener(move |this, _, _, cx| {
                let before_bytes = this.storage.cached_usage.total_bytes();
                let engine = rt_reclaim.maintenance();
                let prune_caches = rt_reclaim.data().transient_cache_pruner();
                this.run_settings_background_job(
                    cx,
                    move || {
                        let reclaim_outcome = engine.reclaim_disk_space()?;
                        let transient_reclaimed = prune_caches();
                        Ok::<(cbx_domain::DiskReclaimOutcome, u64), cbx_domain::ClipboardXError>((
                            reclaim_outcome,
                            transient_reclaimed,
                        ))
                    },
                    move |view, result, cx| match result {
                        Ok((reclaim_outcome, transient_reclaimed)) => {
                            view.refresh_tab_metrics(SettingsTab::StorageBackup);
                            let after_bytes = view.storage.cached_usage.total_bytes();
                            let msg = format_reclaim_feedback_message(
                                locale,
                                before_bytes.saturating_add(transient_reclaimed),
                                after_bytes,
                                reclaim_outcome.wal_checkpoint_busy,
                            );
                            view.set_storage_feedback(
                                msg,
                                reclaim_outcome.wal_checkpoint_busy,
                                true,
                                cx,
                            );
                        }
                        Err(err) => {
                            let msg =
                                t!("settings.storage.reclaim_err_msg", error = err.to_string())
                                    .into_owned();
                            view.refresh_tab_metrics(SettingsTab::StorageBackup);
                            view.set_storage_feedback(msg, true, true, cx);
                        }
                    },
                );
            }),
        )
    }

    /// Renders the clear-unpinned button with its async background clear callback.
    pub(super) fn render_clear_unpinned_button(
        &self,
        bold_weight: FontWeight,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let rt_clear = self.ports.clone();
        card_action_btn(
            "settings-clear-unpinned",
            &t!("settings.storage.clear_unpinned_btn"),
            26.0,
            10.0,
            9.5,
            palette.accent_red_soft,
            palette.accent_red,
            bold_weight,
            false,
            false,
            s,
            cx.listener(move |_, _, _, cx| {
                let rt_bg = rt_clear.clone();
                let engine = rt_bg.maintenance();
                let modal_guard = rt_bg.shell().enter_modal_dialog();
                cx.spawn(async move |this, cx| {
                    let _modal_guard = modal_guard;
                    let result = cx
                        .background_executor()
                        .spawn(async move { engine.clear_unprotected() })
                        .await;
                    let _ = this.update(cx, |view, cx| match result {
                        Ok(removed) => {
                            rt_bg.reconcile_paste_queue();
                            let msg = t!("settings.storage.clear_unpinned_msg", count = removed)
                                .into_owned();
                            view.refresh_tab_metrics(SettingsTab::StorageBackup);
                            rt_bg.shell().notify_ui(UiEvent::HistoryUpdated);
                            view.set_storage_feedback(msg, false, true, cx);
                        }
                        Err(err) => {
                            let msg = t!(
                                "settings.storage.clear_unpinned_err",
                                error = err.to_string()
                            )
                            .into_owned();
                            view.set_storage_feedback(msg, true, true, cx);
                        }
                    });
                })
                .detach();
            }),
        )
    }

    fn render_pending_eviction_pool_card(
        &self,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = ui_scale;
        let pending = self
            .ports
            .maintenance()
            .maintenance_status()
            .pending_eviction;
        let has_staged = pending.item_count > 0;

        let (badge_text, badge_bg, badge_fg) = if has_staged {
            (
                t!(
                    "settings.storage.eviction_pool_stats",
                    count = format_thousands_u64(pending.item_count),
                    size = format_storage_bytes(pending.total_bytes)
                )
                .into_owned(),
                palette.accent_amber_soft,
                palette.accent_amber_ink,
            )
        } else {
            (
                t!("settings.storage.eviction_pool_empty").into_owned(),
                palette.bg_surface,
                palette.text_tertiary,
            )
        };

        let rt_restore = self.ports.clone();
        let rt_purge = self.ports.clone();

        bento_subcard(
            10.0,
            12.0,
            8.0,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            s,
            palette,
        )
        .id("pending-eviction-pool-card")
        .debug_selector(|| "pending-eviction-pool-card".to_owned())
        .child(
            div()
                .w_full()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(spx(s, 8.0)))
                .child(title_subtitle_stack(
                    t!("settings.storage.eviction_pool_title").into_owned(),
                    Some(t!("settings.storage.eviction_pool_sub").into_owned()),
                    SettingsTitleStyle::Card,
                    false,
                    s,
                    palette,
                ))
                .child(
                    tone_badge(
                        badge_text,
                        badge_bg,
                        badge_fg,
                        SettingsTypography::BADGE_PX,
                        if has_staged {
                            bold_weight
                        } else {
                            FontWeight::MEDIUM
                        },
                        s,
                    )
                    .id("storage-eviction-pool-badge")
                    .debug_selector(|| "storage-eviction-pool-badge".to_owned())
                    .font_family(mono_font_family()),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(spx(s, 6.0)))
                .child(card_action_btn(
                    "storage-eviction-restore-all-btn",
                    &t!("settings.storage.eviction_restore_all_btn"),
                    26.0,
                    10.0,
                    9.5,
                    palette.accent_blue_soft,
                    palette.accent_blue,
                    bold_weight,
                    !has_staged,
                    false,
                    s,
                    cx.listener(move |this, _, _, cx| {
                        let engine = rt_restore.maintenance();
                        let rt_done = rt_restore.clone();
                        this.run_settings_background_job(
                            cx,
                            move || {
                                let restored = engine.restore_all_pending_eviction()?;
                                Ok::<usize, cbx_domain::ClipboardXError>(restored)
                            },
                            move |view, result, cx| {
                                view.refresh_tab_metrics(SettingsTab::StorageBackup);
                                rt_done.shell().notify_ui(UiEvent::HistoryUpdated);
                                let (msg, is_error) = format_eviction_restore_feedback(result);
                                view.set_storage_feedback(msg, is_error, false, cx);
                            },
                        );
                    }),
                ))
                .child(card_action_btn(
                    "storage-eviction-purge-now-btn",
                    &t!("settings.storage.eviction_purge_now_btn"),
                    26.0,
                    10.0,
                    9.5,
                    palette.accent_red_soft,
                    palette.accent_red,
                    FontWeight::MEDIUM,
                    !has_staged,
                    false,
                    s,
                    cx.listener(move |this, _, _, cx| {
                        let engine = rt_purge.maintenance();
                        let rt_done = rt_purge.clone();
                        this.run_settings_background_job(
                            cx,
                            move || {
                                let purged = engine.purge_pending_eviction_now()?;
                                match engine.reclaim_disk_space() {
                                    Ok(outcome) if outcome.wal_checkpoint_busy => {
                                        tracing::info!(
                                            "post-eviction-purge WAL truncation deferred due to active reader"
                                        );
                                    }
                                    Ok(_) => {}
                                    Err(err) => {
                                        tracing::warn!(
                                            error = %err,
                                            "post-eviction-purge disk reclaim failed"
                                        );
                                    }
                                }
                                Ok::<usize, cbx_domain::ClipboardXError>(purged)
                            },
                            move |view, result, cx| {
                                view.refresh_tab_metrics(SettingsTab::StorageBackup);
                                rt_done.shell().notify_ui(UiEvent::HistoryUpdated);
                                match result {
                                    Ok(purged) => {
                                        let msg = t!(
                                            "settings.storage.eviction_purged_msg",
                                            count = purged
                                        )
                                        .into_owned();
                                        view.set_storage_feedback(msg, false, false, cx);
                                    }
                                    Err(err) => {
                                        view.set_storage_feedback(err.to_string(), true, false, cx);
                                    }
                                }
                            },
                        );
                    }),
                )),
        )
        .into_any_element()
    }

    fn render_cbx_archive_card(
        &self,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = ui_scale;
        let argon2_badge = tone_badge(
            "Argon2id",
            palette.accent_blue_soft,
            palette.accent_blue,
            SettingsTypography::BADGE_PX,
            FontWeight::MEDIUM,
            s,
        )
        .into_any_element();

        let has_passphrase = !self.storage.cbx_pass_input.read(cx).value().is_empty();
        let export_label = if has_passphrase {
            t!("settings.storage.cbx_export")
        } else {
            t!("settings.storage.cbx_export_plain")
        };

        bento_subcard(
            10.0,
            12.0,
            8.0,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            s,
            palette,
        )
        .child(recessed_input_slot(
            "cbx-pass-shield",
            &self.storage.cbx_pass_input,
            27.0,
            SettingsTypography::CONTROL_LABEL_PX,
            false,
            Some(argon2_badge),
            s,
            palette,
        ))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(spx(s, 7.0)))
                .child(card_action_btn(
                    "settings-cbx-export",
                    &export_label,
                    27.0,
                    12.0,
                    10.0,
                    palette.accent_blue,
                    palette.accent_on_primary,
                    bold_weight,
                    false,
                    true,
                    s,
                    cx.listener(|this, _, _, cx| this.open_cbx_export_picker(cx)),
                ))
                .child(card_action_btn(
                    "settings-cbx-import",
                    &t!("settings.storage.cbx_import"),
                    27.0,
                    12.0,
                    10.0,
                    palette.bg_control_secondary,
                    palette.text_primary,
                    bold_weight,
                    false,
                    true,
                    s,
                    cx.listener(|this, _, _, cx| this.open_cbx_import_picker(cx)),
                )),
        )
        .into_any_element()
    }

    fn render_ditto_migration_card(
        &self,
        _cfg: &AppConfig,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = ui_scale;
        let detected_ditto = self.storage.cached_ditto_path.clone();
        let is_importing = self.storage.ditto_importing;

        let title = if detected_ditto.is_some() {
            t!("settings.storage.ditto_detected_title").into_owned()
        } else {
            t!("settings.storage.ditto_title").into_owned()
        };
        let subtitle = t!("settings.storage.ditto_short_sub");

        bento_subcard(
            SettingsTypography::CARD_PAD_Y,
            12.0,
            0.0,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            s,
            palette,
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(s, 8.0)))
                .child(title_subtitle_stack(
                    title,
                    Some(subtitle.into_owned()),
                    SettingsTitleStyle::Card,
                    false,
                    s,
                    palette,
                ))
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(spx(s, 5.0)))
                        .when(is_importing, |row| {
                            row.child(card_action_btn(
                                "settings-ditto-cancel-import",
                                &t!("settings.storage.ditto_import_cancel_btn"),
                                25.0,
                                8.0,
                                9.5,
                                palette.accent_red_soft,
                                palette.accent_red,
                                bold_weight,
                                false,
                                false,
                                s,
                                cx.listener(|this, _, _, cx| {
                                    this.cancel_ditto_import(cx);
                                }),
                            ))
                        })
                        .when_some(detected_ditto, |row, path| {
                            row.child(card_action_btn(
                                "settings-ditto-quick-import",
                                &t!("settings.storage.ditto_quick_short_btn"),
                                25.0,
                                9.0,
                                9.5,
                                palette.accent_green_soft,
                                palette.accent_green_ink,
                                bold_weight,
                                is_importing,
                                false,
                                s,
                                cx.listener(move |this, _, _, cx| {
                                    this.run_ditto_import(path.clone(), cx);
                                }),
                            ))
                        })
                        .child(card_action_btn(
                            "settings-ditto-choose-import",
                            &t!("settings.storage.ditto_choose_short_btn"),
                            25.0,
                            8.0,
                            9.5,
                            palette.bg_control_secondary,
                            palette.text_secondary,
                            FontWeight::MEDIUM,
                            is_importing,
                            false,
                            s,
                            cx.listener(move |this, _, _, cx| {
                                this.open_ditto_import_picker(cx);
                            }),
                        )),
                ),
        )
        .into_any_element()
    }
}

fn compute_storage_bar_ratios(usage: StorageBreakdown) -> (f32, f32, f32) {
    let total = usage.total_bytes().max(1) as f32;
    let db_ratio = (usage.db_bytes as f32 / total).clamp(0.08, 0.84);
    let blob_ratio = (usage.blobs_bytes as f32 / total).clamp(0.04, 0.84);
    let thumb_ratio = (usage.thumbs_bytes as f32 / total).clamp(0.04, 0.84);
    let sum_ratio = db_ratio + blob_ratio + thumb_ratio;
    (
        db_ratio / sum_ratio,
        blob_ratio / sum_ratio,
        thumb_ratio / sum_ratio,
    )
}

fn render_storage_usage_card(
    usage: StorageBreakdown,
    ui_scale: f32,
    palette: &ThemePalette,
) -> AnyElement {
    let s = ui_scale;
    let (db_pct, blob_pct, thumb_pct) = compute_storage_bar_ratios(usage);
    let segments: Vec<(f32, Hsla)> = [
        (
            usage.db_bytes > 0 || usage.total_bytes() == 0,
            db_pct,
            palette.accent_blue,
        ),
        (
            usage.blobs_bytes > 0 || usage.total_bytes() == 0,
            blob_pct,
            palette.accent_purple,
        ),
        (
            usage.thumbs_bytes > 0 || usage.total_bytes() == 0,
            thumb_pct,
            palette.accent_green,
        ),
    ]
    .into_iter()
    .filter(|(show, _, _)| *show)
    .map(|(_, pct, color)| (pct, color))
    .collect();

    let bar = div()
        .w_full()
        .h(px(spx(s, 9.0)))
        .flex()
        .items_center()
        .gap(px(spx(s, 3.0)))
        .children(segments.into_iter().map(|(pct, color)| {
            div()
                .w(gpui_kit::relative(pct))
                .min_w(px(spx(s, 8.0)))
                .h_full()
                .rounded(px(spx(s, 4.5)))
                .bg(color)
        }));

    bento_subcard(
        10.0,
        12.0,
        8.0,
        LayoutSpec::SETTINGS_CARD_RADIUS,
        s,
        palette,
    )
    .child(bar)
    .child(
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(spx(s, 14.0)))
            .child(storage_legend_dot(
                palette.accent_blue,
                &t!(
                    "settings.storage.legend_db",
                    size = format_storage_bytes(usage.db_bytes)
                ),
                s,
                palette,
            ))
            .child(storage_legend_dot(
                palette.accent_purple,
                &t!(
                    "settings.storage.legend_blobs",
                    size = format_storage_bytes(usage.blobs_bytes)
                ),
                s,
                palette,
            ))
            .child(storage_legend_dot(
                palette.accent_green,
                &t!(
                    "settings.storage.legend_thumbs",
                    size = format_storage_bytes(usage.thumbs_bytes)
                ),
                s,
                palette,
            )),
    )
    .into_any_element()
}

fn storage_legend_dot(
    color: Hsla,
    label: &str,
    ui_scale: f32,
    palette: &ThemePalette,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(spx(ui_scale, 5.0)))
        .child(
            div()
                .size(px(spx(ui_scale, 6.0)))
                .rounded(px(999.0))
                .bg(color),
        )
        .child(
            div()
                .text_size(px(spx(ui_scale, SettingsTypography::CONTROL_LABEL_PX)))
                .line_height(px(spx(ui_scale, SettingsTypography::CONTROL_LABEL_LH)))
                .text_color(palette.text_tertiary)
                .child(label.to_owned()),
        )
        .into_any_element()
}

pub(crate) fn format_prune_feedback_message(
    locale: Locale,
    removed_count: usize,
    remaining_count: u64,
    after_bytes: u64,
) -> String {
    let rem_str = format_thousands_u64(remaining_count);
    let size_str = format_storage_bytes(after_bytes);
    if removed_count > 0 {
        let removed_str = format_thousands_u64(removed_count as u64);
        match locale {
            Locale::ZhCn => format!(
                "已按策略清理 {removed_str} 条过期/超限记录（剩余 {rem_str} 条 · 当前占用 {size_str}）"
            ),
            Locale::EnUs => format!(
                "Pruned {removed_str} expired/excess items ({rem_str} remaining · {size_str} used)"
            ),
        }
    } else {
        match locale {
            Locale::ZhCn => format!(
                "检查完成：当前 {rem_str} 条记录均在保留策略内，无过期项需清理（{size_str}）"
            ),
            Locale::EnUs => format!(
                "Check complete: all {rem_str} items satisfy retention policy (0 expired · {size_str})"
            ),
        }
    }
}

pub(crate) fn format_reclaim_feedback_message(
    locale: Locale,
    before_bytes: u64,
    after_bytes: u64,
    wal_checkpoint_busy: bool,
) -> String {
    let freed = before_bytes.saturating_sub(after_bytes);
    let after_str = format_storage_bytes(after_bytes);
    if wal_checkpoint_busy {
        return match locale {
            Locale::ZhCn => format!(
                "空间回收部分完成：SQLite WAL 截断被活跃读事务阻塞，请稍后重试（当前总占用 {after_str}）"
            ),
            Locale::EnUs => format!(
                "Partial reclaim: SQLite WAL truncation was blocked by an active reader; retry shortly ({after_str} used)"
            ),
        };
    }
    if freed > 0 {
        let freed_str = format_storage_bytes(freed);
        match locale {
            Locale::ZhCn => {
                format!("空间回收完成：已释放 {freed_str} 数据库碎片（当前总占用 {after_str}）")
            }
            Locale::EnUs => {
                format!("VACUUM complete: reclaimed {freed_str} disk space ({after_str} used)")
            }
        }
    } else {
        match locale {
            Locale::ZhCn => format!(
                "空间回收完成：已完成 VACUUM 整理，当前数据库紧凑无额外碎片（总占用 {after_str}）"
            ),
            Locale::EnUs => {
                format!("VACUUM complete: database is already compact ({after_str} used)")
            }
        }
    }
}

pub(super) fn format_storage_bytes(bytes: u64) -> String {
    const GB_BYTES: u64 = 1024 * 1024 * 1024;
    if bytes >= GB_BYTES {
        format!("{:.1} GB", bytes as f64 / GB_BYTES as f64)
    } else {
        cbx_content::format_bytes(bytes)
    }
}

pub(super) fn format_thousands(n: u32) -> String {
    format_thousands_u64(u64::from(n))
}

fn format_thousands_u64(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn format_eviction_restore_feedback(
    result: Result<usize, cbx_domain::ClipboardXError>,
) -> (String, bool) {
    match result {
        Ok(restored) => (
            t!("settings.storage.eviction_restored_msg", count = restored).into_owned(),
            false,
        ),
        Err(err) => (err.to_string(), true),
    }
}

#[cfg(test)]
#[path = "storage_tests.rs"]
mod tests;
