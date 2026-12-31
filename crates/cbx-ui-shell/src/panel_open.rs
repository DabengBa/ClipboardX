//! Panel summon path for `ShellController`: restores an existing borderless floating window
//! in place or performs the first deferred window open with post-open placement.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cbx_shell_fsm::{FocusInput, InputEvent, OPEN_BLUR_SUPPRESS_MS};

use cbx_domain::{AppConfig, LayoutSpec, WindowBlurBehavior, WindowPopupPosition, WindowRole};
use cbx_platform::PlatformBundle;
use cbx_platform_shared::NativeWindowHandle;
use cbx_shell_fsm::{
    LogicalRect, PanelFocusMode, ScreenRect, SearchFocusTrigger, ShellInput,
    compute_resting_capsule_bounds, estimate_display_scale_factor, resolve_visible_panel_topmost,
};
use gpui_kit::{AnyWindowHandle, App, AppContext, Bounds, Entity, Pixels, WindowBounds, px, size};

use crate::capsule::{CAPSULE_IDLE_HEIGHT, CAPSULE_IDLE_WIDTH};
use crate::effect_executor::{
    MainWindowShowAction, compute_initial_popup_window_bounds, is_cross_monitor_cursor_summon,
    logical_rect_to_bounds, passive_panel_show_action, resolve_and_sync_panel_placement,
    resolve_panel_placement_with_platform, sync_native_shadow_region,
};
use crate::transient_slot::{FloatingStage, SettingsOpenTarget};
use crate::{AppWorkspaceView, ShellController, build_main_window_placement};
use cbx_ui_core::platform_bridge::{
    bind_gpui_frame_window_role, effective_blur_behavior, mount_borderless_window_root,
    window_options_for_role, window_shadow_margin,
};

/// Call-site parameters describing which panel state the summon requested.
struct PanelOpenRequest {
    settings_target: Option<SettingsOpenTarget>,
    cursor_summon_override: Option<(i32, i32)>,
    open_settings_immediately: bool,
    start_in_capsule: bool,
}

/// Config and platform snapshot shared by the existing-window and fresh-open paths.
struct PanelOpenEnv {
    cfg: Arc<AppConfig>,
    effective_popup_mode: WindowPopupPosition,
    platform: Arc<PlatformBundle>,
    primary_logical: Option<(f32, f32)>,
}

/// Presentation facts gathered while re-showing an existing window before placement runs.
struct ExistingPresentation {
    view: Entity<AppWorkspaceView>,
    is_favorite: bool,
    was_hidden: bool,
    was_capsule_standby: bool,
    reposition_to_cursor: bool,
    live_scale: f32,
    focus_mode: PanelFocusMode,
    use_passive_key_hook: bool,
    passive_epoch: u64,
    currently_on_settings: bool,
    desired_visual_w: f32,
}

/// Owned inputs carried into the async settlement of a freshly opened window.
struct OpenedWindowEnv {
    platform: Arc<PlatformBundle>,
    primary_logical: Option<(f32, f32)>,
}

/// Window handle and view produced by the asynchronous first open.
struct OpenedWindow {
    handle: AnyWindowHandle,
    view: Entity<AppWorkspaceView>,
    native: Option<NativeWindowHandle>,
    latest_settings: Option<SettingsOpenTarget>,
    cursor_summon_override: Option<(i32, i32)>,
    should_standby: bool,
}

fn initial_capsule_bounds(
    cfg: &AppConfig,
    work_area: ScreenRect,
    scale: f32,
    shadow: f32,
) -> Bounds<Pixels> {
    let placement = cbx_shell_fsm::placement::remembered_capsule(cfg, work_area, scale, None)
        .unwrap_or_default();
    let dock_margin = (crate::CAPSULE_DOCK_MARGIN_LOGICAL * scale).round() as i32;
    let (x, y, _, _, _) = compute_resting_capsule_bounds(work_area, placement, dock_margin, scale);
    let (width, height) = placement.capsule_logical_size();
    logical_rect_to_bounds(LogicalRect {
        x: x as f32 / scale - shadow,
        y: y as f32 / scale - shadow,
        width: width + shadow * 2.0,
        height: height + shadow * 2.0,
    })
}

