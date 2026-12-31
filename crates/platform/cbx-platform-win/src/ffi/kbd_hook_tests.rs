//! Deterministic Win32 hook-stream classification, SendInput batch, and watchdog regressions.

#[test]
fn counterexample_partial_send_input_recovers_modifiers_the_truncated_prefix_changed() {
    use cbx_platform_shared::HeldModifierKeys;

    let inputs = build_paste_inputs_for_state(
        PasteShortcut::CtrlShiftV,
        HeldModifierKeys {
            left_ctrl: true,
            ..HeldModifierKeys::default()
        },
    )
    .expect("compatible held Ctrl");
    let vk_of = |input: &INPUT| {
        // SAFETY: Every built input is `INPUT_KEYBOARD`.
        unsafe {
            (
                input.Anonymous.ki.wVk,
                (input.Anonymous.ki.dwFlags & KEYEVENTF_KEYUP).0 != 0,
            )
        }
    };

    // Complete batch: nothing to recover.
    assert!(recovery_inputs_after_partial_send(&inputs, inputs.len()).is_empty());
    assert!(recovery_inputs_after_partial_send(&inputs, inputs.len() + 3).is_empty());

    for (sent, expected) in [
        (1, vec![(VK_LSHIFT, true)]),
        (2, vec![(VK_V, true), (VK_LSHIFT, true)]),
        (3, vec![(VK_LSHIFT, true)]),
    ] {
        let recovery = recovery_inputs_after_partial_send(&inputs, sent);
        let mut released: Vec<_> = recovery.iter().map(vk_of).collect();
        released.sort_by_key(|(vk, _)| vk.0);
        assert_eq!(released, expected);
    }

    // Key tap [Tab down, Tab up] stopped halfway must release Tab.
    let tap = build_key_tap_inputs(SimulatedKey::Tab);
    let after_tap_down = recovery_inputs_after_partial_send(&tap, 1);
    assert_eq!(
        after_tap_down.iter().map(vk_of).collect::<Vec<_>>(),
        vec![(VK_TAB, true)]
    );
    assert!(recovery_inputs_after_partial_send(&tap, 0).is_empty());
}

use super::*;
use cbx_domain::SimulatedKey;
use cbx_platform_shared::{HeldModifierKeys, PasteShortcut};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_LCONTROL, VK_LSHIFT, VK_RETURN,
    VK_TAB, VK_V,
};

#[test]
fn classify_hook_injection_separates_hardware_external_remapper_and_self_tags() {
    assert_eq!(classify_hook_injection(0, 0), KeyInjectionKind::Hardware);
    assert_eq!(
        classify_hook_injection(LLKHF_INJECTED.0, 0),
        KeyInjectionKind::ExternalInjected
    );
    assert_eq!(
        classify_hook_injection(LLKHF_INJECTED.0, CLIPBOARDX_MASK_EXTRA_INFO),
        KeyInjectionKind::SelfSynthesized
    );
    assert!(!should_refresh_hook_order(2_000, 500));
    assert!(should_refresh_hook_order(3_100, 500));
}

#[test]
fn text_candidate_keys_cover_layout_text_keys_but_not_controls() {
    for vk in [
        0x20, 0x30, 0x39, 0x41, 0x5A, 0x60, 0x6F, 0xBA, 0xC0, 0xDB, 0xDF, 0xE2,
    ] {
        assert!(is_text_candidate_vk(vk), "vk 0x{vk:02X}");
    }
    for vk in [
        0x08, 0x09, 0x0D, 0x1B, 0x25, 0x28, 0x2E, 0x70, 0x7B, 0xA0, 0xE8,
    ] {
        assert!(!is_text_candidate_vk(vk), "vk 0x{vk:02X}");
    }
    assert_eq!(
        classify_hook_injection(LLKHF_INJECTED.0, handoff::replay_tag(42)),
        KeyInjectionKind::SelfSynthesized
    );
    assert_eq!(
        classify_hook_injection(0, handoff::replay_tag(42)),
        KeyInjectionKind::Hardware
    );
    assert!(!handoff::is_replay_tag(CLIPBOARDX_MASK_EXTRA_INFO));
}

