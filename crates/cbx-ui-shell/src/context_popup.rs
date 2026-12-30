//! Standalone borderless external context-menu popup window anchored beside the triggering
//! row (or beside the right Action Dock "More" button in dual-pane mode), supporting a
//! hover-triggered cascading submenu for the shared 14-action text cleaning panel inside the
//! same transparent overlay window for zero focus flicker across Windows, macOS, and Linux.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use cbx_domain::{ScreenRect, TextTransformKind, WindowRole};
use cbx_platform::PlatformBundle;
use cbx_platform_shared::global_window_chrome;
use cbx_shell_fsm::{ExternalContextHoverAction, HoverCardRect, PanelFocusMode};
use cbx_ui_primitives::{ThemePalette, spx, ui_font_family};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyWindowHandle, App, AppContext, Bounds, Context, FocusHandle, Focusable, KeyDownEvent,
    MouseButton, Render, Subscription, Window, WindowBounds, WindowOptions, div, point, px, size,
};

use crate::effect_executor::{bump_effect_gen, schedule_hover_popup_restore_main_focus};
use crate::{ShellAction, ShellController};
use cbx_ui_core::focus_driver::focus_raw_handle;
use cbx_ui_core::platform_bridge::{
    bind_gpui_popup_window_role, global_platform_bundle, mount_borderless_window_root,
    window_options_for_role, window_shadow_margin,
};
use cbx_ui_core::view_ports::ContextMenuPort;
use cbx_ui_history::clean_transform_strip::{
    ContextActionDispatch, SharedTextCleanCallbacks, SharedTextCleanProps,
    compute_text_clean_card_size, render_shared_text_clean_card,
};
use cbx_ui_history::overlays::{
    BuiltContextMenu, CleanSubmenuHoverCb, ContextMenuAction, compute_context_menu_height,
    render_standalone_context_menu_card,
};

mod placement;

use self::placement::{PopupPlacementMetrics, resolve_external_popup_placement};

/// Logical horizontal gap separating the anchor edge and the external context menu.
pub const EXTERNAL_CONTEXT_PANEL_GAP: f32 = 6.0;

/// Logical horizontal gap between the main context menu and its hover cascading submenu.
const CASCADING_SUBMENU_GAP: f32 = 6.0;

/// Grace delay before closing the hover cascading submenu when moving off its trigger row.
const SUBMENU_CLOSE_GRACE_MS: u64 = 150;

/// Computes the physical visual `(x, y, placed_on_left)` origin for the external context menu:
/// 1. Vertical axis: aligns the top of the menu card directly with `row_top_y`, clamping upward
///    only if the bottom of the menu would overflow `work_area.3 - edge_margin`.
/// 2. Horizontal axis: places the menu to the right of `anchor_rect` (`anchor_rect.2 + gap`)
///    whenever sufficient room exists; otherwise flips to the left exterior side.
pub fn compute_external_context_menu_origin(
    anchor_rect: ScreenRect,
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

    let right_candidate = anchor_rect.2 + g;
    let left_candidate = anchor_rect.0 - g - w;
    let space_right = (work_area.2 - margin) - right_candidate;
    let space_left = (anchor_rect.0 - g) - min_x;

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

/// Physical layout geometry of the single transparent window hosting both the stationary main
/// context menu and its hover cascading submenu slot.
///
/// On custom-shadow hosts (`window_shadow_margin() > 0.0`, i.e. Windows and macOS), the window is
/// pre-allocated once at these union bounds so toggling the submenu performs zero window resizes
/// or moves while `main_card` stays pixel-locked at `main_origin` and unused transparent pixels
/// pass pointer hit-tests through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CascadingSubmenuLayout {
    pub window_x: i32,
    pub window_y: i32,
    pub window_w: i32,
    pub window_h: i32,
    pub submenu_on_left: bool,
    pub main_offset_x: i32,
    pub main_offset_y: i32,
    pub sub_offset_x: i32,
    pub sub_offset_y: i32,
    pub bridge_offset_x: i32,
    pub bridge_offset_y: i32,
    pub bridge_w: i32,
    pub bridge_h: i32,
}

impl CascadingSubmenuLayout {
    /// Returns the stationary physical screen rectangle occupied by the main context menu card.
    pub const fn main_rect_screen(&self, mw: i32, mh: i32) -> ScreenRect {
        let l = self.window_x + self.main_offset_x;
        let t = self.window_y + self.main_offset_y;
        (l, t, l + mw, t + mh)
    }

    /// Returns the combined physical screen rectangle covering the cascading submenu card and
    /// its transparent hover corridor bridge to the main context menu.
    pub fn submenu_and_bridge_rect_screen(&self, sw: i32, sh: i32) -> ScreenRect {
        let sl = self.window_x + self.sub_offset_x;
        let st = self.window_y + self.sub_offset_y;
        let sr = sl + sw;
        let sb = st + sh;
        let bl = self.window_x + self.bridge_offset_x;
        let bt = self.window_y + self.bridge_offset_y;
        let br = bl + self.bridge_w;
        let bb = bt + self.bridge_h;
        (sl.min(bl), st.min(bt), sr.max(br), sb.max(bb))
    }

