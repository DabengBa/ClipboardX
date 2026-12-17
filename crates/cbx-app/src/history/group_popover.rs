//! Floating topbar group filter and management popover for [`HistoryPanel`].
//!
//! Supports filtering by group or `#tag`, inline creation independent of item selection,
//! inline group renaming with validation, and two-step inline deletion confirmation.

use cbx_model::{ClipboardXError, FilterTab, Group, GroupId, MAX_GROUP_NAME_CHARS, StorageError};
use cbx_shell_fsm::SearchFocusTrigger;
use cbx_ui_primitives::{KitIcon, ThemePalette, input_shield, inter_font_family, kit_icon, spx};
use gpui_kit::component::input::Input;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, FontWeight, Hsla, MouseButton, SharedString, Window, div,
    px,
};

use crate::focus_driver::focus_text_input;
use crate::platform_bridge::ui_weight_bold;

use super::HistoryPanel;
use super::shared_ui::dismissible_popover_backdrop;

/// Active sub-mode inside the floating topbar group filter & management popover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum GroupPopoverMode {
    #[default]
    Browse,
    Creating,
    Renaming(GroupId),
    ConfirmDelete(GroupId),
}

/// Self-contained UI state for the floating topbar group filter & management popover.
#[derive(Debug, Clone, Default)]
pub(crate) struct GroupPopoverState {
    pub open: bool,
    pub mode: GroupPopoverMode,
    pub error_message: Option<String>,
}

impl GroupPopoverState {
    pub(super) fn close(&mut self) {
        self.open = false;
        self.mode = GroupPopoverMode::Browse;
        self.error_message = None;
    }

    pub(super) fn is_text_editing(&self) -> bool {
        self.open
            && matches!(
                self.mode,
                GroupPopoverMode::Creating | GroupPopoverMode::Renaming(_)
            )
    }

    pub(super) fn is_interactive_submode(&self) -> bool {
        self.open && self.mode != GroupPopoverMode::Browse
    }
}

/// Client-side validation failure when creating or renaming a custom group in the popover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroupNameValidationError {
    Empty,
    Invalid,
    Duplicate,
}

/// Normalizes and validates a candidate group name against length, control-character, and
/// uniqueness constraints. When `editing_id` is `Some(id)`, keeping that group's current name
/// is allowed (idempotent save).
pub(crate) fn validate_group_popover_name(
    raw: &str,
    groups: &[Group],
    editing_id: Option<GroupId>,
) -> Result<String, GroupNameValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(GroupNameValidationError::Empty);
    }
    if trimmed.chars().any(char::is_control) || trimmed.chars().count() > MAX_GROUP_NAME_CHARS {
        return Err(GroupNameValidationError::Invalid);
    }
    if groups
        .iter()
        .any(|g| g.name == trimmed && Some(g.id) != editing_id)
    {
        return Err(GroupNameValidationError::Duplicate);
    }
    Ok(trimmed.to_owned())
}

fn localized_validation_error(err: GroupNameValidationError) -> String {
    match err {
        GroupNameValidationError::Empty => crate::t!("groups.empty_name_err").to_string(),
        GroupNameValidationError::Invalid => crate::t!("groups.invalid_name_err").to_string(),
        GroupNameValidationError::Duplicate => crate::t!("groups.duplicate_name_err").to_string(),
    }
}

impl HistoryPanel {
    pub(super) fn is_group_popover_open(&self) -> bool {
        self.group_popover.open
    }

    pub(super) fn is_group_popover_text_editing(&self) -> bool {
        self.group_popover.is_text_editing()
    }

    pub(super) fn is_group_popover_interactive_submode(&self) -> bool {
        self.group_popover.is_interactive_submode()
    }

    pub(super) fn close_group_popover(&mut self) {
        self.group_popover.close();
    }

    pub(super) fn close_group_popover_and_restore_focus(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let was_editing = self.group_popover.is_text_editing();
        self.group_popover.close();
        if was_editing {
            self.group_input.update(cx, |s, cx| {
                s.set_placeholder(
                    crate::t!("groups.create_placeholder").to_string(),
                    window,
                    cx,
                );
                s.set_value("", window, cx);
            });
            self.focus_for_trigger(SearchFocusTrigger::SubmodalDismissed, window, cx);
        }
        cx.notify();
    }

