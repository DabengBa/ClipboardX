//! Unit, counterexample, and property tests for decoupled main-window placement, post-show
//! bounds reconciliation, oversized capsule self-healing, and dynamic dual-pane width floors.

use cbx_model::WindowPopupPosition;
use cbx_shell_fsm::{TRAY_MENU_HEIGHT, TRAY_MENU_WIDTH};

use super::*;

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

    let tray = compute_initial_tray_menu_bounds(2600, 1700, work, scale);
    assert!(tray.is_some());
    if let Some(tb) = tray {
        assert_eq!(f32::from(tb.size.width), TRAY_MENU_WIDTH + pad);
        assert_eq!(f32::from(tb.size.height), TRAY_MENU_HEIGHT + pad);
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
    use cbx_model::AppConfig;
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
    for from_hover in [false, true] {
        for keep_topmost in [false, true] {
            let action = passive_panel_show_action(keep_topmost, from_hover);
            match action {
                MainWindowShowAction::ShowNoActivate {
                    keep_topmost: actual,
                }
                | MainWindowShowAction::ShowPassiveKey {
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
    use crate::shell::{FloatingStage, should_guard_oversized_capsule_render};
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
    use cbx_model::AppConfig;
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
