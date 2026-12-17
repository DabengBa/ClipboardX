//! Unified floating workspace view hosting the history panel, inline settings center,
//! floating liquid-glass mini-capsule chrome, borderless 8-edge resize handles, and blind-drag handling.

use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use cbx_model::{
    AppConfig, CapsuleExpandTrigger, LayoutSpec, ResizeHandleLayout, WindowResizeEdge,
    compute_resize_handle_layout, global_window_chrome,
};
use cbx_shell_fsm::{
    CapsulePlacement, DragVelocityTracker, ScreenRect, clamp_height_to_work_area,
    compute_capsule_snap_after_drag_with_velocity, snap_to_physical_px,
    update_placement_after_panel_drag,
};
use cbx_ui_primitives::{
    MotionSpec, SpringConfig, SpringState, ThemePalette, ThemeSignature, is_blind_dragging,
    lerp_f32, reset_blind_drag_click_guard, spring_overshoot, sync_component_theme, ui_font_family,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, CursorStyle, Div, Entity, MouseButton, MouseDownEvent,
    MouseMoveEvent, Render, ResizeEdge, Stateful, Task, Window, div, px,
};

use crate::history::HistoryPanel;
use crate::image_registry::CachedGpuImage;
use crate::platform_bridge::{
    global_platform_bundle, start_borderless_window_resize, window_shadow_margin,
};
use crate::runtime::AppRuntime;
use crate::settings::SettingsView;
use crate::shell::capsule::{
    CAPSULE_IDLE_WIDTH, CAPSULE_PULSE_MS, capsule_liquid_glass_style_blended,
    compute_capsule_morph_blend, render_idle_mini_capsule,
};
use crate::shell::effect_executor::{BlindDragTracker, sync_native_shadow_region_scaled};
use crate::shell::layout_transition::{PageTransition, ShellMorphAnim, ThemeTransition};
use crate::shell::{
    ActivePage, CAPSULE_DOCK_MARGIN_LOGICAL, CAPSULE_IDLE_RADIUS, CAPSULE_SNAP_THRESHOLD_LOGICAL,
    FloatingStage, ShellAction, USER_RESIZE_ARMED,
};

/// Unified single floating window workspace hosting the dual-form frosted capsule,
/// slim single-column panel (`336x440`), and dual-pane / Settings panel (`700x440`).
pub struct AppWorkspaceView {
    pub(super) runtime: Rc<AppRuntime>,
    pub(super) on_action: Rc<dyn Fn(ShellAction)>,
    pub(super) page: ActivePage,
    pub(super) stage: FloatingStage,
    pub(super) capsule_expand_trigger: CapsuleExpandTrigger,
    pub(super) window_pinned: bool,
    pub(super) hover_expanded_panel: bool,
    pub(super) capsule_placement: CapsulePlacement,
    pub(super) free_capsule_panel_offset: Option<(i32, i32)>,
    pub(super) history_snapshot_dirty: bool,
    pub(super) was_slim_before_settings: bool,
    pub(super) pre_settings_origin: Option<(i32, i32)>,
    pub(super) settings_settled_origin: Option<(i32, i32)>,
    pub(super) pre_expand_origin: Option<(i32, i32)>,
    pub(super) expanded_settled_origin: Option<(i32, i32)>,
    pub(super) is_focused: bool,
    pub(super) is_pointer_over: bool,
    pub(super) hover_entered_at: Option<Instant>,
    pub(super) hover_left_at: Option<Instant>,
    pub(super) suppress_hover_until_leave: bool,
    pub(super) history: Entity<HistoryPanel>,
    pub(super) settings: Option<Entity<SettingsView>>,
    pub(super) drag: BlindDragTracker,
    pub(super) drag_velocity: DragVelocityTracker,

    pub(super) window_geom_task: Option<Task<()>>,
    pub(super) hover_open_task: Option<Task<()>>,
    pub(super) capsule_collapse_task: Option<Task<()>>,
    pub(super) geom_gen: u64,
    pub(super) render_count: u64,
    pub(super) pending_stage_transition: bool,
    pub(super) locked_shell_rect: Option<(f32, f32, f32, f32)>,
    pub(super) locked_shell_hide_content: bool,
    pub(super) last_observed_visual_height: f32,
    pub(super) pending_height_persist: Option<f32>,
    pub(super) last_observed_visual_width: f32,
    pub(super) last_observed_width_is_slim: bool,
    pub(super) pending_width_persist: Option<(bool, f32)>,
    pub(super) last_synced_min_visual_size: (f32, f32),
    pub(super) last_synced_max_visual_size: (f32, f32),
    pub(super) frame_scheduled: bool,

    pub(super) shell_morph: Option<ShellMorphAnim>,
    pub(super) capsule_hover_pop_start: Option<Instant>,
    pub(super) capsule_scale_spring: Option<(SpringState, Instant)>,
    pub(super) capsule_pulse_start: Option<Instant>,

    pub(super) active_theme_sig: ThemeSignature,
    pub(super) active_ui_scale_percent: u16,
    pub(super) rendered_palette: ThemePalette,
    pub(super) theme_transition: Option<ThemeTransition>,

    pub(super) page_transition: Option<PageTransition>,
}

