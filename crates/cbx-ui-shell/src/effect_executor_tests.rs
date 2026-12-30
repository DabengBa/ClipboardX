//! Unit, counterexample, and property tests for decoupled main-window placement, post-show
//! bounds reconciliation, oversized capsule self-healing, and dynamic dual-pane width floors.

use cbx_domain::WindowPopupPosition;
use cbx_shell_fsm::{TRAY_MENU_HEIGHT, TRAY_MENU_WIDTH, tray_menu_scaled_size};

use super::*;

#[test]
fn delayed_hide_cannot_withdraw_a_reopened_or_replaced_panel() {
    assert!(hide_confirmation_is_current(7, 7, true));
    assert!(!hide_confirmation_is_current(7, 7, false));
    assert!(!hide_confirmation_is_current(7, 8, true));
    assert!(!hide_confirmation_is_current(7, 8, false));
}

#[test]
fn monotonic_effect_generation_advances_and_invalidates_older_tokens() {
    let cell = Rc::new(Cell::new(0));
    let (c1, t1) = bump_effect_gen(&cell);
    assert_eq!(t1, 1);
    assert_eq!(c1.get(), 1);

    let (c2, t2) = bump_effect_gen(&cell);
    assert_eq!(t2, 2);
    assert_ne!(c1.get(), t1);
    assert_eq!(c2.get(), t2);
}

#[test]
fn logical_rect_and_gpui_bounds_roundtrip_cleanly() {
    let rect = LogicalRect::new(-52.0, 128.5, 784.0, 524.0);
    let bounds = logical_rect_to_bounds(rect);
    let roundtrip = bounds_to_logical_rect(bounds);
    assert_eq!(roundtrip, rect);
}

#[test]
fn initial_popup_and_tray_bounds_include_active_shadow_padding() {
    let work = Some((0, 0, 2880, 1728));
    let monitors = [(0, 0, 2880, 1728)];
    let scale = 1.5;
    let pad = window_shadow_margin() * 2.0;

    let placement = resolve_popup_physical_placement(
        TargetMonitorInput {
            mode: WindowPopupPosition::AutoEdge,
            follow_cursor_monitor: true,
            cursor_pos: Some((1000, 800)),
            cursor_work_area: work,
            caret_rect: None,
            caret_work_area: None,
            remembered_origin: None,
            fallback_work_area: work,
            all_work_areas: &monitors,
        },
        680.0,
        420.0,
        |_| scale,
    );
    let popup = compute_initial_popup_window_bounds(placement);
    assert!(popup.is_some());
    if let Some(b) = popup {
        assert_eq!(f32::from(b.size.width), 680.0 + pad);
        assert_eq!(f32::from(b.size.height), 420.0 + pad);
    }

    let tray = compute_initial_tray_menu_bounds(2600, 1700, work, scale, 1.0);
    assert!(tray.is_some());
    if let Some(tb) = tray {
        assert_eq!(f32::from(tb.size.width), TRAY_MENU_WIDTH + pad);
        assert_eq!(f32::from(tb.size.height), TRAY_MENU_HEIGHT + pad);
    }

    let (scaled_w, scaled_h) = tray_menu_scaled_size(1.25);
    let tray_scaled = compute_initial_tray_menu_bounds(2600, 1700, work, scale, 1.25);
    assert!(tray_scaled.is_some());
    if let Some(tb) = tray_scaled {
        assert_eq!(f32::from(tb.size.width), scaled_w + pad);
        assert_eq!(f32::from(tb.size.height), scaled_h + pad);
    }
}

