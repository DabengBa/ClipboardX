//! Borderless quick toolbox popover (`w=204 r=12 p=8 g=2`) consolidating secondary toolbar
//! controls (pause monitoring, sequential paste queue recording, screen color picker,
//! LAN QR quick-drop, group filter, batch selection, and settings shortcut) across both
//! single-column slim and dual-pane layouts.

use cbx_model::{DsRadius, DsType, FilterTab, ShortcutAction};
use cbx_ui_primitives::{
    AppIcon, KeycapTone, KitIcon, ThemePalette, app_icon, keycap_pill, kit_icon,
    reset_blind_drag_click_guard, spx, was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, FontWeight, Hsla, MouseButton, Window, div, px,
};

use crate::platform_bridge::primary_modifier_is_command;

use super::shared_ui::dismissible_popover_backdrop;
use super::{HistoryPanel, PanelRequest};

/// Compact human-readable shortcut label shown on the right edge of a toolbox row.
fn format_compact_hotkey_badge(raw: &str, primary_is_cmd: bool) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if primary_is_cmd {
        trimmed
            .replace("Cmd+", "⌘")
            .replace("Shift+", "⇧")
            .replace("Alt+", "⌥")
            .replace("Ctrl+", "^")
    } else {
        trimmed.replace("Ctrl+", "^").replace("Shift+", "⇧")
    }
}

impl HistoryPanel {
    pub(super) const fn is_toolbox_popover_open(&self) -> bool {
        self.toolbox_popover_open
    }

    pub(super) fn close_toolbox_popover(&mut self) -> bool {
        if self.toolbox_popover_open {
            self.toolbox_popover_open = false;
            true
        } else {
            false
        }
    }

    pub(super) fn toggle_toolbox_popover(&mut self, cx: &mut Context<'_, Self>) {
        if self.toolbox_popover_open {
            self.toolbox_popover_open = false;
        } else {
            self.close_transient_overlays_for_open();
            self.toolbox_popover_open = true;
        }
        cx.notify();
    }

