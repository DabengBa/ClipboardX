//! Root `Render` implementation for [`AppWorkspaceView`]: renders the floating panel, slim panel,
//! idle mini-capsule and docked capsule chrome depending on the active stage.
//!
//! Moved verbatim from `shell/workspace_view.rs`; behavior is unchanged.

use std::sync::Arc;

use super::*;

type ShellMorphSample = Option<(ShellMorphAnim, (f32, f32, f32, f32, f32, f32, bool))>;

/// Capsule morph, opacity, and pulse values derived once per rendered frame.
struct CapsuleRenderMotion {
    capsule_scale: f32,
    capsule_glass_blend: f32,
    effective_panel_opacity: f32,
    capsule_pulse_strength: f32,
}

impl Render for AppWorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.render_count = self.render_count.wrapping_add(1);
        let now = Instant::now();
        if !self.has_active_animations() {
            let cfg = self.ports.config().snapshot_config();
            let resolved = ThemeSignature::from_config(&cfg, window.appearance());
            if resolved != self.active_theme_sig && self.theme_transition.is_none() {
                self.sync_theme_transition(window, cx);
            }
        }

        self.prepare_render_frame(window, cx);

        let palette = self.rendered_palette.clone();
        let is_capsule_mode = self.stage == FloatingStage::MiniCapsuleIdle;

        self.capture_resize_dimensions(window, cx);

        let morph_sample = self.shell_morph.map(|m| (m, m.sample(now)));
        let locked_rect = self.locked_shell_rect;
        let motion = self.compute_capsule_motion(now, is_capsule_mode, morph_sample);
        let body = self.render_stage_body(now, morph_sample, &motion);

        let shell_radius = if self.locked_shell_hide_content {
            999.0
        } else if let Some((_, (_, _, _, _, r, _, _))) = morph_sample {
            r
        } else {
            match self.stage {
                FloatingStage::MiniCapsuleIdle => 999.0,
                FloatingStage::FullPanel => LayoutSpec::WINDOW_RADIUS,
            }
        };

        let blended_glass = capsule_liquid_glass_style_blended(
            &palette,
            is_capsule_mode && self.is_pointer_over,
            is_capsule_mode && is_blind_dragging(),
            motion.capsule_pulse_strength,
            motion.capsule_glass_blend,
        );
        let shell_bg = blended_glass.bg;
        let shell_shadows = blended_glass.shadows;

        let resize_handles_active =
            !is_capsule_mode && locked_rect.is_none() && morph_sample.is_none();
        let shadow_margin = window_shadow_margin();
        let resize_layout = compute_resize_handle_layout(shadow_margin);
        global_window_chrome().set_main_resize_hit_slop_logical(if resize_handles_active {
            resize_layout.outer_hit_slop
        } else {
            0.0
        });

        let mut shell_el = div()
            .id("clipboardx-window-shell")
            .font_family(ui_font_family())
            .rounded(px(shell_radius))
            .bg(shell_bg)
            .shadow(shell_shadows)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, _| {
                    this.hover_open_task = None;
                    this.drag_velocity.reset();
                    if let Some(pos) = this.platform.display.cursor_screen_pos() {
                        this.drag_velocity.record(pos, Instant::now());
                    }
                    this.drag.on_mouse_down(ev.position, window.scale_factor());
                    (this.on_action)(ShellAction::WakeStandby);
                }),
            )
            .on_mouse_move(cx.listener(Self::handle_blind_drag_move))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.finish_blind_drag(window, cx);
                }),
            )
            .child(
                div()
                    .size_full()
                    .rounded(px(shell_radius))
                    .overflow_hidden()
                    .child(body),
            );

        shell_el = shell_el.on_hover(cx.listener(|this, hovered: &bool, window, cx| {
            this.handle_shell_hover(*hovered, window, cx);
            // A pointer warp can leave the window without another raw motion event.
            if !*hovered && this.stage == FloatingStage::FullPanel {
                (this.on_action)(ShellAction::MainPointerExited);
            }
        }));

        let scale = window.scale_factor().max(0.5);
        if let Some((lx, ly, lw, lh)) = locked_rect {
            shell_el = shell_el
                .absolute()
                .left(px(snap_to_physical_px(window_shadow_margin() + lx, scale)))
                .top(px(snap_to_physical_px(window_shadow_margin() + ly, scale)))
                .w(px(snap_to_physical_px(lw, scale)))
                .h(px(snap_to_physical_px(lh, scale)));
        } else if let Some((_, (mx, my, mw, mh, _, _, _))) = morph_sample {
            shell_el = shell_el
                .absolute()
                .left(px(snap_to_physical_px(window_shadow_margin() + mx, scale)))
                .top(px(snap_to_physical_px(window_shadow_margin() + my, scale)))
                .w(px(snap_to_physical_px(mw, scale)))
                .h(px(snap_to_physical_px(mh, scale)));
        } else {
            shell_el = shell_el.relative().size_full();
        }

        div()
            .id("clipboardx-shadow-host")
            .relative()
            .size_full()
            .p(px(shadow_margin))
            .bg(gpui_kit::transparent_black())
            .on_mouse_move(cx.listener(Self::handle_blind_drag_move))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.finish_blind_drag(window, cx);
                }),
            )
            .child(shell_el)
            .when(resize_handles_active, |el| {
                el.children(window_resize_handles(resize_layout, cx))
            })
    }
}

