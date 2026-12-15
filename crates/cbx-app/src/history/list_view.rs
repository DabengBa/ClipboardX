//! Virtualized clipboard and account-vault list rows (two-line seamless rows,
//! compact single-line rows, vault category filter header, and slim inline vault expansion)
//! for [`HistoryPanel`].

use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use cbx_model::{
    BadgeTone, ClipItemId, ClipKind, ClipRowMeta, LayoutSpec, ListItemStyle, SmartSubtype,
    UiFontScale,
};
use cbx_platform::AutofillAction;
use cbx_ui_primitives::{
    AppIcon, KeycapTone, KitIcon, SeamlessRowGeometry, ThemePalette, app_icon,
    extract_color_swatch_hsla, inter_font_family, is_blind_dragging, keycap_pill, kit_icon,
    mono_font_family, reset_blind_drag_click_guard, seamless_list_row_shell, spx, type_badge_tile,
    was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, FontWeight, HighlightStyle, Hsla, ListOffset, MouseButton, ObjectFit,
    Pixels, Point, SharedString, StyledText, WeakEntity, div, img, list, px, rgb,
};

use crate::history::chrome::PanelChromeCtx;
use crate::history::drag_paste::should_activate_pressed_clip;
use crate::history::preview::{
    build_query_highlights, format_bytes, format_relative_time, slice_utf8_preview_window,
};
use crate::image_registry::CachedGpuImage;
use crate::platform_bridge::{primary_modifier_is_command, ui_weight_bold};
use crate::vault::{
    VaultRowActions, VaultRowRenderSpec, render_vault_category_tabs, render_vault_list_row_v2,
};

use super::tag_editor::{RowTagClickCb, render_list_row_tag_pills};
use super::{
    HistoryPanel, MAX_FETCH_LIMIT, PanelRequest, RowEntry, RowIconDragState, next_hover_state,
};

type RowIndexCb = Rc<dyn Fn(usize, &mut App)>;
type RowHoverCb = Rc<dyn Fn(usize, bool, &mut App)>;
type RowContextMenuCb = Rc<dyn Fn(usize, Point<Pixels>, &mut App)>;
type ClipPressCb = Rc<dyn Fn(ClipItemId, usize, bool, bool, &mut App)>;
type ClipActivateCb = Rc<dyn Fn(ClipItemId, bool, &mut App)>;
type ClipPinToggleCb = Rc<dyn Fn(ClipItemId, bool, &mut App)>;
type ClipFavToggleCb = Rc<dyn Fn(ClipItemId, &mut App)>;
type RowIconDragStartCb = Rc<dyn Fn(usize, ClipItemId, bool, Point<Pixels>, &mut App)>;

#[derive(Clone)]
pub(super) struct ClipRowActions {
    on_press: ClipPressCb,
    on_activate: ClipActivateCb,
    on_hover: RowHoverCb,
    on_context_menu: RowContextMenuCb,
    on_icon_drag_start: RowIconDragStartCb,
    on_toggle_pin: ClipPinToggleCb,
    on_toggle_fav: ClipFavToggleCb,
    on_click_tag: RowTagClickCb,
}

pub(super) struct ClipRowProps<'a> {
    ix: usize,
    summary: &'a ClipRowMeta,
    thumb: Option<CachedGpuImage>,
    group_label: Option<&'a str>,
    search_query: &'a str,
    mask_sensitive: bool,
    batch_mode: bool,
    is_active: bool,
    is_multi_selected: bool,
    is_pointer_hovered: bool,
    is_drag_source: bool,
    is_pin_drop_target: bool,
    list_item_style: ListItemStyle,
    font_scale: UiFontScale,
    ui_scale: f32,
    use_command_mod: bool,
    row_height: f32,
    row_gap: f32,
}

fn slot_keycap_label(ix: usize, use_command_mod: bool) -> String {
    let slot = ix + 1;
    if use_command_mod {
        format!("⌘{slot}")
    } else {
        format!("^{slot}")
    }
}

fn summary_is_sensitive(meta_json: &str) -> bool {
    !meta_json.is_empty()
        && serde_json::from_str::<serde_json::Value>(meta_json)
            .ok()
            .and_then(|v| v["is_sensitive"].as_bool())
            .unwrap_or(false)
}

fn compact_source_pill_text(summary: &ClipRowMeta) -> String {
    if summary.kind == ClipKind::Image && !summary.ocr_text.trim().is_empty() {
        return "OCR".to_owned();
    }
    match summary.subtype {
        SmartSubtype::Jwt => return "JWT".to_owned(),
        SmartSubtype::Timestamp => return "TS".to_owned(),
        _ => {}
    }
    if summary.kind == ClipKind::Files && summary.byte_size > 0 {
        return format_bytes(summary.byte_size).replace(' ', "");
    }
    let src = summary.source_app_name.as_deref().unwrap_or("App").trim();
    let short: String = src.chars().take(10).collect();
    if short.is_empty() {
        "App".to_owned()
    } else {
        short
    }
}

/// Duration after jumping to a clip in the unfiltered timeline during which passive row hover
/// events cannot steal `active_index` away from the focused target row.
pub(super) const TIMELINE_JUMP_HOVER_GUARD: Duration = Duration::from_millis(650);

/// Returns whether a passive row hover guard is still active at `now`.
pub(crate) fn is_hover_selection_guard_active(guard_until: Option<Instant>, now: Instant) -> bool {
    guard_until.is_some_and(|deadline| now < deadline)
}

fn build_shared_row_hover_cb(list_weak: &WeakEntity<HistoryPanel>) -> RowHoverCb {
    let weak_hov = list_weak.clone();
    Rc::new(move |idx, entered, cx: &mut App| {
        let _ = weak_hov.update(cx, |panel, cx| {
            panel.handle_row_hover_event(idx, entered, Instant::now(), cx);
        });
    })
}

