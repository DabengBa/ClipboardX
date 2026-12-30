//! Zero-border elevated context menus (clipboard history and account vault) built strictly
//! from uniform horizontal single-row items, omitting pin/favorite actions already visible
//! inline on list rows, and exposing a hover-triggered cascading submenu for text cleaning.

use std::rc::Rc;

use cbx_domain::AutofillAction;
use cbx_domain::{
    ClipItemId, ClipKind, DsRadius, DsType, PinMoveDirection, ShortcutAction, TextTransformKind,
    VaultEntryId, VaultRowMeta,
};
use cbx_ui_primitives::{
    AppIcon, KeycapTone, KitIcon, ThemePalette, app_icon, enter_keycap_pill, inter_font_family,
    keycap_pill, kit_icon, reset_blind_drag_click_guard, spx, was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, ClickEvent, Context, FontWeight, MouseButton, Window, div, px};

use cbx_ui_core::platform_bridge::primary_modifier_is_command;

use super::clean_transform_strip::{ContextActionDispatch, clip_supports_text_clean};
use super::{HistoryPanel, RowEntry};

pub type CleanSubmenuHoverCb = Rc<dyn Fn(bool, &mut Window, &mut App)>;

pub const HISTORY_CONTEXT_MENU_WIDTH: f32 = 208.0;
pub const VAULT_CONTEXT_MENU_WIDTH: f32 = 200.0;
pub(super) const CONTEXT_MENU_OUTER_PAD: f32 = 6.0;
pub(super) const CONTEXT_MENU_ITEM_H: f32 = 26.0;
pub(super) const CONTEXT_MENU_ROW_GAP: f32 = 2.0;
pub(super) const CONTEXT_MENU_DIVIDER_H: f32 = 1.0;
pub(super) const VAULT_MENU_HEADER_H: f32 = 18.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMenuIcon {
    App(AppIcon),
    Kit(KitIcon),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMenuItemStyle {
    PrimaryDefault,
    Standard,
    Danger,
}

#[derive(Debug, Clone)]
pub enum ContextMenuAction {
    ClipPaste {
        id: ClipItemId,
        plain: bool,
    },
    ClipCopyOnly(ClipItemId),
    ClipCopyFilePaths(ClipItemId),
    OpenTextCleanSubmenu,
    ClipCleanTransform {
        intent: crate::CapturedClipIntent,
        kind: TextTransformKind,
        copy_only: bool,
    },
    ClipPinToScreen(ClipItemId),
    ClipJumpToTimeline(ClipItemId),
    ClipMovePinned {
        id: ClipItemId,
        direction: PinMoveDirection,
    },
    ClipCopyOcr(String),
    ClipEditAlias,
    ClipAssignGroup,
    ClipEditContent,
    ClipOpenExternalEditor(ClipItemId),
    ClipDelete(ClipItemId),
    VaultAutofill {
        id: VaultEntryId,
        action: AutofillAction,
    },
    VaultEdit(VaultRowMeta),
    VaultDelete(VaultEntryId),
}

#[derive(Debug, Clone)]
pub struct ContextMenuItem {
    pub id: &'static str,
    pub(super) icon: ContextMenuIcon,
    pub(super) label: String,
    pub shortcut: Option<String>,
    pub(super) has_chevron: bool,
    pub(super) style: ContextMenuItemStyle,
    pub(super) action: ContextMenuAction,
}

impl ContextMenuItem {
    fn new(
        id: &'static str,
        icon: ContextMenuIcon,
        label: String,
        shortcut: Option<String>,
        has_chevron: bool,
        style: ContextMenuItemStyle,
        action: ContextMenuAction,
    ) -> Self {
        Self {
            id,
            icon,
            label,
            shortcut,
            has_chevron,
            style,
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
            false,
            ContextMenuItemStyle::Standard,
            action,
        )
    }
}

#[derive(Debug, Clone)]
pub enum ContextMenuSection {
    Header(String),
    Item(Box<ContextMenuItem>),
    PinReorderRow { id: ClipItemId },
    Divider,
}

#[derive(Debug, Clone)]
pub struct BuiltContextMenu {
    pub base_width: f32,
    pub sections: Vec<ContextMenuSection>,
    pub clean_source: Option<(ClipItemId, String)>,
    pub clean_intent: Option<crate::CapturedClipIntent>,
}

fn action_badge(action: ShortcutAction) -> String {
    action.menu_badge(primary_modifier_is_command()).to_owned()
}

impl HistoryPanel {
    /// Consume only the latest click on the same immutable list snapshot.
    pub fn take_external_context_menu(
        &mut self,
        request_id: u64,
        row_index: usize,
        cx: &mut Context<'_, Self>,
    ) -> Option<BuiltContextMenu> {
        let (_, rendered) = self
            .pending_context_open
            .take_if(|(id, _)| *id == request_id)?;
        if self.external_context_anchor_row != Some(row_index) {
            return None;
        }
        let menu = (self.is_slim
            && self.active_index == Some(row_index)
            && rendered.ptr_eq(&std::rc::Rc::downgrade(&self.rows))
            && self.is_query_settled_for_activation())
        .then(|| self.build_context_menu_for_row(row_index))
        .flatten()
        .filter(|menu| !menu.sections.is_empty());
        if menu.is_none() {
            self.set_external_context_anchor_row(None, cx);
        }
        menu
    }

    /// Builds the context-menu specification for row `row_index`, if valid.
    pub fn build_context_menu_for_row(&self, row_index: usize) -> Option<BuiltContextMenu> {
        let row = self.rows.get(row_index)?;
        let selected_full_text = self
            .selected_item
            .as_ref()
            .map(|it| (it.summary.id, it.full_text.as_str()));
        let mut menu = build_context_menu_with_source(
            row,
            self.can_jump_row_to_timeline(row),
            selected_full_text,
        );
        if let Some((id, _)) = menu.clean_source.as_ref() {
            menu.clean_intent = Some(self.capture_clip_intent_for_id(*id)?);
        }
        Some(menu)
    }

    /// Executes an action chosen from the external context-menu popup window.
    pub fn execute_external_context_action(
        &mut self,
        action: ContextMenuAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.execute_context_menu_action(action, window, cx);
    }
}

/// Renders the shared borderless `r=12 bg_window` context-menu card consumed by both the
/// external popup window (with optional hover cascading submenu hooks) and headless tests.
pub fn render_standalone_context_menu_card(
    built: &BuiltContextMenu,
    clean_submenu_open: bool,
    submenu_opens_left: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    on_action: &ContextActionDispatch,
    on_clean_submenu_hover: Option<&CleanSubmenuHoverCb>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let mut card = div()
        .id("context-menu-card")
        .debug_selector(|| "context-menu-card".to_owned())
        .rounded(px(spx(ui_scale, DsRadius::PANEL)))
        .bg(palette.bg_window)
        .shadow(palette.popover_shadows())
        .p(px(spx(ui_scale, CONTEXT_MENU_OUTER_PAD)))
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, CONTEXT_MENU_ROW_GAP)))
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
                        .px(px(spx(ui_scale, 8.0)))
                        .flex()
                        .items_center()
                        .text_size(px(spx(ui_scale, DsType::CAPTION_PX)))
                        .line_height(px(spx(ui_scale, DsType::CAPTION_LH)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_placeholder)
                        .child(title),
                );
            }
            ContextMenuSection::Item(item) => {
                card = card.child(render_ctx_menu_row(
                    *item,
                    clean_submenu_open,
                    submenu_opens_left,
                    ui_scale,
                    palette,
                    on_action,
                    on_clean_submenu_hover,
                ));
            }
            ContextMenuSection::PinReorderRow { id } => {
                card = card.child(render_pin_reorder_row(
                    id,
                    ui_scale,
                    palette,
                    on_action,
                    on_clean_submenu_hover,
                ));
            }
            ContextMenuSection::Divider => {
                card = card.child(
                    div()
                        .w_full()
                        .h(px(spx(ui_scale, CONTEXT_MENU_DIVIDER_H)))
                        .bg(palette.divider_subtle),
                );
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

fn render_pin_reorder_row(
    pin_id: ClipItemId,
    ui_scale: f32,
    palette: &ThemePalette,
    on_action: &ContextActionDispatch,
    on_clean_submenu_hover: Option<&CleanSubmenuHoverCb>,
) -> AnyElement {
    let mk_reorder_chip = |chip_id: &'static str, symbol: &'static str, dir: PinMoveDirection| {
        let cb_chip = Rc::clone(on_action);
        div()
            .id(chip_id)
            .debug_selector(move || chip_id.to_owned())
            .cursor_pointer()
            .px(px(spx(ui_scale, 5.0)))
            .py(px(spx(ui_scale, 2.0)))
            .rounded(px(spx(ui_scale, DsRadius::KEYCAP)))
            .bg(palette.bg_keycap)
            .hover(|s| {
                s.bg(palette.accent_blue_soft)
                    .text_color(palette.accent_blue_ink)
            })
            .font_family(inter_font_family())
            .text_size(px(spx(ui_scale, DsType::MICRO_PX)))
            .line_height(px(spx(ui_scale, DsType::MICRO_LH)))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.text_secondary)
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                reset_blind_drag_click_guard();
                cx.stop_propagation();
            })
            .on_click(move |_, win, cx| {
                cx.stop_propagation();
                if !was_blind_drag_consumed() {
                    cb_chip(
                        ContextMenuAction::ClipMovePinned {
                            id: pin_id,
                            direction: dir,
                        },
                        win,
                        cx,
                    );
                }
            })
            .child(symbol)
    };

    let row = div()
        .id("ctx-pin-reorder-row")
        .debug_selector(|| "ctx-pin-reorder-row".to_owned())
        .w_full()
        .h(px(spx(ui_scale, CONTEXT_MENU_ITEM_H)))
        .px(px(spx(ui_scale, 8.0)))
        .rounded(px(spx(ui_scale, DsRadius::PILL)))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spx(ui_scale, 6.0)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 8.0)))
                .child(kit_icon(
                    KitIcon::Pin,
                    spx(ui_scale, 13.0),
                    palette.accent_blue_ink,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(spx(ui_scale, DsType::SUB_PX)))
                        .line_height(px(spx(ui_scale, DsType::SUB_LH)))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(palette.text_secondary)
                        .child(cbx_config::t!("context_menu.pin_reorder").to_string()),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 3.0)))
                .child(mk_reorder_chip("ctx-pin-up", "↑", PinMoveDirection::Up))
                .child(mk_reorder_chip("ctx-pin-down", "↓", PinMoveDirection::Down))
                .child(mk_reorder_chip("ctx-pin-first", "⤒", PinMoveDirection::Top)),
        );

    if let Some(hover_cb) = on_clean_submenu_hover {
        let cb = Rc::clone(hover_cb);
        row.on_hover(move |hovered, win, cx| {
            if *hovered {
                cb(false, win, cx);
            }
        })
        .into_any_element()
    } else {
        row.into_any_element()
    }
}

type MenuRowClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

fn render_ctx_menu_row(
    item: ContextMenuItem,
    clean_submenu_open: bool,
    submenu_opens_left: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    on_action: &ContextActionDispatch,
    on_clean_submenu_hover: Option<&CleanSubmenuHoverCb>,
) -> AnyElement {
    let is_clean_trigger = matches!(item.action, ContextMenuAction::OpenTextCleanSubmenu);
    let is_primary = item.style == ContextMenuItemStyle::PrimaryDefault;
    let active_clean_row = is_clean_trigger && clean_submenu_open;
    let (base_bg, hover_bg, icon_fg, text_fg, weight) = if active_clean_row {
        (
            palette.accent_blue_soft,
            palette.accent_blue_soft,
            palette.accent_blue_ink,
            palette.accent_blue_ink,
            FontWeight::MEDIUM,
        )
    } else {
        match item.style {
            ContextMenuItemStyle::PrimaryDefault => (
                palette.accent_blue_soft,
                palette.bg_selected,
                palette.accent_blue_ink,
                palette.accent_blue_ink,
                FontWeight::MEDIUM,
            ),
            ContextMenuItemStyle::Standard => (
                gpui_kit::transparent_black(),
                palette.bg_hover,
                palette.text_secondary,
                palette.text_primary,
                FontWeight::NORMAL,
            ),
            ContextMenuItemStyle::Danger => (
                gpui_kit::transparent_black(),
                palette.accent_red_soft,
                palette.accent_red_ink,
                palette.accent_red_ink,
                FontWeight::NORMAL,
            ),
        }
    };

    let action = item.action;
    let cb_main = Rc::clone(on_action);
    let on_row_click: MenuRowClickHandler = Box::new(move |_, win, cx| {
        if !was_blind_drag_consumed() {
            cb_main(action.clone(), win, cx);
        }
    });

    let right_accessory: Option<AnyElement> = if item.has_chevron {
        Some(kit_icon(
            if submenu_opens_left {
                KitIcon::ChevronLeft
            } else {
                KitIcon::ChevronRight
            },
            spx(ui_scale, 12.0),
            if active_clean_row {
                palette.accent_blue_ink
            } else {
                palette.text_placeholder
            },
        ))
    } else if is_primary && item.shortcut.as_deref() == Some("↵") {
        Some(enter_keycap_pill(KeycapTone::Selected, ui_scale, palette))
    } else {
        item.shortcut.map(|sc| {
            keycap_pill(
                &sc,
                KeycapTone::Default,
                DsType::MICRO_PX,
                ui_scale,
                palette,
            )
        })
    };

    let item_id = item.id;
    let row = div()
        .id(item_id)
        .debug_selector(move || item_id.to_owned())
        .cursor_pointer()
        .w_full()
        .h(px(spx(ui_scale, CONTEXT_MENU_ITEM_H)))
        .px(px(spx(ui_scale, 8.0)))
        .rounded(px(spx(ui_scale, DsRadius::PILL)))
        .bg(base_bg)
        .hover(move |s| s.bg(hover_bg))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spx(ui_scale, 6.0)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            reset_blind_drag_click_guard();
            cx.stop_propagation();
        })
        .on_click(on_row_click)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 8.0)))
                .child(render_menu_icon(item.icon, spx(ui_scale, 13.0), icon_fg))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(spx(ui_scale, DsType::SUB_PX)))
                        .line_height(px(spx(ui_scale, DsType::SUB_LH)))
                        .font_weight(weight)
                        .text_color(text_fg)
                        .truncate()
                        .child(item.label),
                ),
        )
        .when_some(right_accessory, |el, node| el.child(node));

    if let Some(hover_cb) = on_clean_submenu_hover {
        let cb = Rc::clone(hover_cb);
        row.on_hover(move |hovered, win, cx| {
            if is_clean_trigger {
                if *hovered {
                    cb(true, win, cx);
                }
            } else if *hovered {
                cb(false, win, cx);
            }
        })
        .into_any_element()
    } else {
        row.into_any_element()
    }
}

