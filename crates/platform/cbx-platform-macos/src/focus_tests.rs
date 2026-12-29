use super::*;

#[test]
fn caret_bounds_validator_rejects_degenerate_and_oversized_boxes() {
    assert!(is_valid_ax_caret_size(2.0, 18.0));
    assert!(is_valid_ax_caret_size(0.0, 16.0));
    assert!(!is_valid_ax_caret_size(2.0, 0.0));
    assert!(!is_valid_ax_caret_size(-1.0, 18.0));
    assert!(!is_valid_ax_caret_size(250.0, 18.0));
    assert!(!is_valid_ax_caret_size(2.0, 500.0));
    assert!(!is_valid_ax_caret_size(f64::NAN, 18.0));
}

#[test]
fn popup_collection_behavior_and_custom_shadow_outer_frame_remain_consistent() {
    let vis = popup_collection_behavior(true);
    let hid = popup_collection_behavior(false);
    assert_ne!(vis, hid);
    assert_eq!(vis & NS_WINDOW_COLLECTION_BEHAVIOR_MOVE_TO_ACTIVE_SPACE, 0);
    assert_eq!(hid & NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES, 0);
    assert!(!macos_popup_uses_native_window_shadow());
    assert_eq!(
        compute_hover_popup_outer_frame_phys((200, 120, 480, 320), 28),
        (172, 92, 336, 256)
    );
}

#[test]
fn counterexample_nonactivating_panel_holding_key_window_blocks_premature_cmd_v_paste() {
    let self_pid = 9001;
    let editor_pid = 4242;

    // Exact macOS capsule click failure scenario: `NSWorkspace.frontmostApplication` still
    // reports `editor_pid`, while ClipboardX's shrinking `NSPanel` holds `[NSApp keyWindow]`
    // or Accessibility keyboard focus.
    assert!(!is_macos_target_ready_for_paste(
        true,
        Some(editor_pid),
        Some(editor_pid),
        self_pid,
        editor_pid,
    ));
    assert!(!is_macos_target_ready_for_paste(
        false,
        Some(editor_pid),
        Some(self_pid),
        self_pid,
        editor_pid,
    ));

    // Once `relinquish_own_window_focus` resigns keyWindow and Accessibility focus leaves
    // `self_pid`, paste emission proceeds cleanly—including for Electron/Chromium apps whose
    // Accessibility tree is unexposed (`ax_focused_pid == None`) while frontmost matches.
    assert!(is_macos_target_ready_for_paste(
        false,
        Some(editor_pid),
        Some(editor_pid),
        self_pid,
        editor_pid,
    ));
    assert!(is_macos_target_ready_for_paste(
        false,
        Some(editor_pid),
        None,
        self_pid,
        editor_pid,
    ));
    // A third-party non-activating panel holding AX focus while `frontmost_pid` stays on
    // `editor_pid` must still be rejected.
    assert!(!is_macos_target_ready_for_paste(
        false,
        Some(editor_pid),
        Some(7777),
        self_pid,
        editor_pid,
    ));
}

#[test]
fn counterexample_macos_hover_preview_disables_native_shadow_and_expands_frame() {
    // Reproduces the macOS titled-popup 1px black rim border bug: enabling native WindowServer
    // shadows on GPUI's `NSWindowStyleMask::Titled` PopUp produced a visible dark outline.
    assert!(!macos_popup_uses_native_window_shadow());
    let card = (320, 180, 620, 420);
    let (ox, oy, ow, oh) = compute_hover_popup_outer_frame_phys(card, 28);
    assert_eq!((ox, oy, ow, oh), (292, 152, 356, 296));
}

