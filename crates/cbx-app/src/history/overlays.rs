//! Zero-border elevated context menus (clipboard history and account vault),
//! floating multi-select batch action card, and group-filter popover for [`HistoryPanel`].

use std::rc::Rc;

use cbx_model::{
    ClipItemId, ClipKind, FilterTab, PinMoveDirection, ShortcutAction, TextTransformKind,
    VaultEntryId, VaultRowMeta,
};
use cbx_platform::AutofillAction;
use cbx_ui_primitives::{
    AppIcon, KeycapTone, KitIcon, ThemePalette, app_icon, enter_keycap_pill, inter_font_family,
    kit_icon, spx,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, FontWeight, MouseButton, Pixels, Point, SharedString,
    Window, div, px,
};

use crate::platform_bridge::{primary_modifier_is_command, ui_weight_bold, window_shadow_margin};

use super::clean_transform_strip::{
    ContextActionDispatch, compute_clean_transform_block_height, render_clean_paste_block,
};
use super::shared_ui::dismissible_popover_backdrop;
use super::{HistoryPanel, RowEntry};

pub(super) const TEXT_HISTORY_CONTEXT_MENU_WIDTH: f32 = 224.0;
pub(super) const COMPACT_HISTORY_CONTEXT_MENU_WIDTH: f32 = 206.0;
pub(super) const VAULT_CONTEXT_MENU_WIDTH: f32 = 196.0;
pub(super) const CONTEXT_MENU_MARGIN: f32 = 8.0;
pub(super) const CONTEXT_MENU_OUTER_PAD: f32 = 6.5;
pub(super) const CONTEXT_MENU_GROUP_PAD: f32 = 2.5;
pub(super) const CONTEXT_MENU_ITEM_H: f32 = 24.0;
pub(super) const CONTEXT_MENU_ITEM_GAP: f32 = 1.5;
pub(super) const CONTEXT_MENU_SECTION_GAP: f32 = 4.5;
pub(super) const VAULT_MENU_SECTION_GAP: f32 = 4.0;
pub(super) const VAULT_MENU_HEADER_H: f32 = 16.0;

