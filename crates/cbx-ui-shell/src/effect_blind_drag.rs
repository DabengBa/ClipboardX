//! Non-reentrant shell pointer bridge forwarding borderless blind-drag gestures into the
//! process-wide `WindowInputArbiter` and coalescing OS window moves via generation tokens.
//!
//! Moved verbatim from `shell/effect_executor.rs`; behavior is unchanged.

use std::cell::Cell;
use std::rc::Rc;

use cbx_domain::{BlindDragMoveDecision, BlindDragOrigin};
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

    pub(crate) fn finishing_rect(&self, rect: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
        let Some((x, y)) = self.pending_origin.take() else {
            return rect;
        };
        (
            x,
            y,
            x.saturating_add(rect.2.saturating_sub(rect.0)),
            y.saturating_add(rect.3.saturating_sub(rect.1)),
        )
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
                        pending.set(None);
                        let _ = global_platform_bundle()
                            .window_frame
                            .move_main_window_visual_to(x, y);
                    }
                })
                .detach();
                true
            }
            BlindDragMoveDecision::StartNativeDrag => {
                self.moved = true;
                if uses_toolkit_window_move_for_blind_drag() {
                    window.start_window_move();
                } else {
                    let (guard_cell, token) = bump_effect_gen(&self.move_gen);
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
    fn final_pending_move_is_consumed_once_even_after_pointer_reset() {
        let mut drag = BlindDragTracker {
            moved: true,
            ..Default::default()
        };
        drag.pending_origin.set(Some((-900, 88)));
        assert!(drag.on_mouse_up());
        assert_eq!(
            drag.finishing_rect((100, 200, 780, 620)),
            (-900, 88, -220, 508)
        );
        assert!(!drag.on_mouse_up());
        assert_eq!(
            drag.finishing_rect((100, 200, 780, 620)),
            (100, 200, 780, 620)
        );
    }
}