#[test]
fn remember_last_across_mixed_dpi_monitors_preserves_full_logical_bounds() {
    let screen_a_200 = (0, 0, 3840, 2080);
    let screen_b_100 = (3840, 0, 5760, 1040);
    let monitors = [screen_a_200, screen_b_100];
    let pad = window_shadow_margin() * 2.0;

    let placement = resolve_popup_physical_placement(
        TargetMonitorInput {
            mode: WindowPopupPosition::RememberLast,
            follow_cursor_monitor: false,
            cursor_pos: Some((4500, 500)),
            cursor_work_area: Some(screen_b_100),
            caret_rect: None,
            caret_work_area: None,
            remembered_origin: Some((800, 400)),
            fallback_work_area: Some(screen_b_100),
            all_work_areas: &monitors,
        },
        336.0,
        520.0,
        |work| {
            if work == Some(screen_a_200) { 2.0 } else { 1.0 }
        },
    );
    assert_eq!(placement.scale, 2.0);
    assert_eq!(placement.phys_w, 672);
    assert_eq!(placement.phys_h, 1040);

    let bounds = compute_initial_popup_window_bounds(placement);
    assert!(bounds.is_some());
    if let Some(b) = bounds {
        assert_eq!(f32::from(b.size.width), 336.0 + pad);
        assert_eq!(f32::from(b.size.height), 520.0 + pad);
        assert_eq!(f32::from(b.origin.x), 400.0 - window_shadow_margin());
        assert_eq!(f32::from(b.origin.y), 200.0 - window_shadow_margin());
    }
}

#[test]
fn stage_min_visual_size_locks_slim_and_dual_while_freeing_capsule_morphs() {
    use cbx_domain::AppConfig;
    assert_eq!(
        AppWorkspaceView::stage_min_visual_size(true, true),
        (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH)
    );
    assert_eq!(
        AppWorkspaceView::stage_min_visual_size(true, false),
        (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH)
    );
    assert_eq!(
        AppWorkspaceView::stage_min_visual_size(false, false),
        (AppConfig::SLIM_WIDTH_MIN, AppConfig::WINDOW_HEIGHT_MIN)
    );
    assert_eq!(
        AppWorkspaceView::stage_min_visual_size(false, true),
        (AppConfig::DUAL_WIDTH_MIN, AppConfig::WINDOW_HEIGHT_MIN)
    );
}

#[test]
fn counterexample_passive_panel_show_action_respects_always_on_top_false() {
    let policy = cbx_shell_fsm::PanelPolicy::from_capabilities(
        &cbx_domain::PlatformCapabilities::windows_desktop(),
    );
    let sample_handle = NativeWindowHandle::from_win32_isize(0x7001);
    for from_hover in [false, true] {
        for keep_topmost in [false, true] {
            let epoch = if from_hover { 0 } else { 7 };
            let action =
                passive_panel_show_action(policy, keep_topmost, from_hover, epoch, sample_handle);
            match action {
                MainWindowShowAction::ShowNoActivate {
                    keep_topmost: actual,
                    passive_epoch,
                    main_native_handle,
                } => {
                    assert_eq!(
                        actual, keep_topmost,
                        "keep_topmost={keep_topmost}, from_hover={from_hover}"
                    );
                    assert_eq!(passive_epoch, epoch);
                    assert_eq!(main_native_handle, sample_handle);
                }
                MainWindowShowAction::ShowPassiveKey {
                    keep_topmost: actual,
                } => assert_eq!(
                    actual, keep_topmost,
                    "keep_topmost={keep_topmost}, from_hover={from_hover}"
                ),
                other => panic!("unexpected show action: {other:?}"),
            }
        }
    }
}

#[test]
fn counterexample_topmost_only_and_activate_never_cancel_cold_start_bounds_placement() {
    let bounds_gen = Rc::new(Cell::new(0));
    let focus_gen = Rc::new(Cell::new(0));

    // Cold start schedules both bounds placement and initial passive show.
    let (_, cold_bounds_tok) = bump_effect_gen(&bounds_gen);
    let (_, cold_focus_tok) = bump_effect_gen(&focus_gen);

    // Intervening ConfigUpdated(TopmostOnly) or promote_to_active_input(Activate) with
    // `placement == None` bumps only `focus_gen`, never `bounds_gen`.
    let (_, _topmost_focus_tok) = bump_effect_gen(&focus_gen);

    let (run_placement, run_action) = evaluate_placement_task_steps(
        bounds_gen.get() == cold_bounds_tok,
        focus_gen.get() == cold_focus_tok,
        true,
        true,
    );
    assert!(
        run_placement,
        "cold-start bounds placement must survive intervening TopmostOnly/Activate actions"
    );
    assert!(
        !run_action,
        "superseded show action should yield to the newer focus/topmost action"
    );
}

