//! Property and counterexample regression tests for table-driven global hotkey planning
//! (`QuickPasteSlot(1..=9)`) and single-instance `PasteSlot` wakeup signal persistence.

use std::sync::{Arc, Mutex};

use cbx_domain::{
    AppConfig, HotkeyEventKind, PlatformError, QuickPasteHotkeyPrefix, SingleInstanceWakeup,
};
use cbx_platform_shared::{
    FileWakeupInbox, GlobalHotkeySlots, HotkeyRegistrationIssue, HotkeyRegistrationIssueCallback,
    plan_and_register_global_hotkeys, resolve_hotkey_event, send_single_instance_wakeup,
    validate_global_hotkey_slots,
};

fn noop_issue_cb() -> HotkeyRegistrationIssueCallback {
    Arc::new(|_| {})
}

fn recording_issue_cb() -> (
    Arc<Mutex<Vec<HotkeyRegistrationIssue>>>,
    HotkeyRegistrationIssueCallback,
) {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let cloned = Arc::clone(&sink);
    let cb: HotkeyRegistrationIssueCallback = Arc::new(move |issue| {
        if let Ok(mut guard) = cloned.lock() {
            guard.push(issue);
        }
    });
    (sink, cb)
}

#[test]
fn property_global_hotkey_table_expands_and_resolves_every_prefix_bijectively()
-> Result<(), PlatformError> {
    for &prefix in QuickPasteHotkeyPrefix::ALL {
        let mut cfg = AppConfig::default();
        cfg.portable.quick_paste_hotkey_prefix = prefix;
        let slots = GlobalHotkeySlots::from_config(&cfg);
        validate_global_hotkey_slots(&slots)?;

        let expected_count = if prefix.is_enabled() { 4 + 9 } else { 4 };
        assert_eq!(slots.core_entries().len(), 4);
        assert_eq!(slots.configured_entries().len(), expected_count);

        let plan = plan_and_register_global_hotkeys(
            &slots,
            Some(HotkeyEventKind::TogglePanelPressed),
            false,
            &noop_issue_cb(),
            |_| Ok(()),
            |_| {},
        )?;
        assert_eq!(plan.registered.len(), expected_count);
        assert_eq!(plan.bindings.len(), expected_count);

        for &(id, event) in &plan.bindings {
            assert_eq!(resolve_hotkey_event(&plan.bindings, id), Some(event));
        }
        assert_eq!(resolve_hotkey_event(&plan.bindings, u32::MAX), None);

        if prefix.is_enabled() {
            for slot in 1u8..=9 {
                let target = HotkeyEventKind::QuickPasteSlot(slot);
                assert!(plan.bindings.iter().any(|&(_, ev)| ev == target));
            }
        } else {
            assert!(
                plan.bindings
                    .iter()
                    .all(|&(_, ev)| !matches!(ev, HotkeyEventKind::QuickPasteSlot(_)))
            );
        }
    }
    Ok(())
}

#[test]
fn counterexample_quick_paste_slot_duplicate_or_os_occupation_never_blocks_primary_hotkeys()
-> Result<(), PlatformError> {
    // 1. A quick-paste slot duplicating a configured primary hotkey (`Ctrl+Alt+1`) reports an
    //    issue and skips slot 1 while keeping the primary slot and slots 2..=9 active.
    let (dup_issues, dup_cb) = recording_issue_cb();
    let slots = GlobalHotkeySlots {
        toggle: "Alt+V".to_owned(),
        compact: Some("Ctrl+\\".to_owned()),
        pause: Some("Ctrl+Alt+1".to_owned()),
        queue_paste: Some("Ctrl+Shift+G".to_owned()),
        quick_paste_prefix: QuickPasteHotkeyPrefix::CtrlAlt,
    };
    let dup_plan = plan_and_register_global_hotkeys(
        &slots,
        Some(HotkeyEventKind::TogglePanelPressed),
        false,
        &dup_cb,
        |_| Ok(()),
        |_| {},
    )?;
    assert_eq!(dup_plan.registered.len(), 4 + 8);
    let slot1_id = cbx_platform_shared::parse_hotkey("Ctrl+Alt+1")?.id();
    assert_eq!(
        resolve_hotkey_event(&dup_plan.bindings, slot1_id),
        Some(HotkeyEventKind::TogglePausePressed)
    );
    let recorded_dup = dup_issues.lock().map(|g| g.clone()).unwrap_or_default();
    assert_eq!(recorded_dup.len(), 1);
    assert_eq!(
        recorded_dup[0].slot,
        Some(HotkeyEventKind::QuickPasteSlot(1))
    );

    // 2. An external app occupying `Ctrl+Alt+5` skips only slot 5 without rolling back others.
    let (occ_issues, occ_cb) = recording_issue_cb();
    let slot5_id = cbx_platform_shared::parse_hotkey("Ctrl+Alt+5")?.id();
    let occ_slots = GlobalHotkeySlots {
        toggle: "Alt+V".to_owned(),
        compact: Some("Ctrl+\\".to_owned()),
        pause: Some("Ctrl+Alt+P".to_owned()),
        queue_paste: Some("Ctrl+Shift+G".to_owned()),
        quick_paste_prefix: QuickPasteHotkeyPrefix::CtrlAlt,
    };
    let occ_plan = plan_and_register_global_hotkeys(
        &occ_slots,
        Some(HotkeyEventKind::TogglePanelPressed),
        false,
        &occ_cb,
        |hk| {
            if hk.id() == slot5_id {
                Err("occupied".to_owned())
            } else {
                Ok(())
            }
        },
        |_| {},
    )?;
    assert_eq!(occ_plan.registered.len(), 4 + 8);
    assert_eq!(resolve_hotkey_event(&occ_plan.bindings, slot5_id), None);
    let recorded_occ = occ_issues.lock().map(|g| g.clone()).unwrap_or_default();
    assert_eq!(recorded_occ.len(), 1);
    assert_eq!(
        recorded_occ[0].slot,
        Some(HotkeyEventKind::QuickPasteSlot(5))
    );
    Ok(())
}

#[test]
fn property_and_counterexample_wakeup_signal_file_roundtrips_paste_slots_and_rejects_invalid()
-> std::io::Result<()> {
    let base = std::env::temp_dir().join(format!(
        "clipboardx-wakeup-slot-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);

    let inbox = FileWakeupInbox::open(&base)?;
    for slot in 1u8..=9 {
        let res = send_single_instance_wakeup(&base, SingleInstanceWakeup::PasteSlot(slot));
        assert!(res.is_ok());
        assert_eq!(inbox.poll(), Some(SingleInstanceWakeup::PasteSlot(slot)));
        assert_eq!(inbox.poll(), None);
    }

    for invalid_slot in [0u8, 10, 255] {
        assert!(
            send_single_instance_wakeup(&base, SingleInstanceWakeup::PasteSlot(invalid_slot))
                .is_err()
        );
    }
    drop(inbox);
    std::fs::remove_dir_all(base)
}