#[cfg(test)]
pub fn build_context_menu(row: &RowEntry, allow_jump_to_timeline: bool) -> BuiltContextMenu {
    build_context_menu_with_source(row, allow_jump_to_timeline, None)
}

pub fn build_context_menu_with_source(
    row: &RowEntry,
    allow_jump_to_timeline: bool,
    selected_full_text: Option<(ClipItemId, &str)>,
) -> BuiltContextMenu {
    match row {
        RowEntry::Clip(summary) => {
            let id = summary.id;
            let ocr_text = summary.ocr_text.trim();
            let supports_text_clean = clip_supports_text_clean(summary.kind, summary.subtype);

            let mut sections = Vec::with_capacity(13);
            sections.push(ContextMenuSection::Item(Box::new(ContextMenuItem::new(
                "ctx-paste",
                ContextMenuIcon::App(AppIcon::Paste),
                cbx_config::t!("footer.key_paste").to_string(),
                Some(action_badge(ShortcutAction::PasteOrAutofill)),
                false,
                ContextMenuItemStyle::PrimaryDefault,
                ContextMenuAction::ClipPaste { id, plain: false },
            ))));
            if supports_text_clean {
                sections.push(ContextMenuSection::Item(Box::new(
                    ContextMenuItem::standard(
                        "ctx-paste-plain",
                        ContextMenuIcon::App(AppIcon::Text),
                        cbx_config::t!("context_menu.paste_plain").to_string(),
                        Some(action_badge(ShortcutAction::PastePlainOrPasswordOnly)),
                        ContextMenuAction::ClipPaste { id, plain: true },
                    ),
                )));
            }
            sections.push(ContextMenuSection::Item(Box::new(
                ContextMenuItem::standard(
                    "ctx-copy-only",
                    ContextMenuIcon::App(AppIcon::Copy),
                    cbx_config::t!("context_menu.copy_only").to_string(),
                    Some(action_badge(ShortcutAction::CopyOnly)),
                    ContextMenuAction::ClipCopyOnly(id),
                ),
            )));
            if summary.kind == ClipKind::Files {
                sections.push(ContextMenuSection::Item(Box::new(
                    ContextMenuItem::standard(
                        "ctx-copy-paths",
                        ContextMenuIcon::Kit(KitIcon::Folder),
                        cbx_config::t!("context_menu.copy_file_paths").to_string(),
                        None,
                        ContextMenuAction::ClipCopyFilePaths(id),
                    ),
                )));
            }
            if !ocr_text.is_empty() {
                sections.push(ContextMenuSection::Item(Box::new(
                    ContextMenuItem::standard(
                        "ctx-copy-ocr",
                        ContextMenuIcon::Kit(KitIcon::ScanText),
                        cbx_config::t!("context_menu.copy_ocr").to_string(),
                        Some(action_badge(ShortcutAction::CopyOcrText)),
                        ContextMenuAction::ClipCopyOcr(ocr_text.to_owned()),
                    ),
                )));
            }
            if supports_text_clean {
                sections.push(ContextMenuSection::Item(Box::new(ContextMenuItem::new(
                    "ctx-open-clean-drilldown",
                    ContextMenuIcon::App(AppIcon::Sparkles),
                    cbx_config::t!("context_menu.clean_and_transform").to_string(),
                    None,
                    true,
                    ContextMenuItemStyle::Standard,
                    ContextMenuAction::OpenTextCleanSubmenu,
                ))));
            }

            sections.push(ContextMenuSection::Divider);

            sections.push(ContextMenuSection::Item(Box::new(
                ContextMenuItem::standard(
                    "ctx-pin-screen",
                    ContextMenuIcon::App(AppIcon::PinScreen),
                    cbx_config::t!("context_menu.pin_to_screen").to_string(),
                    Some(action_badge(ShortcutAction::PinToScreen)),
                    ContextMenuAction::ClipPinToScreen(id),
                ),
            )));
            sections.push(ContextMenuSection::Item(Box::new(
                ContextMenuItem::standard(
                    "ctx-group",
                    ContextMenuIcon::Kit(KitIcon::Folder),
                    cbx_config::t!("context_menu.organize_item").to_string(),
                    Some(action_badge(ShortcutAction::MoveToGroup)),
                    ContextMenuAction::ClipAssignGroup,
                ),
            )));

            if summary.is_top_pinned() {
                sections.push(ContextMenuSection::PinReorderRow { id });
            }
            if allow_jump_to_timeline {
                sections.push(ContextMenuSection::Item(Box::new(
                    ContextMenuItem::standard(
                        "ctx-jump-timeline",
                        ContextMenuIcon::App(AppIcon::Clock),
                        cbx_config::t!("context_menu.jump_to_timeline").to_string(),
                        None,
                        ContextMenuAction::ClipJumpToTimeline(id),
                    ),
                )));
            }

            if supports_text_clean {
                sections.push(ContextMenuSection::Item(Box::new(
                    ContextMenuItem::standard(
                        "ctx-edit-content",
                        ContextMenuIcon::App(AppIcon::Edit),
                        cbx_config::t!("context_menu.edit_content").to_string(),
                        Some(action_badge(ShortcutAction::EditContentOrVault)),
                        ContextMenuAction::ClipEditContent,
                    ),
                )));
                sections.push(ContextMenuSection::Item(Box::new(
                    ContextMenuItem::standard(
                        "ctx-open-external",
                        ContextMenuIcon::App(AppIcon::External),
                        cbx_config::t!("context_menu.open_external").to_string(),
                        None,
                        ContextMenuAction::ClipOpenExternalEditor(id),
                    ),
                )));
            } else {
                sections.push(ContextMenuSection::Item(Box::new(
                    ContextMenuItem::standard(
                        "ctx-alias",
                        ContextMenuIcon::App(AppIcon::Edit),
                        cbx_config::t!("context_menu.edit_alias").to_string(),
                        Some(action_badge(ShortcutAction::EditAlias)),
                        ContextMenuAction::ClipEditAlias,
                    ),
                )));
            }

            sections.push(ContextMenuSection::Divider);
            sections.push(ContextMenuSection::Item(Box::new(ContextMenuItem::new(
                "ctx-del",
                ContextMenuIcon::Kit(KitIcon::Trash),
                cbx_config::t!("context_menu.delete").to_string(),
                Some(action_badge(ShortcutAction::DeleteItem)),
                false,
                ContextMenuItemStyle::Danger,
                ContextMenuAction::ClipDelete(id),
            ))));

            let clean_source = supports_text_clean.then(|| {
                let raw = selected_full_text
                    .filter(|(sid, txt)| *sid == id && !txt.is_empty())
                    .map(|(_, txt)| txt)
                    .unwrap_or(summary.preview_text.as_str());
                let sample: String = raw.chars().take(240).collect();
                (id, sample)
            });

            BuiltContextMenu {
                base_width: HISTORY_CONTEXT_MENU_WIDTH,
                sections,
                clean_source,
                clean_intent: None,
            }
        }
        RowEntry::Vault(entry) => build_vault_context_menu(entry),
    }
}