    pub(super) fn toggle_group_popover(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.group_popover.open {
            self.close_group_popover_and_restore_focus(window, cx);
        } else {
            self.close_transient_overlays_for_open();
            self.group_popover.open = true;
            self.group_popover.mode = GroupPopoverMode::Browse;
            self.group_popover.error_message = None;
            cx.notify();
        }
    }

    pub(super) fn begin_popover_group_create(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.group_popover.open = true;
        self.group_popover.mode = GroupPopoverMode::Creating;
        self.group_popover.error_message = None;
        self.group_input.update(cx, |s, cx| {
            s.set_placeholder(
                crate::t!("groups.create_inline_placeholder").to_string(),
                window,
                cx,
            );
            s.set_value("", window, cx);
        });
        focus_text_input(&self.group_input, None, window, cx);
        cx.notify();
    }

    pub(super) fn begin_popover_group_rename(
        &mut self,
        gid: GroupId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(current_name) = self
            .groups
            .iter()
            .find(|g| g.id == gid)
            .map(|g| g.name.clone())
        else {
            return;
        };
        self.group_popover.open = true;
        self.group_popover.mode = GroupPopoverMode::Renaming(gid);
        self.group_popover.error_message = None;
        self.group_input.update(cx, |s, cx| {
            s.set_placeholder(
                crate::t!("groups.rename_placeholder").to_string(),
                window,
                cx,
            );
            s.set_value(current_name, window, cx);
        });
        focus_text_input(&self.group_input, None, window, cx);
        cx.notify();
    }

    pub(super) fn begin_popover_group_delete_confirm(
        &mut self,
        gid: GroupId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.groups.iter().any(|g| g.id == gid) {
            return;
        }
        let was_editing = self.group_popover.is_text_editing();
        self.group_popover.open = true;
        self.group_popover.mode = GroupPopoverMode::ConfirmDelete(gid);
        self.group_popover.error_message = None;
        if was_editing {
            self.focus_for_trigger(SearchFocusTrigger::SubmodalDismissed, window, cx);
        }
        cx.notify();
    }

    pub(super) fn cancel_popover_group_mode(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let was_editing = self.group_popover.is_text_editing();
        self.group_popover.mode = GroupPopoverMode::Browse;
        self.group_popover.error_message = None;
        if was_editing {
            self.group_input.update(cx, |s, cx| {
                s.set_placeholder(
                    crate::t!("groups.create_placeholder").to_string(),
                    window,
                    cx,
                );
                s.set_value("", window, cx);
            });
            self.focus_for_trigger(SearchFocusTrigger::SubmodalDismissed, window, cx);
        }
        cx.notify();
    }

    pub(super) fn commit_popover_group_create(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let raw = self.group_input.read(cx).value().to_string();
        let name = match validate_group_popover_name(&raw, &self.groups, None) {
            Ok(valid) => valid,
            Err(err) => {
                self.group_popover.error_message = Some(localized_validation_error(err));
                focus_text_input(&self.group_input, None, window, cx);
                cx.notify();
                return;
            }
        };

        match self.runtime.engine.create_group(name.clone()) {
            Ok(_) => {
                self.group_popover.mode = GroupPopoverMode::Browse;
                self.group_popover.error_message = None;
                self.group_input.update(cx, |s, cx| {
                    s.set_placeholder(
                        crate::t!("groups.create_placeholder").to_string(),
                        window,
                        cx,
                    );
                    s.set_value("", window, cx);
                });
                self.focus_for_trigger(SearchFocusTrigger::SubmodalDismissed, window, cx);
                self.refresh_items(cx);
                self.show_toast(
                    crate::t!("groups.created_toast", name = name).to_string(),
                    cx,
                );
            }
            Err(err) => {
                tracing::warn!(error = %err, "popover create group failed");
                self.group_popover.error_message = Some(localized_validation_error(
                    GroupNameValidationError::Invalid,
                ));
                cx.notify();
            }
        }
    }

