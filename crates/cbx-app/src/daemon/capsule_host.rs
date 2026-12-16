//! Zero-GPU resident native standby mini-capsule and mouse-hold coordinator for the thin daemon.
//!
//! Keeps standby RAM in the single-digit MiB range while presenting a pixel-accurate native
//! liquid-glass floating edge capsule whenever the ephemeral GPUI UI worker is exited, reusing
//! `cbx-shell-fsm` magnetic edge snapping and fullscreen visibility policies.

use std::time::{Duration, Instant};

use cbx_model::{
    AppConfig, CapsuleExpandTrigger, PlatformCapabilities, ThemeMode, WindowBlurBehavior,
};
use cbx_platform::{
    NativeCapsuleController, NativeCapsuleEvent, NativeCapsuleStyle, PlatformBundle,
};
use cbx_shell_fsm::{
    CapsulePlacement, DragVelocityTracker, MouseHoldOutcome, MouseHoldTriggerFsm, ScreenRect,
    compute_capsule_snap_after_drag_with_velocity, compute_resting_capsule_bounds,
};

const FULLSCREEN_POLL_INTERVAL: Duration = Duration::from_millis(450);
const CAPSULE_DOCK_MARGIN_LOGICAL: f32 = 10.0;
const CAPSULE_SNAP_THRESHOLD_LOGICAL: f32 = 42.0;
const CAPSULE_HOVER_OPEN_DELAY_MS: u64 = 140;

/// Actions emitted by [`NativeCapsuleHost`] back to the thin daemon event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapsuleHostAction {
    /// Summon or show the full floating history panel in an ephemeral UI worker.
    SummonPanel,
    /// Persist a new capsule resting origin after the user finishes dragging and snapping it.
    PersistOrigin { x: i32, y: i32 },
}

/// Resolves whether the native standby capsule should render with its dark optical-glass palette.
pub(crate) fn resolve_native_capsule_is_dark(cfg: &AppConfig, explicit_hint: Option<bool>) -> bool {
    match cfg.theme_mode {
        ThemeMode::AlwaysDark => true,
        ThemeMode::AlwaysLight => false,
        ThemeMode::System => explicit_hint.unwrap_or(false),
    }
}

/// Evaluates whether the native standby mini-capsule should currently be visible on screen.
pub(crate) fn should_show_native_standby_capsule(
    cfg: &AppConfig,
    caps: &PlatformCapabilities,
    worker_panel_active: bool,
    hidden_for_fullscreen: bool,
) -> bool {
    caps.supports_native_standby_capsule()
        && cfg.effective_blur_behavior(caps) == WindowBlurBehavior::DockRightCapsule
        && !worker_panel_active
        && !hidden_for_fullscreen
}

/// Computes the concrete [`NativeCapsuleStyle`] matching `cbx-shell-fsm`'s resting capsule bounds
/// (or exact handoff coordinates received from the exiting ephemeral UI worker).
fn build_capsule_style_from_state(
    cfg: &AppConfig,
    visible: bool,
    is_dark: bool,
    paused: bool,
    queue_remaining: usize,
    bounds: (i32, i32, i32, i32),
) -> NativeCapsuleStyle {
    NativeCapsuleStyle {
        visible,
        is_dark,
        visual_x: bounds.0,
        visual_y: bounds.1,
        visual_w: bounds.2.max(24),
        visual_h: bounds.3.max(24),
        expand_on_hover: cfg.capsule_expand_trigger == CapsuleExpandTrigger::Hover,
        hover_open_delay_ms: CAPSULE_HOVER_OPEN_DELAY_MS,
        queue_remaining,
        paused,
        ui_scale_percent: cfg.normalized_ui_scale_percent(),
        hide_from_screen_capture: cfg.hide_from_screen_capture,
    }
}