fn build_shared_row_context_menu_cb(list_weak: &WeakEntity<HistoryPanel>) -> RowContextMenuCb {
    let weak_ctx = list_weak.clone();
    Rc::new(move |idx, _pos, cx: &mut App| {
        let _ = weak_ctx.update(cx, |panel, cx| {
            if !panel.is_slim {
                return;
            }
            (panel.on_request)(PanelRequest::HoverPreview(None));
            panel.select_index(idx, cx);
            panel.pointer_hovered_index = None;
            panel.context_menu = None;
            panel.external_context_anchor_row = Some(idx);
            let row_top_y = panel.row_visual_top_y(idx);
            (panel.on_request)(PanelRequest::OpenExternalContextMenu {
                row_index: idx,
                row_top_logical_y: row_top_y,
            });
            cx.notify();
        });
    })
}

fn build_clip_row_actions(
    list_weak: &WeakEntity<HistoryPanel>,
    on_hover: RowHoverCb,
    on_context_menu: RowContextMenuCb,
) -> ClipRowActions {
    let weak_press = list_weak.clone();
    let on_press: ClipPressCb = Rc::new(
        move |clip_id, row_ix, toggle_multi, shift_held, cx: &mut App| {
            let _ = weak_press.update(cx, |panel, cx| {
                if panel.is_slim || panel.active_tab == cbx_model::FilterTab::Accounts {
                    panel.pressed_clip_id = Some(clip_id);
                    return;
                }
                if panel.is_dual_batch_mode() {
                    panel.pressed_clip_id = None;
                    if shift_held {
                        panel.multi_selection.extend_click_range(
                            &panel.rows,
                            panel.active_index,
                            row_ix,
                        );
                    } else {
                        panel.multi_selection.toggle(clip_id, row_ix);
                    }
                    panel.select_index(row_ix, cx);
                    cx.notify();
                } else if toggle_multi {
                    panel.pressed_clip_id = None;
                    panel.batch_manage_mode = true;
                    panel.multi_selection.toggle(clip_id, row_ix);
                    panel.select_index(row_ix, cx);
                    cx.notify();
                } else {
                    panel.pressed_clip_id = Some(clip_id);
                }
            });
        },
    );

    let weak_act = list_weak.clone();
    let on_activate: ClipActivateCb = Rc::new(move |clip_id, shift_held, cx: &mut App| {
        let _ = weak_act.update(cx, |panel, cx| {
            let pressed = panel.pressed_clip_id.take();
            if !should_activate_pressed_clip(pressed, clip_id) {
                return;
            }
            panel.multi_selection.clear();
            panel.activate_clip_by_id(clip_id, shift_held, cx);
        });
    });

    let weak_drag = list_weak.clone();
    let on_icon_drag_start: RowIconDragStartCb =
        Rc::new(move |row_ix, clip_id, is_top_pinned, pos, cx| {
            let _ = weak_drag.update(cx, |panel, cx| {
                if panel.native_drag_in_flight.load(Ordering::Acquire) {
                    return;
                }
                panel.row_icon_drag = Some(RowIconDragState {
                    item_id: clip_id,
                    source_row_index: row_ix,
                    is_top_pinned,
                    start_pos: pos,
                    active: false,
                    target_pinned_index: None,
                });
                cx.notify();
            });
        });

    let weak_pin = list_weak.clone();
    let on_toggle_pin: ClipPinToggleCb = Rc::new(move |clip_id, cur_pinned, cx: &mut App| {
        let _ = weak_pin.update(cx, |panel, cx| {
            panel.pressed_clip_id = None;
            panel.toggle_top_pin_and_follow(clip_id, cur_pinned, cx);
        });
    });

    let weak_fav = list_weak.clone();
    let on_toggle_fav: ClipFavToggleCb = Rc::new(move |clip_id, cx: &mut App| {
        let _ = weak_fav.update(cx, |panel, cx| {
            panel.pressed_clip_id = None;
            panel.toggle_favorite_and_notify(clip_id, cx);
        });
    });

    let weak_tag = list_weak.clone();
    let on_click_tag: RowTagClickCb = Rc::new(move |tag_name, win, cx: &mut App| {
        let _ = weak_tag.update(cx, |panel, cx| {
            panel.pressed_clip_id = None;
            panel.toggle_tag_search_filter(&tag_name, Some(win), cx);
        });
    });

    ClipRowActions {
        on_press,
        on_activate,
        on_hover,
        on_context_menu,
        on_icon_drag_start,
        on_toggle_pin,
        on_toggle_fav,
        on_click_tag,
    }
}

fn build_vault_row_actions(
    list_weak: &WeakEntity<HistoryPanel>,
    runtime: &Rc<crate::runtime::AppRuntime>,
    on_request: &Rc<dyn Fn(PanelRequest)>,
    on_hover: RowHoverCb,
    on_context_menu: RowContextMenuCb,
) -> VaultRowActions {
    let weak_act = list_weak.clone();
    let on_activate: RowIndexCb = Rc::new(move |idx, cx: &mut App| {
        let _ = weak_act.update(cx, |panel, cx| {
            panel.select_index(idx, cx);
            panel.activate_selected(false, cx);
        });
    });

    let weak_del = list_weak.clone();
    let on_quick_delete = Rc::new(move |id, cx: &mut App| {
        let _ = weak_del.update(cx, |panel, cx| {
            let _ = panel.runtime.engine.delete_vault_entry(id);
            if panel
                .revealed_vault_secret
                .as_ref()
                .is_some_and(|(vid, _)| *vid == id)
            {
                panel.revealed_vault_secret = None;
            }
            panel.refresh_items(cx);
        });
    });

    let rt_af = Rc::clone(runtime);
    let req_af = Rc::clone(on_request);
    let on_autofill_inline: Rc<dyn Fn(cbx_model::VaultEntryId, AutofillAction)> =
        Rc::new(move |id, action| {
            rt_af.execute_vault_autofill(id, action);
            (req_af)(PanelRequest::AfterPaste);
        });

    let weak_cu = list_weak.clone();
    let on_copy_username_inline = Rc::new(move |id, cx: &mut App| {
        let _ = weak_cu.update(cx, |panel, cx| {
            panel.copy_vault_username_by_id(id, cx);
        });
    });

    let weak_cp = list_weak.clone();
    let on_copy_password_inline = Rc::new(move |id, cx: &mut App| {
        let _ = weak_cp.update(cx, |panel, cx| {
            panel.copy_vault_password_by_id(id, cx);
        });
    });

    VaultRowActions {
        on_activate,
        on_hover,
        on_context_menu,
        on_quick_delete,
        on_autofill_inline: Some(on_autofill_inline),
        on_copy_username_inline: Some(on_copy_username_inline),
        on_copy_password_inline: Some(on_copy_password_inline),
    }
}

