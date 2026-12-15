//! Standalone borderless external context-menu popup window positioned outside the slim
//! single-column panel, aligning its top edge with the right-clicked row start and flipping
//! automatically between the right and left exterior sides according to available screen space.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cbx_model::{AppWindowRole, ScreenRect};
use cbx_shell_fsm::{
    ExternalContextHoverAction, HoverCardRect, PanelFocusMode, TRAY_MENU_FOCUS_BLUR_GRACE_MS,
    TRAY_MENU_OUTSIDE_CLICK_GRACE_MS,
};
use cbx_ui_primitives::{ThemePalette, spx, ui_font_family};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyWindowHandle, App, AppContext, Bounds, Context, FocusHandle, Focusable, KeyDownEvent,
    MouseButton, Render, Window, WindowBounds, WindowKind, WindowOptions, div, point, px, size,
};

use crate::focus_driver::focus_raw_handle;
use crate::history::clean_transform_strip::ContextActionDispatch;
use crate::history::overlays::{
    BuiltContextMenu, ContextMenuAction, compute_context_menu_height,
    render_standalone_context_menu_card,
};
use crate::platform_bridge::{
    apply_borderless_window_chrome, global_platform_bundle, resolve_window_role_app_id,
    restore_borderless_window_decorations, uses_strict_os_foreground_focus, window_shadow_margin,
};
use crate::runtime::AppRuntime;
use crate::shell::effect_executor::{bump_effect_gen, schedule_hover_popup_restore_main_focus};
use crate::shell::{ShellAction, ShellController};

/// Logical horizontal gap separating the slim main panel outer edge and the external context menu.
pub const EXTERNAL_CONTEXT_PANEL_GAP: f32 = 6.0;

/// Computes the physical visual `(x, y, placed_on_left)` origin for the external context menu:
/// 1. Vertical axis (primary invariant): aligns the top of the menu card directly with `row_top_y`
///    (the starting Y coordinate of the right-clicked row), clamping upward only if the bottom of
///    the menu would overflow `work_area.3 - edge_margin`.
/// 2. Horizontal axis (automatic side selection): places the menu to the right of `main_rect`
///    (`main_rect.2 + gap`) whenever sufficient room exists; otherwise flips to the left exterior
///    side (`main_rect.0 - gap - menu_w`), e.g. when the slim panel is docked along the right edge.
pub fn compute_external_context_menu_origin(
    main_rect: ScreenRect,
    row_top_y: i32,
    menu_w: i32,
    menu_h: i32,
    work_area: ScreenRect,
    gap: i32,
    edge_margin: i32,
) -> (i32, i32, bool) {
    let w = menu_w.max(1);
    let h = menu_h.max(1);
    let g = gap.max(0);
    let margin = edge_margin.max(0);

    let min_x = work_area.0 + margin;
    let max_x = (work_area.2 - margin - w).max(min_x);
    let min_y = work_area.1 + margin;
    let max_y = (work_area.3 - margin - h).max(min_y);

    let right_candidate = main_rect.2 + g;
    let left_candidate = main_rect.0 - g - w;
    let space_right = (work_area.2 - margin) - right_candidate;
    let space_left = (main_rect.0 - g) - min_x;

    let (raw_x, placed_on_left) = if space_right >= w {
        (right_candidate, false)
    } else if space_left >= w || space_left > space_right {
        (left_candidate, true)
    } else {
        (right_candidate, false)
    };

    let vis_x = raw_x.clamp(min_x, max_x);
    let vis_y = row_top_y.clamp(min_y, max_y);
    (vis_x, vis_y, placed_on_left)
}

/// Computes the logical visual `(width, height)` of the external context menu card at `ui_scale`.
pub(crate) fn external_context_menu_visual_size(
    menu: &BuiltContextMenu,
    ui_scale: f32,
) -> (f32, f32) {
    let w = spx(ui_scale, menu.base_width);
    let h = compute_context_menu_height(menu, ui_scale);
    (w, h)
}

/// Standalone borderless popup window hosting the external right-click context menu.
pub(crate) struct ExternalContextPopupView {
    runtime: Rc<AppRuntime>,
    menu: BuiltContextMenu,
    on_select: Rc<dyn Fn(ContextMenuAction)>,
    on_dismiss: Rc<dyn Fn()>,
    focus_handle: FocusHandle,
}

