//! Appearance & Theme preferences page covering color mode strategy, four miniature theme
//! preset cards, two-column custom `#HEX` surface/accent derivation with WCAG contrast guard,
//! list item density style (`DefaultTwoLine` / `CompactSingleLine`), proportional global
//! `UiScale`, and window motion toggles.

use cbx_domain::{AppConfig, LayoutSpec, ListItemStyle, RgbColor, ThemeId, ThemeMode};
use cbx_ui_primitives::{
    ThemePalette, hex_to_hsla, inter_font_family, mono_font_family, parse_hex_str_hsla,
    reset_blind_drag_click_guard, was_blind_drag_consumed,
};
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, FontWeight, MouseButton, SharedString, Window, div, px,
};

use cbx_ui_core::platform_bridge::ui_weight_bold;

use super::SettingsView;
use super::shared::{
    SegmentedTrackSpec, SettingsTitleStyle, SettingsTypography, bento_horizontal_card,
    bento_subcard, card_action_btn, recessed_input_slot, sec_head, spx, status_banner,
    title_subtitle_stack, tone_badge, two_col_row,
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
    match RgbColor::parse_hex(trimmed) {
        Some(hex) => ParsedCustomHex::Normalized(hex.to_hex_uppercase()),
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
            &self.appearance.surface_hex_input
        } else {
            &self.appearance.accent_hex_input
        };
        input.update(cx, |s, cx| s.set_value(display, window, cx));
        self.ports.config().update_config(|c| {
            if is_surface {
                c.portable.custom_surface_hex = hex;
            } else {
                c.portable.custom_accent_hex = hex;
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
            &self.appearance.surface_hex_input
        } else {
            &self.appearance.accent_hex_input
        };
        let raw = input.read(cx).value().to_string();
        match parse_custom_hex_input(&raw) {
            ParsedCustomHex::Clear => {
                self.appearance.custom_color_error = None;
                self.ports.config().update_config(|c| {
                    if is_surface {
                        c.portable.custom_surface_hex = None;
                    } else {
                        c.portable.custom_accent_hex = None;
                    }
                });
            }
            ParsedCustomHex::Normalized(normalized) => {
                self.appearance.custom_color_error = None;
                self.set_custom_hex_slot(is_surface, Some(normalized), window, cx);
            }
            ParsedCustomHex::Invalid => {
                self.appearance.custom_color_error =
                    Some(cbx_config::t!("settings.appearance.custom_hex_invalid").into_owned());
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

        let preset_card = self.render_appearance_preset_card(cfg, s, bold, palette, cx);

        let wcag_badge = tone_badge(
            cbx_config::t!("settings.appearance.wcag_guard_badge").into_owned(),
            palette.accent_green_soft,
            palette.accent_green_ink,
            SettingsTypography::BADGE_PX,
            FontWeight::MEDIUM,
            s,
        )
        .into_any_element();

        let custom_colors_row = two_col_row(
            self.render_custom_color_card(
                CustomColorCardSpec {
                    key: "surface",
                    title: &cbx_config::t!("settings.appearance.custom_surface_label"),
                    subtitle: &cbx_config::t!("settings.appearance.custom_surface_short_sub"),
                    presets: CUSTOM_SURFACE_SWATCHES,
                    active_hex: cfg.portable.custom_surface_hex.as_deref(),
                    input: &self.appearance.surface_hex_input,
                    is_surface: true,
                },
                s,
                palette,
                cx,
            ),
            self.render_custom_color_card(
                CustomColorCardSpec {
                    key: "accent",
                    title: &cbx_config::t!("settings.appearance.custom_accent_label"),
                    subtitle: &cbx_config::t!("settings.appearance.custom_accent_short_sub"),
                    presets: CUSTOM_ACCENT_SWATCHES,
                    active_hex: cfg.portable.custom_accent_hex.as_deref(),
                    input: &self.appearance.accent_hex_input,
                    is_surface: false,
                },
                s,
                palette,
                cx,
            ),
            8.0,
            s,
        );

        let live_dim = div()
            .font_family(mono_font_family())
            .text_size(px(spx(s, SettingsTypography::CONTROL_LABEL_PX)))
            .line_height(px(spx(s, SettingsTypography::CONTROL_LABEL_LH)))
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
            9.0,
            FontWeight::SEMIBOLD,
            s,
        )
        .font_family(inter_font_family())
        .into_any_element();

        let row_style_spec = SegmentedTrackSpec {
            pill_pad_y: 3.5,
            pill_pad_x: 7.0,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        let list_style_card = bento_horizontal_card(
            &cbx_config::t!("settings.appearance.row_style_title"),
            Some(new_badge),
            Some(&cbx_config::t!("settings.appearance.row_style_sub")),
            self.config_enum_segmented(
                "list-item-style-seg",
                row_style_spec,
                bold,
                palette,
                cfg.portable.list_item_style,
                ListItemStyle::ALL
                    .iter()
                    .copied()
                    .map(|style| (cbx_config::t!(style.i18n_key()).into_owned(), style)),
                |c, style| c.portable.list_item_style = style,
                cx,
            ),
            SettingsTypography::CARD_PAD_Y,
            12.0,
            11.0,
            s,
            palette,
        );

        let ui_scale_card = self.render_ui_scale_card(cfg, s, bold, palette, cx);

        let motion_row = two_col_row(
            self.config_switch_card(
                "toggle-vibrancy",
                &cbx_config::t!("settings.appearance.vibrancy_label"),
                &cbx_config::t!("settings.appearance.vibrancy_short_sub"),
                cfg.portable.window_vibrancy,
                false,
                s,
                palette,
                cx,
                |c| c.portable.window_vibrancy = !c.portable.window_vibrancy,
            ),
            self.config_switch_card(
                "toggle-smooth-morph",
                &cbx_config::t!("settings.appearance.smooth_fade_label"),
                &cbx_config::t!("settings.appearance.smooth_fade_sub"),
                cfg.portable.smooth_collapse_animation,
                false,
                s,
                palette,
                cx,
                |c| c.portable.smooth_collapse_animation = !c.portable.smooth_collapse_animation,
            ),
            7.0,
            s,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 8.0)))
            .child(sec_head(
                &cbx_config::t!("settings.appearance.preset_section_title"),
                None,
                s,
                palette,
            ))
            .child(preset_card)
            .child(sec_head(
                &cbx_config::t!("settings.appearance.custom_colors_title"),
                Some(wcag_badge),
                s,
                palette,
            ))
            .child(custom_colors_row)
            .when_some(self.appearance.custom_color_error.clone(), |el, err| {
                el.child(status_banner(
                    err,
                    palette.accent_red_soft,
                    palette.accent_red,
                    s,
                    false,
                ))
            })
            .child(sec_head(
                &cbx_config::t!("settings.appearance.density_section_title"),
                Some(live_dim),
                s,
                palette,
            ))
            .child(list_style_card)
            .child(ui_scale_card)
            .child(motion_row)
            .into_any_element()
    }

    /// Renders the theme mode selector card with four preset previews.
    fn render_appearance_preset_card(
        &self,
        cfg: &AppConfig,
        s: f32,
        bold: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let mode_spec = SegmentedTrackSpec {
            pill_pad_y: 3.5,
            pill_pad_x: 9.0,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        bento_subcard(
            SettingsTypography::CARD_PAD_Y,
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
                    cbx_config::t!("settings.appearance.theme_mode").into_owned(),
                    Some(cbx_config::t!("settings.appearance.mode_follow_os_sub").into_owned()),
                    SettingsTitleStyle::Card,
                    false,
                    s,
                    palette,
                ))
                .child(self.config_enum_segmented(
                    "theme-mode-seg",
                    mode_spec,
                    bold,
                    palette,
                    cfg.portable.theme_mode,
                    [
                        (
                            cbx_config::t!("settings.appearance.mode_system_short").into_owned(),
                            ThemeMode::System,
                        ),
                        (
                            cbx_config::t!("settings.appearance.mode_dark_short").into_owned(),
                            ThemeMode::AlwaysDark,
                        ),
                        (
                            cbx_config::t!("settings.appearance.mode_light_short").into_owned(),
                            ThemeMode::AlwaysLight,
                        ),
                    ],
                    |c, mode| c.portable.theme_mode = mode,
                    cx,
                )),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(s, 8.0)))
                .child(title_subtitle_stack(
                    cbx_config::t!("settings.appearance.renderer").into_owned(),
                    Some(cbx_config::t!("settings.appearance.renderer_sub").into_owned()),
                    SettingsTitleStyle::Card,
                    false,
                    s,
                    palette,
                ))
                .child(self.config_enum_segmented(
                    "renderer-mode-seg",
                    mode_spec,
                    bold,
                    palette,
                    cfg.local.render_preference,
                    [
                        (
                            cbx_config::t!("settings.appearance.renderer_auto").into_owned(),
                            cbx_domain::RenderPreference::Auto,
                        ),
                        (
                            cbx_config::t!("settings.appearance.renderer_cpu").into_owned(),
                            cbx_domain::RenderPreference::Cpu,
                        ),
                        (
                            cbx_config::t!("settings.appearance.renderer_gpu").into_owned(),
                            cbx_domain::RenderPreference::Gpu,
                        ),
                    ],
                    |c, mode| c.local.render_preference = mode,
                    cx,
                )),
        )
        .child(self.render_four_theme_preset_row(cfg, s, palette, cx))
        .into_any_element()
    }

    fn render_four_theme_preset_row(
        &self,
        cfg: &AppConfig,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let presets = [
            (
                ThemeId::MinimalLight,
                std::borrow::Cow::Borrowed("Main V2 Light"),
                cbx_config::t!("settings.appearance.preset_light_default"),
            ),
            (
                ThemeId::CatppuccinLatte,
                cbx_config::t!("settings.appearance.preset_latte_name"),
                cbx_config::t!("settings.appearance.preset_light_alt"),
            ),
            (
                ThemeId::ZedOneDark,
                std::borrow::Cow::Borrowed("One Dark"),
                cbx_config::t!("settings.appearance.preset_dark_default"),
            ),
            (
                ThemeId::CatppuccinMocha,
                cbx_config::t!("settings.appearance.preset_mocha_name"),
                cbx_config::t!("settings.appearance.preset_dark_alt"),
            ),
        ];

        div()
            .w_full()
            .flex()
            .items_stretch()
            .gap(px(spx(ui_scale, 8.0)))
            .children(presets.into_iter().map(|(theme_id, name, role_tag)| {
                let active = if theme_id.is_dark() {
                    cfg.portable.dark_theme == theme_id
                } else {
                    cfg.portable.light_theme == theme_id
                };
                let rt = self.ports.clone();
                miniature_theme_card(
                    theme_id,
                    &name,
                    &role_tag,
                    active,
                    ui_scale,
                    palette,
                    cx.listener(move |_, _, _, cx| {
                        rt.config().update_config(|c| {
                            if theme_id.is_dark() {
                                c.portable.dark_theme = theme_id;
                                if c.portable.theme_mode == ThemeMode::AlwaysLight {
                                    c.portable.theme_mode = ThemeMode::AlwaysDark;
                                }
                            } else {
                                c.portable.light_theme = theme_id;
                                if c.portable.theme_mode == ThemeMode::AlwaysDark {
                                    c.portable.theme_mode = ThemeMode::AlwaysLight;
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
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let is_surface = spec.is_surface;
        let s = ui_scale;

        bento_subcard(
            SettingsTypography::CARD_PAD_Y,
            12.0,
            7.5,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            s,
            palette,
        )
        .child(title_subtitle_stack(
            spec.title,
            Some(spec.subtitle.to_owned()),
            SettingsTitleStyle::Card,
            false,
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
                                .on_mouse_down(MouseButton::Left, |_, _, _| {
                                    reset_blind_drag_click_guard();
                                })
                                .on_click(cx.listener(move |this, _, win, cx| {
                                    if !was_blind_drag_consumed() {
                                        this.appearance.custom_color_error = None;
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
                            25.0,
                            SettingsTypography::CONTROL_LABEL_PX,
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
                    &cbx_config::t!("settings.appearance.custom_apply"),
                    25.0,
                    8.5,
                    SettingsTypography::HINT_PX,
                    palette.accent_blue,
                    palette.accent_on_primary,
                    FontWeight::MEDIUM,
                    false,
                    false,
                    s,
                    cx.listener(move |this, _, win, cx| {
                        this.apply_custom_hex_input(is_surface, win, cx);
                    }),
                ))
                .child(card_action_btn(
                    SharedString::from(format!("custom-hex-reset-{}", spec.key)),
                    &cbx_config::t!("settings.appearance.custom_reset"),
                    25.0,
                    7.5,
                    SettingsTypography::HINT_PX,
                    palette.bg_control_secondary,
                    palette.text_tertiary,
                    FontWeight::MEDIUM,
                    false,
                    false,
                    s,
                    cx.listener(move |this, _, win, cx| {
                        this.appearance.custom_color_error = None;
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
            pill_pad_y: 3.5,
            pill_pad_x: 6.5,
            ..SegmentedTrackSpec::settings_compact(ui_scale)
        };
        let is_custom_pct = !AppConfig::UI_SCALE_PRESETS.contains(&cur_pct);
        let rt_dec = self.ports.clone();
        let rt_inc = self.ports.clone();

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
                        .px(px(spx(ui_scale, 6.5)))
                        .rounded(px(spx(ui_scale, 6.0)))
                        .bg(palette.bg_selected)
                        .flex()
                        .items_center()
                        .font_family(mono_font_family())
                        .text_size(px(spx(ui_scale, SettingsTypography::HINT_PX)))
                        .font_weight(FontWeight::MEDIUM)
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
                    rt_dec.config().update_config(|c| {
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
                    rt_inc.config().update_config(|c| {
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
            &cbx_config::t!("settings.appearance.ui_scale_label"),
            None,
            Some(&cbx_config::t!("settings.appearance.ui_scale_sub")),
            controls,
            SettingsTypography::CARD_PAD_Y,
            12.0,
            12.0,
            ui_scale,
            palette,
        )
    }
}

fn miniature_theme_card(
    id: ThemeId,
    title: &str,
    role_tag: &str,
    active: bool,
    ui_scale: f32,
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
                .text_size(px(spx(s, 10.5)))
                .line_height(px(spx(s, 14.5)))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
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
                .text_size(px(spx(s, SettingsTypography::BADGE_PX)))
                .line_height(px(spx(s, SettingsTypography::BADGE_LH)))
                .text_color(if active {
                    palette.accent_blue
                } else {
                    palette.text_tertiary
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