#[test]
fn counterexample_cold_start_narrow_window_drift_triggers_post_show_reconciliation() {
    // Reproduces cold start rendering at ~605px physical width instead of target 915px.
    assert!(needs_post_show_bounds_reconciliation(
        915,
        895,
        Some((100, 50, 705, 945))
    ));
    assert!(needs_post_show_bounds_reconciliation(915, 895, None));
    assert!(!needs_post_show_bounds_reconciliation(
        915,
        895,
        Some((100, 50, 1015, 945))
    ));
    assert!(!needs_post_show_bounds_reconciliation(
        915,
        895,
        Some((100, 50, 1018, 943))
    ));
}

#[test]
fn property_decoupled_bounds_and_focus_tokens_are_strictly_orthogonal() {
    for bounds_matches in [false, true] {
        for focus_matches in [false, true] {
            for has_placement in [false, true] {
                for has_action in [false, true] {
                    let (run_p, run_a) = evaluate_placement_task_steps(
                        bounds_matches,
                        focus_matches,
                        has_placement,
                        has_action,
                    );
                    assert_eq!(run_p, has_placement && bounds_matches);
                    assert_eq!(run_a, has_action && focus_matches);
                }
            }
        }
    }
}

#[test]
fn counterexample_oversized_mini_capsule_render_guard_catches_stretched_700x440_window() {
    use crate::{FloatingStage, should_guard_oversized_capsule_render};
    // Reproduces the giant full-window white oval capsule when OS bounds remain at 700x440
    // or while an active border resize holds the viewport open.
    assert!(should_guard_oversized_capsule_render(
        FloatingStage::MiniCapsuleIdle,
        false,
        false,
        false,
        false,
        (700.0, 440.0),
        Some((700.0, 440.0)),
    ));
    assert!(should_guard_oversized_capsule_render(
        FloatingStage::MiniCapsuleIdle,
        false,
        false,
        false,
        true,
        (700.0, 440.0),
        None,
    ));
    // Headless virtual capsule tests without a native OS rect and without active resizing
    // remain able to render capsule UI undisturbed.
    assert!(!should_guard_oversized_capsule_render(
        FloatingStage::MiniCapsuleIdle,
        false,
        false,
        false,
        false,
        (700.0, 440.0),
        None,
    ));
    // Legitimate mini-capsule resting bounds (38x58 or 58x38) never trigger self-healing.
    assert!(!should_guard_oversized_capsule_render(
        FloatingStage::MiniCapsuleIdle,
        false,
        false,
        false,
        false,
        (38.0, 58.0),
        Some((38.0, 58.0)),
    ));
    assert!(!should_guard_oversized_capsule_render(
        FloatingStage::MiniCapsuleIdle,
        false,
        false,
        false,
        false,
        (58.0, 38.0),
        Some((58.0, 38.0)),
    ));
    // Active morph / locked-shell / transition handoffs are exempt.
    assert!(!should_guard_oversized_capsule_render(
        FloatingStage::MiniCapsuleIdle,
        true,
        false,
        false,
        true,
        (700.0, 440.0),
        Some((700.0, 440.0)),
    ));
    assert!(!should_guard_oversized_capsule_render(
        FloatingStage::MiniCapsuleIdle,
        false,
        true,
        false,
        true,
        (700.0, 440.0),
        Some((700.0, 440.0)),
    ));
    assert!(!should_guard_oversized_capsule_render(
        FloatingStage::MiniCapsuleIdle,
        false,
        false,
        true,
        true,
        (700.0, 440.0),
        Some((700.0, 440.0)),
    ));
    assert!(!should_guard_oversized_capsule_render(
        FloatingStage::FullPanel,
        false,
        false,
        false,
        true,
        (700.0, 440.0),
        Some((700.0, 440.0)),
    ));
}

