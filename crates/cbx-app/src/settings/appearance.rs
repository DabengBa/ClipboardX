//! Appearance & Theme preferences page covering color mode strategy, four miniature theme
//! preset cards, two-column custom `#HEX` surface/accent derivation with WCAG contrast guard,
//! list item density style (`DefaultTwoLine` / `CompactSingleLine`), UI font density,
//! proportional global `UiScale`, and window motion toggles.

use std::rc::Rc;

use cbx_model::{AppConfig, LayoutSpec, ListItemStyle, RgbHex, ThemeId, ThemeMode, UiFontScale};
use cbx_ui_primitives::{
    ThemePalette, hex_to_hsla, inter_font_family, mono_font_family, parse_hex_str_hsla,
    was_blind_drag_consumed,
};
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Entity, FontWeight, SharedString, Window, div, px};

use crate::platform_bridge::ui_weight_bold;

use super::SettingsView;
use super::shared::{
    SegmentedTrackSpec, bento_horizontal_card, bento_subcard, bi, card_action_btn,
    recessed_input_slot, sec_head, spx, status_banner, title_subtitle_stack, tone_badge,
    two_col_row,
};

const CUSTOM_SURFACE_SWATCHES: &[&str] = &["#EFF2F7", "#F3F1EC", "#F4F6FA", "#14171D"];
const CUSTOM_ACCENT_SWATCHES: &[&str] = &["#2563EB", "#16A34A", "#7C3AED", "#475569"];

struct CustomColorCardSpec<'a> {
    key: &'static str,
    title: &'a str,
    subtitle: &'a str,
    presets: &'static [&'static str],
    active_hex: Option<&'a str>,
    input: &'a Entity<InputState>,
    is_surface: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedCustomHex {
    Clear,
    Normalized(String),
    Invalid,
}

fn parse_custom_hex_input(raw: &str) -> ParsedCustomHex {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ParsedCustomHex::Clear;
    }
    match RgbHex::parse_hex(trimmed) {
        Some(hex) => ParsedCustomHex::Normalized(hex.to_hex_string()),
        None => ParsedCustomHex::Invalid,
    }
}

impl SettingsView {
    fn set_custom_hex_slot(
        &mut self,
        is_surface: bool,
        hex: Option<String>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let display = hex.clone().unwrap_or_default();
        let input = if is_surface {
            &self.surface_hex_input
        } else {
            &self.accent_hex_input
        };
        input.update(cx, |s, cx| s.set_value(display, window, cx));
        self.runtime.update_config(|c| {
            if is_surface {
                c.custom_surface_hex = hex;
            } else {
                c.custom_accent_hex = hex;
            }
        });
    }

    fn apply_custom_hex_input(
        &mut self,
        is_surface: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let input = if is_surface {
            &self.surface_hex_input
        } else {
            &self.accent_hex_input
        };
        let raw = input.read(cx).value().to_string();
        match parse_custom_hex_input(&raw) {
            ParsedCustomHex::Clear => {
                self.custom_color_error = None;
                self.runtime.update_config(|c| {
                    if is_surface {
                        c.custom_surface_hex = None;
                    } else {
                        c.custom_accent_hex = None;
                    }
                });
            }
            ParsedCustomHex::Normalized(normalized) => {
                self.custom_color_error = None;
                self.set_custom_hex_slot(is_surface, Some(normalized), window, cx);
            }
            ParsedCustomHex::Invalid => {
                self.custom_color_error =
                    Some(crate::t!("settings.appearance.custom_hex_invalid").into_owned());
            }
        }
        cx.notify();
    }