impl HistoryPanel {
    pub(super) fn arm_timeline_jump_hover_guard(&mut self, now: Instant) {
        self.pointer_hovered_index = None;
        self.hover_selection_guard_until = Some(now + TIMELINE_JUMP_HOVER_GUARD);
    }

    pub(super) fn clear_hover_selection_guard(&mut self) {
        self.hover_selection_guard_until = None;
    }

    pub(super) fn scroll_list_to_top(&mut self, cx: &mut Context<'_, Self>) {
        self.list_state.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: px(0.0),
        });
        self.pointer_hovered_index = None;
        (self.on_request)(PanelRequest::HoverPreview(None));
        cx.notify();
    }

    pub(super) fn handle_row_hover_event(
        &mut self,
        idx: usize,
        entered: bool,
        now: Instant,
        cx: &mut Context<'_, Self>,
    ) {
        if self.context_menu.is_some() {
            return;
        }
        if is_hover_selection_guard_active(self.hover_selection_guard_until, now) {
            if !entered && self.pointer_hovered_index == Some(idx) {
                self.pointer_hovered_index = None;
                cx.notify();
            }
            return;
        }
        self.hover_selection_guard_until = None;
        if self.is_slim && self.external_context_anchor_row.is_some() {
            let (_, next_pointer) =
                next_hover_state(self.active_index, self.pointer_hovered_index, idx, entered);
            if self.pointer_hovered_index == next_pointer {
                return;
            }
            self.pointer_hovered_index = next_pointer;
            let hover_req =
                next_pointer.and_then(|ix| self.hover_preview_request_for_index(ix, false));
            (self.on_request)(PanelRequest::HoverPreview(hover_req));
            cx.notify();
            return;
        }
        let (next_active, next_pointer) =
            next_hover_state(self.active_index, self.pointer_hovered_index, idx, entered);
        let active_changed = self.active_index != next_active;
        let pointer_changed = self.pointer_hovered_index != next_pointer;
        if !active_changed && !pointer_changed {
            return;
        }
        self.active_index = next_active;
        self.pointer_hovered_index = next_pointer;

        if !self.is_slim && !self.is_editing_inline() {
            if active_changed {
                self.load_preview_entry();
            }
        } else if self.is_slim {
            let hover_req =
                next_pointer.and_then(|ix| self.hover_preview_request_for_index(ix, false));
            (self.on_request)(PanelRequest::HoverPreview(hover_req));
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn test_simulate_row_hover(
        &mut self,
        idx: usize,
        entered: bool,
        now: Instant,
        cx: &mut Context<'_, Self>,
    ) {
        self.handle_row_hover_event(idx, entered, now, cx);
    }

    #[cfg(test)]
    pub(crate) fn test_scroll_to_item(&mut self, item_ix: usize, cx: &mut Context<'_, Self>) {
        self.list_state.scroll_to(ListOffset {
            item_ix,
            offset_in_item: px(0.0),
        });
        cx.notify();
    }

    pub(super) fn render_history_list(
        &self,
        ctx: &PanelChromeCtx<'_>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let cfg = self.runtime.snapshot_config();
        let list_item_style = cfg.list_item_style;
        let font_scale = cfg.ui_font_scale;
        let ui_scale = ctx.ui_scale;
        let slim_visual = ctx.slim_visual;
        let is_accounts = ctx.is_accounts;
        let vault_unlocked = ctx.vault_unlocked;
        let use_cmd = primary_modifier_is_command();

        let category_header = if is_accounts && !slim_visual {
            let weak_cat = cx.weak_entity();
            let on_select_cat: crate::vault::VaultFilterTabCb =
                Rc::new(move |tab, cx: &mut App| {
                    let _ = weak_cat.update(cx, |panel, cx| {
                        if panel.vault_ui.active_category_tab != tab {
                            panel.vault_ui.active_category_tab = tab;
                            panel.refresh_items_with_scroll(cx, true);
                        } else {
                            panel.scroll_list_to_top(cx);
                        }
                    });
                });
            Some(render_vault_category_tabs(
                self.vault_ui.active_category_tab,
                ui_scale,
                ctx.palette,
                on_select_cat,
            ))
        } else {
            None
        };

        let rows_snapshot = Rc::clone(&self.rows);
        if rows_snapshot.is_empty() {
            let empty_view = render_list_empty_state(is_accounts, ui_scale, ctx.palette);
            return if let Some(header) = category_header {
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .gap(px(spx(ui_scale, 5.0)))
                    .child(header)
                    .child(div().flex_1().min_h_0().w_full().child(empty_view))
                    .into_any_element()
            } else {
                empty_view
            };
        }

        let active_index = self.active_index;
        let pointer_hovered_index = self.pointer_hovered_index;
        let runtime_for_list = Rc::clone(&self.runtime);
        let groups_for_list = self.groups.clone();
        let search_query_for_list = self.search_query.clone();
        let mask_sensitive_for_list = ctx.mask_sensitive;
        let batch_mode_for_list = !slim_visual && !is_accounts && self.is_dual_batch_mode();
        let active_row_drag = self.row_icon_drag;
        let multi_sel_snapshot = self.multi_selection.clone();
        let list_palette = ctx.palette.clone();
        let list_weak = cx.weak_entity();
        let total_count_for_list = self.total_count;
        let fetch_limit_for_list = self.fetch_limit;

        // Allocate shared row callbacks once per list render instead of per visible row.
        let shared_hover = build_shared_row_hover_cb(&list_weak);
        let shared_ctx = build_shared_row_context_menu_cb(&list_weak);
        let clip_actions_proto =
            build_clip_row_actions(&list_weak, Rc::clone(&shared_hover), Rc::clone(&shared_ctx));
        let vault_actions_proto = build_vault_row_actions(
            &list_weak,
            &self.runtime,
            &self.on_request,
            shared_hover,
            shared_ctx,
        );

        let base_clip_h = if slim_visual {
            LayoutSpec::LIST_ROW_SLIM_HEIGHT
        } else {
            LayoutSpec::LIST_ROW_HEIGHT
        };
        let clip_row_height = cfg.scaled_list_row_height_for(base_clip_h);
        let clip_row_gap = cfg.scaled_list_row_gap_for(LayoutSpec::LIST_ROW_GAP);

        let virtual_list = list(self.list_state.clone(), move |ix, _window, cx| {
            let Some(entry) = rows_snapshot.get(ix) else {
                return div().into_any_element();
            };
            if ix + 15 >= rows_snapshot.len()
                && rows_snapshot.len() >= fetch_limit_for_list
                && (rows_snapshot.len() as u64) < total_count_for_list
                && fetch_limit_for_list < MAX_FETCH_LIMIT
            {
                let weak_more = list_weak.clone();
                cx.defer(move |cx| {
                    let _ = weak_more.update(cx, |panel, cx| {
                        let _ = panel.maybe_load_more(cx);
                    });
                });
            }
            let is_active = active_index == Some(ix);
            let is_pointer_hovered = pointer_hovered_index == Some(ix);

            match entry {
                RowEntry::Clip(summary) => {
                    let thumb = if summary.kind == ClipKind::Image {
                        runtime_for_list
                            .cached_image_thumb(summary.id)
                            .map(|cached| cached.image)
                    } else {
                        None
                    };
                    let group_label = summary.group_id.and_then(|gid| {
                        groups_for_list
                            .iter()
                            .find(|g| g.id == gid)
                            .map(|g| g.name.as_str())
                    });
                    let is_drag_source = active_row_drag.is_some_and(|d| d.item_id == summary.id);
                    let is_pin_drop_target = active_row_drag.is_some_and(|d| {
                        d.active
                            && d.is_top_pinned
                            && summary.is_top_pinned()
                            && d.item_id != summary.id
                            && d.target_pinned_index.is_some_and(|t| {
                                rows_snapshot
                                    .iter()
                                    .take(ix)
                                    .filter(|r| matches!(r, RowEntry::Clip(s) if s.is_top_pinned()))
                                    .count()
                                    == t
                            })
                    });
                    let is_multi_selected = multi_sel_snapshot.contains(summary.id);
                    render_clip_row(
                        ClipRowProps {
                            ix,
                            summary,
                            thumb,
                            group_label,
                            search_query: &search_query_for_list,
                            mask_sensitive: mask_sensitive_for_list,
                            batch_mode: batch_mode_for_list,
                            is_active,
                            is_multi_selected,
                            is_pointer_hovered,
                            is_drag_source,
                            is_pin_drop_target,
                            list_item_style,
                            font_scale,
                            ui_scale,
                            use_command_mod: use_cmd,
                            row_height: clip_row_height,
                            row_gap: clip_row_gap,
                        },
                        &list_palette,
                        &clip_actions_proto,
                    )
                }
                RowEntry::Vault(v_entry) => render_vault_list_row_v2(
                    VaultRowRenderSpec {
                        ix,
                        is_active,
                        is_pointer_hovered,
                        is_slim: slim_visual,
                        vault_unlocked,
                        list_item_style,
                        font_scale,
                        ui_scale,
                        primary_modifier_is_command: use_cmd,
                    },
                    v_entry,
                    &list_palette,
                    VaultRowActions {
                        on_activate: Rc::clone(&vault_actions_proto.on_activate),
                        on_hover: Rc::clone(&vault_actions_proto.on_hover),
                        on_context_menu: Rc::clone(&vault_actions_proto.on_context_menu),
                        on_quick_delete: Rc::clone(&vault_actions_proto.on_quick_delete),
                        on_autofill_inline: vault_actions_proto
                            .on_autofill_inline
                            .as_ref()
                            .map(Rc::clone),
                        on_copy_username_inline: vault_actions_proto
                            .on_copy_username_inline
                            .as_ref()
                            .map(Rc::clone),
                        on_copy_password_inline: vault_actions_proto
                            .on_copy_password_inline
                            .as_ref()
                            .map(Rc::clone),
                    },
                ),
            }
        })
        .size_full()
        .into_any_element();

        if let Some(header) = category_header {
            div()
                .size_full()
                .flex()
                .flex_col()
                .gap(px(spx(ui_scale, 5.0)))
                .child(header)
                .child(div().flex_1().min_h_0().w_full().child(virtual_list))
                .into_any_element()
        } else {
            virtual_list
        }
    }
}

pub(super) fn display_preview_for_summary(summary: &ClipRowMeta, mask_sensitive: bool) -> String {
    let alias_trimmed = summary.alias.trim();
    if !alias_trimmed.is_empty() {
        return alias_trimmed.to_owned();
    }
    if let Some(dt) = summary.derived_text.as_deref().filter(|s| !s.is_empty()) {
        let (window, _) = slice_utf8_preview_window(dt, 1024);
        let sanitized = cbx_engine::sanitize_preview_text(window);
        if !sanitized.is_empty() {
            if sanitized.chars().count() > 180 {
                let mut truncated: String = sanitized.chars().take(180).collect();
                truncated.push('…');
                return truncated;
            }
            return sanitized;
        }
    }
    if mask_sensitive && !summary.meta_json.is_empty() {
        let meta: serde_json::Value = serde_json::from_str(&summary.meta_json).unwrap_or_default();
        if meta["is_sensitive"].as_bool() == Some(true)
            && let Some(masked) = meta["masked_preview"].as_str()
            && !masked.is_empty()
        {
            return masked.to_owned();
        }
    }
    summary.preview_text.clone()
}

fn build_two_line_subtitle(summary: &ClipRowMeta, group_label: Option<&str>) -> String {
    let source = summary.source_app_name.as_deref().unwrap_or("System");
    if let Some(snippet) = summary.match_snippet.as_deref() {
        return format!("{source} · {snippet}");
    }
    let rel_time = format_relative_time(summary.updated_at_ms);
    if summary.kind == ClipKind::Image {
        let size_str = format_bytes(summary.byte_size);
        return if !summary.ocr_text.trim().is_empty() {
            format!(
                "{rel_time} · {size_str} · {}",
                crate::t!("preview.ocr_done_tag")
            )
        } else {
            format!("{rel_time} · {size_str}")
        };
    }
    if summary.kind == ClipKind::Files {
        return format!("{source} · {}", format_bytes(summary.byte_size));
    }
    if let Some(gname) = group_label {
        return format!("{rel_time} · {gname} · {source}");
    }
    if let Some(lang) = summary.detected_lang.as_deref().filter(|s| !s.is_empty()) {
        return format!("{rel_time} · {lang} · {source}");
    }
    format!("{rel_time} · {source}")
}

fn highlighted_styled_text(
    text: String,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
) -> AnyElement {
    if highlights.is_empty() {
        StyledText::new(text).into_any_element()
    } else {
        StyledText::new(text)
            .with_highlights(highlights)
            .into_any_element()
    }
}

fn derived_badge_pill(compact: bool, ui_scale: f32, palette: &ThemePalette) -> AnyElement {
    div()
        .flex_shrink_0()
        .rounded(px(spx(ui_scale, 4.0)))
        .bg(palette.accent_amber_soft)
        .px(px(spx(ui_scale, 4.5)))
        .py(px(spx(ui_scale, if compact { 1.5 } else { 0.5 })))
        .font_family(inter_font_family())
        .text_size(px(spx(ui_scale, 8.2)))
        .line_height(px(spx(ui_scale, 11.0)))
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.accent_amber_ink)
        .child(crate::t!("editor.derived_badge").to_string())
        .into_any_element()
}

