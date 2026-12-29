use super::*;

#[test]
fn default_config_is_valid_and_capability_aware() {
    let cfg = AppConfig::default();
    assert_eq!(cfg.portable.toggle_hotkey, "Alt+V");
    assert_eq!(
        AppConfig::default_for_os(OsKind::MacOs)
            .portable
            .toggle_hotkey,
        "Cmd+Shift+V"
    );
    assert_eq!(
        AppConfig::default_for_capabilities(&PlatformCapabilities::macos_cocoa(true))
            .portable
            .toggle_hotkey,
        "Cmd+Shift+V"
    );
    assert_eq!(cfg.portable.retention.max_days, 30);
    assert_eq!(cfg.portable.retention.max_items, 2000);
    assert!(cfg.portable.ignore_confidential_clipboard);
    assert!(!cfg.portable.hide_from_screen_capture);
    assert!(cfg.portable.filter_sensitive_secrets);
    assert!(cfg.portable.ignore_private_browsing);
    assert!(cfg.portable.ignored_window_titles.is_empty());
    assert!(cfg.portable.ignore_regex_rules.is_empty());
    assert!(cfg.portable.app_blacklist.is_empty());
    assert_eq!(cfg.portable.auto_expire_otp_seconds, 0);
    assert_eq!(AppConfig::preset_password_manager_blacklist().len(), 11);
    assert_eq!(cfg.portable.ui_scale_percent, 100);
    assert_eq!(cfg.portable.list_item_style, ListItemStyle::DefaultTwoLine);
    assert_eq!(cfg.portable.capsule_collapse_delay_ms, 0);
    assert_eq!(
        cfg.portable.ocr_language_strategy,
        OcrLanguageStrategy::MixedZhEn
    );
    assert_eq!(cfg.effective_window_height(), 440.0);
    assert_eq!(cfg.effective_dual_width(), 732.0);
    assert_eq!(cfg.effective_slim_width(), 300.0);
    assert_eq!(cfg.effective_left_column_width(), 280.0);
    assert_eq!(SettingsTab::ALL.len(), 9);
    assert_eq!(SettingsTab::GROUPS.len(), 3);
}

#[test]
fn empty_toml_deserializes_with_privacy_protections_enabled_by_default() {
    let parsed: AppConfig = toml::from_str("").unwrap_or_default();
    assert!(parsed.portable.ignore_confidential_clipboard);
    assert!(parsed.portable.filter_sensitive_secrets);
    assert!(parsed.portable.ignore_private_browsing);
    assert!(!parsed.portable.hide_from_screen_capture);
    assert!(parsed.portable.ignored_window_titles.is_empty());
    assert!(parsed.portable.ignore_regex_rules.is_empty());
    assert!(parsed.portable.app_blacklist.is_empty());
    assert_eq!(parsed.portable.auto_expire_otp_seconds, 0);

    let partial = r#"locale = "en-US""#;
    let parsed_partial: AppConfig = toml::from_str(partial).unwrap_or_default();
    assert_eq!(parsed_partial.portable.locale, Locale::EnUs);
    assert!(parsed_partial.portable.ignore_confidential_clipboard);
    assert!(parsed_partial.portable.ignore_private_browsing);
    assert!(parsed_partial.portable.filter_sensitive_secrets);
    assert!(parsed_partial.portable.app_blacklist.is_empty());
}

#[test]
fn counterexample_explicit_false_overrides_default_on_privacy_filters() {
    let raw = r#"
ignore_confidential_clipboard = false
filter_sensitive_secrets = false
ignore_private_browsing = false
"#;
    let parsed: Option<AppConfig> = toml::from_str(raw).ok();
    assert!(parsed.is_some());
    if let Some(cfg) = parsed {
        assert!(!cfg.portable.ignore_confidential_clipboard);
        assert!(!cfg.portable.filter_sensitive_secrets);
        assert!(!cfg.portable.ignore_private_browsing);
    }
}