#[test]
fn native_ctrl_v_input_batch_is_atomic_and_uses_vk_codes() {
    let inputs = build_paste_inputs_for_state(PasteShortcut::PrimaryV, HeldModifierKeys::default())
        .expect("idle chord");
    assert_eq!(inputs.len(), 4);
    // SAFETY: `build_paste_inputs_for_state` initializes all entries as `INPUT_KEYBOARD` (`ki`).
    unsafe {
        for input in &inputs {
            assert_eq!(input.Anonymous.ki.dwExtraInfo, CLIPBOARDX_MASK_EXTRA_INFO);
        }
        assert_eq!(inputs[0].Anonymous.ki.wVk, VK_LCONTROL);
        assert_eq!(inputs[0].Anonymous.ki.dwFlags, KEYBD_EVENT_FLAGS(0));
        assert_eq!(inputs[1].Anonymous.ki.wVk, VK_V);
        assert_eq!(inputs[1].Anonymous.ki.dwFlags, KEYBD_EVENT_FLAGS(0));
        assert_eq!(inputs[2].Anonymous.ki.wVk, VK_V);
        assert_eq!(inputs[2].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
        assert_eq!(inputs[3].Anonymous.ki.wVk, VK_LCONTROL);
        assert_eq!(inputs[3].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
    }
}

#[test]
fn native_ctrl_shift_v_input_batch_releases_modifiers_in_reverse_order() {
    let inputs =
        build_paste_inputs_for_state(PasteShortcut::CtrlShiftV, HeldModifierKeys::default())
            .expect("idle chord");
    assert_eq!(inputs.len(), 6);
    // SAFETY: `build_paste_inputs_for_state` initializes all entries as `INPUT_KEYBOARD` (`ki`).
    unsafe {
        assert_eq!(inputs[0].Anonymous.ki.wVk, VK_LCONTROL);
        assert_eq!(inputs[1].Anonymous.ki.wVk, VK_LSHIFT);
        assert_eq!(inputs[2].Anonymous.ki.wVk, VK_V);
        assert_eq!(inputs[3].Anonymous.ki.wVk, VK_V);
        assert_eq!(inputs[3].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
        assert_eq!(inputs[4].Anonymous.ki.wVk, VK_LSHIFT);
        assert_eq!(inputs[4].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
        assert_eq!(inputs[5].Anonymous.ki.wVk, VK_LCONTROL);
        assert_eq!(inputs[5].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
    }
}

#[test]
fn native_key_tap_and_win_menu_mask_batches_carry_self_extra_info_tag() {
    for (key, expected_vk) in [
        (SimulatedKey::Tab, VK_TAB),
        (SimulatedKey::Enter, VK_RETURN),
    ] {
        let inputs = build_key_tap_inputs(key);
        // SAFETY: `build_key_tap_inputs` initializes both entries as `INPUT_KEYBOARD`.
        unsafe {
            assert_eq!(inputs[0].Anonymous.ki.wVk, expected_vk);
            assert_eq!(
                inputs[0].Anonymous.ki.dwExtraInfo,
                CLIPBOARDX_MASK_EXTRA_INFO
            );
            assert_eq!(inputs[1].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
        }
    }
    let mask = build_win_menu_mask_inputs();
    // SAFETY: `build_win_menu_mask_inputs` initializes both entries as `INPUT_KEYBOARD`.
    unsafe {
        assert_eq!(mask[0].Anonymous.ki.wVk, VIRTUAL_KEY(VK_WIN_MASK));
        assert_eq!(mask[0].Anonymous.ki.dwExtraInfo, CLIPBOARDX_MASK_EXTRA_INFO);
        assert_eq!(mask[1].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
    }
}

#[test]
fn property_lock_free_passive_key_ring_roundtrips_fifo_and_handles_mpmc_concurrency() {
    let ring = Arc::new(LockFreePassiveKeyRing::new());
    assert_eq!(ring.pop(), None);

    let sample = [
        PassivePanelKeyEvent::Action(cbx_domain::ShortcutAction::SelectNext),
        PassivePanelKeyEvent::Action(cbx_domain::ShortcutAction::QuickPasteIndex(3)),
        PassivePanelKeyEvent::TypeToSearch('a'),
        PassivePanelKeyEvent::TypeToSearch('中'),
    ];
    for ev in sample {
        ring.push(ev);
    }
    for expected in sample {
        assert_eq!(ring.pop(), Some(expected));
    }
    assert_eq!(ring.pop(), None);

    let done = Arc::new(AtomicBool::new(false));
    let mut producers = Vec::new();
    for tid in 0..4u32 {
        let r = Arc::clone(&ring);
        producers.push(thread::spawn(move || {
            for step in 0..300u32 {
                let ch = char::from_u32(('a' as u32) + ((tid + step) % 26)).unwrap_or('a');
                r.push(PassivePanelKeyEvent::TypeToSearch(ch));
            }
        }));
    }
    let r_clear = Arc::clone(&ring);
    let d_clear = Arc::clone(&done);
    let clearer = thread::spawn(move || {
        while !d_clear.load(Ordering::Acquire) {
            r_clear.clear();
            thread::yield_now();
        }
    });
    for handle in producers {
        assert!(handle.join().is_ok());
    }
    done.store(true, Ordering::Release);
    assert!(clearer.join().is_ok());
    ring.clear();
    assert_eq!(ring.pop(), None);
}

#[test]
fn counterexample_silent_unhook_watchdog_requires_missed_physical_key_and_cooldown() {
    // No physical keyboard evidence at all (e.g. only mouse activity) -> never reinstall.
    assert!(!should_reinstall_silently_unhooked(0, 50_000, 1_000, 0));
    // Raw keyboard event arrived while the hook was still serving keys -> hook is alive.
    assert!(!should_reinstall_silently_unhooked(
        49_000, 50_000, 48_900, 0
    ));
    // Raw key within the race tolerance of the hook callback -> still alive (delivery order).
    assert!(!should_reinstall_silently_unhooked(
        49_000, 50_000, 48_900, 0
    ));
    assert!(!should_reinstall_silently_unhooked(
        49_000, 50_000, 48_800, 0
    ));
    // Cooldown not yet elapsed -> defer.
    assert!(!should_reinstall_silently_unhooked(
        49_000, 50_000, 47_000, 45_000
    ));
    // Physical key arrived clearly after the last hook callback and cooldown elapsed -> repair.
    assert!(should_reinstall_silently_unhooked(
        49_000, 50_000, 47_000, 30_000
    ));
}

#[test]
fn counterexample_raw_input_filter_ignores_mouse_injected_and_overrun_packets() {
    // Physical keyboard make/break with a real device handle counts as evidence.
    assert!(is_physical_keyboard_raw_input(
        RIM_TYPEKEYBOARD.0,
        false,
        0x1E,
        0x41
    ));
    // Mouse packets (dwType == 0) never count as keyboard activity.
    assert!(!is_physical_keyboard_raw_input(0, false, 0, 0));
    // Synthesized `SendInput` packets arrive with `hDevice == NULL` and must be ignored.
    assert!(!is_physical_keyboard_raw_input(
        RIM_TYPEKEYBOARD.0,
        true,
        0x2F,
        0x56
    ));
    // Overrun sentinel make code (0xFF) and empty vkey are ignored.
    assert!(!is_physical_keyboard_raw_input(
        RIM_TYPEKEYBOARD.0,
        false,
        0xFF,
        0x41
    ));
    assert!(!is_physical_keyboard_raw_input(
        RIM_TYPEKEYBOARD.0,
        false,
        0x1E,
        0
    ));
}

#[test]
fn conflicting_shift_is_never_released_to_force_a_primary_paste() {
    let held = HeldModifierKeys {
        left_ctrl: true,
        left_shift: true,
        ..HeldModifierKeys::default()
    };
    assert!(matches!(
        build_paste_inputs_for_state(PasteShortcut::PrimaryV, held),
        Err(cbx_domain::PlatformError::ModifiersHeld)
    ));
    let inputs =
        build_paste_inputs_for_state(PasteShortcut::CtrlShiftV, held).expect("compatible chord");
    assert_eq!(inputs.len(), 2);
    for (index, input) in inputs.iter().enumerate() {
        // SAFETY: The batch builder only emits keyboard inputs.
        let key = unsafe { input.Anonymous.ki };
        assert_eq!(key.wVk, VK_V);
        assert_eq!(key.dwFlags.contains(KEYEVENTF_KEYUP), index == 1);
    }
}