    pub(super) fn commit_popover_group_rename(
        &mut self,
        gid: GroupId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let raw = self.group_input.read(cx).value().to_string();
        let new_name = match validate_group_popover_name(&raw, &self.groups, Some(gid)) {
            Ok(valid) => valid,
            Err(err) => {
                self.group_popover.error_message = Some(localized_validation_error(err));
                focus_text_input(&self.group_input, None, window, cx);
                cx.notify();
                return;
            }
        };

        let unchanged = self
            .groups
            .iter()
            .any(|g| g.id == gid && g.name == new_name);
        if unchanged {
            self.cancel_popover_group_mode(window, cx);
            return;
        }

        match self.runtime.engine.rename_group(gid, new_name) {
            Ok(renamed) => {
                self.group_popover.mode = GroupPopoverMode::Browse;
                self.group_popover.error_message = None;
                self.group_input.update(cx, |s, cx| {
                    s.set_placeholder(
                        crate::t!("groups.create_placeholder").to_string(),
                        window,
                        cx,
                    );
                    s.set_value("", window, cx);
                });
                self.item_cache.clear();
                self.focus_for_trigger(SearchFocusTrigger::SubmodalDismissed, window, cx);
                self.refresh_items(cx);
                self.show_toast(
                    crate::t!("groups.renamed_toast", name = renamed).to_string(),
                    cx,
                );
            }
            Err(ClipboardXError::Storage(StorageError::Conflict(_))) => {
                self.group_popover.error_message = Some(localized_validation_error(
                    GroupNameValidationError::Duplicate,
                ));
                focus_text_input(&self.group_input, None, window, cx);
                cx.notify();
            }
            Err(err) => {
                tracing::warn!(error = %err, "popover rename group failed");
                self.group_popover.error_message = Some(localized_validation_error(
                    GroupNameValidationError::Invalid,
                ));
                cx.notify();
            }
        }
    }

    pub(super) fn confirm_popover_group_delete(
        &mut self,
        gid: GroupId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let deleted_name = self
            .groups
            .iter()
            .find(|g| g.id == gid)
            .map(|g| g.name.clone());
        self.group_popover.mode = GroupPopoverMode::Browse;
        self.group_popover.error_message = None;
        self.delete_custom_group(gid, cx);
        self.focus_for_trigger(SearchFocusTrigger::SubmodalDismissed, window, cx);
        if let Some(name) = deleted_name {
            self.show_toast(
                crate::t!("groups.deleted_toast", name = name).to_string(),
                cx,
            );
        }
    }

    /// Confirms an active inline group deletion prompt when `Enter` is pressed.
    pub(super) fn handle_popover_group_confirm_key(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if self.group_popover.open
            && let GroupPopoverMode::ConfirmDelete(gid) = self.group_popover.mode
        {
            self.confirm_popover_group_delete(gid, window, cx);
            return true;
        }
        false
    }