impl AppWorkspaceView {
    /// Measures the live window, self-heals oversized capsule state, and schedules frame follow-ups.
    fn prepare_render_frame(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let pad2 = window_shadow_margin() * 2.0;
        let live_visual_w = (f32::from(window.viewport_size().width) - pad2).max(0.0);
        let live_visual_h = (f32::from(window.viewport_size().height) - pad2).max(0.0);
        let user_resizing_now = crate::is_main_window_user_resizing();
        let os_visual_size = if self.stage == FloatingStage::MiniCapsuleIdle {
            let scale = window.scale_factor().max(0.5);
            self.platform
                .window_frame
                .main_window_visual_rect()
                .map(|(l, t, r, b)| {
                    (
                        r.saturating_sub(l) as f32 / scale,
                        b.saturating_sub(t) as f32 / scale,
                    )
                })
        } else {
            None
        };
        if super::super::transient_slot::WindowGeometryPipeline::should_heal_oversized_capsule(
            self.stage,
            self.shell_morph.is_some(),
            self.locked_shell_rect.is_some(),
            self.pending_stage_transition || self.capsule_placement_in_flight.is_some(),
            user_resizing_now,
            (live_visual_w, live_visual_h),
            os_visual_size,
        ) {
            tracing::warn!(
                visual_w = live_visual_w,
                visual_h = live_visual_h,
                "self-healing oversized MiniCapsuleIdle state back to FullPanel"
            );
            let geom_token = self.cancel_pending_geometry();
            self.mount_workspace(window, cx);
            self.stage = FloatingStage::FullPanel;
            self.hover_expanded_panel = false;
            self.is_focused = true;
            let heal_scale = window.scale_factor();
            cx.spawn(async move |this, cx| {
                let still_valid = this
                    .read_with(cx, |ws, _| ws.geom_gen == geom_token)
                    .unwrap_or(false);
                if still_valid {
                    sync_native_shadow_region_scaled(heal_scale, LayoutSpec::WINDOW_RADIUS);
                }
            })
            .detach();
        }

        self.schedule_animation_frame(window, cx);
        self.schedule_stage_min_visual_size_sync(cx);
    }