/// Resident daemon coordinator managing the native zero-GPU standby mini-capsule and mouse-hold
/// summon trigger when the ephemeral GPUI UI worker is not running.
pub(crate) struct NativeCapsuleHost {
    controller: Option<Box<dyn NativeCapsuleController>>,
    placement: CapsulePlacement,
    handoff_bounds: Option<(i32, i32, i32, i32)>,
    last_dark_hint: Option<bool>,
    worker_panel_active: bool,
    hidden_for_fullscreen: bool,
    queue_remaining: usize,
    paused: bool,
    dragging: bool,
    drag_velocity: DragVelocityTracker,
    last_fullscreen_check: Instant,
    mouse_hold_fsm: MouseHoldTriggerFsm,
    mouse_hold_epoch: Instant,
}

impl NativeCapsuleHost {
    pub(crate) fn new(
        platform: &PlatformBundle,
        cfg: &AppConfig,
        caps: &PlatformCapabilities,
        worker_panel_active: bool,
    ) -> Self {
        let controller = if caps.supports_native_standby_capsule() {
            match platform.desktop.create_native_capsule() {
                Ok(ctrl) => ctrl,
                Err(err) => {
                    tracing::warn!(error = %err, "failed to create native standby mini-capsule");
                    None
                }
            }
        } else {
            None
        };

        let mut host = Self {
            controller,
            placement: CapsulePlacement::default(),
            handoff_bounds: None,
            last_dark_hint: None,
            worker_panel_active,
            hidden_for_fullscreen: false,
            queue_remaining: 0,
            paused: false,
            dragging: false,
            drag_velocity: DragVelocityTracker::new(),
            last_fullscreen_check: Instant::now()
                .checked_sub(FULLSCREEN_POLL_INTERVAL)
                .unwrap_or_else(Instant::now),
            mouse_hold_fsm: MouseHoldTriggerFsm::new(),
            mouse_hold_epoch: Instant::now(),
        };
        if let Some((rx, ry)) = cfg
            .remembered_capsule_origin
            .or(cfg.remembered_window_origin)
        {
            let scale = platform
                .display
                .monitor_scale_factor_at(rx, ry)
                .unwrap_or(1.0)
                .max(0.5);
            if let Some(work_tuple) = platform.display.monitor_work_area_at(rx, ry) {
                let work = ScreenRect::from_tuple(work_tuple);
                let (w, h) = host.placement.capsule_physical_size(scale);
                if cfg.auto_edge_snap {
                    let phys_margin = (CAPSULE_DOCK_MARGIN_LOGICAL * scale).round() as i32;
                    let snap_phys = (CAPSULE_SNAP_THRESHOLD_LOGICAL * scale).round() as i32;
                    let restored = compute_capsule_snap_after_drag_with_velocity(
                        ScreenRect::new(rx, ry, rx.saturating_add(w), ry.saturating_add(h)),
                        work,
                        phys_margin,
                        snap_phys,
                        scale,
                        (0.0, 0.0),
                    );
                    host.placement = restored.placement;
                    host.handoff_bounds = Some((
                        restored.vis_x,
                        restored.vis_y,
                        restored.phys_w,
                        restored.phys_h,
                    ));
                } else {
                    let max_x = work.right.saturating_sub(w).max(work.left);
                    let max_y = work.bottom.saturating_sub(h).max(work.top);
                    let clamped_x = rx.clamp(work.left, max_x);
                    let clamped_y = ry.clamp(work.top, max_y);
                    host.handoff_bounds = Some((clamped_x, clamped_y, w, h));
                }
            }
        }
        host.sync_visuals(platform, cfg, caps);
        host
    }

    /// Returns `true` when the native standby capsule is currently visible on screen.
    pub(crate) fn is_visible(&self, cfg: &AppConfig, caps: &PlatformCapabilities) -> bool {
        self.controller.is_some()
            && should_show_native_standby_capsule(
                cfg,
                caps,
                self.worker_panel_active,
                self.hidden_for_fullscreen,
            )
    }

