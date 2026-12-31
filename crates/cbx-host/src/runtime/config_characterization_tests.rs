//! Characterization tests locking `AppRuntime` configuration persistence and hotkey validation.
use cbx_ipc::host::HotkeySlot;
use cbx_ipc::host::UiEvent;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_domain::{AppConfig, AppPasteRule, HotkeyTriggerMode};

use crate::runtime::AppRuntime;
use crate::test_support::acquire_headless_ui_test_lock;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "cbx_host_char_{label}_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::create_dir_all(&path);
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn build_runtime(dir: &TempDirGuard) -> Result<Rc<AppRuntime>, Box<dyn std::error::Error>> {
    Ok(AppRuntime::new_for_headless_ui_test(dir.path.clone())?)
}

fn read_config_toml(dir: &TempDirGuard) -> Result<String, Box<dyn std::error::Error>> {
    Ok(std::fs::read_to_string(dir.path.join("config.toml"))?)
}

#[test]
fn characterization_update_config_persists_snapshot_and_emits_config_updated() -> TestResult {
    let _serial = acquire_headless_ui_test_lock();
    let dir = TempDirGuard::new("update_config");
    let rt = build_runtime(&dir)?;
    let _ = rt.drain_ui_events();
    let before = rt.snapshot_config();
    assert_eq!(before.portable.retention.max_items, 2000);

    let returned = rt.update_config(|c| {
        c.portable.retention.max_items = 3456;
        c.portable.show_tray_icon = false;
        c.local.vault_timeout_minutes = 17;
    });
    assert_eq!(returned.portable.retention.max_items, 3456);
    assert_eq!(rt.snapshot_config().portable.retention.max_items, 3456);
    assert!(!rt.snapshot_config().portable.show_tray_icon);
    assert_eq!(rt.snapshot_config().local.vault_timeout_minutes, 17);
    let events = rt.drain_ui_events();
    assert!(
        events.contains(&UiEvent::ConfigUpdated),
        "ConfigUpdated must be emitted"
    );

    // Disk reflects the persisted snapshot after the persister flush.
    rt.flush_pending_config();
    let on_disk = read_config_toml(&dir)?;
    assert!(
        on_disk.contains("3456"),
        "config.toml must contain persisted retention: {on_disk}"
    );
    assert!(on_disk.contains("vault_timeout_minutes = 17"));
    // Window geometry never leaks into config.toml.
    assert!(!on_disk.contains("remembered_window"));
    // The engine accepted the updated config command without error (fire-and-forget actor path).
    Ok(())
}

#[test]
fn characterization_mutate_app_paste_rules_persists_and_publishes() -> TestResult {
    let _serial = acquire_headless_ui_test_lock();
    let dir = TempDirGuard::new("paste_rules");
    let rt = build_runtime(&dir)?;
    rt.mutate_app_paste_rules(|rules| {
        rules.push(AppPasteRule {
            app_pattern: "com.example.editor".to_string(),
            format_mode: cbx_domain::AppPasteFormatMode::ForcePlainText,
            shortcut_mode: cbx_domain::AppPasteShortcutMode::AutoQuirk,
            extra_delay_ms: 0,
            enabled: true,
        });
    });
    let rules = rt.snapshot_config().portable.app_paste_rules.clone();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].app_pattern, "com.example.editor");
    rt.flush_pending_config();
    let on_disk = read_config_toml(&dir)?;
    assert!(
        on_disk.contains("com.example.editor"),
        "rules persist to config.toml"
    );
    Ok(())
}