fn build_vault_context_menu(entry: &VaultRowMeta) -> BuiltContextMenu {
    BuiltContextMenu {
        base_width: VAULT_CONTEXT_MENU_WIDTH,
        clean_source: None,
        clean_intent: None,
        sections: vec![
            ContextMenuSection::Header(cbx_config::t!("context_menu.vault_header").to_string()),
            ContextMenuSection::Item(Box::new(ContextMenuItem::new(
                "ctx-v-autofill",
                ContextMenuIcon::App(AppIcon::Bolt),
                cbx_config::t!("context_menu.autofill").to_string(),
                Some(action_badge(ShortcutAction::PasteOrAutofill)),
                false,
                ContextMenuItemStyle::PrimaryDefault,
                ContextMenuAction::VaultAutofill {
                    id: entry.id,
                    action: AutofillAction::FullSequence,
                },
            ))),
            ContextMenuSection::Item(Box::new(ContextMenuItem::standard(
                "ctx-v-user",
                ContextMenuIcon::Kit(KitIcon::User),
                cbx_config::t!("context_menu.paste_user").to_string(),
                Some(action_badge(ShortcutAction::PasteVaultUsername)),
                ContextMenuAction::VaultAutofill {
                    id: entry.id,
                    action: AutofillAction::UsernameOnly,
                },
            ))),
            ContextMenuSection::Item(Box::new(ContextMenuItem::standard(
                "ctx-v-pass",
                ContextMenuIcon::App(AppIcon::Key),
                cbx_config::t!("context_menu.paste_pass").to_string(),
                Some(action_badge(ShortcutAction::PastePlainOrPasswordOnly)),
                ContextMenuAction::VaultAutofill {
                    id: entry.id,
                    action: AutofillAction::PasswordOnly,
                },
            ))),
            ContextMenuSection::Item(Box::new(ContextMenuItem::standard(
                "ctx-v-edit",
                ContextMenuIcon::App(AppIcon::Edit),
                cbx_config::t!("context_menu.edit_vault").to_string(),
                Some(action_badge(ShortcutAction::EditContentOrVault)),
                ContextMenuAction::VaultEdit(entry.clone()),
            ))),
            ContextMenuSection::Divider,
            ContextMenuSection::Item(Box::new(ContextMenuItem::new(
                "ctx-v-del",
                ContextMenuIcon::Kit(KitIcon::Trash),
                cbx_config::t!("context_menu.delete_vault").to_string(),
                Some(action_badge(ShortcutAction::DeleteItem)),
                false,
                ContextMenuItemStyle::Danger,
                ContextMenuAction::VaultDelete(entry.id),
            ))),
        ],
    }
}
fn section_height(sec: &ContextMenuSection, ui_scale: f32) -> f32 {
    match sec {
        ContextMenuSection::Header(_) => spx(ui_scale, VAULT_MENU_HEADER_H),
        ContextMenuSection::Item(_) | ContextMenuSection::PinReorderRow { .. } => {
            spx(ui_scale, CONTEXT_MENU_ITEM_H)
        }
        ContextMenuSection::Divider => spx(ui_scale, CONTEXT_MENU_DIVIDER_H),
    }
}