#[test]
fn property_hover_popup_outer_frame_insets_symmetrically_back_to_card_rect() {
    for margin in [0_i32, 14, 21, 28, 42] {
        for (l, t, w, h) in [
            (-1600, 80, 320, 220),
            (0, 0, 240, 160),
            (960, 420, 440, 520),
            (2560, -240, 300, 260),
        ] {
            let card = (l, t, l + w, t + h);
            let (ox, oy, ow, oh) = compute_hover_popup_outer_frame_phys(card, margin);
            let inset = cbx_platform_shared::inset_visual_rect_by_shadow_margin(
                (ox, oy, ox + ow, oy + oh),
                margin,
            );
            assert_eq!(inset, card);
        }
    }
}

#[test]
fn counterexample_macos_restore_fails_fast_and_tray_reset_clears_shadow_margin() {
    assert!(matches!(
        validate_macos_restore_outcome(ForegroundWindowToken(0), true, true),
        Err(PlatformError::Window(_))
    ));
    assert!(matches!(
        validate_macos_restore_outcome(ForegroundWindowToken(-42), true, true),
        Err(PlatformError::Window(_))
    ));
    assert!(matches!(
        validate_macos_restore_outcome(ForegroundWindowToken(1234), false, false),
        Err(PlatformError::Window(_))
    ));
    assert!(matches!(
        validate_macos_restore_outcome(ForegroundWindowToken(1234), true, false),
        Err(PlatformError::Window(_))
    ));
    assert_eq!(
        validate_macos_restore_outcome(ForegroundWindowToken(1234), true, true),
        Ok(())
    );

    let _guard = popup_role_test_guard();
    let backend = MacosWindowFocusBackend::new();
    backend.unbind_popup_window_role(cbx_domain::WindowRole::TrayMenu, None);
    backend.unbind_popup_window_role(cbx_domain::WindowRole::ContextPopup, None);
    backend.unbind_popup_window_role(cbx_domain::WindowRole::ColorLoupe, None);
    if let Some(tray_h) = cbx_platform_shared::NativeWindowHandle::from_appkit_ns_view(0x9001) {
        backend.bind_popup_window_role(cbx_domain::WindowRole::TrayMenu, tray_h);
        cbx_platform_shared::global_window_chrome().set_tray_shadow_margin_phys(28);
        assert_eq!(
            cbx_platform_shared::global_window_chrome().tray_shadow_margin_phys(),
            28
        );
        backend.unbind_popup_window_role(cbx_domain::WindowRole::TrayMenu, Some(tray_h));
        assert_eq!(
            cbx_platform_shared::global_window_chrome().tray_shadow_margin_phys(),
            0
        );
    }
}

#[test]
fn property_macos_restore_outcome_only_succeeds_for_positive_found_and_activated_pid() {
    for raw_pid in [-1_isize, 0, 1, 42, 99_999] {
        for app_found in [false, true] {
            for activated in [false, true] {
                let res = validate_macos_restore_outcome(
                    ForegroundWindowToken(raw_pid),
                    app_found,
                    activated,
                );
                let expected_ok = raw_pid > 0 && app_found && activated;
                assert_eq!(res.is_ok(), expected_ok);
                if !expected_ok {
                    assert!(matches!(res, Err(PlatformError::Window(_))));
                }
            }
        }
    }
}

#[test]
fn counterexample_own_process_is_never_a_paste_target() {
    let self_pid = 1001;
    let editor_pid = 2000;
    assert!(is_own_pid(self_pid, self_pid));
    assert!(!is_own_pid(editor_pid, self_pid));
    assert!(!is_own_pid(0, 0));
    // Never paste into ClipboardX itself or while AX focus stays on it.
    assert!(!is_macos_target_ready_for_paste(
        false,
        Some(self_pid),
        Some(self_pid),
        self_pid,
        self_pid,
    ));
    assert!(!is_macos_target_ready_for_paste(
        false,
        Some(editor_pid),
        Some(self_pid),
        self_pid,
        editor_pid,
    ));
    assert!(is_macos_target_ready_for_paste(
        false,
        Some(editor_pid),
        Some(editor_pid),
        self_pid,
        editor_pid,
    ));
}

