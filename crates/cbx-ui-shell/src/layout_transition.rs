//! Slim <-> dual-pane spring drawer transitions, settings page cross-fades, global 280ms
//! theme palette interpolation, and VSync animation frame stepping.

use std::sync::Arc;
use std::time::Instant;

use cbx_domain::LayoutSpec;
use cbx_shell_fsm::{DOCK_MARGIN_LOGICAL, compute_slim_collapse_target};
use cbx_ui_primitives::{
    MotionSpec, SpringConfig, SpringState, ThemePalette, ThemeSignature, ease_out_expo_cubic,
    lerp_f32, sync_component_theme,
};
use gpui_kit::{Context, Window};

use crate::capsule::CAPSULE_PULSE_MS;
use crate::effect_executor::{PanelPlaceSpec, place_panel_and_wait};
use crate::{ActivePage, AppWorkspaceView, FloatingStage};
use cbx_ui_core::platform_bridge::global_platform_bundle;
use cbx_ui_history::DrawerTransitionVisual;

/// Deferred native window action executed atomically when a closing `ShellMorphAnim` reaches `1.0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum MorphCompletion {
    None,
    /// Shrinks the native window to `(capsule_w, capsule_h)` at `target_vis_origin` and plays
    /// the landing settle bounce.
    ShrinkToCapsuleIdle {
        target_vis_origin: Option<(i32, i32)>,
        capsule_w: f32,
        capsule_h: f32,
    },
    /// Shrinks the native window to `(target_width, target_height)` at `target_origin` after a
    /// zero-reflow pure-GPU shell morph (`Dual -> Slim`, `Settings -> Slim`, or custom widened slim).
    ShrinkToPanel {
        target_origin: Option<(i32, i32)>,
        target_width: f32,
        target_height: f32,
    },
}

/// Destination mode for atomic freeze-curtain drawer expansion (`Slim -> Dual` or `Slim -> Settings`).
#[derive(Debug, Clone, Copy)]
pub(super) enum AtomicDrawerExpandTarget {
    HistoryDual { animate: bool },
    Settings,
}

/// Continuous slim <-> dual drawer interpolation parameters carried by `ShellMorphAnim`.
#[derive(Debug, Clone, Copy)]
pub(super) struct FluidDrawerSpec {
    pub(super) from_open: f32,
    pub(super) to_open: f32,
    pub(super) slim_w: f32,
    pub(super) dual_w: f32,
}

/// Unified zero-reflow pure-GPU morph transition (`x`, `y`, `width`, `height`, `radius`, `opacity`)
/// shared across capsule <-> panel, slim <-> dual, and slim <-> settings transitions.
#[derive(Debug, Clone, Copy)]
pub(super) struct ShellMorphAnim {
    pub(super) from_x: f32,
    pub(super) from_y: f32,
    pub(super) from_w: f32,
    pub(super) from_h: f32,
    pub(super) from_r: f32,
    pub(super) to_x: f32,
    pub(super) to_y: f32,
    pub(super) to_w: f32,
    pub(super) to_h: f32,
    pub(super) to_r: f32,
    pub(super) inner_w: f32,
    pub(super) inner_h: f32,
    pub(super) fade_content: bool,
    pub(super) fluid_drawer: Option<FluidDrawerSpec>,
    pub(super) hold_at_start: bool,
    pub(super) glide_window: Option<((i32, i32), (i32, i32))>,
    pub(super) completion: MorphCompletion,
    pub(super) spring: Option<SpringState>,
    pub(super) last_step_at: Instant,
    pub(super) started_at: Instant,
    pub(super) duration_ms: f32,
}

impl ShellMorphAnim {
    pub(super) fn new(
        from_rect: (f32, f32, f32, f32, f32),
        to_rect: (f32, f32, f32, f32, f32),
        inner_size: (f32, f32),
        now: Instant,
        duration_ms: f32,
    ) -> Self {
        Self {
            from_x: from_rect.0,
            from_y: from_rect.1,
            from_w: from_rect.2,
            from_h: from_rect.3,
            from_r: from_rect.4,
            to_x: to_rect.0,
            to_y: to_rect.1,
            to_w: to_rect.2,
            to_h: to_rect.3,
            to_r: to_rect.4,
            inner_w: inner_size.0,
            inner_h: inner_size.1,
            fade_content: false,
            fluid_drawer: None,
            hold_at_start: false,
            glide_window: None,
            completion: MorphCompletion::None,
            spring: None,
            last_step_at: now,
            started_at: now,
            duration_ms,
        }
    }

