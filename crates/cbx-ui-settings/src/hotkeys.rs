//! Hotkeys preferences page providing four live global hotkey recording cards,
//! smart hybrid / hold-to-peek / toggle activation mode selection, stationary mouse-button
//! hold invocation, capability-gated native `Win+V` registry takeover, and a read-only
//! panel keyboard shortcut cheat sheet.

use std::rc::Rc;

use cbx_domain::{
    AppConfig, CapturedHotkeyEvent, HotkeyCaptureSubscription, HotkeyTriggerMode, LayoutSpec,
    MouseTriggerButton, QuickPasteHotkeyPrefix,
};
use cbx_ui_primitives::{
    ThemePalette, inter_font_family, mono_font_family, reset_blind_drag_click_guard,
    was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, FontWeight, MouseButton, Window, div, px};

use cbx_ipc::host::HotkeySlot;
use cbx_ui_core::platform_bridge::ui_weight_bold;

use super::SettingsView;
use super::shared::{
    SegmentClickHandler, SegmentedTrackSpec, SettingsTypography, bento_horizontal_card,
    bento_subcard, bento_switch_card, sec_head, sec_pill_btn, segmented_track_bar, spx,
    status_banner, two_col_row,
};

pub(super) fn poll_capture_event(
    subscription: &dyn HotkeyCaptureSubscription,
) -> Option<CapturedHotkeyEvent> {
    let mut last_warning = None;
    while let Some(event) = subscription.try_recv() {
        match event {
            CapturedHotkeyEvent::Cancelled
            | CapturedHotkeyEvent::ReservedBlocked(_)
            | CapturedHotkeyEvent::Captured(_) => return Some(event),
            CapturedHotkeyEvent::MissingModifier | CapturedHotkeyEvent::Unsupported(_) => {
                last_warning = Some(event);
            }
        }
    }
    last_warning
}

fn hotkey_cheat_sheet_rows(
    is_cmd_mod: bool,
) -> impl Iterator<Item = (&'static str, &'static str, &'static str, &'static str)> {
    [
        (
            cbx_domain::cheatsheet_filter_tab_cycle_label(),
            "settings.general.cheatsheet_switch_tab",
            cbx_domain::cheatsheet_enter_pair_label(),
            "settings.general.cheatsheet_enter",
        ),
        (
            cbx_domain::ShortcutAction::CopyOnlyAndDismiss.cheatsheet_label(is_cmd_mod),
            "settings.general.cheatsheet_copy_dismiss",
            cbx_domain::ShortcutAction::CopyOnly.cheatsheet_label(is_cmd_mod),
            "settings.general.cheatsheet_copy_only",
        ),
        (
            cbx_domain::cheatsheet_quick_paste_range_label(is_cmd_mod),
            "settings.general.cheatsheet_1_9",
            cbx_domain::ShortcutAction::ToggleBatchSelectAll.cheatsheet_label(is_cmd_mod),
            "settings.general.cheatsheet_select_all",
        ),
        (
            cbx_domain::cheatsheet_edit_content_and_alias_label(is_cmd_mod),
            "settings.general.cheatsheet_edit_alias",
            cbx_domain::cheatsheet_pin_and_favorite_label(is_cmd_mod),
            "settings.general.cheatsheet_pin_fav",
        ),
        (
            cbx_domain::cheatsheet_group_assign_and_filter_label(is_cmd_mod),
            "settings.general.cheatsheet_group",
            cbx_domain::ShortcutAction::PinToScreen.cheatsheet_label(is_cmd_mod),
            "settings.general.cheatsheet_pin_screen",
        ),
        (
            cbx_domain::ShortcutAction::ClearUnprotectedPrompt.cheatsheet_label(is_cmd_mod),
            "settings.general.cheatsheet_clear_history",
            cbx_domain::cheatsheet_pin_reorder_label(is_cmd_mod),
            "settings.general.cheatsheet_reorder_pins",
        ),
        (
            cbx_domain::cheatsheet_extend_selection_label(),
            "settings.general.cheatsheet_extend_selection",
            cbx_domain::ShortcutAction::CopyOcrText.cheatsheet_label(is_cmd_mod),
            "settings.general.cheatsheet_copy_ocr",
        ),
        (
            cbx_domain::ShortcutAction::PasteVaultUsername.cheatsheet_label(is_cmd_mod),
            "settings.general.cheatsheet_paste_username",
            cbx_domain::ShortcutAction::NewVaultEntry.cheatsheet_label(is_cmd_mod),
            "settings.general.cheatsheet_new_vault_entry",
        ),
        (
            cbx_domain::cheatsheet_delete_and_undo_label(is_cmd_mod),
            "settings.general.cheatsheet_del_undo",
            cbx_domain::cheatsheet_search_and_compact_label(is_cmd_mod),
            "settings.general.cheatsheet_search_compact",
        ),
        (
            cbx_domain::ShortcutAction::ToggleSpacePreview.cheatsheet_label(is_cmd_mod),
            "settings.general.cheatsheet_space",
            cbx_domain::ShortcutAction::HideOrClearSearch.cheatsheet_label(is_cmd_mod),
            "settings.general.cheatsheet_esc",
        ),
    ]
    .into_iter()
}