impl AppWorkspaceView {
    pub(super) fn new(
        runtime: Rc<AppRuntime>,
        on_action: Rc<dyn Fn(ShellAction)>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let cfg = runtime.snapshot_config();
        let active_theme_sig = ThemeSignature::from_config(&cfg, window.appearance());
        let rendered_palette = ThemePalette::resolve_for_config(&cfg, window.appearance());
        sync_component_theme(&rendered_palette, Some(window), cx);

        let history_rt = Rc::clone(&runtime);
        let action_for_panel = Rc::clone(&on_action);
        let history = cx.new(|cx| {
            HistoryPanel::new(
                history_rt,
                Rc::new(move |req| action_for_panel(ShellAction::Panel(req))),
                window,
                cx,
            )
        });

        Self {
            runtime,
            on_action,
            page: ActivePage::History,
            stage: FloatingStage::FullPanel,
            capsule_expand_trigger: cfg.capsule_expand_trigger,
            window_pinned: false,
            hover_expanded_panel: false,
            capsule_placement: CapsulePlacement::default(),
            free_capsule_panel_offset: None,
            history_snapshot_dirty: false,
            was_slim_before_settings: false,
            pre_settings_origin: None,
            settings_settled_origin: None,
            pre_expand_origin: None,
            expanded_settled_origin: None,
            is_focused: true,
            is_pointer_over: false,
            hover_entered_at: None,
            hover_left_at: None,
            suppress_hover_until_leave: false,
            history,
            settings: None,
            drag: BlindDragTracker::new(),
            drag_velocity: DragVelocityTracker::new(),
            window_geom_task: None,
            hover_open_task: None,
            capsule_collapse_task: None,
            geom_gen: 0,
            render_count: 0,
            pending_stage_transition: false,
            locked_shell_rect: None,
            locked_shell_hide_content: false,
            last_observed_visual_height: cfg.effective_window_height(),
            pending_height_persist: None,
            last_observed_visual_width: if cfg.is_compact_mode {
                cfg.effective_slim_width()
            } else {
                cfg.effective_dual_width()
            },
            last_observed_width_is_slim: cfg.is_compact_mode,
            pending_width_persist: None,
            last_synced_min_visual_size: (0.0, 0.0),
            last_synced_max_visual_size: (0.0, 0.0),
            frame_scheduled: false,
            shell_morph: None,
            capsule_hover_pop_start: None,
            capsule_scale_spring: None,
            capsule_pulse_start: None,
            active_theme_sig,
            active_ui_scale_percent: cfg.normalized_ui_scale_percent(),
            rendered_palette,
            theme_transition: None,
            page_transition: None,
        }
    }

    /// Creates a standalone workspace view without a resident `ShellController`
    /// for `--smoke-test` startup checks and headless GPUI UI tests.
    pub(crate) fn new_standalone(
        runtime: Rc<AppRuntime>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::new(runtime, Rc::new(|_| {}), window, cx)
    }

    #[cfg(test)]
    pub(crate) fn test_history(&self) -> Entity<HistoryPanel> {
        self.history.clone()
    }

    #[cfg(test)]
    pub(crate) fn test_settings(&self) -> Option<Entity<SettingsView>> {
        self.settings.clone()
    }