impl Focusable for ExternalContextPopupView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ExternalContextPopupView {
    pub(crate) fn new(
        runtime: Rc<AppRuntime>,
        menu: BuiltContextMenu,
        on_select: Rc<dyn Fn(ContextMenuAction)>,
        on_dismiss: Rc<dyn Fn()>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_raw_handle(&focus_handle, window, cx);
        Self {
            runtime,
            menu,
            on_select,
            on_dismiss,
            focus_handle,
        }
    }

    fn handle_key_down(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if ev.keystroke.key.as_str() == "escape" {
            (self.on_dismiss)();
            window.remove_window();
            cx.stop_propagation();
        }
    }
}

impl Render for ExternalContextPopupView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let cfg = self.runtime.snapshot_config();
        let ui_scale = cfg.ui_scale_factor();
        let palette = ThemePalette::resolve_for_config(&cfg, window.appearance());
        let (vis_w, vis_h) = external_context_menu_visual_size(&self.menu, ui_scale);

        let on_select = Rc::clone(&self.on_select);
        let dispatch: ContextActionDispatch = Rc::new(move |action, win, _cx| {
            on_select(action);
            win.remove_window();
        });

        let dismiss_left = Rc::clone(&self.on_dismiss);
        let dismiss_right = Rc::clone(&self.on_dismiss);

        let card = render_standalone_context_menu_card(&self.menu, ui_scale, &palette, &dispatch)
            .w(px(vis_w))
            .h(px(vis_h))
            .font_family(ui_font_family());

        let shadow_margin = window_shadow_margin();

        div()
            .id("external-context-menu-host")
            .debug_selector(|| "external-context-menu-host".to_owned())
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_mouse_down(MouseButton::Left, move |_, win, _| {
                dismiss_left();
                win.remove_window();
            })
            .on_mouse_down(MouseButton::Right, move |_, win, _| {
                dismiss_right();
                win.remove_window();
            })
            .size_full()
            .p(px(shadow_margin))
            .bg(gpui_kit::transparent_black())
            .child(card)
    }
}

/// Inputs governing whether the standalone slim-mode external context menu should close on a
/// focus-polling tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalContextMenuCloseInput {
    pub elapsed: Duration,
    pub non_activating: bool,
    pub transient_target_alive: bool,
    pub strict_os_fg: bool,
    pub os_fg: bool,
    pub popup_active: bool,
    pub main_active: bool,
    pub mouse_just_pressed: bool,
    pub cursor_over_popup: Option<bool>,
}

/// Evaluates whether the standalone external context-menu popup should dismiss on the current tick.
///
/// Key invariants across Windows, macOS (`NonactivatingPanel`), and Linux:
/// 1. Outside clicks only dismiss after [`TRAY_MENU_OUTSIDE_CLICK_GRACE_MS`] so the opening
///    right-click release/bounce never kills a freshly opened menu.
/// 2. In `non_activating` mode (passive overlay or hover-expanded capsule), dismissal occurs only
///    on outside clicks or when focus moves to a *different* external application (`!os_fg &&
///    !transient_target_alive`)—never when ClipboardX itself holds foreground.
/// 3. In activating mode, the companion main panel stays open right beside the popup; keeping
///    either the popup or the main panel active while our own process owns OS foreground (`os_fg`)
///    must NEVER dismiss the menu (preventing instant disappearance when closing a hover preview
///    or under macOS `NonactivatingPanel` key-window semantics).
pub fn should_close_external_context_menu(input: ExternalContextMenuCloseInput) -> bool {
    if input.elapsed >= Duration::from_millis(TRAY_MENU_OUTSIDE_CLICK_GRACE_MS)
        && input.mouse_just_pressed
        && input.cursor_over_popup == Some(false)
    {
        return true;
    }
    if input.non_activating {
        if input.elapsed >= Duration::from_millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS)
            && !input.os_fg
            && !input.transient_target_alive
        {
            return true;
        }
        return false;
    }
    if input.elapsed < Duration::from_millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS) {
        return false;
    }
    let own_surface_active = input.popup_active || input.main_active;
    if input.strict_os_fg {
        !input.os_fg || !own_surface_active
    } else {
        !own_surface_active
    }
}