fn popup_role_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[test]
fn counterexample_macos_popup_cas_unbind_preserves_superseded_transient_popup() {
    let _guard = popup_role_test_guard();
    let backend = MacosWindowFocusBackend::new();
    backend.unbind_popup_window_role(cbx_domain::WindowRole::TrayMenu, None);
    backend.unbind_popup_window_role(cbx_domain::WindowRole::ContextPopup, None);
    backend.unbind_popup_window_role(cbx_domain::WindowRole::ColorLoupe, None);
    let Some(old_h) = cbx_platform_shared::NativeWindowHandle::from_appkit_ns_view(0x1001) else {
        return;
    };
    let Some(new_h) = cbx_platform_shared::NativeWindowHandle::from_appkit_ns_view(0x2002) else {
        return;
    };
    backend.bind_popup_window_role(cbx_domain::WindowRole::ContextPopup, old_h);
    cbx_platform_shared::global_window_chrome().set_tray_shadow_margin_phys(22);
    backend.bind_popup_window_role(cbx_domain::WindowRole::ColorLoupe, new_h);
    backend.unbind_popup_window_role(cbx_domain::WindowRole::ContextPopup, Some(old_h));
    assert_eq!(
        cbx_platform_shared::global_window_roles().active_transient_popup(),
        0x2002
    );
    assert_eq!(
        cbx_platform_shared::global_window_chrome().tray_shadow_margin_phys(),
        22
    );
    backend.unbind_popup_window_role(cbx_domain::WindowRole::ColorLoupe, Some(new_h));
    assert_eq!(
        cbx_platform_shared::global_window_chrome().tray_shadow_margin_phys(),
        0
    );
    assert!(effective_macos_popup_capture_exclusion(false, true));
    assert!(!effective_macos_popup_capture_exclusion(false, false));
}

#[test]
fn captured_window_is_not_interchangeable_with_its_process_or_sibling() -> Result<(), &'static str>
{
    let mut table = WindowTargets::new();
    let a = table
        .remember(41, Some(530), Some(100))
        .ok_or("expected target token")?;
    let b = table
        .remember(41, Some(531), Some(101))
        .ok_or("expected target token")?;
    assert_ne!(a, b);
    assert!(!table.matches(a, 41, Some(&531), Some(100)));
    assert!(!table.matches(a, 42, Some(&530), Some(100)));
    assert_eq!(table.owner(a), Some(41));
    assert_eq!(table.lookup_owner_and_ax_requirement(a), Some((41, true)));
    assert!(table.matches(a, 41, Some(&530), None));
    // Transient AX unavailability falls back to the captured CGWindowID, still blocking siblings.
    assert!(table.matches(a, 41, None, Some(100)));
    assert!(!table.matches(a, 41, None, Some(101)));
    assert!(!table.matches(a, 41, None, None));
    assert_eq!(table.remember(41, Some(530), Some(100)), Some(a));
    assert_eq!(table.owner(ForegroundWindowToken(41)), None);
    assert!(!is_macos_target_ready_for_paste(
        false,
        Some(41),
        Some(42),
        10,
        41
    ));
    Ok(())
}

#[test]
fn counterexample_electron_without_ax_window_verifies_via_cg_window_and_blocks_siblings()
-> Result<(), &'static str> {
    let mut table = WindowTargets::<u32>::new();
    let codex_win_a = table
        .remember(7001, None, Some(9010))
        .ok_or("expected opaque token for Electron window without AX tree")?;
    let codex_win_b = table
        .remember(7001, None, Some(9011))
        .ok_or("expected distinct opaque token for sibling Electron window")?;
    assert_ne!(codex_win_a, codex_win_b);
    assert!(codex_win_a.0 > i32::MAX as isize);
    assert_eq!(
        table.lookup_owner_and_ax_requirement(codex_win_a),
        Some((7001, false))
    );
    // Same Electron window verifies without AX, while sibling window or switched app fails.
    assert!(table.matches(codex_win_a, 7001, None, Some(9010)));
    assert!(!table.matches(codex_win_a, 7001, None, Some(9011)));
    assert!(!table.matches(codex_win_a, 7001, None, None));
    assert!(!table.matches(codex_win_a, 7002, None, Some(9010)));

    assert_eq!(table.remember(7003, None, None), None);
    assert_eq!(table.remember(7003, None, Some(0)), None);
    assert!(!table.matches(ForegroundWindowToken(7003), 7003, None, None));
    assert!(!table.matches(ForegroundWindowToken(7003), 7003, None, Some(9012)));
    Ok(())
}