    /// Returns the exact physical hit-test rectangles active when the cascading submenu is
    /// `submenu_open` (`true`: main card + submenu/bridge; `false`: main card only, passing
    /// clicks through the empty transparent submenu slot).
    pub fn hit_rects(
        &self,
        mw: i32,
        mh: i32,
        sw: i32,
        sh: i32,
        submenu_open: bool,
    ) -> (ScreenRect, Option<ScreenRect>) {
        let main = self.main_rect_screen(mw, mh);
        let secondary = submenu_open.then(|| self.submenu_and_bridge_rect_screen(sw, sh));
        (main, secondary)
    }

    /// Returns the [`HoverCardRect`] reported to `ExternalContextHoverTracker` for `submenu_open`.
    pub fn hover_card_rect(
        &self,
        mw: i32,
        mh: i32,
        submenu_open: bool,
        main_placed_on_left: bool,
    ) -> HoverCardRect {
        if submenu_open {
            HoverCardRect::from_i32(
                self.window_x,
                self.window_y,
                self.window_x + self.window_w,
                self.window_y + self.window_h,
                main_placed_on_left,
            )
        } else {
            let (l, t, r, b) = self.main_rect_screen(mw, mh);
            HoverCardRect::from_i32(l, t, r, b, main_placed_on_left)
        }
    }
}

/// Computes the combined transparent overlay frame hosting both the main menu (kept pinned at
/// its exact screen origin `main_origin`) and the cascading submenu beside it.
///
/// When `prefer_left` is `true` (because the main context menu itself opened to the left of a
/// right-docked panel), the submenu expands further left away from the main panel whenever room
/// permits so it never overlaps the panel. When `prefer_left` is `false`, it prefers expanding
/// further right and flips left only near the right monitor edge.
pub fn compute_cascading_submenu_layout(
    main_origin: (i32, i32),
    main_size: (i32, i32),
    sub_size: (i32, i32),
    work_area: ScreenRect,
    gap: i32,
    edge_margin: i32,
    prefer_left: bool,
) -> CascadingSubmenuLayout {
    let (mx, my) = main_origin;
    let (mw, mh) = (main_size.0.max(1), main_size.1.max(1));
    let (sw, sh) = (sub_size.0.max(1), sub_size.1.max(1));
    let g = gap.max(0);
    let margin = edge_margin.max(0);

    let min_x = work_area.0 + margin;
    let max_right = work_area.2 - margin;
    let min_y = work_area.1 + margin;
    let max_y = (work_area.3 - margin - sh).max(min_y);

    let right_x = mx + mw + g;
    let left_x = mx - g - sw;
    let space_right = max_right - right_x;
    let space_left = (mx - g) - min_x;

    let (sub_x, submenu_on_left) = if prefer_left {
        if space_left >= sw {
            (left_x, true)
        } else if space_right >= sw || space_right > space_left {
            (right_x.min((max_right - sw).max(min_x)), false)
        } else {
            (left_x.max(min_x), true)
        }
    } else if space_right >= sw {
        (right_x, false)
    } else if space_left >= sw || space_left > space_right {
        (left_x.max(min_x), true)
    } else {
        (right_x.min((max_right - sw).max(min_x)), false)
    };

    let sub_y = my.clamp(min_y, max_y);
    let union_x = mx.min(sub_x);
    let union_y = my.min(sub_y);
    let union_right = (mx + mw).max(sub_x + sw);
    let union_bottom = (my + mh).max(sub_y + sh);

    let (bridge_l, bridge_r) = if submenu_on_left {
        ((sub_x + sw).min(mx), (sub_x + sw).max(mx))
    } else {
        ((mx + mw).min(sub_x), (mx + mw).max(sub_x))
    };
    let bridge_t = union_y;
    let bridge_b = union_bottom;

    CascadingSubmenuLayout {
        window_x: union_x,
        window_y: union_y,
        window_w: (union_right - union_x).max(1),
        window_h: (union_bottom - union_y).max(1),
        submenu_on_left,
        main_offset_x: (mx - union_x).max(0),
        main_offset_y: (my - union_y).max(0),
        sub_offset_x: (sub_x - union_x).max(0),
        sub_offset_y: (sub_y - union_y).max(0),
        bridge_offset_x: (bridge_l - union_x).max(0),
        bridge_offset_y: (bridge_t - union_y).max(0),
        bridge_w: (bridge_r - bridge_l).max(0),
        bridge_h: (bridge_b - bridge_t).max(0),
    }
}