#[test]
fn property_privacy_defaults_hold_across_all_platforms_and_explicit_opt_outs() {
    for os in [OsKind::Windows, OsKind::MacOs, OsKind::Linux] {
        let cfg = AppConfig::default_for_os(os);
        assert!(cfg.portable.ignore_confidential_clipboard);
        assert!(cfg.portable.filter_sensitive_secrets);
        assert!(cfg.portable.ignore_private_browsing);
        assert!(!cfg.portable.hide_from_screen_capture);
    }

    for conf in [false, true] {
        for secrets in [false, true] {
            for private_browse in [false, true] {
                let raw = format!(
                    "ignore_confidential_clipboard = {conf}\nfilter_sensitive_secrets = {secrets}\nignore_private_browsing = {private_browse}\n"
                );
                let parsed: Option<AppConfig> = toml::from_str(&raw).ok();
                assert!(parsed.is_some());
                if let Some(cfg) = parsed {
                    assert_eq!(cfg.portable.ignore_confidential_clipboard, conf);
                    assert_eq!(cfg.portable.filter_sensitive_secrets, secrets);
                    assert_eq!(cfg.portable.ignore_private_browsing, private_browse);
                }
            }
        }
    }
}

#[test]
fn counterexample_toml_serialization_emits_no_window_geometry_and_avoids_value_after_table() {
    let mut cfg = AppConfig::default_for_os(OsKind::Windows);
    cfg.local.external_editor_command = "code --wait".to_owned();
    cfg.local.webdav_endpoint_url = "https://dav.example/root".to_owned();
    cfg.portable
        .app_paste_rules
        .push(AppPasteRule::new("Terminal"));
    cfg.window.remembered_window_origin = Some((120, 240));
    cfg.window.is_compact_mode = true;

    let encoded = toml::to_string_pretty(&cfg);
    assert!(encoded.is_ok(), "toml serialization failed: {encoded:?}");
    if let Ok(raw) = encoded {
        assert!(!raw.contains("remembered_window_origin"));
        assert!(!raw.contains("is_compact_mode"));
        let roundtrip: Result<AppConfig, _> = toml::from_str(&raw);
        assert!(roundtrip.is_ok(), "toml roundtrip failed: {roundtrip:?}");
        if let Ok(parsed) = roundtrip {
            assert_eq!(parsed.local, cfg.local);
            assert_eq!(parsed.portable, cfg.portable);
            assert!(parsed.window.is_default());
        }
    }
}

#[test]
fn counterexample_portable_preferences_json_never_contains_machine_local_or_window_keys() {
    let mut cfg = AppConfig::default_for_os(OsKind::Windows);
    cfg.local.external_editor_command = "evil.exe".to_owned();
    cfg.local.webdav_endpoint_url = "https://secret.dav".to_owned();
    cfg.local.active_ocr_plugin = Some("rapidocr".to_owned());
    cfg.window.remembered_window_origin = Some((42, 84));

    let portable_toml = toml::Value::try_from(&cfg.portable).ok();
    assert!(portable_toml.is_some());
    if let Some(toml::Value::Table(map)) = portable_toml {
        for forbidden in [
            "external_editor_command",
            "launch_at_startup",
            "vault_unlock_policy",
            "vault_timeout_minutes",
            "active_ocr_plugin",
            "background_auto_update",
            "update_channel",
            "ignored_update_version",
            "webdav_sync_enabled",
            "webdav_sync_cadence",
            "webdav_pull_on_summon",
            "webdav_endpoint_url",
            "webdav_username",
            "webdav_remote_dir",
            "sync_device_name",
            "remembered_window_origin",
            "remembered_capsule_origin",
            "remembered_window_height",
            "remembered_slim_width",
            "remembered_dual_width",
            "hover_image_zoom_steps",
            "hover_text_zoom_steps",
            "is_compact_mode",
            "ui_font_scale",
        ] {
            assert!(
                !map.contains_key(forbidden),
                "PortablePreferences unexpectedly serialized forbidden key `{forbidden}`"
            );
        }
    }
}

#[test]
fn effective_window_dimensions_honor_and_clamp_custom_bounds() {
    let mut cfg = AppConfig::default();
    cfg.window.remembered_window_height = Some(640.0);
    assert_eq!(cfg.effective_window_height(), 640.0);
    cfg.window.remembered_window_height = Some(180.0);
    assert_eq!(cfg.effective_window_height(), AppConfig::WINDOW_HEIGHT_MIN);
    cfg.window.remembered_window_height = Some(2600.0);
    assert_eq!(cfg.effective_window_height(), AppConfig::WINDOW_HEIGHT_MAX);
    cfg.window.remembered_window_height = Some(f32::NAN);
    assert_eq!(cfg.effective_window_height(), cfg.scaled_window_height());

    cfg.window.remembered_slim_width = Some(412.6);
    assert_eq!(cfg.effective_slim_width(), 413.0);
    cfg.window.remembered_slim_width = Some(200.0);
    assert_eq!(cfg.effective_slim_width(), 288.0);
    cfg.window.remembered_slim_width = None;
    cfg.window.remembered_dual_width = Some(820.2);
    assert_eq!(cfg.effective_dual_width(), 820.0);
    cfg.window.remembered_dual_width = Some(500.0);
    assert_eq!(cfg.effective_dual_width(), 640.0);
}