    pub(super) fn with_fade(mut self, fade: bool) -> Self {
        self.fade_content = fade;
        self
    }

    pub(super) fn with_drawer(mut self, spec: FluidDrawerSpec) -> Self {
        self.fluid_drawer = Some(spec);
        self
    }

    pub(super) fn with_hold(mut self, hold: bool) -> Self {
        self.hold_at_start = hold;
        self
    }

    pub(super) fn with_glide(mut self, glide: Option<((i32, i32), (i32, i32))>) -> Self {
        self.glide_window = glide;
        self
    }

    pub(super) fn with_completion(mut self, completion: MorphCompletion) -> Self {
        self.completion = completion;
        self
    }

    pub(super) fn with_spring(mut self, spring: SpringState) -> Self {
        self.spring = Some(spring);
        self
    }

    fn lerp_frame(&self, p: f32, done: bool) -> (f32, f32, f32, f32, f32, f32, bool) {
        (
            lerp_f32(self.from_x, self.to_x, p),
            lerp_f32(self.from_y, self.to_y, p),
            lerp_f32(self.from_w, self.to_w, p),
            lerp_f32(self.from_h, self.to_h, p),
            lerp_f32(self.from_r, self.to_r, p),
            p,
            done,
        )
    }

    pub(super) fn raw_progress(&self, now: Instant) -> f32 {
        if self.hold_at_start {
            return 0.0;
        }
        (now.saturating_duration_since(self.started_at).as_secs_f32() * 1000.0 / self.duration_ms)
            .clamp(0.0, 1.0)
    }

    pub(super) fn is_closing_to_idle(&self) -> bool {
        matches!(self.completion, MorphCompletion::ShrinkToCapsuleIdle { .. })
    }

    /// Evaluates the current spring velocity (in normalized progress units/sec) for seamless
    /// momentum inheritance when reversing an in-flight drawer transition.
    pub(super) fn current_velocity(&self, now: Instant) -> f32 {
        if self.hold_at_start {
            return 0.0;
        }
        if let Some(mut spring) = self.spring {
            let dt = now
                .saturating_duration_since(self.last_step_at)
                .as_secs_f32();
            if dt > 0.0 {
                spring.step(dt);
            }
            return spring.velocity;
        }
        0.0
    }

    /// Advances the optional physical spring in-place up to `now` and returns the sampled frame.
    pub(super) fn advance(&mut self, now: Instant) -> (f32, f32, f32, f32, f32, f32, bool) {
        if self.hold_at_start {
            self.last_step_at = now;
            return self.lerp_frame(0.0, false);
        }
        if let Some(spring) = self.spring.as_mut() {
            let dt = now
                .saturating_duration_since(self.last_step_at)
                .as_secs_f32();
            self.last_step_at = now;
            let p = spring.step(dt).clamp(0.0, 1.0);
            let done = spring.is_settled()
                || now.saturating_duration_since(self.started_at).as_secs_f32() >= 1.2;
            return self.lerp_frame(p, done);
        }
        self.sample(now)
    }

    pub(super) fn sample(&self, now: Instant) -> (f32, f32, f32, f32, f32, f32, bool) {
        if self.hold_at_start {
            return self.lerp_frame(0.0, false);
        }
        if let Some(mut spring) = self.spring {
            let dt = now
                .saturating_duration_since(self.last_step_at)
                .as_secs_f32();
            let p = if dt > 0.0 {
                spring.step(dt).clamp(0.0, 1.0)
            } else {
                spring.position.clamp(0.0, 1.0)
            };
            let done = spring.is_settled()
                || now.saturating_duration_since(self.started_at).as_secs_f32() >= 1.2;
            return self.lerp_frame(p, done);
        }
        let raw = self.raw_progress(now);
        self.lerp_frame(ease_out_expo_cubic(raw), raw >= 1.0)
    }

