//! Storage retention policy card rendering for the Storage & Backup settings tab, including
//! global retention selectors, optional separate image retention bounds, and action buttons.

use cbx_domain::{AppConfig, LayoutSpec};
use cbx_ui_primitives::{
    KitIcon, ThemePalette, kit_icon, reset_blind_drag_click_guard, was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, FontWeight, MouseButton, Window, div, px};

use cbx_config::t;

use super::SettingsView;
use super::shared::{SettingsTypography, bento_subcard, bento_switch_card, next_cycle, spx};
use super::storage::format_thousands;

pub(super) const KEEP_DAYS_OPTIONS: &[u32] = &[7, 30, 90, 180, 365, 0];
pub(super) const MAX_ITEMS_OPTIONS: &[u32] = &[500, 2000, 5000, 10000, 0];
pub(super) const MAX_MB_OPTIONS: &[u64] = &[10, 20, 50, 100];

impl SettingsView {
    pub(super) fn render_retention_card(
        &self,
        cfg: &AppConfig,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = ui_scale;
        let selectors = self.render_retention_selector_row(cfg, s, bold_weight, palette, cx);
        let image_toggle = self.render_image_retention_toggle(cfg, s, palette, cx);
        let image_selectors =
            cfg.portable.retention.has_separate_image_policy().then(|| {
                self.render_image_retention_selector_row(cfg, s, bold_weight, palette, cx)
            });
        let action_row = div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(spx(s, 6.0)))
            .child(self.render_prune_now_button(cfg.portable.locale, s, palette, cx))
            .child(self.render_reclaim_space_button(cfg.portable.locale, s, palette, cx))
            .child(div().flex_1())
            .child(self.render_clear_unpinned_button(bold_weight, s, palette, cx));

        bento_subcard(
            10.0,
            12.0,
            9.0,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            s,
            palette,
        )
        .child(selectors)
        .child(image_toggle)
        .when_some(image_selectors, |el, row| el.child(row))
        .child(action_row)
        .when_some(
            self.storage.retention_action_status.clone(),
            |el, (msg, is_err)| {
                let (bg, fg, icon) = if is_err {
                    (
                        palette.accent_red_soft,
                        palette.accent_red,
                        kit_icon(KitIcon::CircleAlert, spx(s, 11.5), palette.accent_red),
                    )
                } else {
                    (
                        palette.accent_green_soft,
                        palette.accent_green_ink,
                        kit_icon(KitIcon::Check, spx(s, 11.5), palette.accent_green),
                    )
                };
                el.child(
                    div()
                        .id("settings-retention-status-banner")
                        .debug_selector(|| "settings-retention-status-banner".to_owned())
                        .w_full()
                        .rounded(px(spx(s, 7.0)))
                        .bg(bg)
                        .py(px(spx(s, 5.5)))
                        .px(px(spx(s, 9.0)))
                        .flex()
                        .items_center()
                        .gap(px(spx(s, 6.0)))
                        .child(div().flex_shrink_0().child(icon))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(spx(s, SettingsTypography::CONTROL_LABEL_PX)))
                                .line_height(px(spx(s, SettingsTypography::CONTROL_LABEL_LH)))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(fg)
                                .truncate()
                                .child(msg),
                        ),
                )
            },
        )
        .into_any_element()
    }

    /// Renders the three global retention policy selector cells (days, item count, max item size).
    fn render_retention_selector_row(
        &self,
        cfg: &AppConfig,
        s: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let rt_days = self.ports.clone();
        let rt_items = self.ports.clone();
        let rt_mb = self.ports.clone();
        let current_mb = (cfg.portable.retention.max_item_bytes / (1024 * 1024)).max(1);

        let days_value = format_keep_days_value(cfg.portable.retention.max_days);
        let items_value = format_max_items_value(cfg.portable.retention.max_items);
        let (days_label, items_label) = if cfg.portable.retention.has_separate_image_policy() {
            (
                t!("settings.storage.non_image_days"),
                t!("settings.storage.non_image_items"),
            )
        } else {
            (
                t!("settings.storage.keep_days_label"),
                t!("settings.storage.max_items_label"),
            )
        };

        div()
            .w_full()
            .flex()
            .items_stretch()
            .gap(px(spx(s, 8.0)))
            .child(retention_selector_cell(
                "ret-days",
                &days_label,
                &days_value,
                cfg.portable.retention.max_days == 0,
                s,
                bold_weight,
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.storage.retention_action_status = None;
                    rt_days.config().update_config(|c| {
                        c.portable.retention.max_days =
                            next_cycle(KEEP_DAYS_OPTIONS, c.portable.retention.max_days);
                    });
                    cx.notify();
                }),
            ))
            .child(retention_selector_cell(
                "ret-items",
                &items_label,
                &items_value,
                cfg.portable.retention.max_items == 0,
                s,
                bold_weight,
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.storage.retention_action_status = None;
                    rt_items.config().update_config(|c| {
                        c.portable.retention.max_items =
                            next_cycle(MAX_ITEMS_OPTIONS, c.portable.retention.max_items);
                    });
                    cx.notify();
                }),
            ))
            .child(retention_selector_cell(
                "ret-mb",
                &t!("settings.storage.max_size_label"),
                &t!("settings.storage.max_size_val", mb = current_mb),
                false,
                s,
                bold_weight,
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.storage.retention_action_status = None;
                    rt_mb.config().update_config(|c| {
                        let mb = next_cycle(
                            MAX_MB_OPTIONS,
                            (c.portable.retention.max_item_bytes / (1024 * 1024)).max(1),
                        );
                        c.portable.retention.max_item_bytes = mb * 1024 * 1024;
                    });
                    cx.notify();
                }),
            ))
            .into_any_element()
    }

    /// Renders the opt-in toggle enabling separate retention limits for image items.
    fn render_image_retention_toggle(
        &self,
        cfg: &AppConfig,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let rt_toggle = self.ports.clone();
        let enabled = cfg.portable.retention.has_separate_image_policy();
        bento_switch_card(
            "toggle-separate-image-retention",
            &t!("settings.storage.image_retention_toggle_label"),
            &t!("settings.storage.image_retention_toggle_sub"),
            enabled,
            false,
            s,
            palette,
            cx.listener(move |this, _, _, cx| {
                this.storage.retention_action_status = None;
                rt_toggle.config().update_config(|c| {
                    if c.portable.retention.has_separate_image_policy() {
                        c.portable.retention.disable_separate_image_policy();
                    } else {
                        c.portable.retention.enable_separate_image_policy();
                    }
                });
                cx.notify();
            }),
        )
    }

    /// Renders the two per-kind image retention selector cells (image days and image max items).
    fn render_image_retention_selector_row(
        &self,
        cfg: &AppConfig,
        s: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let rt_img_days = self.ports.clone();
        let rt_img_items = self.ports.clone();
        let img_days = cfg.portable.retention.effective_image_max_days();
        let img_items = cfg.portable.retention.effective_image_max_items();

        let days_value = format_keep_days_value(img_days);
        let items_value = format_max_items_value(img_items);

        div()
            .w_full()
            .flex()
            .items_stretch()
            .gap(px(spx(s, 8.0)))
            .child(retention_selector_cell(
                "ret-image-days",
                &t!("settings.storage.image_keep_days_label"),
                &days_value,
                img_days == 0,
                s,
                bold_weight,
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.storage.retention_action_status = None;
                    rt_img_days.config().update_config(|c| {
                        let cur = c.portable.retention.effective_image_max_days();
                        c.portable.retention.image_max_days =
                            Some(next_cycle(KEEP_DAYS_OPTIONS, cur));
                    });
                    cx.notify();
                }),
            ))
            .child(retention_selector_cell(
                "ret-image-items",
                &t!("settings.storage.image_max_items_label"),
                &items_value,
                img_items == 0,
                s,
                bold_weight,
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.storage.retention_action_status = None;
                    rt_img_items.config().update_config(|c| {
                        let cur = c.portable.retention.effective_image_max_items();
                        c.portable.retention.image_max_items =
                            Some(next_cycle(MAX_ITEMS_OPTIONS, cur));
                    });
                    cx.notify();
                }),
            ))
            .into_any_element()
    }
}

