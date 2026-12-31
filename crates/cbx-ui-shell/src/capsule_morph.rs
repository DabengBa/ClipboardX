//! Zero-reflow atomic freeze-curtain morph transitions between the floating liquid-glass
//! mini-capsule, the floating history panel, and the inline Settings center.

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cbx_domain::{AppConfig, CapsuleExpandTrigger, LayoutSpec, SettingsTab};
use cbx_shell_fsm::SummonKind;
use cbx_shell_fsm::{
    DOCK_MARGIN_LOGICAL, HoverExpandLockState, ScreenRect, SearchFocusTrigger,
    compute_capsule_collapse_plan, compute_resting_capsule_bounds, compute_slim_collapse_target,
    migrate_capsule_placement_to_monitor, should_promote_hover_expanded_to_focused,
};
use cbx_ui_primitives::{
    MotionSpec, SpringConfig, SpringState, is_blind_dragging, request_active_input_promotion,
};
use gpui_kit::{App, Context, Window};

use crate::capsule::CAPSULE_IDLE_WIDTH;
use crate::capsule_restore::RestorePanelGeometry;
use crate::effect_executor::{
    MainWindowPlacement, resize_visual_window, sync_native_shadow_region,
    sync_native_shadow_region_scaled, wait_for_render_advance,
};
use crate::layout_transition::{AtomicDrawerExpandTarget, MorphCompletion, ShellMorphAnim};
use crate::{
    ActivePage, AppWorkspaceView, CAPSULE_DOCK_MARGIN_LOGICAL, CAPSULE_IDLE_RADIUS,
    CAPSULE_OVERHANG_ALLOWANCE_LOGICAL, FloatingStage, SettingsOpenTarget, ShellAction,
};
use cbx_ui_core::platform_bridge::window_shadow_margin;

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
        let history = self.history().map(|history| history.read(cx));
        HoverExpandLockState {
            hover_expanded: self.hover_expanded_panel,
            search_focused: history.is_some_and(|history| history.is_search_focused(window, cx)),
            editing_inline: history.is_some_and(|history| history.is_editing_inline()),
            on_settings: self.is_on_settings(),
            window_pinned: self.window_pinned,
        }
    }

    /// Updates hover dwell timers and drives hover-triggered expansion of the docked capsule.
    pub fn tick_capsule_hover(
        &mut self,
        now: Instant,
        effective_over: Option<bool>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if is_blind_dragging() || crate::is_main_window_user_resizing() {
            return false;
        }
        let mut left_window = false;
        if let Some(over) = effective_over
            && self.is_pointer_over != over
        {
            self.is_pointer_over = over;
            if over {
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
                        self.restore_full_panel(true, true, true, window, cx);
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

        match self.stage {
            FloatingStage::MiniCapsuleIdle => {
                if self.capsule_expand_trigger == CapsuleExpandTrigger::Hover
                    && self.is_pointer_over
                    && !self.suppress_hover_until_leave
                    && let Some(entered) = self.hover_entered_at
                    && now.duration_since(entered)
                        >= Duration::from_millis(MotionSpec::CAPSULE_HOVER_OPEN_MS)
                {
                    self.restore_full_panel(true, true, true, window, cx);
                }
            }
            // The shell's focus policy decides when a hover-expanded panel collapses; the view
            // only commits it to a regular panel once the user locks it open.
            FloatingStage::FullPanel => {
                if should_promote_hover_expanded_to_focused(
                    self.hover_expand_lock_state(window, cx),
                ) {
                    self.hover_expanded_panel = false;
                    self.is_focused = true;
                }
            }
        }
        left_window
    }

    /// Smoothly morphs the active floating panel directly into the floating liquid-glass
    /// mini-capsule (`38x58` vertical or `58x38` top-docked horizontal).
    pub fn enter_mini_capsule_idle(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if crate::is_main_window_user_resizing() {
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
        if self.drag.has_moved() {
            self.finish_blind_drag(window, cx);
        }
        self.commit_user_resize_if_armed(window, cx);
        self.update_history(cx, |history, cx| history.focus_panel_host(window, cx));
        self.is_focused = false;
        self.hover_entered_at = None;
        self.hover_left_at = None;
        self.suppress_hover_until_leave = self.is_pointer_over;
        self.capsule_hover_pop_start = None;
        // Only the session-bound shell may return focus. A detached restore can outlive collapse.
        (self.on_action)(ShellAction::HideInput(self.view_session.get()));
        self.page_transition = None;
        let prev_morph = self.shell_morph;
        let _ = self.cancel_pending_geometry();
        self.ports.shell().mark_trigger_hidden();

        let now = Instant::now();
        let scale = window.scale_factor().max(0.5);
        let cur_h = self.current_visual_height(window);
        let fallback_w = if self.page == ActivePage::Settings || !self.workspace_is_slim(cx) {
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
        let platform = &self.platform;

        let (target_vis_origin, to_x, to_y, cap_w, cap_h, glide_window) =
            if let (Some(panel_rect), Some(work)) = (
                platform.window_frame.main_window_visual_rect(),
                platform.display.main_window_monitor_work_area(),
            ) {
                let work_rect = ScreenRect::from_tuple(work);
                if self.page == ActivePage::History
                    && let Some(restored) = cbx_shell_fsm::placement::remembered_capsule(
                        &self.ports.config().snapshot_config(),
                        work_rect,
                        scale,
                        Some(ScreenRect::from_tuple(panel_rect)),
                    )
                {
                    self.capsule_placement = restored;
                }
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
        let geom_token = self.cancel_pending_geometry();
        if self.page == ActivePage::Settings {
            self.page = ActivePage::History;
        }
        self.stage = FloatingStage::MiniCapsuleIdle;
        self.retire_workspace(window, cx);
        self.is_focused = false;
        self.hover_expanded_panel = false;
        self.hover_entered_at = None;
        self.hover_left_at = None;
        self.capsule_hover_pop_start = None;
        self.capsule_scale_spring = None;
        self.page_transition = None;
        (self.on_action)(ShellAction::HideInput(self.view_session.get()));
        self.platform
            .window_frame
            .set_main_window_no_activate_click(true);
        self.ports.shell().mark_trigger_hidden();

        let fallback_scale = window.scale_factor().max(0.5);
        let platform = &self.platform;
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
            if let Some(restored) = cbx_shell_fsm::placement::remembered_capsule(
                &self.ports.config().snapshot_config(),
                ScreenRect::from_tuple(work),
                scale,
                None,
            ) {
                self.capsule_placement = restored;
            }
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
            self.capsule_placement_in_flight = Some(geom_token);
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
        if crate::is_main_window_user_resizing() {
            let _ = self.cancel_pending_geometry();
            self.stage = FloatingStage::FullPanel;
            self.hover_expanded_panel = false;
            self.sync_stage_min_visual_size(cx);
            cx.notify();
            return;
        }
        let (capsule_w, capsule_h) = capsule_size;
        self.geom_gen = Self::next_geometry_generation();
        let geom_token = self.geom_gen;
        self.hover_open_task = None;
        self.hover_expanded_panel = false;
        self.is_focused = false;
        self.pending_stage_transition = true;
        self.capsule_hover_pop_start = None;
        (self.on_action)(ShellAction::HideInput(self.view_session.get()));
        self.platform
            .window_frame
            .set_main_window_no_activate_click(true);
        self.platform
            .window_frame
            .set_main_window_min_visual_size(CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH);
        self.last_synced_min_visual_size = (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH);
        let scale = window.scale_factor().max(0.5);
        let win_handle = window.window_handle();
        let (phys_w, phys_h) = self.capsule_placement.capsule_physical_size(scale);
        let platform = Arc::clone(&self.platform);

        // Hold the still-oversized OS panel frame pinned to the exact target liquid-glass capsule
        // rect (`locked_shell_hide_content = true`, `glass_blend = 1.0`, `radius = 999`) while the
        // current `on_next_frame -> render` completes, so the oversized window never flashes a
        // full-window `.size_full()` stretched capsule before the async OS shrink executes.
        let handoff =
            pre_resize_capsule_handoff_state((morph.to_x, morph.to_y, morph.to_w, morph.to_h));
        self.stage = handoff.stage;
        self.locked_shell_rect = handoff.locked_shell_rect;
        self.locked_shell_hide_content = handoff.hide_content;

        if !self.panel_policy.uses_atomic_transition() {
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
                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |ws, cx| {
                        still_valid = ws.apply_non_atomic_shrink_pre(
                            geom_token,
                            predicted_cursor_on_capsule,
                            window,
                            cx,
                        );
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
                        ws.sync_cursor_after_non_atomic_shrink(
                            geom_token,
                            cursor_still_on_capsule,
                            window,
                            cx,
                        );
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
                    if let Some(baseline) = ws.apply_atomic_shrink_pre(geom_token, window, cx) {
                        still_valid = true;
                        post_resize_baseline = baseline;
                    }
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
                    ws.finish_atomic_shrink_state(geom_token, cursor_still_on_capsule, window, cx);
                });
                window.refresh();
            });
        }));
    }

    /// Applies non-atomic pre-shrink workspace state; returns false when geometry is stale.
    fn apply_non_atomic_shrink_pre(
        &mut self,
        geom_token: u64,
        predicted_cursor_on_capsule: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if self.geom_gen != geom_token {
            return false;
        }
        if crate::is_main_window_user_resizing() {
            let _ = self.cancel_pending_geometry();
            self.stage = FloatingStage::FullPanel;
            self.hover_expanded_panel = false;
            self.sync_stage_min_visual_size(cx);
            cx.notify();
            return false;
        }
        if self.page == ActivePage::Settings {
            self.page = ActivePage::History;
        }
        self.stage = FloatingStage::MiniCapsuleIdle;
        self.retire_workspace(window, cx);
        self.locked_shell_rect = None;
        self.locked_shell_hide_content = false;
        self.pending_stage_transition = false;
        self.is_pointer_over = predicted_cursor_on_capsule;
        self.suppress_hover_until_leave = predicted_cursor_on_capsule;
        if !predicted_cursor_on_capsule {
            self.hover_entered_at = None;
        }
        self.capsule_scale_spring = Some((
            SpringState::with_velocity(1.0, 1.0, -2.5, SpringConfig::capsule_bounce()),
            Instant::now(),
        ));
        self.ports.shell().mark_trigger_hidden();
        cx.notify();
        true
    }

    /// Syncs hover pointer state and schedules the next animation frame after non-atomic shrink.
    fn sync_cursor_after_non_atomic_shrink(
        &mut self,
        geom_token: u64,
        cursor_still_on_capsule: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.geom_gen != geom_token {
            return;
        }
        if self.is_pointer_over != cursor_still_on_capsule {
            self.is_pointer_over = cursor_still_on_capsule;
            self.suppress_hover_until_leave = cursor_still_on_capsule;
            if !cursor_still_on_capsule {
                self.hover_entered_at = None;
            }
            cx.notify();
        }
        self.schedule_animation_frame(window, cx);
    }

    /// Applies atomic pre-shrink workspace state and returns the post-resize render baseline.
    fn apply_atomic_shrink_pre(
        &mut self,
        geom_token: u64,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<u64> {
        if self.geom_gen != geom_token {
            return None;
        }
        if crate::is_main_window_user_resizing() {
            let _ = self.cancel_pending_geometry();
            self.stage = FloatingStage::FullPanel;
            self.hover_expanded_panel = false;
            self.sync_stage_min_visual_size(cx);
            cx.notify();
            return None;
        }
        if self.page == ActivePage::Settings {
            self.page = ActivePage::History;
        }
        self.stage = FloatingStage::MiniCapsuleIdle;
        self.retire_workspace(window, cx);
        self.locked_shell_rect = None;
        self.locked_shell_hide_content = false;
        let baseline = self.render_count;
        self.ports.shell().mark_trigger_hidden();
        cx.notify();
        Some(baseline)
    }

    /// Finalizes pointer, hover suppression, and spring state after atomic shrink placement.
    fn finish_atomic_shrink_state(
        &mut self,
        geom_token: u64,
        cursor_still_on_capsule: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.geom_gen != geom_token {
            return;
        }
        self.pending_stage_transition = false;
        self.is_pointer_over = cursor_still_on_capsule;
        self.suppress_hover_until_leave = cursor_still_on_capsule;
        if !cursor_still_on_capsule {
            self.hover_entered_at = None;
        }
        self.capsule_scale_spring = Some((
            SpringState::with_velocity(1.0, 1.0, -2.5, SpringConfig::capsule_bounce()),
            Instant::now(),
        ));
        self.schedule_animation_frame(window, cx);
        cx.notify();
    }

    /// Migrates the workspace's docked or free capsule placement from `prev_work` onto `dst_work`
    /// so subsequent collapses fold in-place on the new display without snapping back.
    pub(super) fn migrate_capsule_to_monitor(
        &mut self,
        prev_work: Option<(i32, i32, i32, i32)>,
        dst_work: (i32, i32, i32, i32),
        dst_scale: f32,
    ) -> ScreenRect {
        let phys_cap_margin = (CAPSULE_DOCK_MARGIN_LOGICAL * dst_scale).round() as i32;
        let (migrated_rect, migrated_placement) = migrate_capsule_placement_to_monitor(
            self.capsule_placement,
            prev_work.map(ScreenRect::from_tuple),
            ScreenRect::from_tuple(dst_work),
            phys_cap_margin,
            dst_scale,
        );
        self.capsule_placement = migrated_placement;
        self.free_capsule_panel_offset = None;
        migrated_rect
    }

    /// Resets the history list back to the top latest entry when the floating panel wakes from
    /// hidden or mini-capsule standby state.
    pub(crate) fn reset_history_for_panel_summon(&mut self, cx: &mut Context<'_, Self>) {
        if self.page != ActivePage::History {
            return;
        }
        let dirty = std::mem::replace(&mut self.history_snapshot_dirty, false);
        self.update_history(cx, |h, cx| h.reset_to_top_on_summon(dirty, cx));
    }

    /// Expands cleanly from the floating mini-capsule directly into the full slim or dual-pane
    /// floating panel using pre-committed local `(from_x, from_y) -> (0, 0)` coordinates before
    /// resizing the OS window, eliminating first-frame flashing.
    ///
    /// `summon` is `true` when the view expands on its own (capsule hover or focus); the shell's
    /// summon paths pass `false` because they already started the input session.
    pub fn restore_full_panel(
        &mut self,
        allow_expand: bool,
        from_hover: bool,
        summon: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.ports.engine().set_ui_visible(true);
        self.ports.sync().notify_panel_summoned_for_sync();
        self.restore_panel_after_summon_notification(allow_expand, from_hover, summon, window, cx);
    }

    /// Restores the view after the caller has published the summon to the engine and sync worker.
    pub(super) fn restore_panel_after_summon_notification(
        &mut self,
        allow_expand: bool,
        from_hover: bool,
        summon: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let now = Instant::now();
        if !from_hover {
            self.is_focused = true;
            self.hover_expanded_panel = false;
        }
        self.hover_entered_at = None;
        self.hover_left_at = None;
        self.capsule_hover_pop_start = None;
        self.capsule_scale_spring = None;

        if self.try_morph_reopen_full_panel(allow_expand, from_hover, summon, now, window, cx) {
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
        if self.mount_workspace(window, cx) {
            self.history_snapshot_dirty = false;
        } else {
            self.reset_history_for_panel_summon(cx);
        }
        self.ports.shell().mark_trigger_shown();

        let target_w = if self.page == ActivePage::Settings || !self.workspace_is_slim(cx) {
            self.dual_width()
        } else {
            self.slim_width()
        };
        let capsule_scale = window.scale_factor().max(0.5);
        let win_handle = window.window_handle();

        let cfg = self.ports.config().snapshot_config();
        let platform = Arc::clone(&self.platform);
        let opening_settings = self.page == ActivePage::Settings;
        let panel_summon = self.panel_policy.summon(opening_settings, from_hover);
        let use_passive_key_hook =
            panel_summon != SummonKind::Active && self.panel_policy.session().passive_capture;
        let summon_kind = summon.then_some(panel_summon);
        (self.on_action)(ShellAction::CapsuleExpandStarted {
            summon_kind,
            geom_token,
        });
        let shown_sink = Rc::clone(&self.on_action);
        if opening_settings {
            request_active_input_promotion();
        } else if use_passive_key_hook {
            self.is_focused = false;
        }
        let keep_topmost = cbx_shell_fsm::resolve_visible_panel_topmost(
            opening_settings,
            self.ports.shell().has_active_modal_dialog(),
            self.window_pinned,
        );
        let primary_logical = cx.primary_display().map(|d| {
            let b = d.bounds();
            (f32::from(b.size.width), f32::from(b.size.height))
        });

        let RestorePanelGeometry {
            target_panel_origin,
            target_scale,
            target_h,
            phys_w,
            phys_h,
            phys_margin,
            from_x,
            from_y,
        } = self.resolve_restore_panel_geometry(
            from_hover,
            target_w,
            capsule_scale,
            primary_logical,
            &cfg,
        );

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
                        ws.update_history(cx, |h, cx| {
                            h.apply_nonblocking_summon_projection(cx, false);
                        });
                    }
                    // An explicit history summon needs an opaque, interactive first frame.
                    // Keep the spatial transition for hover and settings navigation.
                    ws.shell_morph = (from_hover || opening_settings).then(|| {
                        ShellMorphAnim::new(
                            (from_x, from_y, start_w, start_h, CAPSULE_IDLE_RADIUS),
                            (0.0, 0.0, target_w, target_h, LayoutSpec::WINDOW_RADIUS),
                            (target_w, target_h),
                            Instant::now(),
                            MotionSpec::FULL_EXPAND_MS,
                        )
                        .with_fade(true)
                    });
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
            if !placed {
                let _ = win_handle.update(cx, |_, window, _| {
                    resize_visual_window(window, target_w, target_h);
                });
            }

            let ready_for_paint = win_handle
                .update(cx, |_, window, cx| {
                    let mut active_gen = false;
                    let _ = this.update(cx, |ws, cx| {
                        if ws.geom_gen != geom_token {
                            return;
                        }
                        active_gen = true;
                        if opening_settings {
                            if let Some(settings) = ws.settings_view() {
                                settings.update(cx, |s, cx| s.focus_self(window, cx));
                            }
                        } else if !from_hover && !use_passive_key_hook {
                            ws.update_history(cx, |h, cx| {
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
                    active_gen
                })
                .unwrap_or(false);
            // Flush after focus, animation, and the refresh are ready. Some backends repaint
            // synchronously here, while others rely on the scheduled refresh.
            if placed && ready_for_paint {
                platform.window_frame.flush_main_window_paint();
            }
            // Perform OS window show/focus changes strictly outside `win_handle.update` so
            // cross-monitor callbacks never re-enter an active GPUI `App` borrow.
            let still_active = ready_for_paint
                && this
                    .read_with(cx, |ws, _| ws.geom_gen == geom_token)
                    .unwrap_or(false);
            if still_active {
                if panel_summon == SummonKind::Active {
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
                shown_sink(ShellAction::CapsuleExpandShown(geom_token));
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
        self.was_slim_before_settings = self.workspace_is_slim(cx);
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
            if let Some(settings_view) = self.settings_view() {
                settings_view.update(cx, |s, cx| match target {
                    SettingsOpenTarget::Default => s.refresh_platform_capabilities(cx),
                    SettingsOpenTarget::Tab(tab) => s.select_tab(tab, cx),
                    SettingsOpenTarget::ReleaseNotesExpanded => s.open_release_notes_expanded(cx),
                });
            }
            return;
        }
        self.commit_user_resize_if_armed(window, cx);
        request_active_input_promotion();
        let slim_now = self.workspace_is_slim(cx);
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
        let slim_restore = self.workspace_is_slim(cx);
        let need_refresh = self.history_snapshot_dirty;
        self.history_snapshot_dirty = false;
        let palette = self.rendered_palette.clone();
        self.update_history(cx, |h, cx| {
            h.set_animated_palette(palette, cx);
            if need_refresh {
                h.apply_nonblocking_summon_projection(cx, false);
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
            let work_area = self.platform.display.main_window_monitor_work_area();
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
#[path = "capsule_morph_tests.rs"]
mod tests;