#[test]
fn characterization_window_state_persistence_clamps_and_stays_out_of_config_toml() -> TestResult {
    let _serial = acquire_headless_ui_test_lock();
    let dir = TempDirGuard::new("window_state");
    let rt = build_runtime(&dir)?;
    let config_before = read_config_toml(&dir)?;

    // Height clamps to [WINDOW_HEIGHT_MIN, WINDOW_HEIGHT_MAX]; non-finite values clear the field.
    rt.persist_window_height(Some(10_000.0));
    assert_eq!(
        rt.snapshot_config().effective_window_height(),
        cbx_domain::AppConfig::WINDOW_HEIGHT_MAX
    );
    rt.persist_window_height(Some(10.0));
    assert_eq!(
        rt.snapshot_config().effective_window_height(),
        cbx_domain::AppConfig::WINDOW_HEIGHT_MIN
    );
    rt.persist_window_height(Some(f32::NAN));
    assert_eq!(rt.snapshot_config().window.remembered_window_height, None);

    // Width clamps independently per slim/dual mode.
    rt.persist_window_width(true, Some(9_999.0));
    assert_eq!(
        rt.snapshot_config().window.remembered_slim_width,
        Some(cbx_domain::AppConfig::SLIM_WIDTH_MAX)
    );
    rt.persist_window_width(false, Some(1.0));
    assert_eq!(
        rt.snapshot_config().window.remembered_dual_width,
        Some(cbx_domain::AppConfig::DUAL_WIDTH_MIN)
    );
    rt.persist_window_width(false, Some(f32::INFINITY));
    assert_eq!(rt.snapshot_config().window.remembered_dual_width, None);

    // Origin persists verbatim.
    let capsule = cbx_domain::SavedCapsule {
        anchor: cbx_domain::SavedCapsuleAnchor::Top(350),
        origin: (321, 10),
        work: (0, 0, 1920, 1080),
    };
    rt.persist_window_placement((140, 260), Some(capsule));
    rt.flush_pending_config();
    let saved: cbx_domain::WindowGeometryState =
        cbx_config::ConfigStore::new(dir.path.join("config.toml"))
            .load_or_default()?
            .window;
    assert_eq!(saved.capsule_anchor, Some(capsule.anchor));
    assert_eq!(saved.remembered_capsule_origin, Some(capsule.origin));
    assert_eq!(saved.capsule_work_area, Some(capsule.work));
    rt.persist_window_placement((140, 260), None);
    assert_eq!(rt.snapshot_config().window.capsule_anchor, None);
    assert_eq!(
        rt.snapshot_config().window.remembered_window_origin,
        Some((140, 260))
    );

    // Compact mode persists only when remember_compact_mode is enabled.
    rt.set_compact_mode(true);
    assert!(rt.snapshot_config().window.is_compact_mode);
    rt.flush_pending_config();
    let win_state = std::fs::read_to_string(dir.path.join("window-state.toml"))?;
    assert!(
        win_state.contains("remembered_window_origin") || win_state.contains("140"),
        "window state persisted: {win_state}"
    );
    // config.toml is never rewritten by window-state-only mutations.
    assert_eq!(
        read_config_toml(&dir)?,
        config_before,
        "window state must not touch config.toml"
    );
    Ok(())
}

#[test]
fn characterization_update_hotkey_rejects_invalid_and_reserved_specs_without_side_effects()
-> TestResult {
    let _serial = acquire_headless_ui_test_lock();
    let dir = TempDirGuard::new("hotkey_invalid");
    let rt = build_runtime(&dir)?;
    let before = rt.snapshot_config().portable.toggle_hotkey.clone();
    let _ = rt.drain_ui_events();

    // Unparseable spec.
    let res = rt.update_hotkey(HotkeySlot::Toggle, "definitely-not-a-hotkey".to_string());
    assert!(res.is_err());
    // Reserved system security shortcuts are rejected on every slot.
    for spec in ["Ctrl+Alt+Delete", "Meta+L"] {
        let res = rt.update_hotkey(HotkeySlot::Pause, spec.to_string());
        assert!(res.is_err(), "{spec} must be reserved");
    }
    assert_eq!(rt.snapshot_config().portable.toggle_hotkey, before);
    assert_eq!(
        rt.snapshot_config().portable.pause_hotkey,
        AppConfig::default_for_capabilities(&rt.capabilities())
            .portable
            .pause_hotkey
    );
    assert!(!rt.drain_ui_events().contains(&UiEvent::ConfigUpdated));
    Ok(())
}

#[test]
fn characterization_hotkey_trigger_state_machine_and_visibility_sync() {
    use cbx_platform::{HotkeyTriggerStateMachine, TriggerOutcome};
    use std::time::Instant;

    let t0 = Instant::now();
    let mut sm = HotkeyTriggerStateMachine::new();
    // Toggle mode alternates show/hide.
    assert_eq!(
        sm.on_hotkey_pressed(HotkeyTriggerMode::Toggle, t0),
        TriggerOutcome::Show
    );
    assert!(sm.is_visible());
    assert_eq!(
        sm.on_hotkey_pressed(HotkeyTriggerMode::Toggle, t0),
        TriggerOutcome::Hide
    );
    assert!(!sm.is_visible());
    // HoldToPeek shows on press and hides on release tick.
    let mut peek = HotkeyTriggerStateMachine::new();
    assert_eq!(
        peek.on_hotkey_pressed(HotkeyTriggerMode::HoldToPeek, t0),
        TriggerOutcome::Show
    );
    assert!(peek.is_visible());
    assert_eq!(
        peek.on_modifier_tick(HotkeyTriggerMode::HoldToPeek, false, 500, t0),
        TriggerOutcome::Hide
    );
    // Visibility reconciliation forces state machine in sync with real window visibility.
    crate::runtime::sync_trigger_visibility(&mut peek, true);
    assert!(peek.is_visible());
    crate::runtime::sync_trigger_visibility(&mut peek, false);
    assert!(!peek.is_visible());
}
