//! Zero-reflow atomic freeze-curtain morph transitions between the floating liquid-glass
//! mini-capsule, the floating history panel, and the inline Settings center.

use std::sync::Arc;
use std::time::{Duration, Instant};

use cbx_model::{AppConfig, CapsuleExpandTrigger, LayoutSpec, SettingsTab, WindowPopupPosition};
use cbx_shell_fsm::{
    DOCK_MARGIN_LOGICAL, HoverExpandLockState, HoverExpandedCollapseInput, ScreenRect,
    SearchFocusTrigger, compute_capsule_collapse_plan, compute_panel_bounds_from_capsule,
    compute_resting_capsule_bounds, compute_slim_collapse_target,
    should_collapse_hover_expanded_panel, should_promote_hover_expanded_to_focused,
};
use cbx_ui_primitives::{
    MotionSpec, SpringConfig, SpringState, is_blind_dragging, request_active_input_promotion,
};
use gpui_kit::{App, Context, Window};

use crate::platform_bridge::{static_capabilities, window_shadow_margin};
use crate::shell::capsule::{CAPSULE_IDLE_HEIGHT, CAPSULE_IDLE_WIDTH};
use crate::shell::effect_executor::{
    MainWindowPlacement, resize_visual_window, resolve_panel_placement_with_platform,
    sync_native_shadow_region, sync_native_shadow_region_scaled, wait_for_render_advance,
};
use crate::shell::layout_transition::{AtomicDrawerExpandTarget, MorphCompletion, ShellMorphAnim};
use crate::shell::{
    ActivePage, AppWorkspaceView, CAPSULE_DOCK_MARGIN_LOGICAL, CAPSULE_IDLE_RADIUS,
    CAPSULE_OVERHANG_ALLOWANCE_LOGICAL, FloatingStage, SettingsOpenTarget,
};

/// Predicts whether `cursor` lies within the physical capsule rectangle defined by
/// `(origin, phys_w, phys_h)` so hover suppression is accurate before the OS window shrinks.
pub(super) fn is_point_in_physical_rect(
    cursor: Option<(i32, i32)>,
    origin: Option<(i32, i32)>,
    phys_w: i32,
    phys_h: i32,
) -> bool {
    if phys_w <= 0 || phys_h <= 0 {
        return false;
    }
    let (Some((cx_px, cy_px)), Some((ox, oy))) = (cursor, origin) else {
        return false;
    };
    cx_px >= ox
        && cx_px <= ox.saturating_add(phys_w)
        && cy_px >= oy
        && cy_px <= oy.saturating_add(phys_h)
}

/// Synchronous pre-shrink shell state held during the final `on_next_frame -> render` pass
/// before the async OS window shrink executes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PreResizeCapsuleHandoff {
    pub(super) stage: FloatingStage,
    pub(super) locked_shell_rect: Option<(f32, f32, f32, f32)>,
    pub(super) hide_content: bool,
}

/// Evaluates whether the synchronous `finish_shrink_to_capsule_idle` handoff frame (rendered on
/// the still-oversized panel window right after `on_next_frame`) stays safely locked to the target
/// capsule box instead of switching to full-window `.size_full()` stretching.
pub(super) const fn pre_resize_capsule_handoff_state(
    morph_to: (f32, f32, f32, f32),
) -> PreResizeCapsuleHandoff {
    PreResizeCapsuleHandoff {
        stage: FloatingStage::FullPanel,
        locked_shell_rect: Some(morph_to),
        hide_content: true,
    }
}

impl AppWorkspaceView {
    /// Snapshots the active lock conditions deciding whether a hover-expanded panel should
    /// promote into a user-locked focused panel or remain eligible for pointer-leave collapse.
    pub(super) fn hover_expand_lock_state(
        &self,
        window: &Window,
        cx: &App,
    ) -> HoverExpandLockState {
        let history = self.history.read(cx);
        HoverExpandLockState {
            hover_expanded: self.hover_expanded_panel,
            search_focused: history.is_search_focused(window, cx),
            editing_inline: history.is_editing_inline(),
            on_settings: self.is_on_settings(),
            window_pinned: self.window_pinned,
        }
    }

    /// Updates hover dwell timers and drives configurable pointer-leave collapse delays
    /// (`capsule_collapse_delay_ms`) and hover-triggered panel expansion.
    pub fn tick_capsule_hover(
        &mut self,
        now: Instant,
        effective_over: Option<bool>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if is_blind_dragging() || crate::shell::is_main_window_user_resizing() {
            return false;
        }
        let mut left_window = false;
        if let Some(over) = effective_over
            && self.is_pointer_over != over
        {
            self.is_pointer_over = over;
            if over {
                self.capsule_collapse_task = None;
                if !self.suppress_hover_until_leave {
                    self.hover_entered_at = Some(now);
                    self.hover_left_at = None;
                    if self.stage == FloatingStage::MiniCapsuleIdle
                        && !self.pending_stage_transition
                    {
                        self.capsule_hover_pop_start = Some(now);
                        self.capsule_scale_spring = None;
                        self.schedule_animation_frame(window, cx);
                    } else if self.stage == FloatingStage::FullPanel
                        && self.capsule_expand_trigger == CapsuleExpandTrigger::Hover
                        && self.shell_morph.is_some_and(|m| m.is_closing_to_idle())
                    {
                        self.restore_full_panel(true, true, window, cx);
                    }
                }
            } else {
                left_window = true;
                self.suppress_hover_until_leave = false;
                self.hover_left_at = Some(now);
                self.hover_entered_at = None;
                if self.stage == FloatingStage::MiniCapsuleIdle {
                    self.capsule_hover_pop_start = None;
                }
            }
            cx.notify();
        }

        if self.pending_stage_transition {
            return left_window;
        }

        let collapse_delay =
            Duration::from_millis(self.runtime.snapshot_config().capsule_collapse_delay_ms);

        match self.stage {
            FloatingStage::MiniCapsuleIdle => {
                if self.capsule_expand_trigger == CapsuleExpandTrigger::Hover
                    && self.is_pointer_over
                    && !self.suppress_hover_until_leave
                    && let Some(entered) = self.hover_entered_at
                    && now.duration_since(entered)
                        >= Duration::from_millis(MotionSpec::CAPSULE_HOVER_OPEN_MS)
                {
                    self.restore_full_panel(true, true, window, cx);
                }
            }
            FloatingStage::FullPanel => {
                let already_closing = self.shell_morph.is_some_and(|m| m.is_closing_to_idle());
                let lock = self.hover_expand_lock_state(window, cx);
                if should_promote_hover_expanded_to_focused(lock) {
                    self.hover_expanded_panel = false;
                    self.is_focused = true;
                } else if should_collapse_hover_expanded_panel(HoverExpandedCollapseInput {
                    lock,
                    already_closing,
                    pointer_over_any_surface: self.is_pointer_over,
                    elapsed_since_leave: self
                        .hover_left_at
                        .map(|left| now.saturating_duration_since(left)),
                    collapse_delay,
                }) {
                    self.enter_mini_capsule_idle(window, cx);
                }
            }
        }
        left_window
    }