impl SettingsView {
    fn render_hotkey_win_v_section(
        &self,
        cfg: &AppConfig,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let disabled = !self.cached_capabilities.global_hotkey_state().is_usable();

        let supports_win_v = self.ports.desktop().supports_native_win_v_takeover();
        let win_v_active = supports_win_v
            && self.ports.desktop().is_native_win_v_takeover_enabled()
            && cfg.portable.toggle_hotkey.eq_ignore_ascii_case("Win+V");
        supports_win_v.then(|| {
            div()
                .w_full()
                .debug_selector(|| "win-v-takeover-section".to_owned())
                .flex()
                .flex_col()
                .gap(px(spx(s, 8.0)))
                .child(sec_head(
                    &cbx_config::t!("settings.hotkeys.win_v_section_title"),
                    None,
                    s,
                    palette,
                ))
                .child(bento_switch_card(
                    "toggle-native-win-v",
                    &cbx_config::t!("settings.hotkeys.win_v_title"),
                    &cbx_config::t!("settings.hotkeys.win_v_sub"),
                    win_v_active,
                    disabled,
                    s,
                    palette,
                    cx.listener(move |this, _, _, cx| {
                        if disabled {
                            return;
                        }
                        this.stop_hotkey_recording();
                        let next_enable = !win_v_active;
                        match this.ports.desktop().set_native_win_v_takeover(next_enable) {
                            Ok(()) => {
                                let target_hotkey = if next_enable {
                                    Some("Win+V")
                                } else if this
                                    .ports
                                    .config()
                                    .snapshot_config()
                                    .portable
                                    .toggle_hotkey
                                    .eq_ignore_ascii_case("Win+V")
                                {
                                    Some("Alt+V")
                                } else {
                                    None
                                };
                                this.hotkeys.error = target_hotkey.and_then(|spec| {
                                    this.ports
                                        .hotkeys()
                                        .update_hotkey(HotkeySlot::Toggle, spec.to_owned())
                                        .err()
                                        .map(|err| {
                                            cbx_config::t!(
                                                "settings.general.hotkey_err_conflict",
                                                reason = err
                                            )
                                            .into_owned()
                                        })
                                });
                            }
                            Err(err) => {
                                this.hotkeys.error = Some(err.to_string());
                            }
                        }
                        cx.notify();
                    }),
                ))
                .when(win_v_active, |el| {
                    el.child(
                        status_banner(
                            cbx_config::t!("settings.hotkeys.win_v_active_hint").into_owned(),
                            palette.accent_blue_soft,
                            palette.accent_blue,
                            s,
                            false,
                        )
                        .id("win-v-active-hint")
                        .debug_selector(|| "win-v-active-hint".to_owned()),
                    )
                })
                .into_any_element()
        })
    }

