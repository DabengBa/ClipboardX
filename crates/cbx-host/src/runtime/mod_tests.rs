use super::*;
use cbx_domain::HotkeyTriggerMode;

#[test]
fn hotkey_trigger_syncs_after_external_focus_blur_hide() {
    let mut sm = HotkeyTriggerStateMachine::new();
    let t0 = Instant::now();
    assert_eq!(
        sm.on_hotkey_pressed(HotkeyTriggerMode::Toggle, t0),
        TriggerOutcome::Show
    );
    assert!(sm.is_visible());
    sync_trigger_visibility(&mut sm, false);
    assert!(!sm.is_visible());
    assert_eq!(
        sm.on_hotkey_pressed(HotkeyTriggerMode::Toggle, t0),
        TriggerOutcome::Show
    );
}

#[test]
fn paste_plain_mode_resolves_default_toggle_xor_shift_override() {
    assert!(!AppRuntime::resolve_paste_plain_mode(false, false));
    assert!(AppRuntime::resolve_paste_plain_mode(false, true));
    assert!(AppRuntime::resolve_paste_plain_mode(true, false));
    assert!(!AppRuntime::resolve_paste_plain_mode(true, true));
}

#[test]
fn modal_dialog_guard_tracks_nested_native_pickers_with_raii_cleanup() {
    let depth = Arc::new(AtomicUsize::new(0));
    assert_eq!(depth.load(Ordering::Acquire), 0);
    {
        let _g1 = ModalDialogGuard::acquire(Arc::clone(&depth));
        assert_eq!(depth.load(Ordering::Acquire), 1);
        {
            let _g2 = ModalDialogGuard::acquire(Arc::clone(&depth));
            assert_eq!(depth.load(Ordering::Acquire), 2);
        }
        assert_eq!(depth.load(Ordering::Acquire), 1);
    }
    assert_eq!(depth.load(Ordering::Acquire), 0);
}

#[test]
fn isolated_headless_runtime_bootstraps_and_publishes_empty_snapshot() {
    let dir = std::env::temp_dir().join(format!(
        "cbx_app_runtime_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let rt = AppRuntime::new_for_headless_ui_test(dir.clone());
    assert!(rt.is_ok());
    if let Ok(rt) = rt {
        let snap = rt.render_snapshot();
        assert_eq!(snap.total_clip_count, 0);
        assert!(snap.clips.is_empty());
        assert!(snap.vault_rows.is_empty());
        rt.engine.shutdown();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn counterexample_and_property_foreground_metadata_refresh_invariants() {
    let browser = Some(ForegroundWindowToken(101));
    let editor = Some(ForegroundWindowToken(202));
    assert!(should_refresh_foreground_app_metadata(None, browser, false));
    assert!(!should_refresh_foreground_app_metadata(
        browser, browser, true
    ));
    assert!(should_refresh_foreground_app_metadata(
        browser, editor, true
    ));

    let tokens = [
        None,
        Some(ForegroundWindowToken(1)),
        Some(ForegroundWindowToken(2)),
        Some(ForegroundWindowToken(isize::MAX)),
    ];
    for prev in tokens {
        for next in tokens {
            for has_cached_app in [false, true] {
                let expected = match next {
                    Some(n) => prev != Some(n) || !has_cached_app,
                    None => !has_cached_app,
                };
                assert_eq!(
                    should_refresh_foreground_app_metadata(prev, next, has_cached_app),
                    expected
                );
            }
        }
    }
}

#[test]
fn queued_hotkeys_use_observed_duration_even_when_polled_together()
-> Result<(), Box<dyn std::error::Error>> {
    use cbx_platform_shared::input::TimedHotkey;
    use std::time::Duration;
    struct Queued(std::cell::RefCell<std::collections::VecDeque<TimedHotkey>>);
    impl cbx_platform::HotkeySubscription for Queued {
        fn poll_event(&self) -> Option<TimedHotkey> {
            self.0.borrow_mut().pop_front()
        }
    }
    let dir = std::env::temp_dir().join(format!("cbx_hotkey_duration_{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let rt = AppRuntime::new_for_headless_ui_test(dir.clone())?;
    let press = Instant::now() - Duration::from_secs(3);
    let events = [
        (HotkeyEventKind::TogglePanelPressed, 0),
        (HotkeyEventKind::TogglePanelReleased, 650),
        (HotkeyEventKind::TogglePanelPressed, 1000),
        (HotkeyEventKind::TogglePanelReleased, 990),
        (HotkeyEventKind::TogglePanelReleased, 1020),
    ]
    .map(|(kind, ms)| TimedHotkey {
        kind,
        occurred_at: press + Duration::from_millis(ms),
    });
    rt.test_install_hotkey_subscription(Box::new(Queued(std::cell::RefCell::new(events.into()))));
    let actual = [false, true, false, true, true].map(|visible| rt.handle_hotkey_tick(visible).1);
    rt.engine.shutdown();
    drop(rt);
    std::fs::remove_dir_all(dir)?;
    use TriggerOutcome::{Hide, None, Show};
    assert_eq!(actual, [Show, Hide, Show, None, None]);
    Ok(())
}