#[test]
fn ui_scale_and_list_item_style_maintain_exact_virtual_row_stride_invariants() {
    let mut cfg = AppConfig::default();
    cfg.portable.ui_scale_percent = 100;
    cfg.portable.list_item_style = ListItemStyle::DefaultTwoLine;
    assert_eq!(
        cfg.scaled_list_row_height_for(LayoutSpec::LIST_ROW_HEIGHT),
        46.0
    );
    assert_eq!(cfg.scaled_list_row_stride(), 48.0);
    cfg.portable.list_item_style = ListItemStyle::ClassicBadgeTwoLine;
    assert_eq!(
        cfg.scaled_list_row_height_for(LayoutSpec::LIST_ROW_HEIGHT),
        46.0
    );
    assert_eq!(cfg.scaled_list_row_stride(), 48.0);
    assert!(cfg.portable.list_item_style.shows_leading_type_badge());

    cfg.portable.list_item_style = ListItemStyle::CompactSingleLine;
    assert_eq!(
        cfg.scaled_list_row_height_for(LayoutSpec::LIST_ROW_HEIGHT),
        31.0
    );
    assert_eq!(cfg.scaled_list_row_stride(), 33.5);

    for &scale in &[90_u16, 100, 115, 125, 140, 150] {
        for &style in ListItemStyle::ALL {
            cfg.portable.ui_scale_percent = scale;
            cfg.portable.list_item_style = style;
            for &base in &[31.0_f32, 44.0, 45.0, 46.0] {
                let h = cfg.scaled_list_row_height_for(base);
                let g = cfg.scaled_list_row_gap_for(2.0);
                let stride = cfg.scaled_list_row_stride_for(base, 2.0);
                assert!((stride - (h + g)).abs() < 1e-5);
            }
        }
    }

    cfg.portable.ui_scale_percent = 125;
    cfg.portable.list_item_style = ListItemStyle::DefaultTwoLine;
    assert_eq!(cfg.scaled_dual_width(), 915.0);
    assert_eq!(cfg.scaled_slim_width(), 375.0);
    assert_eq!(cfg.scaled_window_height(), 550.0);
    assert_eq!(AppConfig::step_ui_scale(100, 5), 105);
    assert_eq!(AppConfig::step_ui_scale(150, 5), 150);
    assert_eq!(AppConfig::step_ui_scale(90, -5), 90);
}

#[test]
fn counterexample_legacy_300ms_collapse_delay_migrates_to_0ms_and_excludes_300ms_preset() {
    assert!(!AppConfig::CAPSULE_COLLAPSE_DELAY_PRESETS_MS.contains(&300));
    assert_eq!(AppConfig::CAPSULE_COLLAPSE_DELAY_PRESETS_MS[0], 0);

    let mut legacy_cfg = AppConfig::default();
    legacy_cfg.portable.capsule_collapse_delay_ms = 300;
    legacy_cfg.window.remembered_dual_width = Some(700.0);
    legacy_cfg.normalize_legacy_fields();
    assert_eq!(legacy_cfg.portable.capsule_collapse_delay_ms, 0);
    assert_eq!(legacy_cfg.window.remembered_dual_width, None);
    assert_eq!(legacy_cfg.effective_dual_width(), 732.0);
}

#[test]
fn counterexample_ui_scale_115_to_150_locks_inter_row_whitespace_to_100_percent_baseline() {
    let base_h = LayoutSpec::LIST_ROW_HEIGHT;
    let core_h = 30.0;
    let baseline_chrome = base_h - core_h;
    let baseline_gap = LayoutSpec::LIST_ROW_GAP;

    for &scale_pct in &[115_u16, 125, 140, 150] {
        let s = f32::from(scale_pct) / 100.0;
        let damped_h = AppConfig::compute_damped_row_height(base_h, core_h, s);
        let damped_gap = AppConfig::compute_damped_row_gap(baseline_gap, s);
        let naive_linear_h = (base_h * s).round();

        assert!(
            damped_h < naive_linear_h,
            "damped row height ({damped_h}) must stay tighter than linear scaling ({naive_linear_h}) at {scale_pct}%"
        );
        assert_eq!(damped_gap, baseline_gap);
        let actual_chrome = damped_h - (core_h * s).round();
        assert!(
            (actual_chrome - baseline_chrome).abs() <= 1.0,
            "vertical chrome whitespace ({actual_chrome}) drifted from 100% baseline ({baseline_chrome}) at {scale_pct}%"
        );
    }
}