    fn render_quick_paste_section(
        &self,
        cfg: &AppConfig,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let bold = ui_weight_bold();

        let is_cmd_mod = self.cached_capabilities.primary_modifier_is_command;
        let quick_paste_prefix = cfg.portable.quick_paste_hotkey_prefix;
        let quick_paste_section: AnyElement = if self
            .cached_capabilities
            .supports_quick_paste_hotkeys
        {
            let qp_spec = SegmentedTrackSpec {
                pill_pad_y: 3.5,
                pill_pad_x: 6.5,
                ..SegmentedTrackSpec::settings_compact(s)
            };
            let qp_items: Vec<(String, bool, SegmentClickHandler)> = QuickPasteHotkeyPrefix::ALL
                .iter()
                .copied()
                .map(|prefix| {
                    let label = prefix
                        .display_label(is_cmd_mod)
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            cbx_config::t!("settings.hotkeys.quick_paste_off").into_owned()
                        });
                    let handler: SegmentClickHandler =
                        Rc::new(cx.listener(move |this, _, _, cx| {
                            this.stop_hotkey_recording();
                            this.hotkeys.error = this
                                .ports
                                .hotkeys()
                                .update_quick_paste_hotkey_prefix(prefix)
                                .err();
                            cx.notify();
                        }));
                    (label, quick_paste_prefix == prefix, handler)
                })
                .collect();
            let high_conflict_chord = quick_paste_prefix
                .is_high_conflict()
                .then(|| quick_paste_prefix.example_chord_range(is_cmd_mod))
                .flatten();
            let recommended_chord = QuickPasteHotkeyPrefix::CtrlAlt
                .example_chord_range(is_cmd_mod)
                .unwrap_or("Ctrl+Alt+1~9");