    pub(super) fn sample_drawer_visual(&self, now: Instant) -> Option<DrawerTransitionVisual> {
        let spec = self.fluid_drawer?;
        let (_, _, cur_w, _, _, p, _) = self.sample(now);
        Some(DrawerTransitionVisual {
            open: lerp_f32(spec.from_open, spec.to_open, p).clamp(0.0, 1.0),
            current_w: cur_w,
            slim_w: spec.slim_w,
            dual_w: spec.dual_w,
        })
    }
}

/// Bidirectional main-panel <-> settings page transition (`220ms`).
#[derive(Debug, Clone, Copy)]
pub(super) struct PageTransition {
    pub(super) to_settings: bool,
    pub(super) started_at: Instant,
    pub(super) duration_ms: f32,
}

impl PageTransition {
    pub(super) fn raw_progress(&self, now: Instant) -> f32 {
        (now.saturating_duration_since(self.started_at).as_secs_f32() * 1000.0 / self.duration_ms)
            .clamp(0.0, 1.0)
    }

    pub(super) fn eased_progress(&self, now: Instant) -> f32 {
        ease_out_expo_cubic(self.raw_progress(now))
    }
}

/// Global 280ms theme color cross-fade.
#[derive(Debug, Clone)]
pub(super) struct ThemeTransition {
    pub(super) from: ThemePalette,
    pub(super) to: ThemePalette,
    pub(super) started_at: Instant,
    pub(super) duration_ms: f32,
}

/// Sampled shell morph tuple `(x, y, w, h, radius, opacity, fade)`.
type ShellMorphSample = (f32, f32, f32, f32, f32, f32, bool);
/// In-flight morph animation paired with its sample at the toggle timestamp.
type InterruptedShellMorph = (ShellMorphAnim, ShellMorphSample);

/// Snapshot of physical and logical panel metrics shared by compact toggle helpers.
struct ToggleCompactMetrics {
    now: Instant,
    cur_h: f32,
    scale: f32,
    edge_margin_phys: i32,
    dual_w: f32,
    slim_w: f32,
    r: f32,
}

/// Resolved dual-pane and slim bounds used to commit the compact collapse transition.
struct SlimCollapsePrep {
    cur_origin: Option<(i32, i32)>,
    target_origin: Option<(i32, i32)>,
    to_x: f32,
    to_y: f32,
    phys_dual_w: i32,
    phys_cur_h: i32,
    start_dual_w: f32,
    phys_slim_w: i32,
    phys_h: i32,
}

impl AppWorkspaceView {
    pub(super) fn has_active_animations(&self) -> bool {
        self.shell_morph.is_some()
            || self.theme_transition.is_some()
            || self.page_transition.is_some()
            || self.capsule_hover_pop_start.is_some()
            || self.capsule_scale_spring.is_some()
            || self.capsule_pulse_start.is_some()
    }