impl ShellController {
    pub(super) fn ensure_window(
        &mut self,
        settings_target: Option<SettingsOpenTarget>,
        cursor_summon_override: Option<(i32, i32)>,
        cx: &mut App,
    ) {
        self.ensure_window_mode(settings_target, cursor_summon_override, false, cx);
    }

    pub(super) fn ensure_window_mode(
        &mut self,
        settings_target: Option<SettingsOpenTarget>,
        cursor_summon_override: Option<(i32, i32)>,
        start_in_capsule: bool,
        cx: &mut App,
    ) {
        cbx_host::perf_trace::mark("ensure_window");
        let open_settings_immediately = settings_target.is_some();
        if !start_in_capsule {
            // Closing an existing popup can change the foreground window during the summon.
            self.ports.capture().remember_foreground_window();
            self.transition_machine(ShellInput::PanelShown);
            self.quiet_idle_since = None;
            self.standby_background_dirty_since = None;
            self.close_hover_preview(cx);
            self.close_tray_menu(cx);
            self.close_external_context_menu(cx);
            self.queue_focus(FocusInput::BlurSuppressedUntil(
                Instant::now() + Duration::from_millis(OPEN_BLUR_SUPPRESS_MS),
            ));
        }

        let cfg = self.ports.config().snapshot_config();
        let effective_popup_mode = if cursor_summon_override.is_some() {
            WindowPopupPosition::FollowCursor
        } else {
            cfg.portable.popup_position
        };
        let primary_logical = cx.primary_display().map(|d| {
            let b = d.bounds();
            (f32::from(b.size.width), f32::from(b.size.height))
        });
        let env = PanelOpenEnv {
            cfg,
            effective_popup_mode,
            platform: Arc::clone(&self.ports.platform),
            primary_logical,
        };
        let request = PanelOpenRequest {
            settings_target,
            cursor_summon_override,
            open_settings_immediately,
            start_in_capsule,
        };
        if self.active_window.is_some() && self.present_existing_window(&request, &env, cx) {
            return;
        }
        self.open_fresh_window(&request, &env, cx);
    }