#[derive(Debug, Clone)]
pub(crate) struct ContextMenuState {
    pub(super) row_index: usize,
    pub(super) position: Point<Pixels>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContextMenuIcon {
    App(AppIcon),
    Kit(KitIcon),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContextMenuItemStyle {
    PrimaryDefault,
    Standard,
    Danger,
}

#[derive(Debug, Clone)]
pub(crate) enum ContextMenuAction {
    ClipPaste {
        id: ClipItemId,
        plain: bool,
    },
    ClipCopyOnly(ClipItemId),
    ClipCopyFilePaths(ClipItemId),
    ClipCleanPaste {
        id: ClipItemId,
        kind: TextTransformKind,
    },
    ClipPinToScreen(ClipItemId),
    ClipJumpToTimeline(ClipItemId),
    ClipToggleTopPin {
        id: ClipItemId,
        is_top_pinned: bool,
    },
    ClipMovePinned {
        id: ClipItemId,
        direction: PinMoveDirection,
    },
    ClipCopyOcr(String),
    ClipToggleFavorite(ClipItemId),
    ClipEditAlias,
    ClipAssignGroup,
    ClipEditContent,
    ClipDelete(ClipItemId),
    VaultAutofill {
        id: VaultEntryId,
        action: AutofillAction,
    },
    VaultEdit(VaultRowMeta),
    VaultDelete(VaultEntryId),
}

#[derive(Debug, Clone)]
pub(crate) struct ContextMenuItem {
    pub(crate) id: &'static str,
    pub(super) icon: ContextMenuIcon,
    pub(super) label: String,
    pub(crate) shortcut: Option<String>,
    pub(super) style: ContextMenuItemStyle,
    pub(super) inline_pin_reorder_for: Option<ClipItemId>,
    pub(super) action: ContextMenuAction,
}

impl ContextMenuItem {
    fn new(
        id: &'static str,
        icon: ContextMenuIcon,
        label: String,
        shortcut: Option<String>,
        style: ContextMenuItemStyle,
        action: ContextMenuAction,
    ) -> Self {
        Self {
            id,
            icon,
            label,
            shortcut,
            style,
            inline_pin_reorder_for: None,
            action,
        }
    }

    fn standard(
        id: &'static str,
        icon: ContextMenuIcon,
        label: String,
        shortcut: Option<String>,
        action: ContextMenuAction,
    ) -> Self {
        Self::new(
            id,
            icon,
            label,
            shortcut,
            ContextMenuItemStyle::Standard,
            action,
        )
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ContextMenuSection {
    Header(String),
    Group(Vec<ContextMenuItem>),
    CleanPasteBlock { id: ClipItemId },
    DangerItem(Box<ContextMenuItem>),
}

impl ContextMenuSection {
    #[cfg(test)]
    pub(crate) fn items(&self) -> &[ContextMenuItem] {
        match self {
            Self::Header(_) | Self::CleanPasteBlock { .. } => &[],
            Self::Group(items) => items.as_slice(),
            Self::DangerItem(item) => std::slice::from_ref(item.as_ref()),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BuiltContextMenu {
    pub(crate) base_width: f32,
    pub(crate) section_gap: f32,
    pub(crate) sections: Vec<ContextMenuSection>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ContextMenuLayout {
    pub(super) left: f32,
    pub(super) top: f32,
    pub(super) width: f32,
    pub(super) height: f32,
    pub(super) flipped_upward: bool,
}

fn is_zh_locale() -> bool {
    crate::i18n::current_locale()
        .to_ascii_lowercase()
        .starts_with("zh")
}

fn action_badge(action: ShortcutAction) -> String {
    action.menu_badge(primary_modifier_is_command()).to_owned()
}

impl HistoryPanel {
    /// Builds the context-menu specification for row `row_index`, if valid.
    pub(crate) fn build_context_menu_for_row(&self, row_index: usize) -> Option<BuiltContextMenu> {
        let row = self.rows.get(row_index)?;
        Some(build_context_menu(row, self.can_jump_row_to_timeline(row)))
    }

    /// Executes an action chosen from the external side-docked context-menu popup window.
    pub(crate) fn execute_external_context_action(
        &mut self,
        action: ContextMenuAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.execute_context_menu_action(action, window, cx);
    }

    /// Renders the zero-border floating group filter popover (`w=176 r=12 p=8 gap=3`)
    /// anchored below the dual-pane top toolbar group icon button.
    pub(super) fn render_group_popover_overlay(
        &self,
        slim_visual: bool,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        if !self.group_popover_open || slim_visual || self.active_tab == FilterTab::Accounts {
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
            .occlude()
            .absolute()
            .right(px(spx(ui_scale, 12.0)))
            .top(px(spx(ui_scale, 48.0)))
            .w(px(spx(ui_scale, 176.0)))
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
            .child(group_popover_row(
                "group-pop-all".into(),
                crate::t!("groups.all").to_string(),
                snap.total_clip_count.max(all_clip_count as u64).to_string(),
                palette.accent_blue,
                all_active,
                ui_scale,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.active_group = None;
                    this.group_popover_open = false;
                    this.refresh_items(cx);
                }),
            ));

        let mut scroll_list = div()
            .id("group-popover-scroll")
            .max_h(px(spx(ui_scale, 208.0)))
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
            scroll_list = scroll_list.child(group_popover_row(
                SharedString::from(format!("group-pop-{}", gid.0)),
                g.name.clone(),
                group_cnt.to_string(),
                dot_color,
                self.active_group == Some(gid),
                ui_scale,
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.active_group = Some(gid);
                    this.group_popover_open = false;
                    this.refresh_items(cx);
                }),
            ));
        }

        if !self.groups.is_empty() {
            card = card.child(scroll_list);
        }

        if let Some(tag_sec) =
            self.render_popover_tags_section(&snap.all_tags, ui_scale, palette, cx)
        {
            card = card.child(tag_sec);
        }

        card = card.child(
            div()
                .id("group-pop-new")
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
                    this.group_popover_open = false;
                    this.open_note_and_group_editor(false, window, cx);
                }))
                .child(crate::t!("groups.new_btn").to_string()),
        );

        Some(dismissible_popover_backdrop(
            "group-popover-backdrop",
            card,
            cx.listener(|this, _, _, cx| {
                this.group_popover_open = false;
                cx.notify();
            }),
            cx.listener(|this, _, _, cx| {
                this.group_popover_open = false;
                cx.notify();
            }),
        ))
    }

    /// Renders a borderless `r=14 bg_window` context menu on right-click with `modal_menu_shadows()`,
    /// upward bottom-edge flip protection, and zero backdrop tint.
    pub(super) fn render_context_menu_overlay(
        &self,
        slim_visual: bool,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let menu_state = self.context_menu.as_ref()?;
        let row = self.rows.get(menu_state.row_index)?;
        let built = build_context_menu(row, self.can_jump_row_to_timeline(row));
        if built.sections.is_empty() {
            return None;
        }

        let cfg = self.runtime.snapshot_config();
        let win_w = if slim_visual {
            cfg.effective_slim_width()
        } else {
            cfg.effective_dual_width()
        };
        let win_h = cfg.effective_window_height();

        let shadow_margin = window_shadow_margin();
        let raw_x: f32 = f32::from(menu_state.position.x) - shadow_margin;
        let raw_y: f32 = f32::from(menu_state.position.y) - shadow_margin;
        let layout = compute_context_menu_layout(&built, ui_scale, raw_x, raw_y, win_w, win_h);

        let weak = cx.weak_entity();
        let dispatch: ContextActionDispatch = Rc::new(move |act, win, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.execute_context_menu_action(act, win, cx);
            });
        });

        let card = render_standalone_context_menu_card(&built, ui_scale, palette, &dispatch)
            .occlude()
            .absolute()
            .left(px(layout.left))
            .top(px(layout.top))
            .w(px(layout.width));

        Some(dismissible_popover_backdrop(
            "context-menu-backdrop",
            card,
            cx.listener(|this, _, _, cx| {
                this.context_menu = None;
                cx.notify();
            }),
            cx.listener(|this, _, _, cx| {
                this.context_menu = None;
                cx.notify();
            }),
        ))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "group popover row binds id, label, count badge, indicator color, active state, scale, palette, and click handler"
)]
fn group_popover_row(
    id: SharedString,
    label: String,
    count_text: String,
    dot_color: gpui_kit::Hsla,
    active: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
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

/// Renders the shared borderless `r=14 bg_window` context-menu card consumed by both the
/// external side-docked popup window and headless layout tests.
pub(crate) fn render_standalone_context_menu_card(
    built: &BuiltContextMenu,
    ui_scale: f32,
    palette: &ThemePalette,
    on_action: &ContextActionDispatch,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let mut card = div()
        .id("context-menu-card")
        .debug_selector(|| "context-menu-card".to_owned())
        .rounded(px(spx(ui_scale, 14.0)))
        .bg(palette.bg_window)
        .shadow(palette.modal_menu_shadows())
        .p(px(spx(ui_scale, CONTEXT_MENU_OUTER_PAD)))
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, built.section_gap)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_, _, cx| {
            cx.stop_propagation();
        });

    for section in built.sections.clone() {
        match section {
            ContextMenuSection::Header(title) => {
                card = card.child(
                    div()
                        .w_full()
                        .h(px(spx(ui_scale, VAULT_MENU_HEADER_H)))
                        .px(px(spx(ui_scale, 6.0)))
                        .flex()
                        .items_center()
                        .text_size(px(spx(ui_scale, 9.5)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .font_weight(ui_weight_bold())
                        .text_color(palette.text_muted)
                        .child(title),
                );
            }
            ContextMenuSection::Group(items) => {
                let mut group_box = div()
                    .w_full()
                    .rounded(px(spx(ui_scale, 9.0)))
                    .p(px(spx(ui_scale, CONTEXT_MENU_GROUP_PAD)))
                    .flex()
                    .flex_col()
                    .gap(px(spx(ui_scale, CONTEXT_MENU_ITEM_GAP)));
                for item in items {
                    group_box =
                        group_box.child(render_ctx_menu_row(item, ui_scale, palette, on_action));
                }
                card = card.child(group_box);
            }
            ContextMenuSection::CleanPasteBlock { id } => {
                card = card.child(render_clean_paste_block(
                    id,
                    is_zh_locale(),
                    ui_scale,
                    palette,
                    on_action,
                ));
            }
            ContextMenuSection::DangerItem(item) => {
                card = card.child(render_ctx_menu_row(*item, ui_scale, palette, on_action));
            }
        }
    }
    card
}

fn render_menu_icon(icon: ContextMenuIcon, size_px: f32, color: gpui_kit::Hsla) -> AnyElement {
    match icon {
        ContextMenuIcon::App(ic) => app_icon(ic, size_px, color),
        ContextMenuIcon::Kit(ic) => kit_icon(ic, size_px, color),
    }
}

type MenuRowClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

fn render_ctx_menu_row(
    item: ContextMenuItem,
    ui_scale: f32,
    palette: &ThemePalette,
    on_action: &ContextActionDispatch,
) -> AnyElement {
    let is_primary = item.style == ContextMenuItemStyle::PrimaryDefault;
    let (base_bg, hover_bg, icon_fg, text_fg, weight, keycap_bg) = match item.style {
        ContextMenuItemStyle::PrimaryDefault => (
            palette.accent_blue_soft,
            palette.bg_selected,
            palette.accent_blue,
            palette.accent_blue,
            ui_weight_bold(),
            palette.bg_selected_keycap,
        ),
        ContextMenuItemStyle::Standard => (
            gpui_kit::transparent_black(),
            palette.bg_hover,
            palette.text_secondary,
            palette.text_primary,
            FontWeight::MEDIUM,
            palette.bg_surface,
        ),
        ContextMenuItemStyle::Danger => (
            palette.accent_red_soft.opacity(0.78),
            palette.accent_red_soft,
            palette.accent_red,
            palette.accent_red,
            ui_weight_bold(),
            palette.bg_surface,
        ),
    };

    let action = item.action;
    let cb_main = Rc::clone(on_action);
    let on_row_click: MenuRowClickHandler = Box::new(move |_, win, cx| {
        cb_main(action.clone(), win, cx);
    });

    let right_accessory: Option<AnyElement> = if let Some(pin_id) = item.inline_pin_reorder_for {
        let mk_reorder_chip =
            |chip_id: &'static str, symbol: &'static str, dir: PinMoveDirection| {
                let cb_chip = Rc::clone(on_action);
                div()
                    .id(chip_id)
                    .cursor_pointer()
                    .px(px(spx(ui_scale, 5.0)))
                    .py(px(spx(ui_scale, 2.0)))
                    .rounded(px(spx(ui_scale, 5.0)))
                    .bg(palette.bg_surface)
                    .hover(|s| {
                        s.bg(palette.accent_blue_soft)
                            .text_color(palette.accent_blue)
                    })
                    .font_family(inter_font_family())
                    .text_size(px(spx(ui_scale, 9.0)))
                    .line_height(px(spx(ui_scale, 11.0)))
                    .font_weight(FontWeight::BOLD)
                    .text_color(palette.text_secondary)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, win, cx| {
                        cx.stop_propagation();
                        cb_chip(
                            ContextMenuAction::ClipMovePinned {
                                id: pin_id,
                                direction: dir,
                            },
                            win,
                            cx,
                        );
                    })
                    .child(symbol)
            };
        Some(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 3.0)))
                .child(mk_reorder_chip("ctx-pin-up", "↑", PinMoveDirection::Up))
                .child(mk_reorder_chip("ctx-pin-down", "↓", PinMoveDirection::Down))
                .child(mk_reorder_chip("ctx-pin-first", "⤒", PinMoveDirection::Top))
                .into_any_element(),
        )
    } else if is_primary && item.shortcut.as_deref() == Some("↵") {
        Some(enter_keycap_pill(KeycapTone::Selected, ui_scale, palette))
    } else {
        item.shortcut.map(|sc| {
            div()
                .flex_shrink_0()
                .px(px(spx(ui_scale, 4.5)))
                .py(px(spx(ui_scale, 1.0)))
                .rounded(px(spx(ui_scale, 4.0)))
                .bg(keycap_bg)
                .font_family(inter_font_family())
                .text_size(px(spx(ui_scale, 8.5)))
                .line_height(px(spx(ui_scale, 11.0)))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text_muted)
                .child(sc)
                .into_any_element()
        })
    };

    let item_id = item.id;
    div()
        .id(item_id)
        .debug_selector(move || item_id.to_owned())
        .cursor_pointer()
        .w_full()
        .h(px(spx(ui_scale, CONTEXT_MENU_ITEM_H)))
        .px(px(spx(ui_scale, 8.0)))
        .rounded(px(spx(ui_scale, 7.0)))
        .bg(base_bg)
        .hover(move |s| s.bg(hover_bg))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spx(ui_scale, 6.0)))
        .on_click(on_row_click)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 7.0)))
                .child(render_menu_icon(item.icon, spx(ui_scale, 12.5), icon_fg))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(spx(ui_scale, 10.5)))
                        .line_height(px(spx(ui_scale, 14.0)))
                        .font_weight(weight)
                        .text_color(text_fg)
                        .truncate()
                        .child(item.label),
                ),
        )
        .when_some(right_accessory, |el, node| el.child(node))
        .into_any_element()
}