/// Computes the logical visual `(width, height)` of the main external context menu card at `ui_scale`.
pub(crate) fn external_context_menu_visual_size(
    menu: &BuiltContextMenu,
    ui_scale: f32,
) -> (f32, f32) {
    let w = spx(ui_scale, menu.base_width);
    let h = compute_context_menu_height(menu, ui_scale);
    (w, h)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PopupPlacementAnchor {
    main_origin_phys: (i32, i32),
    main_size_phys: (i32, i32),
    sub_size_phys: (i32, i32),
    scale: f32,
    main_placed_on_left: bool,
    work_area: ScreenRect,
    activate_popup: bool,
    /// Pre-allocated fixed transparent canvas on custom-shadow platforms (Windows & macOS) so
    /// hovering the cascading submenu toggles visibility in-place with zero OS resize or move.
    fixed_canvas: Option<CascadingSubmenuLayout>,
}

/// Standalone borderless popup window hosting the external right-click context menu and its
/// hover-triggered side-by-side cascading text-cleaning submenu.
pub(crate) struct ExternalContextPopupView {
    port: Rc<dyn ContextMenuPort>,
    menu: BuiltContextMenu,
    clean_submenu_open: bool,
    submenu_on_left: bool,
    main_offset_y_log: f32,
    sub_offset_y_log: f32,
    clean_copy_only: bool,
    clean_hovered_kind: Option<TextTransformKind>,
    close_submenu_gen: u64,
    placement: Option<PopupPlacementAnchor>,
    on_select: Rc<dyn Fn(ContextMenuAction)>,
    on_card_resized: Rc<dyn Fn(HoverCardRect)>,
    on_dismiss: Rc<dyn Fn()>,
    focus_handle: FocusHandle,
    _activation_sub: Subscription,
}

impl Focusable for ExternalContextPopupView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ExternalContextPopupView {
    #[expect(
        clippy::too_many_arguments,
        reason = "external context popup binds runtime, built menu, placement anchor, action/resize/dismiss/activation callbacks, and GPUI window context"
    )]
    pub(crate) fn new(
        port: Rc<dyn ContextMenuPort>,
        menu: BuiltContextMenu,
        placement: Option<PopupPlacementAnchor>,
        on_select: Rc<dyn Fn(ContextMenuAction)>,
        on_card_resized: Rc<dyn Fn(HoverCardRect)>,
        on_dismiss: Rc<dyn Fn()>,
        on_activation_change: Rc<dyn Fn()>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_raw_handle(&focus_handle, window, cx);
        let _activation_sub = cx.observe_window_activation(window, move |_, _, _| {
            on_activation_change();
        });
        let initial_submenu_on_left = placement.is_some_and(|p| {
            p.fixed_canvas
                .map_or(p.main_placed_on_left, |fc| fc.submenu_on_left)
        });
        Self {
            port,
            menu,
            clean_submenu_open: false,
            submenu_on_left: initial_submenu_on_left,
            main_offset_y_log: 0.0,
            sub_offset_y_log: 0.0,
            clean_copy_only: false,
            clean_hovered_kind: None,
            close_submenu_gen: 0,
            placement,
            on_select,
            on_card_resized,
            on_dismiss,
            focus_handle,
            _activation_sub,
        }
    }

    fn set_clean_submenu_open(
        &mut self,
        open: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_submenu_gen = self.close_submenu_gen.wrapping_add(1);
        if open && self.menu.clean_source.is_none() {
            return;
        }
        if self.clean_submenu_open == open {
            return;
        }
        self.clean_submenu_open = open;
        if !open {
            self.clean_hovered_kind = None;
            self.main_offset_y_log = 0.0;
            self.sub_offset_y_log = 0.0;
        }

        let ui_scale = self.port.snapshot_config().ui_scale_factor();
        let (main_w_log, main_h_log) = external_context_menu_visual_size(&self.menu, ui_scale);
        let (sub_w_log, sub_h_log) = compute_text_clean_card_size(ui_scale);
        let gap_log = spx(ui_scale, CASCADING_SUBMENU_GAP);
        let shadow_margin = window_shadow_margin();
        let pad_log = shadow_margin * 2.0;

        if let Some(p) = self.placement {
            // Fast path on Windows/macOS custom-shadow hosts: the transparent dual-slot canvas is
            // already allocated at its exact final bounds, so toggling the submenu performs ZERO
            // window resizes and ZERO `SetWindowPos` moves — completely eliminating jitter, width
            // clipping, and panel-gap drift.
            if let Some(fc) = p.fixed_canvas {
                self.submenu_on_left = fc.submenu_on_left;
                let (mw, mh) = p.main_size_phys;
                let (sw, sh) = p.sub_size_phys;
                global_window_chrome()
                    .set_transient_popup_hit_rects_phys(Some(fc.hit_rects(mw, mh, sw, sh, open)));
                (self.on_card_resized)(fc.hover_card_rect(mw, mh, open, p.main_placed_on_left));
                cx.notify();
                return;
            }

            let scale = window.scale_factor().max(0.5);
            let mw_phys = (main_w_log * scale).round() as i32;
            let mh_phys = (main_h_log * scale).round() as i32;
            let pm = (shadow_margin * scale).round() as i32;

            if open {
                let sw_phys = (sub_w_log * scale).round() as i32;
                let sh_phys = (sub_h_log * scale).round() as i32;
                let pg = (gap_log * scale).round() as i32;
                let pe = (8.0 * scale).round() as i32;
                let layout = compute_cascading_submenu_layout(
                    p.main_origin_phys,
                    (mw_phys, mh_phys),
                    (sw_phys, sh_phys),
                    p.work_area,
                    pg,
                    pe,
                    p.main_placed_on_left,
                );
                self.submenu_on_left = layout.submenu_on_left;
                self.main_offset_y_log = layout.main_offset_y as f32 / scale;
                self.sub_offset_y_log = layout.sub_offset_y as f32 / scale;

                global_window_chrome().set_transient_popup_hit_rects_phys(Some(
                    layout.hit_rects(mw_phys, mh_phys, sw_phys, sh_phys, true),
                ));
                (self.on_card_resized)(layout.hover_card_rect(
                    mw_phys,
                    mh_phys,
                    true,
                    p.main_placed_on_left,
                ));
                let activate = p.activate_popup;
                cx.spawn(async move |_, _| {
                    let _ = global_platform_bundle()
                        .window_focus
                        .place_transient_popup_exact(
                            layout.window_x,
                            layout.window_y,
                            layout.window_w,
                            layout.window_h,
                            pm,
                            activate,
                            false,
                        );
                })
                .detach();
            } else {
                let (mx, my) = p.main_origin_phys;
                global_window_chrome().set_transient_popup_hit_rects_phys(Some((
                    (mx, my, mx + mw_phys, my + mh_phys),
                    None,
                )));
                (self.on_card_resized)(HoverCardRect::from_i32(
                    mx,
                    my,
                    mx + mw_phys,
                    my + mh_phys,
                    p.main_placed_on_left,
                ));
                let activate = p.activate_popup;
                cx.spawn(async move |_, _| {
                    let _ = global_platform_bundle()
                        .window_focus
                        .place_transient_popup_exact(mx, my, mw_phys, mh_phys, pm, activate, false);
                })
                .detach();
            }
        } else if open {
            self.submenu_on_left = false;
            self.main_offset_y_log = 0.0;
            self.sub_offset_y_log = 0.0;
            let total_w = main_w_log + gap_log + sub_w_log;
            let total_h = main_h_log.max(sub_h_log);
            window.resize(size(px(total_w + pad_log), px(total_h + pad_log)));
        } else {
            window.resize(size(px(main_w_log + pad_log), px(main_h_log + pad_log)));
        }

        cx.notify();
    }

    fn schedule_close_submenu(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if !self.clean_submenu_open {
            return;
        }
        self.close_submenu_gen = self.close_submenu_gen.wrapping_add(1);
        let token = self.close_submenu_gen;
        let weak = cx.weak_entity();
        let win_handle = window.window_handle();
        cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(SUBMENU_CLOSE_GRACE_MS))
                .await;
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = weak.update(cx, |view, cx| {
                    if view.close_submenu_gen == token && view.clean_submenu_open {
                        view.set_clean_submenu_open(false, window, cx);
                    }
                });
            });
        })
        .detach();
    }

    fn handle_key_down(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let key = ev.keystroke.key.as_str();
        let back_arrow = if self.submenu_on_left {
            "right"
        } else {
            "left"
        };
        if self.clean_submenu_open && (key == "escape" || key == back_arrow) {
            self.set_clean_submenu_open(false, window, cx);
            cx.stop_propagation();
            return;
        }
        if key == "escape" {
            (self.on_dismiss)();
            window.remove_window();
            cx.stop_propagation();
        }
    }

    /// Builds context-menu action dispatch and clean-submenu hover callbacks for the popup view.
    fn build_context_popup_callbacks(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> (ContextActionDispatch, CleanSubmenuHoverCb) {
        let on_select = Rc::clone(&self.on_select);
        let weak_click = cx.weak_entity();
        let dispatch: ContextActionDispatch = Rc::new(move |action, win, cx| {
            if matches!(action, ContextMenuAction::OpenTextCleanSubmenu) {
                let _ = weak_click.update(cx, |view, cx| {
                    view.set_clean_submenu_open(true, win, cx);
                });
                return;
            }
            on_select(action);
            win.remove_window();
        });

        let weak_hover_trigger = cx.weak_entity();
        let on_clean_submenu_hover: CleanSubmenuHoverCb = Rc::new(move |enter_trigger, win, cx| {
            let _ = weak_hover_trigger.update(cx, |view, cx| {
                if enter_trigger {
                    view.set_clean_submenu_open(true, win, cx);
                } else {
                    view.schedule_close_submenu(win, cx);
                }
            });
        });
        (dispatch, on_clean_submenu_hover)
    }
}

