//! Multi-tag (`#tag`) row pills, quick filter chip strip, group-popover tag shortcuts,
//! and interactive tag assignment editor inside the Note, Group & #Tags floating modal.

use std::rc::Rc;

use cbx_model::{ClipItemId, TagSummary};
use cbx_ui_primitives::{
    ThemePalette, input_shield, inter_font_family, is_blind_dragging, reset_blind_drag_click_guard,
    spx, was_blind_drag_consumed,
};
use gpui_kit::component::input::Input;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, FontWeight, MouseButton, SharedString, Window, div, px};

#[cfg(test)]
use crate::focus_driver::focus_text_input;
use crate::platform_bridge::ui_weight_bold;

use super::{HistoryPanel, INITIAL_FETCH_LIMIT, RowEntry};

/// Click callback invoked when a `#tag` pill on a history row is clicked.
pub(super) type RowTagClickCb = Rc<dyn Fn(String, &mut Window, &mut App)>;

fn clean_tag_token(raw: &str) -> &str {
    raw.trim().trim_start_matches('#').trim()
}

/// Checks whether `query` currently contains an exact `tag:<name>` filter token (case-insensitive).
pub(crate) fn query_has_exact_tag(query: &str, tag: &str) -> bool {
    let clean = clean_tag_token(tag);
    if clean.is_empty() {
        return false;
    }
    let target = format!("tag:{clean}");
    query
        .split_whitespace()
        .any(|tok| tok.eq_ignore_ascii_case(&target))
}

/// Checks whether `query` contains any `tag:` filter token.
pub(crate) fn query_has_any_tag(query: &str) -> bool {
    query.split_whitespace().any(|tok| {
        tok.len() > 4
            && tok
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("tag:"))
    })
}

/// Toggles `tag:<name>` inside `query`: removes matching `tag:<name>` tokens if already active,
/// otherwise appends `tag:<name>` while preserving all other query terms.
pub(crate) fn toggle_tag_in_search_query(query: &str, tag: &str) -> String {
    let clean = clean_tag_token(tag);
    if clean.is_empty() {
        return query.trim().to_owned();
    }
    let needle = format!("tag:{clean}");
    let mut kept = Vec::new();
    let mut removed = false;
    for tok in query.split_whitespace() {
        if tok.eq_ignore_ascii_case(&needle) {
            removed = true;
        } else {
            kept.push(tok);
        }
    }
    if !removed {
        kept.push(&needle);
    }
    kept.join(" ")
}

