//! Non-reentrant native window effect executor, toolkit geometry bridges, custom shadow
//! synchronization, and borderless blind-drag tracking.
//!
//! Every native window placement, z-order, activation, and popup positioning call that could
//! synchronously trigger OS window messages is deferred via `cx.spawn` outside active GPUI
//! `App` / `Context` borrows and guarded by monotonic generation tokens so stale async tasks
//! never overwrite newer state.

#[path = "effect_blind_drag.rs"]
mod effect_blind_drag;

pub(super) use effect_blind_drag::BlindDragTracker;
#[path = "effect_main_window.rs"]
mod effect_main_window;
pub(super) use effect_main_window::{
    MainWindowPlacement, MainWindowShowAction, PlacementSettled, passive_panel_show_action,
    schedule_main_window_placement, sync_passive_overlay_for_summon,
};
#[cfg(test)]
use effect_main_window::{evaluate_placement_task_steps, needs_post_show_bounds_reconciliation};

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cbx_domain::{HoverPopupPlacement, LayoutSpec, WindowPopupPosition, WindowRole};
use cbx_platform_shared::NativeWindowHandle;
use cbx_shell_fsm::{
    DOCK_MARGIN_LOGICAL, LogicalRect, ResolvedPopupPlacement, TargetMonitorInput,
    compute_drawer_expand_origin, compute_logical_hover_popup_rect, estimate_display_scale_factor,
    resolve_popup_physical_placement,
};
use cbx_ui_primitives::{MotionSpec, SpringConfig, SpringState};
use gpui_kit::{
    AnyWindowHandle, App, AsyncApp, Bounds, Context, Pixels, WeakEntity, Window, point, px, size,
};

use crate::capsule::CAPSULE_IDLE_WIDTH;
use crate::focus_controller::capture_caret_context;
use crate::layout_transition::{AtomicDrawerExpandTarget, FluidDrawerSpec, ShellMorphAnim};
use crate::{ActivePage, AppWorkspaceView, FloatingStage, ShellController, USER_RESIZE_ARMED};
use cbx_ui_core::platform_bridge::{
    PlatformBundle, global_platform_bundle, hover_popup_shadow_margin, window_shadow_margin,
};
use cbx_ui_history::DrawerTransitionVisual;

/// Returns `true` whenever the user is interactively resizing (or in a Win32 OS size/move modal
/// loop on) the main floating panel. Every blur-collapse, hover-leave timer, and capsule morph
/// entry point checks this invariant so resizing can never collapse the panel into a stretched
/// oversized capsule.
pub(crate) fn is_main_window_user_resizing() -> bool {
    USER_RESIZE_ARMED.load(std::sync::atomic::Ordering::Acquire)
        || cbx_platform_shared::global_window_chrome().is_main_os_size_move_active()
}

/// Pure render-time invariant detecting a torn state where `stage == MiniCapsuleIdle` while the
/// window still holds a full-panel footprint (`> 160px`) outside any active morph or locked-shell
/// transition, preventing a stretched full-window white oval capsule from ever being drawn.
/// `pending_stage_transition` also covers a silent capsule restore whose native capsule bounds
/// are still queued: the window legitimately keeps its old footprint until that placement runs.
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

/// Returns `true` when `follow_cursor_monitor` is enabled and the OS mouse pointer currently rests
/// on a different monitor work area than the resident main panel or docked mini-capsule.
pub(super) fn is_cross_monitor_cursor_summon(
    platform: &PlatformBundle,
    follow_cursor_monitor: bool,
) -> bool {
    if !follow_cursor_monitor {
        return false;
    }
    let Some(cursor_work) = platform.display.cursor_monitor_work_area() else {
        return false;
    };
    platform
        .display
        .main_window_monitor_work_area()
        .is_some_and(|win_work| win_work != cursor_work)
}