    /// Renders the zero-border floating group filter & management popover
    /// (`w=236 r=12 p=8 gap=3`) anchored below the dual-pane top toolbar group icon button.
    pub(super) fn render_group_popover_overlay(
        &self,
        slim_visual: bool,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        if !self.group_popover.open || slim_visual || self.active_tab == FilterTab::Accounts {
            return None;
        }

        let snap = self.runtime.render_snapshot();
        let all_clip_count = snap.clips.len();

        let dot_colors = [
            palette.accent_blue,
            palette.accent_purple,
            palette.accent_green,
            palette.accent_amber,
            palette.text_muted,
        ];

        let all_active = self.active_group.is_none();
        let mut card = div()
            .id("group-popover-card")
            .debug_selector(|| "group-popover-card".to_owned())
            .occlude()
            .absolute()
            .right(px(spx(ui_scale, 12.0)))
            .top(px(spx(ui_scale, 48.0)))
            .w(px(spx(ui_scale, 236.0)))
            .rounded(px(spx(ui_scale, 12.0)))
            .bg(palette.bg_window)
            .shadow(palette.popover_shadows())
            .p(px(spx(ui_scale, 8.0)))
            .flex()
            .flex_col()
            .gap(px(spx(ui_scale, 3.0)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .w_full()
                    .pt(px(spx(ui_scale, 2.0)))
                    .pb(px(spx(ui_scale, 4.0)))
                    .px(px(spx(ui_scale, 8.0)))
                    .text_size(px(spx(ui_scale, 10.0)))
                    .line_height(px(spx(ui_scale, 14.0)))
                    .font_weight(ui_weight_bold())
                    .text_color(palette.text_placeholder)
                    .child(crate::t!("topbar.group_filter_title").to_string()),
            )
            .child(group_popover_all_row(
                crate::t!("groups.all").to_string(),
                snap.total_clip_count.max(all_clip_count as u64).to_string(),
                palette.accent_blue,
                all_active,
                ui_scale,
                palette,
                cx.listener(|this, _, win, cx| {
                    this.active_group = None;
                    this.close_group_popover_and_restore_focus(win, cx);
                    this.refresh_items(cx);
                }),
            ));

        let mut scroll_list = div()
            .id("group-popover-scroll")
            .max_h(px(spx(ui_scale, 224.0)))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(spx(ui_scale, 3.0)));

        for (idx, g) in self.groups.iter().enumerate() {
            let gid = g.id;
            let dot_color = dot_colors[(idx + 1) % dot_colors.len()];
            let group_cnt = snap
                .clips
                .iter()
                .filter(|c| c.group_id == Some(gid))
                .count();

            let row_el = match self.group_popover.mode {
                GroupPopoverMode::Renaming(edit_gid) if edit_gid == gid => self
                    .render_inline_group_input_row(
                        SharedString::from(format!("group-pop-rename-row-{}", gid.0)),
                        SharedString::from(format!("group-pop-rename-save-{}", gid.0)),
                        SharedString::from(format!("group-pop-rename-cancel-{}", gid.0)),
                        dot_color,
                        ui_scale,
                        palette,
                        cx.listener(move |this, _, win, cx| {
                            this.commit_popover_group_rename(gid, win, cx);
                        }),
                        cx.listener(|this, _, win, cx| {
                            this.cancel_popover_group_mode(win, cx);
                        }),
                    ),
                GroupPopoverMode::ConfirmDelete(del_gid) if del_gid == gid => {
                    render_inline_delete_confirm_row(
                        gid,
                        &g.name,
                        ui_scale,
                        palette,
                        cx.listener(move |this, _, win, cx| {
                            this.confirm_popover_group_delete(gid, win, cx);
                        }),
                        cx.listener(|this, _, win, cx| {
                            this.cancel_popover_group_mode(win, cx);
                        }),
                    )
                }
                _ => render_custom_group_row(
                    gid,
                    g.name.clone(),
                    group_cnt.to_string(),
                    dot_color,
                    self.active_group == Some(gid),
                    ui_scale,
                    palette,
                    cx.listener(move |this, _, win, cx| {
                        this.active_group = Some(gid);
                        this.close_group_popover_and_restore_focus(win, cx);
                        this.refresh_items(cx);
                    }),
                    cx.listener(move |this, _, win, cx| {
                        this.begin_popover_group_rename(gid, win, cx);
                    }),
                    cx.listener(move |this, _, win, cx| {
                        this.begin_popover_group_delete_confirm(gid, win, cx);
                    }),
                ),
            };
            scroll_list = scroll_list.child(row_el);
        }

        if !self.groups.is_empty() {
            card = card.child(scroll_list);
        } else if self.group_popover.mode != GroupPopoverMode::Creating {
            card = card.child(
                div()
                    .w_full()
                    .px(px(spx(ui_scale, 8.0)))
                    .py(px(spx(ui_scale, 4.0)))
                    .text_size(px(spx(ui_scale, 10.0)))
                    .line_height(px(spx(ui_scale, 14.0)))
                    .text_color(palette.text_placeholder)
                    .child(crate::t!("groups.empty").to_string()),
            );
        }

        if let Some(tag_sec) =
            self.render_popover_tags_section(&snap.all_tags, ui_scale, palette, cx)
        {
            card = card.child(tag_sec);
        }

        if self.group_popover.mode == GroupPopoverMode::Creating {
            card = card.child(self.render_inline_group_input_row(
                "group-pop-create-row".into(),
                "group-pop-create-save".into(),
                "group-pop-create-cancel".into(),
                palette.accent_blue,
                ui_scale,
                palette,
                cx.listener(|this, _, win, cx| {
                    this.commit_popover_group_create(win, cx);
                }),
                cx.listener(|this, _, win, cx| {
                    this.cancel_popover_group_mode(win, cx);
                }),
            ));
        } else {
            card = card.child(
                div()
                    .id("group-pop-new")
                    .debug_selector(|| "group-pop-new".to_owned())
                    .cursor_pointer()
                    .w_full()
                    .h(px(spx(ui_scale, 27.0)))
                    .rounded(px(spx(ui_scale, 8.0)))
                    .hover(|s| s.bg(palette.bg_hover))
                    .px(px(spx(ui_scale, 8.0)))
                    .flex()
                    .items_center()
                    .text_size(px(spx(ui_scale, 11.0)))
                    .line_height(px(spx(ui_scale, 15.0)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.accent_blue)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.begin_popover_group_create(window, cx);
                    }))
                    .child(crate::t!("groups.new_btn").to_string()),
            );
        }

        Some(dismissible_popover_backdrop(
            "group-popover-backdrop",
            card,
            cx.listener(|this, _, win, cx| {
                this.close_group_popover_and_restore_focus(win, cx);
            }),
            cx.listener(|this, _, win, cx| {
                this.close_group_popover_and_restore_focus(win, cx);
            }),
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "renders shared inline group input row for both creation and renaming with save/cancel actions and optional error feedback"
    )]
    fn render_inline_group_input_row(
        &self,
        row_id: SharedString,
        save_id: SharedString,
        cancel_id: SharedString,
        dot_color: Hsla,
        ui_scale: f32,
        palette: &ThemePalette,
        on_save: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        on_cancel: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let save_sel = save_id.to_string();
        let cancel_sel = cancel_id.to_string();
        let err_msg = self.group_popover.error_message.clone();
        let mut container = div()
            .id(row_id)
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(spx(ui_scale, 3.0)))
            .child(
                div()
                    .w_full()
                    .h(px(spx(ui_scale, 28.0)))
                    .rounded(px(spx(ui_scale, 8.0)))
                    .bg(palette.bg_surface)
                    .pl(px(spx(ui_scale, 7.0)))
                    .pr(px(spx(ui_scale, 4.0)))
                    .flex()
                    .items_center()
                    .gap(px(spx(ui_scale, 4.0)))
                    .child(
                        div()
                            .size(px(spx(ui_scale, 6.0)))
                            .rounded(px(999.0))
                            .flex_shrink_0()
                            .bg(dot_color),
                    )
                    .child(
                        div().flex_1().min_w_0().child(input_shield(
                            "group-pop-input-shield",
                            Input::new(&self.group_input)
                                .appearance(false)
                                .bordered(false)
                                .focus_bordered(false)
                                .text_size(px(spx(ui_scale, 10.5)))
                                .into_any_element(),
                        )),
                    )
                    .child(
                        div()
                            .id(save_id)
                            .debug_selector(move || save_sel.clone())
                            .cursor_pointer()
                            .size(px(spx(ui_scale, 20.0)))
                            .rounded(px(spx(ui_scale, 5.0)))
                            .bg(palette.accent_blue)
                            .hover(|s| s.opacity(0.88))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(on_save)
                            .child(kit_icon(
                                KitIcon::Check,
                                spx(ui_scale, 11.5),
                                palette.accent_on_primary,
                            )),
                    )
                    .child(
                        div()
                            .id(cancel_id)
                            .debug_selector(move || cancel_sel.clone())
                            .cursor_pointer()
                            .size(px(spx(ui_scale, 20.0)))
                            .rounded(px(spx(ui_scale, 5.0)))
                            .hover(|s| s.bg(palette.bg_hover))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(on_cancel)
                            .child(kit_icon(
                                KitIcon::Close,
                                spx(ui_scale, 11.0),
                                palette.text_muted,
                            )),
                    ),
            );

        if let Some(msg) = err_msg {
            container = container.child(
                div()
                    .id("group-pop-error")
                    .debug_selector(|| "group-pop-error".to_owned())
                    .w_full()
                    .px(px(spx(ui_scale, 6.0)))
                    .text_size(px(spx(ui_scale, 9.5)))
                    .line_height(px(spx(ui_scale, 13.0)))
                    .text_color(palette.accent_red)
                    .child(msg),
            );
        }

        container.into_any_element()
    }
}