impl Render for ExternalContextPopupView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let cfg = self.port.snapshot_config();
        let ui_scale = cfg.ui_scale_factor();
        let palette = ThemePalette::resolve_for_config(&cfg, window.appearance());
        let (main_w, main_h) = external_context_menu_visual_size(&self.menu, ui_scale);
        let gap_log = spx(ui_scale, CASCADING_SUBMENU_GAP);

        let (dispatch, on_clean_submenu_hover) = self.build_context_popup_callbacks(cx);

        let fixed_canvas_anchor = self
            .placement
            .and_then(|p| p.fixed_canvas.map(|fc| (fc, p.scale.max(0.5))));

        let main_card = render_standalone_context_menu_card(
            &self.menu,
            self.clean_submenu_open,
            self.submenu_on_left,
            ui_scale,
            &palette,
            &dispatch,
            Some(&on_clean_submenu_hover),
        )
        .w(px(main_w))
        .h(px(main_h))
        .when(fixed_canvas_anchor.is_none(), |el| {
            el.mt(px(self.main_offset_y_log))
        })
        .flex_shrink_0()
        .font_family(ui_font_family());

        let submenu_pair: Option<(
            gpui_kit::Stateful<gpui_kit::Div>,
            gpui_kit::Stateful<gpui_kit::Div>,
        )> = if self.clean_submenu_open
            && let Some((_, source_text)) = self.menu.clean_source.as_ref()
            && let Some(intent) = self.menu.clean_intent.as_ref()
        {
            let weak_mode = cx.weak_entity();
            let weak_kind = cx.weak_entity();
            let weak_keep_bridge = cx.weak_entity();
            let weak_keep_card = cx.weak_entity();
            let callbacks = SharedTextCleanCallbacks {
                on_action: dispatch,
                on_toggle_copy_only: Rc::new(move |copy_only, _win, cx| {
                    let _ = weak_mode.update(cx, |view, cx| {
                        if view.clean_copy_only != copy_only {
                            view.clean_copy_only = copy_only;
                            cx.notify();
                        }
                    });
                }),
                on_hover_kind: Rc::new(move |kind, _win, cx| {
                    let _ = weak_kind.update(cx, |view, cx| {
                        if view.clean_hovered_kind != kind {
                            view.clean_hovered_kind = kind;
                            cx.notify();
                        }
                    });
                }),
            };

            // Transparent mouse corridor between the main menu and cascading submenu prevents
            // accidental collapse during diagonal pointer transitions.
            let bridge = div()
                .id("ctx-clean-submenu-bridge")
                .w(px(gap_log))
                .h_full()
                .flex_shrink_0()
                .on_hover(move |hovered, _win, cx| {
                    if *hovered {
                        let _ = weak_keep_bridge.update(cx, |view, _| {
                            view.close_submenu_gen = view.close_submenu_gen.wrapping_add(1);
                        });
                    }
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

            let sub_card = render_shared_text_clean_card(
                &SharedTextCleanProps {
                    intent,
                    source_text,
                    copy_only: self.clean_copy_only,
                    hovered_kind: self.clean_hovered_kind,
                    ui_scale,
                    width_override: None,
                },
                &palette,
                &callbacks,
            )
            .when(fixed_canvas_anchor.is_none(), |el| {
                el.mt(px(self.sub_offset_y_log))
            })
            .flex_shrink_0()
            .font_family(ui_font_family())
            .on_hover(move |hovered, _win, cx| {
                if *hovered {
                    let _ = weak_keep_card.update(cx, |view, _| {
                        view.close_submenu_gen = view.close_submenu_gen.wrapping_add(1);
                    });
                }
            });

            Some((bridge, sub_card))
        } else {
            None
        };

        let content_row = if let Some((fc, scale)) = fixed_canvas_anchor {
            let canvas_w = fc.window_w as f32 / scale;
            let canvas_h = fc.window_h as f32 / scale;
            let main_x = fc.main_offset_x as f32 / scale;
            let main_y = fc.main_offset_y as f32 / scale;
            let mut host = div()
                .relative()
                .w(px(canvas_w))
                .h(px(canvas_h))
                .child(main_card.absolute().left(px(main_x)).top(px(main_y)));
            if let Some((bridge, sub_card)) = submenu_pair {
                let sub_x = fc.sub_offset_x as f32 / scale;
                let sub_y = fc.sub_offset_y as f32 / scale;
                let br_x = fc.bridge_offset_x as f32 / scale;
                let br_y = fc.bridge_offset_y as f32 / scale;
                let br_w = (fc.bridge_w as f32 / scale).max(gap_log);
                let br_h = (fc.bridge_h as f32 / scale).max(main_h);
                host = host
                    .child(
                        bridge
                            .absolute()
                            .left(px(br_x))
                            .top(px(br_y))
                            .w(px(br_w))
                            .h(px(br_h)),
                    )
                    .child(sub_card.absolute().left(px(sub_x)).top(px(sub_y)));
            }
            host
        } else if let Some((bridge, sub_card)) = submenu_pair {
            let bridge_wrap = div().h_full().flex_shrink_0().child(bridge);
            if self.submenu_on_left {
                div()
                    .flex()
                    .items_start()
                    .child(sub_card)
                    .child(bridge_wrap)
                    .child(main_card)
            } else {
                div()
                    .flex()
                    .items_start()
                    .child(main_card)
                    .child(bridge_wrap)
                    .child(sub_card)
            }
        } else {
            div().flex().items_start().child(main_card)
        };

        let dismiss_left = Rc::clone(&self.on_dismiss);
        let dismiss_right = Rc::clone(&self.on_dismiss);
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
            .child(content_row)
    }
}