pub(crate) fn build_context_menu(row: &RowEntry, allow_jump_to_timeline: bool) -> BuiltContextMenu {
    let zh = is_zh_locale();
    match row {
        RowEntry::Clip(summary) => {
            let id = summary.id;
            let ocr_text = summary.ocr_text.trim();
            let is_text = matches!(summary.kind, ClipKind::Text | ClipKind::RichText);

            let mut paste_group = vec![ContextMenuItem::new(
                "ctx-paste",
                ContextMenuIcon::App(AppIcon::Paste),
                crate::t!("footer.key_paste").to_string(),
                Some(action_badge(ShortcutAction::PasteOrAutofill)),
                ContextMenuItemStyle::PrimaryDefault,
                ContextMenuAction::ClipPaste { id, plain: false },
            )];
            if is_text {
                paste_group.push(ContextMenuItem::standard(
                    "ctx-paste-plain",
                    ContextMenuIcon::App(AppIcon::Text),
                    crate::t!("context_menu.paste_plain").to_string(),
                    Some(action_badge(ShortcutAction::PastePlainOrPasswordOnly)),
                    ContextMenuAction::ClipPaste { id, plain: true },
                ));
            }
            paste_group.push(ContextMenuItem::standard(
                "ctx-copy-only",
                ContextMenuIcon::App(AppIcon::Copy),
                crate::t!("context_menu.copy_only").to_string(),
                Some(action_badge(ShortcutAction::CopyOnly)),
                ContextMenuAction::ClipCopyOnly(id),
            ));
            if summary.kind == ClipKind::Files {
                paste_group.push(ContextMenuItem::standard(
                    "ctx-copy-paths",
                    ContextMenuIcon::Kit(KitIcon::Folder),
                    crate::t!("context_menu.copy_file_paths").to_string(),
                    None,
                    ContextMenuAction::ClipCopyFilePaths(id),
                ));
            }

            let mut manage_group = Vec::with_capacity(5);
            if allow_jump_to_timeline {
                manage_group.push(ContextMenuItem::standard(
                    "ctx-jump-timeline",
                    ContextMenuIcon::App(AppIcon::Clock),
                    crate::t!("context_menu.jump_to_timeline").to_string(),
                    None,
                    ContextMenuAction::ClipJumpToTimeline(id),
                ));
            }
            manage_group.extend([
                ContextMenuItem::standard(
                    "ctx-pin-screen",
                    ContextMenuIcon::App(AppIcon::PinScreen),
                    crate::t!("context_menu.pin_to_screen").to_string(),
                    Some(action_badge(ShortcutAction::PinToScreen)),
                    ContextMenuAction::ClipPinToScreen(id),
                ),
                ContextMenuItem {
                    id: "ctx-top-pin",
                    icon: ContextMenuIcon::Kit(KitIcon::Pin),
                    label: if summary.is_top_pinned() {
                        if zh {
                            "已固定顶部 · 排序".to_owned()
                        } else {
                            "Pinned · Reorder".to_owned()
                        }
                    } else {
                        crate::t!("context_menu.pin_top").to_string()
                    },
                    shortcut: (!summary.is_top_pinned())
                        .then(|| action_badge(ShortcutAction::ToggleTopPin)),
                    style: ContextMenuItemStyle::Standard,
                    inline_pin_reorder_for: summary.is_top_pinned().then_some(id),
                    action: ContextMenuAction::ClipToggleTopPin {
                        id,
                        is_top_pinned: summary.is_top_pinned(),
                    },
                },
                ContextMenuItem::standard(
                    "ctx-favorite",
                    ContextMenuIcon::Kit(if summary.is_pinned {
                        KitIcon::StarFill
                    } else {
                        KitIcon::Star
                    }),
                    if summary.is_pinned {
                        crate::t!("context_menu.unfavorite").to_string()
                    } else {
                        crate::t!("context_menu.favorite").to_string()
                    },
                    Some(action_badge(ShortcutAction::ToggleFavorite)),
                    ContextMenuAction::ClipToggleFavorite(id),
                ),
            ]);
            if !ocr_text.is_empty() {
                manage_group.push(ContextMenuItem::standard(
                    "ctx-copy-ocr",
                    ContextMenuIcon::Kit(KitIcon::ScanText),
                    crate::t!("context_menu.copy_ocr").to_string(),
                    Some(action_badge(ShortcutAction::CopyOcrText)),
                    ContextMenuAction::ClipCopyOcr(ocr_text.to_owned()),
                ));
            }

            let mut edit_group = Vec::with_capacity(2);
            if is_text {
                edit_group.push(ContextMenuItem::standard(
                    "ctx-edit-content",
                    ContextMenuIcon::App(AppIcon::Edit),
                    crate::t!("context_menu.edit_content").to_string(),
                    Some(action_badge(ShortcutAction::EditContentOrVault)),
                    ContextMenuAction::ClipEditContent,
                ));
            } else {
                edit_group.push(ContextMenuItem::standard(
                    "ctx-alias",
                    ContextMenuIcon::App(AppIcon::Edit),
                    crate::t!("context_menu.edit_alias").to_string(),
                    Some(action_badge(ShortcutAction::EditAlias)),
                    ContextMenuAction::ClipEditAlias,
                ));
            }
            edit_group.push(ContextMenuItem::standard(
                "ctx-group",
                ContextMenuIcon::Kit(KitIcon::Folder),
                if is_text {
                    if zh {
                        "备注 / 分组 / #标签…".to_owned()
                    } else {
                        "Note, Group & #Tags…".to_owned()
                    }
                } else {
                    format!(
                        "{} / {}…",
                        crate::t!("context_menu.assign_group"),
                        crate::t!("tags.context_manage")
                    )
                },
                Some(action_badge(ShortcutAction::MoveToGroup)),
                ContextMenuAction::ClipAssignGroup,
            ));

            let mut sections = vec![ContextMenuSection::Group(paste_group)];
            if is_text {
                sections.push(ContextMenuSection::CleanPasteBlock { id });
            }
            sections.push(ContextMenuSection::Group(manage_group));
            sections.push(ContextMenuSection::Group(edit_group));
            sections.push(ContextMenuSection::DangerItem(Box::new(
                ContextMenuItem::new(
                    "ctx-del",
                    ContextMenuIcon::Kit(KitIcon::Trash),
                    crate::t!("context_menu.delete").to_string(),
                    Some(action_badge(ShortcutAction::DeleteItem)),
                    ContextMenuItemStyle::Danger,
                    ContextMenuAction::ClipDelete(id),
                ),
            )));

            BuiltContextMenu {
                base_width: if is_text {
                    TEXT_HISTORY_CONTEXT_MENU_WIDTH
                } else {
                    COMPACT_HISTORY_CONTEXT_MENU_WIDTH
                },
                section_gap: CONTEXT_MENU_SECTION_GAP,
                sections,
            }
        }
        RowEntry::Vault(entry) => {
            let header = if zh {
                "账号凭证右键菜单".to_owned()
            } else {
                "Credential Actions".to_owned()
            };
            let del_label = if zh {
                "删除凭证".to_owned()
            } else {
                crate::t!("context_menu.delete").to_string()
            };
            let main_group = vec![
                ContextMenuItem::new(
                    "ctx-v-autofill",
                    ContextMenuIcon::App(AppIcon::Bolt),
                    crate::t!("context_menu.autofill").to_string(),
                    Some(action_badge(ShortcutAction::PasteOrAutofill)),
                    ContextMenuItemStyle::PrimaryDefault,
                    ContextMenuAction::VaultAutofill {
                        id: entry.id,
                        action: AutofillAction::FullSequence,
                    },
                ),
                ContextMenuItem::standard(
                    "ctx-v-user",
                    ContextMenuIcon::Kit(KitIcon::User),
                    crate::t!("context_menu.paste_user").to_string(),
                    Some(action_badge(ShortcutAction::PasteVaultUsername)),
                    ContextMenuAction::VaultAutofill {
                        id: entry.id,
                        action: AutofillAction::UsernameOnly,
                    },
                ),
                ContextMenuItem::standard(
                    "ctx-v-pass",
                    ContextMenuIcon::App(AppIcon::Key),
                    crate::t!("context_menu.paste_pass").to_string(),
                    Some(action_badge(ShortcutAction::PastePlainOrPasswordOnly)),
                    ContextMenuAction::VaultAutofill {
                        id: entry.id,
                        action: AutofillAction::PasswordOnly,
                    },
                ),
                ContextMenuItem::standard(
                    "ctx-v-edit",
                    ContextMenuIcon::App(AppIcon::Edit),
                    crate::t!("context_menu.edit_vault").to_string(),
                    Some(action_badge(ShortcutAction::EditContentOrVault)),
                    ContextMenuAction::VaultEdit(entry.clone()),
                ),
            ];

            BuiltContextMenu {
                base_width: VAULT_CONTEXT_MENU_WIDTH,
                section_gap: VAULT_MENU_SECTION_GAP,
                sections: vec![
                    ContextMenuSection::Header(header),
                    ContextMenuSection::Group(main_group),
                    ContextMenuSection::DangerItem(Box::new(ContextMenuItem::new(
                        "ctx-v-del",
                        ContextMenuIcon::Kit(KitIcon::Trash),
                        del_label,
                        Some(action_badge(ShortcutAction::DeleteItem)),
                        ContextMenuItemStyle::Danger,
                        ContextMenuAction::VaultDelete(entry.id),
                    ))),
                ],
            }
        }
    }
}