    /// Schedules a VSync-aligned `window.on_next_frame` callback to step active animations.
    pub(super) fn schedule_animation_frame(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        if self.frame_scheduled || !self.has_active_animations() {
            return;
        }
        self.frame_scheduled = true;
        let weak = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let _ = weak.update(cx, |ws, cx| {
                ws.frame_scheduled = false;
                ws.step_animations(window, cx);
            });
        });
    }

    /// Advances all active VSync shell animations, propagates interpolated theme state
    /// safely outside `render`, and executes completion transitions atomically.
    pub(super) fn step_animations(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let now = Instant::now();

        if let Some(tr) = &self.theme_transition {
            let raw_t = (now.saturating_duration_since(tr.started_at).as_secs_f32() * 1000.0
                / tr.duration_ms)
                .clamp(0.0, 1.0);
            let current = ThemePalette::lerp(&tr.from, &tr.to, ease_out_expo_cubic(raw_t));
            self.rendered_palette = current.clone();
            self.update_history(cx, |h, cx| h.set_animated_palette(current.clone(), cx));
            if let Some(settings) = self.settings_view() {
                settings.update(cx, |s, cx| s.set_animated_palette(current, cx));
            }
            if raw_t >= 1.0 {
                self.theme_transition = None;
            }
        }

        if let Some(mut morph) = self.shell_morph {
            let (_, _, _, _, _, p, done) = morph.advance(now);
            if !done {
                if let Some(drawer_vis) = morph.sample_drawer_visual(now) {
                    self.update_history(cx, |h, cx| h.set_drawer_transition(Some(drawer_vis), cx));
                }
                if let Some(((sx, sy), (ex, ey))) = morph.glide_window {
                    let gx = (sx as f32 + (ex - sx) as f32 * p).round() as i32;
                    let gy = (sy as f32 + (ey - sy) as f32 * p).round() as i32;
                    let geom_token = self.geom_gen;
                    cx.spawn(async move |this, cx| {
                        let still_valid = this
                            .read_with(cx, |ws, _| ws.geom_gen == geom_token)
                            .unwrap_or(false);
                        if still_valid {
                            let _ = global_platform_bundle()
                                .window_frame
                                .move_main_window_visual_to(gx, gy);
                        }
                    })
                    .detach();
                }
                self.shell_morph = Some(morph);
            } else {
                self.shell_morph = None;
                if morph.fluid_drawer.is_some() {
                    self.update_history(cx, |h, cx| h.set_drawer_transition(None, cx));
                }
                match morph.completion {
                    MorphCompletion::None => {}
                    MorphCompletion::ShrinkToCapsuleIdle {
                        target_vis_origin,
                        capsule_w,
                        capsule_h,
                    } => {
                        self.finish_shrink_to_capsule_idle(
                            morph,
                            target_vis_origin,
                            (capsule_w, capsule_h),
                            window,
                            cx,
                        );
                    }
                    MorphCompletion::ShrinkToPanel {
                        target_origin,
                        target_width,
                        target_height,
                    } => {
                        self.finish_shrink_to_panel(
                            morph,
                            target_origin,
                            (target_width, target_height),
                            window,
                            cx,
                        );
                    }
                }
            }
        }

        if let Some(s) = self.capsule_hover_pop_start
            && now.saturating_duration_since(s).as_secs_f32() * 1000.0
                >= MotionSpec::CAPSULE_HOVER_SPRING_MS
        {
            self.capsule_hover_pop_start = None;
        }
        if let Some((mut spring, last_at)) = self.capsule_scale_spring {
            spring.step(now.saturating_duration_since(last_at).as_secs_f32());
            self.capsule_scale_spring = (!spring.is_settled()).then_some((spring, now));
        }
        if let Some(s) = self.capsule_pulse_start
            && now.saturating_duration_since(s).as_secs_f32() * 1000.0 >= CAPSULE_PULSE_MS
        {
            self.capsule_pulse_start = None;
        }

        if let Some(tr) = self.page_transition
            && tr.raw_progress(now) >= 1.0
        {
            self.page_transition = None;
            if !tr.to_settings && self.page == ActivePage::History {
                self.clear_settings();
            }
        }

        if self.has_active_animations() {
            self.schedule_animation_frame(window, cx);
        }
        cx.notify();
    }

    /// Performs a zero-reflow pure-GPU `ShellMorphAnim` drawer toggle between slim and dual-pane
    /// modes (`180ms`), supporting edge-docked atomic freeze-curtain handoffs, mid-animation
    /// seamless momentum reversals, high-DPI physical metrics, and custom width preservation.
    pub fn toggle_compact_animated(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.page != ActivePage::History || self.stage != FloatingStage::FullPanel {
            return;
        }
        self.commit_user_resize_if_armed(window, cx);
        let now = Instant::now();
        let interrupted_morph = self.shell_morph.map(|m| (m, m.sample(now)));
        let target_slim = !self.workspace_is_slim(cx);

        let cfg = self.ports.config().snapshot_config();
        let metrics = ToggleCompactMetrics {
            now,
            cur_h: self.current_visual_height(window),
            scale: window.scale_factor().max(0.5),
            edge_margin_phys: 0,
            dual_w: self.dual_width(),
            slim_w: self.slim_width(),
            r: LayoutSpec::WINDOW_RADIUS,
        };
        let metrics = ToggleCompactMetrics {
            edge_margin_phys: (DOCK_MARGIN_LOGICAL * metrics.scale).round() as i32,
            ..metrics
        };

        if self.try_toggle_compact_reversal(target_slim, interrupted_morph, &metrics, window, cx) {
            return;
        }

        let geom_token = self.cancel_pending_geometry();
        self.update_history(cx, |h, cx| h.set_drawer_transition(None, cx));

        if !target_slim {
            self.expand_from_slim_to_dual(
                geom_token,
                &metrics,
                cfg.portable.smooth_collapse_animation,
                window,
                cx,
            );
            return;
        }

        let prep = self.prepare_slim_collapse(&metrics, window, cx);
        if !cfg.portable.smooth_collapse_animation {
            self.spawn_instant_slim_collapse(geom_token, &prep, &metrics, window, cx);
            return;
        }

        let (from_rect, from_open, duration_ms, inherited_vel) = match interrupted_morph {
            Some((m, (mx, my, mw, mh, mr, _, _)))
                if !m.hold_at_start && matches!(m.completion, MorphCompletion::None) =>
            {
                let total_span = (prep.start_dual_w - metrics.slim_w).abs().max(1.0);
                let remaining_span = (mw - metrics.slim_w).abs().max(1.0);
                let remaining_ratio = (remaining_span / total_span).clamp(0.38, 1.0);
                let cur_open = m.sample_drawer_visual(now).map_or(0.5, |d| d.open);
                let old_span = (m.to_w - m.from_w).abs();
                let vel = (-m.current_velocity(now) * old_span / remaining_span).clamp(-12.0, 12.0);
                (
                    (mx, my, mw, mh, mr),
                    cur_open,
                    (MotionSpec::DRAWER_COLLAPSE_MS * remaining_ratio).max(70.0),
                    vel,
                )
            }
            _ => (
                (0.0, 0.0, prep.start_dual_w, metrics.cur_h, metrics.r),
                1.0,
                MotionSpec::DRAWER_COLLAPSE_MS,
                0.0,
            ),
        };

        let morph = ShellMorphAnim::new(
            from_rect,
            (
                prep.to_x,
                prep.to_y,
                metrics.slim_w,
                metrics.cur_h,
                metrics.r,
            ),
            (prep.start_dual_w, metrics.cur_h),
            now,
            duration_ms,
        )
        .with_drawer(FluidDrawerSpec {
            from_open,
            to_open: 0.0,
            slim_w: metrics.slim_w,
            dual_w: prep.start_dual_w,
        })
        .with_completion(MorphCompletion::ShrinkToPanel {
            target_origin: prep.target_origin,
            target_width: metrics.slim_w,
            target_height: metrics.cur_h,
        })
        .with_spring(SpringState::with_velocity(
            0.0,
            1.0,
            inherited_vel,
            SpringConfig::drawer(),
        ));
        let initial_vis = morph.sample_drawer_visual(now);
        self.update_history(cx, |h, cx| h.set_drawer_transition(initial_vis, cx));
        self.shell_morph = Some(morph);
        self.schedule_animation_frame(window, cx);
        cx.notify();
    }

    /// Reverses an in-flight drawer shrink back to dual-pane without restarting from rest.
    fn try_toggle_compact_reversal(
        &mut self,
        target_slim: bool,
        interrupted_morph: Option<InterruptedShellMorph>,
        m: &ToggleCompactMetrics,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        // Fast-path seamless reversal when clicking toggle mid-shrink (`is_slim` was already
        // committed to `true` at frame 0, so `!target_slim` reverses smoothly back to dual-pane).
        if target_slim
            || !interrupted_morph.is_some_and(|(morph, _)| {
                !morph.hold_at_start
                    && matches!(morph.completion, MorphCompletion::ShrinkToPanel { .. })
            })
        {
            return false;
        }
        let Some((morph, (mx, my, mw, mh, mr, _, _))) = interrupted_morph else {
            return false;
        };
        let _ = self.cancel_pending_geometry();
        let target_w = morph.from_w.max(mw);
        let total_span = (target_w - morph.to_w).abs().max(1.0);
        let remaining_span = (target_w - mw).abs().max(1.0);
        let remaining_ratio = (remaining_span / total_span).clamp(0.38, 1.0);
        let from_open = morph.sample_drawer_visual(m.now).map_or(0.5, |d| d.open);
        let spec_slim_w = morph.fluid_drawer.map_or(m.slim_w, |f| f.slim_w);
        let old_span = (morph.to_w - morph.from_w).abs();
        let inherited_vel =
            (-morph.current_velocity(m.now) * old_span / remaining_span).clamp(-12.0, 12.0);
        let next_morph = ShellMorphAnim::new(
            (mx, my, mw, mh, mr),
            (0.0, 0.0, target_w, m.cur_h, m.r),
            (morph.inner_w, m.cur_h),
            m.now,
            (MotionSpec::DRAWER_EXPAND_MS * remaining_ratio).max(70.0),
        )
        .with_drawer(FluidDrawerSpec {
            from_open,
            to_open: 1.0,
            slim_w: spec_slim_w,
            dual_w: target_w,
        })
        .with_spring(SpringState::with_velocity(
            0.0,
            1.0,
            inherited_vel,
            SpringConfig::drawer(),
        ));
        let initial_vis = next_morph.sample_drawer_visual(m.now);
        self.update_history(cx, |h, cx| {
            h.apply_slim_mode(false, window, cx);
            h.set_drawer_transition(initial_vis, cx);
        });
        self.shell_morph = Some(next_morph);
        self.schedule_animation_frame(window, cx);
        cx.notify();
        true
    }

    /// Expands the compact slim drawer to dual-pane via morph animation or atomic placement.
    fn expand_from_slim_to_dual(
        &mut self,
        geom_token: u64,
        m: &ToggleCompactMetrics,
        smooth_collapse: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let platform = Arc::clone(&self.platform);
        let (pre_origin, phys_start_w, phys_start_h, start_slim_w) =
            Self::current_physical_visual_metrics(window, m.slim_w, m.cur_h, m.scale);
        let phys_w = (m.dual_w * m.scale).round() as i32;
        let work_area = platform.display.main_window_monitor_work_area();

        if m.dual_w < start_slim_w - 0.5 && smooth_collapse {
            let (target_origin, to_x, to_y) = if let Some(cur_origin) = pre_origin {
                let (tx, ty, lx, ly) = compute_slim_collapse_target(
                    cur_origin,
                    None,
                    None,
                    work_area,
                    (phys_start_w, phys_w, phys_start_h, m.edge_margin_phys),
                    m.scale,
                );
                (Some((tx, ty)), lx, ly)
            } else {
                (None, 0.0, 0.0)
            };
            self.pre_expand_origin = pre_origin;
            self.expanded_settled_origin = target_origin;
            let morph = ShellMorphAnim::new(
                (0.0, 0.0, start_slim_w, m.cur_h, m.r),
                (to_x, to_y, m.dual_w, m.cur_h, m.r),
                (start_slim_w, m.cur_h),
                m.now,
                MotionSpec::DRAWER_EXPAND_MS,
            )
            .with_drawer(FluidDrawerSpec {
                from_open: 0.0,
                to_open: 1.0,
                slim_w: start_slim_w,
                dual_w: m.dual_w,
            })
            .with_completion(MorphCompletion::ShrinkToPanel {
                target_origin,
                target_width: m.dual_w,
                target_height: m.cur_h,
            })
            .with_spring(SpringState::new(0.0, 1.0, SpringConfig::drawer()));
            let initial_vis = morph.sample_drawer_visual(m.now);
            self.update_history(cx, |h, cx| {
                h.apply_slim_mode(false, window, cx);
                h.set_drawer_transition(initial_vis, cx);
            });
            self.shell_morph = Some(morph);
            self.schedule_animation_frame(window, cx);
            cx.notify();
            return;
        }

        self.spawn_atomic_drawer_expand(
            geom_token,
            m.cur_h,
            AtomicDrawerExpandTarget::HistoryDual {
                animate: smooth_collapse,
            },
            window,
            cx,
        );
    }

    /// Commits slim state and computes collapse target vertices for the dual -> slim path.
    fn prepare_slim_collapse(
        &mut self,
        m: &ToggleCompactMetrics,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> SlimCollapsePrep {
        let platform = Arc::clone(&self.platform);
        let (cur_origin, phys_dual_w, phys_cur_h, start_dual_w) =
            Self::current_physical_visual_metrics(window, m.dual_w, m.cur_h, m.scale);
        let phys_slim_w = (m.slim_w * m.scale).round() as i32;
        let phys_h = (m.cur_h * m.scale).round() as i32;
        let work_area = platform.display.main_window_monitor_work_area();
        let (target_origin, to_x, to_y) = if let Some(origin) = cur_origin {
            let (tx, ty, lx, ly) = compute_slim_collapse_target(
                origin,
                self.expanded_settled_origin,
                self.pre_expand_origin,
                work_area,
                (phys_dual_w, phys_slim_w, phys_cur_h, m.edge_margin_phys),
                m.scale,
            );
            (Some((tx, ty)), lx, ly)
        } else {
            (None, 0.0, 0.0)
        };
        self.pre_expand_origin = None;
        self.expanded_settled_origin = None;

        // Commit slim domain state and persisted compact flag synchronously at frame 0 so
        // collapsing into the mini-capsule mid-animation never loses the slim transition.
        self.update_history(cx, |h, cx| h.apply_slim_mode(true, window, cx));

        SlimCollapsePrep {
            cur_origin,
            target_origin,
            to_x,
            to_y,
            phys_dual_w,
            phys_cur_h,
            start_dual_w,
            phys_slim_w,
            phys_h,
        }
    }

    /// Spawns the non-animated dual -> slim resize/placement task with optional freeze curtain.
    fn spawn_instant_slim_collapse(
        &mut self,
        geom_token: u64,
        prep: &SlimCollapsePrep,
        m: &ToggleCompactMetrics,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let platform = Arc::clone(&self.platform);
        let win_handle = window.window_handle();
        let (cur_origin, target_origin, to_x, to_y) =
            (prep.cur_origin, prep.target_origin, prep.to_x, prep.to_y);
        let (phys_dual_w, phys_cur_h) = (prep.phys_dual_w, prep.phys_cur_h);
        let (phys_slim_w, phys_h) = (prep.phys_slim_w, prep.phys_h);
        let scale = m.scale;
        let edge_margin_phys = m.edge_margin_phys;
        let slim_w = m.slim_w;
        let cur_h = m.cur_h;

        self.pending_stage_transition = true;
        let needs_curtain = self.panel_policy.uses_atomic_transition()
            && (to_x.abs() > 0.5
                || to_y.abs() > 0.5
                || cur_origin
                    .zip(target_origin)
                    .is_some_and(|((cx0, cy0), (tx, ty))| {
                        (cx0 - tx).abs() > 1 || (cy0 - ty).abs() > 1
                    }));
        self.window_geom_task = Some(cx.spawn(async move |this, cx| {
            let still_valid = this
                .read_with(cx, |ws, _| ws.geom_gen == geom_token)
                .unwrap_or(false);
            if !still_valid {
                return;
            }
            let transition_guard = if needs_curtain {
                cur_origin.map(|(cx0, cy0)| {
                    platform.enter_atomic_window_transition(
                        cx0,
                        cy0,
                        phys_dual_w,
                        phys_cur_h,
                        false,
                    )
                })
            } else {
                None
            };
            let has_active_curtain = transition_guard.as_ref().is_some_and(|g| g.is_active());
            let mut post_resize_baseline = 0u64;
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |ws, cx| {
                    if ws.geom_gen == geom_token {
                        post_resize_baseline = ws.render_count;
                        cx.notify();
                    }
                });
                if has_active_curtain {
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
                    exact_origin: target_origin,
                    fallback_origin: target_origin,
                    phys_size: (phys_slim_w, phys_h),
                    logical_size: (slim_w, cur_h),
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
            let _ = win_handle.update(cx, |_, _, cx| {
                let _ = this.update(cx, |ws, _| {
                    if ws.geom_gen == geom_token {
                        ws.pending_stage_transition = false;
                    }
                });
            });
        }));
    }

    pub(super) fn start_page_transition(&mut self, to_settings: bool, cx: &mut Context<'_, Self>) {
        if to_settings {
            let _ = self.dismiss_transient_popovers(cx);
        }
        let duration_ms = if to_settings {
            MotionSpec::SETTINGS_ENTER_MS
        } else {
            MotionSpec::SETTINGS_EXIT_MS
        };
        self.page_transition = Some(PageTransition {
            to_settings,
            started_at: Instant::now(),
            duration_ms,
        });
        cx.notify();
    }

    /// Triggers a `280ms` VSync-driven global `ThemePalette::lerp` cross-fade.
    pub(super) fn sync_theme_transition(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let cfg = self.ports.config().snapshot_config();
        let next_sig = ThemeSignature::from_config(&cfg, window.appearance());
        if next_sig == self.active_theme_sig {
            return;
        }
        self.active_theme_sig = next_sig;
        let from = self.rendered_palette.clone();
        let to = ThemePalette::resolve_for_config(&cfg, window.appearance());
        sync_component_theme(&to, Some(window), cx);

        self.theme_transition = Some(ThemeTransition {
            from,
            to,
            started_at: Instant::now(),
            duration_ms: MotionSpec::THEME_CROSSFADE_MS,
        });
        self.schedule_animation_frame(window, cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::CAPSULE_IDLE_RADIUS;
    use crate::capsule::{CAPSULE_IDLE_HEIGHT, CAPSULE_IDLE_WIDTH};

    #[test]
    fn shell_morph_interpolates_offsets_dimensions_and_radius_smoothly() {
        let start = Instant::now();
        let morph = ShellMorphAnim::new(
            (
                145.0,
                181.0,
                CAPSULE_IDLE_WIDTH,
                CAPSULE_IDLE_HEIGHT,
                CAPSULE_IDLE_RADIUS,
            ),
            (
                0.0,
                0.0,
                LayoutSpec::WINDOW_SLIM_WIDTH,
                LayoutSpec::WINDOW_HEIGHT,
                LayoutSpec::WINDOW_RADIUS,
            ),
            (LayoutSpec::WINDOW_SLIM_WIDTH, LayoutSpec::WINDOW_HEIGHT),
            start,
            MotionSpec::FULL_EXPAND_MS,
        )
        .with_fade(true);

        let (x0, y0, w0, h0, r0, p0, done0) = morph.sample(start);
        assert_eq!(
            (x0, y0, w0, h0, r0, p0, done0),
            (145.0, 181.0, 38.0, 58.0, 19.0, 0.0, false)
        );

        let (xm, ym, wm, hm, rm, pm, donem) = morph.sample(start + Duration::from_millis(90));
        assert!(xm > 0.0 && xm < 145.0);
        assert!(ym > 0.0 && ym < 181.0);
        assert!(wm > CAPSULE_IDLE_WIDTH && wm < LayoutSpec::WINDOW_SLIM_WIDTH);
        assert!(hm > CAPSULE_IDLE_HEIGHT && hm < LayoutSpec::WINDOW_HEIGHT);
        assert!(rm < CAPSULE_IDLE_RADIUS && rm > LayoutSpec::WINDOW_RADIUS);
        assert!(pm > 0.85 && pm < 1.0);
        assert!(!donem);

        let (x1, y1, w1, h1, r1, p1, done1) = morph.sample(start + Duration::from_millis(240));
        assert_eq!(
            (x1, y1, w1, h1, r1, p1, done1),
            (
                0.0,
                0.0,
                LayoutSpec::WINDOW_SLIM_WIDTH,
                LayoutSpec::WINDOW_HEIGHT,
                LayoutSpec::WINDOW_RADIUS,
                1.0,
                true
            )
        );
    }
}
