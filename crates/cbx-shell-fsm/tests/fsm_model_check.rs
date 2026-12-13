//! Reachability of a finite abstraction for [`ShellFsm`] and [`FocusStack`], plus multi-monitor
//! mixed-DPI capsule and panel containment proofs.

use std::collections::{HashSet, VecDeque};

use cbx_model::{ClipboardWatchMode, FilterTab, PlatformCapabilities, WindowBlurBehavior};
use cbx_shell_fsm::{
    CapsulePlacement, DockEdge, FocusTarget, OPEN_BLUR_SUPPRESS_MS, PanelLifecycle,
    PanelSurfaceMode, ScreenRect, ShellEvent, ShellFsm, compute_capsule_collapse_plan,
    compute_panel_bounds_from_capsule, compute_resting_capsule_bounds,
};
use proptest::prelude::*;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AbstractStateKey {
    lifecycle_tag: u8,
    awaiting_focus: bool,
    hidden_for_fullscreen: bool,
    surface: PanelSurfaceMode,
    prev_surface: PanelSurfaceMode,
    pinned_on_top: bool,
    modal_depth: u32,
    blur_behavior: u8,
    focus_stack: Vec<FocusTarget>,
}

fn abstract_key(fsm: &ShellFsm) -> AbstractStateKey {
    let (lifecycle_tag, awaiting_focus, hidden_for_fullscreen) = match fsm.lifecycle() {
        PanelLifecycle::Hidden => (0, false, false),
        PanelLifecycle::Opening {
            awaiting_initial_focus,
            ..
        } => (1, awaiting_initial_focus, false),
        PanelLifecycle::VisibleFocused => (2, false, false),
        PanelLifecycle::DockedCapsuleIdle {
            hidden_for_fullscreen,
        } => (3, false, hidden_for_fullscreen),
        PanelLifecycle::Hiding => (4, false, false),
    };
    let blur_behavior = match fsm.blur_behavior() {
        WindowBlurBehavior::AutoHide => 0,
        WindowBlurBehavior::DockRightCapsule => 1,
    };
    AbstractStateKey {
        lifecycle_tag,
        awaiting_focus,
        hidden_for_fullscreen,
        surface: fsm.surface(),
        prev_surface: fsm.prev_non_settings_surface(),
        pinned_on_top: fsm.pinned_on_top(),
        modal_depth: fsm.modal_dialog_depth(),
        blur_behavior,
        focus_stack: fsm.focus_stack().as_slice().to_vec(),
    }
}

fn verify_state_invariants(fsm: &ShellFsm) {
    // FocusStack is always non-empty and duplicate-free.
    let slice = fsm.focus_stack().as_slice();
    assert!(!slice.is_empty(), "FocusStack must never be empty");
    let unique: HashSet<FocusTarget> = slice.iter().copied().collect();
    assert_eq!(
        unique.len(),
        slice.len(),
        "FocusStack must never contain duplicate targets: {slice:?}"
    );

    // prev_non_settings_surface must never be InlineSettings.
    assert!(
        !fsm.prev_non_settings_surface().is_settings(),
        "prev_non_settings_surface leaked InlineSettings"
    );

    // Pressing Esc a bounded number of times must always leave panel visible state cleanly
    // (no deadlock or trapped focus layers), once not pinned on top or inside a modal dialog.
    if fsm.is_panel_visible() && !fsm.pinned_on_top() && fsm.modal_dialog_depth() == 0 {
        let mut probe = fsm.clone();
        let mut now_ms = 50_000u64;
        for _ in 0..=(FocusTarget::ALL.len() + 3) {
            if !probe.is_panel_visible() {
                break;
            }
            let _ = probe.step(ShellEvent::EscPressed {
                has_search_query: false,
                now_ms,
            });
            now_ms += 10;
        }
        assert!(
            !probe.is_panel_visible(),
            "Esc sequence failed to dismiss visible panel from state {:?}",
            abstract_key(fsm)
        );
    }
}

