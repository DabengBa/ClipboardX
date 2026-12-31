//! Zero-border floating modals for note/group editing and unpinned history clear confirmation,
//! plus the inline multi-line text/code content editor and PNG disk export dialog for [`HistoryPanel`].

use cbx_domain::{
    ClipItemId, ClipKind, ClipboardPayload, DsRadius, DsType, GroupId, ShortcutAction, SmartSubtype,
};
use cbx_ui_primitives::{
    KitIcon, ThemePalette, kit_icon, mono_font_family, reset_blind_drag_click_guard, spx,
    textarea_shield, was_blind_drag_consumed,
};
use gpui_kit::component::input::Textarea;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, FontWeight, Hsla, MouseButton, SharedString, Window, div,
    px, relative,
};

use cbx_ui_core::focus_driver::{focus_text_input, focus_textarea};
use cbx_ui_core::platform_bridge::{primary_modifier_is_command, ui_weight_bold};

use super::shared_ui::{centered_modal_overlay, floating_modal_card, modal_action_btn};
use super::{HistoryPanel, PanelRequest, RowEntry};

fn localized_editor_shortcut_hint(locale: &str, primary_is_command: bool) -> String {
    let primary = if primary_is_command { "⌘" } else { "Ctrl+" };
    cbx_config::t!("editor.shortcut_hint", locale = locale, primary = primary).into_owned()
}

mod note_group_modal;

