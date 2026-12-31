//! Unified floating workspace view hosting the history panel, inline settings center,
//! floating liquid-glass mini-capsule chrome, borderless 8-edge resize handles, and blind-drag handling.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use cbx_platform::PlatformBundle;
use cbx_ui_core::image_registry::ImageRegistry;

use crate::shell_ports::WorkspacePorts;

use gpui_kit::Subscription;

use cbx_domain::{AppConfig, CapsuleExpandTrigger, LayoutSpec};
use cbx_platform_shared::{compute_resize_handle_layout, global_window_chrome};
use cbx_shell_fsm::{
    CapsulePlacement, DragVelocityTracker, ScreenRect, clamp_height_to_work_area,
    compute_capsule_snap_after_drag_with_velocity, snap_to_physical_px,
    update_placement_after_panel_drag,
};
use cbx_ui_primitives::{
    MotionSpec, SpringConfig, SpringState, ThemePalette, ThemeSignature, is_blind_dragging,
    lerp_f32, spring_overshoot, sync_component_theme, ui_font_family,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, MouseButton, MouseDownEvent, MouseMoveEvent, Render, Task,
    Window, div, px,
};

use crate::capsule::{
    CAPSULE_IDLE_WIDTH, CAPSULE_PULSE_MS, capsule_liquid_glass_style_blended,
    compute_capsule_morph_blend, render_idle_mini_capsule,
};
use crate::effect_executor::{BlindDragTracker, sync_native_shadow_region_scaled};
use crate::layout_transition::{PageTransition, ShellMorphAnim, ThemeTransition};
use cbx_ui_core::platform_bridge::{global_platform_bundle, window_shadow_margin};
use cbx_ui_history::{HistoryNavigation, HistoryPanel};
use cbx_ui_settings::SettingsView;
#[path = "workspace_render.rs"]
mod workspace_render;
#[path = "workspace_resize.rs"]
mod workspace_resize;
use self::workspace_resize::window_resize_handles;

use crate::{
    ActivePage, CAPSULE_DOCK_MARGIN_LOGICAL, CAPSULE_IDLE_RADIUS, CAPSULE_SNAP_THRESHOLD_LOGICAL,
    FloatingStage, ShellAction, USER_RESIZE_ARMED,
};

/// Unified single floating window workspace hosting the dual-form frosted capsule,
/// slim single-column panel (`336x440`), and dual-pane / Settings panel (`700x440`).
pub struct AppWorkspaceView {
    pub(super) ports: WorkspacePorts,
    pub(super) platform: Arc<PlatformBundle>,
    pub(super) panel_policy: cbx_shell_fsm::PanelPolicy,
    pub(super) view_session: Rc<Cell<cbx_shell_fsm::SessionId>>,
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
    mounted: Option<MountedWorkspace>,
    standby_navigation: Option<HistoryNavigation>,

    pub(super) drag: BlindDragTracker,
    pub(super) drag_velocity: DragVelocityTracker,

    pub(super) window_geom_task: Option<Task<()>>,
    pub(super) hover_open_task: Option<Task<()>>,
    pub(super) geom_gen: u64,
    pub(super) render_count: u64,
    pub(super) pending_stage_transition: bool,
    /// Geometry token of a silent capsule restore whose native capsule bounds have not landed
    /// yet; the window still holds its previous footprint until the placement task runs.
    pub(super) capsule_placement_in_flight: Option<u64>,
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
    /// Reports own-window keyboard focus changes to the shell's input session.
    _activation_observer: Subscription,
    _display_observer: Subscription,
    /// Tells the shell that view or history state the focus policy reads may have changed.
    _focus_fact_observer: Subscription,
}

struct MountedWorkspace {
    history: Entity<HistoryPanel>,
    settings: Option<Entity<SettingsView>>,
    _history_focus_observer: Subscription,
    action_lifetime: Arc<()>,
}

impl AppWorkspaceView {
    pub(super) fn new(
        ports: WorkspacePorts,
        platform: Arc<PlatformBundle>,
        images: Rc<ImageRegistry>,
        on_action: Rc<dyn Fn(ShellAction)>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let policy = cbx_shell_fsm::PanelPolicy::from_capabilities(&ports.shell().capabilities());
        let mut shell = Self::new_capsule(
            ports,
            platform,
            policy,
            Rc::default(),
            on_action,
            window,
            cx,
        );
        shell.stage = FloatingStage::FullPanel;
        shell.is_focused = true;
        shell.mount_workspace_with_registry(images, window, cx);
        shell
    }