impl ShellController {
    pub(super) fn close_external_context_menu(&mut self, cx: &mut App) {
        let _ = bump_effect_gen(&self.context_popup_gen);
        self.context_popup_opening = false;
        self.context_popup_non_activating = false;
        self.context_hover_tracker.clear();
        self.context_hovered_preview_req = None;
        if let Some((_, ws_view)) = self.active_window.as_ref().cloned() {
            ws_view.update(cx, |ws, cx| {
                ws.history.update(cx, |h, cx| {
                    h.set_external_context_anchor_row(None, cx);
                });
            });
        }
        if let Some((handle, _)) = self.context_popup_window.take() {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
            self.runtime.platform.window_focus.reset_tray_popup_window();
        }
    }

    pub(super) fn open_external_context_menu(
        &mut self,
        row_index: usize,
        row_top_logical_y: f32,
        cx: &mut App,
    ) {
        let had_visible_preview = self.hover_preview_visible;
        self.close_hover_preview(cx);
        if !had_visible_preview {
            // Cancel any queued hover-focus-restore async task minted before this right-click.
            let _ = bump_effect_gen(&self.hover_op_gen);
        }
        self.close_tray_menu(cx);
        self.close_color_loupe_picker(cx);
        self.close_external_context_menu(cx);
        self.last_any_mouse_down = self.runtime.platform.input.is_any_mouse_button_down();

        let Some((_, ws_view)) = self.active_window.as_ref().cloned() else {
            return;
        };
        let Some(built_menu) = ws_view
            .read(cx)
            .history
            .read(cx)
            .build_context_menu_for_row(row_index)
        else {
            return;
        };
        if built_menu.sections.is_empty() {
            return;
        }
        ws_view.update(cx, |ws, cx| {
            ws.history.update(cx, |h, cx| {
                h.set_external_context_anchor_row(Some(row_index), cx);
            });
        });

        let keep_no_activate = self.panel_focus_mode == PanelFocusMode::PassiveOverlay
            || ws_view.read(cx).hover_expanded_panel;
        let activate_popup = !keep_no_activate;
        self.context_popup_opening = true;
        self.context_popup_non_activating = keep_no_activate;
        let cfg = self.runtime.snapshot_config();
        let ui_scale = cfg.ui_scale_factor();
        let (vis_w_log, vis_h_log) = external_context_menu_visual_size(&built_menu, ui_scale);
        let shadow_margin = window_shadow_margin();
        let pad_log = shadow_margin * 2.0;

        let platform = Arc::clone(&self.runtime.platform);
        let main_rect_opt = platform.window_frame.main_window_visual_rect();
        let work_area_opt = platform
            .display
            .main_window_monitor_work_area()
            .or_else(|| platform.display.cursor_monitor_work_area());
        let scale_est = self.estimated_target_scale(work_area_opt, cx).max(0.5);

        let phys_vis_w = (vis_w_log * scale_est).round() as i32;
        let phys_vis_h = (vis_h_log * scale_est).round() as i32;
        let phys_gap = (EXTERNAL_CONTEXT_PANEL_GAP * scale_est).round() as i32;
        let phys_edge_margin = (8.0 * scale_est).round() as i32;

        let initial_placement = match (main_rect_opt, work_area_opt) {
            (Some(main_rect), Some(work_area)) => {
                let row_top_phys_y = main_rect.1 + (row_top_logical_y * scale_est).round() as i32;
                let (vx, vy, on_left) = compute_external_context_menu_origin(
                    main_rect,
                    row_top_phys_y,
                    phys_vis_w,
                    phys_vis_h,
                    work_area,
                    phys_gap,
                    phys_edge_margin,
                );
                Some((vx, vy, on_left))
            }
            _ => None,
        };
        let initial_menu_card = initial_placement.map(|(vx, vy, on_left)| {
            HoverCardRect::from_i32(vx, vy, vx + phys_vis_w, vy + phys_vis_h, on_left)
        });
        let initial_cursor = platform.display.cursor_screen_pos();
        self.context_hover_tracker.open(
            row_index,
            initial_menu_card,
            initial_cursor,
            Instant::now(),
        );
        self.context_hovered_preview_req = None;

        let bounds = if let Some((vx, vy, _)) = initial_placement {
            let log_x = (vx as f32 / scale_est) - shadow_margin;
            let log_y = (vy as f32 / scale_est) - shadow_margin;
            WindowBounds::Windowed(Bounds::new(
                point(px(log_x), px(log_y)),
                size(px(vis_w_log + pad_log), px(vis_h_log + pad_log)),
            ))
        } else {
            WindowBounds::centered(
                None,
                size(px(vis_w_log + pad_log), px(vis_h_log + pad_log)),
                cx,
            )
        };

        let compositor = cx.compositor_name();
        let options = apply_borderless_window_chrome(
            WindowOptions {
                window_bounds: Some(bounds),
                app_id: resolve_window_role_app_id(compositor, AppWindowRole::TrayMenu),
                focus: activate_popup,
                show: true,
                kind: WindowKind::PopUp,
                is_movable: false,
                is_resizable: false,
                is_minimizable: false,
                ..Default::default()
            },
            compositor,
        );

        let (ctx_gen, ctx_token) = bump_effect_gen(&self.context_popup_gen);
        let runtime = Rc::clone(&self.runtime);
        let action_tx = self.action_tx.clone();
        let dismiss_tx = self.action_tx.clone();
        let wake_act = Rc::clone(&self.wake_drain);
        let wake_dis = Rc::clone(&self.wake_drain);
        let plat_register = Arc::clone(&platform);

        let exact_card_slot: Rc<Cell<Option<HoverCardRect>>> = Rc::new(Cell::new(None));
        let exact_card_writer = Rc::clone(&exact_card_slot);

        cbx_ui_primitives::ensure_embedded_fonts_registered(cx);
        let open_task = cx.open_window(options, move |window, cx| {
            restore_borderless_window_decorations(window, cx.compositor_name());
            plat_register.window_focus.register_tray_popup_window();
            let scale = window.scale_factor().max(0.5);
            let pw = (vis_w_log * scale).round() as i32;
            let ph = (vis_h_log * scale).round() as i32;
            let pm = (shadow_margin * scale).round() as i32;
            let pg = (EXTERNAL_CONTEXT_PANEL_GAP * scale).round() as i32;
            let pe = (8.0 * scale).round() as i32;

            if let (Some(m_rect), Some(w_area)) = (main_rect_opt, work_area_opt) {
                let r_top = m_rect.1 + (row_top_logical_y * scale).round() as i32;
                let (vx, vy, on_left) =
                    compute_external_context_menu_origin(m_rect, r_top, pw, ph, w_area, pg, pe);
                exact_card_writer.set(Some(HoverCardRect::from_i32(
                    vx,
                    vy,
                    vx + pw,
                    vy + ph,
                    on_left,
                )));
                cx.spawn(async move |_| {
                    let _ = global_platform_bundle()
                        .window_focus
                        .place_transient_popup_exact(vx, vy, pw, ph, pm, activate_popup, false);
                })
                .detach();
            }

            let view = cx.new(|cx| {
                ExternalContextPopupView::new(
                    runtime,
                    built_menu,
                    Rc::new(move |act| {
                        let _ = action_tx.send(ShellAction::ContextPopupAction(act));
                        wake_act();
                    }),
                    Rc::new(move || {
                        let _ = dismiss_tx.send(ShellAction::ContextPopupDismissed);
                        wake_dis();
                    }),
                    window,
                    cx,
                )
            });
            cx.new(|cx| {
                gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
            })
        });

        let weak_ctrl = self.weak_self.clone();
        cx.spawn(async move |cx| {
            let opened = open_task.await;
            cx.update(|cx| {
                let Some(ctrl) = weak_ctrl.upgrade() else {
                    if let Ok(handle) = opened {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, _| window.remove_window());
                    }
                    return;
                };
                let mut shell = ctrl.borrow_mut();
                if ctx_gen.get() != ctx_token {
                    if let Ok(handle) = opened {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, _| window.remove_window());
                    }
                    return;
                }
                shell.context_popup_opening = false;
                if let Ok(handle) = opened {
                    let opened_now = Instant::now();
                    if let Some(exact_card) = exact_card_slot.get() {
                        shell.context_hover_tracker.update_menu_card(
                            exact_card,
                            platform.display.cursor_screen_pos(),
                            opened_now,
                        );
                    }
                    shell.last_any_mouse_down = platform.input.is_any_mouse_button_down();
                    shell.context_popup_window = Some((handle.into(), opened_now));
                } else {
                    shell.close_external_context_menu(cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn poll_external_context_menu_focus(&mut self, cx: &mut App) {
        let Some((handle, opened_at)) = self.context_popup_window else {
            return;
        };
        let platform = &self.runtime.platform;
        let any_down = platform.input.is_any_mouse_button_down();
        let mouse_just_pressed = any_down && !self.last_any_mouse_down;
        if self.context_popup_window.is_some() {
            self.last_any_mouse_down = any_down;
        }

        let mut popup_active = false;
        let alive = handle
            .update(cx, |_, window, _| {
                popup_active = window.is_window_active();
            })
            .is_ok();
        if !alive {
            self.close_external_context_menu(cx);
            return;
        }
        let mut main_active = false;
        if let Some((main_handle, _)) = self.active_window.as_ref().cloned() {
            let _ = main_handle.update(cx, |_, window, _| {
                main_active = window.is_window_active();
            });
        }

        let elapsed = opened_at.elapsed();
        let strict_os_fg = uses_strict_os_foreground_focus();
        let os_fg = if strict_os_fg {
            platform.window_focus.is_own_process_foreground()
        } else {
            true
        };
        let cursor_pos = platform.display.cursor_screen_pos();
        let over_popup_opt = platform
            .window_focus
            .is_cursor_over_tray_menu()
            .or_else(|| {
                self.context_hover_tracker
                    .is_cursor_over_menu_card(cursor_pos)
            });
        let cursor_over_popup = if mouse_just_pressed {
            over_popup_opt
        } else {
            None
        };
        let transient_target_alive = match self.passive_anchor_target {
            Some(tok) => platform.window_focus.is_foreground_window(tok),
            None => true,
        };

        if should_close_external_context_menu(ExternalContextMenuCloseInput {
            elapsed,
            non_activating: self.context_popup_non_activating,
            transient_target_alive,
            strict_os_fg,
            os_fg,
            popup_active,
            main_active,
            mouse_just_pressed,
            cursor_over_popup,
        }) {
            self.close_external_context_menu(cx);
            return;
        }

        let now = Instant::now();
        let over_popup = over_popup_opt.unwrap_or(false);
        let over_main = platform
            .window_focus
            .is_cursor_over_main_window()
            .unwrap_or(false);
        if !over_main {
            self.context_hovered_preview_req = None;
        }
        let hovered_row = if over_main {
            self.context_hovered_preview_req.map(|r| r.row_index)
        } else {
            None
        };
        if let Some(ExternalContextHoverAction::DismissAndPreviewRow { target_row }) = self
            .context_hover_tracker
            .observe_and_decide(hovered_row, over_popup, cursor_pos, now)
        {
            let was_non_activating = self.context_popup_non_activating;
            self.close_external_context_menu(cx);
            let mut next_req = None;
            if let Some((_, ws_view)) = self.active_window.as_ref().cloned() {
                ws_view.update(cx, |ws, cx| {
                    ws.history.update(cx, |h, cx| {
                        next_req = h.apply_external_context_hover_switch(target_row, cx);
                    });
                });
            }
            if !was_non_activating
                && self
                    .runtime
                    .platform
                    .window_focus
                    .is_own_process_foreground()
            {
                schedule_hover_popup_restore_main_focus(&self.hover_op_gen, cx);
            }
            if let Some(req) = next_req {
                self.show_hover_preview_now(req, cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_right_docked_slim_panel_flips_context_menu_to_left_side_at_row_top() {
        let work_area = (0, 0, 1920, 1040);
        // Slim panel (width 336) docked near the right screen edge (`right = 1912`).
        let main_rect = (1576, 120, 1912, 560);
        let row_top_y = 216;
        let (vis_x, vis_y, on_left) =
            compute_external_context_menu_origin(main_rect, row_top_y, 262, 380, work_area, 6, 8);
        assert!(
            on_left,
            "context menu must flip to the left side when right-edge space is insufficient"
        );
        assert_eq!(vis_x, 1576 - 6 - 262);
        assert_eq!(
            vis_y, row_top_y,
            "context menu top must align directly with the hovered row start Y"
        );
    }

    #[test]
    fn property_external_context_menu_stays_outside_panel_and_inside_work_area() {
        let mut seed: u64 = 0x5EED_C0DE_2026_1208;
        let mut next_u32 = || -> u32 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed & 0xFFFF_FFFF) as u32
        };

        let work = (-1920, 0, 1920, 1080);
        for _ in 0..256 {
            let panel_w = 336;
            let panel_x = work.0 + (next_u32() % ((work.2 - work.0 - panel_w) as u32)) as i32;
            let panel_y = 40 + (next_u32() % 500) as i32;
            let main_rect = (panel_x, panel_y, panel_x + panel_w, panel_y + 440);
            let row_top_y = panel_y + 60 + (next_u32() % 360) as i32;
            let menu_w = 206 + (next_u32() % 80) as i32;
            let menu_h = 180 + (next_u32() % 260) as i32;

            let (x, y, on_left) = compute_external_context_menu_origin(
                main_rect, row_top_y, menu_w, menu_h, work, 6, 8,
            );
            assert!(x >= work.0 + 8 && x + menu_w <= work.2 - 8);
            assert!(y >= work.1 + 8 && y + menu_h <= work.3 - 8);
            if on_left {
                assert!(x + menu_w <= main_rect.0 - 6);
            } else {
                assert!(x >= main_rect.2 + 6);
            }
            if row_top_y + menu_h <= work.3 - 8 && row_top_y >= work.1 + 8 {
                assert_eq!(y, row_top_y);
            }
        }
    }

    #[test]
    fn counterexample_non_activating_context_menu_stays_open_while_extension_popup_holds_focus() {
        // Even after 800ms with `os_fg = false` and `popup_active = false`, a non-activating
        // external context menu must remain open while the target browser extension popup is alive.
        assert!(!should_close_external_context_menu(
            ExternalContextMenuCloseInput {
                elapsed: Duration::from_millis(800),
                non_activating: true,
                transient_target_alive: true,
                strict_os_fg: true,
                os_fg: false,
                popup_active: false,
                main_active: false,
                mouse_just_pressed: false,
                cursor_over_popup: None,
            }
        ));
        // Clicking outside the context menu after the open grace period immediately dismisses it.
        assert!(should_close_external_context_menu(
            ExternalContextMenuCloseInput {
                elapsed: Duration::from_millis(800),
                non_activating: true,
                transient_target_alive: true,
                strict_os_fg: true,
                os_fg: false,
                popup_active: false,
                main_active: false,
                mouse_just_pressed: true,
                cursor_over_popup: Some(false),
            }
        ));
        // Target browser extension popup closing also dismisses the context menu after grace period
        // when ClipboardX itself does not own foreground.
        assert!(should_close_external_context_menu(
            ExternalContextMenuCloseInput {
                elapsed: Duration::from_millis(400),
                non_activating: true,
                transient_target_alive: false,
                strict_os_fg: true,
                os_fg: false,
                popup_active: false,
                main_active: false,
                mouse_just_pressed: false,
                cursor_over_popup: None,
            }
        ));
    }

    #[test]
    fn counterexample_slim_external_context_menu_stays_open_across_focus_polls_while_cursor_rests_on_main_panel()
     {
        use cbx_shell_fsm::{
            ExternalContextHoverTracker, merge_panel_cursor_coverage,
            should_restore_main_focus_from_hover_preview,
        };

        // 1. Focus controller must NEVER schedule `restore_main_focus_from_hover_preview` while an
        //    external context menu is open/opening, even when cursor rests over the main panel and
        //    no mouse button is down.
        for hover_visible in [false, true] {
            assert!(
                !should_restore_main_focus_from_hover_preview(
                    false,
                    true,
                    hover_visible,
                    false,
                    true,
                    false,
                    Some(true),
                ),
                "context_popup_active must block hover-preview focus restoration"
            );
        }
        assert!(
            !should_restore_main_focus_from_hover_preview(
                false,
                true,
                false,
                false,
                false,
                false,
                Some(true),
            ),
            "hover-preview focus restoration must not run when no hover preview is visible"
        );

        // 2. Across repeated focus-poll ticks (0ms -> 2000ms) with pointer resting on the main
        //    panel row (not inside popup, no new click), the external context menu stays open even
        //    if the OS keeps/returns activation on the companion main panel (`main_active = true`,
        //    `popup_active = false`, e.g. macOS NonactivatingPanel or Windows preview-hide focus).
        for elapsed_ms in [0_u64, 16, 60, 120, 220, 300, 600, 2000] {
            assert!(
                !should_close_external_context_menu(ExternalContextMenuCloseInput {
                    elapsed: Duration::from_millis(elapsed_ms),
                    non_activating: false,
                    transient_target_alive: false,
                    strict_os_fg: true,
                    os_fg: true,
                    popup_active: false,
                    main_active: true,
                    mouse_just_pressed: false,
                    cursor_over_popup: Some(false),
                }),
                "activating slim context menu must stay open at {elapsed_ms}ms while companion main panel holds focus"
            );
            // Non-activating mode when our own process became foreground on right-click also stays open.
            assert!(
                !should_close_external_context_menu(ExternalContextMenuCloseInput {
                    elapsed: Duration::from_millis(elapsed_ms),
                    non_activating: true,
                    transient_target_alive: false,
                    strict_os_fg: true,
                    os_fg: true,
                    popup_active: false,
                    main_active: true,
                    mouse_just_pressed: false,
                    cursor_over_popup: Some(false),
                }),
                "non-activating slim context menu must not self-dismiss at {elapsed_ms}ms while ClipboardX owns foreground"
            );
        }

        // 3. Opening right-click bounce within outside-click grace (<80ms) must not kill the popup.
        assert!(!should_close_external_context_menu(
            ExternalContextMenuCloseInput {
                elapsed: Duration::from_millis(30),
                non_activating: true,
                transient_target_alive: true,
                strict_os_fg: true,
                os_fg: true,
                popup_active: false,
                main_active: true,
                mouse_just_pressed: true,
                cursor_over_popup: Some(false),
            }
        ));

        // 4. Genuine external app switch (`os_fg = false` & neither surface active) dismisses cleanly.
        assert!(should_close_external_context_menu(
            ExternalContextMenuCloseInput {
                elapsed: Duration::from_millis(300),
                non_activating: false,
                transient_target_alive: false,
                strict_os_fg: true,
                os_fg: false,
                popup_active: false,
                main_active: false,
                mouse_just_pressed: false,
                cursor_over_popup: None,
            }
        ));

        // 5. Moving cursor onto the external context menu or across the 6px bridge gap keeps
        //    `cursor_over_opt == Some(true)` so hover-expanded capsules never collapse mid-transit.
        assert_eq!(
            merge_panel_cursor_coverage(Some(false), false, true),
            Some(true)
        );
        let mut tracker = ExternalContextHoverTracker::new();
        let card = HoverCardRect::from_i32(1308, 216, 1570, 596, true);
        tracker.open(0, Some(card), Some((1620, 240)), Instant::now());
        assert_eq!(
            tracker.is_cursor_over_menu_card(Some((1400, 300))),
            Some(true)
        );
        assert!(
            tracker.is_cursor_over_menu_or_bridge(Some((1573, 240)), 24.0),
            "pointer crossing the 6px gap between main panel and left-docked context menu must remain protected"
        );
    }

    #[test]
    fn property_external_context_menu_never_dismisses_while_own_process_holds_focus_without_outside_click()
     {
        for elapsed_ms in [0_u64, 50, 200, 300, 500, 2000, 10_000] {
            for non_activating in [false, true] {
                for transient_target_alive in [false, true] {
                    for strict_os_fg in [false, true] {
                        for (popup_active, main_active) in
                            [(true, false), (false, true), (true, true)]
                        {
                            for cursor_over in [None, Some(true), Some(false)] {
                                // Without an outside mouse press, owning OS foreground with either
                                // the popup or companion main panel active must NEVER auto-dismiss.
                                assert!(
                                    !should_close_external_context_menu(
                                        ExternalContextMenuCloseInput {
                                            elapsed: Duration::from_millis(elapsed_ms),
                                            non_activating,
                                            transient_target_alive,
                                            strict_os_fg,
                                            os_fg: true,
                                            popup_active,
                                            main_active,
                                            mouse_just_pressed: false,
                                            cursor_over_popup: cursor_over,
                                        }
                                    ),
                                    "menu unexpectedly closed at {elapsed_ms}ms (non_activating={non_activating}, popup={popup_active}, main={main_active})"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn property_non_activating_context_menu_never_dismisses_solely_from_lack_of_own_focus() {
        for elapsed_ms in [0_u64, 50, 200, 500, 2000, 10_000] {
            for strict_os_fg in [false, true] {
                for os_fg in [false, true] {
                    for popup_active in [false, true] {
                        for main_active in [false, true] {
                            for cursor_over in [None, Some(true)] {
                                for pressed in [false, true] {
                                    assert!(
                                        !should_close_external_context_menu(
                                            ExternalContextMenuCloseInput {
                                                elapsed: Duration::from_millis(elapsed_ms),
                                                non_activating: true,
                                                transient_target_alive: true,
                                                strict_os_fg,
                                                os_fg,
                                                popup_active,
                                                main_active,
                                                mouse_just_pressed: pressed,
                                                cursor_over_popup: cursor_over,
                                            }
                                        ),
                                        "non-activating menu must stay open while target popup lives and no outside click occurred"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