fn editor_toolbar_pill(
    id: &'static str,
    label: String,
    bg: Hsla,
    fg: Hsla,
    ui_scale: f32,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .cursor_pointer()
        .px(px(spx(ui_scale, 8.0)))
        .py(px(spx(ui_scale, 3.0)))
        .rounded(px(spx(ui_scale, 6.0)))
        .bg(bg)
        .hover(|s| s.opacity(0.86))
        .text_size(px(spx(ui_scale, 9.5)))
        .line_height(px(spx(ui_scale, 13.0)))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .on_mouse_down(MouseButton::Left, |_, _, _| {
            reset_blind_drag_click_guard();
        })
        .on_click(move |ev, win, cx| {
            if !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .child(label)
        .into_any_element()
}

fn modal_group_chip(
    id: SharedString,
    label: String,
    active: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let display = if active {
        format!("✓ {label}")
    } else {
        label
    };
    div()
        .id(id)
        .cursor_pointer()
        .px(px(spx(ui_scale, 6.0)))
        .py(px(spx(ui_scale, 2.0)))
        .rounded(px(spx(ui_scale, DsRadius::MICRO_BTN)))
        .bg(if active {
            palette.accent_blue_soft
        } else {
            palette.bg_subcard
        })
        .hover(|s| if active { s } else { s.bg(palette.bg_hover) })
        .text_size(px(spx(ui_scale, DsType::CAPTION_PX)))
        .line_height(px(spx(ui_scale, DsType::CAPTION_LH)))
        .font_weight(if active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active {
            palette.accent_blue_ink
        } else {
            palette.text_secondary
        })
        .on_mouse_down(MouseButton::Left, |_, _, _| reset_blind_drag_click_guard())
        .on_click(move |ev, win, cx| {
            if !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .child(display)
}

impl HistoryPanel {
    pub(super) fn begin_alias_edit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.open_note_and_group_editor(true, window, cx);
    }

    pub(super) fn begin_group_edit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.open_note_and_group_editor(false, window, cx);
    }

    /// Opens the floating note and group modal for the currently selected clip item.
    pub(super) fn open_note_and_group_editor(
        &mut self,
        focus_alias: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let resolved = self
            .selected_item
            .as_ref()
            .map(|it| (it.summary.id, it.summary.alias.clone()))
            .or_else(|| {
                let idx = self.active_index?;
                match self.rows.get(idx)? {
                    RowEntry::Clip(summary) => Some((summary.id, summary.alias.clone())),
                    RowEntry::Vault(_) => None,
                }
            });
        let Some((target_id, initial_alias)) = resolved else {
            return;
        };

        self.close_transient_overlays_for_open();
        self.confirm_clear_open = false;
        self.scoped_clear_ids = None;
        self.batch_group_modal_open = false;
        self.color_picker = None;
        self.content_editing_id = None;
        self.alias_editing_id = Some(target_id);
        self.group_editing_id = Some(target_id);
        self.alias_input
            .update(cx, |s, cx| s.set_value(initial_alias, window, cx));
        self.group_input.update(cx, |s, cx| {
            s.set_placeholder(
                cbx_config::t!("groups.create_placeholder").to_string(),
                window,
                cx,
            );
            s.set_value("", window, cx);
        });
        self.tag_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        if focus_alias {
            focus_text_input(&self.alias_input, None, window, cx);
        } else {
            focus_text_input(&self.group_input, None, window, cx);
        }
        cx.notify();
    }

    pub(super) fn close_note_and_group_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.alias_editing_id = None;
        self.group_editing_id = None;
        self.focus_for_trigger(
            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
            window,
            cx,
        );
        cx.notify();
    }

    pub(super) fn commit_alias_edit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(id) = self.alias_editing_id.or(self.group_editing_id) else {
            return;
        };
        let text = self.alias_input.read(cx).value().to_string();
        if let Err(err) = self.ports.commands().update_alias(id, text) {
            tracing::warn!(error = %err, "update alias failed");
            self.show_toast(
                cbx_config::t!("editor.save_failed_toast", error = err.to_string()).into_owned(),
                cx,
            );
            return;
        }
        let pending_group = self.group_input.read(cx).value().trim().to_owned();
        if !pending_group.is_empty() {
            match self.ports.commands().create_group(pending_group) {
                Ok(gid) => {
                    if let Err(err) = self.ports.commands().assign_group(id, Some(gid)) {
                        tracing::warn!(error = %err, "assign newly created group failed");
                        self.show_toast(
                            cbx_config::t!("editor.save_failed_toast", error = err.to_string())
                                .into_owned(),
                            cx,
                        );
                        self.item_cache.remove(&id);
                        self.refresh_items(cx);
                        return;
                    }
                    self.group_input
                        .update(cx, |s, cx| s.set_value("", window, cx));
                }
                Err(err) => {
                    tracing::warn!(error = %err, "create group from alias dialog failed");
                    self.show_toast(
                        cbx_config::t!("editor.save_failed_toast", error = err.to_string())
                            .into_owned(),
                        cx,
                    );
                    self.item_cache.remove(&id);
                    self.refresh_items(cx);
                    return;
                }
            }
        }
        let pending_tags = self.tag_input.read(cx).value().trim().to_owned();
        if !pending_tags.is_empty() {
            let clean_tags: Vec<String> = pending_tags
                .split([',', '，', ' ', '\t'])
                .map(|part| part.trim().trim_start_matches('#').trim())
                .filter(|clean| !clean.is_empty())
                .map(str::to_owned)
                .collect();
            if !clean_tags.is_empty() {
                if let Err(err) = self.ports.commands().add_item_tags(id, clean_tags) {
                    tracing::warn!(error = %err, "add tags from alias dialog failed");
                    self.show_toast(
                        cbx_config::t!("tags.add_failed_toast", error = err.to_string())
                            .into_owned(),
                        cx,
                    );
                    self.item_cache.remove(&id);
                    self.refresh_items(cx);
                    return;
                }
                self.tag_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
            }
        }
        self.alias_editing_id = None;
        self.group_editing_id = None;
        self.item_cache.remove(&id);
        self.focus_for_trigger(
            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
            window,
            cx,
        );
        self.refresh_items(cx);
    }

    pub(super) fn assign_item_group(
        &mut self,
        item_id: ClipItemId,
        group_id: Option<GroupId>,
        cx: &mut Context<'_, Self>,
    ) {
        if let Err(err) = self.ports.commands().assign_group(item_id, group_id) {
            tracing::warn!(error = %err, "assign group failed");
            self.show_toast(
                cbx_config::t!("editor.save_failed_toast", error = err.to_string()).into_owned(),
                cx,
            );
            return;
        }
        self.item_cache.remove(&item_id);
        self.refresh_items(cx);
    }

    pub(super) fn commit_group_create(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.group_popover.open {
            match self.group_popover.mode {
                super::group_popover::GroupPopoverMode::Creating => {
                    self.commit_popover_group_create(window, cx);
                    return;
                }
                super::group_popover::GroupPopoverMode::Renaming(gid) => {
                    self.commit_popover_group_rename(gid, window, cx);
                    return;
                }
                _ => {}
            }
        }
        if self.batch_group_modal_open {
            self.commit_batch_group_create(window, cx);
            return;
        }
        let Some(item_id) = self.group_editing_id.or(self.alias_editing_id) else {
            return;
        };
        let name = self.group_input.read(cx).value().trim().to_owned();
        if !name.is_empty()
            && let Ok(gid) = self.ports.commands().create_group(name)
        {
            self.group_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.assign_item_group(item_id, Some(gid), cx);
        }
    }

    pub(super) fn delete_custom_group(&mut self, gid: GroupId, cx: &mut Context<'_, Self>) {
        if self.ports.commands().delete_group(gid).is_ok() {
            if self.active_group == Some(gid) {
                self.active_group = None;
            }
            self.item_cache.clear();
            self.refresh_items(cx);
        }
    }

    pub(super) fn confirm_clear_unpinned_history(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.confirm_clear_open = false;
        if let Some(scoped_ids) = self.scoped_clear_ids.take() {
            self.execute_scoped_clear_unpinned(scoped_ids, window, cx);
            return;
        }
        self.multi_selection.clear();
        self.batch_manage_mode = false;
        self.focus_for_trigger(
            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
            window,
            cx,
        );
        cx.notify();

        let clear_unprotected = self.ports.clear_unprotected_fn();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { clear_unprotected() })
                .await;
            let _ = this.update(cx, |panel, cx| match result {
                Ok(removed) => {
                    panel.ports.paste().reconcile_paste_queue();
                    panel.item_cache.clear();
                    panel.refresh_items_with_scroll(cx, true);
                    panel.show_toast(
                        cbx_config::t!("settings.storage.clear_unpinned_msg", count = removed)
                            .to_string(),
                        cx,
                    );
                }
                Err(err) => {
                    panel.show_toast(
                        cbx_config::t!(
                            "settings.storage.clear_unpinned_err",
                            error = err.to_string()
                        )
                        .to_string(),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// Opens the inline multi-line editor for editable text clip items without blocking the UI
    /// thread on cold reads; hydrates off-thread on cache miss and verifies authorization and
    /// persisted item version before opening.
    pub(super) fn begin_content_edit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.is_slim {
            self.toggle_compact(window, cx);
        }
        let row_summary = self
            .active_index
            .and_then(|idx| self.rows.get(idx))
            .and_then(|row| match row {
                RowEntry::Clip(s) => Some((**s).clone()),
                RowEntry::Vault(_) => None,
            })
            .or_else(|| self.selected_item.as_ref().map(|it| it.summary.clone()));
        let Some(expected_summary) = row_summary else {
            return;
        };
        let target_id = expected_summary.id;
        let history = self.ports.query();
        let commands = self.ports.commands();
        let expected_epochs = history.live_epochs();
        if !history.authorize_clip_access(target_id, expected_epochs.0, expected_epochs.2) {
            self.item_cache.remove(&target_id);
            return;
        }
        if !matches!(expected_summary.kind, ClipKind::Text | ClipKind::RichText) {
            self.open_note_and_group_editor(true, window, cx);
            return;
        }

        // Hot-cache fast path: plain text items already hydrated in memory open immediately.
        let hot_item = self
            .selected_item
            .as_ref()
            .filter(|it| {
                self.selected_item_hydrated
                    && it.summary.id == target_id
                    && it.summary.same_persisted_state(&expected_summary)
            })
            .cloned()
            .or_else(|| {
                self.item_cache
                    .get(&target_id)
                    .filter(|(it, _)| it.summary.same_persisted_state(&expected_summary))
                    .map(|(it, _)| it.clone())
            });
        if let Some(item) = hot_item
            && item.summary.kind == ClipKind::Text
        {
            self.content_edit_load_gen = self.content_edit_load_gen.wrapping_add(1);
            self.content_edit_load_task = None;
            let initial = item.summary.derived_text.clone().unwrap_or(item.full_text);
            self.open_content_editor_with_initial_text(target_id, initial, window, cx);
            return;
        }

        // Off-thread cold-read path for unhydrated text or rich-text payload extraction.
        self.content_edit_load_gen = self.content_edit_load_gen.wrapping_add(1);
        let load_gen = self.content_edit_load_gen;
        self.content_edit_load_task = Some(cx.spawn_in(window, async move |weak, cx| {
            let outcome: Result<(cbx_domain::ClipItem, String), String> = cx
                .background_executor()
                .spawn(async move {
                    let item = history
                        .load_cold_clip(target_id)
                        .map_err(|err| err.to_string())?;
                    let initial = match commands.load_paste_payload(target_id, true) {
                        Ok(ClipboardPayload::Text { plain })
                        | Ok(ClipboardPayload::RichText { plain, .. }) => plain,
                        _ => item
                            .summary
                            .derived_text
                            .clone()
                            .unwrap_or_else(|| item.full_text.clone()),
                    };
                    Ok((item, initial))
                })
                .await;

            let _ = weak.update_in(cx, |panel, window, cx| {
                if panel.content_edit_load_gen != load_gen {
                    return;
                }
                panel.content_edit_load_task = None;
                let live_history = panel.ports.query();
                if !crate::async_preview::epochs_and_clip_still_authorized(
                    &live_history,
                    target_id,
                    expected_epochs,
                ) {
                    panel.item_cache.remove(&target_id);
                    return;
                }
                let still_matching = panel
                    .active_index
                    .and_then(|idx| panel.rows.get(idx))
                    .is_some_and(|row| {
                        matches!(
                            row,
                            RowEntry::Clip(s) if s.id == target_id && s.same_persisted_state(&expected_summary)
                        )
                    });
                if !still_matching {
                    return;
                }
                match outcome {
                    Ok((item, initial)) => {
                        if !item.summary.same_persisted_state(&expected_summary) {
                            return;
                        }
                        if !matches!(item.summary.kind, ClipKind::Text | ClipKind::RichText) {
                            panel.open_note_and_group_editor(true, window, cx);
                            return;
                        }
                        let prep = crate::preview::PreparedPreview::from_item(&item);
                        panel.item_cache.insert(target_id, (item, prep));
                        panel.open_content_editor_with_initial_text(target_id, initial, window, cx);
                    }
                    Err(err) => {
                        tracing::warn!(
                            item_id = target_id.0,
                            error = %err,
                            "off-thread load for inline content editor failed"
                        );
                        panel.show_toast(
                            cbx_config::t!("editor.save_failed_toast", error = err).into_owned(),
                            cx,
                        );
                        cx.notify();
                    }
                }
            });
        }));
    }

    fn open_content_editor_with_initial_text(
        &mut self,
        target_id: ClipItemId,
        initial: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_transient_overlays_for_open();
        self.confirm_clear_open = false;
        self.scoped_clear_ids = None;
        self.batch_group_modal_open = false;
        self.alias_editing_id = None;
        self.group_editing_id = None;
        self.content_editing_id = Some(target_id);
        self.content_input
            .update(cx, |s, cx| s.set_value(initial, window, cx));
        focus_textarea(&self.content_input, None, window, cx);
        cx.notify();
    }

    pub(super) fn format_content_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let raw = self.content_input.read(cx).value().to_string();
        let next = serde_json::from_str::<serde_json::Value>(raw.trim())
            .and_then(|v| serde_json::to_string_pretty(&v))
            .unwrap_or_else(|_| raw.replace("\r\n", "\n"));
        self.content_input
            .update(cx, |s, cx| s.set_value(next, window, cx));
        cx.notify();
    }

    pub(super) fn trim_content_editor(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let trimmed = self.content_input.read(cx).value().trim().to_owned();
        self.content_input
            .update(cx, |s, cx| s.set_value(trimmed, window, cx));
        cx.notify();
    }

    /// Saves the edited text content either in place via lossless `derived_text` or as a new entry,
    /// optionally pasting immediately.
    pub(super) fn save_content_edit(
        &mut self,
        as_new: bool,
        paste_after: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(source_id) = self.content_editing_id else {
            return;
        };
        let next_text = self.content_input.read(cx).value().to_string();
        if next_text.trim().is_empty() {
            self.close_content_editor(window, cx);
            return;
        }

        let saved_id = if as_new {
            let (alias, gid) = self
                .selected_item
                .as_ref()
                .map(|it| (it.summary.alias.clone(), it.summary.group_id))
                .unwrap_or_default();
            let (dataset_epoch, _, _) = self.ports.query().live_epochs();
            let cmd = cbx_domain::CreateTextCommand::new(next_text, alias, gid)
                .with_dataset_epoch(dataset_epoch);
            match self.ports.commands().execute_create_text(cmd) {
                cbx_domain::WriteOutcome::Committed { value: id, .. } => id,
                cbx_domain::WriteOutcome::CommittedProjectionPending {
                    value: id,
                    pending,
                    error,
                    ..
                } => {
                    tracing::warn!(
                        ?pending,
                        error = %error,
                        "create edited clip committed with pending projection refresh; rebuilding"
                    );
                    let rebuild = self.ports.rebuild_projections_fn();
                    cx.spawn(async move |weak, cx| {
                        let _ = cx
                            .background_executor()
                            .spawn(async move { rebuild() })
                            .await;
                        let _ = weak.update(cx, |panel, cx| panel.refresh_items(cx));
                    })
                    .detach();
                    id
                }
                cbx_domain::WriteOutcome::Rejected { reason, .. } => {
                    tracing::warn!(
                        reason = %reason.description(),
                        item_id = source_id.0,
                        "create edited clip rejected; preserving open editor"
                    );
                    self.show_toast(
                        cbx_config::t!("editor.save_failed_toast", error = reason.description())
                            .into_owned(),
                        cx,
                    );
                    return;
                }
                cbx_domain::WriteOutcome::NotCommitted { reason, .. } => {
                    tracing::warn!(
                        reason = %reason,
                        item_id = source_id.0,
                        "create edited clip rolled back; preserving open editor"
                    );
                    self.show_toast(
                        cbx_config::t!("editor.save_failed_toast", error = reason).into_owned(),
                        cx,
                    );
                    return;
                }
                cbx_domain::WriteOutcome::UnknownOutcome { reason, .. } => {
                    tracing::warn!(
                        reason = %reason,
                        item_id = source_id.0,
                        "create edited clip outcome unknown; refreshing view without replaying"
                    );
                    self.show_toast(
                        cbx_config::t!("editor.save_failed_toast", error = reason).into_owned(),
                        cx,
                    );
                    self.refresh_items(cx);
                    return;
                }
            }
        } else {
            match self
                .ports
                .commands()
                .set_derived_text(source_id, Some(next_text))
            {
                Ok(()) => source_id,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        item_id = source_id.0,
                        as_new,
                        "content edit save failed; preserving open editor"
                    );
                    self.show_toast(
                        cbx_config::t!("editor.save_failed_toast", error = err.to_string())
                            .into_owned(),
                        cx,
                    );
                    return;
                }
            }
        };

        self.content_editing_id = None;
        self.focus_for_trigger(
            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
            window,
            cx,
        );
        self.item_cache.clear();
        self.refresh_items(cx);

        if paste_after {
            match self.ports.paste().execute_paste(saved_id, false, false) {
                Ok(()) => (self.on_request)(PanelRequest::AfterPaste),
                Err(err) => {
                    tracing::warn!(error = %err, "paste after content edit failed");
                    self.show_toast(
                        cbx_config::t!("preview.copy_failed_toast", error = err.to_string())
                            .into_owned(),
                        cx,
                    );
                }
            }
        }
    }

    /// Clears any lossless `derived_text` override on `id`, restoring the initial canonical
    /// and platform-native multi-format streams intact.
    pub(super) fn restore_original_content(
        &mut self,
        id: ClipItemId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Err(err) = self.ports.commands().set_derived_text(id, None) {
            tracing::warn!(error = %err, item_id = id.0, "restore original content failed");
            self.show_toast(
                cbx_config::t!("editor.save_failed_toast", error = err.to_string()).into_owned(),
                cx,
            );
            return;
        }
        if self.content_editing_id == Some(id) {
            self.content_editing_id = None;
            self.focus_for_trigger(
                cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
                window,
                cx,
            );
        }
        self.item_cache.remove(&id);
        self.refresh_items(cx);
        self.show_toast(
            cbx_config::t!("editor.restored_original_toast").to_string(),
            cx,
        );
    }

    /// Closes the inline content editor if currently editing `id` and opens the external editor.
    pub(super) fn open_clip_in_external_editor(
        &mut self,
        id: ClipItemId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.content_editing_id == Some(id) {
            self.close_content_editor(window, cx);
        }
        self.ports.shell().open_in_external_editor(id);
    }

    pub(super) fn close_content_editor(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.content_editing_id = None;
        self.focus_for_trigger(
            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
            window,
            cx,
        );
        cx.notify();
    }

    pub(super) fn save_image_to_disk(&mut self, id: ClipItemId, cx: &mut Context<'_, Self>) {
        let Ok(ClipboardPayload::Image { png_bytes, .. }) =
            self.ports.commands().load_paste_payload(id, false)
        else {
            return;
        };
        let default_dir = self.ports.backup_dir();
        let suggested = format!("clipboardx-{}.png", id.0);
        let modal_guard = self.ports.shell().enter_modal_dialog();
        let rx = cx.prompt_for_new_path(&default_dir, Some(&suggested));
        cx.spawn(async move |this, cx| {
            let _modal_guard = modal_guard;
            if let Ok(Ok(Some(path))) = rx.await {
                if let Err(err) = cbx_config::write_bytes_atomic(&path, &png_bytes) {
                    tracing::warn!(error = %err, "save PNG image failed");
                    let _ = this.update(cx, |panel, cx| {
                        panel.show_toast(
                            cbx_config::t!(
                                "preview.save_png_failed_toast",
                                error = err.to_string()
                            )
                            .into_owned(),
                            cx,
                        );
                    });
                    return;
                }
                let _ = this.update(cx, |panel, cx| {
                    panel.record_copied_feedback("top-img-save-chip".to_owned(), cx);
                });
            }
        })
        .detach();
    }

    /// Renders the zero-border floating Note, Group & #Tags organize popover
    /// (`r=12 bg_window p=[10,12] gap=8`) with zero dark backdrop scrim.
    pub(super) fn render_note_and_group_modal(
        &self,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let target_item_id = self.alias_editing_id.or(self.group_editing_id)?;

        let current_gid = self
            .selected_item
            .as_ref()
            .filter(|it| it.summary.id == target_item_id)
            .and_then(|it| it.summary.group_id)
            .or_else(|| {
                self.rows.iter().find_map(|r| match r {
                    RowEntry::Clip(s) if s.id == target_item_id => s.group_id,
                    _ => None,
                })
            });

        let group_badge = ShortcutAction::MoveToGroup.menu_badge(primary_modifier_is_command());
        let group_chips =
            self.render_organize_group_chips(current_gid, target_item_id, ui_scale, palette, cx);
        let header = self.render_organize_modal_header(group_badge, ui_scale, palette, cx);
        let alias_input = self.render_organize_alias_input(ui_scale, palette);
        let group_section = self.render_organize_group_section(group_chips, ui_scale, palette, cx);
        let tag_section =
            self.render_modal_tag_editor_section(target_item_id, ui_scale, palette, cx);
        let footer = self.render_organize_modal_footer(ui_scale, palette, cx);

        let card = div()
            .id("note-group-modal-card")
            .debug_selector(|| "note-group-modal-card".to_owned())
            .occlude()
            .w(px(spx(ui_scale, 312.0)))
            .max_w_full()
            .rounded(px(spx(ui_scale, DsRadius::PANEL)))
            .bg(palette.bg_window)
            .shadow(palette.popover_shadows())
            .py(px(spx(ui_scale, 10.0)))
            .px(px(spx(ui_scale, 12.0)))
            .flex()
            .flex_col()
            .gap(px(spx(ui_scale, 8.0)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(header)
            .child(alias_input)
            .child(group_section)
            .child(tag_section)
            .child(footer);

        Some(centered_modal_overlay(
            "note-group-modal-backdrop",
            8.0,
            card,
            ui_scale,
            cx.listener(|this, _, win, cx| {
                this.close_note_and_group_editor(win, cx);
            }),
        ))
    }

    fn dismiss_confirm_clear_modal(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.confirm_clear_open = false;
        self.scoped_clear_ids = None;
        self.focus_for_trigger(
            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
            window,
            cx,
        );
        cx.notify();
    }

    /// Renders the zero-border floating confirmation modal for clearing unpinned history
    /// (`w=404 r=14 bg_window p=[14,16] gap=9`) with zero dark backdrop scrim.
    pub(super) fn render_confirm_clear_modal(
        &self,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        if !self.confirm_clear_open {
            return None;
        }
        let (title_str, desc_str) = if let Some(scoped_ids) = self.scoped_clear_ids.as_ref() {
            (
                cbx_config::t!("multi_select.clear_scoped_title", count = scoped_ids.len())
                    .to_string(),
                cbx_config::t!("multi_select.clear_scoped_desc").to_string(),
            )
        } else {
            (
                cbx_config::t!("organize.clear_unpinned_title").to_string(),
                cbx_config::t!("organize.clear_unpinned_desc").to_string(),
            )
        };
        let cancel_str = cbx_config::t!("organize.cancel_esc").to_string();
        let confirm_str = cbx_config::t!("organize.confirm_clear_btn").to_string();

        let card = floating_modal_card(
            "confirm-clear-modal-card",
            404.0,
            14.0,
            16.0,
            9.0,
            ui_scale,
            palette,
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 10.0)))
                .child(
                    div()
                        .size(px(spx(ui_scale, 28.0)))
                        .rounded(px(spx(ui_scale, 8.0)))
                        .bg(palette.accent_red_soft)
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(kit_icon(
                            KitIcon::Trash,
                            spx(ui_scale, 14.0),
                            palette.accent_red,
                        )),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(spx(ui_scale, 13.0)))
                        .line_height(px(spx(ui_scale, 18.0)))
                        .font_weight(ui_weight_bold())
                        .text_color(palette.text_primary)
                        .child(title_str),
                ),
        )
        .child(
            div()
                .w_full()
                .text_size(px(spx(ui_scale, 10.5)))
                .line_height(px(spx(ui_scale, 16.0)))
                .text_color(palette.text_muted)
                .child(desc_str),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(spx(ui_scale, 7.0)))
                .child(modal_action_btn(
                    "confirm-clear-cancel-btn",
                    cancel_str,
                    27.0,
                    12.0,
                    10.5,
                    palette.bg_surface,
                    palette.text_secondary,
                    FontWeight::MEDIUM,
                    ui_scale,
                    cx.listener(|this, _, win, cx| this.dismiss_confirm_clear_modal(win, cx)),
                ))
                .child(modal_action_btn(
                    "confirm-clear-submit-btn",
                    confirm_str,
                    27.0,
                    13.0,
                    10.5,
                    palette.accent_red,
                    palette.accent_on_primary,
                    ui_weight_bold(),
                    ui_scale,
                    cx.listener(|this, _, win, cx| {
                        this.confirm_clear_unpinned_history(win, cx);
                    }),
                )),
        );

        Some(centered_modal_overlay(
            "confirm-clear-modal-backdrop",
            12.0,
            card,
            ui_scale,
            cx.listener(|this, _, win, cx| this.dismiss_confirm_clear_modal(win, cx)),
        ))
    }

    /// Renders the inline multi-line text/code content editor inside the right-pane preview surface.
    pub(super) fn render_content_editor_card(
        &self,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let ui_scale = self.ports.config().snapshot_config().ui_scale_factor();
        let current_val = self.content_input.read(cx).value();
        let line_count = current_val.lines().count().max(1);
        let char_count = current_val.chars().count();
        let editing_id = self.content_editing_id;
        let has_derived = self.content_editor_has_derived(editing_id);
        let (kind_badge, badge_bg, badge_fg) = self
            .selected_item
            .as_ref()
            .map(|it| match it.summary.subtype {
                SmartSubtype::Json => ("JSON", palette.accent_green_soft, palette.accent_green_ink),
                SmartSubtype::Code => ("CODE", palette.accent_purple_soft, palette.accent_purple),
                SmartSubtype::Url => ("URL", palette.accent_blue_soft, palette.accent_blue),
                _ => ("TEXT", palette.bg_control_secondary, palette.text_secondary),
            })
            .unwrap_or(("TEXT", palette.bg_control_secondary, palette.text_secondary));

        div()
            .size_full()
            .rounded(px(spx(ui_scale, 12.0)))
            .bg(palette.bg_surface)
            .pt(px(spx(ui_scale, 12.0)))
            .px(px(spx(ui_scale, 14.0)))
            .pb(px(spx(ui_scale, 12.0)))
            .flex()
            .flex_col()
            .gap(px(spx(ui_scale, 9.0)))
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spx(ui_scale, 6.0)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spx(ui_scale, 6.0)))
                            .child(
                                div()
                                    .size(px(spx(ui_scale, 7.0)))
                                    .rounded(px(999.0))
                                    .bg(palette.accent_blue),
                            )
                            .child(
                                div()
                                    .text_size(px(spx(ui_scale, 12.5)))
                                    .line_height(px(spx(ui_scale, 16.0)))
                                    .font_weight(ui_weight_bold())
                                    .text_color(palette.text_primary)
                                    .child(cbx_config::t!("editor.title").to_string()),
                            )
                            .child(
                                div()
                                    .px(px(spx(ui_scale, 6.0)))
                                    .py(px(spx(ui_scale, 2.0)))
                                    .rounded(px(spx(ui_scale, 5.0)))
                                    .bg(badge_bg)
                                    .font_family(mono_font_family())
                                    .text_size(px(spx(ui_scale, 9.0)))
                                    .line_height(px(spx(ui_scale, 12.0)))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(badge_fg)
                                    .child(kind_badge),
                            )
                            .when(has_derived, |el| {
                                el.child(
                                    div()
                                        .px(px(spx(ui_scale, 6.0)))
                                        .py(px(spx(ui_scale, 2.0)))
                                        .rounded(px(spx(ui_scale, 5.0)))
                                        .bg(palette.accent_amber_soft)
                                        .text_size(px(spx(ui_scale, 9.0)))
                                        .line_height(px(spx(ui_scale, 12.0)))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(palette.accent_amber_ink)
                                        .child(cbx_config::t!("editor.derived_badge").to_string()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spx(ui_scale, 5.0)))
                            .when_some(editing_id.filter(|_| has_derived), |el, eid| {
                                el.child(editor_toolbar_pill(
                                    "content-edit-restore-btn",
                                    cbx_config::t!("editor.restore_original").to_string(),
                                    palette.accent_amber_soft,
                                    palette.accent_amber_ink,
                                    ui_scale,
                                    cx.listener(move |this, _, win, cx| {
                                        this.restore_original_content(eid, win, cx);
                                    }),
                                ))
                            })
                            .when_some(editing_id, |el, eid| {
                                el.child(editor_toolbar_pill(
                                    "content-edit-external-btn",
                                    cbx_config::t!("editor.open_external").to_string(),
                                    palette.bg_control_secondary,
                                    palette.text_secondary,
                                    ui_scale,
                                    cx.listener(move |this, _, win, cx| {
                                        this.open_clip_in_external_editor(eid, win, cx);
                                    }),
                                ))
                            })
                            .child(editor_toolbar_pill(
                                "content-edit-format-btn",
                                cbx_config::t!("editor.format").to_string(),
                                palette.bg_control_secondary,
                                palette.text_secondary,
                                ui_scale,
                                cx.listener(|this, _, win, cx| {
                                    this.format_content_editor(win, cx);
                                }),
                            ))
                            .child(editor_toolbar_pill(
                                "content-edit-trim-btn",
                                cbx_config::t!("editor.trim").to_string(),
                                palette.bg_control_secondary,
                                palette.text_secondary,
                                ui_scale,
                                cx.listener(|this, _, win, cx| {
                                    this.trim_content_editor(win, cx);
                                }),
                            )),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .rounded(px(spx(ui_scale, 10.0)))
                    .bg(palette.bg_subcard)
                    .overflow_hidden()
                    .px(px(spx(ui_scale, 10.0)))
                    .py(px(spx(ui_scale, 8.0)))
                    .child(textarea_shield(
                        "content-editor-shield",
                        Textarea::new(&self.content_input)
                            .appearance(false)
                            .bordered(false)
                            .h(relative(1.0))
                            .p_0()
                            .font_family(mono_font_family())
                            .text_size(px(spx(ui_scale, 11.5)))
                            .line_height(px(spx(ui_scale, 17.5)))
                            .text_color(palette.text_primary)
                            .into_any_element(),
                    )),
            )
            .child(
                div()
                    .w_full()
                    .px(px(spx(ui_scale, 2.0)))
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_x(px(spx(ui_scale, 8.0)))
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(spx(ui_scale, 10.0)))
                            .line_height(px(spx(ui_scale, 13.0)))
                            .text_color(palette.accent_blue)
                            .child(
                                cbx_config::t!(
                                    "editor.status",
                                    lines = line_count,
                                    chars = char_count
                                )
                                .to_string(),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(spx(ui_scale, 10.0)))
                            .line_height(px(spx(ui_scale, 13.0)))
                            .text_color(palette.text_muted)
                            .child(localized_editor_shortcut_hint(
                                cbx_config::i18n::current_locale(),
                                primary_modifier_is_command(),
                            )),
                    ),
            )
            .child(self.render_content_editor_actions(palette, ui_scale, cx))
            .into_any_element()
    }

    fn content_editor_has_derived(&self, editing_id: Option<ClipItemId>) -> bool {
        editing_id.is_some_and(|eid| {
            self.selected_item
                .as_ref()
                .filter(|it| it.summary.id == eid)
                .is_some_and(|it| it.summary.has_derived_text())
                || self
                    .rows
                    .iter()
                    .any(|r| matches!(r, RowEntry::Clip(s) if s.id == eid && s.has_derived_text()))
        })
    }

    fn render_content_editor_actions(
        &self,
        palette: &ThemePalette,
        ui_scale: f32,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(spx(ui_scale, 6.0)))
                    .child(modal_action_btn(
                        "content-edit-cancel",
                        cbx_config::t!("vault.cancel_btn").to_string(),
                        30.0,
                        11.0,
                        10.5,
                        palette.bg_control_secondary,
                        palette.text_secondary,
                        FontWeight::MEDIUM,
                        ui_scale,
                        cx.listener(|this, _, win, cx| {
                            this.close_content_editor(win, cx);
                        }),
                    ))
                    .child(modal_action_btn(
                        "content-edit-save-new",
                        cbx_config::t!("preview.save_as_new").to_string(),
                        30.0,
                        11.0,
                        10.5,
                        palette.bg_control_secondary,
                        palette.text_secondary,
                        FontWeight::MEDIUM,
                        ui_scale,
                        cx.listener(|this, _, win, cx| {
                            this.save_content_edit(true, false, win, cx);
                        }),
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(spx(ui_scale, 6.0)))
                    .child(modal_action_btn(
                        "content-edit-save-in-place",
                        cbx_config::t!("editor.save_in_place").to_string(),
                        30.0,
                        12.0,
                        10.5,
                        palette.accent_blue_soft,
                        palette.accent_blue,
                        ui_weight_bold(),
                        ui_scale,
                        cx.listener(|this, _, win, cx| {
                            this.save_content_edit(false, false, win, cx);
                        }),
                    ))
                    .child(modal_action_btn(
                        "content-edit-save-paste",
                        cbx_config::t!("preview.save_and_paste").to_string(),
                        30.0,
                        13.0,
                        11.0,
                        palette.accent_blue,
                        palette.accent_on_primary,
                        ui_weight_bold(),
                        ui_scale,
                        cx.listener(|this, _, win, cx| {
                            this.save_content_edit(false, true, win, cx);
                        }),
                    )),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_shortcut_hint_names_save_and_save_with_paste_in_both_locales() {
        for (locale, save, paste) in [
            ("zh-CN", "保存", "保存并粘贴"),
            ("en-US", "Save", "Save and paste"),
        ] {
            for (cmd, primary) in [(false, "Ctrl+"), (true, "⌘")] {
                let hint = localized_editor_shortcut_hint(locale, cmd);
                assert!(hint.contains("Esc"));
                assert!(hint.contains(&format!("{primary}Enter {save}")));
                assert!(!hint.contains(&format!("{primary}Enter {paste}")));
                assert!(hint.contains(&format!("{primary}Shift+Enter {paste}")));
            }
        }
    }
}
