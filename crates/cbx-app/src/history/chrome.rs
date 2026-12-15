//! Top search toolbar, unified 8-tab spring filter track, software update banner,
//! status/keycap footer bar, and transient undoable Toast overlay for [`HistoryPanel`].

use std::rc::Rc;
use std::time::Duration;

use cbx_model::{FilterTab, VaultUnlockPolicy};
use cbx_ui_primitives::{
    AppIcon, KeycapTone, KitIcon, ThemePalette, app_icon, brand_app_icon, input_shield,
    inter_font_family, is_blind_dragging, keycap_pill, kit_icon, reset_blind_drag_click_guard, spx,
    was_blind_drag_consumed,
};
use gpui_kit::component::input::Input;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, FontWeight, Hsla, MouseButton, SharedString, Window, div,
    px, relative,
};

use crate::focus_driver::focus_text_input;
use crate::platform_bridge::{primary_modifier_is_command, ui_weight_bold};
use crate::runtime::UpdateStatus;

use super::topbar_tooltips::{
    TopbarIconButton, TopbarTooltipContext, TopbarTooltipSpec, attach_topbar_tooltip,
    resolve_topbar_tooltip_spec,
};
use super::{HistoryPanel, PanelRequest};

pub(super) struct PanelChromeCtx<'a> {
    pub(super) palette: &'a ThemePalette,
    pub(super) drawer_open: f32,
    pub(super) in_drawer_transition: bool,
    pub(super) extra_chrome_opacity: f32,
    pub(super) slim_visual: bool,
    pub(super) is_accounts: bool,
    pub(super) vault_unlocked: bool,
    pub(super) vault_policy: VaultUnlockPolicy,
    pub(super) vault_timeout_minutes: u32,
    pub(super) is_paused: bool,
    pub(super) mask_sensitive: bool,
    pub(super) is_compact_single_line: bool,
    pub(super) has_update_badge: bool,
    pub(super) ui_scale: f32,
}

fn wrap_drawer_reveal_slot(
    child: impl IntoElement,
    width_px: f32,
    height_px: Option<f32>,
    in_transition: bool,
    drawer_open: f32,
    extra_opacity: f32,
) -> AnyElement {
    if in_transition {
        let slot = div()
            .w(px(width_px * drawer_open))
            .flex_shrink_0()
            .overflow_hidden()
            .opacity(extra_opacity)
            .flex()
            .items_center()
            .justify_end();
        let slot = match height_px {
            Some(h) => slot.h(px(h)),
            None => slot.h_full(),
        };
        slot.child(child).into_any_element()
    } else {
        child.into_any_element()
    }
}