#[test]
fn exhaustive_bfs_model_check_shell_fsm_safety_and_liveness_across_platforms() {
    let platforms = [
        PlatformCapabilities::windows_desktop(),
        PlatformCapabilities::macos_cocoa(true),
        PlatformCapabilities::linux_x11(),
        PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::EventDriven),
    ];

    let mut total_visited = 0usize;

    for caps in platforms {
        for blur in [
            WindowBlurBehavior::AutoHide,
            WindowBlurBehavior::DockRightCapsule,
        ] {
            let start = ShellFsm::new(caps.clone(), blur, true, false);
            let mut visited: HashSet<AbstractStateKey> = HashSet::new();
            let mut queue: VecDeque<(ShellFsm, u64)> = VecDeque::new();
            visited.insert(abstract_key(&start));
            queue.push_back((start, 1_000));

            while let Some((state, t)) = queue.pop_front() {
                verify_state_invariants(&state);
                total_visited += 1;

                // Invariant: freshly opened panel inside OPEN_BLUR_SUPPRESS_MS must never collapse
                // on a passive blur poll without an outside click.
                if let PanelLifecycle::Opening { opened_at_ms, .. } = state.lifecycle() {
                    let mut probe = state.clone();
                    let _ = probe.step(ShellEvent::FocusPollTick {
                        now_ms: opened_at_ms
                            .saturating_add(OPEN_BLUR_SUPPRESS_MS.saturating_sub(50)),
                        os_fg: false,
                        main_active: false,
                        preview_active: false,
                        cursor_over_panel: Some(false),
                        mouse_just_pressed: false,
                        has_visual_rect: true,
                    });
                    assert!(
                        probe.is_panel_visible(),
                        "Panel collapsed inside OPEN_BLUR_SUPPRESS_MS guard window"
                    );
                }

                // Invariant: blur-exempt states (pinned, modal dialog, or settings) never collapse
                // on ordinary passive blur polls.
                if state.is_panel_visible() && state.is_blur_exempt() {
                    let mut probe = state.clone();
                    let _ = probe.step(ShellEvent::FocusPollTick {
                        now_ms: t + 2_000,
                        os_fg: false,
                        main_active: false,
                        preview_active: false,
                        cursor_over_panel: Some(false),
                        mouse_just_pressed: false,
                        has_visual_rect: true,
                    });
                    assert!(
                        probe.is_panel_visible(),
                        "Blur-exempt panel collapsed on passive blur tick"
                    );
                }

                let transitions = [
                    ShellEvent::TogglePanel {
                        compact_override: None,
                        default_slim: false,
                        active_tab: FilterTab::All,
                        vault_unlocked: false,
                        now_ms: t + 100,
                    },
                    ShellEvent::ToggleCompactSurface,
                    ShellEvent::OpenSettings { now_ms: t + 100 },
                    ShellEvent::CloseSettings {
                        active_tab: FilterTab::All,
                        vault_unlocked: false,
                        now_ms: t + 100,
                    },
                    ShellEvent::SetPinnedOnTop(!state.pinned_on_top()),
                    ShellEvent::EnterModalDialog,
                    ShellEvent::ExitModalDialog,
                    ShellEvent::CapsuleExpandRequested {
                        active_tab: FilterTab::All,
                        vault_unlocked: false,
                        now_ms: t + 700,
                    },
                    ShellEvent::PasteCompleted { now_ms: t + 100 },
                    ShellEvent::FullscreenPollTick {
                        fullscreen_active: true,
                        now_ms: t + 100,
                    },
                    ShellEvent::FullscreenPollTick {
                        fullscreen_active: false,
                        now_ms: t + 700,
                    },
                    ShellEvent::PushFocus(FocusTarget::SearchInput),
                    ShellEvent::PushFocus(FocusTarget::ContextPopover),
                    ShellEvent::RemoveFocus(FocusTarget::ContextPopover),
                    ShellEvent::EscPressed {
                        has_search_query: false,
                        now_ms: t + 100,
                    },
                    ShellEvent::FocusPollTick {
                        now_ms: t + 1_000,
                        os_fg: true,
                        main_active: true,
                        preview_active: false,
                        cursor_over_panel: Some(true),
                        mouse_just_pressed: false,
                        has_visual_rect: true,
                    },
                    ShellEvent::FocusPollTick {
                        now_ms: t + 1_000,
                        os_fg: false,
                        main_active: false,
                        preview_active: false,
                        cursor_over_panel: Some(false),
                        mouse_just_pressed: true,
                        has_visual_rect: true,
                    },
                ];

                for ev in transitions {
                    // Restrict the event alphabet to balanced nesting of depth at most two.
                    if matches!(ev, ShellEvent::EnterModalDialog) && state.modal_dialog_depth() >= 2
                        || matches!(ev, ShellEvent::ExitModalDialog)
                            && state.modal_dialog_depth() == 0
                    {
                        continue;
                    }
                    let mut next = state.clone();
                    let _ = next.step(ev);
                    let key = abstract_key(&next);
                    if visited.insert(key) {
                        queue.push_back((next, t + 1_000));
                    }
                }
            }
            assert!(
                visited.len() >= 100,
                "BFS {blur:?} explored unexpectedly few states: {}",
                visited.len()
            );
        }
    }

    assert!(
        total_visited >= 200,
        "BFS explored too few states: {total_visited}"
    );
}

#[test]
fn capsule_expand_preserves_latest_user_toggled_surface_mode() {
    let mut fsm = ShellFsm::new(
        PlatformCapabilities::windows_desktop(),
        WindowBlurBehavior::DockRightCapsule,
        true,
        false,
    );
    let _ = fsm.step(ShellEvent::ShowPanel {
        surface: PanelSurfaceMode::DualWorkspace,
        active_tab: FilterTab::All,
        vault_unlocked: false,
        now_ms: 1_000,
    });
    assert_eq!(fsm.surface(), PanelSurfaceMode::DualWorkspace);

    // User switches from dual pane to slim single-column, then collapses into capsule.
    let _ = fsm.step(ShellEvent::ToggleCompactSurface);
    assert_eq!(fsm.surface(), PanelSurfaceMode::SlimList);
    let _ = fsm.step(ShellEvent::HidePanel { now_ms: 2_000 });
    assert!(matches!(
        fsm.lifecycle(),
        PanelLifecycle::DockedCapsuleIdle { .. }
    ));

    // Re-expanding from the capsule must restore SlimList, never snapping back to DualWorkspace.
    let _ = fsm.step(ShellEvent::CapsuleExpandRequested {
        active_tab: FilterTab::All,
        vault_unlocked: false,
        now_ms: 3_000,
    });
    assert_eq!(fsm.surface(), PanelSurfaceMode::SlimList);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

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