    pub(super) fn apply_surface_hex_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.apply_custom_hex_input(true, window, cx);
    }

    pub(super) fn apply_accent_hex_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.apply_custom_hex_input(false, window, cx);
    }

    /// Renders the Appearance & Theme settings page.
    pub(super) fn render_appearance(
        &self,
        cfg: &AppConfig,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = cfg.ui_scale_factor();
        let bold = ui_weight_bold();

        let mode_spec = SegmentedTrackSpec {
            pill_pad_y: 3.0,
            pill_pad_x: 9.0,
            font_px: 9.5,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        let preset_card = bento_subcard(
            10.0,
            12.0,
            9.0,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            s,
            palette,
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(s, 8.0)))
                .child(title_subtitle_stack(
                    crate::t!("settings.appearance.theme_mode").into_owned(),
                    Some(
                        bi(
                            cfg.locale,
                            "自动跟随系统暗黑 / 浅色外观",
                            "Automatically follow OS dark or light appearance",
                        )
                        .to_owned(),
                    ),
                    10.5,
                    9.0,
                    bold,
                    true,
                    s,
                    palette,
                ))
                .child(self.config_enum_segmented(
                    "theme-mode-seg",
                    mode_spec,
                    bold,
                    palette,
                    cfg.theme_mode,
                    [
                        (
                            bi(cfg.locale, "跟随系统", "System").to_owned(),
                            ThemeMode::System,
                        ),
                        (
                            bi(cfg.locale, "始终深色", "Always Dark").to_owned(),
                            ThemeMode::AlwaysDark,
                        ),
                        (
                            bi(cfg.locale, "始终浅色", "Always Light").to_owned(),
                            ThemeMode::AlwaysLight,
                        ),
                    ],
                    |c, mode| c.theme_mode = mode,
                    cx,
                )),
        )
        .child(self.render_four_theme_preset_row(cfg, s, bold, palette, cx))
        .into_any_element();

        let wcag_badge = tone_badge(
            bi(cfg.locale, "WCAG 保护", "WCAG Guard"),
            palette.accent_green_soft,
            palette.accent_green_ink,
            8.5,
            FontWeight::MEDIUM,
            s,
        )
        .into_any_element();

        let custom_colors_row = two_col_row(
            self.render_custom_color_card(
                CustomColorCardSpec {
                    key: "surface",
                    title: bi(cfg.locale, "面板底色 (Surface)", "Panel Surface"),
                    subtitle: bi(
                        cfg.locale,
                        "自动判断深浅并生成 L0~L3 阶梯",
                        "Auto-derives L0~L3 tonal hierarchy",
                    ),
                    presets: CUSTOM_SURFACE_SWATCHES,
                    active_hex: cfg.custom_surface_hex.as_deref(),
                    input: &self.surface_hex_input,
                    is_surface: true,
                },
                s,
                bold,
                palette,
                cx,
            ),
            self.render_custom_color_card(
                CustomColorCardSpec {
                    key: "accent",
                    title: bi(cfg.locale, "主题强调色 (Accent)", "Theme Accent"),
                    subtitle: bi(
                        cfg.locale,
                        "自动生成柔底面与高对比文字",
                        "Auto-derives soft tint and contrast ink",
                    ),
                    presets: CUSTOM_ACCENT_SWATCHES,
                    active_hex: cfg.custom_accent_hex.as_deref(),
                    input: &self.accent_hex_input,
                    is_surface: false,
                },
                s,
                bold,
                palette,
                cx,
            ),
            8.0,
            s,
        );

        let live_dim = div()
            .font_family(mono_font_family())
            .text_size(px(spx(s, 9.5)))
            .line_height(px(spx(s, 13.0)))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.accent_blue)
            .child(format!(
                "{:.0} × {:.0} px",
                cfg.scaled_dual_width(),
                cfg.scaled_window_height()
            ))
            .into_any_element();

        let new_badge = tone_badge(
            "NEW",
            palette.bg_selected,
            palette.accent_blue,
            8.0,
            FontWeight::BOLD,
            s,
        )
        .font_family(inter_font_family())
        .into_any_element();

        let row_style_spec = SegmentedTrackSpec {
            pill_pad_y: 3.0,
            pill_pad_x: 7.0,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        let list_style_card = bento_horizontal_card(
            &crate::t!("settings.appearance.row_style_title"),
            Some(new_badge),
            Some(&crate::t!("settings.appearance.row_style_sub")),
            self.config_enum_segmented(
                "list-item-style-seg",
                row_style_spec,
                bold,
                palette,
                cfg.list_item_style,
                ListItemStyle::ALL
                    .iter()
                    .copied()
                    .map(|style| (crate::t!(style.i18n_key()).into_owned(), style)),
                |c, style| c.list_item_style = style,
                cx,
            ),
            8.0,
            12.0,
            11.0,
            s,
            bold,
            palette,
        );

        let font_spec = SegmentedTrackSpec {
            pill_pad_y: 3.0,
            pill_pad_x: 8.0,
            font_px: 9.5,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        let font_density_card = bento_horizontal_card(
            &crate::t!("settings.appearance.font_scale"),
            None,
            None,
            self.config_enum_segmented(
                "ui-font-scale-seg",
                font_spec,
                bold,
                palette,
                cfg.ui_font_scale,
                UiFontScale::ALL
                    .iter()
                    .copied()
                    .map(|fs| (crate::t!(fs.i18n_key()).into_owned(), fs)),
                |c, fs| c.ui_font_scale = fs,
                cx,
            ),
            8.0,
            12.0,
            12.0,
            s,
            bold,
            palette,
        );

        let ui_scale_card = self.render_ui_scale_card(cfg, s, bold, palette, cx);

        let motion_row = two_col_row(
            self.config_switch_card(
                "toggle-vibrancy",
                bi(cfg.locale, "系统原生窗口毛玻璃", "Native Window Vibrancy"),
                bi(
                    cfg.locale,
                    "默认关闭以保三端一致",
                    "Off by default for cross-OS parity",
                ),
                cfg.window_vibrancy,
                false,
                s,
                bold,
                palette,
                cx,
                |c| c.window_vibrancy = !c.window_vibrancy,
            ),
            self.config_switch_card(
                "toggle-smooth-morph",
                bi(
                    cfg.locale,
                    "平滑抽屉与主题渐变",
                    "Smooth Drawer & Theme Fade",
                ),
                bi(
                    cfg.locale,
                    "180ms 缩放 / 280ms 变色",
                    "180ms drawer / 280ms theme fade",
                ),
                cfg.smooth_collapse_animation,
                false,
                s,
                bold,
                palette,
                cx,
                |c| c.smooth_collapse_animation = !c.smooth_collapse_animation,
            ),
            7.0,
            s,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 7.0)))
            .child(sec_head(
                &crate::t!("settings.appearance.preset_section_title"),
                None,
                s,
                bold,
                palette,
            ))
            .child(preset_card)
            .child(sec_head(
                &crate::t!("settings.appearance.custom_colors_title"),
                Some(wcag_badge),
                s,
                bold,
                palette,
            ))
            .child(custom_colors_row)
            .when_some(self.custom_color_error.clone(), |el, err| {
                el.child(status_banner(
                    err,
                    palette.accent_red_soft,
                    palette.accent_red,
                    s,
                    false,
                ))
            })
            .child(sec_head(
                &crate::t!("settings.appearance.density_section_title"),
                Some(live_dim),
                s,
                bold,
                palette,
            ))
            .child(list_style_card)
            .child(font_density_card)
            .child(ui_scale_card)
            .child(motion_row)
            .into_any_element()
    }

    fn render_four_theme_preset_row(
        &self,
        cfg: &AppConfig,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let presets: &[(ThemeId, &str, &str)] = &[
            (
                ThemeId::MinimalLight,
                "Main V2 Light",
                bi(cfg.locale, "浅色默认", "Light Default"),
            ),
            (
                ThemeId::CatppuccinLatte,
                bi(cfg.locale, "Latte 柔和浅", "Latte"),
                bi(cfg.locale, "浅色备选", "Light Alt"),
            ),
            (
                ThemeId::ZedOneDark,
                "One Dark",
                bi(cfg.locale, "深色默认", "Dark Default"),
            ),
            (
                ThemeId::CatppuccinMocha,
                bi(cfg.locale, "Mocha 深紫", "Mocha"),
                bi(cfg.locale, "深色备选", "Dark Alt"),
            ),
        ];

        div()
            .w_full()
            .flex()
            .items_stretch()
            .gap(px(spx(ui_scale, 8.0)))
            .children(presets.iter().copied().map(|(theme_id, name, role_tag)| {
                let active = if theme_id.is_dark() {
                    cfg.dark_theme == theme_id
                } else {
                    cfg.light_theme == theme_id
                };
                let rt = Rc::clone(&self.runtime);
                miniature_theme_card(
                    theme_id,
                    name,
                    role_tag,
                    active,
                    ui_scale,
                    bold_weight,
                    palette,
                    cx.listener(move |_, _, _, cx| {
                        rt.update_config(|c| {
                            if theme_id.is_dark() {
                                c.dark_theme = theme_id;
                                if c.theme_mode == ThemeMode::AlwaysLight {
                                    c.theme_mode = ThemeMode::AlwaysDark;
                                }
                            } else {
                                c.light_theme = theme_id;
                                if c.theme_mode == ThemeMode::AlwaysDark {
                                    c.theme_mode = ThemeMode::AlwaysLight;
                                }
                            }
                        });
                        cx.notify();
                    }),
                )
            }))
            .into_any_element()
    }

    fn render_custom_color_card(
        &self,
        spec: CustomColorCardSpec<'_>,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let is_surface = spec.is_surface;
        let s = ui_scale;

        bento_subcard(9.0, 11.0, 7.0, LayoutSpec::SETTINGS_CARD_RADIUS, s, palette)
            .child(title_subtitle_stack(
                spec.title,
                Some(spec.subtitle.to_owned()),
                10.5,
                8.5,
                bold_weight,
                true,
                s,
                palette,
            ))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 6.0)))
                    .children(
                        spec.presets
                            .iter()
                            .copied()
                            .enumerate()
                            .map(|(idx, hex_str)| {
                                let selected = spec
                                    .active_hex
                                    .is_some_and(|cur| cur.eq_ignore_ascii_case(hex_str))
                                    || (spec.active_hex.is_none() && idx == 0);
                                let swatch_color =
                                    parse_hex_str_hsla(hex_str).unwrap_or(palette.accent_blue);
                                div()
                                    .id(SharedString::from(format!(
                                        "custom-swatch-{}-{}",
                                        spec.key, hex_str
                                    )))
                                    .cursor_pointer()
                                    .size(px(spx(s, 18.0)))
                                    .rounded(px(999.0))
                                    .bg(if selected {
                                        palette.accent_blue_soft
                                    } else {
                                        gpui_kit::transparent_black()
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(move |this, _, win, cx| {
                                        if !was_blind_drag_consumed() {
                                            this.custom_color_error = None;
                                            this.set_custom_hex_slot(
                                                is_surface,
                                                Some(hex_str.to_owned()),
                                                win,
                                                cx,
                                            );
                                            cx.notify();
                                        }
                                    }))
                                    .child(
                                        div()
                                            .size(px(spx(s, if selected { 13.0 } else { 15.0 })))
                                            .rounded(px(999.0))
                                            .bg(swatch_color),
                                    )
                            }),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 5.0)))
                    .child(
                        div().flex_1().min_w_0().child(
                            recessed_input_slot(
                                format!("custom-hex-shield-{}", spec.key),
                                spec.input,
                                23.0,
                                9.5,
                                true,
                                None,
                                s,
                                palette,
                            )
                            .rounded(px(spx(s, 6.0))),
                        ),
                    )
                    .child(card_action_btn(
                        SharedString::from(format!("custom-hex-apply-{}", spec.key)),
                        &crate::t!("settings.appearance.custom_apply"),
                        23.0,
                        8.0,
                        9.0,
                        palette.accent_blue,
                        palette.accent_on_primary,
                        bold_weight,
                        false,
                        false,
                        s,
                        cx.listener(move |this, _, win, cx| {
                            this.apply_custom_hex_input(is_surface, win, cx);
                        }),
                    ))
                    .child(card_action_btn(
                        SharedString::from(format!("custom-hex-reset-{}", spec.key)),
                        &crate::t!("settings.appearance.custom_reset"),
                        23.0,
                        7.0,
                        9.0,
                        palette.bg_control_secondary,
                        palette.text_muted,
                        FontWeight::MEDIUM,
                        false,
                        false,
                        s,
                        cx.listener(move |this, _, win, cx| {
                            this.custom_color_error = None;
                            this.set_custom_hex_slot(is_surface, None, win, cx);
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element()
    }

    fn render_ui_scale_card(
        &self,
        cfg: &AppConfig,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let cur_pct = cfg.normalized_ui_scale_percent();
        let scale_spec = SegmentedTrackSpec {
            pill_pad_y: 3.0,
            pill_pad_x: 6.5,
            font_px: 9.0,
            ..SegmentedTrackSpec::settings_compact(ui_scale)
        };
        let is_custom_pct = !AppConfig::UI_SCALE_PRESETS.contains(&cur_pct);
        let rt_dec = Rc::clone(&self.runtime);
        let rt_inc = Rc::clone(&self.runtime);

        let controls = div()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 5.0)))
            .child(
                self.config_enum_segmented(
                    "ui-scale-preset-seg",
                    scale_spec,
                    bold_weight,
                    palette,
                    cur_pct,
                    AppConfig::UI_SCALE_PRESETS
                        .iter()
                        .copied()
                        .map(|pct| (format!("{pct}%"), pct)),
                    |c, pct| c.apply_ui_scale_percent(pct),
                    cx,
                ),
            )
            .when(is_custom_pct, |el| {
                el.child(
                    div()
                        .h(px(spx(ui_scale, 23.0)))
                        .px(px(spx(ui_scale, 6.0)))
                        .rounded(px(spx(ui_scale, 6.0)))
                        .bg(palette.bg_selected)
                        .flex()
                        .items_center()
                        .font_family(mono_font_family())
                        .text_size(px(spx(ui_scale, 9.0)))
                        .font_weight(bold_weight)
                        .text_color(palette.accent_blue)
                        .child(format!("{cur_pct}%")),
                )
            })
            .child(card_action_btn(
                "ui-scale-dec",
                "−",
                23.0,
                7.0,
                10.0,
                palette.bg_control_secondary,
                palette.text_secondary,
                bold_weight,
                cur_pct <= AppConfig::UI_SCALE_MIN,
                false,
                ui_scale,
                cx.listener(move |_, _, _, cx| {
                    rt_dec.update_config(|c| {
                        let next = AppConfig::step_ui_scale(
                            c.normalized_ui_scale_percent(),
                            -(AppConfig::UI_SCALE_STEP as i16),
                        );
                        c.apply_ui_scale_percent(next);
                    });
                    cx.notify();
                }),
            ))
            .child(card_action_btn(
                "ui-scale-inc",
                "+",
                23.0,
                7.0,
                10.0,
                palette.bg_control_secondary,
                palette.text_secondary,
                bold_weight,
                cur_pct >= AppConfig::UI_SCALE_MAX,
                false,
                ui_scale,
                cx.listener(move |_, _, _, cx| {
                    rt_inc.update_config(|c| {
                        let next = AppConfig::step_ui_scale(
                            c.normalized_ui_scale_percent(),
                            AppConfig::UI_SCALE_STEP as i16,
                        );
                        c.apply_ui_scale_percent(next);
                    });
                    cx.notify();
                }),
            ))
            .into_any_element();

        bento_horizontal_card(
            bi(cfg.locale, "全局等比缩放 (UiScale)", "Global UI Scale"),
            None,
            Some(bi(
                cfg.locale,
                "左右栏、卡片与字体同步缩放",
                "Proportional layout, cards, and typography",
            )),
            controls,
            8.0,
            12.0,
            12.0,
            ui_scale,
            bold_weight,
            palette,
        )
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "miniature theme card binds theme id, localized labels, active flag, scale, weight, palette, and click handler"
)]
fn miniature_theme_card(
    id: ThemeId,
    title: &str,
    role_tag: &str,
    active: bool,
    ui_scale: f32,
    bold_weight: FontWeight,
    palette: &ThemePalette,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let tokens = id.tokens();
    let s = ui_scale;
    div()
        .id(SharedString::from(format!(
            "theme-card-{}",
            id.display_name()
        )))
        .cursor_pointer()
        .flex_1()
        .min_w_0()
        .rounded(px(spx(s, 9.0)))
        .bg(if active {
            palette.accent_blue_soft
        } else {
            palette.bg_surface
        })
        .hover(|st| if active { st } else { st.bg(palette.bg_hover) })
        .p(px(spx(s, 7.0)))
        .flex()
        .flex_col()
        .gap(px(spx(s, 5.0)))
        .on_click(move |ev, win, cx| {
            if !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .child(
            div()
                .w_full()
                .h(px(spx(s, 36.0)))
                .rounded(px(spx(s, 6.0)))
                .bg(hex_to_hsla(tokens.bg_window, 1.0))
                .p(px(spx(s, 4.0)))
                .flex()
                .items_stretch()
                .gap(px(spx(s, 4.0)))
                .child(
                    div()
                        .w(px(spx(s, 26.0)))
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .gap(px(spx(s, 3.0)))
                        .child(
                            div()
                                .w_full()
                                .h(px(spx(s, 9.0)))
                                .rounded(px(spx(s, 2.5)))
                                .bg(hex_to_hsla(tokens.accent_blue, 1.0)),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(spx(s, 9.0)))
                                .rounded(px(spx(s, 2.5)))
                                .bg(hex_to_hsla(tokens.bg_subcard, 1.0)),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .h_full()
                        .rounded(px(spx(s, 4.0)))
                        .bg(hex_to_hsla(tokens.bg_surface, 1.0)),
                ),
        )
        .child(
            div()
                .text_size(px(spx(s, 9.5)))
                .line_height(px(spx(s, 13.0)))
                .font_weight(if active {
                    bold_weight
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if active {
                    palette.accent_blue
                } else {
                    palette.text_primary
                })
                .truncate()
                .child(title.to_owned()),
        )
        .child(
            div()
                .text_size(px(spx(s, 8.5)))
                .line_height(px(spx(s, 11.0)))
                .text_color(if active {
                    palette.accent_blue
                } else {
                    palette.text_placeholder
                })
                .truncate()
                .child(role_tag.to_owned()),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_hex_input_parser_handles_empty_shorthand_and_invalid_values() {
        assert_eq!(parse_custom_hex_input("   "), ParsedCustomHex::Clear);
        assert_eq!(
            parse_custom_hex_input("#f3f1ec"),
            ParsedCustomHex::Normalized("#F3F1EC".to_owned())
        );
        assert_eq!(
            parse_custom_hex_input("25a"),
            ParsedCustomHex::Normalized("#2255AA".to_owned())
        );
        assert_eq!(parse_custom_hex_input("#GGGGGG"), ParsedCustomHex::Invalid);
    }
}