impl HistoryPanel {
    pub(super) fn render_top_bar(
        &self,
        ctx: &PanelChromeCtx<'_>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let palette = ctx.palette;
        let drawer_open = ctx.drawer_open;
        let in_transition = ctx.in_drawer_transition;
        let extra_opacity = ctx.extra_chrome_opacity;
        let slim_visual = ctx.slim_visual;
        let is_accounts = ctx.is_accounts;
        let vault_unlocked = ctx.vault_unlocked;
        let is_paused = ctx.is_paused;
        let ui_scale = ctx.ui_scale;
        let has_update_badge = ctx.has_update_badge;

        let bar_h = spx(ui_scale, 26.0);
        let bar_gap = spx(ui_scale, 5.5);
        let btn_gap = spx(ui_scale, 4.5);
        let brand_sz = spx(ui_scale, 26.0);
        let ctrl_r = spx(ui_scale, 7.0);
        let search_r = ctrl_r;
        let search_pl = spx(ui_scale, 8.5);
        let search_pr = spx(ui_scale, 8.0);
        let search_gap = spx(ui_scale, 5.5);
        let search_icon_sz = spx(ui_scale, 12.0);
        let search_font_sz = spx(ui_scale, 11.0);
        let search_line_h = spx(ui_scale, 15.0);

        let has_query = !self.search_query.trim().is_empty();
        let search_icon_fg = if has_query {
            palette.accent_blue
        } else {
            palette.text_placeholder
        };
        let primary_is_cmd = primary_modifier_is_command();
        let search_keycap = if primary_is_cmd { "⌘F" } else { "^F" };
        let q_snap = self.runtime.paste_queue_snapshot();
        let tooltip_ctx = TopbarTooltipContext {
            window_pinned: self.window_pinned,
            queue_recording: q_snap.capture_recording,
            queue_pending_count: q_snap.total.saturating_sub(q_snap.cursor),
            batch_mode_active: self.is_dual_batch_mode(),
            slim_visual,
            has_update_badge,
            primary_is_command: primary_is_cmd,
        };
        let btn_metrics = TopbarBtnMetrics {
            box_sz: bar_h,
            radius_px: ctrl_r,
            ui_scale,
        };

        let group_active = self.active_group.is_some() || self.group_popover_open;
        let ctrl_box_sz = bar_h;
        let show_dual_extras = (!slim_visual || in_transition) && drawer_open > 0.01;
        let color_picker_btn = if show_dual_extras && !is_accounts {
            self.render_topbar_color_picker_btn(ctrl_box_sz, false, ui_scale, palette, cx)
        } else {
            None
        };
        let has_color_picker = color_picker_btn.is_some();

        let dual_left_tools: Option<AnyElement> = if show_dual_extras {
            if !is_accounts {
                let (pill_bg, pill_fg, status_text) = if is_paused {
                    (
                        palette.accent_amber_soft,
                        palette.accent_amber_ink,
                        crate::t!("footer.paused").to_string(),
                    )
                } else {
                    (
                        palette.accent_green_soft,
                        palette.accent_green_ink,
                        crate::t!("topbar.listening_active").to_string(),
                    )
                };
                let recording = q_snap.capture_recording;
                let (q_bg, q_fg) = if recording {
                    (palette.accent_amber_soft, palette.accent_amber_ink)
                } else if q_snap.has_pending_items() {
                    (palette.accent_blue_soft, palette.accent_blue)
                } else {
                    (palette.bg_recessed, palette.text_secondary)
                };
                let icon_node = div()
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(app_icon(AppIcon::Paste, spx(ui_scale, 13.0), q_fg))
                    .child(
                        div()
                            .absolute()
                            .top(px(spx(ui_scale, -1.5)))
                            .right(px(spx(ui_scale, -2.0)))
                            .size(px(spx(ui_scale, 4.5)))
                            .rounded(px(999.0))
                            .bg(if recording {
                                palette.accent_amber
                            } else if q_snap.has_pending_items() {
                                palette.accent_blue
                            } else {
                                palette.text_placeholder
                            }),
                    )
                    .into_any_element();
                let (g_bg, g_fg) = if group_active {
                    (palette.accent_blue_soft, palette.accent_blue)
                } else {
                    (palette.bg_recessed, palette.text_secondary)
                };
                let batch_active = self.is_dual_batch_mode();
                let (b_bg, b_fg) = if batch_active {
                    (palette.accent_blue_soft, palette.accent_blue)
                } else {
                    (palette.bg_recessed, palette.text_secondary)
                };
                let cluster = div()
                    .flex()
                    .items_center()
                    .gap(px(btn_gap))
                    .flex_shrink_0()
                    .child(
                        div()
                            .id("topbar-listening-status-pill")
                            .cursor_pointer()
                            .h(px(ctrl_box_sz))
                            .px(px(spx(ui_scale, 8.5)))
                            .rounded(px(ctrl_r))
                            .bg(pill_bg)
                            .hover(|s| s.opacity(0.88))
                            .flex()
                            .items_center()
                            .gap(px(spx(ui_scale, 5.0)))
                            .flex_shrink_0()
                            .on_mouse_down(MouseButton::Left, |_, _, _| {
                                reset_blind_drag_click_guard();
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                if !was_blind_drag_consumed() {
                                    let _ = this.runtime.toggle_pause();
                                    cx.notify();
                                }
                            }))
                            .child(
                                div()
                                    .size(px(spx(ui_scale, 6.0)))
                                    .rounded(px(999.0))
                                    .bg(pill_fg),
                            )
                            .child(
                                div()
                                    .text_size(px(spx(ui_scale, 10.5)))
                                    .line_height(px(spx(ui_scale, 14.0)))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pill_fg)
                                    .child(status_text),
                            ),
                    )
                    .child(recessed_topbar_btn(
                        "topbar-queue-record-btn",
                        btn_metrics,
                        q_bg,
                        palette,
                        icon_node,
                        resolve_topbar_tooltip_spec(TopbarIconButton::SequentialQueue, tooltip_ctx),
                        cx.listener(|this, _, _, cx| {
                            let _ = this.runtime.toggle_sequential_queue_recording();
                            cx.notify();
                        }),
                    ))
                    .when_some(color_picker_btn, |row, cp_btn| row.child(cp_btn))
                    .child(self.render_topbar_lan_drop_btn(
                        ctrl_box_sz,
                        false,
                        ui_scale,
                        palette,
                        cx,
                    ))
                    .child(recessed_topbar_btn(
                        "filter-group-dropdown-btn",
                        btn_metrics,
                        g_bg,
                        palette,
                        kit_icon(KitIcon::Folder, spx(ui_scale, 13.0), g_fg),
                        resolve_topbar_tooltip_spec(TopbarIconButton::GroupFilter, tooltip_ctx),
                        cx.listener(|this, _, _, cx| {
                            this.context_menu = None;
                            this.group_popover_open = !this.group_popover_open;
                            cx.notify();
                        }),
                    ))
                    .child(recessed_topbar_btn(
                        "topbar-batch-manage-btn",
                        btn_metrics,
                        b_bg,
                        palette,
                        kit_icon(KitIcon::CircleCheck, spx(ui_scale, 13.5), b_fg),
                        resolve_topbar_tooltip_spec(TopbarIconButton::BatchManage, tooltip_ctx),
                        cx.listener(|this, _, _, cx| {
                            if !was_blind_drag_consumed() {
                                this.toggle_batch_manage_mode(cx);
                            }
                        }),
                    ));
                let est_w = spx(ui_scale, if has_color_picker { 226.5 } else { 196.0 });
                Some(wrap_drawer_reveal_slot(
                    cluster,
                    est_w,
                    Some(ctrl_box_sz),
                    in_transition,
                    drawer_open,
                    extra_opacity,
                ))
            } else {
                let (pill_bg, pill_fg, status_text) = if vault_unlocked {
                    (
                        palette.accent_green_soft,
                        palette.accent_green_ink,
                        crate::t!("vault.status_unlocked").to_string(),
                    )
                } else {
                    (
                        palette.accent_amber_soft,
                        palette.accent_amber_ink,
                        crate::t!("vault.status_locked_pill").to_string(),
                    )
                };
                let cluster = div()
                    .flex()
                    .items_center()
                    .gap(px(btn_gap))
                    .flex_shrink_0()
                    .child(
                        div()
                            .id("topbar-vault-status-pill")
                            .when(vault_unlocked, |d| d.cursor_pointer())
                            .h(px(ctrl_box_sz))
                            .px(px(spx(ui_scale, 8.5)))
                            .rounded(px(ctrl_r))
                            .bg(pill_bg)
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
                            .child(app_icon(AppIcon::Lock, spx(ui_scale, 11.0), pill_fg))
                            .child(
                                div()
                                    .text_size(px(spx(ui_scale, 10.5)))
                                    .line_height(px(spx(ui_scale, 14.0)))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pill_fg)
                                    .child(status_text),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-new-account")
                            .cursor_pointer()
                            .h(px(ctrl_box_sz))
                            .px(px(spx(ui_scale, 10.0)))
                            .rounded(px(ctrl_r))
                            .bg(palette.accent_blue)
                            .hover(|s| s.opacity(0.92))
                            .flex()
                            .items_center()
                            .gap(px(spx(ui_scale, 5.0)))
                            .flex_shrink_0()
                            .on_mouse_down(MouseButton::Left, |_, _, _| {
                                reset_blind_drag_click_guard();
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                if !was_blind_drag_consumed() {
                                    if this.runtime.render_snapshot().vault_unlocked {
                                        this.vault_ui.open_new(window, cx);
                                        cx.notify();
                                    } else {
                                        focus_text_input(
                                            &this.vault_ui.passphrase_input,
                                            None,
                                            window,
                                            cx,
                                        );
                                    }
                                }
                            }))
                            .child(app_icon(
                                AppIcon::Plus,
                                spx(ui_scale, 12.0),
                                palette.accent_on_primary,
                            ))
                            .child(
                                div()
                                    .text_size(px(spx(ui_scale, 11.0)))
                                    .line_height(px(spx(ui_scale, 15.0)))
                                    .font_weight(ui_weight_bold())
                                    .text_color(palette.accent_on_primary)
                                    .child(crate::t!("topbar.new_account").to_string()),
                            ),
                    );
                Some(wrap_drawer_reveal_slot(
                    cluster,
                    spx(ui_scale, 168.0),
                    Some(ctrl_box_sz),
                    in_transition,
                    drawer_open,
                    extra_opacity,
                ))
            }
        } else {
            None
        };

        let dual_close_slot: Option<AnyElement> = show_dual_extras.then(|| {
            let close_btn = recessed_topbar_btn(
                "btn-close",
                btn_metrics,
                palette.bg_recessed,
                palette,
                app_icon(AppIcon::Close, spx(ui_scale, 11.5), palette.text_muted),
                resolve_topbar_tooltip_spec(TopbarIconButton::ClosePanel, tooltip_ctx),
                cx.listener(|this, _, _, cx| {
                    this.request_hide_window(cx);
                }),
            );
            wrap_drawer_reveal_slot(
                close_btn,
                ctrl_box_sz,
                Some(ctrl_box_sz),
                in_transition,
                drawer_open,
                extra_opacity,
            )
        });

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
                    el.bg(palette.bg_recessed)
                        .hover(|s| s.bg(palette.bg_control_secondary))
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
                            spx(ui_scale, 13.5),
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
                            spx(ui_scale, 13.5),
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

        div()
            .w_full()
            .h(px(bar_h))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(bar_gap))
            .child(brand_pin_slot)
            .child(
                div()
                    .id("topbar-search-box")
                    .debug_selector(|| "topbar-search-box".to_owned())
                    .flex_1()
                    .min_w_0()
                    .h(px(bar_h))
                    .rounded(px(search_r))
                    .bg(palette.bg_recessed)
                    .pl(px(search_pl))
                    .pr(px(search_pr))
                    .flex()
                    .items_center()
                    .gap(px(search_gap))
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
                    )
                    .when(
                        !has_query && (!slim_visual || in_transition) && drawer_open > 0.02,
                        |el| {
                            if in_transition {
                                let slot_w = spx(ui_scale, 24.0) * drawer_open;
                                el.child(
                                    div()
                                        .w(px(slot_w))
                                        .flex_shrink_0()
                                        .overflow_hidden()
                                        .opacity(extra_opacity)
                                        .flex()
                                        .items_center()
                                        .justify_end()
                                        .child(keycap_pill(
                                            search_keycap,
                                            KeycapTone::Default,
                                            9.5,
                                            ui_scale,
                                            palette,
                                        )),
                                )
                            } else {
                                el.child(div().flex_shrink_0().child(keycap_pill(
                                    search_keycap,
                                    KeycapTone::Default,
                                    9.5,
                                    ui_scale,
                                    palette,
                                )))
                            }
                        },
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(btn_gap))
                    .flex_shrink_0()
                    .when_some(dual_left_tools, |el, tools| el.child(tools))
                    .child(recessed_topbar_btn(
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
                            spx(ui_scale, 13.0),
                            palette.text_secondary,
                        ),
                        resolve_topbar_tooltip_spec(TopbarIconButton::CompactToggle, tooltip_ctx),
                        cx.listener(|this, _, window, cx| {
                            this.toggle_compact(window, cx);
                        }),
                    ))
                    .child(settings_topbar_icon_btn(
                        "btn-settings",
                        btn_metrics,
                        spx(ui_scale, 13.0),
                        has_update_badge,
                        palette,
                        resolve_topbar_tooltip_spec(TopbarIconButton::Settings, tooltip_ctx),
                        cx.listener(|this, _, _, _| {
                            if this.runtime.update_status().has_actionable_update() {
                                (this.on_request)(PanelRequest::OpenSettingsAbout);
                            } else {
                                (this.on_request)(PanelRequest::OpenSettings);
                            }
                        }),
                    ))
                    .when_some(dual_close_slot, |el, close_node| el.child(close_node)),
            )
            .into_any_element()
    }

    pub(super) fn render_filter_strip(
        &self,
        ctx: &PanelChromeCtx<'_>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let palette = ctx.palette;
        let ui_scale = ctx.ui_scale;

        let track_h = spx(ui_scale, 26.0);
        let track_r = spx(ui_scale, 8.0);
        let track_pad = spx(ui_scale, 2.0);
        let item_gap = spx(ui_scale, 1.0);
        let pill_r = spx(ui_scale, 6.0);
        let font_sz = spx(ui_scale, 10.0);
        let line_h = spx(ui_scale, 14.0);

        let tab_count = FilterTab::ALL_FULL.len().max(1) as f32;
        let spring_moving = !self.tab_spring.is_settled();
        let spring_left_ratio =
            (self.tab_spring.position / tab_count).clamp(0.0, 1.0 - 1.0 / tab_count);
        let spring_w_ratio = 1.0 / tab_count;

        div()
            .w_full()
            .h(px(track_h))
            .flex_shrink_0()
            .rounded(px(track_r))
            .bg(palette.bg_surface)
            .p(px(track_pad))
            .child(
                div()
                    .relative()
                    .size_full()
                    .flex()
                    .items_center()
                    .gap(px(item_gap))
                    .when(spring_moving, |el| {
                        el.child(
                            div()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .left(relative(spring_left_ratio))
                                .w(relative(spring_w_ratio))
                                .rounded(px(pill_r))
                                .bg(palette.bg_subcard)
                                .shadow(palette.segmented_pill_shadows()),
                        )
                    })
                    .children(FilterTab::ALL_FULL.iter().copied().map(|tab| {
                        let active = self.active_tab == tab;
                        let label = crate::t!(tab.i18n_key()).to_string();
                        let show_static_pill = active && !spring_moving;
                        let pill_shadows = palette.segmented_pill_shadows();

                        div()
                            .id(SharedString::from(format!("tab-{}", tab.i18n_key())))
                            .debug_selector(move || format!("tab-{}", tab.i18n_key()))
                            .cursor_pointer()
                            .flex_1()
                            .h_full()
                            .rounded(px(pill_r))
                            .bg(if show_static_pill {
                                palette.bg_subcard
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .when(show_static_pill, |el| el.shadow(pill_shadows))
                            .hover(|s| if active { s } else { s.bg(palette.bg_hover) })
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(font_sz))
                            .line_height(px(line_h))
                            .font_weight(if active {
                                ui_weight_bold()
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if active {
                                palette.accent_blue
                            } else {
                                palette.text_muted
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, _| {
                                reset_blind_drag_click_guard();
                            })
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    if !is_blind_dragging() && !was_blind_drag_consumed() {
                                        this.switch_filter_tab(tab, cx);
                                    }
                                }),
                            )
                            .child(label)
                    })),
            )
            .into_any_element()
    }

    pub(super) fn render_paste_queue_banner(
        &self,
        slim_visual: bool,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let snap = self.runtime.paste_queue_snapshot();
        if !snap.is_active() {
            return None;
        }

        let status_label = if snap.has_pending_items() {
            let (cur, total) = snap.badge_fraction();
            if snap.capture_recording && !slim_visual {
                format!(
                    "{} · {}",
                    crate::t!("queue.status_badge", current = cur, total = total),
                    crate::t!("queue.recording_badge", total = total)
                )
            } else {
                crate::t!("queue.status_badge", current = cur, total = total).into_owned()
            }
        } else {
            crate::t!("queue.recording_badge", total = snap.total).into_owned()
        };

        let rec_label = if snap.capture_recording {
            crate::t!("queue.stop_record").into_owned()
        } else {
            crate::t!("queue.start_record").into_owned()
        };
        let (rec_bg, rec_fg) = if snap.capture_recording {
            (palette.accent_amber_soft, palette.accent_amber_ink)
        } else {
            (palette.bg_subcard, palette.text_secondary)
        };
        let has_pending = snap.has_pending_items();

        Some(
            div()
                .id("history-paste-queue-banner")
                .debug_selector(|| "history-paste-queue-banner".to_owned())
                .w_full()
                .h(px(spx(ui_scale, 26.0)))
                .flex_shrink_0()
                .px(px(spx(ui_scale, 9.0)))
                .rounded(px(spx(ui_scale, 8.0)))
                .bg(palette.accent_blue_soft)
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
                        .gap(px(spx(ui_scale, 5.5)))
                        .child(
                            div()
                                .size(px(spx(ui_scale, 6.0)))
                                .flex_shrink_0()
                                .rounded(px(999.0))
                                .bg(if snap.capture_recording {
                                    palette.accent_amber
                                } else {
                                    palette.accent_blue
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(inter_font_family())
                                .text_size(px(spx(ui_scale, 10.0)))
                                .line_height(px(spx(ui_scale, 13.5)))
                                .font_weight(ui_weight_bold())
                                .text_color(palette.accent_blue)
                                .child(status_label),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(spx(ui_scale, 4.0)))
                        .child(queue_banner_pill_btn(
                            "queue-banner-record-btn",
                            rec_label,
                            rec_bg,
                            rec_fg,
                            FontWeight::MEDIUM,
                            true,
                            ui_scale,
                            cx.listener(|this, _, _, cx| {
                                let _ = this.runtime.toggle_sequential_queue_recording();
                                cx.notify();
                            }),
                        ))
                        .child(queue_banner_pill_btn(
                            "queue-banner-advance-btn",
                            crate::t!("queue.advance_now").into_owned(),
                            palette.accent_blue,
                            palette.accent_on_primary,
                            ui_weight_bold(),
                            has_pending,
                            ui_scale,
                            cx.listener(move |this, _, _, _| {
                                if has_pending {
                                    (this.on_request)(PanelRequest::AdvancePasteQueue);
                                }
                            }),
                        ))
                        .child(queue_banner_pill_btn(
                            "queue-banner-clear-btn",
                            crate::t!("queue.clear_btn").into_owned(),
                            palette.bg_subcard,
                            palette.text_muted,
                            FontWeight::MEDIUM,
                            true,
                            ui_scale,
                            cx.listener(|this, _, _, cx| {
                                this.runtime.clear_sequential_paste_queue();
                                cx.notify();
                            }),
                        )),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_update_banner(
        &self,
        slim_visual: bool,
        ui_scale: f32,
        palette: &ThemePalette,
    ) -> Option<AnyElement> {
        let update_state = self.runtime.update_status();
        if self.runtime.is_update_banner_dismissed() {
            return None;
        }
        let info = update_state.release_info()?.clone();
        let update_is_ready = matches!(update_state, UpdateStatus::ReadyToRestart { .. });
        let update_is_downloading = matches!(update_state, UpdateStatus::Downloading(_));

        let title_str = if update_is_ready {
            crate::t!("settings.about.banner_ready", version = info.version).to_string()
        } else if update_is_downloading {
            crate::t!("settings.about.banner_downloading", version = info.version).to_string()
        } else {
            crate::t!("settings.about.banner_available", version = info.version).to_string()
        };
        let left_message = if !slim_visual
            && !update_is_ready
            && !update_is_downloading
            && let Some(summary) = info.headline_note()
        {
            format!("{title_str} · {summary}")
        } else {
            title_str
        };
        let cta_label = if update_is_ready {
            format!("{} →", crate::t!("settings.about.banner_restart_btn"))
        } else {
            format!("{} →", crate::t!("settings.about.banner_view_btn"))
        };

        let rt_apply = Rc::clone(&self.runtime);
        let on_req_banner = Rc::clone(&self.on_request);
        let on_req_cta = Rc::clone(&self.on_request);

        Some(
            div()
                .id("main-update-banner")
                .w_full()
                .h(px(spx(ui_scale, 26.0)))
                .flex_shrink_0()
                .px(px(spx(ui_scale, 10.0)))
                .rounded(px(spx(ui_scale, 8.0)))
                .bg(palette.accent_green_soft)
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(ui_scale, 8.0)))
                .on_mouse_down(MouseButton::Left, |_, _, _| {
                    reset_blind_drag_click_guard();
                })
                .on_click(move |_, _, _| {
                    if !was_blind_drag_consumed() {
                        (on_req_banner)(PanelRequest::OpenSettingsReleaseNotes);
                    }
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(spx(ui_scale, 10.5)))
                        .line_height(px(spx(ui_scale, 14.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.accent_green_ink)
                        .child(left_message),
                )
                .child(
                    div()
                        .id("main-update-banner-cta")
                        .cursor_pointer()
                        .flex_shrink_0()
                        .text_size(px(spx(ui_scale, 10.5)))
                        .line_height(px(spx(ui_scale, 14.0)))
                        .font_weight(ui_weight_bold())
                        .text_color(palette.accent_green_ink)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            reset_blind_drag_click_guard();
                            cx.stop_propagation();
                        })
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            if !was_blind_drag_consumed() {
                                if update_is_ready {
                                    if matches!(
                                        rt_apply.apply_staged_update_and_handoff(),
                                        Ok(true)
                                    ) {
                                        cx.quit();
                                    }
                                } else {
                                    (on_req_cta)(PanelRequest::OpenSettingsReleaseNotes);
                                }
                            }
                        })
                        .child(cta_label),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_footer_bar(
        &self,
        ctx: &PanelChromeCtx<'_>,
        count_text: String,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let palette = ctx.palette;
        let slim_visual = ctx.slim_visual;
        let is_accounts = ctx.is_accounts;
        let vault_unlocked = ctx.vault_unlocked;
        let is_paused = ctx.is_paused;
        let ui_scale = ctx.ui_scale;
        let use_cmd = primary_modifier_is_command();

        let left_status_text = if !slim_visual && !is_accounts && self.is_dual_batch_mode() {
            let sel_n = self.multi_selection.len();
            format!(
                "{} · {}",
                crate::t!("multi_select.selected_count", count = sel_n),
                crate::t!("multi_select.footer_hint")
            )
        } else if is_paused {
            format!("{count_text} · {}", crate::t!("footer.paused"))
        } else if let Some(gid) = self.active_group
            && let Some(group) = self.groups.iter().find(|g| g.id == gid)
        {
            format!(
                "{} · {count_text} · {}",
                group.name,
                crate::t!("groups.filter_active_hint")
            )
        } else if is_accounts {
            if vault_unlocked {
                match ctx.vault_policy {
                    VaultUnlockPolicy::PromptWithTimeout => {
                        let mins = ctx.vault_timeout_minutes.max(1);
                        crate::t!("footer.vault_unlocked_timeout", mins = mins).to_string()
                    }
                    VaultUnlockPolicy::OncePerSession
                    | VaultUnlockPolicy::TrustedDeviceNoPrompt => {
                        crate::t!("footer.vault_unlocked_session").to_string()
                    }
                }
            } else {
                crate::t!("footer.vault_hint").to_string()
            }
        } else if ctx.is_compact_single_line {
            let raw = crate::t!("footer.slim_compact_hint").to_string();
            let hint = if use_cmd {
                raw
            } else {
                raw.replace('⌘', "^")
            };
            format!("{count_text} · {hint}")
        } else {
            format!("{count_text} · {}", crate::t!("footer.slim_hint"))
        };

        let group_keycap = if use_cmd { "⌘K" } else { "^K" };
        let show_dual_footer_keys =
            (!slim_visual || ctx.in_drawer_transition) && ctx.drawer_open > 0.01;

        div()
            .id("history-footer-drag")
            .w_full()
            .h(px(spx(ui_scale, 18.0)))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(spx(ui_scale, 6.0)))
            .child(
                div()
                    .id("footer-status-pill")
                    .when(is_paused, |el| el.cursor_pointer())
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(spx(ui_scale, 4.5)))
                    .on_mouse_down(MouseButton::Left, |_, _, _| {
                        reset_blind_drag_click_guard();
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_paused && !was_blind_drag_consumed() {
                            let _ = this.runtime.toggle_pause();
                            cx.notify();
                        }
                    }))
                    .when(is_paused, |el| {
                        el.child(
                            div()
                                .size(px(spx(ui_scale, 6.0)))
                                .rounded(px(999.0))
                                .bg(palette.accent_amber)
                                .flex_shrink_0(),
                        )
                    })
                    .when(!is_paused && is_accounts && vault_unlocked, |el| {
                        el.child(app_icon(
                            AppIcon::Lock,
                            spx(ui_scale, 9.5),
                            palette.accent_green_ink,
                        ))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(spx(ui_scale, 9.5)))
                            .line_height(px(spx(ui_scale, 13.5)))
                            .text_color(palette.text_muted)
                            .child(left_status_text),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(spx(
                        ui_scale,
                        if show_dual_footer_keys { 8.0 } else { 0.0 },
                    )))
                    .when(show_dual_footer_keys, |el| {
                        let dual_keys = div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(spx(ui_scale, 8.0)))
                            .child(footer_keycap_hint(
                                "↵",
                                &crate::t!("footer.key_paste"),
                                ui_scale,
                                palette,
                            ))
                            .child(footer_keycap_hint(
                                "Space",
                                &crate::t!("footer.key_original"),
                                ui_scale,
                                palette,
                            ))
                            .child(footer_keycap_hint(
                                group_keycap,
                                &crate::t!("footer.key_group"),
                                ui_scale,
                                palette,
                            ));
                        el.child(wrap_drawer_reveal_slot(
                            dual_keys,
                            spx(ui_scale, 182.0),
                            None,
                            ctx.in_drawer_transition,
                            ctx.drawer_open,
                            ctx.extra_chrome_opacity,
                        ))
                    })
                    .child(
                        div()
                            .id("slim-footer-esc-pill")
                            .cursor_pointer()
                            .rounded(px(spx(ui_scale, 4.0)))
                            .bg(palette.bg_control_secondary)
                            .px(px(spx(ui_scale, 5.0)))
                            .py(px(spx(ui_scale, 1.5)))
                            .flex_shrink_0()
                            .font_family(inter_font_family())
                            .text_size(px(spx(ui_scale, 8.8)))
                            .line_height(px(spx(ui_scale, 11.5)))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text_muted)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_hide_window(cx);
                            }))
                            .child("Esc"),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_toast_banner(
        &self,
        slim_visual: bool,
        ui_scale: f32,
        body_px: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let banner = self.toast_banner.as_ref()?;
        let ttl = if banner.undoable {
            Duration::from_millis(4000)
        } else {
            Duration::from_millis(2800)
        };
        if banner.shown_at.elapsed() >= ttl {
            return None;
        }
        let undoable = banner.undoable;
        let toast_text = banner.message.clone();
        // High-contrast floating capsule centered above the left list column so it never
        // stretches clumsily across the full width or overlaps the bottom footer hint bar.
        let pill_bg = if palette.is_dark {
            gpui_kit::hsla(0.61, 0.22, 0.23, 0.96)
        } else {
            gpui_kit::hsla(0.61, 0.32, 0.16, 0.95)
        };
        let pill_fg = gpui_kit::hsla(0.0, 0.0, 1.0, 0.96);
        let muted_close_fg = gpui_kit::hsla(0.0, 0.0, 1.0, 0.62);
        let pill = div()
            .id("history-toast-banner")
            .occlude()
            .cursor_pointer()
            .max_w(px(spx(ui_scale, 296.0)))
            .rounded(px(999.0))
            .bg(pill_bg)
            .shadow(palette.popover_shadows())
            .pl(px(spx(ui_scale, 11.0)))
            .pr(px(spx(ui_scale, if undoable { 5.5 } else { 9.0 })))
            .py(px(spx(ui_scale, 4.5)))
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 7.0)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.toast_banner = None;
                cx.notify();
            }))
            .child(
                div()
                    .size(px(spx(ui_scale, 5.5)))
                    .flex_shrink_0()
                    .rounded(px(999.0))
                    .bg(if undoable {
                        palette.accent_blue
                    } else {
                        palette.accent_green
                    }),
            )
            .child(
                div()
                    .min_w_0()
                    .text_size(px(spx(ui_scale, 10.2)))
                    .line_height(px(spx(ui_scale, 14.0)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pill_fg)
                    .truncate()
                    .child(toast_text),
            )
            .when(undoable, |el| {
                el.child(
                    div()
                        .id("history-toast-undo-btn")
                        .cursor_pointer()
                        .flex_shrink_0()
                        .px(px(spx(ui_scale, 8.5)))
                        .py(px(spx(ui_scale, 2.5)))
                        .rounded(px(999.0))
                        .bg(palette.accent_blue)
                        .hover(|s| s.opacity(0.9))
                        .text_size(px(spx(ui_scale, 9.8)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .font_weight(FontWeight::BOLD)
                        .text_color(palette.accent_on_primary)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.undo_last_delete(cx);
                        }))
                        .child(crate::t!("toast.undo_btn").to_string()),
                )
            })
            .child(
                div()
                    .id("history-toast-close-btn")
                    .cursor_pointer()
                    .flex_shrink_0()
                    .size(px(spx(ui_scale, 16.0)))
                    .rounded(px(999.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(app_icon(AppIcon::Close, spx(ui_scale, 9.0), muted_close_fg)),
            );

        let anchor_col = div()
            .absolute()
            .bottom(px(spx(ui_scale, 34.0)))
            .left(px(body_px))
            .when(slim_visual, |d| d.right(px(body_px)))
            .when(!slim_visual, |d| {
                d.w(px(spx(ui_scale, cbx_model::LayoutSpec::LEFT_LIST_WIDTH)))
            })
            .flex()
            .items_center()
            .justify_center()
            .child(pill);

        Some(anchor_col.into_any_element())
    }
}