pub(crate) fn compute_context_menu_height(menu: &BuiltContextMenu, ui_scale: f32) -> f32 {
    let outer_pad = spx(ui_scale, CONTEXT_MENU_OUTER_PAD) * 2.0;
    if menu.sections.is_empty() {
        return outer_pad;
    }
    let group_pad = spx(ui_scale, CONTEXT_MENU_GROUP_PAD) * 2.0;
    let item_h = spx(ui_scale, CONTEXT_MENU_ITEM_H);
    let item_gap = spx(ui_scale, CONTEXT_MENU_ITEM_GAP);
    let sec_gap = spx(ui_scale, menu.section_gap);

    let sections_h: f32 = menu
        .sections
        .iter()
        .map(|sec| match sec {
            ContextMenuSection::Header(_) => spx(ui_scale, VAULT_MENU_HEADER_H),
            ContextMenuSection::Group(items) => {
                if items.is_empty() {
                    0.0
                } else {
                    group_pad
                        + items.len() as f32 * item_h
                        + items.len().saturating_sub(1) as f32 * item_gap
                }
            }
            ContextMenuSection::CleanPasteBlock { .. } => {
                compute_clean_transform_block_height(ui_scale)
            }
            ContextMenuSection::DangerItem(_) => item_h,
        })
        .sum();

    outer_pad + sections_h + menu.sections.len().saturating_sub(1) as f32 * sec_gap
}