    /// Renders the anchored zero-border quick toolbox popover beneath the top toolbar.
    pub(super) fn render_toolbox_popover_overlay(
        &self,
        slim_visual: bool,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        if !self.toolbox_popover_open {
            return None;
        }

        let cfg = self.runtime.snapshot_config();
        let primary_is_cmd = primary_modifier_is_command();
        let is_paused = self.runtime.is_paused();
        let q_snap = self.runtime.paste_queue_snapshot();
        let recording = q_snap.capture_recording;
        let has_pending_queue = q_snap.has_pending_items();
        let supports_color_picker = self.runtime.platform.supports_screen_color_picker();
        let is_accounts = self.active_tab == FilterTab::Accounts;
        let batch_active = self.is_dual_batch_mode();
        let group_active = self.active_group.is_some();
        let has_update = self.runtime.update_status().has_actionable_update();

        let pause_badge = format_compact_hotkey_badge(&cfg.pause_hotkey, primary_is_cmd);
        let queue_badge = format_compact_hotkey_badge(&cfg.queue_paste_hotkey, primary_is_cmd);
        let group_badge = ShortcutAction::ToggleGroupFilter
            .cheatsheet_label(primary_is_cmd)
            .to_owned();
        let settings_badge = if primary_is_cmd { "⌘," } else { "^," };

        let status_dot_bg = if is_paused {
            palette.accent_amber
        } else {
            palette.accent_green
        };
        let status_fg = if is_paused {
            palette.accent_amber_ink
        } else {
            palette.accent_green_ink
        };
        let status_label = if is_paused {
            crate::t!("footer.paused").to_string()
        } else {
            crate::t!("topbar.listening_active").to_string()
        };

        let pause_label = if is_paused {
            crate::t!("toolbox.resume_monitor").to_string()
        } else {
            crate::t!("toolbox.pause_monitor").to_string()
        };
        let queue_label = if recording {
            crate::t!("topbar.tooltip_queue_stop").to_string()
        } else {
            crate::t!("toolbox.queue_record").to_string()
        };
        let batch_label = if batch_active {
            crate::t!("topbar.tooltip_batch_exit").to_string()
        } else {
            crate::t!("toolbox.batch_manage").to_string()
        };

        let icon_sz = spx(ui_scale, 13.0);

        let mut card = div()
            .id("history-toolbox-popover-card")
            .debug_selector(|| "history-toolbox-popover-card".to_owned())
            .occlude()
            .absolute()
            .top(px(spx(ui_scale, 40.0)))
            .right(px(spx(ui_scale, 10.0)))
            .w(px(spx(ui_scale, 204.0)))
            .rounded(px(spx(ui_scale, DsRadius::PANEL)))
            .bg(palette.bg_window)
            .shadow(palette.popover_shadows())
            .p(px(spx(ui_scale, 8.0)))
            .flex()
            .flex_col()
            .gap(px(spx(ui_scale, 2.0)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            // Header: title + live capture status cue
            .child(
                div()
                    .w_full()
                    .pt(px(spx(ui_scale, 2.0)))
                    .pb(px(spx(ui_scale, 6.0)))
                    .px(px(spx(ui_scale, 6.0)))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(spx(ui_scale, DsType::CAPTION_PX)))
                            .line_height(px(spx(ui_scale, DsType::CAPTION_LH)))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(palette.text_placeholder)
                            .child(crate::t!("toolbox.title").to_string()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spx(ui_scale, 4.0)))
                            .child(
                                div()
                                    .size(px(spx(ui_scale, 6.0)))
                                    .rounded_full()
                                    .bg(status_dot_bg),
                            )
                            .child(
                                div()
                                    .text_size(px(spx(ui_scale, DsType::MICRO_PX)))
                                    .line_height(px(spx(ui_scale, DsType::MICRO_LH)))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(status_fg)
                                    .child(status_label),
                            ),
                    ),
            )
            // 1. Pause / resume monitoring
            .child(toolbox_menu_row(
                "toolbox-pause-btn",
                app_icon(
                    AppIcon::Clock,
                    icon_sz,
                    if is_paused {
                        palette.accent_amber_ink
                    } else {
                        palette.text_secondary
                    },
                ),
                pause_label,
                is_paused.then_some(palette.accent_amber_soft),
                if is_paused {
                    palette.accent_amber_ink
                } else {
                    palette.text_primary
                },
                (!pause_badge.is_empty()).then_some(pause_badge),
                false,
                ui_scale,
                palette,
                cx.listener(|this, _, _, cx| {
                    let _ = this.runtime.toggle_pause();
                    this.toolbox_popover_open = false;
                    cx.notify();
                }),
            ))
            // 2. Sequential paste queue recording
            .child(toolbox_menu_row(
                "topbar-queue-record-btn",
                app_icon(
                    AppIcon::Paste,
                    icon_sz,
                    if recording {
                        palette.accent_amber_ink
                    } else if has_pending_queue {
                        palette.accent_blue_ink
                    } else {
                        palette.text_secondary
                    },
                ),
                queue_label,
                if recording {
                    Some(palette.accent_amber_soft)
                } else if has_pending_queue {
                    Some(palette.accent_blue_soft)
                } else {
                    None
                },
                if recording {
                    palette.accent_amber_ink
                } else if has_pending_queue {
                    palette.accent_blue_ink
                } else {
                    palette.text_primary
                },
                (!queue_badge.is_empty()).then_some(queue_badge),
                false,
                ui_scale,
                palette,
                cx.listener(|this, _, _, cx| {
                    let _ = this.runtime.toggle_sequential_queue_recording();
                    this.toolbox_popover_open = false;
                    cx.notify();
                }),
            ));