fn group_popover_all_row(
    label: String,
    count_text: String,
    dot_color: Hsla,
    active: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id("group-pop-all")
        .debug_selector(|| "group-pop-all".to_owned())
        .cursor_pointer()
        .w_full()
        .h(px(spx(ui_scale, 27.0)))
        .flex_shrink_0()
        .rounded(px(spx(ui_scale, 8.0)))
        .bg(if active {
            palette.accent_blue_soft
        } else {
            gpui_kit::transparent_black()
        })
        .hover(|s| if active { s } else { s.bg(palette.bg_hover) })
        .px(px(spx(ui_scale, 8.0)))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spx(ui_scale, 6.0)))
        .on_click(on_click)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 6.0)))
                .child(
                    div()
                        .size(px(spx(ui_scale, 6.0)))
                        .rounded(px(999.0))
                        .flex_shrink_0()
                        .bg(dot_color),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(spx(ui_scale, 11.0)))
                        .line_height(px(spx(ui_scale, 15.0)))
                        .font_weight(if active {
                            ui_weight_bold()
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if active {
                            palette.accent_blue
                        } else {
                            palette.text_primary
                        })
                        .truncate()
                        .child(label),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .font_family(inter_font_family())
                .text_size(px(spx(ui_scale, 10.0)))
                .line_height(px(spx(ui_scale, 13.0)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if active {
                    palette.accent_blue
                } else {
                    palette.text_placeholder
                })
                .child(count_text),
        )
        .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "custom group row wires selection, rename trigger, and delete trigger alongside visual tokens"
)]
fn render_custom_group_row(
    gid: GroupId,
    label: String,
    count_text: String,
    dot_color: Hsla,
    active: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    on_select: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_rename: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_delete: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let row_sel = format!("group-pop-{}", gid.0);
    let edit_sel = format!("group-pop-edit-{}", gid.0);
    let del_sel = format!("group-pop-delete-{}", gid.0);

    div()
        .id(SharedString::from(row_sel.clone()))
        .debug_selector(move || row_sel.clone())
        .cursor_pointer()
        .w_full()
        .h(px(spx(ui_scale, 27.0)))
        .flex_shrink_0()
        .rounded(px(spx(ui_scale, 8.0)))
        .bg(if active {
            palette.accent_blue_soft
        } else {
            gpui_kit::transparent_black()
        })
        .hover(|s| if active { s } else { s.bg(palette.bg_hover) })
        .pl(px(spx(ui_scale, 8.0)))
        .pr(px(spx(ui_scale, 4.0)))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spx(ui_scale, 4.0)))
        .on_click(on_select)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 6.0)))
                .child(
                    div()
                        .size(px(spx(ui_scale, 6.0)))
                        .rounded(px(999.0))
                        .flex_shrink_0()
                        .bg(dot_color),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(spx(ui_scale, 11.0)))
                        .line_height(px(spx(ui_scale, 15.0)))
                        .font_weight(if active {
                            ui_weight_bold()
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if active {
                            palette.accent_blue
                        } else {
                            palette.text_primary
                        })
                        .truncate()
                        .child(label),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 2.0)))
                .child(
                    div()
                        .pr(px(spx(ui_scale, 2.0)))
                        .font_family(inter_font_family())
                        .text_size(px(spx(ui_scale, 10.0)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if active {
                            palette.accent_blue
                        } else {
                            palette.text_placeholder
                        })
                        .child(count_text),
                )
                .child(
                    div()
                        .id(SharedString::from(edit_sel.clone()))
                        .debug_selector(move || edit_sel.clone())
                        .cursor_pointer()
                        .size(px(spx(ui_scale, 20.0)))
                        .rounded(px(spx(ui_scale, 5.0)))
                        .hover(|s| s.bg(palette.bg_surface))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(on_rename)
                        .child(kit_icon(
                            KitIcon::Pencil,
                            spx(ui_scale, 10.5),
                            palette.text_muted,
                        )),
                )
                .child(
                    div()
                        .id(SharedString::from(del_sel.clone()))
                        .debug_selector(move || del_sel.clone())
                        .cursor_pointer()
                        .size(px(spx(ui_scale, 20.0)))
                        .rounded(px(spx(ui_scale, 5.0)))
                        .hover(|s| s.bg(palette.accent_red_soft))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(on_delete)
                        .child(kit_icon(
                            KitIcon::Trash,
                            spx(ui_scale, 10.5),
                            palette.text_muted,
                        )),
                ),
        )
        .into_any_element()
}