pub fn compute_context_menu_height(menu: &BuiltContextMenu, ui_scale: f32) -> f32 {
    let outer_pad = spx(ui_scale, CONTEXT_MENU_OUTER_PAD) * 2.0;
    if menu.sections.is_empty() {
        return outer_pad;
    }
    let row_gap = spx(ui_scale, CONTEXT_MENU_ROW_GAP);
    let sections_h: f32 = menu
        .sections
        .iter()
        .map(|sec| section_height(sec, ui_scale))
        .sum();
    outer_pad + sections_h + menu.sections.len().saturating_sub(1) as f32 * row_gap
}

#[cfg(test)]
mod tests {
    use cbx_domain::{ClipSummary, SmartSubtype, VaultCategory, VaultEntryId, VaultRowMeta};

    use super::*;

    fn sample_clip_summary(
        kind: ClipKind,
        subtype: SmartSubtype,
        ocr_text: &str,
        pinned_top: bool,
    ) -> Box<ClipSummary> {
        Box::new(ClipSummary {
            id: ClipItemId(1),
            content_hash: "abc".to_owned(),
            kind,
            subtype,
            detected_lang: None,
            preview_text: "hello".to_owned(),
            alias: String::new(),
            ocr_text: ocr_text.to_owned(),
            thumb_ref: None,
            source_app_name: Some("App".to_owned()),
            is_favorite: false,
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
            ContextMenuSection::Item(it) => it.id == target,
            _ => false,
        })
    }