    /// Returns `true` when the native capsule is currently being dragged or a mouse-hold gesture
    /// is armed so the daemon event loop polls at interactive cadence.
    pub(crate) fn needs_fast_poll(&self, cfg: &AppConfig) -> bool {
        self.dragging || (!self.worker_panel_active && cfg.mouse_trigger_button.is_enabled())
    }

    pub(crate) fn set_worker_panel_active(
        &mut self,
        active: bool,
        platform: &PlatformBundle,
        cfg: &AppConfig,
        caps: &PlatformCapabilities,
    ) {
        if self.worker_panel_active != active {
            self.worker_panel_active = active;
            self.sync_visuals(platform, cfg, caps);
        }
    }

    /// Handles a zero-flicker deep-standby handoff right before the ephemeral UI worker exits.
    pub(crate) fn accept_standby_handoff(
        &mut self,
        show_native_capsule: bool,
        capsule_bounds: Option<(i32, i32, i32, i32)>,
        is_dark: bool,
        platform: &PlatformBundle,
        cfg: &AppConfig,
        caps: &PlatformCapabilities,
    ) {
        self.last_dark_hint = Some(is_dark);
        if let Some(bounds) = capsule_bounds {
            self.handoff_bounds = Some(bounds);
        }
        self.worker_panel_active = !show_native_capsule;
        self.sync_visuals(platform, cfg, caps);
    }

    pub(crate) fn on_worker_exited(
        &mut self,
        platform: &PlatformBundle,
        cfg: &AppConfig,
        caps: &PlatformCapabilities,
    ) {
        self.worker_panel_active = false;
        self.sync_visuals(platform, cfg, caps);
    }

    pub(crate) fn set_paused(
        &mut self,
        paused: bool,
        platform: &PlatformBundle,
        cfg: &AppConfig,
        caps: &PlatformCapabilities,
    ) {
        if self.paused != paused {
            self.paused = paused;
            self.sync_visuals(platform, cfg, caps);
        }
    }

    pub(crate) fn set_queue_remaining(
        &mut self,
        remaining: usize,
        platform: &PlatformBundle,
        cfg: &AppConfig,
        caps: &PlatformCapabilities,
    ) {
        if self.queue_remaining != remaining {
            self.queue_remaining = remaining;
            self.sync_visuals(platform, cfg, caps);
        }
    }

    pub(crate) fn on_config_reloaded(
        &mut self,
        platform: &PlatformBundle,
        cfg: &AppConfig,
        caps: &PlatformCapabilities,
    ) {
        self.sync_visuals(platform, cfg, caps);
    }

    pub(crate) fn on_history_captured(&mut self) {
        if !self.worker_panel_active
            && !self.hidden_for_fullscreen
            && let Some(ctrl) = self.controller.as_mut()
        {
            ctrl.trigger_capture_pulse();
        }
    }