impl ShellController {
    pub(super) fn close_external_context_menu(&mut self, cx: &mut App) {
        self.mark_focus_dirty();
        self.release_transient_popup_slot(cbx_shell_fsm::TransientPopupSlotKind::ContextMenu);
        let _ = bump_effect_gen(&self.context_popup_gen);
        self.context_popup_opening = false;
        self.context_popup_non_activating = false;
        self.context_hover_tracker.clear();
        self.context_hovered_preview_req = None;
        if let Some((_, ws_view)) = self.active_window.as_ref().cloned() {
            ws_view.update(cx, |ws, cx| {
                ws.update_history(cx, |h, cx| {
                    h.set_external_context_anchor_row(None, cx);
                });
            });
        }
        global_window_chrome().set_transient_popup_hit_rects_phys(None);
        if let Some((handle, _)) = self.context_popup_window.take() {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        }
        self.unbind_context_popup_handle();
    }

    pub(super) fn dismiss_context_menu_and_switch_hover(
        &mut self,
        target_row: usize,
        cx: &mut App,
    ) {
        let was_non_activating = self.context_popup_non_activating;
        self.close_external_context_menu(cx);
        let mut next_req = None;
        if let Some((_, ws_view)) = self.active_window.as_ref().cloned() {
            ws_view.update(cx, |ws, cx| {
                ws.update_history(cx, |h, cx| {
                    next_req = h.apply_external_context_hover_switch(target_row, cx);
                });
            });
        }
        if !was_non_activating && self.ports.platform.window_focus.is_own_process_foreground() {
            schedule_hover_popup_restore_main_focus(&self.hover_op_gen, cx);
        }
        if let Some(req) = next_req {
            self.show_hover_preview_now(req, cx);
        }
    }