/// Renders a zero-border rounded checkbox tile for dual-pane batch management mode.
fn render_batch_checkbox(
    checked: bool,
    hovered: bool,
    box_px: f32,
    radius_px: f32,
    ui_scale: f32,
    palette: &ThemePalette,
) -> AnyElement {
    let sz = spx(ui_scale, box_px);
    let r = spx(ui_scale, radius_px);
    if checked {
        div()
            .size(px(sz))
            .rounded(px(r))
            .bg(palette.accent_blue)
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(kit_icon(
                KitIcon::Check,
                spx(ui_scale, box_px - 4.5),
                palette.accent_on_primary,
            ))
            .into_any_element()
    } else {
        div()
            .size(px(sz))
            .rounded(px(r))
            .bg(if hovered {
                palette.accent_blue_soft
            } else {
                palette.bg_control_secondary
            })
            .flex_shrink_0()
            .into_any_element()
    }
}

fn row_micro_action_btn(
    id: String,
    btn_sz: f32,
    btn_r: f32,
    bg: Hsla,
    hover_bg: Hsla,
    icon: AnyElement,
    on_trigger: impl Fn(&mut App) + 'static,
) -> AnyElement {
    div()
        .id(SharedString::from(id))
        .cursor_pointer()
        .size(px(btn_sz))
        .rounded(px(btn_r))
        .bg(bg)
        .hover(move |s| s.bg(hover_bg))
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            reset_blind_drag_click_guard();
            cx.stop_propagation();
        })
        .on_mouse_up(MouseButton::Left, move |_, _, cx| {
            cx.stop_propagation();
            if !is_blind_dragging() && !was_blind_drag_consumed() {
                on_trigger(cx);
            }
        })
        .child(icon)
        .into_any_element()
}