pub(super) fn compute_context_menu_layout(
    menu: &BuiltContextMenu,
    ui_scale: f32,
    raw_x: f32,
    raw_y: f32,
    win_w: f32,
    win_h: f32,
) -> ContextMenuLayout {
    let margin = spx(ui_scale, CONTEXT_MENU_MARGIN);
    let width = spx(ui_scale, menu.base_width).min((win_w - margin * 2.0).max(160.0));
    let height = compute_context_menu_height(menu, ui_scale);
    let max_left = (win_w - width - margin).max(margin);
    let max_top = (win_h - height - margin).max(margin);
    let left = raw_x.clamp(margin, max_left);
    let flipped_upward = raw_y + height + margin > win_h;
    let preferred_top = if flipped_upward {
        raw_y - height
    } else {
        raw_y
    };
    let top = preferred_top.clamp(margin, max_top);
    ContextMenuLayout {
        left,
        top,
        width,
        height,
        flipped_upward,
    }
}

#[cfg(test)]
mod tests {
    use cbx_model::{
        ClipRowMeta, LayoutSpec, SmartSubtype, VaultCategory, VaultEntryId, VaultRowMeta,
    };

    use super::*;

    fn sample_clip_summary(kind: ClipKind, ocr_text: &str, pinned_top: bool) -> Box<ClipRowMeta> {
        Box::new(ClipRowMeta {
            id: ClipItemId(1),
            content_hash: "abc".to_owned(),
            kind,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: "hello".to_owned(),
            alias: String::new(),
            ocr_text: ocr_text.to_owned(),
            thumb_ref: None,
            source_app_name: Some("App".to_owned()),
            is_pinned: false,
            pin_order: pinned_top.then_some(1),
            group_id: None,
            use_count: 1,
            byte_size: 5,
            meta_json: String::new(),
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
            sync_uuid: String::new(),
            derived_text: None,
            has_native_formats: false,
            tags: Vec::new(),
            match_snippet: None,
        })
    }