/// Returns `true` when the full panel is visible on the target summon monitor, returning `false`
/// when `follow_cursor_monitor` should relocate an already-visible panel to the cursor's display
/// instead of toggling it hidden.
pub(super) fn is_panel_visible_on_target_monitor(
    shell: &ShellController,
    follow_cursor_monitor: bool,
    cx: &App,
) -> bool {
    shell.is_full_panel_visible(cx)
        && !is_cross_monitor_cursor_summon(shell.ports.platform.as_ref(), follow_cursor_monitor)
}

/// Builds a [`MainWindowPlacement`] from a converged [`ResolvedPopupPlacement`].
/// Resolves target-monitor-first physical placement and migrates `view`'s capsule placement
/// whenever the target monitor differs from the resident main window's current monitor.
#[expect(
    clippy::too_many_arguments,
    reason = "delegates to resolve_panel_placement_with_platform while migrating workspace capsule placement across displays"
)]
pub(super) fn resolve_and_sync_panel_placement(
    platform: &PlatformBundle,
    view: &gpui_kit::Entity<AppWorkspaceView>,
    mode: WindowPopupPosition,
    follow_cursor_monitor: bool,
    remembered_origin: Option<(i32, i32)>,
    desired_logical_w: f32,
    desired_logical_h: f32,
    cursor_override: Option<(i32, i32)>,
    fallback_scale: f32,
    primary_logical_size: Option<(f32, f32)>,
    cx: &mut App,
) -> ResolvedPopupPlacement {
    let (placement, prev_win_work) = resolve_panel_placement_with_platform(
        platform,
        mode,
        follow_cursor_monitor,
        remembered_origin,
        desired_logical_w,
        desired_logical_h,
        cursor_override,
        fallback_scale,
        primary_logical_size,
    );
    if let Some(dst_work) = placement.target_work_area
        && Some(dst_work) != prev_win_work
    {
        view.update(cx, |ws, _| {
            let _ = ws.migrate_capsule_to_monitor(prev_win_work, dst_work, placement.scale);
        });
    }
    placement
}

