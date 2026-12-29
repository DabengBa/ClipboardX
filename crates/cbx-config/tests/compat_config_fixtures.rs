//! Deterministic compatibility fixtures for legacy `config.toml` files: v0.8.23 baseline,
//! retired `ui_font_scale` migration, partial/missing hotkeys, OS defaults, forward-compatible
//! unknown fields, and fail-closed malformed/wrong-type counterexamples.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_config::ConfigStore;
use cbx_config::config::WINDOW_STATE_FILE_NAME;
use cbx_domain::{
    AppConfig, ErrorCode, HotkeyTriggerMode, ListItemStyle, Locale, OcrLanguageStrategy, OsKind,
    ThemeId, ThemeMode, UpdateChannel, VaultUnlockPolicy, WebDavSyncCadence,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FIXTURE_ROOT: &str = "tests/fixtures/compat/config";

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> std::io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "cbx_compat_cfg_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn store_from_fixture(
        &self,
        fixture_rel: &str,
    ) -> Result<ConfigStore, Box<dyn std::error::Error>> {
        let config_path = self.path().join("config.toml");
        fs::copy(fixture_path(fixture_rel), &config_path)?;
        Ok(ConfigStore::with_window_state_path(
            config_path,
            self.path().join(WINDOW_STATE_FILE_NAME),
        ))
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn fixture_path(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(FIXTURE_ROOT)
        .join(rel)
}

fn read_fixture(rel: &str) -> Result<String, Box<dyn std::error::Error>> {
    Ok(fs::read_to_string(fixture_path(rel))?)
}

#[test]
fn baseline_v0_8_23_config_preserves_every_explicit_value_and_migrates_legacy_font_scale()
-> TestResult {
    let dir = TempDirGuard::new("baseline")?;
    let original = read_fixture("config_v0_8_23_baseline.toml")?;
    let store = dir.store_from_fixture("config_v0_8_23_baseline.toml")?;

    // Read-only load is side-effect free: no defaults written, no window-state.toml created.
    let loaded = store
        .load_existing_readonly_for_os(OsKind::Windows)?
        .ok_or("baseline fixture must parse")?;
    assert_eq!(fs::read_to_string(store.path())?, original);
    assert!(!store.window_state_path().exists());

    // Portable + machine-local fields remain exactly as persisted in v0.8.23.
    assert_eq!(loaded.portable.locale, Locale::EnUs);
    assert_eq!(loaded.portable.toggle_hotkey, "Alt+V");
    assert_eq!(loaded.portable.compact_hotkey, "Ctrl+\\");
    assert_eq!(loaded.portable.pause_hotkey, "Ctrl+Alt+P");
    assert_eq!(loaded.portable.queue_paste_hotkey, "Ctrl+Shift+G");
    assert_eq!(
        loaded.portable.hotkey_trigger_mode,
        HotkeyTriggerMode::SmartHybrid
    );
    assert_eq!(loaded.portable.hold_threshold_ms, 260);
    assert_eq!(loaded.portable.mouse_hold_threshold_ms, 350);
    assert!(loaded.portable.paste_plain_text_by_default);
    assert!(loaded.portable.sound_on_copy);
    assert!(!loaded.portable.sound_on_paste);
    assert!(!loaded.portable.move_to_top_on_use);
    assert_eq!(loaded.portable.pin_default_opacity_percent, 85);
    assert_eq!(loaded.portable.capsule_collapse_delay_ms, 300);
    assert!(!loaded.portable.auto_edge_snap);
    assert!(!loaded.portable.smooth_collapse_animation);
    assert!(!loaded.portable.hide_favorites_in_all);
    assert_eq!(loaded.portable.theme_mode, ThemeMode::AlwaysDark);
    assert_eq!(loaded.portable.dark_theme, ThemeId::CatppuccinMocha);
    assert_eq!(loaded.portable.light_theme, ThemeId::CatppuccinLatte);
    assert_eq!(
        loaded.portable.custom_surface_hex.as_deref(),
        Some("#112233")
    );
    assert_eq!(
        loaded.portable.custom_accent_hex.as_deref(),
        Some("#445566")
    );
    assert_eq!(
        loaded.portable.list_item_style,
        ListItemStyle::ClassicBadgeTwoLine
    );
    assert!(loaded.portable.window_vibrancy);
    assert!(!loaded.portable.ignore_confidential_clipboard);
    assert!(loaded.portable.hide_from_screen_capture);
    assert!(!loaded.portable.filter_sensitive_secrets);
    assert!(!loaded.portable.ignore_private_browsing);
    assert_eq!(
        loaded.portable.ignored_window_titles,
        vec!["Private Window".to_owned(), "Incognito".to_owned()]
    );
    assert_eq!(
        loaded.portable.ignore_regex_rules,
        vec!["^secret-".to_owned()]
    );
    assert!(!loaded.portable.restore_clipboard_after_autofill);
    assert_eq!(loaded.portable.auto_expire_otp_seconds, 180);
    assert!(!loaded.portable.mask_sensitive_preview);
    assert!(!loaded.portable.capture_file_manager_files);
    assert_eq!(
        loaded.portable.app_blacklist,
        vec!["KeePassXC".to_owned(), "Bitwarden".to_owned()]
    );
    assert!(!loaded.portable.auto_ocr_native);
    assert_eq!(
        loaded.portable.ocr_language_strategy,
        OcrLanguageStrategy::ZhHans
    );
    assert_eq!(loaded.portable.retention.max_days, 90);
    assert_eq!(loaded.portable.retention.max_items, 4321);
    assert_eq!(loaded.portable.retention.max_item_bytes, 10_485_760);
    assert_eq!(loaded.portable.retention.image_max_days, None);
    assert_eq!(loaded.portable.retention.image_max_items, None);
    assert_eq!(loaded.portable.app_paste_rules.len(), 1);
    assert_eq!(loaded.portable.app_paste_rules[0].app_pattern, "Terminal");
    assert_eq!(loaded.portable.app_paste_rules[0].extra_delay_ms, 80);

    assert_eq!(loaded.local.external_editor_command, "code --wait");
    assert!(loaded.local.launch_at_startup);
    assert_eq!(
        loaded.local.vault_unlock_policy,
        VaultUnlockPolicy::OncePerSession
    );
    assert_eq!(loaded.local.vault_timeout_minutes, 15);
    assert_eq!(loaded.local.active_ocr_plugin.as_deref(), Some("rapidocr"));
    assert!(!loaded.local.background_auto_update);
    assert_eq!(loaded.local.update_channel, UpdateChannel::Beta);
    assert_eq!(
        loaded.local.ignored_update_version.as_deref(),
        Some("0.8.20")
    );
    assert!(loaded.local.webdav_sync_enabled);
    assert_eq!(
        loaded.local.webdav_sync_cadence,
        WebDavSyncCadence::Realtime
    );
    assert!(!loaded.local.webdav_pull_on_summon);
    assert_eq!(
        loaded.local.webdav_endpoint_url,
        "https://dav.example.com/dav"
    );
    assert_eq!(loaded.local.webdav_username, "alice");
    assert_eq!(loaded.local.webdav_remote_dir, "ClipboardX-Sync-Alt");
    assert_eq!(loaded.local.sync_device_name, "Office-PC");

    // Legacy flat window geometry deserializes into `window` without being written to config.toml.
    assert_eq!(loaded.window.remembered_window_origin, Some((120, 340)));
    assert_eq!(loaded.window.remembered_capsule_origin, Some((1900, 320)));
    assert_eq!(loaded.window.remembered_window_height, Some(540.0));
    assert_eq!(loaded.window.remembered_slim_width, Some(420.0));
    assert_eq!(loaded.window.remembered_dual_width, Some(700.0));
    assert_eq!(loaded.window.hover_image_zoom_steps, 1);
    assert!(loaded.window.is_compact_mode);

    // Retired `ui_font_scale = "comfortable"` migrates to 125% in memory, leaving disk untouched.
    assert_eq!(loaded.portable.ui_scale_percent, 125);
    Ok(())
}

#[test]
fn legacy_ui_font_scale_presets_migrate_without_overriding_explicit_ui_scale_percent() -> TestResult
{
    let cases = [
        ("config_legacy_ui_font_scale_standard.toml", 110),
        ("config_legacy_ui_font_scale_comfortable.toml", 125),
        ("config_legacy_ui_font_scale_explicit_scale.toml", 140),
    ];
    for (fixture, expected_percent) in cases {
        let dir = TempDirGuard::new("font_scale")?;
        let store = dir.store_from_fixture(fixture)?;
        let original = fs::read_to_string(store.path())?;
        let loaded = store
            .load_existing_readonly_for_os(OsKind::Windows)?
            .ok_or("legacy font fixture must parse")?;
        assert_eq!(
            loaded.portable.ui_scale_percent, expected_percent,
            "fixture {fixture}"
        );
        assert_eq!(
            fs::read_to_string(store.path())?,
            original,
            "read-only load must not rewrite {fixture}"
        );

        // load_or_default yields the same migrated value and stays idempotent across reload.
        let loaded_default = store.load_or_default_for_os(OsKind::Windows)?;
        assert_eq!(loaded_default.portable.ui_scale_percent, expected_percent);
        let reloaded = store
            .load_existing_readonly_for_os(OsKind::Windows)?
            .ok_or("fixture must still parse")?;
        assert_eq!(reloaded.portable.ui_scale_percent, expected_percent);
    }
    Ok(())
}

#[test]
fn partial_config_missing_hotkeys_receives_os_native_defaults_across_platform_matrix() -> TestResult
{
    for os in [OsKind::Windows, OsKind::MacOs, OsKind::Linux] {
        let defaults = AppConfig::default_for_os(os);
        let dir = TempDirGuard::new("partial_os_defaults")?;
        let store = dir.store_from_fixture("config_partial_missing_hotkeys.toml")?;
        let loaded = store
            .load_existing_readonly_for_os(os)?
            .ok_or("partial fixture must parse")?;
        assert_eq!(
            loaded.portable.toggle_hotkey, defaults.portable.toggle_hotkey,
            "toggle_hotkey default for {os:?}"
        );
        assert_eq!(
            loaded.portable.compact_hotkey, defaults.portable.compact_hotkey,
            "compact_hotkey default for {os:?}"
        );
        assert_eq!(
            loaded.portable.pause_hotkey, defaults.portable.pause_hotkey,
            "pause_hotkey default for {os:?}"
        );
        assert_eq!(
            loaded.portable.queue_paste_hotkey, defaults.portable.queue_paste_hotkey,
            "queue_paste_hotkey default for {os:?}"
        );
        // Unrelated explicit values and missing-field defaults are preserved.
        assert_eq!(loaded.portable.locale, Locale::EnUs);
        assert_eq!(loaded.portable.ui_scale_percent, 125);
        assert_eq!(loaded.portable.retention.max_days, 60);
        assert_eq!(loaded.portable.retention.max_items, 1500);
        assert_eq!(
            loaded.portable.retention.max_item_bytes,
            defaults.portable.retention.max_item_bytes
        );
        assert!(loaded.portable.ignore_confidential_clipboard);
    }

    // Explicit toggle_hotkey is never overwritten; omitted siblings still get OS defaults.
    for os in [OsKind::Windows, OsKind::MacOs, OsKind::Linux] {
        let defaults = AppConfig::default_for_os(os);
        let dir = TempDirGuard::new("partial_explicit_hotkey")?;
        let store = dir.store_from_fixture("config_partial_explicit_toggle_hotkey.toml")?;
        let loaded = store
            .load_existing_readonly_for_os(os)?
            .ok_or("partial explicit fixture must parse")?;
        assert_eq!(loaded.portable.toggle_hotkey, "Ctrl+Alt+Space");
        assert_eq!(
            loaded.portable.compact_hotkey,
            defaults.portable.compact_hotkey
        );
        assert_eq!(loaded.portable.pause_hotkey, defaults.portable.pause_hotkey);
        assert_eq!(
            loaded.portable.queue_paste_hotkey,
            defaults.portable.queue_paste_hotkey
        );
    }
    Ok(())
}

#[test]
fn missing_config_is_created_with_os_native_defaults_and_readonly_load_is_side_effect_free()
-> TestResult {
    for os in [OsKind::Windows, OsKind::MacOs, OsKind::Linux] {
        let dir = TempDirGuard::new("os_defaults")?;
        let config_path = dir.path().join("config.toml");
        let window_state_path = dir.path().join(WINDOW_STATE_FILE_NAME);
        let store = ConfigStore::with_window_state_path(config_path.clone(), window_state_path);
        assert_eq!(store.load_existing_readonly_for_os(os)?, None);
        assert!(
            !config_path.exists(),
            "readonly load must not create config"
        );

        let created = store.load_or_default_for_os(os)?;
        let defaults = AppConfig::default_for_os(os);
        assert!(config_path.is_file());
        assert_eq!(created, defaults);
        assert_eq!(
            created.portable.toggle_hotkey,
            if os.is_macos() {
                "Cmd+Shift+V"
            } else {
                "Alt+V"
            }
        );
        assert_eq!(
            created.portable.queue_paste_hotkey,
            if os.is_macos() {
                "Cmd+Shift+G"
            } else {
                "Ctrl+Shift+G"
            }
        );
        let persisted = store
            .load_existing_readonly_for_os(os)?
            .ok_or("created config must be readable")?;
        assert_eq!(persisted, defaults);
    }
    Ok(())
}

#[test]
fn future_unknown_fields_are_ignored_while_known_explicit_values_are_preserved() -> TestResult {
    let dir = TempDirGuard::new("future_fields")?;
    let original = read_fixture("config_future_unknown_fields.toml")?;
    let store = dir.store_from_fixture("config_future_unknown_fields.toml")?;
    let loaded = store
        .load_existing_readonly_for_os(OsKind::Windows)?
        .ok_or("future fixture must parse")?;
    assert_eq!(loaded.portable.locale, Locale::EnUs);
    assert_eq!(loaded.portable.ui_scale_percent, 140);
    assert_eq!(loaded.portable.toggle_hotkey, "Alt+Space");
    assert_eq!(loaded.portable.retention.max_items, 777);
    assert_eq!(
        loaded.portable.retention.max_days,
        AppConfig::default().portable.retention.max_days
    );
    assert_eq!(fs::read_to_string(store.path())?, original);
    Ok(())
}

#[test]
fn malformed_and_wrong_type_counterexamples_fail_closed_without_touching_disk() -> TestResult {
    let counterexamples = [
        "counterexamples/config_malformed_unclosed_array.toml",
        "counterexamples/config_malformed_unclosed_table.toml",
        "counterexamples/config_wrong_type_ui_scale_percent.toml",
        "counterexamples/config_wrong_type_retention_max_items.toml",
        "counterexamples/config_unknown_enum_locale.toml",
    ];
    for fixture in counterexamples {
        let dir = TempDirGuard::new("fail_closed")?;
        let store = dir.store_from_fixture(fixture)?;
        let original = fs::read_to_string(store.path())?;
        let err = store
            .load_existing_readonly_for_os(OsKind::Windows)
            .err()
            .ok_or_else(|| format!("counterexample {fixture} must fail closed"))?;
        assert_eq!(err.code(), ErrorCode::Config, "fixture {fixture}");
        assert_eq!(
            fs::read_to_string(store.path())?,
            original,
            "readonly load must not mutate {fixture}"
        );
        assert!(
            !store.window_state_path().exists(),
            "readonly failure must not create window-state for {fixture}"
        );
    }
    Ok(())
}

#[test]
fn corrupt_counterexample_is_backed_up_and_reset_by_load_or_default() -> TestResult {
    let fixture = "counterexamples/config_malformed_unclosed_array.toml";
    let dir = TempDirGuard::new("corrupt_reset")?;
    let store = dir.store_from_fixture(fixture)?;
    let original = fs::read_to_string(store.path())?;

    let recovered = store.load_or_default_for_os(OsKind::MacOs)?;
    let macos_defaults = AppConfig::default_for_os(OsKind::MacOs);
    assert_eq!(recovered.portable.toggle_hotkey, "Cmd+Shift+V");
    assert_eq!(
        recovered.portable.retention.max_items,
        macos_defaults.portable.retention.max_items
    );

    let mut backups: Vec<PathBuf> = fs::read_dir(dir.path())?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().contains("config.toml.corrupt."))
                .unwrap_or(false)
        })
        .collect();
    backups.sort();
    assert_eq!(backups.len(), 1, "exactly one corrupt backup must exist");
    assert_eq!(fs::read_to_string(&backups[0])?, original);

    let reloaded = store.load_or_default_for_os(OsKind::MacOs)?;
    assert_eq!(reloaded, recovered);
    Ok(())
}

