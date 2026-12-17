//! Non-reentrant native window effect executor, toolkit geometry bridges, custom shadow
//! synchronization, and borderless blind-drag tracking.
//!
//! Every native window placement, z-order, activation, and popup positioning call that could
//! synchronously trigger OS window messages is deferred via `cx.spawn` outside active GPUI
//! `App` / `Context` borrows and guarded by monotonic generation tokens so stale async tasks
//! never overwrite newer state.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cbx_model::{
    BlindDragMoveDecision, BlindDragOrigin, HoverPopupPlacement, LayoutSpec, WindowPopupPosition,
};
use cbx_shell_fsm::{
    DOCK_MARGIN_LOGICAL, LogicalRect, ResolvedPopupPlacement, TargetMonitorInput,
    compute_drawer_expand_origin, compute_initial_tray_menu_logical_rect,
    compute_logical_hover_popup_rect, estimate_display_scale_factor,
    resolve_popup_physical_placement,
};
use cbx_ui_primitives::{
    MotionSpec, SpringConfig, SpringState, arm_shell_blind_drag, evaluate_shell_blind_drag_move,
    finish_shell_blind_drag,
};
use gpui_kit::{
    AnyWindowHandle, App, AsyncApp, Bounds, Context, MouseButton, MouseMoveEvent, Pixels, Point,
    WeakEntity, Window, point, px, size,
};

use crate::history::DrawerTransitionVisual;
use crate::platform_bridge::{
    PlatformBundle, global_platform_bundle, hover_popup_shadow_margin, static_capabilities,
    uses_toolkit_window_move_for_blind_drag, window_shadow_margin,
};
use crate::shell::capsule::CAPSULE_IDLE_WIDTH;
use crate::shell::focus_controller::capture_caret_context;
use crate::shell::layout_transition::{AtomicDrawerExpandTarget, FluidDrawerSpec, ShellMorphAnim};
use crate::shell::{
    ActivePage, AppWorkspaceView, FloatingStage, ShellController, USER_RESIZE_ARMED,
};

/// Returns `true` whenever the user is interactively resizing (or in a Win32 OS size/move modal
/// loop on) the main floating panel. Every blur-collapse, hover-leave timer, and capsule morph
/// entry point checks this invariant so resizing can never collapse the panel into a stretched
/// oversized capsule.
pub(crate) fn is_main_window_user_resizing() -> bool {
    USER_RESIZE_ARMED.load(std::sync::atomic::Ordering::Acquire)
        || cbx_model::global_window_chrome().is_main_os_size_move_active()
}

/// Pure render-time invariant detecting a torn state where `stage == MiniCapsuleIdle` while the
/// window still holds a full-panel footprint (`> 160px`) outside any active morph or locked-shell
/// transition, preventing a stretched full-window white oval capsule from ever being drawn.
///
/// Triggers whenever either the authoritative native OS visual rect exceeds `160px`, or the user
/// is actively resizing while the GPUI viewport exceeds `160px`, while leaving headless virtual
/// capsule tests (`os_visual_size == None && !user_resizing`) untouched.
pub(crate) const fn should_guard_oversized_capsule_render(
    stage: FloatingStage,
    has_morph: bool,
    has_locked_rect: bool,
    pending_stage_transition: bool,
    user_resizing: bool,
    viewport_visual_size: (f32, f32),
    os_visual_size: Option<(f32, f32)>,
) -> bool {
    if !matches!(stage, FloatingStage::MiniCapsuleIdle)
        || has_morph
        || has_locked_rect
        || pending_stage_transition
    {
        return false;
    }
    if let Some((os_w, os_h)) = os_visual_size
        && (os_w > 160.0 || os_h > 160.0)
    {
        return true;
    }
    user_resizing && (viewport_visual_size.0 > 160.0 || viewport_visual_size.1 > 160.0)
}

/// Advances a monotonic generation counter and returns a shared cell plus the newly minted token.
pub(super) fn bump_effect_gen(cell: &Rc<Cell<u64>>) -> (Rc<Cell<u64>>, u64) {
    let next = cell.get().wrapping_add(1);
    cell.set(next);
    (Rc::clone(cell), next)
}

/// Converts a toolkit-agnostic [`LogicalRect`] into GPUI [`Bounds<Pixels>`].
pub(super) fn logical_rect_to_bounds(rect: LogicalRect) -> Bounds<Pixels> {
    Bounds::new(
        point(px(rect.x), px(rect.y)),
        size(px(rect.width), px(rect.height)),
    )
}

/// Converts GPUI [`Bounds<Pixels>`] into a toolkit-agnostic [`LogicalRect`].
pub(super) fn bounds_to_logical_rect(bounds: Bounds<Pixels>) -> LogicalRect {
    LogicalRect::new(
        f32::from(bounds.origin.x),
        f32::from(bounds.origin.y),
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
    )
}

/// Pre-computes logical `Bounds<Pixels>` for opening the main floating panel directly at its
/// target popup origin without first-frame centered flashing.
pub(super) fn compute_initial_popup_window_bounds(
    placement: ResolvedPopupPlacement,
) -> Option<Bounds<Pixels>> {
    let (px_x, px_y) = placement.visual_origin?;
    let scale = if placement.scale.is_finite() {
        placement.scale.clamp(0.5, 8.0)
    } else {
        1.0
    };
    let shadow = window_shadow_margin().max(0.0);
    let pad = shadow * 2.0;
    Some(logical_rect_to_bounds(LogicalRect {
        x: px_x as f32 / scale - shadow,
        y: px_y as f32 / scale - shadow,
        width: placement.logical_w + pad,
        height: placement.logical_h + pad,
    }))
}

