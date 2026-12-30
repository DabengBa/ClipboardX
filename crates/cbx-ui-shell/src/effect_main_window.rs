//! Generation-guarded native window placement, activation, and asynchronous settlement.

use std::cell::Cell;
use std::rc::Rc;

use cbx_platform_shared::NativeWindowHandle;
use gpui_kit::App;

use crate::capsule::CAPSULE_IDLE_WIDTH;
use cbx_ui_core::platform_bridge::{PlatformBundle, global_platform_bundle, static_capabilities};

use super::{bump_effect_gen, sync_native_shadow_region_scaled};

/// Physical main-window placement request carrying target monitor shadow metrics.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MainWindowPlacement {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) phys_w: i32,
    pub(crate) phys_h: i32,
    pub(crate) shadow_scale_and_radius: Option<(f32, f32)>,
    pub(crate) keep_topmost: bool,
    /// Stage minimum logical visual size restored immediately after applying the target bounds
    /// so full-panel windows never linger at the `38x38` capsule floor.
    pub(crate) restore_min_visual_size: Option<(f32, f32)>,
}

impl MainWindowPlacement {
    /// Keep the panel floor stable on inline wake. A smaller target still needs
    /// the capsule floor until placement and any bounds reconciliation finish.
    fn minimum_before_move(self, inline: bool) -> (f32, f32) {
        if inline
            && let Some((scale, _)) = self.shadow_scale_and_radius
            && scale.is_finite()
            && scale >= 0.5
            && let Some((w, h)) = self.restore_min_visual_size
            && w.is_finite()
            && w > 0.0
            && h.is_finite()
            && h > 0.0
            && self.phys_w >= cbx_domain::WindowSpec::physical_length(w, scale)
            && self.phys_h >= cbx_domain::WindowSpec::physical_length(h, scale)
        {
            return (w, h);
        }
        (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH)
    }
}

/// Evaluates which halves of a deferred main-window effect task remain current under decoupled
/// geometry (`bounds_gen`) and focus/z-order (`focus_gen`) generation tokens.
pub(crate) const fn evaluate_placement_task_steps(
    bounds_matches: bool,
    focus_matches: bool,
    has_placement: bool,
    has_action: bool,
) -> (bool, bool) {
    (has_placement && bounds_matches, has_action && focus_matches)
}