#[test]
fn separate_image_retention_config_persists_and_stays_compatible_with_legacy_files() -> TestResult {
    let dir = TempDirGuard::new("separate_image_retention")?;
    let store = dir.store_from_fixture("config_v0_8_23_baseline.toml")?;
    let mut cfg = store.load_or_default_for_os(OsKind::Windows)?;
    assert!(!cfg.portable.retention.has_separate_image_policy());

    cfg.portable.retention.max_days = 0;
    cfg.portable.retention.max_items = 0;
    cfg.portable.retention.image_max_days = Some(30);
    cfg.portable.retention.image_max_items = Some(500);
    store.save(&cfg)?;

    let reloaded = store.load_or_default_for_os(OsKind::Windows)?;
    assert_eq!(reloaded.portable.retention.max_days, 0);
    assert_eq!(reloaded.portable.retention.max_items, 0);
    assert_eq!(reloaded.portable.retention.image_max_days, Some(30));
    assert_eq!(reloaded.portable.retention.image_max_items, Some(500));

    // Disabling separate image retention removes the optional override keys on disk.
    let mut disabled = reloaded;
    disabled.portable.retention.disable_separate_image_policy();
    store.save(&disabled)?;
    let raw = fs::read_to_string(store.path())?;
    assert!(!raw.contains("image_max_days"));
    assert!(!raw.contains("image_max_items"));
    let reloaded_disabled = store.load_or_default_for_os(OsKind::Windows)?;
    assert!(
        !reloaded_disabled
            .portable
            .retention
            .has_separate_image_policy()
    );
    Ok(())
}
