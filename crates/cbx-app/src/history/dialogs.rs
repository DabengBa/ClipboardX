//! Zero-border floating modals for note/group editing and unpinned history clear confirmation,
//! plus the inline multi-line text/code content editor and PNG disk export dialog for [`HistoryPanel`].

use cbx_model::{
    ClipItemId, ClipKind, ClipboardPayload, DsRadius, DsType, GroupId, ShortcutAction, SmartSubtype,
};
use cbx_ui_primitives::{
    KeycapTone, KitIcon, ThemePalette, input_shield, keycap_pill, kit_icon, mono_font_family,
    reset_blind_drag_click_guard, settings_close_button, spx, textarea_shield,
    was_blind_drag_consumed,
};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, FontWeight, Hsla, MouseButton, SharedString, Window, div,
    px, relative,
};

use crate::focus_driver::{focus_text_input, focus_textarea};
use crate::platform_bridge::{primary_modifier_is_command, ui_weight_bold};

use super::shared_ui::{centered_modal_overlay, floating_modal_card, modal_action_btn};
use super::{HistoryPanel, PanelRequest, RowEntry};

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
                crate::t!("groups.create_placeholder").to_string(),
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
        if let Err(err) = self.runtime.engine.update_alias(id, text) {
            tracing::warn!(error = %err, "update alias failed");
        }
        let pending_group = self.group_input.read(cx).value().trim().to_owned();
        if !pending_group.is_empty()
            && let Ok(gid) = self.runtime.engine.create_group(pending_group)
        {
            let _ = self.runtime.engine.assign_group(id, Some(gid));
        }
        let pending_tags = self.tag_input.read(cx).value().trim().to_owned();
        if !pending_tags.is_empty() {
            self.tag_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            for part in pending_tags.split([',', '，', ' ', '\t']) {
                let clean = part.trim().trim_start_matches('#').trim();
                if !clean.is_empty() {
                    let _ = self.runtime.engine.add_item_tag(id, clean);
                }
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
        if let Err(err) = self.runtime.engine.assign_group(item_id, group_id) {
            tracing::warn!(error = %err, "assign group failed");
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
            && let Ok(gid) = self.runtime.engine.create_group(name)
        {
            self.group_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.assign_item_group(item_id, Some(gid), cx);
        }
    }

    pub(super) fn delete_custom_group(&mut self, gid: GroupId, cx: &mut Context<'_, Self>) {
        if self.runtime.engine.delete_group(gid).is_ok() {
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

        let engine = self.runtime.engine.clone();
        cx.spawn(async move |this, cx| {
            let removed = cx
                .background_executor()
                .spawn(async move { engine.clear_unpinned().unwrap_or(0) })
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.runtime.reconcile_paste_queue();
                panel.item_cache.clear();
                panel.refresh_items_with_scroll(cx, true);
                panel.show_toast(
                    crate::t!("settings.storage.clear_unpinned_msg", count = removed).to_string(),
                    cx,
                );
            });
        })
        .detach();
    }

    /// Opens the inline multi-line editor for editable text clip items.
    pub(super) fn begin_content_edit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.is_slim {
            self.toggle_compact(window, cx);
        }
        let target_id_opt = self
            .selected_item
            .as_ref()
            .map(|it| it.summary.id)
            .or_else(|| {
                let idx = self.active_index?;
                match self.rows.get(idx)? {
                    RowEntry::Clip(s) => Some(s.id),
                    RowEntry::Vault(_) => None,
                }
            });
        let Some(target_id) = target_id_opt else {
            return;
        };
        let item = self
            .selected_item
            .clone()
            .filter(|it| it.summary.id == target_id)
            .or_else(|| self.runtime.engine.load_cold_clip(target_id).ok());
        let Some(item) = item else {
            return;
        };
        if !matches!(item.summary.kind, ClipKind::Text | ClipKind::RichText) {
            self.open_note_and_group_editor(true, window, cx);
            return;
        }
        self.close_transient_overlays_for_open();
        self.confirm_clear_open = false;
        self.scoped_clear_ids = None;
        self.batch_group_modal_open = false;
        self.alias_editing_id = None;
        self.group_editing_id = None;
        self.content_editing_id = Some(item.summary.id);
        let initial = match self.runtime.engine.load_paste_payload(target_id, true) {
            Ok(ClipboardPayload::Text { plain }) | Ok(ClipboardPayload::RichText { plain, .. }) => {
                plain
            }
            _ => item.full_text,
        };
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
        let Some(source_id) = self.content_editing_id.take() else {
            return;
        };
        let next_text = self.content_input.read(cx).value().to_string();
        if next_text.trim().is_empty() {
            self.close_content_editor(window, cx);
            return;
        }

        let target_id = if as_new {
            let (alias, gid) = self
                .selected_item
                .as_ref()
                .map(|it| (it.summary.alias.clone(), it.summary.group_id))
                .unwrap_or_default();
            self.runtime.engine.create_text_item(next_text, alias, gid)
        } else {
            self.runtime
                .engine
                .set_derived_text(source_id, Some(next_text))
                .map(|()| source_id)
        };

        self.focus_for_trigger(
            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
            window,
            cx,
        );
        self.item_cache.clear();
        self.refresh_items(cx);

        if let Ok(saved_id) = target_id
            && paste_after
        {
            let _ = self.runtime.execute_paste(saved_id, false, false);
            (self.on_request)(PanelRequest::AfterPaste);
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
        if let Err(err) = self.runtime.engine.set_derived_text(id, None) {
            tracing::warn!(error = %err, item_id = id.0, "restore original content failed");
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
        self.show_toast(crate::t!("editor.restored_original_toast").to_string(), cx);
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
        self.runtime.open_in_external_editor(id);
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
            self.runtime.engine.load_paste_payload(id, false)
        else {
            return;
        };
        let default_dir = self.runtime.backup_dir();
        let suggested = format!("clipboardx-{}.png", id.0);
        let modal_guard = self.runtime.enter_modal_dialog();
        let rx = cx.prompt_for_new_path(&default_dir, Some(&suggested));
        cx.spawn(async move |this, cx| {
            let _modal_guard = modal_guard;
            if let Ok(Ok(Some(path))) = rx.await {
                if let Err(err) = std::fs::write(&path, &png_bytes) {
                    tracing::warn!(error = %err, "save PNG image failed");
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

        let mut group_chips = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(spx(ui_scale, 5.0)))
            .child(modal_group_chip(
                "group-chip-none".into(),
                crate::t!("groups.ungrouped").to_string(),
                current_gid.is_none(),
                ui_scale,
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.assign_item_group(target_item_id, None, cx);
                }),
            ));

        for g in &self.groups {
            let gid = g.id;
            group_chips = group_chips.child(
                modal_group_chip(
                    SharedString::from(format!("group-chip-{}", gid.0)),
                    g.name.clone(),
                    current_gid == Some(gid),
                    ui_scale,
                    palette,
                    cx.listener(move |this, _, _, cx| {
                        this.assign_item_group(target_item_id, Some(gid), cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.delete_custom_group(gid, cx);
                    }),
                ),
            );
        }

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
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spx(ui_scale, 6.0)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(spx(ui_scale, DsType::SUB_PX)))
                            .line_height(px(spx(ui_scale, DsType::SUB_LH)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_primary)
                            .child(crate::t!("organize.title").to_string()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(spx(ui_scale, 6.0)))
                            .child(keycap_pill(
                                group_badge,
                                KeycapTone::Default,
                                DsType::MICRO_PX,
                                ui_scale,
                                palette,
                            ))
                            .child(settings_close_button(
                                "note-group-close-btn",
                                ui_scale,
                                false,
                                palette,
                                cx.listener(|this, _, win, cx| {
                                    this.close_note_and_group_editor(win, cx);
                                }),
                            )),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .h(px(spx(ui_scale, 28.0)))
                    .rounded(px(spx(ui_scale, DsRadius::CONTROL)))
                    .bg(palette.bg_recessed)
                    .px(px(spx(ui_scale, 9.0)))
                    .flex()
                    .items_center()
                    .child(
                        div().flex_1().min_w_0().child(input_shield(
                            "alias-input-shield",
                            Input::new(&self.alias_input)
                                .appearance(false)
                                .bordered(false)
                                .focus_bordered(false)
                                .cleanable(true)
                                .text_size(px(spx(ui_scale, DsType::SUB_PX)))
                                .into_any_element(),
                        )),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .rounded(px(spx(ui_scale, DsRadius::ROW)))
                    .bg(palette.bg_surface)
                    .pt(px(spx(ui_scale, 6.0)))
                    .px(px(spx(ui_scale, 8.0)))
                    .pb(px(spx(ui_scale, 7.0)))
                    .flex()
                    .flex_col()
                    .gap(px(spx(ui_scale, 5.0)))
                    .child(
                        div()
                            .text_size(px(spx(ui_scale, DsType::MICRO_PX)))
                            .line_height(px(spx(ui_scale, DsType::MICRO_LH)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_placeholder)
                            .child(crate::t!("organize.group_label").to_string()),
                    )
                    .child(
                        div()
                            .id("group-chips-scroll")
                            .max_h(px(spx(ui_scale, 64.0)))
                            .overflow_y_scroll()
                            .child(group_chips),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(spx(ui_scale, 26.0)))
                            .rounded(px(spx(ui_scale, DsRadius::PILL)))
                            .bg(palette.bg_recessed)
                            .pl(px(spx(ui_scale, 8.0)))
                            .pr(px(spx(ui_scale, 4.0)))
                            .flex()
                            .items_center()
                            .gap(px(spx(ui_scale, 5.0)))
                            .child(
                                div().flex_1().min_w_0().child(input_shield(
                                    "group-input-shield",
                                    Input::new(&self.group_input)
                                        .appearance(false)
                                        .bordered(false)
                                        .focus_bordered(false)
                                        .text_size(px(spx(ui_scale, DsType::CAPTION_PX)))
                                        .into_any_element(),
                                )),
                            )
                            .child(editor_toolbar_pill(
                                "group-create-btn",
                                crate::t!("groups.new_btn").to_string(),
                                palette.bg_subcard,
                                palette.accent_blue_ink,
                                ui_scale,
                                cx.listener(|this, _, win, cx| {
                                    this.commit_group_create(win, cx);
                                }),
                            )),
                    ),
            )
            .child(self.render_modal_tag_editor_section(target_item_id, ui_scale, palette, cx))
            .child(
                div()
                    .w_full()
                    .h(px(spx(ui_scale, 26.0)))
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(spx(ui_scale, 6.0)))
                    .child(
                        div()
                            .id("alias-cancel-btn")
                            .debug_selector(|| "alias-cancel-btn".to_owned())
                            .cursor_pointer()
                            .h(px(spx(ui_scale, 26.0)))
                            .px(px(spx(ui_scale, 10.0)))
                            .rounded(px(spx(ui_scale, DsRadius::CONTROL)))
                            .bg(palette.bg_subcard)
                            .shadow(palette.segmented_pill_shadows())
                            .hover(|s| s.bg(palette.bg_hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(spx(ui_scale, DsType::SUB_PX)))
                            .line_height(px(spx(ui_scale, DsType::SUB_LH)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_secondary)
                            .on_mouse_down(MouseButton::Left, |_, _, _| {
                                reset_blind_drag_click_guard();
                            })
                            .on_click(cx.listener(|this, _, win, cx| {
                                if !was_blind_drag_consumed() {
                                    this.close_note_and_group_editor(win, cx);
                                }
                            }))
                            .child(crate::t!("vault.cancel_btn").to_string()),
                    )
                    .child(
                        div()
                            .id("alias-save-btn")
                            .debug_selector(|| "alias-save-btn".to_owned())
                            .cursor_pointer()
                            .h(px(spx(ui_scale, 26.0)))
                            .px(px(spx(ui_scale, 10.0)))
                            .rounded(px(spx(ui_scale, DsRadius::CONTROL)))
                            .bg(palette.accent_blue)
                            .hover(|s| s.opacity(0.9))
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(spx(ui_scale, 5.0)))
                            .text_size(px(spx(ui_scale, DsType::SUB_PX)))
                            .line_height(px(spx(ui_scale, DsType::SUB_LH)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.accent_on_primary)
                            .on_mouse_down(MouseButton::Left, |_, _, _| {
                                reset_blind_drag_click_guard();
                            })
                            .on_click(cx.listener(|this, _, win, cx| {
                                if !was_blind_drag_consumed() {
                                    this.commit_alias_edit(win, cx);
                                }
                            }))
                            .child(kit_icon(
                                KitIcon::Check,
                                spx(ui_scale, 12.0),
                                palette.accent_on_primary,
                            ))
                            .child(crate::t!("organize.save_btn").to_string()),
                    ),
            );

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
                crate::t!("multi_select.clear_scoped_title", count = scoped_ids.len()).to_string(),
                crate::t!("multi_select.clear_scoped_desc").to_string(),
            )
        } else {
            (
                crate::t!("organize.clear_unpinned_title").to_string(),
                crate::t!("organize.clear_unpinned_desc").to_string(),
            )
        };
        let cancel_str = crate::t!("organize.cancel_esc").to_string();
        let confirm_str = crate::t!("organize.confirm_clear_btn").to_string();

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
        let ui_scale = self.runtime.snapshot_config().ui_scale_factor();
        let current_val = self.content_input.read(cx).value();
        let line_count = current_val.lines().count().max(1);
        let char_count = current_val.chars().count();
        let editing_id = self.content_editing_id;
        let has_derived = editing_id.is_some_and(|eid| {
            self.selected_item
                .as_ref()
                .filter(|it| it.summary.id == eid)
                .is_some_and(|it| it.summary.has_derived_text())
                || self
                    .rows
                    .iter()
                    .any(|r| matches!(r, RowEntry::Clip(s) if s.id == eid && s.has_derived_text()))
        });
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
                                    .child(crate::t!("editor.title").to_string()),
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
                                        .child(crate::t!("editor.derived_badge").to_string()),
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
                                    crate::t!("editor.restore_original").to_string(),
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
                                    crate::t!("editor.open_external").to_string(),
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
                                crate::t!("editor.format").to_string(),
                                palette.bg_control_secondary,
                                palette.text_secondary,
                                ui_scale,
                                cx.listener(|this, _, win, cx| {
                                    this.format_content_editor(win, cx);
                                }),
                            ))
                            .child(editor_toolbar_pill(
                                "content-edit-trim-btn",
                                crate::t!("editor.trim").to_string(),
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
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(spx(ui_scale, 10.0)))
                            .line_height(px(spx(ui_scale, 13.0)))
                            .text_color(palette.accent_blue)
                            .child(
                                crate::t!("editor.status", lines = line_count, chars = char_count)
                                    .to_string(),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(spx(ui_scale, 10.0)))
                            .line_height(px(spx(ui_scale, 13.0)))
                            .text_color(palette.text_muted)
                            .child(crate::t!("editor.shortcut_hint").to_string()),
                    ),
            )
            .child(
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
                                crate::t!("vault.cancel_btn").to_string(),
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
                                crate::t!("preview.save_as_new").to_string(),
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
                                crate::t!("editor.save_in_place").to_string(),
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
                                crate::t!("preview.save_and_paste").to_string(),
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
                    ),
            )
            .into_any_element()
    }
}
