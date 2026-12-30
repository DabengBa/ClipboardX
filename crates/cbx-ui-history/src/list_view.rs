//! Virtualized clipboard and account-vault list rows (two-line seamless rows,
//! compact single-line rows, vault category filter header, and slim inline vault expansion)
//! for [`HistoryPanel`].

#[path = "list_row_widgets.rs"]
mod list_row_widgets;

#[path = "list_view_rows.rs"]
mod list_view_rows;
use self::list_view_rows::{render_clip_row, render_list_empty_state};
use crate::ports::HistoryPanelPorts;

use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use cbx_domain::AutofillAction;
use cbx_domain::{ClipItemId, ClipKind, ClipSummary, LayoutSpec, ListItemStyle, SmartSubtype};
use cbx_ui_primitives::spx;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, ListOffset, Pixels, Point, WeakEntity, div, list, px};

use crate::chrome::PanelChromeCtx;
use crate::drag_paste::should_activate_pressed_clip;
use crate::preview::format_bytes;
use cbx_ui_core::image_registry::CachedGpuImage;
use cbx_ui_core::platform_bridge::primary_modifier_is_command;
use cbx_ui_vault::{
    VaultRowActions, VaultRowRenderSpec, render_vault_category_tabs, render_vault_list_row,
};

use super::tag_editor::RowTagClickCb;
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
    guard_active: bool,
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
    summary: &'a ClipSummary,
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