/// Wraps a rendered inner row shell with shared multi-select, drag-source, pin-drop indicator,
/// and pointer interaction bindings across both two-line and compact single-line row layouts.
fn wrap_clip_row_shell(
    props: &ClipRowProps<'_>,
    shell_id_prefix: &'static str,
    geom: SeamlessRowGeometry,
    drop_inset: f32,
    palette: &ThemePalette,
    actions: &ClipRowActions,
    populate: impl FnOnce(gpui_kit::Stateful<gpui_kit::Div>) -> gpui_kit::Stateful<gpui_kit::Div>,
) -> AnyElement {
    let id = props.summary.id;
    let ix = props.ix;
    let on_press = Rc::clone(&actions.on_press);
    let on_activate = Rc::clone(&actions.on_activate);
    let on_hover = Rc::clone(&actions.on_hover);
    let on_ctx = Rc::clone(&actions.on_context_menu);

    let mut shell = seamless_list_row_shell(
        SharedString::from(format!("{shell_id_prefix}-{}", id.0)),
        geom,
        props.row_height,
        props.is_active || props.is_multi_selected,
        props.is_pointer_hovered,
        props.ui_scale,
        palette,
    )
    .relative()
    .when(props.is_multi_selected && !props.is_active, |el| {
        el.bg(palette.accent_blue_soft)
    })
    .when(props.is_drag_source, |el| el.opacity(0.55));

    if props.is_pin_drop_target {
        shell = shell.child(
            div()
                .absolute()
                .top(px(0.0))
                .left(px(drop_inset))
                .right(px(drop_inset))
                .h(px(2.0))
                .rounded(px(99.0))
                .bg(palette.accent_blue),
        );
    }

    div()
        .id(SharedString::from(format!("clip-row-{}", id.0)))
        .debug_selector(move || format!("clip-row-ix-{ix}"))
        .w_full()
        .h(px(props.row_height + props.row_gap))
        .pb(px(props.row_gap))
        .on_hover(move |hovered, _, cx| {
            if !is_blind_dragging() {
                on_hover(ix, *hovered, cx);
            }
        })
        .on_mouse_down(MouseButton::Left, move |ev, _, cx| {
            reset_blind_drag_click_guard();
            on_press(id, ix, ev.modifiers.secondary(cx), ev.modifiers.shift, cx);
        })
        .on_mouse_up(MouseButton::Left, move |ev, _, cx| {
            if !ev.modifiers.secondary(cx) && !is_blind_dragging() && !was_blind_drag_consumed() {
                on_activate(id, ev.modifiers.shift, cx);
            }
        })
        .on_mouse_down(MouseButton::Right, move |ev, _, cx| {
            cx.stop_propagation();
            on_ctx(ix, ev.position, cx);
        })
        .child(populate(shell))
        .into_any_element()
}