    fn sample_vault_row() -> VaultRowMeta {
        VaultRowMeta {
            id: VaultEntryId(7),
            title: "GitHub".to_owned(),
            username: "alice".to_owned(),
            login_url: "https://github.com/login".to_owned(),
            category: VaultCategory::Work,
            has_totp: true,
            note: String::new(),
            auto_submit: true,
            pinyin_index: String::new(),
            updated_at_ms: 1_700_000_000_000,
        }
    }

    fn has_item_id(menu: &BuiltContextMenu, target: &str) -> bool {
        menu.sections.iter().any(|sec| match sec {
            ContextMenuSection::Group(items) => items.iter().any(|it| it.id == target),
            ContextMenuSection::DangerItem(it) => it.id == target,
            _ => false,
        })
    }

    #[test]
    fn context_menu_entries_match_grouped_history_and_vault_specs() {
        let img_menu = build_context_menu(
            &RowEntry::Clip(sample_clip_summary(ClipKind::Image, "", false)),
            false,
        );
        assert_eq!(img_menu.base_width, COMPACT_HISTORY_CONTEXT_MENU_WIDTH);
        // Image menu intelligently omits plain-text paste, text-clean strip, and timeline jump in unfiltered view.
        assert!(!has_item_id(&img_menu, "ctx-paste-plain"));
        assert!(!has_item_id(&img_menu, "ctx-jump-timeline"));
        assert!(
            !img_menu
                .sections
                .iter()
                .any(|s| matches!(s, ContextMenuSection::CleanPasteBlock { .. }))
        );

        let filtered_img_menu = build_context_menu(
            &RowEntry::Clip(sample_clip_summary(ClipKind::Image, "", false)),
            true,
        );
        assert!(has_item_id(&filtered_img_menu, "ctx-jump-timeline"));

        let file_menu = build_context_menu(
            &RowEntry::Clip(sample_clip_summary(ClipKind::Files, "", false)),
            false,
        );
        assert_eq!(file_menu.base_width, COMPACT_HISTORY_CONTEXT_MENU_WIDTH);
        assert!(has_item_id(&file_menu, "ctx-copy-paths"));
        assert!(!has_item_id(&file_menu, "ctx-paste-plain"));

        let text_menu = build_context_menu(
            &RowEntry::Clip(sample_clip_summary(ClipKind::Text, "ocr snippet", true)),
            true,
        );
        assert_eq!(text_menu.base_width, TEXT_HISTORY_CONTEXT_MENU_WIDTH);
        assert!(
            text_menu
                .sections
                .iter()
                .any(|s| matches!(s, ContextMenuSection::CleanPasteBlock { .. }))
        );
        assert!(has_item_id(&text_menu, "ctx-jump-timeline"));
        assert!(has_item_id(&text_menu, "ctx-edit-content"));
        assert!(has_item_id(&text_menu, "ctx-copy-ocr"));
        // Top-pinned item attaches inline reorder chips directly onto `ctx-top-pin`.
        let top_pin_has_reorder = text_menu.sections.iter().any(|sec| match sec {
            ContextMenuSection::Group(items) => items.iter().any(|it| {
                it.id == "ctx-top-pin" && it.inline_pin_reorder_for == Some(ClipItemId(1))
            }),
            _ => false,
        });
        assert!(top_pin_has_reorder);

        let vault_menu = build_context_menu(&RowEntry::Vault(sample_vault_row()), true);
        assert_eq!(vault_menu.base_width, VAULT_CONTEXT_MENU_WIDTH);
        assert!(!has_item_id(&vault_menu, "ctx-jump-timeline"));
        assert!(has_item_id(&vault_menu, "ctx-v-autofill"));
        assert!(has_item_id(&vault_menu, "ctx-v-del"));
    }