    /// Applies stage-aware min/max visual size changes outside active GPUI render borrows.
    fn schedule_stage_min_visual_size_sync(&mut self, cx: &mut Context<'_, Self>) {
        let is_capsule_or_morphing =
            self.stage == FloatingStage::MiniCapsuleIdle || self.is_morphing_or_locked();
        let is_dual_or_settings = self.page == ActivePage::Settings || !self.workspace_is_slim(cx);
        let min = Self::stage_min_visual_size_for_slim(
            is_capsule_or_morphing,
            is_dual_or_settings,
            self.slim_width(),
        );
        let max = Self::stage_max_visual_size(is_dual_or_settings);
        let min_changed = (min.0 - self.last_synced_min_visual_size.0).abs() > 0.5
            || (min.1 - self.last_synced_min_visual_size.1).abs() > 0.5;
        let max_changed = (max.0 - self.last_synced_max_visual_size.0).abs() > 0.5
            || (max.1 - self.last_synced_max_visual_size.1).abs() > 0.5;
        if !min_changed && !max_changed {
            return;
        }
        if min_changed {
            self.last_synced_min_visual_size = min;
        }
        if max_changed {
            self.last_synced_max_visual_size = max;
        }
        let platform = Arc::clone(&self.platform);
        cx.spawn(async move |_, _| {
            if min_changed {
                platform
                    .window_frame
                    .set_main_window_min_visual_size(min.0, min.1);
            }
            if max_changed {
                platform
                    .window_frame
                    .set_main_window_max_visual_size(max.0, max.1);
            }
        })
        .detach();
    }

    /// Records pending height/width persistence while the user is actively resizing the window.
    fn capture_resize_dimensions(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        if !self.is_morphing_or_locked()
            && self.stage != FloatingStage::MiniCapsuleIdle
            && crate::is_main_window_user_resizing()
        {
            let observed_h =
                (f32::from(window.viewport_size().height) - window_shadow_margin() * 2.0).round();
            if observed_h >= AppConfig::WINDOW_HEIGHT_MIN {
                let clamped_h = AppConfig::clamp_window_height(observed_h);
                if (clamped_h - self.base_height()).abs() >= 1.0
                    && (clamped_h - self.last_observed_visual_height).abs() >= 1.0
                {
                    self.last_observed_visual_height = clamped_h;
                    self.pending_height_persist = Some(clamped_h);
                }
            }

            let cur_is_slim = self.page == ActivePage::History && self.workspace_is_slim(cx);
            let observed_w =
                (f32::from(window.viewport_size().width) - window_shadow_margin() * 2.0).round();
            let (configured_w, clamped_w) = if cur_is_slim {
                (self.slim_width(), AppConfig::clamp_slim_width(observed_w))
            } else {
                (self.dual_width(), AppConfig::clamp_dual_width(observed_w))
            };
            if observed_w >= 80.0
                && (clamped_w - configured_w).abs() >= 1.0
                && (cur_is_slim != self.last_observed_width_is_slim
                    || (clamped_w - self.last_observed_visual_width).abs() >= 1.0)
            {
                self.last_observed_width_is_slim = cur_is_slim;
                self.last_observed_visual_width = clamped_w;
                self.pending_width_persist = Some((cur_is_slim, clamped_w));
            }
        }
    }