/// Renders a single clipboard history row in either two-line seamless style or compact 31px style.
fn render_clip_row(
    props: ClipRowProps<'_>,
    palette: &ThemePalette,
    actions: &ClipRowActions,
) -> AnyElement {
    if props.list_item_style == ListItemStyle::CompactSingleLine {
        return render_clip_row_compact_single(props, palette, actions);
    }

    let summary = props.summary;
    let id = summary.id;
    let ix = props.ix;
    let ui_scale = props.ui_scale;
    let is_pinned = summary.is_pinned;
    let is_top_pinned = summary.is_top_pinned();
    let has_alias = !summary.alias.trim().is_empty();
    let is_color = summary.subtype == SmartSubtype::Color;
    let is_mono_title = !has_alias
        && (is_color
            || matches!(
                summary.subtype,
                SmartSubtype::Code
                    | SmartSubtype::Json
                    | SmartSubtype::Jwt
                    | SmartSubtype::Timestamp
            ));

    let display_title = display_preview_for_summary(summary, props.mask_sensitive);
    let title_highlights = build_query_highlights(&display_title, props.search_query, palette);
    let subtitle = build_two_line_subtitle(summary, props.group_label);
    let subtitle_highlights = if summary.match_snippet.is_some() {
        build_query_highlights(&subtitle, props.search_query, palette)
    } else {
        Vec::new()
    };

    let geom = SeamlessRowGeometry::DUAL_HISTORY;
    let anchor_sz = spx(ui_scale, 26.0);
    let anchor_r = spx(ui_scale, 7.0);

    let left_anchor_visual: AnyElement = if props.is_multi_selected && !props.batch_mode {
        div()
            .size(px(anchor_sz))
            .rounded(px(anchor_r))
            .bg(palette.accent_blue)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(spx(ui_scale, 11.5)))
            .font_weight(FontWeight::BOLD)
            .text_color(palette.accent_on_primary)
            .child("✓")
            .into_any_element()
    } else if summary.kind == ClipKind::Image {
        if let Some(decoded) = props.thumb.clone() {
            div()
                .size(px(anchor_sz))
                .rounded(px(anchor_r))
                .overflow_hidden()
                .bg(palette.bg_recessed)
                .child(
                    img(decoded.into_image_source())
                        .size_full()
                        .object_fit(ObjectFit::Cover),
                )
                .into_any_element()
        } else {
            type_badge_tile("IMG", BadgeTone::Blue, 26.0, 7.0, 9.5, ui_scale, palette)
                .into_any_element()
        }
    } else if is_color {
        let swatch = extract_color_swatch_hsla(&summary.preview_text, &summary.meta_json)
            .unwrap_or(palette.accent_blue);
        div()
            .size(px(anchor_sz))
            .rounded(px(anchor_r))
            .bg(swatch)
            .into_any_element()
    } else {
        let (badge_label, badge_tone) = summary.type_badge();
        type_badge_tile(badge_label, badge_tone, 26.0, 7.0, 9.5, ui_scale, palette)
            .into_any_element()
    };

    let on_icon_drag = Rc::clone(&actions.on_icon_drag_start);
    let left_slot = if props.batch_mode {
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 6.0)))
            .child(render_batch_checkbox(
                props.is_multi_selected,
                props.is_pointer_hovered,
                15.5,
                4.5,
                ui_scale,
                palette,
            ))
            .child(
                div()
                    .size(px(anchor_sz))
                    .rounded(px(anchor_r))
                    .flex_shrink_0()
                    .child(left_anchor_visual),
            )
            .into_any_element()
    } else {
        div()
            .id(SharedString::from(format!("clip-row-drag-{}", id.0)))
            .size(px(anchor_sz))
            .rounded(px(anchor_r))
            .flex_shrink_0()
            .cursor_grab()
            .on_mouse_down(MouseButton::Left, move |ev, _, cx| {
                if ev.modifiers.secondary(cx) {
                    return;
                }
                cx.stop_propagation();
                on_icon_drag(ix, id, is_top_pinned, ev.position, cx);
            })
            .child(left_anchor_visual)
            .into_any_element()
    };

    let title_div = div()
        .w_full()
        .when(is_mono_title, |el| el.font_family(mono_font_family()))
        .text_size(px(spx(ui_scale, props.font_scale.px(11.5))))
        .line_height(px(spx(ui_scale, props.font_scale.px(15.0))))
        .font_weight(if props.is_active || props.is_multi_selected {
            ui_weight_bold()
        } else {
            FontWeight::MEDIUM
        })
        .text_color(palette.text_primary)
        .truncate()
        .child(highlighted_styled_text(display_title, title_highlights));

    let subtitle_div = div()
        .text_size(px(spx(ui_scale, props.font_scale.px(9.5))))
        .line_height(px(spx(ui_scale, props.font_scale.px(13.0))))
        .text_color(palette.text_muted)
        .truncate()
        .child(highlighted_styled_text(subtitle, subtitle_highlights));

    let tag_pills = render_list_row_tag_pills(
        id,
        &summary.tags,
        false,
        ui_scale,
        palette,
        &actions.on_click_tag,
    );
    let subtitle_row: AnyElement = if summary.has_derived_text() || !tag_pills.is_empty() {
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 4.0)))
            .when(summary.has_derived_text(), |el| {
                el.child(derived_badge_pill(false, ui_scale, palette))
            })
            .children(tag_pills)
            .child(subtitle_div.flex_1().min_w_0())
            .into_any_element()
    } else {
        subtitle_div.w_full().into_any_element()
    };

    let show_micro_actions = (props.is_active || props.is_pointer_hovered)
        && !props.is_multi_selected
        && !props.batch_mode;
    let btn_sz = spx(ui_scale, geom.micro_btn_size);
    let btn_r = spx(ui_scale, 5.0);
    let btn_ic_sz = spx(ui_scale, 10.0);

    let right_slot: AnyElement = if show_micro_actions {
        let on_toggle_pin = Rc::clone(&actions.on_toggle_pin);
        let on_toggle_fav = Rc::clone(&actions.on_toggle_fav);
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 3.5)))
            .child(row_micro_action_btn(
                format!("clip-row-pin-{}", id.0),
                btn_sz,
                btn_r,
                if is_top_pinned {
                    palette.accent_blue_soft
                } else {
                    palette.bg_subcard
                },
                palette.accent_blue_soft,
                kit_icon(
                    KitIcon::Pin,
                    btn_ic_sz,
                    if is_top_pinned {
                        palette.accent_blue
                    } else {
                        palette.text_secondary
                    },
                ),
                move |cx| on_toggle_pin(id, is_top_pinned, cx),
            ))
            .child(row_micro_action_btn(
                format!("clip-row-fav-{}", id.0),
                btn_sz,
                btn_r,
                if is_pinned {
                    palette.accent_amber_soft
                } else {
                    palette.bg_subcard
                },
                palette.accent_amber_soft,
                kit_icon(
                    if is_pinned {
                        KitIcon::StarFill
                    } else {
                        KitIcon::Star
                    },
                    btn_ic_sz,
                    if is_pinned {
                        palette.accent_amber
                    } else {
                        palette.text_secondary
                    },
                ),
                move |cx| on_toggle_fav(id, cx),
            ))
            .when(!props.is_active && ix < 9, |el| {
                let k = slot_keycap_label(ix, props.use_command_mod);
                el.child(keycap_pill(&k, KeycapTone::Default, 8.8, ui_scale, palette))
            })
            .into_any_element()
    } else {
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 4.5)))
            .when(is_top_pinned, |el| {
                el.child(kit_icon(
                    KitIcon::Pin,
                    spx(ui_scale, 10.0),
                    palette.accent_blue,
                ))
            })
            .when(is_pinned, |el| {
                el.child(kit_icon(
                    KitIcon::StarFill,
                    spx(ui_scale, 10.0),
                    palette.accent_amber,
                ))
            })
            .when(
                !props.is_multi_selected && !props.batch_mode && ix < 9,
                |el| {
                    let k = slot_keycap_label(ix, props.use_command_mod);
                    el.child(keycap_pill(&k, KeycapTone::Muted, 8.8, ui_scale, palette))
                },
            )
            .into_any_element()
    };

    wrap_clip_row_shell(
        &props,
        "clip-row-shell",
        geom,
        8.0,
        palette,
        actions,
        |shell| {
            shell
                .child(left_slot)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .gap(px(spx(ui_scale.min(1.0), 1.5)))
                        .child(title_div)
                        .child(subtitle_row),
                )
                .child(right_slot)
        },
    )
}

