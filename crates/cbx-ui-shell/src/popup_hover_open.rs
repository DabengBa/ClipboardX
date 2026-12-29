//! Pooled-update and fresh-window open paths for the hover preview popup coordinator.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use cbx_domain::{HoverPopupPlacement, ScreenRect, WindowRole};
use cbx_platform_shared::NativeWindowHandle;
use cbx_shell_fsm::{
    HoverPopupLayoutInput, compute_hover_card_screen_rect, estimate_hover_popup_on_left,
};
use gpui_kit::{AnyWindowHandle, App, AppContext, Bounds, Entity, WindowBounds, point, px, size};

use crate::ShellController;
use crate::effect_executor::{bump_effect_gen, compute_logical_popup_bounds};
use crate::hover_preview::{
    HOVER_CARD_GAP, HoverCardGeometry, HoverPreviewPopupView, HoverPreviewSpec,
};
use cbx_ui_core::platform_bridge::{
    bind_gpui_popup_window_role, mount_borderless_window_root, window_options_for_role,
};
use cbx_ui_history::{HoverPreviewContent, HoverPreviewRequest};

/// Precomputed geometry, placement, and bounds shared by the hover preview open paths.
pub(super) struct HoverPreviewOpenCtx {
    pub(super) content: HoverPreviewContent,
    pub(super) vault_access: Option<crate::hover_preview::VaultHoverAccess>,
    pub(super) geom: HoverCardGeometry,
    pub(super) placement: HoverPopupPlacement,
    pub(super) layout_input: HoverPopupLayoutInput,
    pub(super) row_center_y: i32,
    pub(super) scale: f32,
    pub(super) main_bounds_opt: Option<Bounds<gpui_kit::Pixels>>,
    pub(super) main_rect_opt: Option<ScreenRect>,
    pub(super) work_area_opt: Option<ScreenRect>,
    pub(super) canvas_w: f32,
    pub(super) canvas_h: f32,
    pub(super) hover_shadow: f32,
    pub(super) total_w: f32,
    pub(super) total_h: f32,
}

fn resolve_initial_hover_preview_bounds(
    req: &HoverPreviewRequest,
    ctx: &HoverPreviewOpenCtx,
    cx: &mut App,
) -> (WindowBounds, bool) {
    if let Some((main_l, main_t, main_r, main_b)) = ctx.main_rect_opt {
        let inv_scale = 1.0 / ctx.scale.max(0.5);
        let fits_left = main_l as f32 * inv_scale - HOVER_CARD_GAP - ctx.geom.card_w >= 4.0;
        let (vis_x, on_left) = if fits_left {
            (
                main_l as f32 * inv_scale - HOVER_CARD_GAP - ctx.canvas_w,
                true,
            )
        } else {
            (main_r as f32 * inv_scale + HOVER_CARD_GAP, false)
        };
        let anchor_y = ctx.row_center_y.clamp(main_t, main_b) as f32 * inv_scale;
        let vis_y = (anchor_y - ctx.canvas_h * 0.5).max(4.0);
        (
            WindowBounds::Windowed(Bounds::new(
                point(px(vis_x - ctx.hover_shadow), px(vis_y - ctx.hover_shadow)),
                size(px(ctx.total_w), px(ctx.total_h)),
            )),
            on_left,
        )
    } else if let Some(mb) = ctx.main_bounds_opt {
        let (b, on_left) = compute_logical_popup_bounds(
            mb,
            req.row_visual_center_y,
            ctx.geom.card_w,
            ctx.total_w,
            ctx.total_h,
        );
        (WindowBounds::Windowed(b), on_left)
    } else {
        (
            WindowBounds::centered(None, size(px(ctx.total_w), px(ctx.total_h)), cx),
            true,
        )
    }
}

impl ShellController {
    /// Immediately hides and scrubs all auxiliary popups (hover preview and external context
    /// menu) whenever the vault locks so no decrypted metadata or preview stays resident.
    pub(super) fn on_vault_locked_cleanup(&mut self, cx: &mut App) {
        self.close_hover_preview(cx);
        self.scrub_pooled_hover_preview_for_standby_or_lock(cx);
        self.close_external_context_menu(cx);
    }

    /// Revokes auxiliary windows when the vault generation changes, including when lock and
    /// unlock arrive in the same UI batch.
    pub(super) fn sync_vault_lock_transition(&mut self, currently_unlocked: bool, cx: &mut App) {
        let (dataset, vault, _) = self.ports.query().live_epochs();
        let previous = std::mem::replace(&mut self.last_vault_epochs, (dataset, vault));
        let stale_vault_hover = !currently_unlocked
            && self
                .hover_preview_window
                .as_ref()
                .is_some_and(|(_, view)| view.read(cx).holds_vault_content());
        if previous != (dataset, vault) || stale_vault_hover {
            self.on_vault_locked_cleanup(cx);
        }
    }