#[test]
fn property_damped_row_height_and_left_column_width_invariants_hold_across_scales_and_slim_widths()
{
    for scale_pct in (AppConfig::UI_SCALE_MIN..=AppConfig::UI_SCALE_MAX).step_by(5) {
        let mut prev_h = 0.0_f32;
        for base_h in [31.0_f32, 44.0, 45.0, 46.0] {
            let mut cfg = AppConfig::default();
            cfg.portable.ui_scale_percent = scale_pct;
            cfg.portable.list_item_style = if (base_h - 31.0).abs() < 0.1 {
                ListItemStyle::CompactSingleLine
            } else {
                ListItemStyle::DefaultTwoLine
            };
            let h = cfg.scaled_list_row_height_for(base_h);
            assert!(h >= prev_h, "row height must be monotonic in base height");
            prev_h = h;
        }

        for slim_px in [288.0_f32, 300.0, 360.0, 460.0, 640.0] {
            let mut cfg = AppConfig::default();
            cfg.portable.ui_scale_percent = scale_pct;
            cfg.window.remembered_slim_width = Some(slim_px);
            let slim_inner = (cfg.effective_slim_width() - cfg.scale_px(10.0) * 2.0).round();
            assert_eq!(
                cfg.effective_left_column_width(),
                slim_inner.max(cfg.scale_px(240.0)),
                "dual-pane left column must match slim inner width at scale={scale_pct}%, slim={slim_px}"
            );
            assert!(
                cfg.effective_dual_width() >= cfg.effective_slim_width() + 200.0,
                "dual-pane width must always leave room for the right island"
            );
        }
    }
}

#[test]
fn counterexample_legacy_260ms_hold_threshold_migrates_to_500ms_without_overwriting_custom_values()
{
    assert_eq!(
        AppConfig::default().portable.hold_threshold_ms,
        AppConfig::DEFAULT_HOLD_THRESHOLD_MS
    );

    let mut legacy = AppConfig::default();
    legacy.portable.hold_threshold_ms = 260;
    legacy.normalize_legacy_fields();
    assert_eq!(legacy.portable.hold_threshold_ms, 500);

    for custom in [180_u64, 350, 500, 750] {
        let mut user_cfg = AppConfig::default();
        user_cfg.portable.hold_threshold_ms = custom;
        user_cfg.normalize_legacy_fields();
        assert_eq!(user_cfg.portable.hold_threshold_ms, custom);
    }
}

#[test]
fn counterexample_wayland_default_capsule_config_resolves_to_auto_hide_for_zero_swapchain_standby()
{
    let cfg = AppConfig::default();
    assert_eq!(
        cfg.portable.blur_behavior,
        WindowBlurBehavior::DockRightCapsule
    );

    let wayland_pure =
        PlatformCapabilities::linux_wayland(false, crate::ClipboardWatchMode::EventDriven);
    let wayland_xw =
        PlatformCapabilities::linux_wayland(true, crate::ClipboardWatchMode::EventDriven);
    assert_eq!(
        cfg.effective_blur_behavior(&wayland_pure),
        WindowBlurBehavior::AutoHide
    );
    assert_eq!(
        cfg.effective_blur_behavior(&wayland_xw),
        WindowBlurBehavior::AutoHide
    );
    assert_eq!(
        cfg.portable.blur_behavior,
        WindowBlurBehavior::DockRightCapsule
    );
}

#[test]
fn property_effective_blur_behavior_degrades_capsule_only_without_edge_docking_and_preserves_persisted_field()
 {
    let all_caps = [
        PlatformCapabilities::windows_desktop(),
        PlatformCapabilities::macos_cocoa(true),
        PlatformCapabilities::linux_x11(),
        PlatformCapabilities::linux_wayland(false, crate::ClipboardWatchMode::EventDriven),
        PlatformCapabilities::linux_wayland(true, crate::ClipboardWatchMode::EventDriven),
    ];
    for configured in [
        WindowBlurBehavior::DockRightCapsule,
        WindowBlurBehavior::AutoHide,
    ] {
        let mut cfg = AppConfig::default();
        cfg.portable.blur_behavior = configured;
        for caps in &all_caps {
            let effective = cfg.effective_blur_behavior(caps);
            if caps.edge_capsule_docking {
                assert_eq!(effective, configured);
            } else {
                assert_eq!(effective, WindowBlurBehavior::AutoHide);
            }
            assert_eq!(cfg.portable.blur_behavior, configured);
        }
    }
}