/// Resolves target-monitor-first physical placement across heterogeneous mixed-DPI monitors for
/// every main-panel invocation path (cold open, hidden resident reuse, and cross-monitor capsule summon).
#[expect(
    clippy::too_many_arguments,
    reason = "popup placement unifies OS display queries, popup mode, cursor-monitor policy, persisted origin, desired logical dimensions, cursor override, and toolkit fallback metrics"
)]
pub(super) fn resolve_panel_placement_with_platform(
    platform: &PlatformBundle,
    mode: WindowPopupPosition,
    follow_cursor_monitor: bool,
    remembered_origin: Option<(i32, i32)>,
    desired_logical_w: f32,
    desired_logical_h: f32,
    cursor_override: Option<(i32, i32)>,
    fallback_scale: f32,
    primary_logical_size: Option<(f32, f32)>,
) -> (ResolvedPopupPlacement, Option<cbx_domain::ScreenRect>) {
    let cursor_pos = cursor_override.or_else(|| platform.display.cursor_screen_pos());
    let work = platform.display.popup_work_areas(cursor_pos);
    let (caret_rect, caret_work) = capture_caret_context(platform, mode);

    let placement = resolve_popup_physical_placement(
        TargetMonitorInput {
            mode,
            follow_cursor_monitor: cursor_override.is_some() || follow_cursor_monitor,
            cursor_pos,
            cursor_work_area: work.cursor,
            caret_rect,
            caret_work_area: caret_work,
            remembered_origin,
            fallback_work_area: work.main,
            all_work_areas: &work.all,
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
    );
    (placement, work.main)
}

/// Pre-computes logical `Bounds<Pixels>` for opening the custom tray context menu directly
/// beside the tray anchor `(anchor_x, anchor_y)`, respecting `ui_scale`.
pub(super) fn compute_initial_tray_menu_bounds(
    anchor_x: i32,
    anchor_y: i32,
    work_area: Option<(i32, i32, i32, i32)>,
    scale: f32,
    ui_scale: f32,
) -> Option<Bounds<Pixels>> {
    cbx_shell_fsm::compute_initial_tray_menu_logical_rect_scaled(
        anchor_x,
        anchor_y,
        work_area,
        scale,
        window_shadow_margin(),
        ui_scale,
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

/// Synchronizes the native custom shadow hit-test region and Wayland client corner radii for
/// `window` at `visual_radius`.
pub(super) fn sync_native_shadow_region(window: &mut Window, visual_radius: f32) {
    window.set_client_inset(gpui_kit::px(0.0));
    window.set_client_corner_radii(gpui_kit::Corners::all(gpui_kit::px(visual_radius.max(0.0))));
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
        .set_main_window_visual_scale(safe_scale);
    global_platform_bundle()
        .window_frame
        .configure_custom_shadow_window(
            (logical_margin * safe_scale).round() as i32,
            (visual_radius * safe_scale).round() as i32,
        );
    let chrome = cbx_platform_shared::global_window_chrome();
    chrome.record_main_chrome_logical(logical_margin, visual_radius);
    let resize_slop = if visual_radius <= cbx_domain::LayoutSpec::WINDOW_RADIUS + 0.5 {
        cbx_platform_shared::compute_resize_handle_layout(logical_margin).outer_hit_slop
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

fn hide_confirmation_is_current(request: u64, current: u64, hidden: bool) -> bool {
    request == current && hidden
}

/// Defers resident main-window native hiding outside active GPUI `App` borrows, falling back to
/// `window.remove_window()` only on compositors (such as native Wayland) where client-driven
/// unmap/remap is unsupported.
pub(super) fn schedule_main_window_hide(
    bounds_gen_cell: &Rc<Cell<u64>>,
    focus_gen_cell: &Rc<Cell<u64>>,
    platform: Arc<PlatformBundle>,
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
        let confirmation = platform.window_frame.request_managed_hide();
        if confirmation.is_none() && !platform.window_frame.set_main_window_visible(false) {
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
                        shell.unbind_main_window_handle();
                    }
                }
            });
        }

        // Bound a refused hide without blocking the UI thread or polling the compositor.
        let mut grace_ms = 200;
        if let Some(confirm) = confirmation {
            cx.background_executor()
                .timer(Duration::from_millis(16))
                .await;
            let hidden = weak_ctrl
                .upgrade()
                .is_some_and(|ctrl| ctrl.borrow().main_window_hidden);
            if !hide_confirmation_is_current(token, guard_cell.get(), hidden) {
                return;
            }
            confirm();
            grace_ms -= 16;
        }
        cx.background_executor()
            .timer(Duration::from_millis(grace_ms))
            .await;
        if guard_cell.get() != token {
            return;
        }
        cx.update(|cx| {
            if let Some(ctrl) = weak_ctrl.upgrade() {
                let mut shell = ctrl.borrow_mut();
                if shell.main_window_hidden || shell.active_window.is_none() {
                    shell.perform_light_idle_reclaim(cx);
                    shell.ports.platform.system.trim_allocator_caches();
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

/// Defers explicit floating desktop pin-sticker role binding and topmost setup outside active GPUI borrows.
pub(super) fn schedule_pin_sticker_window_bind(
    native_handle: Option<NativeWindowHandle>,
    cx: &mut App,
) {
    let Some(handle) = native_handle else {
        return;
    };
    cx.spawn(async move |_| {
        global_platform_bundle()
            .window_frame
            .bind_window_role(WindowRole::PinSticker, handle);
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
        self.geom_gen = Self::next_geometry_generation();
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
        let platform = Arc::clone(&self.platform);

        let uses_atomic_curtain = self.panel_policy.uses_atomic_transition();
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
            let transition_guard = if uses_atomic_curtain && needs_curtain {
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
        let platform = Arc::clone(&self.platform);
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
        let platform = Arc::clone(&self.platform);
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
        let needs_curtain =
            self.panel_policy.uses_atomic_transition() && (origin_shifted || from_x.abs() > 0.5);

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
                            ws.update_history(cx, |h, cx| {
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

#[cfg(test)]
#[path = "effect_executor_tests.rs"]
mod tests;