    #[test]
    fn context_menu_uses_flat_horizontal_rows_without_duplicate_pin_or_favorite_tiles() {
        let std_text = build_context_menu(
            &RowEntry::Clip(sample_clip_summary(
                ClipKind::Text,
                SmartSubtype::Plain,
                "",
                false,
            )),
            false,
        );
        assert_eq!(std_text.base_width, 208.0);
        // 9 rows (26px) + 2 dividers (1px) + 10 gaps (2px) + outer pad (12px) = 268px
        assert_eq!(compute_context_menu_height(&std_text, 1.0), 268.0);
        assert!(has_item_id(&std_text, "ctx-paste"));
        assert!(has_item_id(&std_text, "ctx-paste-plain"));
        assert!(has_item_id(&std_text, "ctx-copy-only"));
        assert!(has_item_id(&std_text, "ctx-open-clean-drilldown"));
        assert!(has_item_id(&std_text, "ctx-pin-screen"));
        assert!(has_item_id(&std_text, "ctx-group"));
        assert!(has_item_id(&std_text, "ctx-edit-content"));
        assert!(has_item_id(&std_text, "ctx-open-external"));
        assert!(has_item_id(&std_text, "ctx-del"));
        // Inline row pin & favorite buttons are never duplicated in the context menu.
        assert!(!has_item_id(&std_text, "ctx-top-pin"));
        assert!(!has_item_id(&std_text, "ctx-favorite"));
        assert!(std_text.clean_source.is_some());
    }