#[test]
fn invisible_and_degenerate_windows_cannot_authorize_paste() {
    for alpha in [0.0, -0.1, 1.01, f64::NAN, f64::INFINITY] {
        assert!(!target::eligible_window(alpha, 800.0, 600.0));
    }
    for edge in [0.0, 1.0, f64::NAN, f64::INFINITY] {
        assert!(!target::eligible_window(1.0, edge, 600.0));
        assert!(!target::eligible_window(1.0, 800.0, edge));
    }
    assert!(target::eligible_window(0.9, 800.0, 600.0));
}

#[test]
fn property_macos_paste_readiness_gate_blocks_own_key_switched_frontmost_and_foreign_ax() {
    let self_pid = 1000;
    for own_holds_key in [false, true] {
        for target_pid in [-1, 0, self_pid, 2000] {
            for frontmost_pid in [None, Some(self_pid), Some(2000), Some(3000)] {
                for ax_focused_pid in [None, Some(self_pid), Some(2000), Some(3000)] {
                    let ready = is_macos_target_ready_for_paste(
                        own_holds_key,
                        frontmost_pid,
                        ax_focused_pid,
                        self_pid,
                        target_pid,
                    );
                    let expected = target_pid > 0
                        && target_pid != self_pid
                        && !own_holds_key
                        && frontmost_pid == Some(target_pid)
                        && (ax_focused_pid.is_none() || ax_focused_pid == Some(target_pid));
                    assert_eq!(
                        ready, expected,
                        "own_holds_key={own_holds_key} target={target_pid} frontmost={frontmost_pid:?} ax={ax_focused_pid:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn evicted_windows_and_exhausted_ids_cannot_alias_new_targets() -> Result<(), &'static str> {
    let mut table = WindowTargets::new();
    let a = table
        .remember(41, Some(530), Some(100))
        .ok_or("expected target token")?;
    for i in 1..=8 {
        assert!(table.remember(41, Some(i), Some(i as u32)).is_some());
    }
    assert_eq!(table.entries.len(), 8);
    assert_eq!(table.owner(a), None);
    assert_ne!(table.remember(41, Some(530), Some(100)), Some(a));
    assert!(!table.matches(a, 41, Some(&530), Some(100)));
    table.next = isize::MAX;
    assert_eq!(table.remember(41, Some(999), Some(999)), None);
    Ok(())
}

#[test]
fn passive_app_hints_never_authorize_paste_or_replace_an_exact_window() -> Result<(), &'static str>
{
    let mut windows = WindowTargets::new();
    let exact = windows
        .remember(41, Some(530), Some(100))
        .ok_or("missing AX identity")?;
    let hint = ForegroundWindowToken(41);
    let matches = |token, front, focused| {
        panel_anchor_matches(
            token,
            10,
            || front,
            || windows.matches(token, 41, Some(&focused), Some(100)),
        )
    };
    assert!(matches(hint, Some(41), 530));
    assert!(!matches(hint, Some(42), 530));
    assert!(!matches(hint, None, 530));
    assert!(!matches(ForegroundWindowToken(10), Some(10), 530));
    assert!(!matches(ForegroundWindowToken(0), Some(0), 530));
    assert!(!matches(ForegroundWindowToken(-1), Some(-1), 530));
    assert_eq!(windows.owner(hint), None);
    assert!(!windows.matches(hint, 41, Some(&530), Some(100)));
    assert!(matches(exact, Some(41), 530));
    assert!(!matches(exact, Some(41), 531));
    Ok(())
}