/// Renders the compact 31px single-line geek variant (`SeamlessRowGeometry::COMPACT_SINGLE_31`).
fn render_clip_row_compact_single(
    props: ClipRowProps<'_>,
    palette: &ThemePalette,
    actions: &ClipRowActions,
) -> AnyElement {
    let summary = props.summary;
    let id = summary.id;
    let ix = props.ix;
    let ui_scale = props.ui_scale;
    let is_top_pinned = summary.is_top_pinned();
    let has_alias = !summary.alias.trim().is_empty();
    let is_sensitive = summary_is_sensitive(&summary.meta_json);
    let is_color = summary.subtype == SmartSubtype::Color;
    let is_mono = !has_alias
        && (is_color
            || is_sensitive
            || matches!(
                summary.subtype,
                SmartSubtype::Code
                    | SmartSubtype::Json
                    | SmartSubtype::Jwt
                    | SmartSubtype::Timestamp
            ));

    let ic_sz = spx(ui_scale, 13.0);
    let left_visual: AnyElement = if props.is_multi_selected && !props.batch_mode {
        div()
            .size(px(spx(ui_scale, 14.0)))
            .rounded(px(spx(ui_scale, 4.0)))
            .bg(palette.accent_blue)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(spx(ui_scale, 9.0)))
            .font_weight(FontWeight::BOLD)
            .text_color(palette.accent_on_primary)
            .child("✓")
            .into_any_element()
    } else if is_color {
        let swatch = extract_color_swatch_hsla(&summary.preview_text, &summary.meta_json)
            .unwrap_or(palette.accent_blue);
        div()
            .size(px(ic_sz))
            .rounded(px(spx(ui_scale, 4.0)))
            .bg(swatch)
            .into_any_element()
    } else if summary.kind == ClipKind::Image {
        if let Some(decoded) = props.thumb.clone() {
            div()
                .size(px(spx(ui_scale, 16.0)))
                .rounded(px(spx(ui_scale, 4.0)))
                .overflow_hidden()
                .bg(palette.bg_recessed)
                .child(
                    img(decoded.into_image_source())
                        .size_full()
                        .object_fit(ObjectFit::Cover),
                )
                .into_any_element()
        } else {
            kit_icon(KitIcon::Image, ic_sz, palette.accent_blue)
        }
    } else if is_sensitive || summary.subtype == SmartSubtype::Jwt {
        app_icon(AppIcon::Shield, ic_sz, palette.accent_red)
    } else if summary.subtype == SmartSubtype::Url {
        app_icon(AppIcon::Link, ic_sz, palette.accent_green)
    } else if matches!(summary.subtype, SmartSubtype::Code | SmartSubtype::Json) {
        app_icon(AppIcon::Code, ic_sz, palette.accent_purple)
    } else if summary.subtype == SmartSubtype::Timestamp {
        let cyan_fg = if palette.is_dark {
            rgb(0x38BDF8).into()
        } else {
            rgb(0x0284C7).into()
        };
        app_icon(AppIcon::Clock, ic_sz, cyan_fg)
    } else if summary.kind == ClipKind::Files {
        app_icon(AppIcon::File, ic_sz, palette.text_tertiary)
    } else {
        app_icon(AppIcon::Text, ic_sz, palette.text_muted)
    };

    let on_icon_drag = Rc::clone(&actions.on_icon_drag_start);
    let left_slot = if props.batch_mode {
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 5.5)))
            .child(render_batch_checkbox(
                props.is_multi_selected,
                props.is_pointer_hovered,
                13.5,
                4.0,
                ui_scale,
                palette,
            ))
            .child(left_visual)
            .into_any_element()
    } else {
        div()
            .id(SharedString::from(format!("clip-row-drag-{}", id.0)))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .cursor_grab()
            .on_mouse_down(MouseButton::Left, move |ev, _, cx| {
                if ev.modifiers.secondary(cx) {
                    return;
                }
                cx.stop_propagation();
                on_icon_drag(ix, id, is_top_pinned, ev.position, cx);
            })
            .child(left_visual)
            .into_any_element()
    };

    let display_title = display_preview_for_summary(summary, props.mask_sensitive);
    let title_highlights = build_query_highlights(&display_title, props.search_query, palette);
    let pill_label = compact_source_pill_text(summary);

    wrap_clip_row_shell(
        &props,
        "clip-row-compact",
        SeamlessRowGeometry::COMPACT_SINGLE_31,
        6.0,
        palette,
        actions,
        |shell| {
            shell
                .child(left_slot)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .when(is_mono, |el| el.font_family(mono_font_family()))
                        .text_size(px(spx(ui_scale, props.font_scale.px(10.8))))
                        .line_height(px(spx(ui_scale, props.font_scale.px(14.0))))
                        .font_weight(if props.is_active || props.is_multi_selected {
                            ui_weight_bold()
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(palette.text_primary)
                        .truncate()
                        .child(highlighted_styled_text(display_title, title_highlights)),
                )
                .when(summary.has_derived_text(), |el| {
                    el.child(derived_badge_pill(true, ui_scale, palette))
                })
                .children(render_list_row_tag_pills(
                    id,
                    &summary.tags,
                    true,
                    ui_scale,
                    palette,
                    &actions.on_click_tag,
                ))
                .child(
                    div()
                        .flex_shrink_0()
                        .rounded(px(spx(ui_scale, 4.0)))
                        .bg(if props.is_active {
                            palette.bg_subcard
                        } else {
                            palette.bg_control_secondary
                        })
                        .px(px(spx(ui_scale, 5.0)))
                        .py(px(spx(ui_scale, 1.5)))
                        .font_family(inter_font_family())
                        .text_size(px(spx(ui_scale, 8.5)))
                        .line_height(px(spx(ui_scale, 11.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_muted)
                        .child(pill_label),
                )
                .when(
                    !props.is_active && !props.is_multi_selected && ix < 9,
                    |el| {
                        let k = slot_keycap_label(ix, props.use_command_mod);
                        el.child(keycap_pill(&k, KeycapTone::Default, 8.5, ui_scale, palette))
                    },
                )
        },
    )
}

fn render_list_empty_state(is_accounts: bool, ui_scale: f32, palette: &ThemePalette) -> AnyElement {
    let (badge, badge_bg, badge_fg, title, hint) = if is_accounts {
        (
            "KEY",
            palette.accent_amber_soft,
            palette.accent_amber_ink,
            crate::t!("vault.empty_title").to_string(),
            crate::t!("vault.empty_hint").to_string(),
        )
    } else {
        (
            "CX",
            palette.accent_blue_soft,
            palette.accent_blue,
            crate::t!("search.empty_title").to_string(),
            crate::t!("search.empty_hint").to_string(),
        )
    };

    div()
        .size_full()
        .rounded(px(spx(ui_scale, 10.0)))
        .bg(palette.bg_surface)
        .px(px(spx(ui_scale, 20.0)))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(spx(ui_scale, 6.0)))
        .child(
            div()
                .size(px(spx(ui_scale, 34.0)))
                .rounded(px(spx(ui_scale, 10.0)))
                .bg(badge_bg)
                .flex()
                .items_center()
                .justify_center()
                .font_family(mono_font_family())
                .text_size(px(spx(ui_scale, 11.0)))
                .font_weight(FontWeight::BOLD)
                .text_color(badge_fg)
                .child(badge),
        )
        .child(
            div()
                .text_size(px(spx(ui_scale, 12.5)))
                .font_weight(ui_weight_bold())
                .text_color(palette.text_primary)
                .child(title),
        )
        .child(
            div()
                .text_size(px(spx(ui_scale, 10.5)))
                .line_height(px(spx(ui_scale, 15.0)))
                .text_color(palette.text_muted)
                .text_center()
                .child(hint),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_hover_selection_guard_expires_strictly_at_deadline() {
        let t0 = Instant::now();
        let deadline = t0 + TIMELINE_JUMP_HOVER_GUARD;
        assert!(!is_hover_selection_guard_active(None, t0));
        assert!(is_hover_selection_guard_active(Some(deadline), t0));
        assert!(is_hover_selection_guard_active(
            Some(deadline),
            deadline - Duration::from_millis(1)
        ));
        assert!(!is_hover_selection_guard_active(Some(deadline), deadline));
    }

    #[test]
    fn property_hover_selection_guard_is_active_iff_now_precedes_deadline() {
        let t0 = Instant::now();
        for guard_ms in [1u64, 50, 250, 650, 1200, 2000] {
            let deadline = t0 + Duration::from_millis(guard_ms);
            for elapsed_ms in [
                0u64,
                1,
                guard_ms.saturating_sub(1),
                guard_ms,
                guard_ms + 1,
                guard_ms + 500,
            ] {
                let now = t0 + Duration::from_millis(elapsed_ms);
                assert_eq!(
                    is_hover_selection_guard_active(Some(deadline), now),
                    elapsed_ms < guard_ms,
                    "guard_ms={guard_ms}, elapsed_ms={elapsed_ms}"
                );
            }
        }
    }
}