/// Resolves target-monitor-first physical placement across heterogeneous mixed-DPI monitors for
/// every main-panel invocation path (cold open, hidden resident reuse, and cross-monitor capsule summon).
#[expect(
    clippy::too_many_arguments,
    reason = "popup placement unifies OS display queries, popup mode, persisted origin, desired logical dimensions, cursor override, and toolkit fallback metrics"
)]
pub(super) fn resolve_panel_placement_with_platform(
    platform: &PlatformBundle,
    mode: WindowPopupPosition,
    remembered_origin: Option<(i32, i32)>,
    desired_logical_w: f32,
    desired_logical_h: f32,
    cursor_override: Option<(i32, i32)>,
    fallback_scale: f32,
    primary_logical_size: Option<(f32, f32)>,
) -> ResolvedPopupPlacement {
    let cursor_pos = cursor_override.or_else(|| platform.display.cursor_screen_pos());
    let cursor_work = cursor_pos
        .and_then(|(cx_p, cy_p)| platform.display.monitor_work_area_at(cx_p, cy_p))
        .or_else(|| platform.display.cursor_monitor_work_area());
    let fallback_work = platform.display.main_window_monitor_work_area();
    let all_monitors = platform.display.all_monitor_work_areas();
    let (caret_rect, caret_work) = capture_caret_context(platform, mode);

    resolve_popup_physical_placement(
        TargetMonitorInput {
            mode,
            cursor_pos,
            cursor_work_area: cursor_work,
            caret_rect,
            caret_work_area: caret_work,
            remembered_origin,
            fallback_work_area: fallback_work,
            all_work_areas: &all_monitors,
        },
        desired_logical_w,
        desired_logical_h,
        |work_opt| {
            let Some(work) = work_opt else {
                return if fallback_scale >= 0.5 {
                    fallback_scale
                } else {
                    1.0
                };
            };
            let probe_x = work.0.saturating_add(work.2.saturating_sub(work.0) / 2);
            let probe_y = work.1.saturating_add(work.3.saturating_sub(work.1) / 2);
            if let Some(hw_scale) = platform.display.monitor_scale_factor_at(probe_x, probe_y) {
                return hw_scale;
            }
            if primary_logical_size.is_some() {
                estimate_display_scale_factor(work, primary_logical_size)
            } else if fallback_scale >= 0.5 {
                fallback_scale
            } else {
                1.0
            }
        },
    )
}

/// Pre-computes logical `Bounds<Pixels>` for opening the custom tray context menu directly
/// beside the tray anchor `(anchor_x, anchor_y)`.
pub(super) fn compute_initial_tray_menu_bounds(
    anchor_x: i32,
    anchor_y: i32,
    work_area: Option<(i32, i32, i32, i32)>,
    scale: f32,
) -> Option<Bounds<Pixels>> {
    compute_initial_tray_menu_logical_rect(
        anchor_x,
        anchor_y,
        work_area,
        scale,
        window_shadow_margin(),
    )
    .map(logical_rect_to_bounds)
}

/// Computes logical hover-preview popup bounds beside the main window on sessions without
/// physical screen rectangle introspection.
pub(super) fn compute_logical_popup_bounds(
    main_bounds: Bounds<Pixels>,
    row_visual_center_y: f32,
    card_w: f32,
    total_w: f32,
    total_h: f32,
) -> (Bounds<Pixels>, bool) {
    let (rect, on_left) = compute_logical_hover_popup_rect(
        bounds_to_logical_rect(main_bounds),
        row_visual_center_y,
        card_w,
        total_w,
        total_h,
        hover_popup_shadow_margin(),
    );
    (logical_rect_to_bounds(rect), on_left)
}

/// Synchronizes the native custom shadow hit-test region for `window` at `visual_radius`.
pub(super) fn sync_native_shadow_region(window: &Window, visual_radius: f32) {
    sync_native_shadow_region_scaled(window.scale_factor(), visual_radius);
}

/// Synchronizes the native custom shadow hit-test region using an explicit DPI `scale`.
pub(super) fn sync_native_shadow_region_scaled(scale: f32, visual_radius: f32) {
    let safe_scale = if scale.is_finite() {
        scale.max(0.5)
    } else {
        1.0
    };
    let logical_margin = window_shadow_margin();
    global_platform_bundle()
        .window_frame
        .configure_custom_shadow_window(
            (logical_margin * safe_scale).round() as i32,
            (visual_radius * safe_scale).round() as i32,
        );
    let chrome = cbx_model::global_window_chrome();
    chrome.record_main_chrome_logical(logical_margin, visual_radius);
    let resize_slop = if visual_radius <= cbx_model::LayoutSpec::WINDOW_RADIUS + 0.5 {
        cbx_model::compute_resize_handle_layout(logical_margin).outer_hit_slop
    } else {
        0.0
    };
    chrome.set_main_resize_hit_slop_logical(resize_slop);
}

/// Resizes `window`'s outer GPUI bounds to fit `(visual_w, visual_h)` plus the custom shadow margin.
pub(super) fn resize_visual_window(window: &mut Window, visual_w: f32, visual_h: f32) {
    let pad = window_shadow_margin() * 2.0;
    window.resize(size(px(visual_w + pad), px(visual_h + pad)));
}

/// Physical main-window placement request carrying target monitor shadow metrics.
#[derive(Debug, Clone, Copy)]
pub(super) struct MainWindowPlacement {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) phys_w: i32,
    pub(super) phys_h: i32,
    pub(super) shadow_scale_and_radius: Option<(f32, f32)>,
    pub(super) keep_topmost: bool,
    /// Stage minimum logical visual size restored immediately after applying the target bounds
    /// so full-panel windows never linger at the `38x38` capsule floor.
    pub(super) restore_min_visual_size: Option<(f32, f32)>,
}