    #[cfg(test)]
    pub(crate) fn test_enter_capsule_stage_immediate(&mut self, cx: &mut Context<'_, Self>) {
        let _ = self.dismiss_transient_popovers(cx);
        self.stage = FloatingStage::MiniCapsuleIdle;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn test_simulate_hover_expanded_with_passive_focus(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) {
        let _ = self.cancel_pending_geometry();
        self.page = ActivePage::History;
        self.stage = FloatingStage::FullPanel;
        self.hover_expanded_panel = true;
        self.is_focused = true;
        self.is_pointer_over = true;
        self.hover_left_at = None;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn test_is_closing_to_capsule_idle(&self) -> bool {
        self.shell_morph.is_some_and(|m| m.is_closing_to_idle())
    }

    #[cfg(test)]
    pub(crate) fn test_is_mini_capsule_idle(&self) -> bool {
        self.stage == FloatingStage::MiniCapsuleIdle
    }

    #[cfg(test)]
    pub(crate) fn test_prepare_silent_capsule_restore(
        &mut self,
        cursor_pos: Option<(i32, i32)>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let _ = self.prepare_silent_capsule_restore(cursor_pos, window, cx);
    }

    pub fn is_on_settings(&self) -> bool {
        self.page == ActivePage::Settings
    }

    pub(super) fn dual_width(&self) -> f32 {
        self.runtime.snapshot_config().effective_dual_width()
    }

    pub(super) fn slim_width(&self) -> f32 {
        self.runtime.snapshot_config().effective_slim_width()
    }

    pub(super) fn base_height(&self) -> f32 {
        self.runtime.snapshot_config().effective_window_height()
    }

    pub(super) fn base_height_for_monitor(&self, scale: f32) -> f32 {
        clamp_height_to_work_area(
            self.base_height(),
            self.runtime
                .platform
                .display
                .main_window_monitor_work_area(),
            scale,
        )
    }

    pub fn take_pending_height_persist(&mut self) -> Option<f32> {
        self.pending_height_persist.take()
    }

    pub fn take_pending_width_persist(&mut self) -> Option<(bool, f32)> {
        self.pending_width_persist.take()
    }

    pub fn is_window_pinned(&self) -> bool {
        self.window_pinned
    }

    pub fn is_blur_exempt(&self, cx: &App) -> bool {
        if self.is_on_settings()
            || self.window_pinned
            || self.runtime.has_active_modal_dialog()
            || crate::shell::is_main_window_user_resizing()
        {
            return true;
        }
        self.history.read(cx).is_blur_exempt(cx)
    }

    /// Dismisses transient history overlays (context menu or group dropdown) on outside clicks or blur.
    pub fn dismiss_transient_popovers(&mut self, cx: &mut Context<'_, Self>) -> bool {
        self.history
            .update(cx, |h, cx| h.dismiss_transient_popovers(cx))
    }

    /// Cancels any in-flight async geometry, morph, or hover tasks and returns a fresh generation token.
    pub(super) fn cancel_pending_geometry(&mut self) -> u64 {
        self.geom_gen = self.geom_gen.wrapping_add(1);
        self.window_geom_task = None;
        self.hover_open_task = None;
        self.capsule_collapse_task = None;
        self.pending_stage_transition = false;
        self.locked_shell_rect = None;
        self.locked_shell_hide_content = false;
        self.shell_morph = None;
        self.geom_gen
    }

    pub fn is_morphing_or_locked(&self) -> bool {
        self.shell_morph.is_some()
            || self.locked_shell_rect.is_some()
            || self.pending_stage_transition
    }

    /// Computes the stage-aware minimum logical visual dimensions `(min_w, min_h)` enforced during
    /// interactive OS window border resizing so dual-pane mode preserves a usable right preview
    /// pane above `effective_slim_width + 260px` while capsule and morph transitions freely shrink
    /// down to `38x38`.
    pub const fn stage_min_visual_size(
        is_capsule_or_morphing: bool,
        is_dual_or_settings: bool,
    ) -> (f32, f32) {
        if is_capsule_or_morphing {
            (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH)
        } else if is_dual_or_settings {
            (AppConfig::DUAL_WIDTH_MIN, AppConfig::WINDOW_HEIGHT_MIN)
        } else {
            (AppConfig::SLIM_WIDTH_MIN, AppConfig::WINDOW_HEIGHT_MIN)
        }
    }

    /// Computes the stage-aware minimum logical visual dimensions incorporating the user's active
    /// `effective_slim_width` so dual-pane mode never squeezes the right preview column into a
    /// narrow slit even when the user widened their single-column list.
    pub fn stage_min_visual_size_for_slim(
        is_capsule_or_morphing: bool,
        is_dual_or_settings: bool,
        effective_slim_width: f32,
    ) -> (f32, f32) {
        if is_capsule_or_morphing {
            (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_WIDTH)
        } else if is_dual_or_settings {
            let safe_slim = if effective_slim_width.is_finite() {
                AppConfig::clamp_slim_width(effective_slim_width)
            } else {
                LayoutSpec::WINDOW_SLIM_WIDTH
            };
            let min_dual = AppConfig::DUAL_WIDTH_MIN
                .max((safe_slim + 260.0).round())
                .min(AppConfig::DUAL_WIDTH_MAX);
            (min_dual, AppConfig::WINDOW_HEIGHT_MIN)
        } else {
            (AppConfig::SLIM_WIDTH_MIN, AppConfig::WINDOW_HEIGHT_MIN)
        }
    }

    /// Computes the stage-aware maximum logical visual dimensions `(max_w, max_h)` enforced during
    /// interactive borderless resizing so slim and dual modes clamp smoothly without post-release snapback.
    pub const fn stage_max_visual_size(is_dual_or_settings: bool) -> (f32, f32) {
        if is_dual_or_settings {
            (AppConfig::DUAL_WIDTH_MAX, AppConfig::WINDOW_HEIGHT_MAX)
        } else {
            (AppConfig::SLIM_WIDTH_MAX, AppConfig::WINDOW_HEIGHT_MAX)
        }
    }

    pub(super) fn sync_stage_min_visual_size(&mut self, cx: &App) {
        let is_capsule_or_morphing =
            self.stage == FloatingStage::MiniCapsuleIdle || self.is_morphing_or_locked();
        let is_dual_or_settings =
            self.page == ActivePage::Settings || !self.history.read(cx).is_slim();
        let desired = Self::stage_min_visual_size_for_slim(
            is_capsule_or_morphing,
            is_dual_or_settings,
            self.slim_width(),
        );
        if (desired.0 - self.last_synced_min_visual_size.0).abs() > 0.5
            || (desired.1 - self.last_synced_min_visual_size.1).abs() > 0.5
        {
            self.last_synced_min_visual_size = desired;
            self.runtime
                .platform
                .window_frame
                .set_main_window_min_visual_size(desired.0, desired.1);
        }
        let desired_max = Self::stage_max_visual_size(is_dual_or_settings);
        if (desired_max.0 - self.last_synced_max_visual_size.0).abs() > 0.5
            || (desired_max.1 - self.last_synced_max_visual_size.1).abs() > 0.5
        {
            self.last_synced_max_visual_size = desired_max;
            self.runtime
                .platform
                .window_frame
                .set_main_window_max_visual_size(desired_max.0, desired_max.1);
        }
    }

    pub fn set_window_pinned(&mut self, pinned: bool, cx: &mut Context<'_, Self>) -> bool {
        self.window_pinned = pinned;
        if pinned {
            self.hover_expanded_panel = false;
        } else if !self.is_pointer_over {
            self.hover_left_at = Some(Instant::now());
        }
        self.history
            .update(cx, |h, cx| h.set_window_pinned(pinned, cx));
        cx.notify();
        pinned
    }

    pub fn toggle_window_pin(&mut self, cx: &mut Context<'_, Self>) -> bool {
        let next = !self.window_pinned;
        self.set_window_pinned(next, cx)
    }

    pub(super) fn current_visual_height(&self, window: &Window) -> f32 {
        let raw_h =
            (f32::from(window.viewport_size().height) - window_shadow_margin() * 2.0).round();
        if raw_h >= AppConfig::WINDOW_HEIGHT_MIN * 0.5 {
            AppConfig::clamp_window_height(raw_h)
        } else {
            self.base_height_for_monitor(window.scale_factor())
        }
    }

    pub(super) fn ensure_settings_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<SettingsView> {
        if let Some(existing) = &self.settings {
            return existing.clone();
        }
        let weak_close = cx.weak_entity();
        let settings_rt = Rc::clone(&self.runtime);
        let created = cx.new(|cx| {
            SettingsView::new(
                settings_rt,
                Rc::new(move |win, app| {
                    let _ = weak_close.update(app, |ws, cx| ws.exit_settings(win, cx));
                }),
                window,
                cx,
            )
        });
        self.settings = Some(created.clone());
        created
    }

    /// Returns `true` when resting quietly in mini-capsule standby with no active animations.
    pub fn is_quiet_capsule_idle(&self) -> bool {
        self.is_capsule_standby_for_reclaim() && self.capsule_pulse_start.is_none()
    }

    /// Returns `true` when resting in mini-capsule standby for idle reclamation accounting.
    ///
    /// Ignores passive capture-confirmation pulse feedback (`capsule_pulse_start`) so continuous
    /// background copying never resets the 10s/60s standby reclamation clock.
    pub fn is_capsule_standby_for_reclaim(&self) -> bool {
        self.stage == FloatingStage::MiniCapsuleIdle
            && !self.is_pointer_over
            && self.shell_morph.is_none()
            && self.capsule_hover_pop_start.is_none()
            && self.capsule_scale_spring.is_none()
            && self.page_transition.is_none()
    }

    pub fn release_full_preview_image(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) -> Option<CachedGpuImage> {
        self.history
            .update(cx, |h, _cx| h.release_full_preview_image())
    }

    pub fn reclaim_light_idle_caches(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<CachedGpuImage> {
        if self.page == ActivePage::History {
            self.settings = None;
        }
        self.history
            .update(cx, |h, cx| h.reclaim_light_idle_caches(window, cx))
    }

    pub fn reclaim_deep_idle_caches(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<CachedGpuImage> {
        if self.page == ActivePage::History {
            self.settings = None;
        }
        self.history
            .update(cx, |h, cx| h.reclaim_deep_idle_caches(window, cx))
    }

    pub fn refresh_events(
        &mut self,
        history_changed: bool,
        config_changed: bool,
        update_changed: bool,
        toast_changed: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if config_changed {
            let cfg = self.runtime.snapshot_config();
            self.capsule_expand_trigger = cfg.capsule_expand_trigger;
            self.sync_theme_transition(window, cx);
            let next_scale_pct = cfg.normalized_ui_scale_percent();
            if next_scale_pct != self.active_ui_scale_percent {
                self.active_ui_scale_percent = next_scale_pct;
                if self.stage == FloatingStage::FullPanel {
                    let target_w =
                        if self.page == ActivePage::Settings || !self.history.read(cx).is_slim() {
                            self.dual_width()
                        } else {
                            self.slim_width()
                        };
                    let target_h = self.base_height_for_monitor(window.scale_factor());
                    self.schedule_clamped_resize(target_w, target_h, None, false, window, cx);
                }
            }
            self.history.update(cx, |view, cx| {
                view.refresh_locale_placeholders(window, cx);
                view.refresh_items(cx);
            });
            if let Some(settings) = &self.settings {
                settings.update(cx, |view, cx| {
                    view.refresh_locale_placeholders(window, cx);
                });
            }
        }

        if toast_changed {
            self.history.update(cx, |view, cx| {
                view.sync_pending_toast(cx);
            });
        }

        if history_changed {
            if self.stage == FloatingStage::MiniCapsuleIdle {
                self.history_snapshot_dirty = true;
                self.capsule_pulse_start = Some(Instant::now());
                self.schedule_animation_frame(window, cx);
            } else if self.page == ActivePage::Settings {
                self.history_snapshot_dirty = true;
                if let Some(settings) = &self.settings {
                    settings.update(cx, |view, cx| {
                        view.refresh_active_tab_metrics();
                        cx.notify();
                    });
                }
                if !self.runtime.render_snapshot().vault_unlocked {
                    self.history.update(cx, |view, cx| {
                        view.clear_vault_editor_if_locked(window, cx);
                    });
                }
            } else {
                self.history_snapshot_dirty = false;
                self.history.update(cx, |view, cx| {
                    view.refresh_items(cx);
                });
            }
        } else if update_changed {
            self.history.update(cx, |_, cx| cx.notify());
            if let Some(settings) = &self.settings {
                settings.update(cx, |_, cx| cx.notify());
            }
        } else if self.page == ActivePage::Settings
            && let Some(settings) = &self.settings
        {
            settings.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    /// Reads the resting viewport dimensions after a user border-resize drag completes,
    /// commits modified width and height independently for slim/dual modes, and disarms `USER_RESIZE_ARMED`.
    pub fn commit_user_resize_if_armed(&mut self, window: &Window, cx: &App) {
        if cbx_model::global_window_chrome().is_main_os_size_move_active() {
            return;
        }
        if !USER_RESIZE_ARMED.swap(false, Ordering::AcqRel) {
            if let Some(h) = self.pending_height_persist.take() {
                self.runtime.persist_window_height(Some(h));
            }
            if let Some((is_slim, w)) = self.pending_width_persist.take() {
                self.runtime.persist_window_width(is_slim, Some(w));
            }
            return;
        }
        if self.stage == FloatingStage::MiniCapsuleIdle || self.is_morphing_or_locked() {
            self.pending_height_persist = None;
            self.pending_width_persist = None;
            return;
        }

        let mut any_geometry_persisted = false;
        let observed_h =
            (f32::from(window.viewport_size().height) - window_shadow_margin() * 2.0).round();
        let pending_h = self.pending_height_persist.take();
        if observed_h >= AppConfig::WINDOW_HEIGHT_MIN {
            let clamped_h = AppConfig::clamp_window_height(observed_h);
            let h_changed = (clamped_h - self.base_height()).abs() >= 1.0 || pending_h.is_some();
            self.last_observed_visual_height = clamped_h;
            if h_changed {
                self.runtime.persist_window_height(Some(clamped_h));
                any_geometry_persisted = true;
            }
        } else if let Some(h) = pending_h {
            self.runtime.persist_window_height(Some(h));
            any_geometry_persisted = true;
        }

        let cur_is_slim = self.page == ActivePage::History && self.history.read(cx).is_slim();
        let observed_w =
            (f32::from(window.viewport_size().width) - window_shadow_margin() * 2.0).round();
        let pending_w = self.pending_width_persist.take();
        let (configured_w, clamped_w) = if cur_is_slim {
            (self.slim_width(), AppConfig::clamp_slim_width(observed_w))
        } else {
            (self.dual_width(), AppConfig::clamp_dual_width(observed_w))
        };
        if observed_w >= 80.0 {
            let w_changed = (clamped_w - configured_w).abs() >= 1.0 || pending_w.is_some();
            self.last_observed_width_is_slim = cur_is_slim;
            self.last_observed_visual_width = clamped_w;
            if w_changed {
                self.runtime
                    .persist_window_width(cur_is_slim, Some(clamped_w));
                self.pre_expand_origin = None;
                self.expanded_settled_origin = None;
                self.pre_settings_origin = None;
                self.settings_settled_origin = None;
                any_geometry_persisted = true;
            }
        } else if let Some((is_slim, w)) = pending_w {
            self.runtime.persist_window_width(is_slim, Some(w));
            any_geometry_persisted = true;
        }

        // Persist the resting top-left visual origin as well so resizing from the left or top
        // edges/corners never snaps the window back to its pre-resize origin on subsequent summons.
        if any_geometry_persisted
            && let Some(origin) = self
                .runtime
                .platform
                .window_frame
                .main_window_visual_origin()
        {
            self.runtime.persist_window_origin(origin);
        }
    }

    /// Reads live physical visual `(origin, width, height)` directly from OS window geometry when
    /// available, falling back cleanly to logical `window.viewport_size()`.
    pub(super) fn current_physical_visual_metrics(
        window: &Window,
        fallback_w: f32,
        fallback_h: f32,
        scale: f32,
    ) -> (Option<(i32, i32)>, i32, i32, f32) {
        let platform = global_platform_bundle();
        if let Some((l, t, r, b)) = platform.window_frame.main_window_visual_rect() {
            let phys_w = (r - l).max(24);
            let phys_h = (b - t).max(24);
            let logical_w = phys_w as f32 / scale.max(0.5);
            return (Some((l, t)), phys_w, phys_h, logical_w);
        }
        let actual_w =
            (f32::from(window.viewport_size().width) - window_shadow_margin() * 2.0).round();
        let logical_w = if actual_w >= 80.0 {
            actual_w
        } else {
            fallback_w
        };
        let phys_w = (logical_w * scale).round() as i32;
        let phys_h = (fallback_h * scale).round() as i32;
        (
            platform.window_frame.main_window_visual_origin(),
            phys_w,
            phys_h,
            logical_w,
        )
    }

    fn handle_blind_drag_move(
        &mut self,
        ev: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.drag.on_mouse_move(ev, window, cx) {
            return;
        }
        if let Some(pos) = self.runtime.platform.display.cursor_screen_pos() {
            self.drag_velocity.record(pos, Instant::now());
        }
        if self.shell_morph.is_some() || self.hover_open_task.is_some() {
            let _ = self.cancel_pending_geometry();
            self.history
                .update(cx, |h, cx| h.set_drawer_transition(None, cx));
        }
        if self.stage == FloatingStage::MiniCapsuleIdle {
            self.capsule_collapse_task = None;
        }
    }

    fn arm_delayed_capsule_collapse(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        if crate::shell::is_main_window_user_resizing() {
            return;
        }
        let delay_ms = self.runtime.snapshot_config().capsule_collapse_delay_ms;
        let geom_token = self.geom_gen;
        let win_handle = window.window_handle();
        self.capsule_collapse_task = Some(cx.spawn(async move |weak, cx| {
            if delay_ms > 0 {
                cx.background_executor()
                    .timer(Duration::from_millis(delay_ms))
                    .await;
            }
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = weak.update(cx, |ws, cx| {
                    if ws.geom_gen != geom_token
                        || ws.is_pointer_over
                        || is_blind_dragging()
                        || crate::shell::is_main_window_user_resizing()
                    {
                        return;
                    }
                    if ws.stage == FloatingStage::FullPanel {
                        let already_closing =
                            ws.shell_morph.is_some_and(|m| m.is_closing_to_idle());
                        let lock = ws.hover_expand_lock_state(window, cx);
                        if cbx_shell_fsm::should_promote_hover_expanded_to_focused(lock) {
                            ws.hover_expanded_panel = false;
                            ws.is_focused = true;
                        } else if cbx_shell_fsm::should_collapse_hover_expanded_panel(
                            cbx_shell_fsm::HoverExpandedCollapseInput {
                                lock,
                                already_closing,
                                pointer_over_any_surface: ws.is_pointer_over,
                                elapsed_since_leave: Some(Duration::from_millis(delay_ms)),
                                collapse_delay: Duration::from_millis(delay_ms),
                            },
                        ) {
                            ws.enter_mini_capsule_idle(window, cx);
                        }
                    }
                });
            });
        }));
    }

    pub fn finish_blind_drag(&mut self, window: &Window, cx: &mut Context<'_, Self>) -> bool {
        let now = Instant::now();
        let release_velocity = self.drag_velocity.velocity_px_per_sec(now);
        self.drag_velocity.reset();
        let was_dragging = self.drag.on_mouse_up();
        if was_dragging {
            self.hover_entered_at = None;
            self.hover_left_at = None;
            self.capsule_collapse_task = None;
            let scale = window.scale_factor().max(0.5);
            self.runtime.update_display_scale_factor(scale);
            let auto_snap = self.runtime.snapshot_config().auto_edge_snap;
            let snap_phys = if auto_snap {
                (CAPSULE_SNAP_THRESHOLD_LOGICAL * scale).round() as i32
            } else {
                0
            };
            let platform = &self.runtime.platform;
            if self.stage == FloatingStage::MiniCapsuleIdle {
                let phys_margin = (CAPSULE_DOCK_MARGIN_LOGICAL * scale).round() as i32;
                if let (Some(cur_rect), Some(work)) = (
                    platform.window_frame.main_window_visual_rect(),
                    platform.display.main_window_monitor_work_area(),
                ) {
                    let outcome = compute_capsule_snap_after_drag_with_velocity(
                        ScreenRect::from_tuple(cur_rect),
                        ScreenRect::from_tuple(work),
                        phys_margin,
                        snap_phys,
                        scale,
                        release_velocity,
                    );
                    let moved_to_snap = cur_rect.0 != outcome.vis_x || cur_rect.1 != outcome.vis_y;
                    let size_changed = (cur_rect.2 - cur_rect.0) != outcome.phys_w
                        || (cur_rect.3 - cur_rect.1) != outcome.phys_h;
                    let geom_token = self.geom_gen;
                    let target_x = outcome.vis_x;
                    let target_y = outcome.vis_y;
                    let target_w = outcome.phys_w;
                    let target_h = outcome.phys_h;
                    let move_gen = Rc::clone(self.drag.move_gen());
                    let next_move = move_gen.get().wrapping_add(1);
                    move_gen.set(next_move);
                    cx.spawn(async move |this, cx| {
                        let still_valid = this
                            .read_with(cx, |ws, _| ws.geom_gen == geom_token)
                            .unwrap_or(false);
                        if !still_valid || move_gen.get() != next_move {
                            return;
                        }
                        if size_changed {
                            sync_native_shadow_region_scaled(scale, CAPSULE_IDLE_RADIUS);
                            let _ = global_platform_bundle()
                                .window_frame
                                .apply_main_window_visual_bounds(
                                    target_x, target_y, target_w, target_h, None,
                                );
                        } else {
                            let _ = global_platform_bundle()
                                .window_frame
                                .move_main_window_visual_to(target_x, target_y);
                        }
                    })
                    .detach();
                    self.free_capsule_panel_offset = None;
                    self.capsule_placement = outcome.placement;
                    if moved_to_snap || size_changed {
                        self.capsule_scale_spring = Some((
                            SpringState::with_velocity(
                                1.0,
                                1.0,
                                -2.2,
                                SpringConfig::capsule_bounce(),
                            ),
                            now,
                        ));
                        self.schedule_animation_frame(window, cx);
                    }
                    cx.notify();
                }
            } else if let Some((pl, pt, pr, pb)) = platform.window_frame.main_window_visual_rect() {
                self.runtime.persist_window_origin((pl, pt));
                let (next_placement, next_offset) = update_placement_after_panel_drag(
                    ScreenRect::from_tuple((pl, pt, pr, pb)),
                    platform
                        .display
                        .main_window_monitor_work_area()
                        .map(ScreenRect::from_tuple),
                    self.capsule_placement,
                    self.free_capsule_panel_offset,
                    scale,
                    snap_phys,
                );
                self.capsule_placement = next_placement;
                self.free_capsule_panel_offset = next_offset;
            }
        }
        was_dragging
    }
}

impl Render for AppWorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.render_count = self.render_count.wrapping_add(1);
        let now = Instant::now();
        if !self.has_active_animations() {
            let cfg = self.runtime.snapshot_config();
            let resolved = ThemeSignature::from_config(&cfg, window.appearance());
            if resolved != self.active_theme_sig && self.theme_transition.is_none() {
                self.sync_theme_transition(window, cx);
            }
        }

        let pad2 = window_shadow_margin() * 2.0;
        let live_visual_w = (f32::from(window.viewport_size().width) - pad2).max(0.0);
        let live_visual_h = (f32::from(window.viewport_size().height) - pad2).max(0.0);
        let user_resizing_now = crate::shell::is_main_window_user_resizing();
        let os_visual_size = if self.stage == FloatingStage::MiniCapsuleIdle {
            let scale = window.scale_factor().max(0.5);
            self.runtime
                .platform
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
        if crate::shell::should_guard_oversized_capsule_render(
            self.stage,
            self.shell_morph.is_some(),
            self.locked_shell_rect.is_some(),
            self.pending_stage_transition,
            user_resizing_now,
            (live_visual_w, live_visual_h),
            os_visual_size,
        ) {
            tracing::warn!(
                visual_w = live_visual_w,
                visual_h = live_visual_h,
                "self-healing oversized MiniCapsuleIdle state back to FullPanel"
            );
            let _ = self.cancel_pending_geometry();
            self.stage = FloatingStage::FullPanel;
            self.hover_expanded_panel = false;
            self.is_focused = true;
            sync_native_shadow_region_scaled(window.scale_factor(), LayoutSpec::WINDOW_RADIUS);
        }

        self.schedule_animation_frame(window, cx);
        self.sync_stage_min_visual_size(cx);

        let palette = self.rendered_palette.clone();
        let is_capsule_mode = self.stage == FloatingStage::MiniCapsuleIdle;

        if !is_capsule_mode
            && !self.is_morphing_or_locked()
            && crate::shell::is_main_window_user_resizing()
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

            let cur_is_slim = self.page == ActivePage::History && self.history.read(cx).is_slim();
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

        let morph_sample = self.shell_morph.map(|m| (m, m.sample(now)));
        let locked_rect = self.locked_shell_rect;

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

        let body: AnyElement = match self.stage {
            FloatingStage::MiniCapsuleIdle => {
                let act = Rc::clone(&self.on_action);
                let queue_snap = self.runtime.paste_queue_snapshot();
                render_idle_mini_capsule(
                    self.capsule_placement.is_horizontal(),
                    capsule_scale,
                    1.0,
                    capsule_pulse_strength,
                    queue_snap,
                    &palette,
                    Rc::new(move || act(ShellAction::CapsuleExpandFull)),
                )
            }
            FloatingStage::FullPanel => {
                let base_content = match self.page {
                    ActivePage::History => self.history.clone().into_any_element(),
                    ActivePage::Settings => self.settings.clone().map_or_else(
                        || self.history.clone().into_any_element(),
                        |s| s.into_any_element(),
                    ),
                };
                let content_with_morph = if let Some((m, _)) = morph_sample {
                    if m.fluid_drawer.is_some() {
                        div()
                            .size_full()
                            .opacity(effective_panel_opacity)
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
                                    .opacity(effective_panel_opacity)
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
                if capsule_glass_blend > 0.01 {
                    let act = Rc::clone(&self.on_action);
                    let queue_snap = self.runtime.paste_queue_snapshot();
                    let capsule_overlay = render_idle_mini_capsule(
                        self.capsule_placement.is_horizontal(),
                        1.0,
                        capsule_glass_blend,
                        0.0,
                        queue_snap,
                        &palette,
                        Rc::new(move || act(ShellAction::CapsuleExpandFull)),
                    );
                    div()
                        .relative()
                        .size_full()
                        .child(staged_panel)
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .opacity(capsule_glass_blend)
                                .child(capsule_overlay),
                        )
                        .into_any_element()
                } else {
                    staged_panel
                }
            }
        };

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
            capsule_pulse_strength,
            capsule_glass_blend,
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
                    this.capsule_collapse_task = None;
                    this.drag_velocity.reset();
                    if let Some(pos) = this.runtime.platform.display.cursor_screen_pos() {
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
            let now = Instant::now();
            if *hovered {
                this.capsule_collapse_task = None;
                if this.stage == FloatingStage::MiniCapsuleIdle {
                    this.runtime.remember_foreground_window();
                    (this.on_action)(ShellAction::WakeStandby);
                    this.is_pointer_over = true;
                    if !this.suppress_hover_until_leave
                        && !this.pending_stage_transition
                        && !is_blind_dragging()
                    {
                        this.hover_entered_at = Some(now);
                        this.hover_left_at = None;
                        this.capsule_hover_pop_start = Some(now);
                        this.capsule_scale_spring = None;
                        this.schedule_animation_frame(window, cx);
                        if this.capsule_expand_trigger == CapsuleExpandTrigger::Hover {
                            let geom_token = this.geom_gen;
                            let win_handle = window.window_handle();
                            this.hover_open_task = Some(cx.spawn(async move |weak, cx| {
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
                                            && ws.capsule_expand_trigger
                                                == CapsuleExpandTrigger::Hover
                                        {
                                            ws.restore_full_panel(true, true, window, cx);
                                        }
                                    });
                                });
                            }));
                        }
                        cx.notify();
                    }
                } else if !this.is_pointer_over {
                    this.is_pointer_over = true;
                    this.hover_entered_at = Some(now);
                    this.hover_left_at = None;
                    cx.notify();
                }
            } else if this.stage == FloatingStage::MiniCapsuleIdle {
                this.hover_open_task = None;
                this.is_pointer_over = false;
                this.suppress_hover_until_leave = false;
                this.hover_left_at = Some(now);
                this.hover_entered_at = None;
                this.capsule_hover_pop_start = None;
                if let Some((ref mut spring, _)) = this.capsule_scale_spring {
                    spring.retarget(1.0);
                }
                cx.notify();
            } else if this
                .runtime
                .platform
                .window_focus
                .is_cursor_over_main_window()
                .is_none()
                && this.is_pointer_over
            {
                this.is_pointer_over = false;
                this.suppress_hover_until_leave = false;
                this.hover_left_at = Some(now);
                this.hover_entered_at = None;
                if this.hover_expanded_panel {
                    this.arm_delayed_capsule_collapse(window, cx);
                }
                cx.notify();
            }
        }));

        let scale = window.scale_factor().max(0.5);
        self.runtime.update_display_scale_factor(scale);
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