    /// Smoothly morphs the active floating panel directly into the floating liquid-glass
    /// mini-capsule (`38x58` vertical or `58x38` top-docked horizontal).
    pub fn enter_mini_capsule_idle(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if crate::shell::is_main_window_user_resizing() {
            return;
        }
        if self.stage == FloatingStage::MiniCapsuleIdle {
            if self.pending_stage_transition
                || self.window_geom_task.is_some()
                || self.shell_morph.is_some()
            {
                let _ = self.prepare_silent_capsule_restore(None, window, cx);
            }
            return;
        }
        if self.shell_morph.is_some_and(|m| m.is_closing_to_idle()) {
            return;
        }
        self.commit_user_resize_if_armed(window, cx);
        self.is_focused = false;
        self.hover_entered_at = None;
        self.hover_left_at = None;
        self.suppress_hover_until_leave = self.is_pointer_over;
        self.capsule_hover_pop_start = None;
        self.runtime
            .platform
            .input
            .set_passive_overlay_key_capture(false);
        self.capsule_collapse_task = None;
        self.page_transition = None;
        let prev_morph = self.shell_morph;
        let _ = self.cancel_pending_geometry();
        self.history.update(cx, |h, cx| {
            h.dismiss_transient_popovers(cx);
            h.focus_panel_host(window, cx);
            h.set_drawer_transition(None, cx);
        });
        if self
            .runtime
            .platform
            .window_focus
            .is_own_process_foreground()
        {
            let runtime = std::rc::Rc::clone(&self.runtime);
            cx.spawn(async move |_, _| {
                runtime.restore_foreground_now();
            })
            .detach();
        }
        if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
            sm.mark_hidden();
        }

        let now = Instant::now();
        let scale = window.scale_factor().max(0.5);
        let cur_h = self.current_visual_height(window);
        let fallback_w = if self.page == ActivePage::Settings || !self.history.read(cx).is_slim() {
            self.dual_width()
        } else {
            self.slim_width()
        };
        let actual_w =
            (f32::from(window.viewport_size().width) - window_shadow_margin() * 2.0).round();
        let cur_w =
            if (AppConfig::SLIM_WIDTH_MIN..=AppConfig::DUAL_WIDTH_MAX + 4.0).contains(&actual_w) {
                actual_w
            } else {
                fallback_w
            };
        let from_rect = if let Some(m) = prev_morph {
            let (cx_loc, cy_loc, cw, ch, cr, _, _) = m.sample(now);
            (cx_loc, cy_loc, cw, ch, cr)
        } else {
            (0.0, 0.0, cur_w, cur_h, LayoutSpec::WINDOW_RADIUS)
        };

        let phys_cap_margin = (CAPSULE_DOCK_MARGIN_LOGICAL * scale).round() as i32;
        let phys_overhang = (CAPSULE_OVERHANG_ALLOWANCE_LOGICAL * scale).round() as i32;
        let (default_cap_w, default_cap_h) = self.capsule_placement.capsule_logical_size();
        let platform = &self.runtime.platform;

        let (target_vis_origin, to_x, to_y, cap_w, cap_h, glide_window) =
            if let (Some(panel_rect), Some(work)) = (
                platform.window_frame.main_window_visual_rect(),
                platform.display.main_window_monitor_work_area(),
            ) {
                let work_rect = ScreenRect::from_tuple(work);
                let plan = compute_capsule_collapse_plan(
                    ScreenRect::from_tuple(panel_rect),
                    work_rect,
                    self.capsule_placement,
                    phys_cap_margin,
                    phys_overhang,
                    scale,
                );
                self.capsule_placement = plan.updated_placement;
                (
                    Some((plan.cap_x, plan.cap_y)),
                    plan.to_local_x,
                    plan.to_local_y,
                    plan.cap_logical_w,
                    plan.cap_logical_h,
                    plan.glide_window,
                )
            } else {
                (
                    None,
                    cur_w - default_cap_w,
                    (cur_h - default_cap_h) * 0.5,
                    default_cap_w,
                    default_cap_h,
                    None,
                )
            };

