//! Morph-reopen and geometry helpers for restoring the full floating panel from the capsule.

use std::sync::Arc;
use std::time::Instant;

use cbx_domain::{AppConfig, LayoutSpec};
use cbx_shell_fsm::{
    DOCK_MARGIN_LOGICAL, ScreenRect, clamp_height_to_work_area, compute_panel_bounds_from_capsule,
    estimate_display_scale_factor,
};
use cbx_ui_primitives::MotionSpec;
use gpui_kit::{Context, Window};

use crate::capsule::{CAPSULE_IDLE_HEIGHT, CAPSULE_IDLE_WIDTH};
use crate::effect_executor::{
    is_cross_monitor_cursor_summon, resolve_panel_placement_with_platform,
};
use crate::layout_transition::ShellMorphAnim;
use crate::{ActivePage, AppWorkspaceView, CAPSULE_IDLE_RADIUS, FloatingStage, ShellAction};

/// Physical window bounds and capsule-relative morph offsets for a standby panel restore.
pub(super) struct RestorePanelGeometry {
    pub(super) target_panel_origin: Option<(i32, i32)>,
    pub(super) target_scale: f32,
    pub(super) target_h: f32,
    pub(super) phys_w: i32,
    pub(super) phys_h: i32,
    pub(super) phys_margin: i32,
    pub(super) from_x: f32,
    pub(super) from_y: f32,
}

impl AppWorkspaceView {
    /// Re-opens an already-full panel that is closing to the capsule by morphing from the
    /// current sampled shell rect; returns `false` when the standby expand path should run.
    pub(super) fn try_morph_reopen_full_panel(
        &mut self,
        allow_expand: bool,
        from_hover: bool,
        summon: bool,
        now: Instant,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !(allow_expand
            && self.stage == FloatingStage::FullPanel
            && (self.shell_morph.is_some_and(|m| m.is_closing_to_idle())
                || self.locked_shell_rect.is_some()))
        {
            return false;
        }
        let cross_monitor_summon = !from_hover
            && is_cross_monitor_cursor_summon(
                self.platform.as_ref(),
                self.ports
                    .config()
                    .snapshot_config()
                    .portable
                    .follow_cursor_monitor,
            );
        if cross_monitor_summon {
            let _ = self.cancel_pending_geometry();
            self.stage = FloatingStage::MiniCapsuleIdle;
            return false;
        }
        self.suppress_hover_until_leave = false;
        self.reset_history_for_panel_summon(cx);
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
        self.ports.shell().mark_trigger_shown();
        let target_w = if self.page == ActivePage::Settings || !self.workspace_is_slim(cx) {
            self.dual_width()
        } else {
            self.slim_width()
        };
        let target_h = self.base_height_for_monitor(window.scale_factor());
        if from_hover {
            self.hover_expanded_panel = true;
        }
        if summon {
            // The window never left the screen: bind summon and immediate visibility atomically.
            (self.on_action)(ShellAction::ExpandSummonImmediate(
                self.geom_gen,
                self.panel_policy
                    .summon(self.page == ActivePage::Settings, from_hover),
            ));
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
        true
    }

    /// Resolves target panel origin, physical bounds, and capsule-relative morph offsets from
    /// the configured popup placement, cross-monitor cursor target, or current visual rect.
    pub(super) fn resolve_restore_panel_geometry(
        &mut self,
        from_hover: bool,
        target_w: f32,
        capsule_scale: f32,
        primary_logical: Option<(f32, f32)>,
        cfg: &AppConfig,
    ) -> RestorePanelGeometry {
        let platform = Arc::clone(&self.platform);
        let cap_work = platform.display.main_window_monitor_work_area();
        let cross_cursor_work = (!from_hover && cfg.portable.follow_cursor_monitor)
            .then(|| platform.display.cursor_monitor_work_area())
            .flatten()
            .filter(|&cw| Some(cw) != cap_work);

        let (
            target_panel_origin,
            target_scale,
            target_h,
            phys_w,
            phys_h,
            phys_margin,
            from_x,
            from_y,
        ) = if cbx_shell_fsm::placement::uses_popup_policy(
            cfg.portable.popup_position,
            from_hover,
            cfg.window.remembered_window_origin,
        ) {
            let (placement, _) = resolve_panel_placement_with_platform(
                platform.as_ref(),
                cfg.portable.popup_position,
                cfg.portable.follow_cursor_monitor,
                cfg.window.remembered_window_origin,
                target_w,
                self.base_height(),
                None,
                capsule_scale,
                primary_logical,
            );
            if let Some(dst_work) = placement.target_work_area
                && Some(dst_work) != cap_work
            {
                let _ = self.migrate_capsule_to_monitor(cap_work, dst_work, placement.scale);
            }
            if let Some((px_x, px_y)) = placement.visual_origin {
                let offset = platform
                    .window_frame
                    .main_window_visual_origin()
                    .filter(|_| from_hover && placement.target_work_area == cap_work)
                    .map_or((0.0, 0.0), |(x, y)| {
                        (
                            x.saturating_sub(px_x) as f32 / placement.scale,
                            y.saturating_sub(px_y) as f32 / placement.scale,
                        )
                    });
                (
                    Some((px_x, px_y)),
                    placement.scale,
                    placement.logical_h,
                    placement.phys_w,
                    placement.phys_h,
                    placement.phys_margin,
                    offset.0,
                    offset.1,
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
        } else if let Some(cwork) = cross_cursor_work {
            let probe_x = cwork.0.saturating_add(cwork.2.saturating_sub(cwork.0) / 2);
            let probe_y = cwork.1.saturating_add(cwork.3.saturating_sub(cwork.1) / 2);
            let dst_scale = platform
                .display
                .monitor_scale_factor_at(probe_x, probe_y)
                .unwrap_or_else(|| {
                    if primary_logical.is_some() {
                        estimate_display_scale_factor(cwork, primary_logical)
                    } else {
                        capsule_scale
                    }
                })
                .max(0.5);
            let h = clamp_height_to_work_area(self.base_height(), Some(cwork), dst_scale);
            let pw = (target_w * dst_scale).round() as i32;
            let ph = (h * dst_scale).round() as i32;
            let pm = (DOCK_MARGIN_LOGICAL * dst_scale).round() as i32;
            let migrated_cap_rect = self.migrate_capsule_to_monitor(cap_work, cwork, dst_scale);
            let (px_x, px_y, new_free_offset) = compute_panel_bounds_from_capsule(
                migrated_cap_rect,
                ScreenRect::from_tuple(cwork),
                self.capsule_placement,
                None,
                pw,
                ph,
                pm,
            );
            if new_free_offset.is_some() {
                self.free_capsule_panel_offset = new_free_offset;
            }
            let lx = (migrated_cap_rect.left - px_x) as f32 / dst_scale;
            let ly = (migrated_cap_rect.top - px_y) as f32 / dst_scale;
            (Some((px_x, px_y)), dst_scale, h, pw, ph, pm, lx, ly)
        } else if let (Some(cap_rect), Some(work)) =
            (platform.window_frame.main_window_visual_rect(), cap_work)
        {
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
        RestorePanelGeometry {
            target_panel_origin,
            target_scale,
            target_h,
            phys_w,
            phys_h,
            phys_margin,
            from_x,
            from_y,
        }
    }
}