    #[test]
    fn context_menu_bottom_click_flips_upward_without_clipping_delete_item() {
        let menu = build_context_menu(
            &RowEntry::Clip(sample_clip_summary(ClipKind::Text, "ocr text", false)),
            false,
        );
        let layout = compute_context_menu_layout(
            &menu,
            1.0,
            260.0,
            390.0,
            LayoutSpec::WINDOW_SLIM_WIDTH,
            LayoutSpec::WINDOW_HEIGHT,
        );
        assert!(layout.flipped_upward);
        assert!(
            layout.left >= CONTEXT_MENU_MARGIN
                && layout.left + layout.width
                    <= LayoutSpec::WINDOW_SLIM_WIDTH - CONTEXT_MENU_MARGIN
        );
        assert!(
            layout.top >= CONTEXT_MENU_MARGIN
                && layout.top + layout.height <= LayoutSpec::WINDOW_HEIGHT - CONTEXT_MENU_MARGIN
        );

        let upper = compute_context_menu_layout(
            &menu,
            1.0,
            80.0,
            24.0,
            LayoutSpec::WINDOW_DUAL_WIDTH,
            LayoutSpec::WINDOW_HEIGHT,
        );
        assert!(!upper.flipped_upward);
        assert_eq!(upper.top, 24.0);
        assert_eq!(upper.left, 80.0);
    }