/// Returns `true` when the actual OS visual rect after showing the main window drifted from the
/// requested physical dimensions by more than `4px` (for example after a cold-start DPI or show
/// transition) and requires an immediate reconciliation `SetWindowPos`.
pub(crate) const fn needs_post_show_bounds_reconciliation(
    target_w: i32,
    target_h: i32,
    actual_rect: Option<(i32, i32, i32, i32)>,
) -> bool {
    match actual_rect {
        Some((l, t, r, b)) => {
            let actual_w = r.saturating_sub(l);
            let actual_h = b.saturating_sub(t);
            actual_w.abs_diff(target_w) > 4 || actual_h.abs_diff(target_h) > 4
        }
        None => true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MainWindowShowAction {
    /// Raises and activates the window (`SetForegroundWindow` / `activateIgnoringOtherApps:`).
    /// Keys captured before activation are replayed by the input session once the window
    /// reports focus.
    Activate { keep_topmost: bool },
    /// The resident panel has completed its window update and can take focus before paint.
    ActivateResidentInline { keep_topmost: bool },
    /// Shows the panel for passive keyboard navigation without activating the app process.
    ShowPassiveKey { keep_topmost: bool },
    /// Shows and raises the window above external popups without stealing OS or key-window focus,
    /// committing the passive-overlay keyboard capture lease once the OS window is visible.
    ShowNoActivate {
        keep_topmost: bool,
        passive_epoch: cbx_platform_shared::PassiveOverlayEpoch,
        main_native_handle: Option<NativeWindowHandle>,
    },
    /// Updates topmost state without changing visibility or focus.
    TopmostOnly(bool),
}

/// Arms a generation-bound passive-overlay summon session when `arm` is `true`, or disarms any
/// active passive-overlay capture and returns `0` otherwise.
pub(crate) fn sync_passive_overlay_for_summon(
    platform: &PlatformBundle,
    arm: bool,
) -> cbx_platform_shared::PassiveOverlayEpoch {
    if arm {
        platform.input.arm_passive_overlay_summon()
    } else {
        platform.input.disarm_passive_overlay_capture();
        0
    }
}

/// Resolves the [`MainWindowShowAction`] for summoning the floating history panel in
/// [`cbx_shell_fsm::PanelFocusMode::PassiveOverlay`].
pub(crate) fn passive_panel_show_action(
    keep_topmost: bool,
    from_hover: bool,
    passive_epoch: cbx_platform_shared::PassiveOverlayEpoch,
    main_native_handle: Option<NativeWindowHandle>,
) -> MainWindowShowAction {
    if from_hover || static_capabilities().supports_passive_overlay_key_hook() {
        MainWindowShowAction::ShowNoActivate {
            keep_topmost,
            passive_epoch,
            main_native_handle,
        }
    } else {
        MainWindowShowAction::ShowPassiveKey { keep_topmost }
    }
}

/// Callback run on the UI thread once a scheduled placement task finished, whether it applied
/// or a newer request superseded it.
pub(crate) type PlacementSettled = Box<dyn FnOnce(&mut App)>;

/// Bounds and focus have separate generations. Re-entrant backends and fresh windows always
/// wait until the current GPUI borrow ends. Settlement is asynchronous on every backend.
pub(crate) fn schedule_main_window_placement(
    bounds_gen_cell: &Rc<Cell<u64>>,
    focus_gen_cell: &Rc<Cell<u64>>,
    placement: Option<MainWindowPlacement>,
    action: Option<MainWindowShowAction>,
    on_settled: Option<PlacementSettled>,
    cx: &mut App,
) {
    let bounds_guard = placement.map(|_| bump_effect_gen(bounds_gen_cell));
    let focus_guard = action.map(|_| bump_effect_gen(focus_gen_cell));
    if matches!(
        action,
        Some(MainWindowShowAction::ActivateResidentInline { .. })
    ) {
        apply_scheduled_placement(bounds_guard, focus_guard, placement, action);
        if let Some(done) = on_settled {
            cx.defer(done);
        }
        return;
    }
    cx.spawn(async move |cx| {
        apply_scheduled_placement(bounds_guard, focus_guard, placement, action);
        if let Some(done) = on_settled {
            cx.update(done);
        }
    })
    .detach();
}

/// Runs one scheduled placement/show request unless a newer request superseded its tokens.
fn apply_scheduled_placement(
    bounds_guard: Option<(Rc<Cell<u64>>, u64)>,
    focus_guard: Option<(Rc<Cell<u64>>, u64)>,
    placement: Option<MainWindowPlacement>,
    action: Option<MainWindowShowAction>,
) {
    let bounds_matches = bounds_guard
        .as_ref()
        .is_some_and(|(cell, token)| cell.get() == *token);
    let focus_matches = focus_guard
        .as_ref()
        .is_some_and(|(cell, token)| cell.get() == *token);
    let (run_placement, run_action) = evaluate_placement_task_steps(
        bounds_matches,
        focus_matches,
        placement.is_some(),
        action.is_some(),
    );
    if !run_placement && !run_action {
        return;
    }
    let platform = global_platform_bundle();
    let mut applied_before_show = false;
    if run_placement && let Some(spec) = placement {
        let (min_w, min_h) = spec.minimum_before_move(
            run_action
                && matches!(
                    action,
                    Some(MainWindowShowAction::ActivateResidentInline { .. })
                ),
        );
        platform
            .window_frame
            .set_main_window_min_visual_size(min_w, min_h);
        if let Some((target_scale, visual_radius)) = spec.shadow_scale_and_radius {
            sync_native_shadow_region_scaled(target_scale, visual_radius);
        }
        applied_before_show = platform.window_frame.apply_main_window_visual_bounds(
            spec.x,
            spec.y,
            spec.phys_w,
            spec.phys_h,
            Some(spec.keep_topmost),
        );
    }
    if run_action {
        match action {
            Some(
                MainWindowShowAction::Activate { keep_topmost }
                | MainWindowShowAction::ActivateResidentInline { keep_topmost },
            ) => {
                platform
                    .window_frame
                    .bring_main_window_to_front(keep_topmost);
                cbx_host::perf_trace::mark("native_show_activate");
            }
            Some(MainWindowShowAction::ShowPassiveKey { keep_topmost }) => {
                platform
                    .window_frame
                    .show_main_window_passive_key(keep_topmost);
                cbx_host::perf_trace::mark("native_show_passive_key");
            }
            Some(MainWindowShowAction::ShowNoActivate {
                keep_topmost,
                passive_epoch,
                main_native_handle,
            }) => {
                platform
                    .window_frame
                    .show_main_window_no_activate(keep_topmost);
                cbx_host::perf_trace::mark("native_show_no_activate");
                if passive_epoch != 0 {
                    platform
                        .input
                        .commit_passive_overlay_visible(passive_epoch, main_native_handle);
                }
            }
            Some(MainWindowShowAction::TopmostOnly(topmost)) => {
                platform.window_frame.set_main_window_topmost(topmost);
            }
            None => {}
        }
    }
    if run_placement
        && let Some(spec) = placement
        && bounds_guard
            .as_ref()
            .is_some_and(|(cell, token)| cell.get() == *token)
    {
        let actual_rect = platform.window_frame.main_window_visual_rect();
        if !applied_before_show
            || needs_post_show_bounds_reconciliation(spec.phys_w, spec.phys_h, actual_rect)
        {
            if let Some((target_scale, visual_radius)) = spec.shadow_scale_and_radius {
                sync_native_shadow_region_scaled(target_scale, visual_radius);
            }
            let _ = platform.window_frame.apply_main_window_visual_bounds(
                spec.x,
                spec.y,
                spec.phys_w,
                spec.phys_h,
                Some(spec.keep_topmost),
            );
        }
        if let Some((min_w, min_h)) = spec.restore_min_visual_size {
            platform
                .window_frame
                .set_main_window_min_visual_size(min_w, min_h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_wake_keeps_only_a_known_minimum_that_fits_both_physical_axes() {
        let floor = (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH);
        let minimum = (400.0, 300.0);
        let panel = MainWindowPlacement {
            x: 0,
            y: 0,
            phys_w: 600,
            phys_h: 450,
            shadow_scale_and_radius: Some((1.5, 8.0)),
            keep_topmost: false,
            restore_min_visual_size: Some(minimum),
        };
        assert_eq!(panel.minimum_before_move(true), minimum);
        assert_eq!(panel.minimum_before_move(false), floor);
        for invalid in [
            MainWindowPlacement {
                phys_w: 599,
                ..panel
            },
            MainWindowPlacement {
                phys_h: 449,
                ..panel
            },
            MainWindowPlacement {
                restore_min_visual_size: None,
                ..panel
            },
            MainWindowPlacement {
                shadow_scale_and_radius: None,
                ..panel
            },
            MainWindowPlacement {
                shadow_scale_and_radius: Some((f32::NAN, 8.0)),
                ..panel
            },
            MainWindowPlacement {
                restore_min_visual_size: Some((0.0, 300.0)),
                ..panel
            },
        ] {
            assert_eq!(invalid.minimum_before_move(true), floor);
        }
    }
}