fn compact_source_pill_text(summary: &ClipSummary) -> String {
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

fn build_shared_row_hover_cb(list_weak: &WeakEntity<HistoryPanel>) -> RowHoverCb {
    let weak_hov = list_weak.clone();
    Rc::new(move |idx, entered, cx: &mut App| {
        let _ = weak_hov.update(cx, |panel, cx| {
            panel.handle_row_hover_event(idx, entered, Instant::now(), cx);
        });
    })
}

fn build_shared_row_context_menu_cb(
    list_weak: &WeakEntity<HistoryPanel>,
    rendered: std::rc::Weak<[RowEntry]>,
) -> RowContextMenuCb {
    static NEXT_OPEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let weak_ctx = list_weak.clone();
    Rc::new(move |idx, _pos, cx: &mut App| {
        let _ = weak_ctx.update(cx, |panel, cx| {
            // Dual-pane mode exposes all actions inline on rows and the right Action Dock without
            // opening an overlay menu that obscures the right preview island.
            if !panel.is_slim
                || !rendered.ptr_eq(&Rc::downgrade(&panel.rows))
                || idx >= panel.rows.len()
                || !panel.is_query_settled_for_activation()
            {
                return;
            }
            // The shell replaces the old popup only after it validates this request.
            panel.close_inline_popovers();
            panel.select_row(idx, false, cx);
            panel.pointer_hovered_index = None;
            panel.external_context_anchor_row = Some(idx);
            let row_top_y = panel.row_visual_top_y(idx);
            let request_id = NEXT_OPEN.fetch_add(1, Ordering::Relaxed);
            panel.pending_context_open = Some((request_id, rendered.clone()));
            (panel.on_request)(PanelRequest::OpenExternalContextMenu {
                request_id,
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
    guard_active: bool,
) -> ClipRowActions {
    let weak_press = list_weak.clone();
    let on_press: ClipPressCb = Rc::new(
        move |clip_id, row_ix, toggle_multi, shift_held, cx: &mut App| {
            let _ = weak_press.update(cx, |panel, cx| {
                if panel.is_slim || panel.active_tab == cbx_domain::FilterTab::Accounts {
                    panel.pressed_clip_intent = panel.capture_clip_intent_for_id(clip_id);
                    return;
                }
                if panel.is_dual_batch_mode() {
                    panel.pressed_clip_intent = None;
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
                    panel.pressed_clip_intent = None;
                    panel.batch_manage_mode = true;
                    panel.multi_selection.toggle(clip_id, row_ix);
                    panel.select_index(row_ix, cx);
                    cx.notify();
                } else {
                    panel.pressed_clip_intent = panel.capture_clip_intent_for_id(clip_id);
                }
            });
        },
    );

    let weak_act = list_weak.clone();
    let on_activate: ClipActivateCb = Rc::new(move |clip_id, shift_held, cx: &mut App| {
        let _ = weak_act.update(cx, |panel, cx| {
            let pressed = panel.pressed_clip_intent.take();
            let Some(intent) = pressed else {
                return;
            };
            if !should_activate_pressed_clip(Some(intent.version.id), clip_id) {
                return;
            }
            panel.multi_selection.clear();
            let _ = panel.activate_captured_clip_intent(intent, shift_held, None, false, cx);
        });
    });

    let weak_drag = list_weak.clone();
    let on_icon_drag_start: RowIconDragStartCb =
        Rc::new(move |row_ix, clip_id, is_top_pinned, pos, cx| {
            let _ = weak_drag.update(cx, |panel, cx| {
                if panel.native_drag_in_flight.load(Ordering::Acquire) {
                    return;
                }
                let Some(intent) = panel.capture_clip_intent_for_id(clip_id) else {
                    return;
                };
                panel.row_icon_drag = Some(RowIconDragState {
                    item_id: clip_id,
                    intent,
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
            panel.pressed_clip_intent = None;
            panel.toggle_top_pin_and_follow(clip_id, cur_pinned, cx);
        });
    });

    let weak_fav = list_weak.clone();
    let on_toggle_fav: ClipFavToggleCb = Rc::new(move |clip_id, cx: &mut App| {
        let _ = weak_fav.update(cx, |panel, cx| {
            panel.pressed_clip_intent = None;
            panel.toggle_favorite_and_notify(clip_id, cx);
        });
    });

    let weak_tag = list_weak.clone();
    let on_click_tag: RowTagClickCb = Rc::new(move |tag_name, win, cx: &mut App| {
        let _ = weak_tag.update(cx, |panel, cx| {
            panel.pressed_clip_intent = None;
            panel.toggle_tag_search_filter(&tag_name, Some(win), cx);
        });
    });

    ClipRowActions {
        guard_active,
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
    runtime: &HistoryPanelPorts,
    on_request: &Rc<dyn Fn(PanelRequest)>,
    on_hover: RowHoverCb,
    on_context_menu: RowContextMenuCb,
    epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
) -> VaultRowActions {
    let weak_act = list_weak.clone();
    let on_activate: RowIndexCb = Rc::new(move |idx, cx: &mut App| {
        let _ = weak_act.update(cx, |panel, cx| {
            let (dataset, vault, _) = panel.ports.query().live_epochs();
            if epochs == (dataset, vault) {
                panel.select_index(idx, cx);
                panel.activate_selected(false, cx);
            }
        });
    });

    let rt_af = runtime.clone();
    let req_af = Rc::clone(on_request);
    let on_autofill_inline: Rc<dyn Fn(cbx_domain::VaultEntryId, AutofillAction)> =
        Rc::new(move |id, action| {
            if rt_af.query().authorize_vault_access(id, epochs.0, epochs.1) {
                rt_af.paste().execute_vault_autofill(id, action, epochs);
                (req_af)(PanelRequest::AfterPaste);
            }
        });

    let weak_cu = list_weak.clone();
    let on_copy_username_inline = Rc::new(move |id, cx: &mut App| {
        let _ = weak_cu.update(cx, |panel, cx| {
            if panel
                .ports
                .query()
                .authorize_vault_access(id, epochs.0, epochs.1)
            {
                panel.copy_vault_username_by_id(id, cx);
            }
        });
    });

    let weak_cp = list_weak.clone();
    let on_copy_password_inline = Rc::new(move |id, cx: &mut App| {
        let _ = weak_cp.update(cx, |panel, cx| {
            if panel
                .ports
                .query()
                .authorize_vault_access(id, epochs.0, epochs.1)
            {
                panel.copy_vault_password_by_id(id, cx);
            }
        });
    });

    VaultRowActions {
        on_activate,
        on_hover,
        on_context_menu,
        on_autofill_inline: Some(on_autofill_inline),
        on_copy_username_inline: Some(on_copy_username_inline),
        on_copy_password_inline: Some(on_copy_password_inline),
    }
}

impl HistoryPanel {
    pub(super) fn arm_hover_selection_deadzone(&mut self, now: Instant) {
        self.pointer_hovered_index = None;
        let cursor = self.ports.desktop().cursor_screen_pos();
        self.hover_deadzone.arm(cursor, now);
    }

    pub(super) fn clear_hover_selection_guard(&mut self) {
        self.hover_deadzone.clear();
    }

    pub(super) fn observe_window_pointer_move(&mut self, pos: gpui_kit::Point<gpui_kit::Pixels>) {
        let _ = self
            .hover_deadzone
            .observe_window_pointer((f32::from(pos.x), f32::from(pos.y)));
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
        let screen_cursor = self.ports.desktop().cursor_screen_pos();
        self.handle_row_hover_at(idx, entered, now, screen_cursor, cx);
    }

    fn handle_row_hover_at(
        &mut self,
        idx: usize,
        entered: bool,
        now: Instant,
        screen_cursor: Option<(i32, i32)>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.hover_deadzone.check_and_update(screen_cursor, now) {
            if !entered && self.pointer_hovered_index == Some(idx) {
                self.pointer_hovered_index = None;
                cx.notify();
            }
            return;
        }
        if let Some(anchor_row) = self.external_context_anchor_row {
            if entered && idx != anchor_row {
                // Immediately dismiss the open external context menu with zero delay as soon as
                // the pointer enters any neighboring list row.
                self.external_context_anchor_row = None;
                (self.on_request)(PanelRequest::CloseExternalContextMenu);
            } else if self.is_slim {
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
                self.text_clean_popover_open = false;
                self.text_clean_hovered_kind = None;
                self.load_preview_entry(cx);
            }
        } else if self.is_slim {
            let hover_req =
                next_pointer.and_then(|ix| self.hover_preview_request_for_index(ix, false));
            (self.on_request)(PanelRequest::HoverPreview(hover_req));
        }
        cx.notify();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_simulate_row_hover(
        &mut self,
        idx: usize,
        entered: bool,
        now: Instant,
        cx: &mut Context<'_, Self>,
    ) {
        self.handle_row_hover_at(idx, entered, now, None, cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_simulate_pointer_move(&mut self, pos: (f32, f32)) {
        let _ = self.hover_deadzone.observe_window_pointer(pos);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_scroll_to_item(&mut self, item_ix: usize, cx: &mut Context<'_, Self>) {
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
        let cfg = self.ports.config().snapshot_config();
        let list_item_style = cfg.portable.list_item_style;
        let ui_scale = ctx.ui_scale;
        let slim_visual = ctx.slim_visual;
        let is_accounts = ctx.is_accounts;
        let vault_unlocked = ctx.vault_unlocked;
        let use_cmd = primary_modifier_is_command();

        let category_header = self.render_history_category_header(ctx, cx);

        let rows_snapshot = Rc::clone(&self.rows);
        if rows_snapshot.is_empty() {
            let empty_view = render_list_empty_state(
                is_accounts,
                self.list_invalid_regex.as_deref(),
                self.list_query_error.as_deref(),
                self.is_waiting_for_confirmed_rows(),
                ui_scale,
                ctx.palette,
            );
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
        let images_for_list = Rc::clone(&self.images);
        let groups_for_list = self.groups.clone();
        let search_query_for_list = self.search_query.clone();
        let mask_sensitive_for_list = ctx.mask_sensitive;
        let batch_mode_for_list = !slim_visual && !is_accounts && self.is_dual_batch_mode();
        let active_row_drag = self
            .row_icon_drag
            .as_ref()
            .map(|d| (d.item_id, d.active, d.is_top_pinned, d.target_pinned_index));
        let multi_sel_snapshot = self.multi_selection.clone();
        let list_palette = ctx.palette.clone();
        let list_weak = cx.weak_entity();
        let total_count_for_list = self.total_count;
        let fetch_limit_for_list = self.fetch_limit;

        // Allocate shared row callbacks once per list render instead of per visible row.
        let shared_hover = build_shared_row_hover_cb(&list_weak);
        let shared_ctx = build_shared_row_context_menu_cb(&list_weak, Rc::downgrade(&self.rows));
        let clip_actions_proto = build_clip_row_actions(
            &list_weak,
            Rc::clone(&shared_hover),
            Rc::clone(&shared_ctx),
            self.hover_deadzone.is_armed(),
        );
        let (dataset, vault, _) = self.query_coordinator.applied_epochs();
        let vault_actions_proto = build_vault_row_actions(
            &list_weak,
            &self.ports,
            &self.on_request,
            shared_hover,
            shared_ctx,
            (dataset, vault),
        );

        let clip_row_height = cfg.scaled_list_row_height_for(LayoutSpec::LIST_ROW_HEIGHT);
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
                        images_for_list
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
                    let is_drag_source =
                        active_row_drag.is_some_and(|(id, _, _, _)| id == summary.id);
                    let is_pin_drop_target = active_row_drag.is_some_and(
                        |(id, active, is_top_pinned, target_pinned_index)| {
                            active
                                && is_top_pinned
                                && summary.is_top_pinned()
                                && id != summary.id
                                && target_pinned_index.is_some_and(|t| {
                                    rows_snapshot
                                        .iter()
                                        .take(ix)
                                        .filter(
                                            |r| matches!(r, RowEntry::Clip(s) if s.is_top_pinned()),
                                        )
                                        .count()
                                        == t
                                })
                        },
                    );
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
                            ui_scale,
                            use_command_mod: use_cmd,
                            row_height: clip_row_height,
                            row_gap: clip_row_gap,
                        },
                        &list_palette,
                        &clip_actions_proto,
                    )
                }
                RowEntry::Vault(v_entry) => render_vault_list_row(
                    VaultRowRenderSpec {
                        ix,
                        is_active,
                        is_pointer_hovered,
                        is_slim: slim_visual,
                        vault_unlocked,
                        list_item_style,
                        ui_scale,
                        primary_modifier_is_command: use_cmd,
                    },
                    v_entry,
                    &list_palette,
                    VaultRowActions {
                        on_activate: Rc::clone(&vault_actions_proto.on_activate),
                        on_hover: Rc::clone(&vault_actions_proto.on_hover),
                        on_context_menu: Rc::clone(&vault_actions_proto.on_context_menu),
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

    fn render_history_category_header(
        &self,
        ctx: &PanelChromeCtx<'_>,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let ui_scale = ctx.ui_scale;
        let slim_visual = ctx.slim_visual;
        let is_accounts = ctx.is_accounts;
        if is_accounts && !slim_visual {
            let weak_cat = cx.weak_entity();
            let on_select_cat: cbx_ui_vault::VaultFilterTabCb =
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
        }
    }
}