    /// Updates the pooled hover preview window when it is already open; returns `true` when the
    /// request was handled and the caller should not open a fresh popup window.
    pub(super) fn try_update_existing_hover_preview(
        &mut self,
        req: HoverPreviewRequest,
        ctx: &HoverPreviewOpenCtx,
        cx: &mut App,
    ) -> bool {
        let Some((handle, view)) = self.hover_preview_window.as_ref().cloned() else {
            return false;
        };
        let platform = Arc::clone(&self.ports.platform);
        let animate_entrance = !self.hover_preview_visible;
        let on_left = if let Some(main_rect) = ctx.main_rect_opt {
            estimate_hover_popup_on_left(main_rect, ctx.work_area_opt, ctx.layout_input)
        } else {
            ctx.main_bounds_opt
                .map(|mb| {
                    compute_logical_popup_bounds(
                        mb,
                        req.row_visual_center_y,
                        ctx.geom.card_w,
                        ctx.total_w,
                        ctx.total_h,
                    )
                    .1
                })
                .unwrap_or(true)
        };
        let spec = HoverPreviewSpec {
            content: ctx.content.clone(),
            geometry: ctx.geom,
            opened_on_left: on_left,
            anchor_row_center_y: ctx.row_center_y,
        };
        let ok = handle
            .update(cx, |_, win, cx| {
                view.update(cx, |v, cx| {
                    v.vault_access = ctx.vault_access.clone();
                    v.update_spec(spec, animate_entrance, win, cx);
                });
            })
            .is_ok();
        if ok {
            let now = Instant::now();
            self.hover_preview_visible = true;
            self.hover_preview_active_target = Some(req.target);
            self.hover_preview_last_req = Some(req);
            self.hover_preview_last_shown_at = Some(now);
            self.hover_preview_aim_deferred = false;
            if let Some(main_rect) = ctx.main_rect_opt {
                let (gen_cell, token) = bump_effect_gen(&self.hover_op_gen);
                let handle_async = handle;
                let view_async = view;
                let plat_async = Arc::clone(&platform);
                let placement = ctx.placement;
                cx.spawn(async move |cx| {
                    if gen_cell.get() != token {
                        return;
                    }
                    let actual_on_left = plat_async
                        .window_focus
                        .position_hover_preview_popup(placement);
                    if actual_on_left != on_left {
                        let _ = handle_async.update(cx, |_, _, cx| {
                            view_async.update(cx, |v, cx| v.set_opened_on_left(actual_on_left, cx));
                        });
                    }
                })
                .detach();
                let card_rect = compute_hover_card_screen_rect(
                    main_rect,
                    ctx.work_area_opt,
                    ctx.layout_input,
                    on_left,
                );
                self.hover_aim.set_target_card(
                    card_rect,
                    platform.display.cursor_screen_pos(),
                    now,
                );
            }
            return true;
        }
        self.hover_preview_window = None;
        self.hover_preview_visible = false;
        self.unbind_hover_preview_handle();
        false
    }