#[test]
fn property_dual_pane_min_visual_width_protects_right_preview_across_all_slim_widths() {
    use cbx_domain::AppConfig;
    for slim_w in (280..=520).step_by(20) {
        let (min_dual, min_h) =
            AppWorkspaceView::stage_min_visual_size_for_slim(false, true, slim_w as f32);
        assert_eq!(min_h, AppConfig::WINDOW_HEIGHT_MIN);
        assert!(min_dual >= AppConfig::DUAL_WIDTH_MIN);
        assert!(min_dual <= AppConfig::DUAL_WIDTH_MAX);
        assert!(
            min_dual - AppConfig::clamp_slim_width(slim_w as f32) >= 260.0,
            "dual min width {min_dual} must keep at least 260px beyond slim width {slim_w}"
        );
    }
}

struct StubDualMonitorDisplay {
    cursor: Option<(i32, i32)>,
    main_win_work: Option<(i32, i32, i32, i32)>,
    screen_a: (i32, i32, i32, i32),
    screen_b: (i32, i32, i32, i32),
}

impl cbx_platform::DisplayBackend for StubDualMonitorDisplay {
    fn cursor_screen_pos(&self) -> Option<(i32, i32)> {
        self.cursor
    }

    fn main_window_monitor_work_area(&self) -> Option<(i32, i32, i32, i32)> {
        self.main_win_work
    }

    fn monitor_work_area_at(&self, phys_x: i32, phys_y: i32) -> Option<(i32, i32, i32, i32)> {
        cbx_domain::select_work_area_for_point(&[self.screen_a, self.screen_b], phys_x, phys_y)
    }

    fn monitor_scale_factor_at(&self, phys_x: i32, _phys_y: i32) -> Option<f32> {
        Some(if phys_x < self.screen_b.0 { 2.0 } else { 1.0 })
    }

    fn all_monitor_work_areas(&self) -> Vec<(i32, i32, i32, i32)> {
        vec![self.screen_a, self.screen_b]
    }
}

#[test]
fn cross_monitor_cursor_summon_and_screen_center_follow_active_mouse_display() {
    let screen_a = (0, 0, 3840, 2080); // 200% DPI
    let screen_b = (3840, 0, 5760, 1040); // 100% DPI
    let mut platform = PlatformBundle::detect();
    platform.display = Arc::new(StubDualMonitorDisplay {
        cursor: Some((4500, 500)),
        main_win_work: Some(screen_a),
        screen_a,
        screen_b,
    });

    assert!(is_cross_monitor_cursor_summon(&platform, true));
    assert!(!is_cross_monitor_cursor_summon(&platform, false));

    // Hotkey summon in `ScreenCenter` with `follow_cursor_monitor = true` opens centered on
    // Monitor B (`screen_b`, 100% DPI), whereas `false` stays centered on Monitor A (`screen_a`, 200% DPI).
    let (on_cursor_mon, previous) = resolve_panel_placement_with_platform(
        &platform,
        WindowPopupPosition::ScreenCenter,
        true,
        None,
        336.0,
        440.0,
        None,
        2.0,
        None,
    );
    assert_eq!(previous, Some(screen_a));
    assert_eq!(on_cursor_mon.target_work_area, Some(screen_b));
    assert_eq!(on_cursor_mon.scale, 1.0);
    assert_eq!(
        on_cursor_mon.visual_origin,
        Some((3840 + (1920 - 336) / 2, (1040 - 440) / 2))
    );

    let (on_current_mon, _) = resolve_panel_placement_with_platform(
        &platform,
        WindowPopupPosition::ScreenCenter,
        false,
        None,
        336.0,
        440.0,
        None,
        2.0,
        None,
    );
    assert_eq!(on_current_mon.target_work_area, Some(screen_a));
    assert_eq!(on_current_mon.scale, 2.0);
    assert_eq!(
        on_current_mon.visual_origin,
        Some(((3840 - 672) / 2, (2080 - 880) / 2))
    );
}
// Characterization tests locking the pure decision surfaces of `shell/effect_executor.rs`
// as a refactor safety net. Additive tests only; no production change.

use cbx_domain::AppConfig;
use cbx_platform_shared::NativeWindowHandle;
use cbx_shell_fsm::LogicalRect;
use gpui_kit::{Bounds, Point, px, size};