    pub(super) fn open_external_context_menu(
        &mut self,
        request_id: u64,
        row_index: usize,
        row_top_logical_y: f32,
        cx: &mut App,
    ) {
        let Some((_, ws_view)) = self.active_window.as_ref().cloned() else {
            return;
        };
        let Some(history) = ws_view.read(cx).history().cloned() else {
            return;
        };
        let Some(built_menu) = history.update(cx, |panel, cx| {
            panel.take_external_context_menu(request_id, row_index, cx)
        }) else {
            return;
        };
        let had_visible_preview = self.hover_preview_visible;
        self.close_hover_preview(cx);
        if !had_visible_preview {
            let _ = bump_effect_gen(&self.hover_op_gen);
        }
        self.close_external_context_menu(cx);
        self.claim_transient_popup_slot(cbx_shell_fsm::TransientPopupSlotKind::ContextMenu, cx);

        ws_view.update(cx, |ws, cx| {
            ws.update_history(cx, |h, cx| {
                h.set_external_context_anchor_row(Some(row_index), cx);
            });
        });

        let keep_no_activate = self.panel_focus_mode() == PanelFocusMode::PassiveOverlay
            || ws_view.read(cx).hover_expanded_panel;
        let activate_popup = !keep_no_activate;
        self.context_popup_opening = true;
        self.context_popup_non_activating = keep_no_activate;
        let cfg = self.ports.config().snapshot_config();
        let ui_scale = cfg.ui_scale_factor();
        let (vis_w_log, vis_h_log) = external_context_menu_visual_size(&built_menu, ui_scale);
        let (sub_w_log, sub_h_log) = compute_text_clean_card_size(ui_scale);
        let sub_gap_log = spx(ui_scale, CASCADING_SUBMENU_GAP);
        let shadow_margin = window_shadow_margin();
        let pad_log = shadow_margin * 2.0;
        let use_fixed_dual_slot_canvas = shadow_margin > 0.0 && built_menu.clean_source.is_some();

        let platform = Arc::clone(&self.ports.platform);
        let main_rect_opt = platform.window_frame.main_window_visual_rect();
        let work_area_opt = platform
            .display
            .main_window_monitor_work_area()
            .or_else(|| platform.display.cursor_monitor_work_area());
        let scale_est = self.estimated_target_scale(work_area_opt, cx).max(0.5);

        let phys_vis_w = (vis_w_log * scale_est).round() as i32;
        let phys_vis_h = (vis_h_log * scale_est).round() as i32;
        let phys_sub_w = (sub_w_log * scale_est).round() as i32;
        let phys_sub_h = (sub_h_log * scale_est).round() as i32;
        let phys_gap = (EXTERNAL_CONTEXT_PANEL_GAP * scale_est).round() as i32;
        let phys_sub_gap = (sub_gap_log * scale_est).round() as i32;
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
                let fixed_est = use_fixed_dual_slot_canvas.then(|| {
                    compute_cascading_submenu_layout(
                        (vx, vy),
                        (phys_vis_w, phys_vis_h),
                        (phys_sub_w, phys_sub_h),
                        work_area,
                        phys_sub_gap,
                        phys_edge_margin,
                        on_left,
                    )
                });
                Some((vx, vy, on_left, fixed_est))
            }
            _ => None,
        };
        let initial_menu_card = initial_placement.map(|(vx, vy, on_left, _)| {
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

        let bounds = if let Some((vx, vy, _, fixed_est)) = initial_placement {
            let (win_x, win_y, win_w_log, win_h_log) = if let Some(fc) = fixed_est {
                (
                    fc.window_x,
                    fc.window_y,
                    fc.window_w as f32 / scale_est,
                    fc.window_h as f32 / scale_est,
                )
            } else {
                (vx, vy, vis_w_log, vis_h_log)
            };
            let log_x = (win_x as f32 / scale_est) - shadow_margin;
            let log_y = (win_y as f32 / scale_est) - shadow_margin;
            WindowBounds::Windowed(Bounds::new(
                point(px(log_x), px(log_y)),
                size(px(win_w_log + pad_log), px(win_h_log + pad_log)),
            ))
        } else {
            WindowBounds::centered(
                None,
                size(px(vis_w_log + pad_log), px(vis_h_log + pad_log)),
                cx,
            )
        };

        let compositor = cx.compositor_name();
        let options =
            window_options_for_role(WindowRole::ContextPopup, bounds, activate_popup, compositor);

        let (ctx_gen, ctx_token) = bump_effect_gen(&self.context_popup_gen);
        self.launch_external_context_popup(
            ExternalPopupLaunchInputs {
                options,
                built_menu,
                vis_w_log,
                vis_h_log,
                sub_w_log,
                sub_h_log,
                sub_gap_log,
                shadow_margin,
                row_top_logical_y,
                use_fixed_dual_slot_canvas,
                main_rect_opt,
                work_area_opt,
                activate_popup,
                ctx_gen,
                ctx_token,
                platform,
                action_tx: self.action_tx.clone(),
                wake_drain: Rc::clone(&self.wake_drain),
            },
            cx,
        );
    }

    /// Returns the one-shot deadline when diagonal aim-corridor protection for the open
    /// external context menu expires while the pointer is hovering a neighboring row.
    pub(crate) fn context_menu_corridor_due(&self) -> Option<Instant> {
        let _ = self.context_popup_window?;
        let hovered_other = self
            .context_hovered_preview_req
            .map(|r| r.row_index)
            .is_some_and(|row| self.context_hover_tracker.anchor_row() != Some(row));
        if hovered_other {
            self.context_hover_tracker.corridor_timeout_at()
        } else {
            None
        }
    }

    /// Follows pointer motion events between panel rows and the open context menu: hovering
    /// another row outside the diagonal aim corridor closes the menu and previews that row.
    pub(crate) fn evaluate_context_menu_hover(
        &mut self,
        cursor_override: Option<(i32, i32)>,
        now: Instant,
        cx: &mut App,
    ) {
        let Some((handle, _)) = self.context_popup_window else {
            return;
        };
        if handle.update(cx, |_, _, _| ()).is_err() {
            self.close_external_context_menu(cx);
            return;
        }
        let platform = &self.ports.platform;
        let cursor_pos = cursor_override.or_else(|| platform.display.cursor_screen_pos());
        let over_popup = platform
            .window_focus
            .is_cursor_over_tray_menu()
            .or_else(|| {
                self.context_hover_tracker
                    .is_cursor_over_menu_card(cursor_pos)
            })
            .unwrap_or(false);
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
            self.dismiss_context_menu_and_switch_hover(target_row, cx);
        }
    }
}