fn render_inline_delete_confirm_row(
    gid: GroupId,
    group_name: &str,
    ui_scale: f32,
    palette: &ThemePalette,
    on_confirm: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_cancel: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let row_sel = format!("group-pop-delete-confirm-row-{}", gid.0);
    let confirm_sel = format!("group-pop-delete-confirm-{}", gid.0);
    let cancel_sel = format!("group-pop-delete-cancel-{}", gid.0);

    div()
        .id(SharedString::from(row_sel.clone()))
        .debug_selector(move || row_sel.clone())
        .w_full()
        .flex_shrink_0()
        .rounded(px(spx(ui_scale, 8.0)))
        .bg(palette.accent_red_soft)
        .px(px(spx(ui_scale, 8.0)))
        .py(px(spx(ui_scale, 6.0)))
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, 5.0)))
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(spx(ui_scale, 1.5)))
                .child(
                    div()
                        .text_size(px(spx(ui_scale, 10.5)))
                        .line_height(px(spx(ui_scale, 14.0)))
                        .font_weight(ui_weight_bold())
                        .text_color(palette.accent_red)
                        .truncate()
                        .child(
                            crate::t!("groups.delete_confirm_title", name = group_name).to_string(),
                        ),
                )
                .child(
                    div()
                        .text_size(px(spx(ui_scale, 9.5)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .text_color(palette.text_muted)
                        .child(crate::t!("groups.delete_confirm_hint").to_string()),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(spx(ui_scale, 5.0)))
                .child(
                    div()
                        .id(SharedString::from(cancel_sel.clone()))
                        .debug_selector(move || cancel_sel.clone())
                        .cursor_pointer()
                        .h(px(spx(ui_scale, 22.0)))
                        .px(px(spx(ui_scale, 8.0)))
                        .rounded(px(spx(ui_scale, 6.0)))
                        .bg(palette.bg_window)
                        .hover(|s| s.bg(palette.bg_hover))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(spx(ui_scale, 10.0)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_secondary)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(on_cancel)
                        .child(crate::t!("groups.cancel_btn").to_string()),
                )
                .child(
                    div()
                        .id(SharedString::from(confirm_sel.clone()))
                        .debug_selector(move || confirm_sel.clone())
                        .cursor_pointer()
                        .h(px(spx(ui_scale, 22.0)))
                        .px(px(spx(ui_scale, 9.0)))
                        .rounded(px(spx(ui_scale, 6.0)))
                        .bg(palette.accent_red)
                        .hover(|s| s.opacity(0.88))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(spx(ui_scale, 10.0)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .font_weight(ui_weight_bold())
                        .text_color(palette.accent_on_primary)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(on_confirm)
                        .child(crate::t!("groups.delete_confirm_btn").to_string()),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
impl HistoryPanel {
    pub(crate) fn test_open_group_popover(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.group_popover.open {
            self.toggle_group_popover(window, cx);
        }
    }

    pub(crate) fn test_begin_popover_group_create(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.begin_popover_group_create(window, cx);
    }

    pub(crate) fn test_begin_popover_group_rename(
        &mut self,
        gid: GroupId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.begin_popover_group_rename(gid, window, cx);
    }

    pub(crate) fn test_begin_popover_group_delete_confirm(
        &mut self,
        gid: GroupId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.begin_popover_group_delete_confirm(gid, window, cx);
    }

    pub(crate) fn test_set_group_input_text(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.group_input
            .update(cx, |s, cx| s.set_value(text.to_owned(), window, cx));
        cx.notify();
    }

    pub(crate) fn test_commit_group_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.commit_group_create(window, cx);
    }

    pub(crate) fn test_confirm_popover_group_delete(
        &mut self,
        gid: GroupId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.confirm_popover_group_delete(gid, window, cx);
    }

    pub(crate) fn test_group_popover_state(&self) -> (bool, GroupPopoverMode, Option<String>) {
        (
            self.group_popover.open,
            self.group_popover.mode,
            self.group_popover.error_message.clone(),
        )
    }

    pub(crate) fn test_groups(&self) -> Vec<Group> {
        self.groups.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_groups() -> Vec<Group> {
        vec![
            Group {
                id: GroupId(1),
                name: "Work".to_owned(),
                color: None,
                sort_order: 0,
                created_at_ms: 100,
            },
            Group {
                id: GroupId(2),
                name: "Personal".to_owned(),
                color: None,
                sort_order: 1,
                created_at_ms: 200,
            },
        ]
    }

    #[test]
    fn counterexample_group_popover_validation_rejects_empty_control_overlong_and_duplicates() {
        let groups = sample_groups();
        assert_eq!(
            validate_group_popover_name("   \t ", &groups, None),
            Err(GroupNameValidationError::Empty)
        );
        assert_eq!(
            validate_group_popover_name("Work\nInjected", &groups, None),
            Err(GroupNameValidationError::Invalid)
        );
        assert_eq!(
            validate_group_popover_name(&"a".repeat(MAX_GROUP_NAME_CHARS + 1), &groups, None),
            Err(GroupNameValidationError::Invalid)
        );
        assert_eq!(
            validate_group_popover_name("  Work  ", &groups, None),
            Err(GroupNameValidationError::Duplicate)
        );
        assert_eq!(
            validate_group_popover_name("Personal", &groups, Some(GroupId(1))),
            Err(GroupNameValidationError::Duplicate)
        );
        // Keeping the same name for the group being renamed is idempotent and allowed.
        assert_eq!(
            validate_group_popover_name("  Work  ", &groups, Some(GroupId(1))),
            Ok("Work".to_owned())
        );
        // Boundary length `MAX_GROUP_NAME_CHARS` succeeds cleanly.
        let exact = "组".repeat(MAX_GROUP_NAME_CHARS);
        assert_eq!(
            validate_group_popover_name(&exact, &groups, Some(GroupId(1))),
            Ok(exact)
        );
    }

    #[test]
    fn property_group_popover_state_transitions_keep_submodes_bounded_by_open_flag() {
        for mode in [
            GroupPopoverMode::Browse,
            GroupPopoverMode::Creating,
            GroupPopoverMode::Renaming(GroupId(1)),
            GroupPopoverMode::ConfirmDelete(GroupId(2)),
        ] {
            let mut st = GroupPopoverState {
                open: true,
                mode,
                error_message: Some("err".to_owned()),
            };
            assert_eq!(
                st.is_text_editing(),
                matches!(
                    mode,
                    GroupPopoverMode::Creating | GroupPopoverMode::Renaming(_)
                )
            );
            assert_eq!(
                st.is_interactive_submode(),
                mode != GroupPopoverMode::Browse
            );

            st.close();
            assert!(!st.open);
            assert_eq!(st.mode, GroupPopoverMode::Browse);
            assert!(st.error_message.is_none());
            assert!(!st.is_text_editing());
            assert!(!st.is_interactive_submode());
        }
    }
}