        // 3. Screen color picker magnifier (capability-gated)
        if supports_color_picker && !is_accounts {
            card = card.child(toolbox_menu_row(
                "topbar-color-picker-btn",
                app_icon(AppIcon::Sparkles, icon_sz, palette.text_secondary),
                crate::t!("toolbox.color_picker").to_string(),
                None,
                palette.text_primary,
                None,
                false,
                ui_scale,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.toolbox_popover_open = false;
                    this.close_group_popover();
                    this.confirm_clear_open = false;
                    (this.on_request)(PanelRequest::StartScreenColorPick);
                    cx.notify();
                }),
            ));
        }

        // 4. LAN QR quick-drop
        if !is_accounts {
            let lan_active = self.lan_drop.is_some();
            card = card.child(toolbox_menu_row(
                "topbar-lan-drop-btn",
                app_icon(
                    AppIcon::External,
                    icon_sz,
                    if lan_active {
                        palette.accent_blue_ink
                    } else {
                        palette.text_secondary
                    },
                ),
                crate::t!("toolbox.lan_drop").to_string(),
                lan_active.then_some(palette.accent_blue_soft),
                if lan_active {
                    palette.accent_blue_ink
                } else {
                    palette.text_primary
                },
                None,
                false,
                ui_scale,
                palette,
                cx.listener(|this, _, window, cx| {
                    this.toolbox_popover_open = false;
                    this.toggle_lan_drop_modal(window, cx);
                }),
            ));
        }

        // 5. Group filter & management
        if !is_accounts {
            card = card.child(toolbox_menu_row(
                "filter-group-dropdown-btn",
                kit_icon(
                    KitIcon::Folder,
                    icon_sz,
                    if group_active {
                        palette.accent_blue_ink
                    } else {
                        palette.text_secondary
                    },
                ),
                crate::t!("topbar.group_filter_title").to_string(),
                group_active.then_some(palette.accent_blue_soft),
                if group_active {
                    palette.accent_blue_ink
                } else {
                    palette.text_primary
                },
                Some(group_badge),
                false,
                ui_scale,
                palette,
                cx.listener(|this, _, window, cx| {
                    this.toolbox_popover_open = false;
                    this.toggle_group_popover(window, cx);
                }),
            ));
        }

        // 6. Batch multi-select management (dual-pane history mode)
        if !slim_visual && !is_accounts {
            card = card.child(toolbox_menu_row(
                "topbar-batch-manage-btn",
                kit_icon(
                    KitIcon::Check,
                    icon_sz,
                    if batch_active {
                        palette.accent_blue_ink
                    } else {
                        palette.text_secondary
                    },
                ),
                batch_label,
                batch_active.then_some(palette.accent_blue_soft),
                if batch_active {
                    palette.accent_blue_ink
                } else {
                    palette.text_primary
                },
                None,
                false,
                ui_scale,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.toolbox_popover_open = false;
                    this.toggle_batch_manage_mode(cx);
                }),
            ));
        }

        // 1px subtle separator + Preferences entry (direct 1-step settings path in slim mode)
        card = card
            .child(
                div()
                    .w_full()
                    .py(px(spx(ui_scale, 2.0)))
                    .child(div().w_full().h(px(1.0)).bg(palette.divider_subtle)),
            )
            .child(toolbox_menu_row(
                "toolbox-settings-btn",
                app_icon(AppIcon::Settings, icon_sz, palette.text_secondary),
                crate::t!("toolbox.preferences").to_string(),
                None,
                palette.text_primary,
                Some(settings_badge.to_owned()),
                has_update,
                ui_scale,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.toolbox_popover_open = false;
                    if this.runtime.update_status().has_actionable_update() {
                        (this.on_request)(PanelRequest::OpenSettingsAbout);
                    } else {
                        (this.on_request)(PanelRequest::OpenSettings);
                    }
                    cx.notify();
                }),
            ));

        Some(dismissible_popover_backdrop(
            "history-toolbox-popover-backdrop",
            card,
            cx.listener(|this, _, _, cx| {
                this.toolbox_popover_open = false;
                cx.notify();
            }),
            cx.listener(|this, _, _, cx| {
                this.toolbox_popover_open = false;
                cx.notify();
            }),
        ))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "toolbox menu row binds selector id, icon, label, active fill, foreground, shortcut badge, update dot, scale, theme, and click handler"
)]
fn toolbox_menu_row(
    id: &'static str,
    icon: AnyElement,
    label: String,
    active_bg: Option<Hsla>,
    fg: Hsla,
    keycap: Option<String>,
    show_update_dot: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let base_bg = active_bg.unwrap_or_else(gpui_kit::transparent_black);
    let hover_bg = active_bg.unwrap_or(palette.bg_hover);
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .cursor_pointer()
        .w_full()
        .h(px(spx(ui_scale, 26.0)))
        .px(px(spx(ui_scale, 6.0)))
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
        .on_click(move |ev, win, cx| {
            if !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 7.0)))
                .child(icon)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(spx(ui_scale, DsType::SUB_PX)))
                        .line_height(px(spx(ui_scale, DsType::SUB_LH)))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(fg)
                        .child(label),
                )
                .when(show_update_dot, |el| {
                    el.child(
                        div()
                            .size(px(spx(ui_scale, 5.5)))
                            .rounded_full()
                            .bg(palette.accent_green)
                            .flex_shrink_0(),
                    )
                }),
        )
        .when_some(keycap, |el, kc| {
            el.child(keycap_pill(
                &kc,
                KeycapTone::Default,
                DsType::MICRO_PX,
                ui_scale,
                palette,
            ))
        })
        .into_any_element()
}