fn footer_keycap_hint(key: &str, label: &str, ui_scale: f32, palette: &ThemePalette) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(spx(ui_scale, 4.0)))
        .child(keycap_pill(
            key,
            KeycapTone::Default,
            9.5,
            ui_scale,
            palette,
        ))
        .child(
            div()
                .text_size(px(spx(ui_scale, 9.5)))
                .line_height(px(spx(ui_scale, 13.0)))
                .text_color(palette.text_muted)
                .child(label.to_owned()),
        )
        .into_any_element()
}

#[derive(Clone, Copy)]
struct TopbarBtnMetrics {
    box_sz: f32,
    radius_px: f32,
    ui_scale: f32,
}

fn recessed_topbar_btn(
    id: &'static str,
    metrics: TopbarBtnMetrics,
    bg: Hsla,
    palette: &ThemePalette,
    icon_el: AnyElement,
    tooltip: TopbarTooltipSpec,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    attach_topbar_tooltip(
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .cursor_pointer()
            .size(px(metrics.box_sz))
            .flex_shrink_0()
            .rounded(px(metrics.radius_px))
            .bg(bg)
            .hover(|s| s.bg(palette.bg_control_secondary))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, |_, _, _| {
                reset_blind_drag_click_guard();
            })
            .on_click(move |ev, win, cx| {
                if !was_blind_drag_consumed() {
                    on_click(ev, win, cx);
                }
            })
            .child(icon_el),
        tooltip,
        metrics.ui_scale,
        palette,
    )
    .into_any_element()
}