    #[test]
    fn context_menu_omits_text_clean_for_colors_images_files_and_vault() {
        let color_menu = build_context_menu(
            &RowEntry::Clip(sample_clip_summary(
                ClipKind::Text,
                SmartSubtype::Color,
                "",
                false,
            )),
            false,
        );
        assert!(!has_item_id(&color_menu, "ctx-paste-plain"));
        assert!(!has_item_id(&color_menu, "ctx-open-clean-drilldown"));
        assert!(!has_item_id(&color_menu, "ctx-open-external"));
        assert!(color_menu.clean_source.is_none());

        let img_menu = build_context_menu(
            &RowEntry::Clip(sample_clip_summary(
                ClipKind::Image,
                SmartSubtype::Plain,
                "",
                false,
            )),
            false,
        );
        assert!(!has_item_id(&img_menu, "ctx-paste-plain"));
        assert!(!has_item_id(&img_menu, "ctx-open-clean-drilldown"));
        assert!(!has_item_id(&img_menu, "ctx-jump-timeline"));
        assert!(has_item_id(&img_menu, "ctx-pin-screen"));
        assert!(has_item_id(&img_menu, "ctx-group"));
        assert!(has_item_id(&img_menu, "ctx-alias"));
        assert!(img_menu.clean_source.is_none());

        let file_menu = build_context_menu(
            &RowEntry::Clip(sample_clip_summary(
                ClipKind::Files,
                SmartSubtype::Plain,
                "",
                false,
            )),
            false,
        );
        assert!(has_item_id(&file_menu, "ctx-copy-paths"));

        let pinned_text = build_context_menu(
            &RowEntry::Clip(sample_clip_summary(
                ClipKind::Text,
                SmartSubtype::Plain,
                "ocr snippet",
                true,
            )),
            true,
        );
        assert!(has_item_id(&pinned_text, "ctx-jump-timeline"));
        assert!(has_item_id(&pinned_text, "ctx-copy-ocr"));
        assert!(
            pinned_text
                .sections
                .iter()
                .any(|s| matches!(s, ContextMenuSection::PinReorderRow { .. }))
        );

        let vault_menu = build_context_menu(&RowEntry::Vault(sample_vault_row()), true);
        assert_eq!(vault_menu.base_width, VAULT_CONTEXT_MENU_WIDTH);
        assert!(!has_item_id(&vault_menu, "ctx-jump-timeline"));
        assert!(has_item_id(&vault_menu, "ctx-v-autofill"));
        assert!(has_item_id(&vault_menu, "ctx-v-del"));
    }

    #[test]
    fn property_context_menu_height_is_positive_and_monotone_in_ui_scale() {
        let rows = [
            RowEntry::Clip(sample_clip_summary(
                ClipKind::Text,
                SmartSubtype::Plain,
                "",
                false,
            )),
            RowEntry::Clip(sample_clip_summary(
                ClipKind::Image,
                SmartSubtype::Plain,
                "ocr",
                true,
            )),
            RowEntry::Vault(sample_vault_row()),
        ];
        for row in &rows {
            for allow_jump in [false, true] {
                let menu = build_context_menu(row, allow_jump);
                let mut prev = 0.0_f32;
                for &scale in &[0.85_f32, 1.0, 1.15, 1.35] {
                    let h = compute_context_menu_height(&menu, scale);
                    assert!(h.is_finite() && h > 0.0);
                    assert!(h >= prev);
                    prev = h;
                }
            }
        }
    }
}