fn window_resize_handles(
    layout: ResizeHandleLayout,
    cx: &mut Context<'_, AppWorkspaceView>,
) -> Vec<AnyElement> {
    let inset = layout.handle_inset;
    let edge_t = layout.edge_thickness;
    let corner = layout.corner_span;
    let clear = layout.edge_clear;
    let alpha_hit = layout.needs_alpha_hit_surface;
    use CursorStyle as Cs;
    use ResizeEdge as Re;
    use WindowResizeEdge as We;

    vec![
        resize_handle(
            "resize-n",
            We::Top,
            Re::Top,
            Cs::ResizeUpDown,
            alpha_hit,
            cx,
            |d| {
                d.top(px(inset))
                    .left(px(clear))
                    .right(px(clear))
                    .h(px(edge_t))
            },
        ),
        resize_handle(
            "resize-s",
            We::Bottom,
            Re::Bottom,
            Cs::ResizeUpDown,
            alpha_hit,
            cx,
            |d| {
                d.bottom(px(inset))
                    .left(px(clear))
                    .right(px(clear))
                    .h(px(edge_t))
            },
        ),
        resize_handle(
            "resize-w",
            We::Left,
            Re::Left,
            Cs::ResizeLeftRight,
            alpha_hit,
            cx,
            |d| {
                d.left(px(inset))
                    .top(px(clear))
                    .bottom(px(clear))
                    .w(px(edge_t))
            },
        ),
        resize_handle(
            "resize-e",
            We::Right,
            Re::Right,
            Cs::ResizeLeftRight,
            alpha_hit,
            cx,
            |d| {
                d.right(px(inset))
                    .top(px(clear))
                    .bottom(px(clear))
                    .w(px(edge_t))
            },
        ),
        resize_handle(
            "resize-nw",
            We::TopLeft,
            Re::TopLeft,
            Cs::ResizeUpLeftDownRight,
            alpha_hit,
            cx,
            |d| d.top(px(inset)).left(px(inset)).size(px(corner)),
        ),
        resize_handle(
            "resize-ne",
            We::TopRight,
            Re::TopRight,
            Cs::ResizeUpRightDownLeft,
            alpha_hit,
            cx,
            |d| d.top(px(inset)).right(px(inset)).size(px(corner)),
        ),
        resize_handle(
            "resize-sw",
            We::BottomLeft,
            Re::BottomLeft,
            Cs::ResizeUpRightDownLeft,
            alpha_hit,
            cx,
            |d| d.bottom(px(inset)).left(px(inset)).size(px(corner)),
        ),
        resize_handle(
            "resize-se",
            We::BottomRight,
            Re::BottomRight,
            Cs::ResizeUpLeftDownRight,
            alpha_hit,
            cx,
            |d| d.bottom(px(inset)).right(px(inset)).size(px(corner)),
        ),
    ]
}

fn resize_handle(
    id: &'static str,
    native_edge: WindowResizeEdge,
    gpui_edge: ResizeEdge,
    cursor: CursorStyle,
    needs_alpha_hit_surface: bool,
    cx: &mut Context<'_, AppWorkspaceView>,
    position: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
) -> AnyElement {
    position(div().id(id).absolute().cursor(cursor))
        // Minimal 1/255 alpha (`0.004`) keeps outer border-straddling strips invisible while
        // preventing macOS WindowServer from passing hover cursors and clicks through clear pixels.
        .when(needs_alpha_hit_surface, |d| {
            d.bg(gpui_kit::hsla(0.0, 0.0, 0.0, 0.004))
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                let _ = this.cancel_pending_geometry();
                this.hover_expanded_panel = false;
                this.is_focused = true;
                this.hover_left_at = None;
                this.sync_stage_min_visual_size(cx);
                reset_blind_drag_click_guard();
                USER_RESIZE_ARMED.store(true, Ordering::Release);
                cbx_ui_primitives::request_active_input_promotion();
                cx.stop_propagation();
                start_borderless_window_resize(native_edge, gpui_edge, window);
            }),
        )
        .into_any_element()
}