#[cfg(test)]
#[path = "context_popup_tests.rs"]
mod tests;

/// Inputs needed to open the borderless external context popup and bind its async completion.
struct ExternalPopupLaunchInputs {
    options: WindowOptions,
    built_menu: BuiltContextMenu,
    vis_w_log: f32,
    vis_h_log: f32,
    sub_w_log: f32,
    sub_h_log: f32,
    sub_gap_log: f32,
    shadow_margin: f32,
    row_top_logical_y: f32,
    use_fixed_dual_slot_canvas: bool,
    main_rect_opt: Option<ScreenRect>,
    work_area_opt: Option<ScreenRect>,
    activate_popup: bool,
    ctx_gen: Rc<Cell<u64>>,
    ctx_token: u64,
    platform: Arc<PlatformBundle>,
    action_tx: mpsc::Sender<ShellAction>,
    wake_drain: Rc<dyn Fn()>,
}

impl ShellController {
    /// Opens the standalone external context menu window and wires its async open completion.
    fn launch_external_context_popup(&self, input: ExternalPopupLaunchInputs, cx: &mut App) {
        let menu_port: Rc<dyn ContextMenuPort> =
            Rc::clone(&self.ports.view_ports) as Rc<dyn ContextMenuPort>;
        let weak_ctrl = self.weak_self.clone();
        let ExternalPopupLaunchInputs {
            options,
            built_menu,
            vis_w_log,
            vis_h_log,
            sub_w_log,
            sub_h_log,
            sub_gap_log,
            shadow_margin,
            row_top_logical_y,
            use_fixed_dual_slot_canvas,
            main_rect_opt,
            work_area_opt,
            activate_popup,
            ctx_gen,
            ctx_token,
            platform,
            action_tx,
            wake_drain,
        } = input;
        let resize_tx = action_tx.clone();
        let dismiss_tx = action_tx.clone();
        let focus_tx = action_tx.clone();
        let wake_act = Rc::clone(&wake_drain);
        let wake_resize = Rc::clone(&wake_drain);
        let wake_dis = Rc::clone(&wake_drain);
        let wake_focus = Rc::clone(&wake_drain);
        let plat_register = Arc::clone(&platform);

        let exact_card_slot: Rc<Cell<Option<HoverCardRect>>> = Rc::new(Cell::new(None));
        let exact_card_writer = Rc::clone(&exact_card_slot);
        let opened_native_slot: Rc<Cell<Option<cbx_platform_shared::NativeWindowHandle>>> =
            Rc::new(Cell::new(None));
        let opened_native_writer = Rc::clone(&opened_native_slot);
        let placement_metrics = PopupPlacementMetrics {
            vis_w_log,
            vis_h_log,
            sub_w_log,
            sub_h_log,
            sub_gap_log,
            shadow_margin,
            row_top_logical_y,
            use_fixed_dual_slot_canvas,
            main_rect_opt,
            work_area_opt,
            activate_popup,
        };

        let open_task = crate::window_session::open_window(cx, options, move |window, cx| {
            opened_native_writer.set(bind_gpui_popup_window_role(
                &plat_register,
                WindowRole::ContextPopup,
                window,
            ));
            let placement_anchor =
                resolve_external_popup_placement(window, cx, placement_metrics, &exact_card_writer);

            let view = cx.new(|cx| {
                ExternalContextPopupView::new(
                    menu_port,
                    built_menu,
                    placement_anchor,
                    Rc::new(move |act| {
                        let _ = action_tx.send(ShellAction::ContextPopupAction(ctx_token, act));
                        wake_act();
                    }),
                    Rc::new(move |card| {
                        let _ =
                            resize_tx.send(ShellAction::ContextPopupCardResized(ctx_token, card));
                        wake_resize();
                    }),
                    Rc::new(move || {
                        let _ = dismiss_tx.send(ShellAction::ContextPopupDismissed(ctx_token));
                        wake_dis();
                    }),
                    Rc::new(move || {
                        let _ = focus_tx.send(ShellAction::FocusFactsChanged);
                        wake_focus();
                    }),
                    window,
                    cx,
                )
            });
            mount_borderless_window_root(view, 12.0, window, cx)
        });

        cx.spawn(async move |cx| {
            let opened = open_task.await;
            let opened_native = opened_native_slot.get();
            cx.update(|cx| {
                let Some(ctrl) = weak_ctrl.upgrade() else {
                    if let Ok(handle) = opened {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, _| window.remove_window());
                    }
                    if let Some(h) = opened_native {
                        platform
                            .window_focus
                            .unbind_popup_window_role(WindowRole::ContextPopup, Some(h));
                    }
                    return;
                };
                let mut shell = ctrl.borrow_mut();
                if ctx_gen.get() != ctx_token {
                    if let Ok(handle) = opened {
                        let any: AnyWindowHandle = handle.into();
                        let _ = any.update(cx, |_, window, _| window.remove_window());
                    }
                    if let Some(h) = opened_native {
                        platform
                            .window_focus
                            .unbind_popup_window_role(WindowRole::ContextPopup, Some(h));
                    }
                    return;
                }
                shell.context_popup_opening = false;
                if let Ok(handle) = opened {
                    let opened_now = Instant::now();
                    if let Some(h) = opened_native {
                        platform
                            .window_focus
                            .bind_popup_window_role(WindowRole::ContextPopup, h);
                    }
                    shell.context_popup_native_handle = opened_native;
                    if let Some(exact_card) = exact_card_slot.get() {
                        shell.context_hover_tracker.update_menu_card(
                            exact_card,
                            platform.display.cursor_screen_pos(),
                            opened_now,
                        );
                    }
                    shell.context_popup_window = Some((handle.into(), opened_now));
                    shell.mark_focus_dirty();
                } else {
                    if let Some(h) = opened_native {
                        platform
                            .window_focus
                            .unbind_popup_window_role(WindowRole::ContextPopup, Some(h));
                    }
                    shell.close_external_context_menu(cx);
                }
            });
        })
        .detach();
    }
}