    pub(super) fn new_capsule(
        ports: WorkspacePorts,
        platform: Arc<PlatformBundle>,
        panel_policy: cbx_shell_fsm::PanelPolicy,
        view_session: Rc<Cell<cbx_shell_fsm::SessionId>>,
        on_action: Rc<dyn Fn(ShellAction)>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let cfg = ports.config().snapshot_config();
        let capsule_placement = if cfg.window.remembered_window_origin.is_some()
            && cfg.portable.popup_position == cbx_domain::WindowPopupPosition::RememberLast
        {
            platform
                .display
                .main_window_monitor_work_area()
                .or_else(|| platform.display.cursor_monitor_work_area())
                .and_then(|work| {
                    cbx_shell_fsm::placement::remembered_capsule(
                        &cfg,
                        ScreenRect::from_tuple(work),
                        window.scale_factor().max(0.5),
                        None,
                    )
                })
                .unwrap_or_default()
        } else {
            CapsulePlacement::default()
        };
        let active_theme_sig = ThemeSignature::from_config(&cfg, window.appearance());
        let rendered_palette = ThemePalette::resolve_for_config(&cfg, window.appearance());
        sync_component_theme(&rendered_palette, Some(window), cx);

        let focus_session = Rc::clone(&view_session);
        let focus_sink = Rc::clone(&on_action);
        let activation_observer =
            cx.observe_window_activation(window, move |workspace, window, cx| {
                let active = window.is_window_active();
                if active {
                    workspace.refresh_visible_settings_capabilities(cx);
                }
                focus_sink(ShellAction::OwnFocusChanged(focus_session.get(), active));
            });
        let entity = cx.weak_entity();
        let display_observer = cx.observe_displays(move |_, cx| {
            if let Some(workspace) = entity.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    workspace.refresh_visible_settings_capabilities(cx);
                });
            }
        });
        let focus_fact_observer =
            cx.observe_self(|this, _| (this.on_action)(ShellAction::FocusFactsChanged));

        Self {
            ports,
            platform,
            panel_policy,
            on_action,
            view_session,
            page: ActivePage::History,
            stage: FloatingStage::MiniCapsuleIdle,
            capsule_expand_trigger: cfg.portable.capsule_expand_trigger,
            window_pinned: false,
            hover_expanded_panel: false,
            capsule_placement,
            free_capsule_panel_offset: None,
            history_snapshot_dirty: false,
            was_slim_before_settings: false,
            pre_settings_origin: None,
            settings_settled_origin: None,
            pre_expand_origin: None,
            expanded_settled_origin: None,
            is_focused: false,
            is_pointer_over: false,
            hover_entered_at: None,
            hover_left_at: None,
            suppress_hover_until_leave: false,
            mounted: None,
            standby_navigation: None,

            drag: BlindDragTracker::new(),
            drag_velocity: DragVelocityTracker::new(),
            window_geom_task: None,
            hover_open_task: None,
            geom_gen: Self::next_geometry_generation(),
            render_count: 0,
            pending_stage_transition: false,
            capsule_placement_in_flight: None,
            locked_shell_rect: None,
            locked_shell_hide_content: false,
            last_observed_visual_height: cfg.effective_window_height(),
            pending_height_persist: None,
            last_observed_visual_width: if cfg.window.is_compact_mode {
                cfg.effective_slim_width()
            } else {
                cfg.effective_dual_width()
            },
            last_observed_width_is_slim: cfg.window.is_compact_mode,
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
            _activation_observer: activation_observer,
            _display_observer: display_observer,
            _focus_fact_observer: focus_fact_observer,
        }
    }

    pub(super) fn history(&self) -> Option<&Entity<HistoryPanel>> {
        self.mounted.as_ref().map(|panel| &panel.history)
    }

    pub(super) fn settings_view(&self) -> Option<&Entity<SettingsView>> {
        self.mounted
            .as_ref()
            .and_then(|panel| panel.settings.as_ref())
    }

    pub(super) fn clear_settings(&mut self) {
        if let Some(panel) = &mut self.mounted {
            panel.settings = None;
        }
    }

    pub(super) fn update_history<R>(
        &self,
        cx: &mut App,
        f: impl FnOnce(&mut HistoryPanel, &mut Context<'_, HistoryPanel>) -> R,
    ) -> Option<R> {
        self.history().map(|history| history.update(cx, f))
    }

    pub(super) fn workspace_is_slim(&self, cx: &App) -> bool {
        self.history().map_or_else(
            || self.ports.config().snapshot_config().window.is_compact_mode,
            |history| history.read(cx).is_slim(),
        )
    }

    pub(super) fn mount_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if self.mounted.is_some() {
            return false;
        }
        let images = Rc::new(ImageRegistry::new(self.ports.query(), self.ports.desktop()));
        self.mount_workspace_with_registry(images, window, cx);
        true
    }

    fn mount_workspace_with_registry(
        &mut self,
        images: Rc<ImageRegistry>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let ports = (self.ports.history)();
        let lifetime = Arc::new(());
        let weak_lifetime = Arc::downgrade(&lifetime);
        let view_session = Rc::clone(&self.view_session);
        let dispatch = Rc::clone(&self.on_action);
        let paste = Rc::clone(&self.ports.paste);
        let undo = cx
            .try_global::<cbx_ui_history::HistoryUndo>()
            .cloned()
            .unwrap_or_else(|| {
                let undo = cbx_ui_history::HistoryUndo::new();
                cx.set_global(undo.clone());
                undo
            });
        let navigation = self.standby_navigation.take();
        let history = cx.new(|cx| {
            let mut history = HistoryPanel::with_navigation(
                ports,
                images,
                Rc::new(move |request| {
                    let action = if matches!(request, cbx_ui_history::PanelRequest::AfterPaste) {
                        ShellAction::AfterPaste(
                            weak_lifetime.clone(),
                            paste.pending_paste_handoff(),
                        )
                    } else {
                        ShellAction::Panel(weak_lifetime.clone(), view_session.get(), request)
                    };
                    dispatch(action);
                }),
                navigation,
                window,
                cx,
            );
            history.set_undo_owner(undo);
            history
        });
        let observer = cx.observe(&history, |this, _, _| {
            (this.on_action)(ShellAction::FocusFactsChanged);
        });
        self.mounted = Some(MountedWorkspace {
            history,
            settings: None,
            _history_focus_observer: observer,
            action_lifetime: lifetime,
        });
        cbx_host::perf_trace::mark("workspace_attached");
    }

    pub(super) fn retire_workspace(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.stage == FloatingStage::FullPanel && self.drag.has_moved() {
            self.finish_blind_drag(window, cx);
        }
        if let Some(panel) = self.mounted.take() {
            window.blur(cx);
            self.ports.engine().set_ui_visible(false);
            drop(panel.action_lifetime);
            self.standby_navigation = panel.history.read(cx).standby_navigation();
            panel.history.update(cx, |history, cx| {
                history.reclaim_deep_idle_caches(window, cx);
            });
            self.page = ActivePage::History;
            self.page_transition = None;
            cbx_host::perf_trace::mark("workspace_detached");
        }
    }

    pub(super) fn refresh_visible_settings_capabilities(&self, cx: &mut App) {
        if self.page == ActivePage::Settings
            && let Some(settings) = self.settings_view()
        {
            settings.update(cx, |view, cx| view.refresh_platform_capabilities(cx));
        }
    }

    /// Creates a standalone workspace view without a resident `ShellController`
    /// for `--smoke-test` startup checks and headless GPUI UI tests.
    pub fn new_standalone_with_ports(
        ports: WorkspacePorts,
        platform: Arc<PlatformBundle>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let images = Rc::new(ImageRegistry::new(ports.query(), ports.desktop()));
        Self::new(ports, platform, images, Rc::new(|_| {}), window, cx)
    }

    #[cfg(test)]
    pub(crate) fn new_standalone(
        runtime: Rc<cbx_host::runtime::AppRuntime>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let platform = Arc::clone(&runtime.platform);
        let ports = crate::startup::project_runtime_to_workspace_ports(&runtime);
        Self::new_standalone_with_ports(ports, platform, window, cx)
    }

    #[cfg(test)]
    pub(crate) fn test_history(&self) -> Entity<HistoryPanel> {
        self.history().expect("test workspace mounted").clone()
    }

    #[cfg(test)]
    pub(crate) fn test_settings(&self) -> Option<Entity<SettingsView>> {
        self.settings_view().cloned()
    }

    #[cfg(test)]
    pub(crate) fn test_enter_capsule_stage_immediate(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let _ = self.cancel_pending_geometry();
        self.stage = FloatingStage::MiniCapsuleIdle;
        self.retire_workspace(window, cx);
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
        self.ports.config().snapshot_config().effective_dual_width()
    }

    pub(super) fn slim_width(&self) -> f32 {
        self.ports.config().snapshot_config().effective_slim_width()
    }

    pub(super) fn base_height(&self) -> f32 {
        self.ports
            .config()
            .snapshot_config()
            .effective_window_height()
    }

    pub(super) fn base_height_for_monitor(&self, scale: f32) -> f32 {
        clamp_height_to_work_area(
            self.base_height(),
            self.platform.display.main_window_monitor_work_area(),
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

    pub fn is_effectively_window_pinned(&self, cx: &App) -> bool {
        self.window_pinned
            || self
                .history()
                .is_some_and(|history| history.read(cx).is_window_pinned())
    }

    pub fn is_transient_hold_exempt(&self, cx: &App) -> bool {
        self.ports.shell().has_active_modal_dialog()
            || crate::is_main_window_user_resizing()
            || self
                .history()
                .is_some_and(|history| history.read(cx).is_transient_hold_exempt(cx))
    }

    pub fn is_blur_exempt(&self, cx: &App) -> bool {
        self.is_on_settings()
            || self.is_effectively_window_pinned(cx)
            || self.is_transient_hold_exempt(cx)
    }

    /// Dismisses transient history overlays (context menu or group dropdown) on outside clicks or blur.
    pub fn dismiss_transient_popovers(&mut self, cx: &mut Context<'_, Self>) -> bool {
        self.update_history(cx, |h, cx| h.dismiss_transient_popovers(cx))
            .unwrap_or(false)
    }

    // Queued callbacks can outlive their window, so generations must span workspaces.
    pub(super) fn next_geometry_generation() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    /// Cancels any in-flight async geometry, morph, or hover tasks and returns a fresh generation token.
    pub(super) fn cancel_pending_geometry(&mut self) -> u64 {
        self.geom_gen = Self::next_geometry_generation();
        self.window_geom_task = None;
        self.hover_open_task = None;
        self.pending_stage_transition = false;
        self.capsule_placement_in_flight = None;
        self.locked_shell_rect = None;
        self.locked_shell_hide_content = false;
        self.shell_morph = None;
        self.geom_gen
    }

    /// Marks the silent capsule placement minted under `geom_token` as settled so the oversized
    /// capsule guard watches the native footprint again.
    pub(crate) fn finish_capsule_placement(&mut self, geom_token: u64, cx: &mut Context<'_, Self>) {
        if self.capsule_placement_in_flight == Some(geom_token) {
            self.capsule_placement_in_flight = None;
            cx.notify();
        }
    }

    /// Geometry token of the in-flight silent capsule placement, if any.
    pub(crate) const fn capsule_placement_token(&self) -> Option<u64> {
        self.capsule_placement_in_flight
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
        let is_dual_or_settings = self.page == ActivePage::Settings || !self.workspace_is_slim(cx);
        let desired = Self::stage_min_visual_size_for_slim(
            is_capsule_or_morphing,
            is_dual_or_settings,
            self.slim_width(),
        );
        if (desired.0 - self.last_synced_min_visual_size.0).abs() > 0.5
            || (desired.1 - self.last_synced_min_visual_size.1).abs() > 0.5
        {
            self.last_synced_min_visual_size = desired;
            self.platform
                .window_frame
                .set_main_window_min_visual_size(desired.0, desired.1);
        }
        let desired_max = Self::stage_max_visual_size(is_dual_or_settings);
        if (desired_max.0 - self.last_synced_max_visual_size.0).abs() > 0.5
            || (desired_max.1 - self.last_synced_max_visual_size.1).abs() > 0.5
        {
            self.last_synced_max_visual_size = desired_max;
            self.platform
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
        self.update_history(cx, |h, cx| h.set_window_pinned(pinned, cx));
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
        self.mount_workspace(window, cx);
        if let Some(existing) = self.settings_view() {
            return existing.clone();
        }
        let weak_close = cx.weak_entity();
        let lifetime = self
            .mounted
            .as_ref()
            .map(|workspace| Arc::downgrade(&workspace.action_lifetime));
        let settings_ports = (self.ports.settings)();
        let created = cx.new(|cx| {
            SettingsView::new(
                settings_ports,
                Rc::new(move |win, app| {
                    if lifetime
                        .as_ref()
                        .is_some_and(|lifetime| lifetime.strong_count() != 0)
                    {
                        let _ = weak_close.update(app, |ws, cx| ws.exit_settings(win, cx));
                    }
                }),
                window,
                cx,
            )
        });
        if let Some(workspace) = &mut self.mounted {
            workspace.settings = Some(created.clone());
        }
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

    #[cfg(test)]
    pub(crate) fn release_window_preview_images(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.update_history(cx, |h, cx| h.release_window_preview_images(window, cx));
    }

    pub fn reclaim_light_idle_caches(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.page == ActivePage::History {
            self.clear_settings();
        }
        self.update_history(cx, |h, cx| h.reclaim_light_idle_caches(window, cx));
    }

    pub fn reclaim_deep_idle_caches(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.page == ActivePage::History {
            self.clear_settings();
        }
        self.update_history(cx, |h, cx| h.reclaim_deep_idle_caches(window, cx));
    }

    pub(super) fn revalidate_standby_navigation(&mut self) {
        if let Some(navigation) = &self.standby_navigation {
            let (data, _, privacy) = self.ports.query().live_epochs();
            if !navigation.is_current(data, privacy) {
                self.standby_navigation = None;
            }
        }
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
            let cfg = self.ports.config().snapshot_config();
            self.capsule_expand_trigger = cfg.portable.capsule_expand_trigger;
            self.sync_theme_transition(window, cx);
            let next_scale_pct = cfg.normalized_ui_scale_percent();
            if next_scale_pct != self.active_ui_scale_percent {
                self.active_ui_scale_percent = next_scale_pct;
                if self.stage == FloatingStage::FullPanel {
                    let target_w =
                        if self.page == ActivePage::Settings || !self.workspace_is_slim(cx) {
                            self.dual_width()
                        } else {
                            self.slim_width()
                        };
                    let target_h = self.base_height_for_monitor(window.scale_factor());
                    self.schedule_clamped_resize(target_w, target_h, None, false, window, cx);
                }
            }
            self.update_history(cx, |view, cx| {
                view.refresh_locale_placeholders(window, cx);
                view.refresh_items(cx);
            });
            if let Some(settings) = self.settings_view() {
                settings.update(cx, |view, cx| {
                    view.refresh_locale_placeholders(window, cx);
                });
            }
        }

        if toast_changed {
            self.update_history(cx, |view, cx| {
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
                if let Some(settings) = self.settings_view() {
                    settings.update(cx, |view, cx| {
                        view.refresh_active_tab_metrics();
                        cx.notify();
                    });
                }
                if !self.ports.query().render_snapshot().vault_unlocked {
                    self.update_history(cx, |view, cx| {
                        view.clear_vault_editor_if_locked(window, cx);
                    });
                }
            } else {
                self.history_snapshot_dirty = false;
                self.update_history(cx, |view, cx| {
                    view.refresh_items(cx);
                });
            }
        } else if update_changed {
            self.update_history(cx, |_, cx| cx.notify());
            if let Some(settings) = self.settings_view() {
                settings.update(cx, |view, cx| {
                    view.refresh_last_sync_status();
                    cx.notify();
                });
            }
        } else if self.page == ActivePage::Settings
            && let Some(settings) = self.settings_view()
        {
            settings.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    /// Reads the resting viewport dimensions after a user border-resize drag completes,
    /// commits modified width and height independently for slim/dual modes, and disarms `USER_RESIZE_ARMED`.
    pub fn commit_user_resize_if_armed(&mut self, window: &Window, cx: &App) {
        if cbx_platform_shared::global_window_chrome().is_main_os_size_move_active() {
            return;
        }
        if !USER_RESIZE_ARMED.swap(false, Ordering::AcqRel) {
            if let Some(h) = self.pending_height_persist.take() {
                self.ports.config().persist_window_height(Some(h));
            }
            if let Some((is_slim, w)) = self.pending_width_persist.take() {
                self.ports.config().persist_window_width(is_slim, Some(w));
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
                self.ports.config().persist_window_height(Some(clamped_h));
                any_geometry_persisted = true;
            }
        } else if let Some(h) = pending_h {
            self.ports.config().persist_window_height(Some(h));
            any_geometry_persisted = true;
        }

        let cur_is_slim = self.page == ActivePage::History && self.workspace_is_slim(cx);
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
                self.ports
                    .config()
                    .persist_window_width(cur_is_slim, Some(clamped_w));
                self.pre_expand_origin = None;
                self.expanded_settled_origin = None;
                self.pre_settings_origin = None;
                self.settings_settled_origin = None;
                any_geometry_persisted = true;
            }
        } else if let Some((is_slim, w)) = pending_w {
            self.ports.config().persist_window_width(is_slim, Some(w));
            any_geometry_persisted = true;
        }

        // Persist the resting top-left visual origin as well so resizing from the left or top
        // edges/corners never snaps the window back to its pre-resize origin on subsequent summons.
        if any_geometry_persisted
            && let Some(origin) = self.platform.window_frame.main_window_visual_origin()
        {
            self.ports.config().persist_window_placement(origin, None);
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
        if self.drag.has_moved() && ev.pressed_button != Some(gpui_kit::MouseButton::Left) {
            self.finish_blind_drag(window, cx);
            return;
        }
        let was_dragging = cbx_ui_primitives::is_blind_dragging();
        if !self.drag.on_mouse_move(ev, window, cx) {
            return;
        }
        if !was_dragging && cbx_ui_primitives::is_blind_dragging() {
            // Wake the shell focus pump so the global pointer-button watch arms immediately when
            // blind dragging starts from a docked capsule.
            cx.notify();
        }
        if let Some(pos) = self.platform.display.cursor_screen_pos() {
            self.drag_velocity.record(pos, Instant::now());
        }
        if self.shell_morph.is_some() || self.hover_open_task.is_some() {
            let _ = self.cancel_pending_geometry();
            self.update_history(cx, |h, cx| h.set_drawer_transition(None, cx));
        }
    }

    pub fn finish_blind_drag(&mut self, window: &Window, cx: &mut Context<'_, Self>) -> bool {
        let now = Instant::now();
        let release_velocity = self.drag_velocity.velocity_px_per_sec(now);
        self.drag_velocity.reset();
        let was_dragging = self.drag.on_mouse_up();
        if was_dragging {
            self.hover_entered_at = None;
            self.hover_left_at = None;
            let scale = window.scale_factor().max(0.5);
            let auto_snap = self
                .ports
                .config()
                .snapshot_config()
                .portable
                .auto_edge_snap;
            let snap_phys = if auto_snap {
                (CAPSULE_SNAP_THRESHOLD_LOGICAL * scale).round() as i32
            } else {
                0
            };
            let platform = &self.platform;
            if self.stage == FloatingStage::MiniCapsuleIdle {
                let phys_margin = (CAPSULE_DOCK_MARGIN_LOGICAL * scale).round() as i32;
                if let (Some(cur_rect), Some(work)) = (
                    platform.window_frame.main_window_visual_rect(),
                    platform.display.main_window_monitor_work_area(),
                ) {
                    let cur_rect = self.drag.finishing_rect(cur_rect);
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
                    let cfg = self.ports.config().snapshot_config();
                    if cfg.portable.popup_position == cbx_domain::WindowPopupPosition::RememberLast
                    {
                        let width = if self.workspace_is_slim(cx) {
                            cfg.effective_slim_width()
                        } else {
                            cfg.effective_dual_width()
                        };
                        let (x, y, offset) = cbx_shell_fsm::compute_panel_bounds_from_capsule(
                            ScreenRect::new(
                                target_x,
                                target_y,
                                target_x.saturating_add(target_w),
                                target_y.saturating_add(target_h),
                            ),
                            ScreenRect::from_tuple(work),
                            outcome.placement,
                            None,
                            (width * scale).round() as i32,
                            (self.base_height_for_monitor(scale) * scale).round() as i32,
                            (cbx_shell_fsm::DOCK_MARGIN_LOGICAL * scale).round() as i32,
                        );
                        self.free_capsule_panel_offset = offset;
                        let saved = cbx_shell_fsm::placement::saved_capsule(
                            outcome.placement,
                            (target_x, target_y),
                            work,
                        );
                        self.ports
                            .config()
                            .persist_window_placement((x, y), Some(saved));
                    }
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
            } else if let Some(rect) = platform.window_frame.main_window_visual_rect() {
                let (pl, pt, pr, pb) = self.drag.finishing_rect(rect);
                self.ports.config().persist_window_placement((pl, pt), None);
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
