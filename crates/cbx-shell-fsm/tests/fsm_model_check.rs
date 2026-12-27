//! Property tests for [`ShellMachine`] lifecycle invariants and multi-monitor mixed-DPI
//! capsule/panel containment geometry.

use cbx_shell_fsm::{
    CapsulePlacement, DockEdge, ScreenRect, ShellInput, ShellLifecycle, ShellMachine,
    TransientPopupSlotKind, compute_capsule_collapse_plan, compute_panel_bounds_from_capsule,
    compute_resting_capsule_bounds,
};
use proptest::prelude::*;

fn arb_shell_input() -> impl Strategy<Value = ShellInput> {
    prop_oneof![
        Just(ShellInput::PanelShown),
        Just(ShellInput::PanelHidden),
        Just(ShellInput::CapsuleParked),
        Just(ShellInput::FullscreenHidden),
        Just(ShellInput::FullscreenRestored),
    ]
}

fn arb_popup_kind() -> impl Strategy<Value = TransientPopupSlotKind> {
    prop_oneof![
        Just(TransientPopupSlotKind::TrayMenu),
        Just(TransientPopupSlotKind::ContextMenu),
        Just(TransientPopupSlotKind::ColorLoupe),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// Proves panels show on request and transient popup slots never leave a stale owner.
    #[test]
    fn property_shell_machine_shows_panels_and_popup_slot_is_exclusive(
        inputs in proptest::collection::vec(arb_shell_input(), 1..=64),
        popups in proptest::collection::vec((any::<bool>(), arb_popup_kind()), 1..=64),
    ) {
        let mut machine = ShellMachine::new();
        for input in inputs {
            machine.step(input);
            if input == ShellInput::PanelShown {
                prop_assert_eq!(machine.lifecycle(), ShellLifecycle::Visible);
            }
        }
        let mut expected_owner = None;
        for (claim, kind) in popups {
            if claim {
                let evicted = machine.claim_transient_popup(kind);
                prop_assert_eq!(evicted, expected_owner.filter(|&old| old != kind));
                expected_owner = Some(kind);
            } else {
                machine.release_transient_popup(kind);
                if expected_owner == Some(kind) {
                    expected_owner = None;
                }
            }
            prop_assert_eq!(machine.active_transient_popup(), expected_owner);
        }
    }

    /// Proves that across arbitrary multi-monitor virtual coordinates (including negative left/top
    /// secondary monitors) and mixed DPI scales, both resting capsule bounds and expanded panel
    /// bounds remain strictly inside the target monitor's work area without integer overflow.
    #[test]
    fn property_mixed_dpi_multi_monitor_capsule_and_panel_stay_inside_work_area(
        work_left in -3840i32..3840,
        work_top in -2160i32..2160,
        work_w in 800i32..3840,
        work_h in 600i32..2160,
        scale_idx in 0usize..4,
        placement_kind in 0u8..4,
        anchor_offset in -400i32..4000,
        panel_w in 320i32..780,
        panel_h in 400i32..590,
        margin in 0i32..24,
    ) {
        let scales = [1.0f32, 1.25, 1.5, 2.0];
        let scale = scales[scale_idx];
        let work = ScreenRect::new(work_left, work_top, work_left + work_w, work_top + work_h);
        let placement = match placement_kind {
            0 => CapsulePlacement::Docked {
                edge: DockEdge::Right,
                anchor_center: Some(work_top + anchor_offset),
            },
            1 => CapsulePlacement::Docked {
                edge: DockEdge::Left,
                anchor_center: Some(work_top + anchor_offset),
            },
            2 => CapsulePlacement::Docked {
                edge: DockEdge::Top,
                anchor_center: Some(work_left + anchor_offset),
            },
            _ => CapsulePlacement::Free {
                vis_x: work_left + anchor_offset,
                vis_y: work_top + anchor_offset,
            },
        };

        let (cap_x, cap_y, cap_w, cap_h, norm_placement) =
            compute_resting_capsule_bounds(work, placement, margin, scale);
        prop_assert!(cap_x >= work.left && cap_x + cap_w <= work.right);
        prop_assert!(cap_y >= work.top && cap_y + cap_h <= work.bottom);

        let cap_rect = ScreenRect::new(cap_x, cap_y, cap_x + cap_w, cap_y + cap_h);
        let (px, py, _) = compute_panel_bounds_from_capsule(
            cap_rect,
            work,
            norm_placement,
            None,
            panel_w,
            panel_h,
            margin,
        );
        prop_assert!(px >= work.left && px + panel_w <= work.right);
        prop_assert!(py >= work.top && py + panel_h <= work.bottom);

        let panel_rect = ScreenRect::new(px, py, px + panel_w, py + panel_h);
        let collapse = compute_capsule_collapse_plan(
            panel_rect,
            work,
            norm_placement,
            margin,
            8,
            scale,
        );
        let (phys_w, phys_h) = collapse.updated_placement.capsule_physical_size(scale);
        prop_assert!(collapse.cap_x >= work.left && collapse.cap_x + phys_w <= work.right);
        prop_assert!(collapse.cap_y >= work.top && collapse.cap_y + phys_h <= work.bottom);
    }
}
