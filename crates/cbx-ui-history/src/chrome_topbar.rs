//! Top-bar rendering helpers for [`HistoryPanel`]: the left status cluster (vault account
//! status, listening pill, WebDAV sync pill, active-group chip) plus the brand pin slot, search
//! box and toolbar buttons used by `render_top_bar`.
//!
//! Moved verbatim from `history/chrome.rs`; behavior is unchanged.

use cbx_domain::{DsRadius, DsType};
use cbx_ui_primitives::{
    AppIcon, KitIcon, app_icon, brand_app_icon, input_shield, kit_icon,
    reset_blind_drag_click_guard, spx, was_blind_drag_consumed,
};
use gpui_kit::component::input::Input;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, FontWeight, MouseButton, div, px};

use crate::topbar_tooltips::{
    TopbarIconButton, TopbarTooltipContext, TopbarTooltipSpec, attach_topbar_tooltip,
    resolve_topbar_tooltip_spec,
};
use cbx_ipc::host::WebDavSyncUiSnapshot;
use cbx_ui_core::focus_driver::focus_text_input;

use super::HistoryPanel;
use super::PanelChromeCtx;
use super::{PanelRequest, TopbarBtnMetrics, recessed_topbar_btn, settings_topbar_icon_btn};

impl HistoryPanel {
    pub(super) fn render_brand_pin_slot(
        &self,
        ctx: &PanelChromeCtx<'_>,
        tooltip_ctx: TopbarTooltipContext,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let palette = ctx.palette;
        let ui_scale = ctx.ui_scale;
        let brand_sz = spx(ui_scale, 26.0);
        let ctrl_r = spx(ui_scale, DsRadius::CONTROL);
        let pinned = self.window_pinned;
        let brand_hovered = self.brand_pin_hovered;
        let brand_pin_slot = attach_topbar_tooltip(
            div()
                .id("topbar-brand-pin-btn")
                .debug_selector(|| "topbar-brand-pin-btn".to_owned())
                .cursor_pointer()
                .size(px(brand_sz))
                .flex_shrink_0()
                .rounded(px(ctrl_r))
                .when(pinned, |el| {
                    el.bg(palette.accent_blue).hover(|s| s.opacity(0.88))
                })
                .when(!pinned && brand_hovered, |el| {
                    el.bg(palette.bg_recessed).hover(|s| s.bg(palette.bg_hover))
                })
                .flex()
                .items_center()
                .justify_center()
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    if this.brand_pin_hovered != *hovered {
                        this.brand_pin_hovered = *hovered;
                        cx.notify();
                    }
                }))
                .on_mouse_down(MouseButton::Left, |_, _, _| {
                    reset_blind_drag_click_guard();
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    if !was_blind_drag_consumed() {
                        this.toggle_brand_window_pin(cx);
                    }
                }))
                .child(if pinned {
                    div()
                        .debug_selector(|| "topbar-brand-pin-active-icon".to_owned())
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(kit_icon(
                            KitIcon::Pin,
                            spx(ui_scale, 13.0),
                            palette.accent_on_primary,
                        ))
                        .into_any_element()
                } else if brand_hovered {
                    div()
                        .debug_selector(|| "topbar-brand-pin-hover-icon".to_owned())
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(kit_icon(
                            KitIcon::Pin,
                            spx(ui_scale, 13.0),
                            palette.text_secondary,
                        ))
                        .into_any_element()
                } else {
                    div()
                        .debug_selector(|| "topbar-brand-logo-icon".to_owned())
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(brand_app_icon(brand_sz))
                        .into_any_element()
                }),
            resolve_topbar_tooltip_spec(TopbarIconButton::BrandWindowPin, tooltip_ctx),
            ui_scale,
            palette,
        );
        brand_pin_slot.into_any_element()
    }

    pub(super) fn render_topbar_search_box(
        &self,
        ctx: &PanelChromeCtx<'_>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let palette = ctx.palette;
        let ui_scale = ctx.ui_scale;
        let bar_h = spx(ui_scale, 26.0);
        let ctrl_r = spx(ui_scale, DsRadius::CONTROL);
        let search_pl = spx(ui_scale, 9.0);
        let search_pr = spx(ui_scale, 8.0);
        let search_gap = spx(ui_scale, 6.0);
        let search_icon_sz = spx(ui_scale, 12.0);
        let search_font_sz = spx(ui_scale, DsType::SUB_PX);
        let search_line_h = spx(ui_scale, DsType::SUB_LH);
        let has_query = !self.search_query.trim().is_empty();
        let search_icon_fg = if has_query {
            palette.accent_blue_ink
        } else {
            palette.text_placeholder
        };
        let search_box = div()
            .id("topbar-search-box")
            .when(
                cbx_ui_core::platform_bridge::static_capabilities().needs_panel_root_text_input()
                    && self
                        .active_overlay()
                        .allows_root_search_input(ctx.is_accounts),
                |el| {
                    // Keep list navigation on the root while XIM routes composition to the
                    // existing search editor. A focused child installs its own handler.
                    let root = self.focus_handle.clone();
                    let search = self.search_input.clone();
                    el.relative().child(
                        gpui_kit::canvas(
                            |_, _, _| (),
                            move |bounds, _, window, cx| {
                                window.handle_input(
                                    &root,
                                    gpui_kit::ElementInputHandler::new(bounds, search),
                                    cx,
                                );
                            },
                        )
                        .absolute()
                        .size_full(),
                    )
                },
            )
            .debug_selector(|| "topbar-search-box".to_owned())
            .flex_1()
            .min_w_0()
            .h(px(bar_h))
            .rounded(px(ctrl_r))
            .bg(palette.bg_recessed)
            .pl(px(search_pl))
            .pr(px(search_pr))
            .flex()
            .items_center()
            .gap(px(search_gap))
            // The input shield consumes clicks before they bubble to the search box.
            .capture_any_mouse_down(cx.listener(|this, event: &gpui_kit::MouseDownEvent, _, _| {
                if event.button == MouseButton::Left {
                    this.pending_activation = None;
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    (this.on_request)(PanelRequest::CloseExternalContextMenu);
                    this.focus_for_trigger(
                        cbx_shell_fsm::SearchFocusTrigger::ExplicitPointerClick,
                        window,
                        cx,
                    );
                }),
            )
            .child(app_icon(AppIcon::Search, search_icon_sz, search_icon_fg))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(search_font_sz))
                    .line_height(px(search_line_h))
                    .child(input_shield(
                        "history-search-shield",
                        Input::new(&self.search_input)
                            .appearance(false)
                            .bordered(false)
                            .focus_bordered(false)
                            .cleanable(true)
                            .text_size(px(search_font_sz))
                            .into_any_element(),
                    )),
            );
        search_box.into_any_element()
    }

    pub(super) fn render_toolbox_and_compact_buttons(
        &self,
        ctx: &PanelChromeCtx<'_>,
        btn_metrics: TopbarBtnMetrics,
        tooltip_ctx: TopbarTooltipContext,
        has_update_badge: bool,
        sync_has_error: bool,
        cx: &mut Context<'_, Self>,
    ) -> (AnyElement, AnyElement) {
        let palette = ctx.palette;
        let ui_scale = ctx.ui_scale;
        let slim_visual = ctx.slim_visual;
        let icon_sz = spx(ui_scale, 13.0);
        let q_snap = self.ports.paste().paste_queue_snapshot();
        let toolbox_has_active_tool = self.toolbox_popover_open
            || q_snap.capture_recording
            || q_snap.has_pending_items()
            || self.active_group.is_some()
            || self.is_dual_batch_mode()
            || self.lan_drop.is_some();
        let (tb_bg, tb_fg) = if toolbox_has_active_tool {
            (palette.accent_blue_soft, palette.accent_blue_ink)
        } else {
            (palette.bg_recessed, palette.text_muted)
        };
        let show_toolbox_dot = (slim_visual && (has_update_badge || sync_has_error))
            || q_snap.capture_recording
            || self.lan_drop.is_some();
        let toolbox_icon = div()
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .child(app_icon(AppIcon::Sliders, icon_sz, tb_fg))
            .when(show_toolbox_dot, |el| {
                el.child(
                    div()
                        .absolute()
                        .top(px(spx(ui_scale, -2.0)))
                        .right(px(spx(ui_scale, -2.0)))
                        .size(px(spx(ui_scale, 5.0)))
                        .rounded_full()
                        .bg(if slim_visual && sync_has_error {
                            palette.accent_red
                        } else if q_snap.capture_recording {
                            palette.accent_amber
                        } else {
                            palette.accent_green
                        }),
                )
            })
            .into_any_element();

        let toolbox_btn = recessed_topbar_btn(
            "topbar-toolbox-btn",
            btn_metrics,
            tb_bg,
            palette,
            toolbox_icon,
            resolve_topbar_tooltip_spec(TopbarIconButton::Toolbox, tooltip_ctx),
            cx.listener(|this, _, _, cx| {
                this.toggle_toolbox_popover(cx);
            }),
        );

        let compact_btn = recessed_topbar_btn(
            "btn-compact",
            btn_metrics,
            palette.bg_recessed,
            palette,
            app_icon(
                if slim_visual {
                    AppIcon::ExpandSidebar
                } else {
                    AppIcon::CollapseSidebar
                },
                icon_sz,
                palette.text_muted,
            ),
            resolve_topbar_tooltip_spec(TopbarIconButton::CompactToggle, tooltip_ctx),
            cx.listener(|this, _, window, cx| {
                this.toggle_compact(window, cx);
            }),
        );
        (toolbox_btn, compact_btn)
    }

    pub(super) fn render_right_tool_buttons(
        &self,
        ctx: &PanelChromeCtx<'_>,
        btn_metrics: TopbarBtnMetrics,
        tooltip_ctx: TopbarTooltipContext,
        has_update_badge: bool,
        cx: &mut Context<'_, Self>,
    ) -> (AnyElement, AnyElement) {
        let palette = ctx.palette;
        let ui_scale = ctx.ui_scale;
        let icon_sz = spx(ui_scale, 13.0);
        let settings_btn = settings_topbar_icon_btn(
            "btn-settings",
            btn_metrics,
            icon_sz,
            has_update_badge,
            palette,
            resolve_topbar_tooltip_spec(TopbarIconButton::Settings, tooltip_ctx),
            cx.listener(|this, _, _, _| {
                if this.ports.updates().update_status().has_actionable_update() {
                    (this.on_request)(PanelRequest::OpenSettingsAbout);
                } else {
                    (this.on_request)(PanelRequest::OpenSettings);
                }
            }),
        );

        let close_btn = recessed_topbar_btn(
            "btn-close",
            btn_metrics,
            palette.bg_recessed,
            palette,
            app_icon(AppIcon::Close, icon_sz, palette.text_muted),
            resolve_topbar_tooltip_spec(TopbarIconButton::ClosePanel, tooltip_ctx),
            cx.listener(|this, _, _, cx| {
                this.request_hide_window(cx);
            }),
        );
        (settings_btn, close_btn)
    }

    pub(crate) fn render_top_left_status(
        &self,
        ctx: &PanelChromeCtx<'_>,
        sync_ui: &WebDavSyncUiSnapshot,
        sync_has_error: bool,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        if ctx.is_accounts {
            self.render_accounts_status_cluster(ctx, cx)
        } else {
            self.render_history_status_cluster(ctx, sync_ui, sync_has_error, cx)
        }
    }

    fn render_accounts_status_cluster(
        &self,
        ctx: &PanelChromeCtx<'_>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let palette = ctx.palette;
        let ui_scale = ctx.ui_scale;
        let vault_unlocked = ctx.vault_unlocked;

        let (dot_bg, status_fg, status_text) = if vault_unlocked {
            (
                palette.accent_green,
                palette.accent_green_ink,
                cbx_config::t!("vault.status_unlocked").to_string(),
            )
        } else {
            (
                palette.accent_amber,
                palette.accent_amber_ink,
                cbx_config::t!("vault.status_locked_pill").to_string(),
            )
        };
        div()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 8.0)))
            .min_w_0()
            .child(
                div()
                    .id("topbar-vault-status-pill")
                    .when(vault_unlocked, |d| d.cursor_pointer())
                    .flex()
                    .items_center()
                    .gap(px(spx(ui_scale, 5.0)))
                    .flex_shrink_0()
                    .on_mouse_down(MouseButton::Left, |_, _, _| {
                        reset_blind_drag_click_guard();
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if vault_unlocked && !was_blind_drag_consumed() {
                            this.lock_vault_now(window, cx);
                        }
                    }))
                    .child(div().size(px(spx(ui_scale, 6.0))).rounded_full().bg(dot_bg))
                    .child(
                        div()
                            .text_size(px(spx(ui_scale, DsType::CAPTION_PX)))
                            .line_height(px(spx(ui_scale, DsType::CAPTION_LH)))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(status_fg)
                            .child(status_text),
                    ),
            )
            .child(
                div()
                    .id("btn-new-account")
                    .cursor_pointer()
                    .h(px(spx(ui_scale, 22.0)))
                    .px(px(spx(ui_scale, 8.0)))
                    .rounded(px(spx(ui_scale, DsRadius::PILL)))
                    .bg(palette.accent_blue)
                    .hover(|s| s.opacity(0.92))
                    .flex()
                    .items_center()
                    .gap(px(spx(ui_scale, 4.0)))
                    .flex_shrink_0()
                    .on_mouse_down(MouseButton::Left, |_, _, _| {
                        reset_blind_drag_click_guard();
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        if !was_blind_drag_consumed() {
                            if this.ports.query().render_snapshot().vault_unlocked {
                                this.ensure_vault_inputs(window, cx);
                                this.vault_ui.open_new(window, cx);
                                cx.notify();
                            } else {
                                this.ensure_vault_inputs(window, cx);
                                if let Some(inputs) = this.vault_ui.inputs() {
                                    focus_text_input(&inputs.passphrase_input, None, window, cx);
                                }
                            }
                        }
                    }))
                    .child(app_icon(
                        AppIcon::Plus,
                        spx(ui_scale, 11.0),
                        palette.accent_on_primary,
                    ))
                    .child(
                        div()
                            .text_size(px(spx(ui_scale, DsType::CAPTION_PX)))
                            .line_height(px(spx(ui_scale, DsType::CAPTION_LH)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.accent_on_primary)
                            .child(cbx_config::t!("topbar.new_account").to_string()),
                    ),
            )
            .into_any_element()
    }

    fn render_history_status_cluster(
        &self,
        ctx: &PanelChromeCtx<'_>,
        sync_ui: &WebDavSyncUiSnapshot,
        sync_has_error: bool,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let palette = ctx.palette;
        let ui_scale = ctx.ui_scale;
        let is_paused = ctx.is_paused;
        let dot_bg = if is_paused {
            palette.accent_amber
        } else {
            palette.accent_green
        };
        let status_text = if is_paused {
            cbx_config::t!("footer.paused").to_string()
        } else {
            cbx_config::t!("topbar.listening_active").to_string()
        };
        let active_group_name = self
            .active_group
            .and_then(|gid| self.groups.iter().find(|g| g.id == gid))
            .map(|g| g.name.clone());

        div()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 8.0)))
            .min_w_0()
            .child(
                div()
                    .id("topbar-listening-status-pill")
                    .debug_selector(|| "topbar-listening-status-pill".to_owned())
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(px(spx(ui_scale, 5.0)))
                    .flex_shrink_0()
                    .hover(|s| s.opacity(0.82))
                    .on_mouse_down(MouseButton::Left, |_, _, _| {
                        reset_blind_drag_click_guard();
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !was_blind_drag_consumed() {
                            let _ = this.ports.capture().toggle_pause();
                            cx.notify();
                        }
                    }))
                    .child(div().size(px(spx(ui_scale, 6.0))).rounded_full().bg(dot_bg))
                    .child(
                        div()
                            .text_size(px(spx(ui_scale, DsType::CAPTION_PX)))
                            .line_height(px(spx(ui_scale, DsType::CAPTION_LH)))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(if is_paused {
                                palette.accent_amber_ink
                            } else {
                                palette.text_placeholder
                            })
                            .child(status_text),
                    ),
            )
            .when(sync_ui.enabled_and_configured, |row| {
                row.child(self.webdav_sync_chip(ctx, sync_ui, sync_has_error, cx))
            })
            .when_some(active_group_name, |row, gname| {
                row.child(self.active_group_chip(ctx, gname, cx))
            })
            .into_any_element()
    }

    fn webdav_sync_chip(
        &self,
        ctx: &PanelChromeCtx<'_>,
        sync_ui: &WebDavSyncUiSnapshot,
        sync_has_error: bool,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let palette = ctx.palette;
        let ui_scale = ctx.ui_scale;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let is_rate_limited = sync_ui
            .last_status
            .as_ref()
            .and_then(|s| s.rate_limited_until_ms)
            .is_some_and(|until| until > now_ms);
        let (fg_color, dot_opt, label_text) = if sync_ui.is_syncing {
            (
                palette.accent_blue_ink,
                None,
                cbx_config::t!("sync.topbar_syncing").into_owned(),
            )
        } else if is_rate_limited {
            (
                palette.accent_amber_ink,
                Some(palette.accent_amber),
                cbx_config::t!("sync.topbar_rate_limited").into_owned(),
            )
        } else if sync_has_error {
            (
                palette.accent_red,
                Some(palette.accent_red),
                cbx_config::t!("sync.topbar_error").into_owned(),
            )
        } else if sync_ui.last_status.is_some() {
            (
                palette.text_placeholder,
                None,
                cbx_config::t!("sync.topbar_synced").into_owned(),
            )
        } else {
            (
                palette.text_placeholder,
                None,
                cbx_config::t!("sync.topbar_ready").into_owned(),
            )
        };
        let tooltip_label = if sync_ui.is_syncing {
            cbx_config::t!("sync.topbar_tooltip_syncing").into_owned()
        } else if let Some(ref rec) = sync_ui.last_status {
            let (summary, _) = cbx_ui_core::formatting::format_last_sync_summary(rec);
            format!(
                "{summary} · {}",
                cbx_config::t!("sync.topbar_tooltip_click_hint")
            )
        } else {
            cbx_config::t!("sync.topbar_tooltip_idle").into_owned()
        };
        let pill = div()
            .id("topbar-webdav-sync-pill")
            .debug_selector(|| "topbar-webdav-sync-pill".to_owned())
            .cursor_pointer()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 4.0)))
            .flex_shrink_0()
            .px(px(spx(ui_scale, 4.0)))
            .py(px(spx(ui_scale, 2.0)))
            .rounded(px(spx(ui_scale, DsRadius::MICRO_BTN)))
            .hover(|s| s.bg(palette.bg_recessed))
            .on_mouse_down(MouseButton::Left, |_, _, _| {
                reset_blind_drag_click_guard();
            })
            .on_click(cx.listener(|this, _, _, cx| {
                if !was_blind_drag_consumed() {
                    let _ = this.ports.sync().trigger_manual_webdav_sync(true);
                    cx.notify();
                }
            }))
            .when_some(dot_opt, |el, dot_color| {
                el.child(
                    div()
                        .size(px(spx(ui_scale, 5.0)))
                        .rounded_full()
                        .bg(dot_color),
                )
            })
            .when(dot_opt.is_none(), |el| {
                el.child(kit_icon(KitIcon::RefreshCw, spx(ui_scale, 10.5), fg_color))
            })
            .child(
                div()
                    .text_size(px(spx(ui_scale, DsType::CAPTION_PX)))
                    .line_height(px(spx(ui_scale, DsType::CAPTION_LH)))
                    .font_weight(FontWeight::NORMAL)
                    .text_color(fg_color)
                    .child(label_text),
            );
        attach_topbar_tooltip(
            pill,
            TopbarTooltipSpec {
                label: tooltip_label,
                shortcut: None,
            },
            ui_scale,
            palette,
        )
        .into_any_element()
    }

    fn active_group_chip(
        &self,
        ctx: &PanelChromeCtx<'_>,
        gname: String,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let palette = ctx.palette;
        let ui_scale = ctx.ui_scale;
        div()
            .id("topbar-active-group-chip")
            .cursor_pointer()
            .h(px(spx(ui_scale, 18.0)))
            .px(px(spx(ui_scale, 6.0)))
            .rounded(px(spx(ui_scale, DsRadius::MICRO_BTN)))
            .bg(palette.accent_blue_soft)
            .hover(|s| s.opacity(0.85))
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 4.0)))
            .max_w(px(spx(ui_scale, 120.0)))
            .on_mouse_down(MouseButton::Left, |_, _, _| {
                reset_blind_drag_click_guard();
            })
            .on_click(cx.listener(|this, _, window, cx| {
                if !was_blind_drag_consumed() {
                    this.toggle_group_popover(window, cx);
                }
            }))
            .child(kit_icon(
                KitIcon::Folder,
                spx(ui_scale, 10.0),
                palette.accent_blue_ink,
            ))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(spx(ui_scale, DsType::MICRO_PX)))
                    .line_height(px(spx(ui_scale, DsType::MICRO_LH)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.accent_blue_ink)
                    .child(gname),
            )
            .into_any_element()
    }
}