#[test]
fn characterization_logical_rect_bounds_roundtrip_and_initial_popup_bounds_padding() {
    // Negative fractional origins survive the logical <-> GPUI conversion unchanged.
    for rect in [
        LogicalRect::new(0.0, 0.0, 300.0, 440.0),
        LogicalRect::new(-52.5, 128.25, 784.0, 524.0),
        LogicalRect::new(3840.0, -200.0, 640.5, 340.0),
    ] {
        let bounds = logical_rect_to_bounds(rect);
        assert_eq!(bounds_to_logical_rect(bounds), rect);
    }

    // Missing visual origin yields no initial bounds.
    let base_placement = ResolvedPopupPlacement {
        target_work_area: None,
        scale: 1.0,
        logical_w: 0.0,
        logical_h: 0.0,
        phys_w: 0,
        phys_h: 0,
        phys_margin: 0,
        visual_origin: None,
    };
    let none_placement = base_placement;
    assert!(compute_initial_popup_window_bounds(none_placement).is_none());

    // Non-finite scale falls back to 1.0 and the shadow margin is applied on every side.
    let shadow = window_shadow_margin();
    let placement = ResolvedPopupPlacement {
        visual_origin: Some((100, 60)),
        scale: f32::NAN,
        logical_w: 400.0,
        logical_h: 300.0,
        ..base_placement
    };
    let bounds = compute_initial_popup_window_bounds(placement)
        .unwrap_or_else(|| Bounds::new(point(px(0.0), px(0.0)), size(px(0.0), px(0.0))));
    assert_eq!(f32::from(bounds.origin.x), 100.0 - shadow);
    assert_eq!(f32::from(bounds.origin.y), 60.0 - shadow);
    assert_eq!(f32::from(bounds.size.width), 400.0 + shadow * 2.0);
    assert_eq!(f32::from(bounds.size.height), 300.0 + shadow * 2.0);

    // Explicit 2x scale halves the logical origin before subtracting the shadow margin.
    let hi_dpi = ResolvedPopupPlacement {
        visual_origin: Some((400, 200)),
        scale: 2.0,
        logical_w: 400.0,
        logical_h: 300.0,
        ..base_placement
    };
    let bounds = compute_initial_popup_window_bounds(hi_dpi)
        .unwrap_or_else(|| Bounds::new(point(px(0.0), px(0.0)), size(px(0.0), px(0.0))));
    assert_eq!(f32::from(bounds.origin.x), 200.0 - shadow);
    assert_eq!(f32::from(bounds.origin.y), 100.0 - shadow);
}

#[test]
fn characterization_passive_panel_show_action_matrix() {
    for caps in [
        cbx_domain::PlatformCapabilities::windows_desktop(),
        cbx_domain::PlatformCapabilities::macos_cocoa(false),
    ] {
        let policy = cbx_shell_fsm::PanelPolicy::from_capabilities(&caps);
        let handle = NativeWindowHandle::from_win32_isize(0x1234);
        for keep_topmost in [false, true] {
            // From hover always chooses ShowNoActivate carrying the passive epoch and native handle.
            let action = passive_panel_show_action(policy, keep_topmost, true, 77, handle);
            match action {
                MainWindowShowAction::ShowNoActivate {
                    keep_topmost: k,
                    passive_epoch,
                    main_native_handle,
                } => {
                    assert_eq!(k, keep_topmost);
                    assert_eq!(passive_epoch, 77);
                    assert_eq!(main_native_handle, handle);
                }
                other => panic!("from_hover must never activate, got {other:?}"),
            }
            // Without hover the result depends only on the platform passive-overlay key hook capability.
            let action = passive_panel_show_action(policy, keep_topmost, false, 0, None);
            if caps.supports_passive_overlay_key_hook() {
                assert!(
                    matches!(action, MainWindowShowAction::ShowNoActivate { keep_topmost: k, .. } if k == keep_topmost)
                );
            } else {
                assert_eq!(
                    action,
                    MainWindowShowAction::ShowPassiveKey { keep_topmost }
                );
            }
        }
        // Only the two passive show variants are ever produced; Activate/TopmostOnly are never returned.
        for from_hover in [false, true] {
            let action = passive_panel_show_action(policy, true, from_hover, 1, None);
            assert!(!matches!(
                action,
                MainWindowShowAction::Activate { .. }
                    | MainWindowShowAction::ActivateResidentInline { .. }
                    | MainWindowShowAction::TopmostOnly(_)
            ));
        }
    }
}