    /// Re-shows the resident window; returns `false` when the update failed and the caller must
    /// fall through to a fresh open.
    fn present_existing_window(
        &mut self,
        req: &PanelOpenRequest,
        env: &PanelOpenEnv,
        cx: &mut App,
    ) -> bool {
        let Some((handle, view)) = self.active_window.as_ref() else {
            return false;
        };
        let handle = *handle;
        let view = view.clone();
        let platform = Arc::clone(&env.platform);
        let cfg = &env.cfg;
        let was_hidden = self.main_window_hidden;
        let reposition_to_cursor = req.cursor_summon_override.is_some();
        self.main_window_hidden = false;
        self.pending_open_standby = false;
        let mut is_favorite = false;
        let mut was_capsule_standby = false;
        let mut live_scale = 1.0_f32;
        let mut refreshed_native = self.main_native_handle;
        let plat_in_win = Arc::clone(&platform);
        let hide_capture = cfg.portable.hide_from_screen_capture;
        let currently_on_settings = view.read(cx).is_on_settings();
        self.summon_input(
            self.panel_policy.summon(
                req.open_settings_immediately || currently_on_settings,
                false,
            ),
            cx,
        );
        let focus_mode = self.panel_focus_mode();
        let use_passive_key_hook = self.input.is_capture_armed();
        let passive_epoch = self.passive_epoch;
        let desired_visual_w = if req.open_settings_immediately
            || currently_on_settings
            || !cfg.window.is_compact_mode
        {
            cfg.effective_dual_width()
        } else {
            cfg.effective_slim_width()
        };

        // Defer window resize/activate outside `handle.update` so Win32 DPI callbacks never re-enter GPUI.
        let res = handle.update(cx, |_, window, cx| {
            window.set_hide_pending(false);
            // Publish before mounting history, once this resident window is known to be live.
            self.ports.engine().set_ui_visible(true);
            self.ports.sync().notify_panel_summoned_for_sync();
            live_scale = window.scale_factor().max(0.5);
            view.update(cx, |ws, cx| {
                is_favorite = ws.is_window_pinned();
                let started_in_capsule = ws.stage != FloatingStage::FullPanel;
                let mut freshly_mounted = false;
                if (reposition_to_cursor || was_hidden) && started_in_capsule {
                    let _ = ws.cancel_pending_geometry();
                    freshly_mounted = ws.mount_workspace(window, cx);
                    ws.stage = FloatingStage::FullPanel;
                }
                was_capsule_standby = !was_hidden && !reposition_to_cursor && started_in_capsule;
                if was_capsule_standby && let Some(target) = req.settings_target {
                    ws.prepare_settings_target_for_capsule_expand(target, window, cx);
                    ws.restore_panel_after_summon_notification(true, false, false, window, cx);
                } else {
                    ws.restore_panel_after_summon_notification(true, false, false, window, cx);
                    if let Some(target) = req.settings_target {
                        ws.open_settings_target(target, window, cx);
                    } else {
                        if freshly_mounted {
                            ws.history_snapshot_dirty = false;
                        } else if (was_hidden || started_in_capsule) && !was_capsule_standby {
                            ws.reset_history_for_panel_summon(cx);
                        } else if ws.history_snapshot_dirty && !was_capsule_standby {
                            ws.history_snapshot_dirty = false;
                            ws.update_history(cx, |h, cx| {
                                h.apply_nonblocking_summon_projection(cx, false);
                            });
                        }
                        if (was_hidden || reposition_to_cursor)
                            && !ws.is_on_settings()
                            && !use_passive_key_hook
                        {
                            ws.update_history(cx, |h, cx| {
                                h.focus_for_trigger(
                                    SearchFocusTrigger::PanelSummonOrRestore,
                                    window,
                                    cx,
                                )
                            });
                        }
                    }
                }
                if use_passive_key_hook {
                    ws.is_focused = false;
                }
            });
            if let Some(h) = bind_gpui_frame_window_role(&plat_in_win, WindowRole::Main, window) {
                refreshed_native = Some(h);
            }
            let _ = plat_in_win
                .window_frame
                .set_main_window_capture_protection(hide_capture);
            if !was_capsule_standby {
                sync_native_shadow_region(window, LayoutSpec::WINDOW_RADIUS);
            }
        });
        if res.is_ok() {
            self.finish_existing_presentation(
                ExistingPresentation {
                    view,
                    is_favorite,
                    was_hidden,
                    was_capsule_standby,
                    reposition_to_cursor,
                    live_scale,
                    focus_mode,
                    use_passive_key_hook,
                    passive_epoch,
                    currently_on_settings,
                    desired_visual_w,
                },
                refreshed_native,
                req,
                env,
                cx,
            );
            return true;
        }
        self.active_window = None;
        self.unbind_main_window_handle();
        false
    }

    /// Applies show action, placement, and focus bookkeeping after the resident window update.
    fn finish_existing_presentation(
        &mut self,
        presentation: ExistingPresentation,
        refreshed_native: Option<NativeWindowHandle>,
        req: &PanelOpenRequest,
        env: &PanelOpenEnv,
        cx: &mut App,
    ) {
        let cfg = &env.cfg;
        let platform = &env.platform;
        self.main_native_handle = refreshed_native;
        let target_on_settings =
            req.open_settings_immediately || presentation.currently_on_settings;
        let has_modal = self.ports.shell().has_active_modal_dialog();
        let keep_topmost =
            resolve_visible_panel_topmost(target_on_settings, has_modal, presentation.is_favorite);
        self.last_applied_topmost = Some(keep_topmost);
        let show_act = match presentation.focus_mode {
            PanelFocusMode::ActiveInput
                if presentation.was_hidden
                    && !target_on_settings
                    && !has_modal
                    && refreshed_native.is_some_and(|handle| {
                        platform.window_frame.can_activate_resident_inline(handle)
                    }) =>
            {
                MainWindowShowAction::ActivateResidentInline { keep_topmost }
            }
            PanelFocusMode::ActiveInput => MainWindowShowAction::Activate { keep_topmost },
            PanelFocusMode::PassiveOverlay | PanelFocusMode::PinnedBystander => {
                passive_panel_show_action(
                    self.panel_policy,
                    keep_topmost,
                    false,
                    presentation.passive_epoch,
                    self.main_native_handle,
                )
            }
        };
        let relocate_to_cursor = !presentation.was_hidden
            && !presentation.was_capsule_standby
            && !presentation.reposition_to_cursor
            && is_cross_monitor_cursor_summon(
                platform.as_ref(),
                cfg.portable.follow_cursor_monitor,
            );
        if presentation.was_hidden || presentation.reposition_to_cursor || relocate_to_cursor {
            let placement = resolve_and_sync_panel_placement(
                platform.as_ref(),
                &presentation.view,
                env.effective_popup_mode,
                cfg.portable.follow_cursor_monitor,
                cfg.window.remembered_window_origin,
                presentation.desired_visual_w,
                cfg.effective_window_height(),
                req.cursor_summon_override,
                presentation.live_scale,
                env.primary_logical,
                cx,
            );
            let target_is_dual = req.open_settings_immediately
                || presentation.currently_on_settings
                || !cfg.window.is_compact_mode;
            let restore_min = Some(AppWorkspaceView::stage_min_visual_size_for_slim(
                false,
                target_is_dual,
                cfg.effective_slim_width(),
            ));
            let target_bounds = build_main_window_placement(placement, keep_topmost, restore_min);
            self.schedule_presentation(target_bounds, Some(show_act), cx);
        } else if !presentation.was_capsule_standby {
            self.schedule_presentation(None, Some(show_act), cx);
        } else {
            self.schedule_presentation(
                None,
                Some(MainWindowShowAction::TopmostOnly(keep_topmost)),
                cx,
            );
        }
        self.note_panel_opened(presentation.use_passive_key_hook, presentation.focus_mode);
        self.ports.control.trigger_mark_shown();
    }