        self.shell_morph = Some(
            ShellMorphAnim::new(
                from_rect,
                (to_x, to_y, cap_w, cap_h, CAPSULE_IDLE_RADIUS),
                (cur_w, cur_h),
                now,
                MotionSpec::CAPSULE_COLLAPSE_MS,
            )
            .with_fade(true)
            .with_glide(glide_window)
            .with_completion(MorphCompletion::ShrinkToCapsuleIdle {
                target_vis_origin,
                capsule_w: cap_w,
                capsule_h: cap_h,
            }),
        );
        self.schedule_animation_frame(window, cx);
        cx.notify();
    }

    /// Resets the workspace directly into a quiet, non-focused `MiniCapsuleIdle` footprint without
    /// expanding into `FullPanel` or stealing OS foreground focus, returning the target physical
    /// capsule placement spec when display metrics exist.
    pub(super) fn prepare_silent_capsule_restore(
        &mut self,
        cursor_screen_pos: Option<(i32, i32)>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<MainWindowPlacement> {
        let _ = self.cancel_pending_geometry();
        if self.page == ActivePage::Settings {
            self.page = ActivePage::History;
        }
        self.stage = FloatingStage::MiniCapsuleIdle;
        self.is_focused = false;
        self.hover_expanded_panel = false;
        self.hover_entered_at = None;
        self.hover_left_at = None;
        self.capsule_hover_pop_start = None;
        self.capsule_scale_spring = None;
        self.page_transition = None;
        self.history.update(cx, |h, cx| {
            h.dismiss_transient_popovers(cx);
            h.focus_panel_host(window, cx);
            h.set_drawer_transition(None, cx);
        });
        self.runtime
            .platform
            .input
            .set_passive_overlay_key_capture(false);
        self.runtime
            .platform
            .window_frame
            .set_main_window_no_activate_click(true);
        if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
            sm.mark_hidden();
        }

        let fallback_scale = window.scale_factor().max(0.5);
        let platform = &self.runtime.platform;
        let work_opt = platform
            .display
            .main_window_monitor_work_area()
            .or_else(|| platform.display.cursor_monitor_work_area());
        if let Some(work) = work_opt {
            let probe_x = work.0.saturating_add(work.2.saturating_sub(work.0) / 2);
            let probe_y = work.1.saturating_add(work.3.saturating_sub(work.1) / 2);
            let scale = platform
                .display
                .monitor_scale_factor_at(probe_x, probe_y)
                .unwrap_or(fallback_scale)
                .max(0.5);
            sync_native_shadow_region_scaled(scale, CAPSULE_IDLE_RADIUS);
            let phys_cap_margin = (CAPSULE_DOCK_MARGIN_LOGICAL * scale).round() as i32;
            let (cap_x, cap_y, phys_w, phys_h, updated_placement) = compute_resting_capsule_bounds(
                ScreenRect::from_tuple(work),
                self.capsule_placement,
                phys_cap_margin,
                scale,
            );
            self.capsule_placement = updated_placement;
            let cursor_on_capsule = cursor_screen_pos.is_some_and(|(cx_px, cy_px)| {
                cx_px >= cap_x
                    && cx_px <= cap_x.saturating_add(phys_w)
                    && cy_px >= cap_y
                    && cy_px <= cap_y.saturating_add(phys_h)
            });
            self.is_pointer_over = cursor_on_capsule;
            self.suppress_hover_until_leave = cursor_on_capsule;
            cx.notify();
            Some(MainWindowPlacement {
                x: cap_x,
                y: cap_y,
                phys_w,
                phys_h,
                shadow_scale_and_radius: Some((scale, CAPSULE_IDLE_RADIUS)),
                keep_topmost: true,
                restore_min_visual_size: Some((CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH)),
            })
        } else {
            sync_native_shadow_region_scaled(fallback_scale, CAPSULE_IDLE_RADIUS);
            self.is_pointer_over = false;
            self.suppress_hover_until_leave = false;
            let (cap_w, cap_h) = self.capsule_placement.capsule_logical_size();
            resize_visual_window(window, cap_w, cap_h);
            cx.notify();
            None
        }
    }

    /// Finalizes `MorphCompletion::ShrinkToCapsuleIdle` by shrinking the native window to the
    /// resting floating capsule footprint and triggering the landing settle spring bounce.
    pub(super) fn finish_shrink_to_capsule_idle(
        &mut self,
        morph: ShellMorphAnim,
        target_vis_origin: Option<(i32, i32)>,
        capsule_size: (f32, f32),
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) {
        if crate::shell::is_main_window_user_resizing() {
            let _ = self.cancel_pending_geometry();
            self.stage = FloatingStage::FullPanel;
            self.hover_expanded_panel = false;
            self.sync_stage_min_visual_size(cx);
            cx.notify();
            return;
        }
        let (capsule_w, capsule_h) = capsule_size;
        self.geom_gen = self.geom_gen.wrapping_add(1);
        let geom_token = self.geom_gen;
        self.hover_open_task = None;
        self.capsule_collapse_task = None;
        self.hover_expanded_panel = false;
        self.is_focused = false;
        self.pending_stage_transition = true;
        self.capsule_hover_pop_start = None;
        self.runtime
            .platform
            .input
            .set_passive_overlay_key_capture(false);
        self.runtime
            .platform
            .window_frame
            .set_main_window_no_activate_click(true);
        self.runtime
            .platform
            .window_frame
            .set_main_window_min_visual_size(CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH);
        self.last_synced_min_visual_size = (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH);
        let scale = window.scale_factor().max(0.5);
        let win_handle = window.window_handle();
        let (phys_w, phys_h) = self.capsule_placement.capsule_physical_size(scale);
        let platform = Arc::clone(&self.runtime.platform);

        // Hold the still-oversized OS panel frame pinned to the exact target liquid-glass capsule
        // rect (`locked_shell_hide_content = true`, `glass_blend = 1.0`, `radius = 999`) while the
        // current `on_next_frame -> render` completes, so the oversized window never flashes a
        // full-window `.size_full()` stretched capsule before the async OS shrink executes.
        let handoff =
            pre_resize_capsule_handoff_state((morph.to_x, morph.to_y, morph.to_w, morph.to_h));
        self.stage = handoff.stage;
        self.locked_shell_rect = handoff.locked_shell_rect;
        self.locked_shell_hide_content = handoff.hide_content;

        if !static_capabilities().atomic_window_transition {
            // On compositors without DWM freeze-curtain capture (macOS AppKit and Linux), flip
            // entity state right before shrinking the native window with zero intervening `await`
            // or pre-shrink `window.refresh()`. On macOS, `apply_main_window_visual_bounds` runs
            // inside a zero-animation `CATransaction` with synchronous `presentsWithTransaction`
            // layer redraw so WindowServer presents the shrunken capsule frame atomically.
            self.window_geom_task = Some(cx.spawn(async move |this, cx| {
                let predicted_cursor_on_capsule = is_point_in_physical_rect(
                    platform.display.cursor_screen_pos(),
                    target_vis_origin,
                    phys_w,
                    phys_h,
                );
                let mut still_valid = false;
                let _ = win_handle.update(cx, |_, _, cx| {
                    let _ = this.update(cx, |ws, cx| {
                        if ws.geom_gen != geom_token {
                            return;
                        }
                        if crate::shell::is_main_window_user_resizing() {
                            let _ = ws.cancel_pending_geometry();
                            ws.stage = FloatingStage::FullPanel;
                            ws.hover_expanded_panel = false;
                            ws.sync_stage_min_visual_size(cx);
                            cx.notify();
                            return;
                        }
                        still_valid = true;
                        if ws.page == ActivePage::Settings {
                            ws.page = ActivePage::History;
                        }
                        ws.stage = FloatingStage::MiniCapsuleIdle;
                        ws.locked_shell_rect = None;
                        ws.locked_shell_hide_content = false;
                        ws.pending_stage_transition = false;
                        ws.is_pointer_over = predicted_cursor_on_capsule;
                        ws.suppress_hover_until_leave = predicted_cursor_on_capsule;
                        if !predicted_cursor_on_capsule {
                            ws.hover_entered_at = None;
                        }
                        ws.capsule_scale_spring = Some((
                            SpringState::with_velocity(
                                1.0,
                                1.0,
                                -2.5,
                                SpringConfig::capsule_bounce(),
                            ),
                            Instant::now(),
                        ));
                        if let Ok(mut sm) = ws.runtime.trigger_sm.lock() {
                            sm.mark_hidden();
                        }
                        cx.notify();
                    });
                });
                if !still_valid {
                    return;
                }
                sync_native_shadow_region_scaled(scale, CAPSULE_IDLE_RADIUS);
                let placed = target_vis_origin.is_some_and(|(tx, ty)| {
                    platform.window_frame.apply_main_window_visual_bounds(
                        tx,
                        ty,
                        phys_w,
                        phys_h,
                        Some(true),
                    )
                });
                if placed {
                    platform.window_frame.flush_main_window_paint();
                } else {
                    let _ = win_handle.update(cx, |_, window, _| {
                        resize_visual_window(window, capsule_w, capsule_h);
                    });
                }
                let cursor_still_on_capsule = platform
                    .window_focus
                    .is_cursor_over_main_window()
                    .unwrap_or(predicted_cursor_on_capsule);
                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |ws, cx| {
                        if ws.geom_gen != geom_token {
                            return;
                        }
                        if ws.is_pointer_over != cursor_still_on_capsule {
                            ws.is_pointer_over = cursor_still_on_capsule;
                            ws.suppress_hover_until_leave = cursor_still_on_capsule;
                            if !cursor_still_on_capsule {
                                ws.hover_entered_at = None;
                            }
                            cx.notify();
                        }
                        ws.schedule_animation_frame(window, cx);
                    });
                    if !placed {
                        window.refresh();
                    }
                });
            }));
            return;
        }

        let pre_handoff_render = self.render_count;

        self.window_geom_task = Some(cx.spawn(async move |this, cx| {
            if !wait_for_render_advance(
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
            // Capture the fully blended liquid-glass capsule frame onto the click-through freeze
            // curtain and cloak the oversized panel window BEFORE switching `locked_shell_rect`
            // back to `.size_full()` and shrinking the swapchain, eliminating the 1-frame white flash.
            let transition_guard = target_vis_origin.map(|(tx, ty)| {
                platform.enter_atomic_window_transition(tx, ty, phys_w, phys_h, true)
            });

            let mut still_valid = false;
            let mut post_resize_baseline = 0u64;
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |ws, cx| {
                    if ws.geom_gen != geom_token {
                        return;
                    }
                    if crate::shell::is_main_window_user_resizing() {
                        let _ = ws.cancel_pending_geometry();
                        ws.stage = FloatingStage::FullPanel;
                        ws.hover_expanded_panel = false;
                        ws.sync_stage_min_visual_size(cx);
                        cx.notify();
                        return;
                    }
                    still_valid = true;
                    if ws.page == ActivePage::Settings {
                        ws.page = ActivePage::History;
                    }
                    ws.stage = FloatingStage::MiniCapsuleIdle;
                    ws.locked_shell_rect = None;
                    ws.locked_shell_hide_content = false;
                    post_resize_baseline = ws.render_count;
                    if let Ok(mut sm) = ws.runtime.trigger_sm.lock() {
                        sm.mark_hidden();
                    }
                    cx.notify();
                });
                window.refresh();
            });
            if !still_valid {
                return;
            }
            sync_native_shadow_region_scaled(scale, CAPSULE_IDLE_RADIUS);
            let placed = target_vis_origin.is_some_and(|(tx, ty)| {
                platform.window_frame.apply_main_window_visual_bounds(
                    tx,
                    ty,
                    phys_w,
                    phys_h,
                    Some(true),
                )
            });
            if placed {
                if !wait_for_render_advance(
                    &this,
                    win_handle,
                    geom_token,
                    post_resize_baseline,
                    true,
                    cx,
                )
                .await
                {
                    return;
                }
            } else {
                let _ = win_handle.update(cx, |_, window, _| {
                    resize_visual_window(window, capsule_w, capsule_h);
                });
            }
            if let Some(guard) = transition_guard {
                guard.finish_after_paint();
            }
            let cursor_still_on_capsule = platform
                .window_focus
                .is_cursor_over_main_window()
                .unwrap_or(false);
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |ws, cx| {
                    if ws.geom_gen != geom_token {
                        return;
                    }
                    ws.pending_stage_transition = false;
                    ws.is_pointer_over = cursor_still_on_capsule;
                    ws.suppress_hover_until_leave = cursor_still_on_capsule;
                    if !cursor_still_on_capsule {
                        ws.hover_entered_at = None;
                    }
                    ws.capsule_scale_spring = Some((
                        SpringState::with_velocity(1.0, 1.0, -2.5, SpringConfig::capsule_bounce()),
                        Instant::now(),
                    ));
                    ws.schedule_animation_frame(window, cx);
                    cx.notify();
                });
                window.refresh();
            });
        }));
    }

    /// Expands cleanly from the floating mini-capsule directly into the full slim or dual-pane
    /// floating panel using pre-committed local `(from_x, from_y) -> (0, 0)` coordinates before
    /// resizing the OS window, eliminating first-frame flashing.
    pub fn restore_full_panel(
        &mut self,
        allow_expand: bool,
        from_hover: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.runtime.engine.set_ui_visible(true);
        let now = Instant::now();
        if !from_hover {
            self.is_focused = true;
            self.hover_expanded_panel = false;
        }
        self.hover_entered_at = None;
        self.hover_left_at = None;
        self.capsule_hover_pop_start = None;
        self.capsule_scale_spring = None;
        self.capsule_collapse_task = None;

        if allow_expand
            && self.stage == FloatingStage::FullPanel
            && (self.shell_morph.is_some_and(|m| m.is_closing_to_idle())
                || self.locked_shell_rect.is_some())
        {
            self.suppress_hover_until_leave = false;
            let from_rect = if let Some(m) = self.shell_morph {
                let (x, y, w, h, r, _, _) = m.sample(now);
                (x, y, w, h, r)
            } else if let Some((lx, ly, lw, lh)) = self.locked_shell_rect {
                (lx, ly, lw, lh, CAPSULE_IDLE_RADIUS)
            } else {
                (
                    0.0,
                    0.0,
                    CAPSULE_IDLE_WIDTH,
                    CAPSULE_IDLE_HEIGHT,
                    CAPSULE_IDLE_RADIUS,
                )
            };
            let _ = self.cancel_pending_geometry();
            if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
                sm.mark_shown();
            }
            let target_w = if self.page == ActivePage::Settings || !self.history.read(cx).is_slim()
            {
                self.dual_width()
            } else {
                self.slim_width()
            };
            let target_h = self.base_height_for_monitor(window.scale_factor());
            if from_hover {
                self.hover_expanded_panel = true;
            }
            self.shell_morph = Some(
                ShellMorphAnim::new(
                    from_rect,
                    (0.0, 0.0, target_w, target_h, LayoutSpec::WINDOW_RADIUS),
                    (target_w, target_h),
                    now,
                    MotionSpec::FULL_EXPAND_MS,
                )
                .with_fade(true),
            );
            self.schedule_animation_frame(window, cx);
            cx.notify();
            return;
        }

        let was_standby = self.stage != FloatingStage::FullPanel;
        if !was_standby || !allow_expand || self.pending_stage_transition {
            cx.notify();
            return;
        }

        let (start_w, start_h) = self.capsule_placement.capsule_logical_size();
        let geom_token = self.cancel_pending_geometry();
        self.pending_stage_transition = true;
        self.hover_expanded_panel = from_hover;
        if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
            sm.mark_shown();
        }

        let target_w = if self.page == ActivePage::Settings || !self.history.read(cx).is_slim() {
            self.dual_width()
        } else {
            self.slim_width()
        };
        let capsule_scale = window.scale_factor().max(0.5);
        let win_handle = window.window_handle();

        let cfg = self.runtime.snapshot_config();
        let platform = Arc::clone(&self.runtime.platform);
        let opening_settings = self.page == ActivePage::Settings;
        let use_passive_key_hook =
            !opening_settings && static_capabilities().supports_passive_overlay_key_hook();
        let no_activate_clicks = !opening_settings && (from_hover || use_passive_key_hook);
        platform
            .window_frame
            .set_main_window_no_activate_click(no_activate_clicks);
        platform
            .input
            .set_passive_overlay_key_capture(use_passive_key_hook);
        if opening_settings {
            request_active_input_promotion();
        } else if use_passive_key_hook {
            self.is_focused = false;
        }
        let keep_topmost = cbx_shell_fsm::resolve_visible_panel_topmost(
            opening_settings,
            self.runtime.has_active_modal_dialog(),
            self.window_pinned,
        );
        let primary_logical = cx.primary_display().map(|d| {
            let b = d.bounds();
            (f32::from(b.size.width), f32::from(b.size.height))
        });

        let (
            target_panel_origin,
            target_scale,
            target_h,
            phys_w,
            phys_h,
            phys_margin,
            from_x,
            from_y,
        ) = if !from_hover && cfg.popup_position != WindowPopupPosition::AutoEdge {
            let placement = resolve_panel_placement_with_platform(
                platform.as_ref(),
                cfg.popup_position,
                cfg.remembered_window_origin,
                target_w,
                self.base_height(),
                None,
                capsule_scale,
                primary_logical,
            );
            if let Some((px_x, px_y)) = placement.visual_origin {
                (
                    Some((px_x, px_y)),
                    placement.scale,
                    placement.logical_h,
                    placement.phys_w,
                    placement.phys_h,
                    placement.phys_margin,
                    0.0,
                    0.0,
                )
            } else {
                let h = self.base_height_for_monitor(capsule_scale);
                (
                    None,
                    capsule_scale,
                    h,
                    (target_w * capsule_scale).round() as i32,
                    (h * capsule_scale).round() as i32,
                    (DOCK_MARGIN_LOGICAL * capsule_scale).round() as i32,
                    0.0,
                    0.0,
                )
            }
        } else if let (Some(cap_rect), Some(work)) = (
            platform.window_frame.main_window_visual_rect(),
            platform.display.main_window_monitor_work_area(),
        ) {
            let h = self.base_height_for_monitor(capsule_scale);
            let pw = (target_w * capsule_scale).round() as i32;
            let ph = (h * capsule_scale).round() as i32;
            let pm = (DOCK_MARGIN_LOGICAL * capsule_scale).round() as i32;
            let (px_x, px_y, new_free_offset) = compute_panel_bounds_from_capsule(
                ScreenRect::from_tuple(cap_rect),
                ScreenRect::from_tuple(work),
                self.capsule_placement,
                self.free_capsule_panel_offset,
                pw,
                ph,
                pm,
            );
            if new_free_offset.is_some() {
                self.free_capsule_panel_offset = new_free_offset;
            }
            let lx = (cap_rect.0 - px_x) as f32 / capsule_scale;
            let ly = (cap_rect.1 - px_y) as f32 / capsule_scale;
            (Some((px_x, px_y)), capsule_scale, h, pw, ph, pm, lx, ly)
        } else {
            let h = self.base_height_for_monitor(capsule_scale);
            (
                None,
                capsule_scale,
                h,
                (target_w * capsule_scale).round() as i32,
                (h * capsule_scale).round() as i32,
                (DOCK_MARGIN_LOGICAL * capsule_scale).round() as i32,
                0.0,
                0.0,
            )
        };

        self.window_geom_task = Some(cx.spawn(async move |this, cx| {
            let mut still_valid = false;
            let _ = win_handle.update(cx, |_, _, cx| {
                let _ = this.update(cx, |ws, cx| {
                    if ws.geom_gen != geom_token {
                        return;
                    }
                    still_valid = true;
                    ws.pending_stage_transition = false;
                    ws.locked_shell_rect = None;
                    ws.stage = FloatingStage::FullPanel;
                    if ws.page == ActivePage::History && ws.history_snapshot_dirty {
                        ws.history_snapshot_dirty = false;
                        ws.history.update(cx, |h, cx| h.refresh_items(cx));
                    }
                    ws.shell_morph = Some(
                        ShellMorphAnim::new(
                            (from_x, from_y, start_w, start_h, CAPSULE_IDLE_RADIUS),
                            (0.0, 0.0, target_w, target_h, LayoutSpec::WINDOW_RADIUS),
                            (target_w, target_h),
                            Instant::now(),
                            MotionSpec::FULL_EXPAND_MS,
                        )
                        .with_fade(true),
                    );
                });
            });
            if !still_valid {
                return;
            }

            sync_native_shadow_region_scaled(target_scale, LayoutSpec::WINDOW_RADIUS);
            let placed = if let Some((px_x, px_y)) = target_panel_origin {
                platform
                    .window_frame
                    .apply_main_window_visual_bounds(px_x, px_y, phys_w, phys_h, None)
            } else {
                platform
                    .window_frame
                    .resize_main_window_clamped(phys_w, phys_h, None, phys_margin)
                    .is_some()
            };
            if placed {
                platform.window_frame.flush_main_window_paint();
            } else {
                let _ = win_handle.update(cx, |_, window, _| {
                    resize_visual_window(window, target_w, target_h);
                });
            }

            let _ = win_handle.update(cx, |_, window, cx| {
                let mut active_gen = false;
                let _ = this.update(cx, |ws, cx| {
                    if ws.geom_gen != geom_token {
                        return;
                    }
                    active_gen = true;
                    if opening_settings {
                        if let Some(settings) = &ws.settings {
                            settings.update(cx, |s, cx| s.focus_self(window, cx));
                        }
                    } else if !from_hover && !use_passive_key_hook {
                        ws.history.update(cx, |h, cx| {
                            h.focus_for_trigger(
                                SearchFocusTrigger::PanelSummonOrRestore,
                                window,
                                cx,
                            )
                        });
                    }
                    ws.schedule_animation_frame(window, cx);
                    cx.notify();
                });
                if active_gen {
                    window.refresh();
                }
            });
            // Perform OS window show/focus changes strictly outside `win_handle.update` so
            // cross-monitor callbacks never re-enter an active GPUI `App` borrow.
            let still_active = this
                .read_with(cx, |ws, _| ws.geom_gen == geom_token)
                .unwrap_or(false);
            if still_active {
                if opening_settings {
                    platform
                        .window_frame
                        .bring_main_window_to_front(keep_topmost);
                } else if from_hover || use_passive_key_hook {
                    platform
                        .window_frame
                        .show_main_window_no_activate(keep_topmost);
                } else {
                    platform
                        .window_frame
                        .show_main_window_passive_key(keep_topmost);
                }
            }
        }));
    }

    /// Pre-commits the Settings view for `target` prior to expanding directly from capsule idle.
    pub(super) fn prepare_settings_target_for_capsule_expand(
        &mut self,
        target: SettingsOpenTarget,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.was_slim_before_settings = self.history.read(cx).is_slim();
        self.pre_settings_origin = None;
        self.settings_settled_origin = None;
        let rendered_palette = self.rendered_palette.clone();
        let settings_view = self.ensure_settings_view(window, cx);
        settings_view.update(cx, |s, cx| {
            match target {
                SettingsOpenTarget::Default => s.refresh_active_tab_metrics(),
                SettingsOpenTarget::Tab(tab) => s.select_tab(tab, cx),
                SettingsOpenTarget::ReleaseNotesExpanded => s.open_release_notes_expanded(cx),
            }
            s.set_animated_palette(rendered_palette, cx);
        });
        self.page = ActivePage::Settings;
    }

    /// Transitions from the history panel into the inline Settings center for `target`, expanding
    /// slim width to dual width while strictly preserving the user's current window height.
    pub(super) fn open_settings_target(
        &mut self,
        target: SettingsOpenTarget,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.page == ActivePage::Settings {
            if let Some(settings_view) = &self.settings {
                settings_view.update(cx, |s, cx| match target {
                    SettingsOpenTarget::Default => {}
                    SettingsOpenTarget::Tab(tab) => s.select_tab(tab, cx),
                    SettingsOpenTarget::ReleaseNotesExpanded => s.open_release_notes_expanded(cx),
                });
            }
            return;
        }
        self.commit_user_resize_if_armed(window, cx);
        request_active_input_promotion();
        self.runtime
            .platform
            .input
            .set_passive_overlay_key_capture(false);
        self.runtime
            .platform
            .window_frame
            .set_main_window_no_activate_click(false);
        let slim_now = self.history.read(cx).is_slim();
        self.was_slim_before_settings = slim_now;
        let geom_token = self.cancel_pending_geometry();
        self.is_focused = true;
        self.stage = FloatingStage::FullPanel;

        let cur_h = self.current_visual_height(window);
        let cur_visual_w = f32::from(window.viewport_size().width) - window_shadow_margin() * 2.0;
        let rendered_palette = self.rendered_palette.clone();
        let settings_view = self.ensure_settings_view(window, cx);
        settings_view.update(cx, |s, cx| {
            match target {
                SettingsOpenTarget::Default => s.refresh_active_tab_metrics(),
                SettingsOpenTarget::Tab(tab) => s.select_tab(tab, cx),
                SettingsOpenTarget::ReleaseNotesExpanded => s.open_release_notes_expanded(cx),
            }
            s.set_animated_palette(rendered_palette, cx);
            s.focus_self(window, cx);
        });

        if slim_now || cur_visual_w < self.dual_width() {
            self.spawn_atomic_drawer_expand(
                geom_token,
                cur_h,
                AtomicDrawerExpandTarget::Settings,
                window,
                cx,
            );
        } else {
            self.pre_settings_origin = None;
            self.settings_settled_origin = None;
            sync_native_shadow_region(window, LayoutSpec::WINDOW_RADIUS);
            self.page = ActivePage::Settings;
            self.start_page_transition(true, cx);
            cx.notify();
        }
    }

    /// Opens the inline Settings center on an optional `target_tab`, preserving current window height.
    pub fn open_settings(
        &mut self,
        target_tab: Option<SettingsTab>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let target = match target_tab {
            Some(tab) => SettingsOpenTarget::Tab(tab),
            None => SettingsOpenTarget::Default,
        };
        self.open_settings_target(target, window, cx);
    }

    /// Opens the inline Settings center directly in the expanded full-island release notes reader.
    pub fn open_settings_release_notes(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.open_settings_target(SettingsOpenTarget::ReleaseNotesExpanded, window, cx);
    }

    /// Exits the inline Settings center back to the history panel, restoring slim geometry
    /// smoothly when Settings was entered from slim single-column mode.
    pub fn exit_settings(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.page == ActivePage::History {
            return;
        }
        self.commit_user_resize_if_armed(window, cx);
        self.page = ActivePage::History;
        self.is_focused = true;
        self.stage = FloatingStage::FullPanel;

        let cur_h = self.current_visual_height(window);
        let slim_restore = self.history.read(cx).is_slim();
        let need_refresh = self.history_snapshot_dirty;
        self.history_snapshot_dirty = false;
        let palette = self.rendered_palette.clone();
        self.history.update(cx, |h, cx| {
            h.set_animated_palette(palette, cx);
            if need_refresh {
                h.refresh_items(cx);
            }
            h.focus_for_trigger(SearchFocusTrigger::PanelSummonOrRestore, window, cx);
        });

        if self.was_slim_before_settings || slim_restore {
            let dual_w = self.dual_width();
            let slim_w = self.slim_width();
            let scale = window.scale_factor().max(0.5);
            let (cur_origin, phys_dual_w, phys_cur_h, start_dual_w) =
                Self::current_physical_visual_metrics(window, dual_w, cur_h, scale);
            let phys_slim_w = (slim_w * scale).round() as i32;
            let phys_margin = (DOCK_MARGIN_LOGICAL * scale).round() as i32;
            let work_area = self
                .runtime
                .platform
                .display
                .main_window_monitor_work_area();
            let (target_origin, to_x, to_y) = if let Some(origin) = cur_origin {
                let (tx, ty, lx, ly) = compute_slim_collapse_target(
                    origin,
                    self.settings_settled_origin,
                    self.pre_settings_origin,
                    work_area,
                    (phys_dual_w, phys_slim_w, phys_cur_h, phys_margin),
                    scale,
                );
                (Some((tx, ty)), lx, ly)
            } else {
                (None, 0.0, 0.0)
            };
            self.was_slim_before_settings = false;
            self.pre_settings_origin = None;
            self.settings_settled_origin = None;
            let r = LayoutSpec::WINDOW_RADIUS;
            self.shell_morph = Some(
                ShellMorphAnim::new(
                    (0.0, 0.0, start_dual_w, cur_h, r),
                    (to_x, to_y, slim_w, cur_h, r),
                    (slim_w, cur_h),
                    Instant::now(),
                    MotionSpec::DRAWER_COLLAPSE_MS,
                )
                .with_completion(MorphCompletion::ShrinkToPanel {
                    target_origin,
                    target_width: slim_w,
                    target_height: cur_h,
                })
                .with_spring(SpringState::new(0.0, 1.0, SpringConfig::drawer())),
            );
            self.schedule_animation_frame(window, cx);
            cx.notify();
        } else {
            self.was_slim_before_settings = false;
            self.pre_settings_origin = None;
            self.settings_settled_origin = None;
            sync_native_shadow_region(window, LayoutSpec::WINDOW_RADIUS);
            self.start_page_transition(false, cx);
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use cbx_shell_fsm::{
        CapsulePlacement, ScreenRect, compute_capsule_collapse_plan,
        compute_panel_bounds_from_capsule,
    };

    use super::{is_point_in_physical_rect, pre_resize_capsule_handoff_state};
    use crate::shell::FloatingStage;
    use crate::shell::capsule::compute_capsule_morph_blend;

    #[test]
    fn free_mid_screen_capsule_expand_and_collapse_preserve_exact_pixel_continuity() {
        let work = ScreenRect::from_tuple((0, 0, 1920, 1040));
        let cap_rect = ScreenRect::from_tuple((1820, 60, 1858, 118));
        let placement = CapsulePlacement::Free {
            vis_x: 1820,
            vis_y: 60,
        };
        let (px_x, px_y, offset) =
            compute_panel_bounds_from_capsule(cap_rect, work, placement, None, 700, 440, 12);
        assert_eq!((px_x, px_y), (1208, 12));
        assert_eq!(offset, Some((612, 48)));
        assert_eq!(px_x + 612, cap_rect.left);
        assert_eq!(px_y + 48, cap_rect.top);

        let plan = compute_capsule_collapse_plan(
            ScreenRect::from_tuple((1208, 12, 1908, 452)),
            work,
            placement,
            0,
            16,
            1.0,
        );
        assert_eq!((plan.cap_x, plan.cap_y), (1820, 60));
        assert_eq!((plan.to_local_x, plan.to_local_y), (612.0, 48.0));
        assert!(plan.glide_window.is_none());
    }

    #[test]
    fn counterexample_shrink_to_capsule_never_flashes_full_window_stretched_capsule_before_os_resize()
     {
        // Regression counterexample: on macOS (`atomic_window_transition = false`), finishing the
        // collapse morph on an oversized `796x540` window must keep the shell locked to the
        // `(758, 241, 38, 58)` local capsule rect with full liquid-glass blend `(0.0, 1.0)` during
        // the current `on_next_frame -> render` pass instead of flipping to `MiniCapsuleIdle` with
        // `locked_shell_rect = None` (which stretched the capsule across `.size_full()` for 1 frame).
        let target_local = (758.0, 241.0, 38.0, 58.0);
        let handoff = pre_resize_capsule_handoff_state(target_local);
        assert_eq!(handoff.stage, FloatingStage::FullPanel);
        assert_eq!(handoff.locked_shell_rect, Some(target_local));
        assert!(handoff.hide_content);
        assert_eq!(
            compute_capsule_morph_blend(
                handoff.stage == FloatingStage::MiniCapsuleIdle,
                None,
                None,
                handoff.hide_content,
            ),
            (0.0, 1.0)
        );
    }

    #[test]
    fn prop_capsule_shrink_handoff_locks_capsule_box_and_cursor_hit_bounds() {
        let mut seed: u64 = 0xCA95_01E5_2026_1213;
        let mut next_u64 = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed
        };

        for _ in 0..300 {
            let lx = ((next_u64() % 1200) as f32) - 50.0;
            let ly = ((next_u64() % 900) as f32) - 50.0;
            let lw = if next_u64() & 1 == 0 { 38.0 } else { 58.0 };
            let lh = if lw == 38.0 { 58.0 } else { 38.0 };
            let handoff = pre_resize_capsule_handoff_state((lx, ly, lw, lh));
            assert_eq!(handoff.stage, FloatingStage::FullPanel);
            assert_eq!(handoff.locked_shell_rect, Some((lx, ly, lw, lh)));
            assert!(handoff.hide_content);
            assert_eq!(
                compute_capsule_morph_blend(false, None, None, handoff.hide_content),
                (0.0, 1.0)
            );

            let ox = ((next_u64() % 4000) as i32) - 1000;
            let oy = ((next_u64() % 3000) as i32) - 1000;
            let pw = ((next_u64() % 120) as i32).max(1);
            let ph = ((next_u64() % 120) as i32).max(1);
            assert!(is_point_in_physical_rect(
                Some((ox, oy)),
                Some((ox, oy)),
                pw,
                ph
            ));
            assert!(is_point_in_physical_rect(
                Some((ox + pw, oy + ph)),
                Some((ox, oy)),
                pw,
                ph
            ));
            assert!(!is_point_in_physical_rect(
                Some((ox - 1, oy)),
                Some((ox, oy)),
                pw,
                ph
            ));
            assert!(!is_point_in_physical_rect(
                Some((ox + pw + 1, oy + ph)),
                Some((ox, oy)),
                pw,
                ph
            ));
        }
        assert!(!is_point_in_physical_rect(None, Some((0, 0)), 38, 58));
        assert!(!is_point_in_physical_rect(Some((10, 10)), None, 38, 58));
        assert!(!is_point_in_physical_rect(
            Some((10, 10)),
            Some((0, 0)),
            0,
            58
        ));
        assert!(!is_point_in_physical_rect(
            Some((i32::MAX, i32::MAX)),
            Some((i32::MAX - 10, i32::MAX - 10)),
            -5,
            58
        ));
    }
}