    #[test]
    fn property_context_menu_layout_stays_within_panel_bounds_across_clicks_and_scales() {
        let rows = [
            RowEntry::Clip(sample_clip_summary(ClipKind::Text, "", false)),
            RowEntry::Clip(sample_clip_summary(ClipKind::Image, "ocr", true)),
            RowEntry::Vault(sample_vault_row()),
        ];

        for row in &rows {
            for allow_jump in [false, true] {
                let menu = build_context_menu(row, allow_jump);
                for ui_scale in [0.9_f32, 1.0, 1.15] {
                    let margin = spx(ui_scale, CONTEXT_MENU_MARGIN);
                    for (win_w, win_h) in [(768.0_f32, 480.0_f32), (960.0, 640.0), (540.0, 420.0)] {
                        for raw_x in [
                            -20.0_f32,
                            0.0,
                            120.0,
                            win_w * 0.5,
                            win_w - 8.0,
                            win_w + 40.0,
                        ] {
                            for raw_y in [-20.0_f32, 16.0, win_h * 0.5, win_h - 12.0, win_h + 40.0]
                            {
                                let layout = compute_context_menu_layout(
                                    &menu, ui_scale, raw_x, raw_y, win_w, win_h,
                                );
                                assert!(
                                    layout.left >= margin - 0.01,
                                    "left {} below margin {margin} for {win_w}x{win_h}",
                                    layout.left
                                );
                                assert!(
                                    layout.left + layout.width <= win_w - margin + 0.01,
                                    "right overflow ({} + {} > {})",
                                    layout.left,
                                    layout.width,
                                    win_w - margin
                                );
                                assert!(
                                    layout.top >= margin - 0.01,
                                    "top {} below margin {margin}",
                                    layout.top
                                );
                                if layout.height + margin * 2.0 <= win_h {
                                    assert!(
                                        layout.top + layout.height <= win_h - margin + 0.01,
                                        "bottom overflow ({} + {} > {})",
                                        layout.top,
                                        layout.height,
                                        win_h - margin
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