    /// Samples the capsule morph spring, content opacity, glass blend, and pulse for this frame.
    fn compute_capsule_motion(
        &self,
        now: Instant,
        is_capsule_mode: bool,
        morph_sample: ShellMorphSample,
    ) -> CapsuleRenderMotion {
        let capsule_scale = if is_capsule_mode {
            if let Some(pop_start) = self.capsule_hover_pop_start {
                let t = (now.saturating_duration_since(pop_start).as_secs_f32() * 1000.0
                    / MotionSpec::CAPSULE_HOVER_SPRING_MS)
                    .clamp(0.0, 1.0);
                1.0 + (MotionSpec::CAPSULE_HOVER_ICON_SCALE - 1.0) * spring_overshoot(t)
            } else if let Some((mut spring, last_at)) = self.capsule_scale_spring {
                let dt = now.saturating_duration_since(last_at).as_secs_f32();
                spring.step(dt).clamp(0.88, 1.14)
            } else {
                1.0
            }
        } else {
            1.0
        };

        let (closing_capsule_p, expanding_capsule_p) = match morph_sample {
            Some((m, (_, _, _, _, _, p, _))) if m.fade_content => {
                if m.is_closing_to_idle() {
                    (Some(p), None)
                } else if (m.from_r - CAPSULE_IDLE_RADIUS).abs() < 0.5 {
                    (None, Some(p))
                } else {
                    (None, None)
                }
            }
            _ => (None, None),
        };
        let (morph_content_opacity, capsule_glass_blend) = compute_capsule_morph_blend(
            is_capsule_mode,
            closing_capsule_p,
            expanding_capsule_p,
            self.locked_shell_hide_content,
        );
        let morph_fade_only = morph_sample
            .filter(|(m, _)| {
                m.fade_content && closing_capsule_p.is_none() && expanding_capsule_p.is_none()
            })
            .map(|(_, (_, _, _, _, _, p, _))| (0.22 + p * 0.78).clamp(0.0, 1.0));
        let effective_panel_opacity = morph_fade_only.unwrap_or(morph_content_opacity);

        let capsule_pulse_strength = if is_capsule_mode {
            self.capsule_pulse_start.map_or(0.0, |start| {
                let t = (now.saturating_duration_since(start).as_secs_f32() * 1000.0
                    / CAPSULE_PULSE_MS)
                    .clamp(0.0, 1.0);
                if t < 0.25 {
                    t / 0.25
                } else {
                    1.0 - (t - 0.25) / 0.75
                }
            })
        } else {
            0.0
        };

        CapsuleRenderMotion {
            capsule_scale,
            capsule_glass_blend,
            effective_panel_opacity,
            capsule_pulse_strength,
        }
    }