/// Removes all `tag:<...>` filter tokens from `query` while preserving free-text search terms.
pub(crate) fn strip_all_tag_tokens_from_query(query: &str) -> String {
    query
        .split_whitespace()
        .filter(|tok| {
            !(tok.len() > 4
                && tok
                    .get(..4)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("tag:")))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn truncate_pill_tag_name(name: &str, max_chars: usize) -> String {
    if name.chars().count() <= max_chars {
        format!("#{name}")
    } else {
        let short: String = name.chars().take(max_chars).collect();
        format!("#{short}…")
    }
}

/// Renders up to 2 compact `#tag` pills (plus `+N` overflow badge) for virtualized list rows
/// strictly matching single-line and two-line vertical budgets without inflating row height.
pub(super) fn render_list_row_tag_pills(
    item_id: ClipItemId,
    tags: &[String],
    compact_single: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    on_click_tag: &RowTagClickCb,
) -> Vec<AnyElement> {
    if tags.is_empty() {
        return Vec::new();
    }
    let py_val = if compact_single { 1.5 } else { 0.5 };
    let mut pills = Vec::with_capacity(3);

    for (idx, tag_name) in tags.iter().take(2).enumerate() {
        let (bg, fg) = if idx == 0 {
            (palette.accent_blue_soft, palette.accent_blue)
        } else {
            (palette.accent_purple_soft, palette.accent_purple)
        };
        let tag_owned = tag_name.clone();
        let cb = Rc::clone(on_click_tag);
        let pill_id = format!("row-tag-{}-{idx}", item_id.0);
        let pill_sel = pill_id.clone();

        pills.push(
            div()
                .id(SharedString::from(pill_id))
                .debug_selector(move || pill_sel.clone())
                .cursor_pointer()
                .flex_shrink_0()
                .rounded(px(spx(ui_scale, 4.0)))
                .bg(bg)
                .hover(|s| s.opacity(0.85))
                .px(px(spx(ui_scale, 4.5)))
                .py(px(spx(ui_scale, py_val)))
                .font_family(inter_font_family())
                .text_size(px(spx(ui_scale, 8.2)))
                .line_height(px(spx(ui_scale, 11.0)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    reset_blind_drag_click_guard();
                    cx.stop_propagation();
                })
                .on_mouse_up(MouseButton::Left, move |_, win, cx| {
                    cx.stop_propagation();
                    if !is_blind_dragging() && !was_blind_drag_consumed() {
                        cb(tag_owned.clone(), win, cx);
                    }
                })
                .child(truncate_pill_tag_name(tag_name, 10))
                .into_any_element(),
        );
    }

    if tags.len() > 2 {
        let extra = tags.len() - 2;
        pills.push(
            div()
                .flex_shrink_0()
                .rounded(px(spx(ui_scale, 4.0)))
                .bg(palette.bg_control_secondary)
                .px(px(spx(ui_scale, 4.0)))
                .py(px(spx(ui_scale, py_val)))
                .font_family(inter_font_family())
                .text_size(px(spx(ui_scale, 8.0)))
                .line_height(px(spx(ui_scale, 11.0)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text_muted)
                .child(format!("+{extra}"))
                .into_any_element(),
        );
    }

    pills
}

impl HistoryPanel {
    pub(super) fn apply_search_query_immediate(
        &mut self,
        next_query: String,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(win) = window {
            let val = next_query.clone();
            self.search_input
                .update(cx, |state, cx| state.set_value(val, win, cx));
        }
        self.pending_search_query = None;
        self.search_debounce_task = None;
        self.search_query = next_query;
        self.fetch_limit = INITIAL_FETCH_LIMIT;
        self.active_index = None;
        self.pointer_hovered_index = None;
        self.multi_selection.clear();
        self.refresh_items_with_scroll(cx, true);
    }

    pub(super) fn toggle_tag_search_filter(
        &mut self,
        tag: &str,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) {
        let next = toggle_tag_in_search_query(&self.search_query, tag);
        self.apply_search_query_immediate(next, window, cx);
    }

    pub(super) fn clear_tag_search_filters(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) {
        let next = strip_all_tag_tokens_from_query(&self.search_query);
        self.apply_search_query_immediate(next, window, cx);
    }

    pub(super) fn current_tags_for_item(&self, item_id: ClipItemId) -> Vec<String> {
        if let Some(found) = self.rows.iter().find_map(|r| match r {
            RowEntry::Clip(s) if s.id == item_id => Some(s.tags.clone()),
            _ => None,
        }) {
            return found;
        }
        if let Some(sel) = self
            .selected_item
            .as_ref()
            .filter(|it| it.summary.id == item_id)
        {
            return sel.summary.tags.clone();
        }
        self.runtime
            .render_snapshot()
            .clips
            .iter()
            .find(|c| c.id == item_id)
            .map(|c| c.tags.clone())
            .unwrap_or_default()
    }

    pub(super) fn add_tags_from_raw_input(
        &mut self,
        item_id: ClipItemId,
        raw_input: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let mut changed = false;
        for part in raw_input.split([',', '，', ' ', '\t']) {
            let clean = clean_tag_token(part);
            if clean.is_empty() {
                continue;
            }
            match self.runtime.engine.add_item_tag(item_id, clean) {
                Ok(_) => changed = true,
                Err(err) => tracing::warn!(error = %err, "add item tag failed"),
            }
        }
        if changed {
            self.item_cache.remove(&item_id);
            self.refresh_items(cx);
        }
    }

    pub(super) fn remove_tag_from_item(
        &mut self,
        item_id: ClipItemId,
        tag: &str,
        cx: &mut Context<'_, Self>,
    ) {
        if let Err(err) = self.runtime.engine.remove_item_tag(item_id, tag) {
            tracing::warn!(error = %err, "remove item tag failed");
            return;
        }
        self.item_cache.remove(&item_id);
        self.refresh_items(cx);
    }

    pub(super) fn toggle_existing_tag_on_item(
        &mut self,
        item_id: ClipItemId,
        tag: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let current = self.current_tags_for_item(item_id);
        if current.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
            self.remove_tag_from_item(item_id, tag, cx);
        } else {
            self.add_tags_from_raw_input(item_id, tag, cx);
        }
    }

    pub(super) fn commit_tag_input_add(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(item_id) = self.alias_editing_id.or(self.group_editing_id) else {
            return;
        };
        let raw = self.tag_input.read(cx).value().trim().to_owned();
        if raw.is_empty() {
            return;
        }
        self.tag_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.add_tags_from_raw_input(item_id, &raw, cx);
    }

    /// Renders a single-row quick `#tag (count)` filter strip below the main tab bar in dual-pane
    /// mode whenever at least one tag exists in the workspace snapshot.
    pub(super) fn render_quick_tag_filter_strip(
        &self,
        slim_visual: bool,
        is_accounts: bool,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        if is_accounts || slim_visual {
            return None;
        }
        let snap = self.runtime.render_snapshot();
        if snap.all_tags.is_empty() {
            return None;
        }

        let any_tag_active = query_has_any_tag(&self.search_query);
        let mut strip = div()
            .id("quick-tag-filter-strip")
            .debug_selector(|| "quick-tag-filter-strip".to_owned())
            .w_full()
            .h(px(spx(ui_scale, 23.0)))
            .flex_shrink_0()
            .overflow_x_hidden()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 5.0)))
            .child(
                div()
                    .id("quick-tag-chip-all")
                    .debug_selector(|| "quick-tag-chip-all".to_owned())
                    .cursor_pointer()
                    .flex_shrink_0()
                    .px(px(spx(ui_scale, 7.5)))
                    .py(px(spx(ui_scale, 2.5)))
                    .rounded(px(spx(ui_scale, 6.0)))
                    .bg(if !any_tag_active {
                        palette.accent_blue_soft
                    } else {
                        palette.bg_surface
                    })
                    .hover(|s| {
                        if !any_tag_active {
                            s
                        } else {
                            s.bg(palette.bg_hover)
                        }
                    })
                    .text_size(px(spx(ui_scale, 9.5)))
                    .line_height(px(spx(ui_scale, 13.0)))
                    .font_weight(if !any_tag_active {
                        ui_weight_bold()
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if !any_tag_active {
                        palette.accent_blue
                    } else {
                        palette.text_muted
                    })
                    .on_click(cx.listener(|this, _, win, cx| {
                        if !was_blind_drag_consumed() {
                            this.clear_tag_search_filters(Some(win), cx);
                        }
                    }))
                    .child(crate::t!("tags.filter_chip_all").to_string()),
            );

        for tag_info in snap.all_tags.iter() {
            let name = tag_info.name.clone();
            let active = query_has_exact_tag(&self.search_query, &name);
            let chip_id = format!("quick-tag-chip-{name}");
            let chip_sel = chip_id.clone();
            let label = format!("#{} ({})", name, tag_info.item_count);

            strip = strip.child(
                div()
                    .id(SharedString::from(chip_id))
                    .debug_selector(move || chip_sel.clone())
                    .cursor_pointer()
                    .flex_shrink_0()
                    .px(px(spx(ui_scale, 7.5)))
                    .py(px(spx(ui_scale, 2.5)))
                    .rounded(px(spx(ui_scale, 6.0)))
                    .bg(if active {
                        palette.accent_blue_soft
                    } else {
                        palette.bg_surface
                    })
                    .hover(|s| if active { s } else { s.bg(palette.bg_hover) })
                    .font_family(inter_font_family())
                    .text_size(px(spx(ui_scale, 9.5)))
                    .line_height(px(spx(ui_scale, 13.0)))
                    .font_weight(if active {
                        ui_weight_bold()
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if active {
                        palette.accent_blue
                    } else {
                        palette.text_secondary
                    })
                    .on_click(cx.listener(move |this, _, win, cx| {
                        if !was_blind_drag_consumed() {
                            this.toggle_tag_search_filter(&name, Some(win), cx);
                        }
                    }))
                    .child(label),
            );
        }

        Some(strip.into_any_element())
    }

    /// Renders compact `#tag (count)` filter shortcuts inside the topbar group filter popover.
    pub(super) fn render_popover_tags_section(
        &self,
        all_tags: &[TagSummary],
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        if all_tags.is_empty() {
            return None;
        }
        let mut chips = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(spx(ui_scale, 4.0)));

        for tag_info in all_tags.iter().take(16) {
            let name = tag_info.name.clone();
            let active = query_has_exact_tag(&self.search_query, &name);
            let label = format!("#{} ({})", name, tag_info.item_count);
            chips = chips.child(
                div()
                    .id(SharedString::from(format!("pop-tag-{name}")))
                    .cursor_pointer()
                    .px(px(spx(ui_scale, 6.5)))
                    .py(px(spx(ui_scale, 2.5)))
                    .rounded(px(spx(ui_scale, 6.0)))
                    .bg(if active {
                        palette.accent_blue_soft
                    } else {
                        palette.bg_surface
                    })
                    .hover(|s| if active { s } else { s.bg(palette.bg_hover) })
                    .font_family(inter_font_family())
                    .text_size(px(spx(ui_scale, 9.5)))
                    .line_height(px(spx(ui_scale, 13.0)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if active {
                        palette.accent_blue
                    } else {
                        palette.text_secondary
                    })
                    .on_click(cx.listener(move |this, _, win, cx| {
                        this.close_group_popover_and_restore_focus(win, cx);
                        this.toggle_tag_search_filter(&name, Some(win), cx);
                    }))
                    .child(label),
            );
        }

        Some(
            div()
                .w_full()
                .pt(px(spx(ui_scale, 4.0)))
                .px(px(spx(ui_scale, 4.0)))
                .flex()
                .flex_col()
                .gap(px(spx(ui_scale, 4.0)))
                .child(
                    div()
                        .px(px(spx(ui_scale, 4.0)))
                        .text_size(px(spx(ui_scale, 9.5)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .font_weight(ui_weight_bold())
                        .text_color(palette.text_placeholder)
                        .child(crate::t!("tags.context_manage").to_string()),
                )
                .child(chips)
                .into_any_element(),
        )
    }

    /// Renders the multi-tag (`#tag`) assignment section inside the Note, Group & #Tags modal.
    pub(super) fn render_modal_tag_editor_section(
        &self,
        target_item_id: ClipItemId,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let assigned_tags = self.current_tags_for_item(target_item_id);
        let all_tags = self.runtime.render_snapshot().all_tags.clone();

        let assigned_row: AnyElement = if assigned_tags.is_empty() {
            div()
                .text_size(px(spx(ui_scale, 10.0)))
                .line_height(px(spx(ui_scale, 13.0)))
                .text_color(palette.text_placeholder)
                .child(crate::t!("tags.empty_hint").to_string())
                .into_any_element()
        } else {
            let mut row = div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(spx(ui_scale, 5.0)));
            for tag in &assigned_tags {
                let tag_name = tag.clone();
                let chip_id = format!("item-tag-remove-{tag_name}");
                let chip_sel = chip_id.clone();
                row = row.child(
                    div()
                        .id(SharedString::from(chip_id))
                        .debug_selector(move || chip_sel.clone())
                        .cursor_pointer()
                        .px(px(spx(ui_scale, 6.0)))
                        .py(px(spx(ui_scale, 2.0)))
                        .rounded(px(spx(ui_scale, 5.0)))
                        .bg(palette.accent_blue_soft)
                        .hover(|s| s.opacity(0.84))
                        .font_family(inter_font_family())
                        .text_size(px(spx(ui_scale, 10.0)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.accent_blue_ink)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !was_blind_drag_consumed() {
                                this.remove_tag_from_item(target_item_id, &tag_name, cx);
                            }
                        }))
                        .child(format!("#{tag} ×")),
                );
            }
            row.into_any_element()
        };

        let input_row = div()
            .w_full()
            .h(px(spx(ui_scale, 26.0)))
            .rounded(px(spx(ui_scale, 6.0)))
            .bg(palette.bg_recessed)
            .pl(px(spx(ui_scale, 8.0)))
            .pr(px(spx(ui_scale, 4.0)))
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 5.0)))
            .child(
                div().flex_1().min_w_0().child(input_shield(
                    "tag-input-shield",
                    Input::new(&self.tag_input)
                        .appearance(false)
                        .bordered(false)
                        .focus_bordered(false)
                        .text_size(px(spx(ui_scale, 10.0)))
                        .into_any_element(),
                )),
            )
            .child(
                div()
                    .id("tag-add-btn")
                    .debug_selector(|| "tag-add-btn".to_owned())
                    .cursor_pointer()
                    .flex_shrink_0()
                    .px(px(spx(ui_scale, 7.0)))
                    .py(px(spx(ui_scale, 2.0)))
                    .rounded(px(spx(ui_scale, 5.0)))
                    .bg(palette.bg_subcard)
                    .hover(|s| s.bg(palette.accent_blue_soft))
                    .text_size(px(spx(ui_scale, 9.5)))
                    .line_height(px(spx(ui_scale, 13.0)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.accent_blue_ink)
                    .on_click(cx.listener(|this, _, win, cx| {
                        if !was_blind_drag_consumed() {
                            this.commit_tag_input_add(win, cx);
                        }
                    }))
                    .child(crate::t!("tags.add_btn").to_string()),
            );

        let existing_block: Option<AnyElement> = if all_tags.is_empty() {
            None
        } else {
            let mut chips = div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(spx(ui_scale, 5.0)));

            for tag_info in all_tags.iter() {
                let name = tag_info.name.clone();
                let active = assigned_tags.iter().any(|t| t.eq_ignore_ascii_case(&name));
                let chip_id = format!("existing-tag-toggle-{name}");
                let chip_sel = chip_id.clone();
                let label = if active {
                    format!("✓ #{name}")
                } else {
                    format!("#{name}")
                };
                chips = chips.child(
                    div()
                        .id(SharedString::from(chip_id))
                        .debug_selector(move || chip_sel.clone())
                        .cursor_pointer()
                        .px(px(spx(ui_scale, 6.0)))
                        .py(px(spx(ui_scale, 2.0)))
                        .rounded(px(spx(ui_scale, 5.0)))
                        .bg(if active {
                            palette.accent_blue_soft
                        } else {
                            palette.bg_subcard
                        })
                        .hover(|s| if active { s } else { s.bg(palette.bg_hover) })
                        .font_family(inter_font_family())
                        .text_size(px(spx(ui_scale, 10.0)))
                        .line_height(px(spx(ui_scale, 13.0)))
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
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !was_blind_drag_consumed() {
                                this.toggle_existing_tag_on_item(target_item_id, &name, cx);
                            }
                        }))
                        .child(label),
                );
            }

            Some(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(spx(ui_scale, 4.0)))
                    .child(
                        div()
                            .text_size(px(spx(ui_scale, 9.0)))
                            .line_height(px(spx(ui_scale, 12.0)))
                            .text_color(palette.text_placeholder)
                            .child(crate::t!("tags.existing_hint").to_string()),
                    )
                    .child(
                        div()
                            .id("existing-tags-scroll")
                            .max_h(px(spx(ui_scale, 54.0)))
                            .overflow_y_scroll()
                            .child(chips),
                    )
                    .into_any_element(),
            )
        };

        div()
            .id("modal-tag-editor-section")
            .debug_selector(|| "modal-tag-editor-section".to_owned())
            .w_full()
            .rounded(px(spx(ui_scale, 8.0)))
            .bg(palette.bg_surface)
            .pt(px(spx(ui_scale, 6.0)))
            .px(px(spx(ui_scale, 8.0)))
            .pb(px(spx(ui_scale, 7.0)))
            .flex()
            .flex_col()
            .gap(px(spx(ui_scale, 5.0)))
            .child(
                div()
                    .text_size(px(spx(ui_scale, 9.0)))
                    .line_height(px(spx(ui_scale, 12.0)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.text_placeholder)
                    .child(crate::t!("tags.section_title").to_string()),
            )
            .child(assigned_row)
            .child(input_row)
            .when_some(existing_block, |el, block| el.child(block))
            .into_any_element()
    }

    #[cfg(test)]
    pub(crate) fn test_open_tag_modal_for_clip(
        &mut self,
        id: ClipItemId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.select_clip_by_id(id, cx);
        self.open_note_and_group_editor(false, window, cx);
        focus_text_input(&self.tag_input, None, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn test_search_query_str(&self) -> &str {
        &self.search_query
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_and_strip_tag_tokens_preserve_free_text_terms() {
        assert_eq!(toggle_tag_in_search_query("", "#work"), "tag:work");
        assert_eq!(
            toggle_tag_in_search_query("api endpoint", "work"),
            "api endpoint tag:work"
        );
        assert_eq!(toggle_tag_in_search_query("api tag:WORK", "#work"), "api");
        assert_eq!(
            strip_all_tag_tokens_from_query("tag:work rust tag:api|sdk"),
            "rust"
        );
    }
}