/// Evaluates which halves of a deferred main-window effect task remain current under decoupled
/// geometry (`bounds_gen`) and focus/z-order (`focus_gen`) generation tokens.
pub(super) const fn evaluate_placement_task_steps(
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
pub(super) const fn needs_post_show_bounds_reconciliation(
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
pub(super) enum MainWindowShowAction {
    /// Raises and activates the window (`SetForegroundWindow` / `activateIgnoringOtherApps:`).
    Activate { keep_topmost: bool },
    /// Shows the panel for passive keyboard navigation without activating the app process.
    ShowPassiveKey { keep_topmost: bool },
    /// Shows and raises the window above external popups without stealing OS or key-window focus.
    ShowNoActivate { keep_topmost: bool },
    /// Updates topmost state without changing visibility or focus.
    TopmostOnly(bool),
}

/// Resolves the [`MainWindowShowAction`] for summoning the floating history panel in
/// [`cbx_shell_fsm::PanelFocusMode::PassiveOverlay`].
pub(super) fn passive_panel_show_action(
    keep_topmost: bool,
    from_hover: bool,
) -> MainWindowShowAction {
    if from_hover || static_capabilities().supports_passive_overlay_key_hook() {
        MainWindowShowAction::ShowNoActivate { keep_topmost }
    } else {
        MainWindowShowAction::ShowPassiveKey { keep_topmost }
    }
}

/// Defers OS main-window visual bounds, foreground activation, or non-activating topmost changes
/// outside active GPUI `App` borrows using decoupled `bounds_gen` and `focus_gen` tokens so
/// focus/topmost updates (`placement == None`) can never cancel an in-flight cold-start placement.
pub(super) fn schedule_main_window_placement(
    bounds_gen_cell: &Rc<Cell<u64>>,
    focus_gen_cell: &Rc<Cell<u64>>,
    placement: Option<MainWindowPlacement>,
    action: Option<MainWindowShowAction>,
    cx: &mut App,
) {
    let bounds_guard = placement.map(|_| bump_effect_gen(bounds_gen_cell));
    let focus_guard = action.map(|_| bump_effect_gen(focus_gen_cell));
    cx.spawn(async move |_| {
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
            platform.window_frame.remember_main_window();
            platform
                .window_frame
                .set_main_window_min_visual_size(CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH);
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
                Some(MainWindowShowAction::Activate { keep_topmost }) => {
                    platform
                        .window_frame
                        .bring_main_window_to_front(keep_topmost);
                }
                Some(MainWindowShowAction::ShowPassiveKey { keep_topmost }) => {
                    platform
                        .window_frame
                        .show_main_window_passive_key(keep_topmost);
                }
                Some(MainWindowShowAction::ShowNoActivate { keep_topmost }) => {
                    platform
                        .window_frame
                        .show_main_window_no_activate(keep_topmost);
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
            platform.window_frame.remember_main_window();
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
    })
    .detach();
}

/// Resolves the effective warm-standby grace period (seconds) before an ephemeral `--ui-worker`
/// hands standby duties back to the resident thin daemon and exits.
pub(super) fn effective_ephemeral_worker_warm_standby_secs() -> u64 {
    if let Ok(raw) = std::env::var("CLIPBOARDX_WORKER_WARM_STANDBY_SECS")
        && let Ok(parsed) = raw.trim().parse::<u64>()
    {
        return parsed.min(600);
    }
    static_capabilities().ephemeral_ui_worker_warm_standby_secs()
}

/// Returns `true` when an ephemeral `--ui-worker` may safely hand standby back to the resident
/// thin daemon and exit to reclaim 100% of GPU/font/allocator RAM back to the OS kernel.
pub(super) fn can_exit_ephemeral_ui_worker(shell: &ShellController, cx: &App) -> bool {
    let warm_secs = effective_ephemeral_worker_warm_standby_secs();
    let in_quiet_capsule_standby = !shell.main_window_hidden
        && shell
            .active_window
            .as_ref()
            .is_some_and(|(_, view)| view.read(cx).is_capsule_standby_for_reclaim());
    let has_active_download = matches!(
        shell.runtime.update_status(),
        crate::runtime::UpdateStatus::Downloading(_)
    ) || matches!(
        shell.runtime.ocr_download_status(),
        crate::runtime::OcrDownloadStatus::Downloading { .. }
    );
    let quiet_idle_secs = shell
        .quiet_idle_since
        .map_or(0, |since| since.elapsed().as_secs());
    let queue_snap = shell.runtime.paste_queue_snapshot();
    let has_active_paste_queue = queue_snap.is_active();
    cbx_shell_fsm::should_exit_ephemeral_ui_worker_on_standby(
        cbx_shell_fsm::EphemeralWorkerStandbyExitInput {
            is_ephemeral_ui_worker: shell.runtime.is_ephemeral_ui_worker(),
            warm_standby_secs: warm_secs,
            quiet_idle_secs,
            supports_native_standby_capsule: static_capabilities()
                .supports_native_standby_capsule(),
            idle_reclaim_tier: shell.idle_reclaim_tier,
            is_quiet_standby: shell.is_quiet_standby_for_reclaim(cx),
            main_window_exists: shell.active_window.is_some(),
            main_window_hidden: shell.main_window_hidden,
            in_quiet_capsule_standby,
            main_window_opening: shell.main_window_opening,
            has_pin_stickers: !shell.pin_stickers.is_empty(),
            has_color_loupe: shell.color_loupe_window.is_some() || shell.color_loupe_opening,
            has_active_modal_dialog: shell.runtime.has_active_modal_dialog(),
            has_active_download,
            has_in_flight_ocr: shell.runtime.has_in_flight_ocr(),
            has_in_flight_sync: shell.runtime.has_in_flight_sync(),
            has_native_drag: cbx_platform::is_native_drag_active(),
            has_ready_update: shell.runtime.has_ready_update(),
            has_active_paste_queue,
            has_active_external_editor: shell.runtime.has_active_external_editor(),
        },
    )
}

/// Coordinates a zero-flicker standby handoff with the parent thin daemon (displaying the native
/// zero-GPU mini-capsule at the exact previous visual bounds when docked) before quitting the
/// ephemeral UI worker process.
pub(super) fn handoff_and_exit_ephemeral_ui_worker(shell: &mut ShellController, cx: &mut App) {
    shell.runtime.flush_pending_config();
    if let Some(ipc) = shell.runtime.worker_ipc.as_ref() {
        let cfg = shell.runtime.snapshot_config();
        let caps = static_capabilities();
        let show_native_capsule = caps.supports_native_standby_capsule()
            && cfg.effective_blur_behavior(caps) == cbx_model::WindowBlurBehavior::DockRightCapsule;
        let capsule_bounds = if show_native_capsule {
            shell
                .runtime
                .platform
                .window_frame
                .main_window_visual_rect()
                .map(|(l, t, r, b)| (l, t, r.saturating_sub(l), b.saturating_sub(t)))
        } else {
            None
        };
        let is_dark = shell
            .active_window
            .as_ref()
            .map(|(_, view)| view.read(cx).active_theme_sig.theme_id.is_dark())
            .unwrap_or_else(|| matches!(cfg.theme_mode, cbx_model::ThemeMode::AlwaysDark));
        let queue_snap = shell.runtime.paste_queue_snapshot();
        let queue_remaining = queue_snap.total.saturating_sub(queue_snap.cursor);
        ipc.notify_paste_queue_changed(queue_remaining);
        let _ = ipc.prepare_standby_handoff(show_native_capsule, capsule_bounds, is_dark);
    }
    shell.shutdown_and_quit(cx);
}

/// Applies daemon-pushed IPC events inside an ephemeral `--ui-worker`, returning `true` if
/// local history/status chrome should refresh.
pub(super) fn handle_worker_ui_events(
    shell: &mut ShellController,
    updates: &[crate::runtime::UiEvent],
    cx: &mut App,
) -> bool {
    use crate::runtime::UiEvent;
    let mut state_changed = false;
    for ev in updates {
        match *ev {
            UiEvent::WorkerHistoryReload => {
                let _ = shell.runtime.engine.reload_from_storage_if_changed();
                shell.runtime.reclaim_storage_memory();
            }
            UiEvent::WorkerPausedChanged(paused) => {
                shell.runtime.sync_remote_paused_state(paused);
                state_changed = true;
            }
            UiEvent::WorkerIgnoreNextCopyChanged(armed) => {
                shell.runtime.sync_remote_ignore_next_copy(armed);
                state_changed = true;
            }
            UiEvent::WorkerVaultLocked => {
                let _ = shell.runtime.engine.lock_vault();
                shell.on_vault_locked_cleanup(cx);
                state_changed = true;
            }
            UiEvent::WorkerOpenSettings(tab) => {
                if let Some(t) = tab {
                    shell.show_settings_tab_inline(t, cx);
                } else {
                    shell.show_settings_inline(cx);
                }
            }
            UiEvent::WorkerTogglePanel => {
                let cfg = shell.runtime.snapshot_config();
                let visible = shell.is_full_panel_visible(cx);
                let outcome = shell
                    .runtime
                    .trigger_sm
                    .lock()
                    .map(|mut sm| {
                        crate::runtime::sync_trigger_visibility(&mut sm, visible);
                        sm.on_hotkey_pressed(cfg.hotkey_trigger_mode, std::time::Instant::now())
                    })
                    .unwrap_or(if visible {
                        cbx_platform::TriggerOutcome::Hide
                    } else {
                        cbx_platform::TriggerOutcome::Show
                    });
                match outcome {
                    cbx_platform::TriggerOutcome::Show => shell.show_panel(cx),
                    cbx_platform::TriggerOutcome::Hide => shell.dismiss_panel_explicitly(360, cx),
                    cbx_platform::TriggerOutcome::None => {}
                }
            }
            UiEvent::WorkerTogglePanelReleased => {
                let cfg = shell.runtime.snapshot_config();
                let outcome = shell
                    .runtime
                    .trigger_sm
                    .lock()
                    .map(|mut sm| {
                        sm.on_modifier_tick(
                            cfg.hotkey_trigger_mode,
                            false,
                            cfg.hold_threshold_ms,
                            std::time::Instant::now(),
                        )
                    })
                    .unwrap_or(cbx_platform::TriggerOutcome::None);
                if outcome == cbx_platform::TriggerOutcome::Hide {
                    shell.dismiss_panel_explicitly(360, cx);
                }
            }
            UiEvent::WorkerToggleCompact => {
                shell.close_hover_preview(cx);
                if let Some((handle, view)) = shell.active_window.as_ref().cloned() {
                    let _ = handle.update(cx, |_, window, cx| {
                        view.update(cx, |ws, cx| ws.toggle_compact_animated(window, cx));
                    });
                }
            }
            UiEvent::WorkerAdvancePasteQueue => {
                shell.trigger_advance_paste_queue(cx);
            }
            UiEvent::WorkerQueueClipCaptured(id) => {
                let _ = shell.runtime.engine.reload_from_storage_if_changed();
                if shell.runtime.enqueue_captured_clip_for_queue(id) {
                    state_changed = true;
                }
            }
            UiEvent::WorkerHotkeyIssueUpdated => {
                state_changed = true;
            }
            UiEvent::WorkerShowPanel => shell.show_panel(cx),
            _ => {}
        }
    }
    state_changed
}

/// Defers resident main-window native hiding outside active GPUI `App` borrows, falling back to
/// `window.remove_window()` only on compositors (such as native Wayland) where client-driven
/// unmap/remap is unsupported.
pub(super) fn schedule_main_window_hide(
    bounds_gen_cell: &Rc<Cell<u64>>,
    focus_gen_cell: &Rc<Cell<u64>>,
    weak_ctrl: Weak<RefCell<ShellController>>,
    fallback_handle: Option<AnyWindowHandle>,
    cx: &mut App,
) {
    let (guard_cell, token) = bump_effect_gen(bounds_gen_cell);
    let _ = bump_effect_gen(focus_gen_cell);
    cx.spawn(async move |cx| {
        if guard_cell.get() != token {
            return;
        }
        let platform = global_platform_bundle();
        if !platform.window_frame.set_main_window_visible(false) {
            cx.update(|cx| {
                if guard_cell.get() != token {
                    return;
                }
                if let Some(handle) = fallback_handle {
                    let _ = handle.update(cx, |_, window, _| {
                        window.remove_window();
                    });
                }
                if let Some(ctrl) = weak_ctrl.upgrade() {
                    let mut shell = ctrl.borrow_mut();
                    if shell.main_window_hidden {
                        shell.active_window = None;
                        shell.main_window_hidden = false;
                        shell.runtime.platform.window_frame.reset_main_window();
                    }
                }
            });
        }

        // On platforms with zero warm-standby grace (Linux), exit the ephemeral UI worker shortly
        // after panel dismissal so the kernel physically reclaims 100% of Vulkan/Mesa/Fontconfig
        // pages immediately. Platforms with warm-standby grace (macOS 20s) stay warm for instant
        // re-summoning and exit via `tick()` once the grace period elapses.
        let should_exit_immediately = effective_ephemeral_worker_warm_standby_secs() == 0
            && cx.update(|_| {
                weak_ctrl
                    .upgrade()
                    .is_some_and(|ctrl| ctrl.borrow().runtime.is_ephemeral_ui_worker())
            });
        if should_exit_immediately {
            cx.background_executor()
                .timer(Duration::from_millis(50))
                .await;
            if guard_cell.get() != token {
                return;
            }
            let exited = cx.update(|cx| {
                if let Some(ctrl) = weak_ctrl.upgrade() {
                    let mut shell = ctrl.borrow_mut();
                    if can_exit_ephemeral_ui_worker(&shell, cx) {
                        handoff_and_exit_ephemeral_ui_worker(&mut shell, cx);
                        return true;
                    }
                }
                false
            });
            if exited {
                return;
            }
        }

        // Give the compositor a short grace window after hiding before immediately dropping large
        // preview textures, SQLite pages, and reusable heap pages so hidden standby RAM plunges
        // without waiting 10 seconds for the light idle reclamation tier.
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        if guard_cell.get() != token {
            return;
        }
        cx.update(|cx| {
            if let Some(ctrl) = weak_ctrl.upgrade() {
                let mut shell = ctrl.borrow_mut();
                if shell.main_window_hidden || shell.active_window.is_none() {
                    shell.perform_light_idle_reclaim(cx);
                    shell.runtime.platform.system.trim_process_working_set();
                }
            }
        });
    })
    .detach();
}

/// Defers non-activating hover-preview popup positioning outside active GPUI `App` borrows.
pub(super) fn schedule_hover_popup_position(
    gen_cell: &Rc<Cell<u64>>,
    placement: HoverPopupPlacement,
    cx: &mut App,
) {
    let (guard_cell, token) = bump_effect_gen(gen_cell);
    cx.spawn(async move |_| {
        if guard_cell.get() == token {
            let _ = global_platform_bundle()
                .window_focus
                .position_hover_preview_popup(placement);
        }
    })
    .detach();
}

/// Defers hiding the pooled hover-preview popup window outside active GPUI `App` borrows.
pub(super) fn schedule_hover_popup_hide(gen_cell: &Rc<Cell<u64>>, cx: &mut App) {
    let (guard_cell, token) = bump_effect_gen(gen_cell);
    cx.spawn(async move |_| {
        if guard_cell.get() == token {
            global_platform_bundle()
                .window_focus
                .hide_hover_preview_popup();
        }
    })
    .detach();
}

/// Defers hover-preview popup foreground activation outside active GPUI `Context` borrows,
/// skipping activation if a newer show/hide generation superseded the request.
pub(super) fn schedule_hover_popup_activate(gen_cell: &Rc<Cell<u64>>, cx: &mut App) {
    let guard_cell = Rc::clone(gen_cell);
    let token = guard_cell.get();
    cx.spawn(async move |_| {
        if guard_cell.get() == token {
            global_platform_bundle()
                .window_focus
                .activate_hover_preview_popup();
        }
    })
    .detach();
}

/// Defers restoring keyboard focus from the hover-preview popup back to the main panel
/// outside active GPUI `Context` borrows.
pub(super) fn schedule_hover_popup_restore_main_focus(gen_cell: &Rc<Cell<u64>>, cx: &mut App) {
    let guard_cell = Rc::clone(gen_cell);
    let token = guard_cell.get();
    cx.spawn(async move |_| {
        if guard_cell.get() == token {
            global_platform_bundle()
                .window_focus
                .restore_main_window_focus_from_hover_preview();
        }
    })
    .detach();
}

/// Defers transient tray-menu popup positioning and topmost configuration outside active
/// GPUI `App` borrows.
pub(super) fn schedule_transient_tray_popup_config(
    anchor_x: i32,
    anchor_y: i32,
    phys_w: i32,
    phys_h: i32,
    phys_margin: i32,
    cx: &mut App,
) {
    cx.spawn(async move |_| {
        global_platform_bundle()
            .window_focus
            .configure_transient_popup_window(anchor_x, anchor_y, phys_w, phys_h, phys_margin);
    })
    .detach();
}

/// Defers floating desktop pin-sticker window chrome and topmost setup outside active GPUI borrows.
pub(super) fn schedule_pin_sticker_window_config(cx: &mut App) {
    cx.spawn(async move |_| {
        global_platform_bundle()
            .window_frame
            .configure_pin_sticker_window();
    })
    .detach();
}

/// Waits until `AppWorkspaceView::render` advances past `baseline_render` before revealing
/// an atomic freeze-curtain window resize.
pub(super) async fn wait_for_render_advance(
    this: &WeakEntity<AppWorkspaceView>,
    win_handle: AnyWindowHandle,
    geom_token: u64,
    baseline_render: u64,
    trigger_flush: bool,
    cx: &mut AsyncApp,
) -> bool {
    let platform = global_platform_bundle();
    if trigger_flush {
        platform.window_frame.flush_main_window_paint();
    }
    for attempt in 0..8 {
        let mut valid = false;
        let mut advanced = false;
        let _ = this.update(cx, |ws, _| {
            valid = ws.geom_gen == geom_token;
            advanced = ws.render_count != baseline_render;
        });
        if !valid {
            return false;
        }
        if advanced {
            return true;
        }
        let _ = win_handle.update(cx, |_, window, _| {
            window.refresh();
        });
        if attempt > 0 && trigger_flush {
            platform.window_frame.flush_main_window_paint();
        }
        cx.background_executor()
            .timer(Duration::from_millis(8))
            .await;
    }
    let mut valid = false;
    let _ = this.update(cx, |ws, _| {
        valid = ws.geom_gen == geom_token;
    });
    valid
}

/// Parameters for non-reentrant physical panel placement and post-resize render synchronization.
pub(super) struct PanelPlaceSpec {
    pub(super) geom_token: u64,
    pub(super) baseline_render: u64,
    pub(super) scale: f32,
    pub(super) exact_origin: Option<(i32, i32)>,
    pub(super) fallback_origin: Option<(i32, i32)>,
    pub(super) phys_size: (i32, i32),
    pub(super) logical_size: (f32, f32),
    pub(super) edge_margin_phys: i32,
}

/// Synchronizes native custom shadow margins, places or clamps the physical panel window, and
/// awaits one GPUI render pass before lifting an active atomic freeze curtain.
pub(super) async fn place_panel_and_wait(
    this: &WeakEntity<AppWorkspaceView>,
    win_handle: AnyWindowHandle,
    platform: &PlatformBundle,
    spec: PanelPlaceSpec,
    cx: &mut AsyncApp,
) -> bool {
    platform
        .window_frame
        .set_main_window_min_visual_size(CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH);
    sync_native_shadow_region_scaled(spec.scale, LayoutSpec::WINDOW_RADIUS);
    let placed = if let Some((tx, ty)) = spec.exact_origin {
        platform.window_frame.apply_main_window_visual_bounds(
            tx,
            ty,
            spec.phys_size.0,
            spec.phys_size.1,
            None,
        )
    } else {
        platform
            .window_frame
            .resize_main_window_clamped(
                spec.phys_size.0,
                spec.phys_size.1,
                spec.fallback_origin,
                spec.edge_margin_phys,
            )
            .is_some()
    };
    if placed {
        if !wait_for_render_advance(
            this,
            win_handle,
            spec.geom_token,
            spec.baseline_render,
            true,
            cx,
        )
        .await
        {
            return false;
        }
    } else {
        let _ = win_handle.update(cx, |_, window, _| {
            resize_visual_window(window, spec.logical_size.0, spec.logical_size.1);
        });
    }
    true
}

impl AppWorkspaceView {
    /// Finalizes `MorphCompletion::ShrinkToPanel` via an atomic freeze-curtain handoff once the
    /// pure-GPU morph reaches its target slim or custom-dual width.
    pub(super) fn finish_shrink_to_panel(
        &mut self,
        morph: ShellMorphAnim,
        target_origin: Option<(i32, i32)>,
        target_size: (f32, f32),
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) {
        let (target_width, target_height) = target_size;
        self.geom_gen = self.geom_gen.wrapping_add(1);
        let geom_token = self.geom_gen;
        self.pending_stage_transition = true;
        self.locked_shell_rect = Some((morph.to_x, morph.to_y, target_width, target_height));
        self.locked_shell_hide_content = false;
        let pre_handoff_render = self.render_count;
        let scale = window.scale_factor();
        let win_handle = window.window_handle();
        let phys_w = (target_width * scale).round() as i32;
        let phys_h = (target_height * scale).round() as i32;
        let edge_margin_phys = (DOCK_MARGIN_LOGICAL * scale).round() as i32;
        let needs_curtain = morph.to_x.abs() > 0.5 || morph.to_y.abs() > 0.5;
        let platform = Arc::clone(&self.runtime.platform);

        let uses_atomic_curtain = static_capabilities().atomic_window_transition;
        self.window_geom_task = Some(cx.spawn(async move |this, cx| {
            if uses_atomic_curtain
                && !wait_for_render_advance(
                    &this,
                    win_handle,
                    geom_token,
                    pre_handoff_render,
                    false,
                    cx,
                )
                .await
            {
                return;
            }
            let transition_guard = if needs_curtain {
                target_origin.map(|(tx, ty)| {
                    platform.enter_atomic_window_transition(tx, ty, phys_w, phys_h, true)
                })
            } else {
                None
            };
            let has_active_curtain = transition_guard.as_ref().is_some_and(|g| g.is_active());
            let mut post_resize_baseline = 0u64;
            let mut still_valid = false;
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |ws, cx| {
                    if ws.geom_gen != geom_token {
                        return;
                    }
                    still_valid = true;
                    ws.locked_shell_rect = None;
                    ws.locked_shell_hide_content = false;
                    post_resize_baseline = ws.render_count;
                    cx.notify();
                });
                if has_active_curtain {
                    window.refresh();
                }
            });
            if !still_valid {
                return;
            }
            if !place_panel_and_wait(
                &this,
                win_handle,
                platform.as_ref(),
                PanelPlaceSpec {
                    geom_token,
                    baseline_render: post_resize_baseline,
                    scale,
                    exact_origin: target_origin,
                    fallback_origin: None,
                    phys_size: (phys_w, phys_h),
                    logical_size: (target_width, target_height),
                    edge_margin_phys,
                },
                cx,
            )
            .await
            {
                return;
            }
            if let Some(guard) = transition_guard {
                guard.finish_after_paint();
            }
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |ws, cx| {
                    if ws.geom_gen == geom_token {
                        ws.pending_stage_transition = false;
                        ws.schedule_animation_frame(window, cx);
                        cx.notify();
                    }
                });
                window.refresh();
            });
        }));
    }

    /// Schedules a work-area clamped main window resize outside active GPUI borrows.
    pub(super) fn schedule_clamped_resize(
        &mut self,
        visual_w: f32,
        visual_h: f32,
        preferred_origin: Option<(i32, i32)>,
        record_settings_origin: bool,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) {
        let geom_token = self.cancel_pending_geometry();
        self.last_synced_min_visual_size = (0.0, 0.0);
        let scale = window.scale_factor();
        let win_handle = window.window_handle();
        let phys_w = (visual_w * scale).round() as i32;
        let phys_h = (visual_h * scale).round() as i32;
        let phys_margin = (DOCK_MARGIN_LOGICAL * scale).round() as i32;
        let platform = Arc::clone(&self.runtime.platform);
        self.window_geom_task = Some(cx.spawn(async move |this, cx| {
            let still_valid = this
                .read_with(cx, |ws, _| ws.geom_gen == geom_token)
                .unwrap_or(false);
            if !still_valid {
                return;
            }
            platform
                .window_frame
                .set_main_window_min_visual_size(CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH);
            sync_native_shadow_region_scaled(scale, LayoutSpec::WINDOW_RADIUS);
            let settled = platform.window_frame.resize_main_window_clamped(
                phys_w,
                phys_h,
                preferred_origin,
                phys_margin,
            );
            if settled.is_none() {
                let _ = win_handle.update(cx, |_, window, _| {
                    resize_visual_window(window, visual_w, visual_h);
                });
            }
            if record_settings_origin {
                let _ = this.update(cx, |ws, _| {
                    if ws.geom_gen == geom_token {
                        ws.settings_settled_origin = settled;
                    }
                });
            }
        }));
    }

    /// Executes an atomic freeze-curtain native window expansion from slim width to dual width
    /// for either `HistoryDual` or `Settings`, preventing any one-frame right-edge flash.
    pub(super) fn spawn_atomic_drawer_expand(
        &mut self,
        geom_token: u64,
        cur_h: f32,
        target: AtomicDrawerExpandTarget,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) {
        let dual_w = self.dual_width();
        let slim_w = self.slim_width();
        let scale = window.scale_factor().max(0.5);
        let win_handle = window.window_handle();
        let platform = Arc::clone(&self.runtime.platform);
        let (pre_origin, phys_start_w, phys_start_h, start_w) =
            Self::current_physical_visual_metrics(window, slim_w, cur_h, scale);
        match target {
            AtomicDrawerExpandTarget::HistoryDual { .. } => {
                self.pre_expand_origin = pre_origin;
                self.expanded_settled_origin = None;
            }
            AtomicDrawerExpandTarget::Settings => {
                self.pre_settings_origin = pre_origin;
                self.settings_settled_origin = None;
            }
        }
        let phys_w = (dual_w * scale).round() as i32;
        let phys_h = (cur_h * scale).round() as i32;
        let edge_margin_phys = (DOCK_MARGIN_LOGICAL * scale).round() as i32;
        let work_area = platform.display.main_window_monitor_work_area();
        let predicted = pre_origin
            .map(|orig| {
                compute_drawer_expand_origin(
                    orig,
                    phys_start_w,
                    phys_w,
                    phys_start_h,
                    work_area,
                    edge_margin_phys,
                )
            })
            .or_else(|| {
                platform.window_frame.predict_clamped_visual_origin(
                    phys_w,
                    phys_h,
                    pre_origin,
                    edge_margin_phys,
                )
            });
        let (raw_from_x, origin_shifted) = match (pre_origin, predicted) {
            (Some((px_x, px_y)), Some((sx, sy))) => (
                (px_x - sx) as f32 / scale,
                (px_x - sx).abs() > 1 || (px_y - sy).abs() > 1,
            ),
            _ => (0.0, false),
        };
        let from_x = raw_from_x.clamp(0.0, (dual_w - start_w).max(0.0));
        let needs_curtain = origin_shifted || from_x.abs() > 0.5;

        self.window_geom_task = Some(cx.spawn(async move |this, cx| {
            let still_valid = this
                .read_with(cx, |ws, _| ws.geom_gen == geom_token)
                .unwrap_or(false);
            if !still_valid {
                return;
            }
            let transition_guard = if needs_curtain {
                pre_origin.map(|(px_x, px_y)| {
                    platform.enter_atomic_window_transition(
                        px_x,
                        px_y,
                        phys_start_w,
                        phys_start_h,
                        false,
                    )
                })
            } else {
                None
            };
            let hold_at_start = transition_guard.as_ref().is_some_and(|g| g.is_active());
            let mut post_resize_baseline = 0u64;

            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |ws, cx| {
                    if ws.geom_gen != geom_token {
                        return;
                    }
                    ws.locked_shell_rect = None;
                    ws.locked_shell_hide_content = false;
                    let clamped_slim_w = start_w.min(dual_w);
                    let r = LayoutSpec::WINDOW_RADIUS;
                    let now = Instant::now();
                    match target {
                        AtomicDrawerExpandTarget::Settings => {
                            ws.page = ActivePage::Settings;
                            ws.settings_settled_origin = predicted;
                            ws.shell_morph = Some(
                                ShellMorphAnim::new(
                                    (from_x, 0.0, clamped_slim_w, cur_h, r),
                                    (0.0, 0.0, dual_w, cur_h, r),
                                    (dual_w, cur_h),
                                    now,
                                    MotionSpec::DRAWER_EXPAND_MS,
                                )
                                .with_fade(true)
                                .with_hold(hold_at_start)
                                .with_spring(SpringState::new(0.0, 1.0, SpringConfig::drawer())),
                            );
                        }
                        AtomicDrawerExpandTarget::HistoryDual { animate } => {
                            ws.expanded_settled_origin = predicted;
                            ws.history.update(cx, |h, cx| {
                                h.apply_slim_mode(false, window, cx);
                                let vis = animate.then_some(DrawerTransitionVisual {
                                    open: 0.0,
                                    current_w: clamped_slim_w,
                                    slim_w: clamped_slim_w,
                                    dual_w,
                                });
                                h.set_drawer_transition(vis, cx);
                            });
                            if animate {
                                ws.shell_morph = Some(
                                    ShellMorphAnim::new(
                                        (from_x, 0.0, clamped_slim_w, cur_h, r),
                                        (0.0, 0.0, dual_w, cur_h, r),
                                        (dual_w, cur_h),
                                        now,
                                        MotionSpec::DRAWER_EXPAND_MS,
                                    )
                                    .with_drawer(FluidDrawerSpec {
                                        from_open: 0.0,
                                        to_open: 1.0,
                                        slim_w: clamped_slim_w,
                                        dual_w,
                                    })
                                    .with_hold(hold_at_start)
                                    .with_spring(
                                        SpringState::new(0.0, 1.0, SpringConfig::drawer()),
                                    ),
                                );
                            }
                        }
                    }
                    post_resize_baseline = ws.render_count;
                    cx.notify();
                });
                if hold_at_start {
                    window.refresh();
                }
            });

            if !place_panel_and_wait(
                &this,
                win_handle,
                platform.as_ref(),
                PanelPlaceSpec {
                    geom_token,
                    baseline_render: post_resize_baseline,
                    scale,
                    exact_origin: predicted,
                    fallback_origin: pre_origin,
                    phys_size: (phys_w, phys_h),
                    logical_size: (dual_w, cur_h),
                    edge_margin_phys,
                },
                cx,
            )
            .await
            {
                return;
            }
            if let Some(guard) = transition_guard {
                guard.finish_after_paint();
            }
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |ws, cx| {
                    if ws.geom_gen != geom_token {
                        return;
                    }
                    if let Some(morph) = ws.shell_morph.as_mut() {
                        let release_at = Instant::now();
                        morph.hold_at_start = false;
                        morph.started_at = release_at;
                        morph.last_step_at = release_at;
                    }
                    ws.schedule_animation_frame(window, cx);
                    cx.notify();
                });
                window.refresh();
            });
        }));
    }
}

