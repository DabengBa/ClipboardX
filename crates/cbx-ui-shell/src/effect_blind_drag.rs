//! Non-reentrant shell pointer bridge forwarding borderless blind-drag gestures into the
//! process-wide `WindowInputArbiter` and coalescing OS window moves via generation tokens.
//!
//! Moved verbatim from `shell/effect_executor.rs`; behavior is unchanged.

use std::cell::Cell;
use std::rc::Rc;

use cbx_domain::{BlindDragMoveDecision, BlindDragOrigin};
use cbx_platform::PlatformBundle;
use cbx_shell_fsm::ScreenRect;
use cbx_ui_primitives::{
    arm_shell_blind_drag, evaluate_shell_blind_drag_move, finish_shell_blind_drag,
};
use gpui_kit::{App, MouseButton, MouseMoveEvent, Pixels, Point, Window};

use cbx_ui_core::platform_bridge::{
    global_platform_bundle, uses_toolkit_window_move_for_blind_drag,
};

use super::bump_effect_gen;

/// Non-reentrant shell pointer bridge forwarding borderless blind-drag gestures into the
/// process-wide `WindowInputArbiter` and coalescing OS window moves via generation tokens.
#[derive(Clone, Default)]
pub(crate) struct BlindDragTracker {
    move_gen: Rc<Cell<u64>>,
    pending_origin: Rc<Cell<Option<(i32, i32)>>>,
    moved: bool,
}

impl BlindDragTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn move_gen(&self) -> &Rc<Cell<u64>> {
        &self.move_gen
    }

    pub(crate) fn supersede_move(&self) -> (Rc<Cell<u64>>, u64) {
        self.pending_origin.set(None);
        bump_effect_gen(self.move_gen())
    }

    pub(crate) fn on_mouse_down(&mut self, position: Point<Pixels>, scale_factor: f32) {
        let platform = global_platform_bundle();
        arm_shell_blind_drag(BlindDragOrigin {
            window_x: f32::from(position.x),
            window_y: f32::from(position.y),
            screen_cursor: platform.display.cursor_screen_pos(),
            visual_origin: platform.window_frame.main_window_visual_origin(),
            scale_factor,
        });
    }

    /// Completes the current pointer press/drag cycle and returns `true` if the window moved.
    pub(crate) fn on_mouse_up(&mut self) -> bool {
        finish_shell_blind_drag() | std::mem::take(&mut self.moved)
    }

    pub(crate) fn has_moved(&self) -> bool {
        self.moved
    }

    // Release and collapse can both run before the deferred native move. Neither owns it.
    fn projected_rect(&self, rect: ScreenRect) -> ScreenRect {
        let Some((x, y)) = self.pending_origin.get() else {
            return rect;
        };
        ScreenRect::new(
            x,
            y,
            x.saturating_add(rect.width()),
            y.saturating_add(rect.height()),
        )
    }

    pub(crate) fn visual_geometry(
        &self,
        platform: &PlatformBundle,
    ) -> Option<(ScreenRect, Option<ScreenRect>)> {
        let native = ScreenRect::from_tuple(platform.window_frame.main_window_visual_rect()?);
        let rect = self.projected_rect(native);
        let display = &platform.display;
        let work = if rect != native {
            display.monitor_work_area_at(rect.center_x(), rect.center_y())
        } else {
            None
        }
        .or_else(|| display.main_window_monitor_work_area());
        Some((rect, work.map(ScreenRect::from_tuple)))
    }

    pub(crate) fn on_mouse_move(
        &mut self,
        ev: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let left_pressed = ev.pressed_button == Some(MouseButton::Left);
        let screen_cursor = global_platform_bundle().display.cursor_screen_pos();
        let decision = evaluate_shell_blind_drag_move(
            left_pressed,
            f32::from(ev.position.x),
            f32::from(ev.position.y),
            screen_cursor,
        );
        match decision {
            BlindDragMoveDecision::Idle => false,
            BlindDragMoveDecision::MoveVisualTo { x, y } => {
                self.moved = true;
                let pending = Rc::clone(&self.pending_origin);
                pending.set(Some((x, y)));
                let (guard_cell, token) = bump_effect_gen(&self.move_gen);
                cx.spawn(async move |_| {
                    if guard_cell.get() == token {
                        let _ = global_platform_bundle()
                            .window_frame
                            .move_main_window_visual_to(x, y);
                        if guard_cell.get() == token {
                            pending.set(None);
                        }
                    }
                })
                .detach();
                true
            }
            BlindDragMoveDecision::StartNativeDrag => {
                self.moved = true;
                let (guard_cell, token) = self.supersede_move();
                if uses_toolkit_window_move_for_blind_drag() {
                    window.start_window_move();
                } else {
                    cx.spawn(async move |_| {
                        if guard_cell.get() == token {
                            global_platform_bundle()
                                .window_frame
                                .begin_native_window_drag();
                        }
                    })
                    .detach();
                }
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immediate_collapse_uses_the_same_final_drag_as_persistence() {
        use cbx_domain::{AppConfig, WindowPopupPosition};
        use cbx_shell_fsm::{CapsulePlacement, DockEdge, placement::remembered_capsule};

        let stale = ScreenRect::new(1330, 582, 2450, 1253);
        let mut drag = BlindDragTracker {
            moved: true,
            ..Default::default()
        };
        drag.pending_origin.set(Some((197, 88)));
        assert!(drag.on_mouse_up());
        let saved = drag.projected_rect(stale);
        let mut cfg = AppConfig::default();
        cfg.portable.popup_position = WindowPopupPosition::RememberLast;
        cfg.window.remembered_window_origin = Some((saved.left, saved.top));

        let panel = drag.projected_rect(stale);
        let work = ScreenRect::new(0, 0, 2560, 1540);
        assert!(matches!(
            remembered_capsule(&cfg, work, 1.5, Some(panel)),
            Some(CapsulePlacement::Docked {
                edge: DockEdge::Top,
                ..
            })
        ));
        assert_eq!(panel.to_tuple(), (197, 88, 1317, 759));
    }

    #[test]
    fn replacing_a_move_invalidates_its_token_and_pending_origin_after_pointer_reset() {
        let mut drag = BlindDragTracker {
            moved: true,
            ..Default::default()
        };
        let (generation, token) = bump_effect_gen(drag.move_gen());
        drag.pending_origin.set(Some((-900, 88)));
        assert!(drag.on_mouse_up());
        assert_eq!(
            drag.projected_rect(ScreenRect::new(100, 200, 780, 620)),
            ScreenRect::new(-900, 88, -220, 508)
        );
        assert!(!drag.on_mouse_up());
        drag.supersede_move();
        assert_ne!(generation.get(), token);
        assert_eq!(
            drag.projected_rect(ScreenRect::new(100, 200, 780, 620)),
            ScreenRect::new(100, 200, 780, 620)
        );
    }
}