    /// Opens a fresh hover preview popup window when none is pooled yet.
    pub(super) fn open_hover_preview_window(
        &mut self,
        req: HoverPreviewRequest,
        ctx: HoverPreviewOpenCtx,
        cx: &mut App,
    ) {
        if self.hover_preview_opening {
            self.hover_preview_pending = Some((req, Instant::now()));
            return;
        }
        self.hover_preview_opening = true;

        let platform = Arc::clone(&self.ports.platform);
        let (bounds, initial_on_left) = resolve_initial_hover_preview_bounds(&req, &ctx, cx);
        let compositor = cx.compositor_name();
        let mut options =
            window_options_for_role(WindowRole::HoverPreview, bounds, false, compositor);
        options.inactive_frame_interval = None;

        let (gen_cell, open_token) = bump_effect_gen(&self.hover_op_gen);
        let hover_port: Rc<dyn cbx_ui_core::view_ports::HoverPreviewPort> =
            Rc::clone(&self.ports.view_ports) as Rc<dyn cbx_ui_core::view_ports::HoverPreviewPort>;
        let hover_op_gen = Rc::clone(&self.hover_op_gen);
        let focus_tx = self.action_tx.clone();
        let wake_focus = Rc::clone(&self.wake_drain);
        let ptr_tx = self.action_tx.clone();
        let wake_ptr = Rc::clone(&self.wake_drain);
        let plat_register = Arc::clone(&platform);
        let built_view_slot: Rc<RefCell<Option<Entity<HoverPreviewPopupView>>>> =
            Rc::new(RefCell::new(None));
        let built_view_capture = Rc::clone(&built_view_slot);
        let opened_native_slot: Rc<Cell<Option<NativeWindowHandle>>> = Rc::new(Cell::new(None));
        let opened_native_writer = Rc::clone(&opened_native_slot);
        let mut initial_spec = HoverPreviewSpec {
            content: ctx.content,
            geometry: ctx.geom,
            opened_on_left: initial_on_left,
            anchor_row_center_y: ctx.row_center_y,
        };
        let image_query = self.ports.query();
        let vault_access = ctx.vault_access;
        let pending_vault_access = vault_access.clone();
        cbx_ui_primitives::ensure_embedded_fonts_registered(cx);
        let open_task = crate::window_session::open_window(cx, options, move |window, cx| {
            if vault_access
                .as_ref()
                .is_some_and(|access| !(access.authorize)())
            {
                initial_spec.content = crate::hover_preview::empty_hover_preview_content();
            }
            opened_native_writer.set(bind_gpui_popup_window_role(
                &plat_register,
                WindowRole::HoverPreview,
                window,
            ));
            let view = cx.new(|cx| {
                let mut view =
                    HoverPreviewPopupView::new(hover_port, initial_spec, hover_op_gen, window, cx)
                        .with_activation_observer(
                            Rc::new(move || {
                                let _ = focus_tx.send(crate::ShellAction::FocusFactsChanged);
                                wake_focus();
                            }),
                            window,
                            cx,
                        )
                        .with_pointer_observer(Rc::new(move |inside| {
                            let _ =
                                ptr_tx.send(crate::ShellAction::HoverPreviewPointerChanged(inside));
                            wake_ptr();
                        }));
                view.image_query = Some(image_query);
                view.vault_access = vault_access;
                view
            });
            *built_view_capture.borrow_mut() = Some(view.clone());
            mount_borderless_window_root(view, 12.0, window, cx)
        });

        let placement = ctx.placement;
        let layout_input = ctx.layout_input;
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
                        platform
                            .window_focus
                            .unbind_popup_window_role(WindowRole::HoverPreview, Some(h));
                    }
                    return;
                };
                let mut shell = ctrl.borrow_mut();
                shell.hover_preview_opening = false;
                if let (Ok(handle), Some(view)) = (opened, built_view) {
                    let any_handle: AnyWindowHandle = handle.into();
                    if gen_cell.get() != open_token
                        || pending_vault_access
                            .as_ref()
                            .is_some_and(|access| !(access.authorize)())
                        || shell.main_window_hidden
                        || shell.context_popup_window.is_some()
                        || shell.context_popup_opening
                        || shell.tray_menu_window.is_some()
                    {
                        let _ = any_handle.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                        if let Some(h) = opened_native {
                            platform
                                .window_focus
                                .unbind_popup_window_role(WindowRole::HoverPreview, Some(h));
                        }
                        return;
                    }
                    if let Some(h) = opened_native {
                        platform
                            .window_focus
                            .bind_popup_window_role(WindowRole::HoverPreview, h);
                    }
                    shell.hover_preview_native_handle = opened_native;
                    let live_main_rect = platform.window_frame.main_window_visual_rect();
                    let live_work_area = platform.display.main_window_monitor_work_area();
                    let effective_on_left = if let Some(main_rect) = live_main_rect {
                        let predicted_on_left =
                            estimate_hover_popup_on_left(main_rect, live_work_area, layout_input);
                        if predicted_on_left != initial_on_left {
                            let _ = any_handle.update(cx, |_, _, cx| {
                                view.update(cx, |v, cx| {
                                    v.set_opened_on_left(predicted_on_left, cx)
                                });
                            });
                        }
                        let (pos_gen, pos_token) = bump_effect_gen(&shell.hover_op_gen);
                        let handle_async = any_handle;
                        let view_async = view.clone();
                        let plat_async = Arc::clone(&platform);
                        cx.spawn(async move |cx| {
                            if pos_gen.get() != pos_token {
                                return;
                            }
                            let actual_on_left = plat_async
                                .window_focus
                                .position_hover_preview_popup(placement);
                            if actual_on_left != predicted_on_left {
                                let _ = handle_async.update(cx, |_, _, cx| {
                                    view_async.update(cx, |v, cx| {
                                        v.set_opened_on_left(actual_on_left, cx)
                                    });
                                });
                            }
                        })
                        .detach();
                        predicted_on_left
                    } else {
                        initial_on_left
                    };
                    let now = Instant::now();
                    shell.hover_preview_window = Some((any_handle, view));
                    shell.hover_preview_visible = true;
                    shell.hover_preview_active_target = Some(req.target);
                    shell.hover_preview_last_req = Some(req);
                    shell.hover_preview_last_shown_at = Some(now);
                    shell.hover_preview_aim_deferred = false;
                    if let Some(main_rect) = live_main_rect {
                        let card_rect = compute_hover_card_screen_rect(
                            main_rect,
                            live_work_area,
                            layout_input,
                            effective_on_left,
                        );
                        shell.hover_aim.set_target_card(
                            card_rect,
                            platform.display.cursor_screen_pos(),
                            now,
                        );
                    }
                }
            });
        })
        .detach();
    }
}