#[test]
fn sound_cues_default_to_disabled_across_all_platforms_and_legacy_toml() {
    for os in [OsKind::Windows, OsKind::MacOs, OsKind::Linux] {
        let cfg = AppConfig::default_for_os(os);
        assert!(!cfg.portable.sound_on_copy);
        assert!(!cfg.portable.sound_on_paste);
    }
    let mut serialized = toml::to_string(&AppConfig::default()).unwrap_or_default();
    serialized = serialized
        .lines()
        .filter(|l| !l.starts_with("sound_on_"))
        .collect::<Vec<_>>()
        .join("\n");
    let parsed: Option<AppConfig> = toml::from_str(&serialized).ok();
    assert!(parsed.is_some());
    if let Some(cfg) = parsed {
        assert!(!cfg.portable.sound_on_copy);
        assert!(!cfg.portable.sound_on_paste);
    }
}

#[test]
fn counterexample_apply_ui_scale_percent_rescales_user_resized_window_instead_of_pinning_old_size()
{
    let mut cfg = AppConfig::default();
    cfg.portable.ui_scale_percent = 100;
    cfg.window.remembered_slim_width = Some(360.0);
    cfg.window.remembered_dual_width = Some(820.0);
    cfg.window.remembered_window_height = Some(540.0);
    cfg.apply_ui_scale_percent(125);
    assert_eq!(cfg.portable.ui_scale_percent, 125);
    assert_eq!(cfg.window.remembered_slim_width, Some(450.0));
    assert_eq!(cfg.window.remembered_dual_width, Some(1025.0));
    assert_eq!(cfg.window.remembered_window_height, Some(675.0));

    cfg.apply_ui_scale_percent(125);
    assert_eq!(cfg.window.remembered_slim_width, Some(450.0));
    assert_eq!(cfg.window.remembered_dual_width, Some(1025.0));
    assert_eq!(cfg.window.remembered_window_height, Some(675.0));
}

#[test]
fn property_apply_ui_scale_percent_keeps_dimensions_bounded_and_monotone() {
    for &start in &[80_u16, 90, 100, 115, 130, 150] {
        for &target in &[70_u16, 80, 90, 100, 115, 125, 150, 180] {
            let mut cfg = AppConfig::default();
            cfg.portable.ui_scale_percent = start;
            cfg.window.remembered_slim_width = Some(350.0);
            cfg.window.remembered_dual_width = Some(800.0);
            cfg.window.remembered_window_height = Some(520.0);
            cfg.apply_ui_scale_percent(target);
            assert!(
                (AppConfig::UI_SCALE_MIN..=AppConfig::UI_SCALE_MAX)
                    .contains(&cfg.portable.ui_scale_percent)
            );
            let slim = cfg.window.remembered_slim_width.unwrap_or_default();
            let dual = cfg.window.remembered_dual_width.unwrap_or_default();
            let height = cfg.window.remembered_window_height.unwrap_or_default();
            assert!((AppConfig::SLIM_WIDTH_MIN..=AppConfig::SLIM_WIDTH_MAX).contains(&slim));
            assert!((AppConfig::DUAL_WIDTH_MIN..=AppConfig::DUAL_WIDTH_MAX).contains(&dual));
            assert!(
                (AppConfig::WINDOW_HEIGHT_MIN..=AppConfig::WINDOW_HEIGHT_MAX).contains(&height)
            );
            if cfg.portable.ui_scale_percent > start {
                assert!(slim >= 350.0);
                assert!(dual >= 800.0);
                assert!(height >= 520.0);
            } else if cfg.portable.ui_scale_percent < start {
                assert!(slim <= 350.0);
                assert!(dual <= 800.0);
                assert!(height <= 520.0);
            }
        }
    }
}