    /// Opens the first borderless floating window and defers placement until the view exists.
    fn open_fresh_window(&mut self, req: &PanelOpenRequest, env: &PanelOpenEnv, cx: &mut App) {
        if self.main_window_opening {
            if !req.start_in_capsule {
                if self.pending_open_standby {
                    self.ports.engine().set_ui_visible(true);
                    self.ports.sync().notify_panel_summoned_for_sync();
                }
                self.summon_input(
                    self.panel_policy
                        .summon(req.open_settings_immediately, false),
                    cx,
                );
            }
            self.pending_open_target = (req.settings_target, req.cursor_summon_override);
            self.pending_open_standby = req.start_in_capsule;
            return;
        }

        let platform = Arc::clone(&env.platform);
        let cfg = &env.cfg;
        if !req.start_in_capsule {
            self.ports.engine().set_ui_visible(true);
            self.ports.sync().notify_panel_summoned_for_sync();
            self.summon_input(
                self.panel_policy
                    .summon(req.open_settings_immediately, false),
                cx,
            );
        } else {
            self.ports.engine().set_ui_visible(false);
        }
        let initial_focus_mode = self.panel_focus_mode();
        self.main_window_opening = true;
        self.pending_open_target = (req.settings_target, req.cursor_summon_override);
        let start_in_capsule = req.start_in_capsule;
        self.pending_open_standby = start_in_capsule;

        let shadow = window_shadow_margin();
        let pad = shadow * 2.0;
        let bounds = if start_in_capsule {
            let remembered_work = (cfg.portable.popup_position
                == WindowPopupPosition::RememberLast
                && cfg.window.remembered_window_origin.is_some())
            .then(|| {
                resolve_panel_placement_with_platform(
                    platform.as_ref(),
                    cfg.portable.popup_position,
                    cfg.portable.follow_cursor_monitor,
                    cfg.window.remembered_window_origin,
                    if cfg.window.is_compact_mode {
                        cfg.effective_slim_width()
                    } else {
                        cfg.effective_dual_width()
                    },
                    cfg.effective_window_height(),
                    None,
                    1.0,
                    env.primary_logical,
                )
                .0
                .target_work_area
            })
            .flatten();
            remembered_work
                .or_else(|| env.platform.display.main_window_monitor_work_area())
                .or_else(|| env.platform.display.cursor_monitor_work_area())
                .map(|work| {
                    let work_rect = ScreenRect::from_tuple(work);
                    let (x, y) = (work_rect.center_x(), work_rect.center_y());
                    let scale = platform
                        .display
                        .monitor_scale_factor_at(x, y)
                        .unwrap_or_else(|| estimate_display_scale_factor(work, env.primary_logical))
                        .clamp(0.5, 8.0);
                    WindowBounds::Windowed(initial_capsule_bounds(cfg, work_rect, scale, shadow))
                })
                .unwrap_or_else(|| {
                    WindowBounds::centered(
                        None,
                        size(px(CAPSULE_IDLE_WIDTH + pad), px(CAPSULE_IDLE_HEIGHT + pad)),
                        cx,
                    )
                })
        } else {
            let visual_w = if req.open_settings_immediately || !cfg.window.is_compact_mode {
                cfg.effective_dual_width()
            } else {
                cfg.effective_slim_width()
            };
            let (placement, _) = resolve_panel_placement_with_platform(
                platform.as_ref(),
                env.effective_popup_mode,
                cfg.portable.follow_cursor_monitor,
                cfg.window.remembered_window_origin,
                visual_w,
                cfg.effective_window_height(),
                req.cursor_summon_override,
                1.0,
                env.primary_logical,
            );
            compute_initial_popup_window_bounds(placement)
                .map(WindowBounds::Windowed)
                .unwrap_or_else(|| {
                    WindowBounds::centered(
                        None,
                        size(px(placement.logical_w + pad), px(placement.logical_h + pad)),
                        cx,
                    )
                })
        };
        let compositor = cx.compositor_name();
        let mut options = window_options_for_role(
            WindowRole::Main,
            bounds,
            !start_in_capsule && initial_focus_mode == PanelFocusMode::ActiveInput,
            compositor,
        );
        options.inactive_frame_interval = None;
        options.window_min_size = Some(size(
            px(CAPSULE_IDLE_WIDTH + pad),
            px(CAPSULE_IDLE_WIDTH + pad),
        ));

        let panel_policy = self.panel_policy;
        let workspace_ports = self.ports.workspace.clone();
        let view_session = Rc::clone(&self.view_session);
        let tx = self.action_tx.clone();
        let wake_actions = Rc::clone(&self.wake_drain);
        let plat_open = Arc::clone(&platform);
        let built_view_slot: Rc<RefCell<Option<Entity<AppWorkspaceView>>>> =
            Rc::new(RefCell::new(None));
        let built_view_capture = Rc::clone(&built_view_slot);
        let opened_native_slot: Rc<Cell<Option<NativeWindowHandle>>> = Rc::new(Cell::new(None));
        let opened_native_writer = Rc::clone(&opened_native_slot);
        let settings_target = req.settings_target;
        let open_task = crate::window_session::open_window(cx, options, move |window, cx| {
            opened_native_writer.set(bind_gpui_frame_window_role(
                &plat_open,
                WindowRole::Main,
                window,
            ));
            sync_native_shadow_region(window, LayoutSpec::WINDOW_RADIUS);
            let plat_ws = Arc::clone(&plat_open);
            let act_tx = tx.clone();
            let wake = Rc::clone(&wake_actions);
            let view = cx.new(|cx| {
                let mut ws = AppWorkspaceView::new_capsule(
                    workspace_ports,
                    plat_ws,
                    panel_policy,
                    view_session,
                    Rc::new(move |act| {
                        let _ = act_tx.send(act);
                        wake();
                    }),
                    window,
                    cx,
                );
                if !start_in_capsule {
                    ws.stage = FloatingStage::FullPanel;
                    ws.is_focused = true;
                    ws.mount_workspace(window, cx);
                }
                if let Some(target) = settings_target {
                    ws.open_settings_target(target, window, cx);
                }
                ws
            });
            *built_view_capture.borrow_mut() = Some(view.clone());
            mount_borderless_window_root(view, LayoutSpec::WINDOW_RADIUS, window, cx)
        });

        let opened_env = OpenedWindowEnv {
            platform: Arc::clone(&platform),
            primary_logical: env.primary_logical,
        };
        let weak_ctrl = self.weak_self.clone();
        cx.spawn(async move |cx| {
            let opened = open_task.await;
            let built_view = built_view_slot.borrow_mut().take();
            let opened_native = opened_native_slot.get();
            cx.update(|cx| {
                let Some(ctrl) = weak_ctrl.upgrade() else {
                    if let Ok(handle) = opened {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                    }
                    if let Some(h) = opened_native {
                        opened_env
                            .platform
                            .window_frame
                            .unbind_window_role(WindowRole::Main, Some(h));
                    }
                    return;
                };
                let mut shell = ctrl.borrow_mut();
                shell.main_window_opening = false;
                let (latest_settings, cursor_summon_override) =
                    std::mem::take(&mut shell.pending_open_target);
                let should_standby = shell.pending_open_standby;
                shell.pending_open_standby = false;

                let complete = shell.initial_window_result.take();
                let ready = match (opened, built_view) {
                    (Ok(handle), Some(view)) => {
                        let any_handle: AnyWindowHandle = handle.into();
                        shell.settle_opened_window(
                            OpenedWindow {
                                handle: any_handle,
                                view,
                                native: opened_native,
                                latest_settings,
                                cursor_summon_override,
                                should_standby,
                            },
                            &opened_env,
                            cx,
                        )
                    }
                    (Err(err), _) => {
                        tracing::error!(error = %err, "failed to open ClipboardX floating panel");
                        false
                    }
                    (Ok(handle), None) => {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, _| window.remove_window());
                        tracing::error!(
                            "floating panel opened without constructing workspace view"
                        );
                        false
                    }
                };
                if !ready {
                    if let Some(h) = opened_native {
                        opened_env
                            .platform
                            .window_frame
                            .unbind_window_role(WindowRole::Main, Some(h));
                    }
                    shell.main_native_handle = None;
                    let session = shell.input.current_session();
                    shell.run_input(InputEvent::ShowFailed { session }, cx);
                }
                drop(shell);
                if let Some(complete) = complete {
                    complete(ready);
                }
            });
        })
        .detach();
    }

    /// Binds the freshly opened window, applies deferred settings focus, and schedules placement.
    fn settle_opened_window(
        &mut self,
        opened: OpenedWindow,
        env: &OpenedWindowEnv,
        cx: &mut App,
    ) -> bool {
        let OpenedWindow {
            handle: any_handle,
            view,
            native: opened_native,
            latest_settings,
            cursor_summon_override,
            should_standby,
        } = opened;
        let platform = &env.platform;
        let latest_cfg = self.ports.config().snapshot_config();
        if let Some(h) = opened_native {
            platform.window_frame.bind_window_role(WindowRole::Main, h);
        }
        self.main_native_handle = opened_native;
        let _ = platform
            .window_frame
            .set_main_window_capture_protection(latest_cfg.portable.hide_from_screen_capture);
        let settled_focus_mode = self.panel_focus_mode();
        let settled_passive_key_hook = self.input.is_capture_armed();
        // The window exists only now, so apply the session's click activation to it.
        platform
            .window_frame
            .set_main_window_no_activate_click(settled_passive_key_hook);
        let settled_epoch = self.passive_epoch;
        let mut scale = 1.0_f32;
        if let Err(err) = any_handle.update(cx, |_, window, cx| {
            scale = window.scale_factor().max(0.5);
            sync_native_shadow_region(window, LayoutSpec::WINDOW_RADIUS);
            if should_standby {
                return;
            }
            view.update(cx, |ws, cx| {
                ws.stage = FloatingStage::FullPanel;
                ws.is_focused = settled_focus_mode == PanelFocusMode::ActiveInput;
                ws.mount_workspace(window, cx);
            });
            if let Some(target) = latest_settings {
                view.update(cx, |ws, cx| ws.open_settings_target(target, window, cx));
            } else {
                view.update(cx, |ws, cx| {
                    if settled_passive_key_hook {
                        ws.is_focused = false;
                    }
                    ws.update_history(cx, |h, cx| h.focus_panel_host(window, cx));
                });
            }
        }) {
            tracing::error!(error = %err, "initial workspace could not be mounted");
            return false;
        }
        self.active_window = Some((any_handle, view));
        self.main_window_hidden = false;

        if should_standby {
            if effective_blur_behavior(&latest_cfg) == WindowBlurBehavior::DockRightCapsule {
                self.restore_capsule_from_fullscreen(cx);
            } else {
                self.hide_panel(cx);
            }
            return true;
        }

        let effective_w = if latest_settings.is_some() || !latest_cfg.window.is_compact_mode {
            latest_cfg.effective_dual_width()
        } else {
            latest_cfg.effective_slim_width()
        };
        let post_open_mode = if cursor_summon_override.is_some() {
            WindowPopupPosition::FollowCursor
        } else {
            latest_cfg.portable.popup_position
        };
        let (settled_placement, _) = resolve_panel_placement_with_platform(
            platform.as_ref(),
            post_open_mode,
            latest_cfg.portable.follow_cursor_monitor,
            latest_cfg.window.remembered_window_origin,
            effective_w,
            latest_cfg.effective_window_height(),
            cursor_summon_override,
            scale,
            env.primary_logical,
        );
        let target_on_settings = latest_settings.is_some();
        let keep_topmost = resolve_visible_panel_topmost(
            target_on_settings,
            self.ports.shell().has_active_modal_dialog(),
            false,
        );
        self.last_applied_topmost = Some(keep_topmost);
        let show_act = match settled_focus_mode {
            PanelFocusMode::ActiveInput => MainWindowShowAction::Activate { keep_topmost },
            PanelFocusMode::PassiveOverlay | PanelFocusMode::PinnedBystander => {
                passive_panel_show_action(
                    self.panel_policy,
                    keep_topmost,
                    false,
                    settled_epoch,
                    self.main_native_handle,
                )
            }
        };
        let target_is_dual = latest_settings.is_some() || !latest_cfg.window.is_compact_mode;
        let restore_min = Some(AppWorkspaceView::stage_min_visual_size_for_slim(
            false,
            target_is_dual,
            latest_cfg.effective_slim_width(),
        ));
        let target_bounds =
            build_main_window_placement(settled_placement, keep_topmost, restore_min);
        self.schedule_presentation(target_bounds, Some(show_act), cx);
        self.note_panel_opened(settled_passive_key_hook, settled_focus_mode);
        self.startup_trim_at = Some(Instant::now() + Duration::from_millis(900));
        self.ports.control.trigger_mark_shown();
        true
    }
}