    /// Builds the stage-dependent root body (idle capsule or full panel with morph transitions).
    fn render_stage_body(
        &mut self,
        now: Instant,
        morph_sample: ShellMorphSample,
        motion: &CapsuleRenderMotion,
    ) -> AnyElement {
        let palette = self.rendered_palette.clone();
        match self.stage {
            FloatingStage::MiniCapsuleIdle => {
                let act = Rc::clone(&self.on_action);
                let generation = self.geom_gen;
                let queue_snap = self.ports.paste().paste_queue_snapshot();
                render_idle_mini_capsule(
                    self.capsule_placement.is_horizontal(),
                    motion.capsule_scale,
                    1.0,
                    motion.capsule_pulse_strength,
                    queue_snap,
                    &palette,
                    Rc::new(move || act(ShellAction::CapsuleExpandFull(generation))),
                )
            }
            FloatingStage::FullPanel => {
                let base_content = match self.page {
                    ActivePage::History => self
                        .history()
                        .cloned()
                        .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
                    ActivePage::Settings => self.settings_view().cloned().map_or_else(
                        || {
                            self.history().cloned().map_or_else(
                                || div().into_any_element(),
                                IntoElement::into_any_element,
                            )
                        },
                        |s| s.into_any_element(),
                    ),
                };
                let content_with_morph = if let Some((m, _)) = morph_sample {
                    if m.fluid_drawer.is_some() {
                        div()
                            .size_full()
                            .opacity(motion.effective_panel_opacity)
                            .child(base_content)
                            .into_any_element()
                    } else {
                        div()
                            .relative()
                            .size_full()
                            .overflow_hidden()
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .w(px(m.inner_w))
                                    .h(px(m.inner_h))
                                    .opacity(motion.effective_panel_opacity)
                                    .child(base_content),
                            )
                            .into_any_element()
                    }
                } else if self.locked_shell_hide_content {
                    div()
                        .size_full()
                        .opacity(0.0)
                        .child(base_content)
                        .into_any_element()
                } else {
                    base_content
                };
                let staged_panel = if let Some(tr) = self.page_transition {
                    let p = tr.eased_progress(now);
                    let offset_x = if tr.to_settings {
                        lerp_f32(MotionSpec::SETTINGS_ENTER_SLIDE_X, 0.0, p)
                    } else {
                        lerp_f32(MotionSpec::SETTINGS_EXIT_SLIDE_X, 0.0, p)
                    };
                    div()
                        .relative()
                        .left(px(offset_x))
                        .size_full()
                        .opacity(p)
                        .child(content_with_morph)
                        .into_any_element()
                } else {
                    content_with_morph
                };
                if motion.capsule_glass_blend > 0.01 {
                    let act = Rc::clone(&self.on_action);
                    let generation = self.geom_gen;
                    let queue_snap = self.ports.paste().paste_queue_snapshot();
                    let capsule_overlay = render_idle_mini_capsule(
                        self.capsule_placement.is_horizontal(),
                        1.0,
                        motion.capsule_glass_blend,
                        0.0,
                        queue_snap,
                        &palette,
                        Rc::new(move || act(ShellAction::CapsuleExpandFull(generation))),
                    );
                    div()
                        .relative()
                        .size_full()
                        .child(staged_panel)
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .opacity(motion.capsule_glass_blend)
                                .child(capsule_overlay),
                        )
                        .into_any_element()
                } else {
                    staged_panel
                }
            }
        }
    }

    /// Handles pointer enter/leave transitions for the capsule and floating panel shell.
    fn handle_shell_hover(
        &mut self,
        hovered: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let now = Instant::now();
        if hovered {
            if self.stage == FloatingStage::MiniCapsuleIdle {
                self.ports.capture().remember_foreground_window();
                (self.on_action)(ShellAction::WakeStandby);
                self.is_pointer_over = true;
                if !self.suppress_hover_until_leave
                    && !self.pending_stage_transition
                    && !is_blind_dragging()
                {
                    self.hover_entered_at = Some(now);
                    self.hover_left_at = None;
                    self.capsule_hover_pop_start = Some(now);
                    self.capsule_scale_spring = None;
                    self.schedule_animation_frame(window, cx);
                    if self.capsule_expand_trigger == CapsuleExpandTrigger::Hover {
                        let geom_token = self.geom_gen;
                        let win_handle = window.window_handle();
                        self.hover_open_task = Some(cx.spawn(async move |weak, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(MotionSpec::CAPSULE_HOVER_OPEN_MS))
                                .await;
                            let _ = win_handle.update(cx, |_, window, cx| {
                                let _ = weak.update(cx, |ws, cx| {
                                    if ws.geom_gen == geom_token
                                        && ws.stage == FloatingStage::MiniCapsuleIdle
                                        && ws.is_pointer_over
                                        && !ws.suppress_hover_until_leave
                                        && !ws.pending_stage_transition
                                        && !is_blind_dragging()
                                        && ws.capsule_expand_trigger == CapsuleExpandTrigger::Hover
                                    {
                                        ws.restore_full_panel(true, true, true, window, cx);
                                    }
                                });
                            });
                        }));
                    }
                    cx.notify();
                }
            } else if !self.is_pointer_over {
                self.is_pointer_over = true;
                self.hover_entered_at = Some(now);
                self.hover_left_at = None;
                cx.notify();
            }
        } else if self.stage == FloatingStage::MiniCapsuleIdle {
            self.hover_open_task = None;
            self.is_pointer_over = false;
            self.suppress_hover_until_leave = false;
            self.hover_left_at = Some(now);
            self.hover_entered_at = None;
            self.capsule_hover_pop_start = None;
            if let Some((ref mut spring, _)) = self.capsule_scale_spring {
                spring.retarget(1.0);
            }
            cx.notify();
        } else if self
            .platform
            .window_focus
            .is_cursor_over_main_window()
            .is_none()
            && self.is_pointer_over
        {
            self.is_pointer_over = false;
            self.suppress_hover_until_leave = false;
            self.hover_left_at = Some(now);
            self.hover_entered_at = None;
            cx.notify();
        }
    }
}