    pub(crate) fn poll_tick(
        &mut self,
        platform: &PlatformBundle,
        cfg: &AppConfig,
        caps: &PlatformCapabilities,
    ) -> Vec<CapsuleHostAction> {
        let mut actions = Vec::new();
        let now = Instant::now();

        // Fullscreen hide/show synchronization while the native capsule is in charge.
        if !self.worker_panel_active
            && self.controller.is_some()
            && now.saturating_duration_since(self.last_fullscreen_check) >= FULLSCREEN_POLL_INTERVAL
        {
            self.last_fullscreen_check = now;
            let should_hide = cfg.hide_capsule_in_fullscreen
                && cfg.effective_blur_behavior(caps) == WindowBlurBehavior::DockRightCapsule
                && platform.window_focus.is_fullscreen_app_active();
            if should_hide != self.hidden_for_fullscreen {
                self.hidden_for_fullscreen = should_hide;
                self.sync_visuals(platform, cfg, caps);
            }
        }

        // Poll mouse-hold summon trigger while the UI worker is exited.
        if !self.worker_panel_active && cfg.mouse_trigger_button.is_enabled() {
            let button_down = platform
                .input
                .is_mouse_trigger_button_down(cfg.mouse_trigger_button);
            let other_active = platform.input.is_left_mouse_button_down();
            let cursor = button_down
                .then(|| platform.display.cursor_screen_pos())
                .flatten();
            let scale = cursor
                .and_then(|(cx, cy)| platform.display.monitor_scale_factor_at(cx, cy))
                .unwrap_or(1.0)
                .max(0.5);
            let now_ms = now
                .saturating_duration_since(self.mouse_hold_epoch)
                .as_millis() as u64;
            if matches!(
                self.mouse_hold_fsm.tick(
                    button_down,
                    other_active,
                    cursor,
                    now_ms,
                    cfg.mouse_hold_threshold_ms,
                    scale,
                ),
                MouseHoldOutcome::SummonAtCursor { .. }
            ) {
                actions.push(CapsuleHostAction::SummonPanel);
                return actions;
            }
        }

        let Some(ctrl) = self.controller.as_mut() else {
            return actions;
        };

        let mut summon = false;
        let mut finished_drag: Option<(i32, i32)> = None;
        while let Some(ev) = ctrl.poll_event() {
            match ev {
                NativeCapsuleEvent::ExpandRequested => {
                    summon = true;
                }
                NativeCapsuleEvent::DragStarted => {
                    self.dragging = true;
                    self.drag_velocity.reset();
                }
                NativeCapsuleEvent::Dragged {
                    visual_x,
                    visual_y,
                    finished,
                } => {
                    self.drag_velocity.record((visual_x, visual_y), now);
                    if finished {
                        self.dragging = false;
                        finished_drag = Some((visual_x, visual_y));
                    }
                }
            }
        }

        if let Some((vx, vy)) = finished_drag {
            let (snapped_x, snapped_y) = self.apply_drag_snap(vx, vy, now, platform, cfg, caps);
            actions.push(CapsuleHostAction::PersistOrigin {
                x: snapped_x,
                y: snapped_y,
            });
        }

        if summon {
            actions.push(CapsuleHostAction::SummonPanel);
        }
        actions
    }

    fn apply_drag_snap(
        &mut self,
        vis_x: i32,
        vis_y: i32,
        now: Instant,
        platform: &PlatformBundle,
        cfg: &AppConfig,
        caps: &PlatformCapabilities,
    ) -> (i32, i32) {
        let scale = platform
            .display
            .monitor_scale_factor_at(vis_x, vis_y)
            .unwrap_or(1.0)
            .max(0.5);
        let work_tuple = platform
            .display
            .monitor_work_area_at(vis_x, vis_y)
            .or_else(|| platform.display.cursor_monitor_work_area())
            .unwrap_or((0, 0, 1440, 900));
        let work = ScreenRect::from_tuple(work_tuple);
        let (cur_w, cur_h) = self
            .handoff_bounds
            .map(|(_, _, w, h)| (w, h))
            .unwrap_or_else(|| self.placement.capsule_physical_size(scale));
        let (final_x, final_y, final_w, final_h) = if cfg.auto_edge_snap {
            let cur_rect = ScreenRect::new(
                vis_x,
                vis_y,
                vis_x.saturating_add(cur_w),
                vis_y.saturating_add(cur_h),
            );
            let phys_margin = (CAPSULE_DOCK_MARGIN_LOGICAL * scale).round() as i32;
            let snap_phys = (CAPSULE_SNAP_THRESHOLD_LOGICAL * scale).round() as i32;
            let vel = self.drag_velocity.velocity_px_per_sec(now);
            let outcome = compute_capsule_snap_after_drag_with_velocity(
                cur_rect,
                work,
                phys_margin,
                snap_phys,
                scale,
                vel,
            );
            self.placement = outcome.placement;
            (outcome.vis_x, outcome.vis_y, outcome.phys_w, outcome.phys_h)
        } else {
            let max_x = work.right.saturating_sub(cur_w).max(work.left);
            let max_y = work.bottom.saturating_sub(cur_h).max(work.top);
            (
                vis_x.clamp(work.left, max_x),
                vis_y.clamp(work.top, max_y),
                cur_w,
                cur_h,
            )
        };
        self.handoff_bounds = Some((final_x, final_y, final_w, final_h));
        self.sync_visuals(platform, cfg, caps);
        (final_x, final_y)
    }