            div()
                .w_full()
                .debug_selector(|| "quick-paste-hotkeys-section".to_owned())
                .flex()
                .flex_col()
                .gap(px(spx(s, 8.0)))
                .child(bento_horizontal_card(
                    &cbx_config::t!("settings.hotkeys.quick_paste_title"),
                    None,
                    Some(&cbx_config::t!("settings.hotkeys.quick_paste_sub")),
                    segmented_track_bar("quick-paste-prefix-seg", qp_spec, bold, qp_items, palette),
                    10.5,
                    13.0,
                    12.0,
                    s,
                    palette,
                ))
                .when_some(high_conflict_chord, |el, chord| {
                    el.child(
                        status_banner(
                            cbx_config::t!(
                                "settings.hotkeys.quick_paste_high_conflict_hint",
                                chord = chord,
                                recommended = recommended_chord
                            )
                            .into_owned(),
                            palette.accent_amber_soft,
                            palette.accent_amber_ink,
                            s,
                            false,
                        )
                        .id("quick-paste-conflict-banner")
                        .debug_selector(|| "quick-paste-conflict-banner".to_owned()),
                    )
                })
                .into_any_element()
        } else {
            status_banner(
                cbx_config::t!("settings.hotkeys.quick_paste_wayland_hint").into_owned(),
                palette.accent_blue_soft,
                palette.accent_blue,
                s,
                false,
            )
            .id("quick-paste-wayland-banner")
            .debug_selector(|| "quick-paste-wayland-banner".to_owned())
            .into_any_element()
        };
        quick_paste_section
    }

    fn render_hotkey_cheat_sheet(&self, s: f32, palette: &ThemePalette) -> AnyElement {
        let cheat_rows =
            hotkey_cheat_sheet_rows(self.cached_capabilities.primary_modifier_is_command);
        bento_subcard(
            10.0,
            13.0,
            7.0,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            s,
            palette,
        )
        .children(cheat_rows.map(|(k1, d1, k2, d2)| {
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(spx(s, 10.0)))
                .child(cheat_sheet_cell(
                    k1,
                    &cbx_config::i18n::translate(d1),
                    s,
                    palette,
                ))
                .child(cheat_sheet_cell(
                    k2,
                    &cbx_config::i18n::translate(d2),
                    s,
                    palette,
                ))
        }))
        .child(
            div()
                .text_size(px(spx(s, SettingsTypography::CONTROL_LABEL_PX)))
                .line_height(px(spx(s, SettingsTypography::CONTROL_LABEL_LH)))
                .text_color(palette.text_secondary)
                .child(cbx_config::t!("settings.general.cheatsheet_scope").to_string()),
        )
        .into_any_element()
    }

    /// Renders the Hotkeys settings page.
    pub(super) fn render_hotkeys(
        &self,
        cfg: &AppConfig,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = cfg.ui_scale_factor();
        let bold = ui_weight_bold();

        let hotkey_state = self.cached_capabilities.global_hotkey_state();
        let disabled = !hotkey_state.is_usable();
        let runtime_issue = self.ports.hotkeys().last_hotkey_issue();

        let rt_reset = self.ports.clone();
        let reset_pill = (!disabled).then(|| {
            sec_pill_btn(
                "settings-reset-hotkeys",
                &cbx_config::t!("settings.general.reset_hotkeys"),
                palette.bg_subcard,
                palette.text_tertiary,
                None,
                s,
                cx.listener(move |this, _, _, cx| {
                    this.stop_hotkey_recording();
                    this.hotkeys.error = rt_reset.hotkeys().reset_default_hotkeys().err();
                    cx.notify();
                }),
            )
        });

        let cards_grid = self.render_hotkey_cards_grid(cfg, disabled, s, palette, cx);
        let (trigger_card, mouse_trigger_card) =
            self.render_hotkey_mechanism_cards(cfg, s, bold, palette, cx);

        let win_v_section = self.render_hotkey_win_v_section(cfg, s, palette, cx);

        let quick_paste_section = self.render_quick_paste_section(cfg, s, palette, cx);

        let cheat_sheet = self.render_hotkey_cheat_sheet(s, palette);

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 10.0)))
            .child(sec_head(
                &cbx_config::t!("settings.general.hotkey_global_section_title"),
                reset_pill,
                s,
                palette,
            ))
            .child(cards_grid)
            .child(quick_paste_section)
            .when_some(self.hotkeys.error.clone(), |el, err| {
                el.child(status_banner(
                    err,
                    palette.accent_red_soft,
                    palette.accent_red,
                    s,
                    false,
                ))
            })
            .when_some(
                runtime_issue.filter(|_| self.hotkeys.error.is_none() && !disabled),
                |el, issue| {
                    el.child(status_banner(
                        issue,
                        palette.accent_amber_soft,
                        palette.accent_amber_ink,
                        s,
                        false,
                    ))
                },
            )
            .when(self.ports.hotkeys().is_hotkey_hook_active(), |el| {
                el.child(
                    div()
                        .text_size(px(spx(s, SettingsTypography::CONTROL_LABEL_PX)))
                        .line_height(px(spx(s, SettingsTypography::CONTROL_LABEL_LH)))
                        .text_color(palette.text_tertiary)
                        .child(
                            cbx_config::t!("settings.general.hotkey_system_hook_active")
                                .into_owned(),
                        ),
                )
            })
            .when_some(hotkey_state.reason_locale_key(), |el, reason_key| {
                el.child(status_banner(
                    cbx_config::i18n::translate(reason_key).into_owned(),
                    palette.accent_amber_soft,
                    palette.accent_amber_ink,
                    s,
                    false,
                ))
            })
            .when_some(win_v_section, |el, sec| el.child(sec))
            .child(sec_head(
                &cbx_config::t!("settings.general.hotkey_mechanism_section_title"),
                None,
                s,
                palette,
            ))
            .child(trigger_card)
            .child(sec_head(
                &cbx_config::t!("settings.hotkeys.mouse_section_title"),
                None,
                s,
                palette,
            ))
            .child(mouse_trigger_card)
            .child(sec_head(
                &cbx_config::t!("settings.general.hotkey_cheatsheet_section_title"),
                None,
                s,
                palette,
            ))
            .child(cheat_sheet)
            .into_any_element()
    }

    /// Renders the two-row grid of four global hotkey recording cards plus queue hint banner.
    fn render_hotkey_cards_grid(
        &self,
        cfg: &AppConfig,
        disabled: bool,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let slot_card =
            |id, label: &str, combo: &str, primary, slot, cx: &mut Context<'_, Self>| {
                hotkey_record_card(
                    id,
                    label,
                    combo,
                    primary,
                    self.hotkeys.recording_hotkey == Some(slot),
                    disabled,
                    s,
                    palette,
                    cx.listener(move |this, _, window, cx| {
                        if !disabled {
                            this.begin_hotkey_recording(slot, window, cx);
                        }
                    }),
                )
            };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 8.0)))
            .child(two_col_row(
                slot_card(
                    "hotkey-row-toggle",
                    &cbx_config::t!("settings.general.hotkey_toggle_label"),
                    &cfg.portable.toggle_hotkey,
                    true,
                    HotkeySlot::Toggle,
                    cx,
                ),
                slot_card(
                    "hotkey-row-queue-advance",
                    &cbx_config::t!("settings.hotkeys.queue_advance_card"),
                    &cfg.portable.queue_paste_hotkey,
                    false,
                    HotkeySlot::QueueAdvance,
                    cx,
                ),
                8.0,
                s,
            ))
            .child(two_col_row(
                slot_card(
                    "hotkey-row-compact",
                    &cbx_config::t!("settings.general.hotkey_compact_label"),
                    &cfg.portable.compact_hotkey,
                    false,
                    HotkeySlot::Compact,
                    cx,
                ),
                slot_card(
                    "hotkey-row-pause",
                    &cbx_config::t!("settings.general.hotkey_pause_label"),
                    &cfg.portable.pause_hotkey,
                    false,
                    HotkeySlot::Pause,
                    cx,
                ),
                8.0,
                s,
            ))
            .child(status_banner(
                cbx_config::t!(
                    "settings.hotkeys.queue_workflow_hint",
                    hotkey = cfg.portable.queue_paste_hotkey
                )
                .into_owned(),
                palette.bg_subcard,
                palette.text_secondary,
                s,
                false,
            ))
            .into_any_element()
    }

    /// Renders the trigger-mode selector card and stationary mouse-button trigger card.
    fn render_hotkey_mechanism_cards(
        &self,
        cfg: &AppConfig,
        s: f32,
        bold: gpui_kit::FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> (AnyElement, AnyElement) {
        let trig_spec = SegmentedTrackSpec {
            pill_pad_y: 3.5,
            pill_pad_x: 7.5,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        let trigger_card = bento_horizontal_card(
            &cbx_config::t!("settings.general.hotkey_mode"),
            None,
            Some(&cbx_config::t!("settings.general.hotkey_mode_sub")),
            self.config_enum_segmented(
                "hotkey-trigger-seg",
                trig_spec,
                bold,
                palette,
                cfg.portable.hotkey_trigger_mode,
                [
                    (
                        cbx_config::t!("settings.general.mode_hybrid_short").into_owned(),
                        HotkeyTriggerMode::SmartHybrid,
                    ),
                    (
                        cbx_config::t!("settings.general.mode_hold_short").into_owned(),
                        HotkeyTriggerMode::HoldToPeek,
                    ),
                    (
                        cbx_config::t!("settings.general.mode_toggle_short").into_owned(),
                        HotkeyTriggerMode::Toggle,
                    ),
                ],
                |c, mode| c.portable.hotkey_trigger_mode = mode,
                cx,
            ),
            11.0,
            13.0,
            12.0,
            s,
            palette,
        );

        let mouse_spec = SegmentedTrackSpec {
            pill_pad_y: 3.5,
            pill_pad_x: 7.0,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        let mouse_trigger_card = div()
            .w_full()
            .debug_selector(|| "mouse-trigger-card".to_owned())
            .child(bento_horizontal_card(
                &cbx_config::t!("settings.hotkeys.mouse_trigger_title"),
                None,
                Some(&cbx_config::t!("settings.hotkeys.mouse_trigger_sub")),
                self.config_enum_segmented(
                    "mouse-trigger-seg",
                    mouse_spec,
                    bold,
                    palette,
                    cfg.portable.mouse_trigger_button,
                    MouseTriggerButton::ALL
                        .iter()
                        .copied()
                        .map(|btn| (cbx_config::t!(btn.i18n_key()).into_owned(), btn)),
                    |c, btn| c.portable.mouse_trigger_button = btn,
                    cx,
                ),
                10.5,
                13.0,
                12.0,
                s,
                palette,
            ))
            .into_any_element();
        (trigger_card, mouse_trigger_card)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "hotkey recorder card binds id, title, combo, primary/recording/disabled states, scale, theme, and click callback"
)]
fn hotkey_record_card(
    id: &'static str,
    label: &str,
    combo: &str,
    is_primary_slot: bool,
    recording: bool,
    disabled: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let pill_text = if recording {
        cbx_config::t!("settings.general.hotkey_press_prompt").into_owned()
    } else {
        format_hotkey_display(combo)
    };
    let highlighted = recording || is_primary_slot;
    let (pill_bg, pill_fg) = if disabled {
        (palette.bg_control_secondary, palette.text_muted)
    } else if highlighted {
        (palette.bg_selected, palette.accent_blue)
    } else {
        (palette.bg_control_secondary, palette.text_primary)
    };

    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .when(!disabled, |el| el.cursor_pointer())
        .when(disabled, |el| el.opacity(0.55))
        .flex_1()
        .min_w_0()
        .min_h(px(spx(ui_scale, 63.0)))
        .rounded(px(spx(ui_scale, LayoutSpec::SETTINGS_CARD_RADIUS)))
        .bg(palette.bg_subcard)
        .when(!disabled, |el| {
            el.hover(|st| st.bg(palette.accent_blue_soft))
        })
        .pt(px(spx(ui_scale, 10.0)))
        .pb(px(spx(ui_scale, 11.0)))
        .px(px(spx(ui_scale, 11.0)))
        .flex()
        .flex_col()
        .items_start()
        .justify_between()
        .gap(px(spx(ui_scale, 8.0)))
        .on_mouse_down(MouseButton::Left, |_, _, _| {
            reset_blind_drag_click_guard();
        })
        .on_click(move |ev, win, cx| {
            if !disabled && !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .child(
            div()
                .w_full()
                .text_size(px(spx(ui_scale, SettingsTypography::PAGE_SUBTITLE_PX)))
                .line_height(px(spx(ui_scale, SettingsTypography::PAGE_SUBTITLE_LH)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text_secondary)
                .truncate()
                .child(label.to_owned()),
        )
        .child(
            div()
                .max_w_full()
                .rounded(px(spx(ui_scale, 6.0)))
                .bg(pill_bg)
                .py(px(spx(ui_scale, 4.5)))
                .px(px(spx(ui_scale, 9.5)))
                .font_family(mono_font_family())
                .text_size(px(spx(ui_scale, 11.0)))
                .line_height(px(spx(ui_scale, 15.0)))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pill_fg)
                .truncate()
                .child(pill_text),
        )
        .into_any_element()
}

fn cheat_sheet_cell(
    keycap: &str,
    description: &str,
    ui_scale: f32,
    palette: &ThemePalette,
) -> AnyElement {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(spx(ui_scale, 7.5)))
        .child(
            div()
                .flex_shrink_0()
                .rounded(px(spx(ui_scale, 5.0)))
                .bg(palette.bg_control_secondary)
                .py(px(spx(ui_scale, 2.5)))
                .px(px(spx(ui_scale, 6.5)))
                .font_family(inter_font_family())
                .text_size(px(spx(ui_scale, SettingsTypography::BADGE_PX)))
                .line_height(px(spx(ui_scale, SettingsTypography::BADGE_LH)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text_secondary)
                .child(keycap.to_owned()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(spx(ui_scale, SettingsTypography::CONTROL_LABEL_PX)))
                .line_height(px(spx(ui_scale, SettingsTypography::CONTROL_LABEL_LH)))
                .text_color(palette.text_tertiary)
                .truncate()
                .child(description.to_owned()),
        )
        .into_any_element()
}

fn format_hotkey_display(combo: &str) -> String {
    combo.replace('+', " + ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cheatsheet_pairs_panel_shortcuts_with_their_descriptions() {
        use cbx_domain::ShortcutAction;
        for cmd in [false, true] {
            let actions = hotkey_cheat_sheet_rows(cmd)
                .flat_map(|(k1, d1, k2, d2)| [(k1, d1), (k2, d2)])
                .collect::<Vec<_>>();
            let label = |action: ShortcutAction| action.cheatsheet_label(cmd);
            for (key, name) in [
                (
                    label(ShortcutAction::ClearUnprotectedPrompt),
                    "clear_history",
                ),
                (
                    cbx_domain::cheatsheet_pin_reorder_label(cmd),
                    "reorder_pins",
                ),
                (
                    cbx_domain::cheatsheet_extend_selection_label(),
                    "extend_selection",
                ),
                (label(ShortcutAction::CopyOcrText), "copy_ocr"),
                (label(ShortcutAction::PasteVaultUsername), "paste_username"),
                (label(ShortcutAction::NewVaultEntry), "new_vault_entry"),
            ] {
                let id = format!("settings.general.cheatsheet_{name}");
                assert!(actions.contains(&(key, id.as_str())), "missing {key}: {id}");
            }
        }
        for (_, left, _, right) in hotkey_cheat_sheet_rows(false) {
            for id in [left, right] {
                assert_ne!(cbx_config::i18n::translate_in_locale("zh-CN", id), id);
            }
        }
        for (locale, scope) in [("zh-CN", "双栏"), ("en-US", "dual-pane")] {
            assert!(
                cbx_config::i18n::translate_in_locale(locale, "settings.general.cheatsheet_scope")
                    .contains(scope)
            );
        }
    }

    #[test]
    fn hotkey_display_formats_plus_delimiters_cleanly() {
        assert_eq!(format_hotkey_display("Alt+V"), "Alt + V");
        assert_eq!(format_hotkey_display("Ctrl+Alt+P"), "Ctrl + Alt + P");
        assert_eq!(format_hotkey_display("F9"), "F9");
    }
}