#[test]
fn screen_center_popup_position_and_follow_cursor_monitor_roundtrip_and_preserve_user_choice() {
    assert_eq!(WindowPopupPosition::ALL.len(), 5);
    assert!(WindowPopupPosition::ALL.contains(&WindowPopupPosition::ScreenCenter));
    for os in [OsKind::Windows, OsKind::MacOs, OsKind::Linux] {
        let cfg = AppConfig::default_for_os(os);
        assert!(cfg.portable.follow_cursor_monitor);
        assert_eq!(cfg.portable.popup_position, WindowPopupPosition::AutoEdge);
    }
    // Legacy TOML without `follow_cursor_monitor` defaults to `true`.
    let legacy: AppConfig =
        toml::from_str("popup_position = \"remember_last\"").unwrap_or_default();
    assert_eq!(
        legacy.portable.popup_position,
        WindowPopupPosition::RememberLast
    );
    assert!(legacy.portable.follow_cursor_monitor);

    // Explicit user configuration roundtrips cleanly and survives legacy normalization.
    let custom_toml = "popup_position = \"screen_center\"\nfollow_cursor_monitor = false\n";
    let mut custom: AppConfig = toml::from_str(custom_toml).unwrap_or_default();
    custom.normalize_legacy_fields();
    assert_eq!(
        custom.portable.popup_position,
        WindowPopupPosition::ScreenCenter
    );
    assert!(!custom.portable.follow_cursor_monitor);
    let serialized = toml::to_string(&custom).unwrap_or_default();
    assert!(serialized.contains("popup_position = \"screen_center\""));
    assert!(serialized.contains("follow_cursor_monitor = false"));
}

#[test]
fn old_configs_default_to_auto_and_backend_is_machine_local() {
    let old: AppConfig = toml::from_str("").expect("empty config");
    assert_eq!(old.local.render_preference, RenderPreference::Auto);
    for mode in [
        RenderPreference::Auto,
        RenderPreference::Cpu,
        RenderPreference::Gpu,
    ] {
        let mut cfg = old.clone();
        cfg.local.render_preference = mode;
        let encoded = toml::to_string(&cfg).expect("serialize");
        let loaded: AppConfig = toml::from_str(&encoded).expect("deserialize");
        assert_eq!(loaded.local.render_preference, mode);
        assert_eq!(loaded.portable, old.portable);
    }
}

#[test]
fn retention_policy_separate_image_overrides_default_none_and_roundtrip() {
    let legacy_raw = "[retention]\nmax_days = 0\nmax_items = 0\nmax_item_bytes = 20971520\n";
    let legacy: AppConfig = toml::from_str(legacy_raw).expect("parse legacy retention");
    assert_eq!(legacy.portable.retention.image_max_days, None);
    assert_eq!(legacy.portable.retention.image_max_items, None);
    assert!(!legacy.portable.retention.has_separate_image_policy());
    assert_eq!(legacy.portable.retention.effective_image_max_days(), 0);
    assert_eq!(legacy.portable.retention.effective_image_max_items(), 0);
    let legacy_encoded = toml::to_string(&legacy).expect("serialize legacy retention");
    assert!(!legacy_encoded.contains("image_max_days"));
    assert!(!legacy_encoded.contains("image_max_items"));

    let mut split = legacy.clone();
    split.portable.retention.enable_separate_image_policy();
    assert_eq!(
        split.portable.retention.image_max_days,
        Some(RetentionPolicy::DEFAULT_IMAGE_MAX_DAYS)
    );
    assert_eq!(
        split.portable.retention.image_max_items,
        Some(RetentionPolicy::DEFAULT_IMAGE_MAX_ITEMS)
    );
    let encoded = toml::to_string(&split).expect("serialize split retention");
    let reloaded: AppConfig = toml::from_str(&encoded).expect("reload split retention");
    assert_eq!(reloaded.portable.retention, split.portable.retention);

    // Explicit Some(0) preserves unlimited image retention while keeping separate mode active.
    let zero_override =
        "[retention]\nmax_days = 30\nmax_items = 500\nimage_max_days = 0\nimage_max_items = 0\n";
    let parsed_zero: AppConfig = toml::from_str(zero_override).expect("parse zero override");
    assert!(parsed_zero.portable.retention.has_separate_image_policy());
    assert_eq!(parsed_zero.portable.retention.image_max_days, Some(0));
    assert_eq!(parsed_zero.portable.retention.image_max_items, Some(0));
    assert_eq!(parsed_zero.portable.retention.effective_image_max_days(), 0);
    assert_eq!(
        parsed_zero.portable.retention.effective_image_max_items(),
        0
    );
}