/// Non-reentrant shell pointer bridge forwarding borderless blind-drag gestures into the
/// process-wide `WindowInputArbiter` and coalescing OS window moves via generation tokens.
#[derive(Clone, Default)]
pub(super) struct BlindDragTracker {
    move_gen: Rc<Cell<u64>>,
}

impl BlindDragTracker {
    pub(super) fn new() -> Self {
        Self {
            move_gen: Rc::new(Cell::new(0)),
        }
    }

    pub(super) fn move_gen(&self) -> &Rc<Cell<u64>> {
        &self.move_gen
    }

    pub(super) fn on_mouse_down(&mut self, position: Point<Pixels>, scale_factor: f32) {
        let platform = global_platform_bundle();
        arm_shell_blind_drag(BlindDragOrigin {
            window_x: f32::from(position.x),
            window_y: f32::from(position.y),
            screen_cursor: platform.display.cursor_screen_pos(),
            visual_origin: platform.window_frame.main_window_visual_origin(),
            scale_factor,
        });
    }

    /// Completes the current pointer press/drag cycle and returns `true` if the window moved.
    pub(super) fn on_mouse_up(&mut self) -> bool {
        finish_shell_blind_drag()
    }

    pub(super) fn on_mouse_move(
        &mut self,
        ev: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let left_pressed = ev.pressed_button == Some(MouseButton::Left);
        let screen_cursor = global_platform_bundle().display.cursor_screen_pos();
        let decision = evaluate_shell_blind_drag_move(
            left_pressed,
            f32::from(ev.position.x),
            f32::from(ev.position.y),
            screen_cursor,
        );
        match decision {
            BlindDragMoveDecision::Idle => false,
            BlindDragMoveDecision::MoveVisualTo { x, y } => {
                let (guard_cell, token) = bump_effect_gen(&self.move_gen);
                cx.spawn(async move |_| {
                    if guard_cell.get() == token {
                        let _ = global_platform_bundle()
                            .window_frame
                            .move_main_window_visual_to(x, y);
                    }
                })
                .detach();
                true
            }
            BlindDragMoveDecision::StartNativeDrag => {
                if uses_toolkit_window_move_for_blind_drag() {
                    window.start_window_move();
                } else {
                    let (guard_cell, token) = bump_effect_gen(&self.move_gen);
                    cx.spawn(async move |_| {
                        if guard_cell.get() == token {
                            global_platform_bundle()
                                .window_frame
                                .begin_native_window_drag();
                        }
                    })
                    .detach();
                }
                true
            }
        }
    }
}

#[cfg(test)]
#[path = "effect_executor_tests.rs"]
mod tests;