impl ShellController {
    /// Starts a focus presentation for the panel that was just shown. A passive panel with key
    /// capture never owns focus; a non-activating summon counts as focused; otherwise the OS
    /// decides.
    fn note_panel_opened(&mut self, passive_key_hook: bool, focus_mode: PanelFocusMode) {
        let focused = self
            .panel_policy
            .focus_on_open(focus_mode, passive_key_hook, || {
                self.ports.platform.window_focus.is_own_process_foreground()
            });
        self.awaiting_initial_focus = !focused && !passive_key_hook;
        self.queue_focus(FocusInput::PanelOpened {
            mode: focus_mode,
            has_anchor: self.passive_anchor_target().is_some(),
            focused,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless_decoupled_fakes_support::build_fake_bundles;
    use cbx_domain::ForegroundWindowToken;
    use cbx_ipc::host::CapturePort;
    use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
    use gpui_kit::TestAppContext;

    #[derive(Default)]
    struct ChangingForeground {
        remembered: Cell<Option<ForegroundWindowToken>>,
    }

    impl CapturePort for ChangingForeground {
        fn toggle_pause(&self) -> bool {
            false
        }

        fn is_paused(&self) -> bool {
            false
        }

        fn ignore_next_copy(&self) {}

        fn is_ignore_next_copy_armed(&self) -> bool {
            false
        }

        fn remember_foreground_window(&self) {
            self.remembered.set(Some(match self.remembered.get() {
                None => ForegroundWindowToken(17),
                Some(_) => ForegroundWindowToken(29),
            }));
        }

        fn current_foreground_target(&self) -> Option<ForegroundWindowToken> {
            self.remembered.get()
        }

        fn last_foreground_app_name(&self) -> Option<String> {
            None
        }
    }

    #[gpui_kit::test]
    fn first_panel_open_preserves_the_foreground_at_summon(cx: &mut TestAppContext) {
        let _guard = acquire_headless_ui_test_lock();
        let (_, _, mut ports) = build_fake_bundles(Vec::new());
        let foreground = Rc::new(ChangingForeground::default());
        ports.capture = foreground.clone();
        cx.update(gpui_kit::init);
        let shell = cx.update(|cx| ShellController::build_with_ports(ports, cx));

        cx.update(|cx| shell.borrow_mut().ensure_window(None, None, cx));
        cx.run_until_parked();

        assert!(shell.borrow().active_window.is_some());
        assert_eq!(
            foreground.current_foreground_target(),
            Some(ForegroundWindowToken(17))
        );
    }

    #[gpui_kit::test]
    fn each_resident_panel_show_announces_visibility_and_sync_once(cx: &mut TestAppContext) {
        let _guard = acquire_headless_ui_test_lock();
        let (fake, background, ports) = build_fake_bundles(Vec::new());
        cx.update(gpui_kit::init);
        let shell = cx.update(|cx| ShellController::build_with_ports(ports, cx));
        let reset = || {
            fake.trace.sync_summons.set(0);
            background.ui_visible.lock().unwrap().clear();
        };
        let assert_announced_once = || {
            assert_eq!(*background.ui_visible.lock().unwrap(), [true]);
            assert_eq!(fake.trace.sync_summons.get(), 1);
        };

        cx.update(|cx| shell.borrow_mut().ensure_window(None, None, cx));
        cx.run_until_parked();
        assert_announced_once();
        let (window, workspace) = shell.borrow().active_window.clone().unwrap();

        reset();
        cx.update(|cx| shell.borrow_mut().ensure_window(None, None, cx));
        assert_announced_once();
        cx.run_until_parked();

        cx.update(|cx| {
            window
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |view, cx| {
                        view.test_enter_capsule_stage_immediate(window, cx);
                    });
                })
                .unwrap();
            assert!(workspace.read(cx).history().is_none());
        });
        reset();
        cx.update(|cx| {
            shell.borrow_mut().ensure_window(None, None, cx);
            assert!(workspace.read(cx).history().is_some());
        });
        assert_announced_once();
        cx.run_until_parked();

        for from_hover in [true, false] {
            cx.update(|cx| {
                window
                    .update(cx, |_, window, cx| {
                        workspace.update(cx, |view, cx| {
                            view.test_enter_capsule_stage_immediate(window, cx);
                        });
                    })
                    .unwrap();
            });
            reset();
            cx.update(|cx| {
                window
                    .update(cx, |_, window, cx| {
                        workspace.update(cx, |view, cx| {
                            view.restore_full_panel(true, from_hover, from_hover, window, cx);
                        });
                    })
                    .unwrap();
                assert!(workspace.read(cx).history().is_some());
            });
            assert_announced_once();
            cx.run_until_parked();
        }

        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
        });
        cx.run_until_parked();
        reset();
        cx.update(|cx| {
            assert!(window.update(cx, |_, _, _| ()).is_err());
            shell.borrow_mut().active_window = Some((window, workspace));
            shell.borrow_mut().ensure_window(None, None, cx);
        });
        assert_announced_once();
        cx.run_until_parked();
        assert!(shell.borrow().active_window.is_some());
    }

    #[test]
    fn startup_capsule_uses_saved_top_anchor_before_first_frame() {
        let mut cfg = AppConfig::default();
        cfg.portable.popup_position = WindowPopupPosition::RememberLast;
        cfg.window.remembered_window_origin = Some((600, 88));
        for scale in [1.0, 1.5, 2.0] {
            let bounds =
                initial_capsule_bounds(&cfg, ScreenRect::new(0, 0, 3840, 2160), scale, 0.0);
            assert!(f32::from(bounds.size.width) > f32::from(bounds.size.height));
            assert!((f32::from(bounds.origin.y) - crate::CAPSULE_DOCK_MARGIN_LOGICAL).abs() < 1.0);
        }
    }

    #[test]
    fn startup_capsule_uses_docked_dimensions_without_the_history_panel_height_floor() {
        let work = ScreenRect::new(300, 100, 1500, 900);
        let shadow = 14.0;
        for scale in [1.0, 1.5, 2.0] {
            let bounds = initial_capsule_bounds(&AppConfig::default(), work, scale, shadow);
            let width = f32::from(bounds.size.width);
            let height = f32::from(bounds.size.height);
            assert_eq!(width - 2.0 * shadow, CAPSULE_IDLE_WIDTH);
            assert_eq!(height - 2.0 * shadow, CAPSULE_IDLE_HEIGHT);
            let right = (f32::from(bounds.origin.x) + width - shadow) * scale;
            let dock_margin = (crate::CAPSULE_DOCK_MARGIN_LOGICAL * scale).round();
            assert!((right - (work.right as f32 - dock_margin)).abs() < 1.0);
        }
    }
}