    fn resolve_bounds(&mut self, platform: &PlatformBundle) -> (i32, i32, i32, i32) {
        if let Some(bounds) = self.handoff_bounds {
            return bounds;
        }
        let work_tuple = platform
            .display
            .cursor_monitor_work_area()
            .unwrap_or((0, 0, 1440, 900));
        let work = ScreenRect::from_tuple(work_tuple);
        let scale = platform
            .display
            .monitor_scale_factor_at(work.center_x(), work.center_y())
            .unwrap_or(1.0)
            .max(0.5);
        let phys_margin = (CAPSULE_DOCK_MARGIN_LOGICAL * scale).round() as i32;
        let (x, y, w, h, updated) =
            compute_resting_capsule_bounds(work, self.placement, phys_margin, scale);
        self.placement = updated;
        (x, y, w, h)
    }

    fn sync_visuals(
        &mut self,
        platform: &PlatformBundle,
        cfg: &AppConfig,
        caps: &PlatformCapabilities,
    ) {
        if self.controller.is_none() {
            return;
        }
        let visible = should_show_native_standby_capsule(
            cfg,
            caps,
            self.worker_panel_active,
            self.hidden_for_fullscreen,
        );
        let bounds = self.resolve_bounds(platform);
        let is_dark = resolve_native_capsule_is_dark(cfg, self.last_dark_hint);
        let style = build_capsule_style_from_state(
            cfg,
            visible,
            is_dark,
            self.paused,
            self.queue_remaining,
            bounds,
        );
        if let Some(ctrl) = self.controller.as_mut() {
            ctrl.sync(&style);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_standby_capsule_visibility_tracks_capability_blur_mode_worker_and_fullscreen() {
        let mac = PlatformCapabilities::macos_cocoa(true);
        let linux = PlatformCapabilities::linux_x11();
        let dock_cfg = AppConfig {
            blur_behavior: WindowBlurBehavior::DockRightCapsule,
            ..AppConfig::default()
        };
        let hide_cfg = AppConfig {
            blur_behavior: WindowBlurBehavior::AutoHide,
            ..AppConfig::default()
        };

        assert!(should_show_native_standby_capsule(
            &dock_cfg, &mac, false, false
        ));
        assert!(!should_show_native_standby_capsule(
            &dock_cfg, &mac, true, false
        ));
        assert!(!should_show_native_standby_capsule(
            &dock_cfg, &mac, false, true
        ));
        assert!(!should_show_native_standby_capsule(
            &hide_cfg, &mac, false, false
        ));
        assert!(!should_show_native_standby_capsule(
            &dock_cfg, &linux, false, false
        ));
    }

    #[test]
    fn native_capsule_theme_resolution_respects_explicit_and_system_modes() {
        let mut cfg = AppConfig {
            theme_mode: ThemeMode::AlwaysDark,
            ..AppConfig::default()
        };
        assert!(resolve_native_capsule_is_dark(&cfg, Some(false)));

        cfg.theme_mode = ThemeMode::AlwaysLight;
        assert!(!resolve_native_capsule_is_dark(&cfg, Some(true)));

        cfg.theme_mode = ThemeMode::System;
        assert!(resolve_native_capsule_is_dark(&cfg, Some(true)));
        assert!(!resolve_native_capsule_is_dark(&cfg, Some(false)));
        assert!(!resolve_native_capsule_is_dark(&cfg, None));
    }
}