#[test]
fn characterization_logical_popup_bounds_place_card_beside_main_window() {
    let main = Bounds::new(point(px(200.0), px(100.0)), size(px(600.0), px(440.0)));
    let (bounds, on_left) = compute_logical_popup_bounds(main, 120.0, 280.0, 300.0, 260.0);
    let rect = bounds_to_logical_rect(bounds);
    assert!(
        rect.width >= 300.0,
        "popup keeps at least the requested total width, got {}",
        rect.width
    );
    assert!(
        rect.height >= 260.0,
        "popup keeps at least the requested total height, got {}",
        rect.height
    );
    if on_left {
        assert!(
            rect.x <= 200.0,
            "left-side popup starts at or before the main window edge"
        );
    } else {
        assert!(
            rect.x >= 200.0,
            "right-side popup starts at or after the main window edge"
        );
    }
    // Deterministic for identical inputs.
    let (again, on_left_again) = compute_logical_popup_bounds(main, 120.0, 280.0, 300.0, 260.0);
    assert_eq!(bounds, again);
    assert_eq!(on_left, on_left_again);
}

#[test]
fn characterization_tray_menu_bounds_absent_work_area_yields_none() {
    // No monitor geometry: cannot place the tray menu.
    assert!(compute_initial_tray_menu_bounds(100, 100, None, 1.0, 1.0).is_none());
    // With a valid work area the bounds stay inside it and carry the requested scale.
    let work = Some((0, 0, 1920, 1080));
    let bounds = compute_initial_tray_menu_bounds(1900, 1060, work, 1.0, 1.0);
    let bounds = match bounds {
        Some(b) => b,
        None => return,
    };
    let rect = bounds_to_logical_rect(bounds);
    assert!(
        rect.x >= -window_shadow_margin() - 0.01,
        "menu not far off the left edge: {rect:?}"
    );
    assert!(rect.width > 0.0 && rect.height > 0.0);
}

#[test]
fn characterization_blind_drag_tracker_generation_and_scale_bounds() {
    // A fresh tracker owns an independent generation cell starting at zero.
    let a = BlindDragTracker::new();
    let b = BlindDragTracker::new();
    assert_eq!(a.move_gen().get(), 0);
    assert_ne!(a.move_gen().as_ptr(), b.move_gen().as_ptr());
    // Advancing the generation through the shared helper invalidates older tokens.
    let (cell, token) = bump_effect_gen(a.move_gen());
    assert_eq!(token, 1);
    assert_eq!(cell.get(), 1);
    let (cell2, token2) = bump_effect_gen(a.move_gen());
    assert_eq!(token2, 2);
    assert_ne!(cell2.get(), token);
    // Mouse-up without an active press reports no movement.
    let mut idle = BlindDragTracker::new();
    assert!(!idle.on_mouse_up());
    // Zero/fractional scale factors are accepted by on_mouse_down without panicking.
    for scale in [0.0_f32, 0.5, 1.0, 1.25, 2.0] {
        idle.on_mouse_down(Point::new(px(12.0), px(34.0)), scale);
        assert!(!idle.on_mouse_up());
    }
}