fn format_keep_days_value(days: u32) -> String {
    if days == 0 {
        t!("settings.storage.keep_days_never").into_owned()
    } else {
        t!("settings.storage.keep_days_val", days = days).into_owned()
    }
}

fn format_max_items_value(items: u32) -> String {
    if items == 0 {
        t!("settings.storage.max_items_unlimited").into_owned()
    } else {
        t!(
            "settings.storage.max_items_val",
            items = format_thousands(items)
        )
        .into_owned()
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "retention cell binds id, label, value, highlight state, scale, weight, palette, and click handler"
)]
fn retention_selector_cell(
    id: &'static str,
    label: &str,
    value: &str,
    highlight_green: bool,
    ui_scale: f32,
    bold_weight: FontWeight,
    palette: &ThemePalette,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .cursor_pointer()
        .flex_1()
        .min_w_0()
        .rounded(px(spx(ui_scale, 8.0)))
        .bg(palette.bg_surface)
        .hover(|s| s.bg(palette.bg_hover))
        .py(px(spx(ui_scale, 8.0)))
        .px(px(spx(ui_scale, 10.5)))
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, SettingsTypography::TITLE_SUBTITLE_GAP)))
        .on_mouse_down(MouseButton::Left, |_, _, _| {
            reset_blind_drag_click_guard();
        })
        .on_click(move |ev, win, cx| {
            if !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .child(
            div()
                .text_size(px(spx(ui_scale, SettingsTypography::CONTROL_LABEL_PX)))
                .line_height(px(spx(ui_scale, SettingsTypography::CONTROL_LABEL_LH)))
                .text_color(palette.text_tertiary)
                .truncate()
                .child(label.to_owned()),
        )
        .child(
            div()
                .text_size(px(spx(ui_scale, SettingsTypography::FEATURE_TITLE_PX)))
                .line_height(px(spx(ui_scale, SettingsTypography::FEATURE_TITLE_LH)))
                .font_weight(bold_weight)
                .text_color(if highlight_green {
                    palette.accent_green
                } else {
                    palette.text_primary
                })
                .truncate()
                .child(value.to_owned()),
        )
        .into_any_element()
}