fn settings_topbar_icon_btn(
    id: &'static str,
    metrics: TopbarBtnMetrics,
    ic_sz: f32,
    show_update_dot: bool,
    palette: &ThemePalette,
    tooltip: TopbarTooltipSpec,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    attach_topbar_tooltip(
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .relative()
            .cursor_pointer()
            .size(px(metrics.box_sz))
            .flex_shrink_0()
            .rounded(px(metrics.radius_px))
            .bg(palette.bg_recessed)
            .hover(|s| s.bg(palette.bg_control_secondary))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, |_, _, _| {
                reset_blind_drag_click_guard();
            })
            .on_click(move |ev, win, cx| {
                if !was_blind_drag_consumed() {
                    on_click(ev, win, cx);
                }
            })
            .child(app_icon(AppIcon::Settings, ic_sz, palette.text_secondary))
            .when(show_update_dot, |el| {
                el.child(
                    div()
                        .absolute()
                        .top(px(4.0))
                        .right(px(4.0))
                        .size(px(6.0))
                        .rounded(px(999.0))
                        .bg(palette.accent_green),
                )
            }),
        tooltip,
        metrics.ui_scale,
        palette,
    )
    .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "queue banner pill button binds id, label, colors, weight, enabled state, scale, and click handler"
)]
fn queue_banner_pill_btn(
    id: &'static str,
    label: String,
    bg: Hsla,
    fg: Hsla,
    weight: FontWeight,
    enabled: bool,
    ui_scale: f32,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .when(enabled, |el| el.cursor_pointer().hover(|s| s.opacity(0.88)))
        .when(!enabled, |el| el.opacity(0.42))
        .h(px(spx(ui_scale, 18.5)))
        .px(px(spx(ui_scale, 6.5)))
        .rounded(px(spx(ui_scale, 5.0)))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(spx(ui_scale, 9.0)))
        .line_height(px(spx(ui_scale, 12.0)))
        .font_weight(weight)
        .text_color(fg)
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            reset_blind_drag_click_guard();
            cx.stop_propagation();
        })
        .on_click(move |ev, win, cx| {
            cx.stop_propagation();
            if enabled && !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .child(label)
        .into_any_element()
}