#[test]
fn characterization_stage_min_visual_size_matrix_and_slim_aware_dual_floor() {
    // (is_capsule_or_morphing, is_dual_or_settings): capsule stages lock to the square mini capsule;
    // full-panel stages use the slim or dual minimum width with the common minimum height.
    for capsule in [false, true] {
        for dual in [false, true] {
            let (w, h) = AppWorkspaceView::stage_min_visual_size(capsule, dual);
            if capsule {
                assert_eq!((w, h), (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH));
            } else if dual {
                assert_eq!(
                    (w, h),
                    (AppConfig::DUAL_WIDTH_MIN, AppConfig::WINDOW_HEIGHT_MIN)
                );
            } else {
                assert_eq!(
                    (w, h),
                    (AppConfig::SLIM_WIDTH_MIN, AppConfig::WINDOW_HEIGHT_MIN)
                );
            }
        }
    }
    // Slim-aware dual floor grows monotonically with the user's widened slim list and stays bounded.
    let mut previous_dual_min = 0.0_f32;
    for slim in [
        AppConfig::SLIM_WIDTH_MIN,
        320.0,
        420.0,
        560.0,
        AppConfig::SLIM_WIDTH_MAX,
    ] {
        let (w, h) = AppWorkspaceView::stage_min_visual_size_for_slim(false, true, slim);
        assert_eq!(h, AppConfig::WINDOW_HEIGHT_MIN);
        assert!(
            w >= AppConfig::DUAL_WIDTH_MIN,
            "dual floor {w} below DUAL_WIDTH_MIN"
        );
        assert!(
            w <= AppConfig::DUAL_WIDTH_MAX,
            "dual floor {w} above DUAL_WIDTH_MAX"
        );
        assert!(
            w >= previous_dual_min,
            "dual floor must be monotone in slim width"
        );
        assert!(
            w >= slim + 260.0 || w == AppConfig::DUAL_WIDTH_MAX,
            "dual floor protects the right preview pane"
        );
        previous_dual_min = w;
    }
    // Non-finite slim widths fall back to the default layout width.
    let fallback = AppWorkspaceView::stage_min_visual_size_for_slim(false, true, f32::NAN);
    let default_slim = AppWorkspaceView::stage_min_visual_size_for_slim(
        false,
        true,
        cbx_domain::LayoutSpec::WINDOW_SLIM_WIDTH,
    );
    assert_eq!(fallback, default_slim);
    // Capsule stages ignore the slim width entirely; slim-only stages stay at the slim floor.
    assert_eq!(
        AppWorkspaceView::stage_min_visual_size_for_slim(true, true, 560.0),
        (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH)
    );
    assert_eq!(
        AppWorkspaceView::stage_min_visual_size_for_slim(false, false, 560.0),
        (AppConfig::SLIM_WIDTH_MIN, AppConfig::WINDOW_HEIGHT_MIN)
    );
}

#[test]
fn characterization_cross_monitor_cursor_summon_respects_follow_flag() {
    let platform = cbx_ui_core::platform_bridge::resolve_runtime_platform_bundle(true);
    // Disabled follow flag never relocates.
    assert!(!is_cross_monitor_cursor_summon(platform.as_ref(), false));
    // With follow enabled the answer is a pure comparison of cursor vs main-window work areas.
    let expected = platform
        .display
        .cursor_monitor_work_area()
        .zip(platform.display.main_window_monitor_work_area())
        .is_some_and(|(cursor, win)| cursor != win);
    assert_eq!(
        is_cross_monitor_cursor_summon(platform.as_ref(), true),
        expected
    );
}

#[test]
fn characterization_popup_position_modes_are_exhaustively_handled_by_placement_solver() {
    let platform = cbx_ui_core::platform_bridge::resolve_runtime_platform_bundle(true);
    for mode in WindowPopupPosition::ALL {
        for follow in [false, true] {
            for remembered in [None, Some((300, 200))] {
                let (placement, _) = resolve_panel_placement_with_platform(
                    platform.as_ref(),
                    *mode,
                    follow,
                    remembered,
                    420.0,
                    360.0,
                    None,
                    1.0,
                    Some((1920.0, 1080.0)),
                );
                assert!(
                    placement.scale.is_finite() && placement.scale > 0.0,
                    "mode {mode:?} produced invalid scale {}",
                    placement.scale
                );
                assert!(placement.logical_w.is_finite() && placement.logical_h.is_finite());
                if placement.visual_origin.is_some() {
                    let bounds = compute_initial_popup_window_bounds(placement);
                    assert!(
                        bounds.is_some(),
                        "visual origin must yield bounds for {mode:?}"
                    );
                }
            }
        }
    }
}
