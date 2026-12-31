//! Explicit window input and focus arbitration state machine.
//!
//! Unifies hotkey hold protection (preventing auto-repeat leakage such as `vvvvvv` into the
//! search box when releasing `Alt` before `V`), text-input drag shielding, and DPI-aware
//! borderless window blind-drag thresholding into a deterministic, unit-testable state machine.

/// Minimum logical pointer travel distance in pixels required to promote an armed press into
/// a blind window drag (`6.0px` logical -> `6px` @100%, `9px` @150%, `12px` @200% DPI).
pub const BLIND_DRAG_THRESHOLD_LOGICAL_PX: f32 = 6.0;

/// Squared logical pixel threshold (`6.0^2 = 36.0`) for window-local fallback deltas.
pub const BLIND_DRAG_THRESHOLD_SQ_F32: f32 =
    BLIND_DRAG_THRESHOLD_LOGICAL_PX * BLIND_DRAG_THRESHOLD_LOGICAL_PX;

/// Computes the squared physical pixel travel threshold for a given display `scale_factor`.
pub fn blind_drag_threshold_sq_phys(scale_factor: f32) -> i32 {
    let clamped = if scale_factor.is_finite() {
        scale_factor.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let px = (BLIND_DRAG_THRESHOLD_LOGICAL_PX * clamped).round() as i32;
    px * px
}

/// Extracts the lower-case main trigger key token from a shortcut specification
/// (e.g. `"Alt+V"` -> `Some("v")`, `"Ctrl+Shift+Space"` -> `Some("space")`).
pub fn extract_hotkey_main_key_lower(spec: &str) -> Option<String> {
    let mut main_tok: Option<String> = None;
    for part in spec.split('+') {
        let trimmed = part.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            continue;
        }
        if !is_modifier_key_token(&trimmed) {
            main_tok = Some(trimmed);
        }
    }
    main_tok
}

/// Returns `true` when `token` names a pure modifier key rather than a trigger character/key.
pub fn is_modifier_key_token(token: &str) -> bool {
    matches!(
        token.trim().to_ascii_lowercase().as_str(),
        "alt"
            | "option"
            | "ctrl"
            | "control"
            | "shift"
            | "win"
            | "super"
            | "cmd"
            | "command"
            | "meta"
    )
}

/// Authoritative input/focus arbitration phase projected by [`WindowInputArbiter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowInputPhase {
    /// Normal interactive state: search input may focus and clicks activate items.
    Idle,
    /// Global toggle hotkey main key is still physically held down after panel activation.
    /// Search input focus is strictly blocked and repeat keystrokes for `main_key` are swallowed.
    HotkeyHeld { main_key: String },
    /// Pointer left-button press started inside a text input shield; dragging selects text
    /// and never promotes into window movement.
    TextInputShielded,
    /// Pointer left-button press started on a draggable window surface, below the DPI-scaled threshold.
    BlindDragArmed,
    /// Pointer travel reached the DPI-scaled threshold; the borderless window is actively being
    /// dragged and hover previews, blur collapse, and click activation are suppressed.
    BlindDragging,
}

/// Pointer press origin snapshot decoupled from UI toolkit types.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlindDragOrigin {
    pub window_x: f32,
    pub window_y: f32,
    pub screen_cursor: Option<(i32, i32)>,
    pub visual_origin: Option<(i32, i32)>,
    pub scale_factor: f32,
}

/// Arbitration outcome produced when a keyboard key-down event reaches the panel host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyKeyDecision {
    PassThrough,
    SwallowRepeat,
    ReleasedAndFocusSearch,
}

/// Arbitration outcome produced on pointer movement across the window shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlindDragMoveDecision {
    Idle,
    MoveVisualTo { x: i32, y: i32 },
    StartNativeDrag,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PointerGesture {
    Idle,
    TextInputShielded,
    BlindDragArmed(BlindDragOrigin),
    BlindDragging(BlindDragOrigin),
    NativeDragging,
}

/// Deterministic arbiter coordinating hotkey hold protection, search focus gating,
/// text-input drag shielding, and borderless window blind dragging.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowInputArbiter {
    held_hotkey: Option<String>,
    pointer: PointerGesture,
    last_drag_consumed: bool,
    active_input_promotion_requested: bool,
}

impl Default for WindowInputArbiter {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowInputArbiter {
    pub const fn new() -> Self {
        Self {
            held_hotkey: None,
            pointer: PointerGesture::Idle,
            last_drag_consumed: false,
            active_input_promotion_requested: false,
        }
    }

    pub fn phase(&self) -> WindowInputPhase {
        match self.pointer {
            PointerGesture::BlindDragging(_) | PointerGesture::NativeDragging => {
                WindowInputPhase::BlindDragging
            }
            PointerGesture::TextInputShielded => WindowInputPhase::TextInputShielded,
            PointerGesture::Idle | PointerGesture::BlindDragArmed(_) => {
                if let Some(main_key) = &self.held_hotkey {
                    WindowInputPhase::HotkeyHeld {
                        main_key: main_key.clone(),
                    }
                } else if matches!(self.pointer, PointerGesture::BlindDragArmed(_)) {
                    WindowInputPhase::BlindDragArmed
                } else {
                    WindowInputPhase::Idle
                }
            }
        }
    }

    pub fn allows_search_focus(&self) -> bool {
        self.held_hotkey.is_none()
    }

    pub fn is_hotkey_held(&self) -> bool {
        self.held_hotkey.is_some()
    }

    pub fn is_blind_dragging(&self) -> bool {
        matches!(
            self.pointer,
            PointerGesture::BlindDragging(_) | PointerGesture::NativeDragging
        )
    }

    pub fn was_blind_drag_consumed(&self) -> bool {
        self.last_drag_consumed
    }

    pub fn arm_hotkey_hold(&mut self, hotkey_spec: &str) -> bool {
        if let Some(main_key) = extract_hotkey_main_key_lower(hotkey_spec) {
            self.held_hotkey = Some(main_key);
            true
        } else {
            false
        }
    }

    pub fn on_key_down(&mut self, key: &str) -> HotkeyKeyDecision {
        let Some(guarded) = self.held_hotkey.as_deref() else {
            return HotkeyKeyDecision::PassThrough;
        };
        if key.eq_ignore_ascii_case(guarded) {
            return HotkeyKeyDecision::SwallowRepeat;
        }
        if is_modifier_key_token(key) {
            return HotkeyKeyDecision::PassThrough;
        }
        self.held_hotkey = None;
        if matches!(self.pointer, PointerGesture::TextInputShielded) {
            HotkeyKeyDecision::PassThrough
        } else {
            HotkeyKeyDecision::ReleasedAndFocusSearch
        }
    }

    pub fn on_hotkey_physical_poll(&mut self, main_key_physically_held: bool) -> bool {
        if self.held_hotkey.is_none() || main_key_physically_held {
            return false;
        }
        self.held_hotkey = None;
        !matches!(
            self.pointer,
            PointerGesture::TextInputShielded
                | PointerGesture::BlindDragging(_)
                | PointerGesture::NativeDragging
        )
    }

    pub fn on_text_input_mouse_down(&mut self) {
        self.pointer = PointerGesture::TextInputShielded;
        self.last_drag_consumed = false;
        self.active_input_promotion_requested = true;
    }

    pub fn request_active_input_promotion(&mut self) {
        self.active_input_promotion_requested = true;
    }

    pub fn take_active_input_promotion_request(&mut self) -> bool {
        let requested = self.active_input_promotion_requested;
        self.active_input_promotion_requested = false;
        requested
    }

    pub fn on_interactive_mouse_down(&mut self) {
        self.pointer = PointerGesture::Idle;
        self.last_drag_consumed = false;
    }

    pub fn on_shell_mouse_down(&mut self, origin: BlindDragOrigin) {
        self.pointer = PointerGesture::BlindDragArmed(origin);
        self.last_drag_consumed = false;
    }

    pub fn on_pointer_move(
        &mut self,
        left_button_pressed: bool,
        window_x: f32,
        window_y: f32,
        current_screen_cursor: Option<(i32, i32)>,
    ) -> BlindDragMoveDecision {
        if !left_button_pressed {
            self.pointer = PointerGesture::Idle;
            self.last_drag_consumed = false;
            return BlindDragMoveDecision::Idle;
        }

        let (origin, already_dragging) = match self.pointer {
            PointerGesture::BlindDragArmed(origin) => (origin, false),
            PointerGesture::BlindDragging(origin) => (origin, true),
            PointerGesture::Idle
            | PointerGesture::TextInputShielded
            | PointerGesture::NativeDragging => {
                return BlindDragMoveDecision::Idle;
            }
        };

        if let (Some((start_cx, start_cy)), Some((start_wx, start_wy)), Some((cur_cx, cur_cy))) = (
            origin.screen_cursor,
            origin.visual_origin,
            current_screen_cursor,
        ) {
            let dx = cur_cx - start_cx;
            let dy = cur_cy - start_cy;
            let threshold_sq = blind_drag_threshold_sq_phys(origin.scale_factor);
            let dragging = already_dragging || (dx * dx + dy * dy) >= threshold_sq;
            if dragging {
                self.pointer = PointerGesture::BlindDragging(origin);
                self.last_drag_consumed = true;
                return BlindDragMoveDecision::MoveVisualTo {
                    x: start_wx + dx,
                    y: start_wy + dy,
                };
            }
            return BlindDragMoveDecision::Idle;
        }

        let dx = window_x - origin.window_x;
        let dy = window_y - origin.window_y;
        if dx * dx + dy * dy >= BLIND_DRAG_THRESHOLD_SQ_F32 {
            self.pointer = PointerGesture::NativeDragging;
            self.last_drag_consumed = true;
            return BlindDragMoveDecision::StartNativeDrag;
        }

        BlindDragMoveDecision::Idle
    }

    pub fn on_pointer_up(&mut self) -> bool {
        let was_dragging = matches!(
            self.pointer,
            PointerGesture::BlindDragging(_) | PointerGesture::NativeDragging
        );
        self.pointer = PointerGesture::Idle;
        was_dragging
    }

    pub fn on_window_hidden_or_standby(&mut self) {
        self.held_hotkey = None;
        self.pointer = PointerGesture::Idle;
        self.last_drag_consumed = false;
        self.active_input_promotion_requested = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_hotkey_main_key_ignores_modifiers_and_normalizes_case() {
        assert_eq!(extract_hotkey_main_key_lower("Alt+V").as_deref(), Some("v"));
        assert_eq!(
            extract_hotkey_main_key_lower("Ctrl+Shift+Space").as_deref(),
            Some("space")
        );
        assert_eq!(
            extract_hotkey_main_key_lower("Option+Command+C").as_deref(),
            Some("c")
        );
        assert_eq!(extract_hotkey_main_key_lower("Alt+Ctrl"), None);
        assert_eq!(extract_hotkey_main_key_lower("  "), None);
    }

    #[test]
    fn hotkey_held_blocks_search_focus_and_swallows_repeats_when_alt_released_before_v() {
        let mut arbiter = WindowInputArbiter::new();
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(arbiter.allows_search_focus());

        assert!(arbiter.arm_hotkey_hold("Alt+V"));
        assert_eq!(
            arbiter.phase(),
            WindowInputPhase::HotkeyHeld {
                main_key: "v".to_owned(),
            }
        );
        assert!(!arbiter.allows_search_focus());
        assert!(arbiter.is_hotkey_held());

        assert_eq!(arbiter.on_key_down("alt"), HotkeyKeyDecision::PassThrough);
        assert_eq!(arbiter.on_key_down("v"), HotkeyKeyDecision::SwallowRepeat);
        assert_eq!(arbiter.on_key_down("V"), HotkeyKeyDecision::SwallowRepeat);
        assert!(!arbiter.on_hotkey_physical_poll(true));
        assert!(arbiter.on_hotkey_physical_poll(false));
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(arbiter.allows_search_focus());
    }

    #[test]
    fn blind_drag_threshold_scales_with_dpi_and_consumes_click_only_past_threshold() {
        assert_eq!(blind_drag_threshold_sq_phys(1.0), 36);
        assert_eq!(blind_drag_threshold_sq_phys(1.5), 81);
        assert_eq!(blind_drag_threshold_sq_phys(2.0), 144);

        let mut arbiter = WindowInputArbiter::new();
        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 100.0,
            window_y: 100.0,
            screen_cursor: Some((500, 500)),
            visual_origin: Some((400, 400)),
            scale_factor: 2.0,
        });
        assert_eq!(
            arbiter.on_pointer_move(true, 105.0, 100.0, Some((510, 500))),
            BlindDragMoveDecision::Idle
        );
        assert!(!arbiter.on_pointer_up());
        assert!(!arbiter.was_blind_drag_consumed());

        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 100.0,
            window_y: 100.0,
            screen_cursor: Some((500, 500)),
            visual_origin: Some((400, 400)),
            scale_factor: 2.0,
        });
        assert_eq!(
            arbiter.on_pointer_move(true, 106.0, 100.0, Some((512, 500))),
            BlindDragMoveDecision::MoveVisualTo { x: 412, y: 400 }
        );
        assert!(arbiter.on_pointer_up());
        assert!(arbiter.was_blind_drag_consumed());
        arbiter.on_interactive_mouse_down();
        assert!(!arbiter.was_blind_drag_consumed());
    }

    #[test]
    fn native_drag_arms_only_once_and_finishes_once() {
        let mut arbiter = WindowInputArbiter::new();
        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 0.0,
            window_y: 0.0,
            screen_cursor: None,
            visual_origin: None,
            scale_factor: 1.0,
        });
        assert_eq!(
            arbiter.on_pointer_move(true, 40.0, 20.0, None),
            BlindDragMoveDecision::StartNativeDrag
        );
        assert!(arbiter.is_blind_dragging());
        assert_eq!(
            arbiter.on_pointer_move(true, 50.0, 20.0, None),
            BlindDragMoveDecision::Idle
        );
        assert!(arbiter.on_pointer_up());
        assert!(!arbiter.on_pointer_up());
    }

    #[test]
    fn counterexample_stale_blind_drag_consumed_clears_on_post_release_pointer_move() {
        let mut arbiter = WindowInputArbiter::new();
        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 20.0,
            window_y: 20.0,
            screen_cursor: Some((200, 200)),
            visual_origin: Some((180, 180)),
            scale_factor: 1.0,
        });
        assert_eq!(
            arbiter.on_pointer_move(true, 32.0, 20.0, Some((212, 200))),
            BlindDragMoveDecision::MoveVisualTo { x: 192, y: 180 }
        );
        // Same-frame release keeps `was_blind_drag_consumed()` true so the synthetic click at
        // drag-end is suppressed.
        assert!(arbiter.on_pointer_up());
        assert!(arbiter.was_blind_drag_consumed());

        // Moving the released pointer toward another button or auxiliary popup must clear the
        // stale drag-consumed latch so the next click is never swallowed.
        assert_eq!(
            arbiter.on_pointer_move(false, 48.0, 36.0, Some((228, 216))),
            BlindDragMoveDecision::Idle
        );
        assert!(!arbiter.was_blind_drag_consumed());
    }

    #[test]
    fn property_blind_drag_consumed_never_persists_across_released_hover_or_interactive_press() {
        let mut seed: u64 = 0xCB50_2026_1210_0001;
        let mut arbiter = WindowInputArbiter::new();

        for _ in 0..512 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let action = (seed >> 32) % 6;
            let dx = ((seed >> 16) & 0x1F) as i32;
            let dy = (seed & 0x1F) as i32;

            match action {
                0 => {
                    arbiter.on_shell_mouse_down(BlindDragOrigin {
                        window_x: 10.0,
                        window_y: 10.0,
                        screen_cursor: Some((100, 100)),
                        visual_origin: Some((90, 90)),
                        scale_factor: 1.25,
                    });
                    assert!(!arbiter.was_blind_drag_consumed());
                }
                1 => {
                    let _ = arbiter.on_pointer_move(
                        true,
                        10.0 + dx as f32,
                        10.0 + dy as f32,
                        Some((100 + dx, 100 + dy)),
                    );
                }
                2 => {
                    let _ = arbiter.on_pointer_up();
                }
                3 => {
                    let _ = arbiter.on_pointer_move(
                        false,
                        10.0 + dx as f32,
                        10.0 + dy as f32,
                        Some((100 + dx, 100 + dy)),
                    );
                    assert!(!arbiter.was_blind_drag_consumed());
                    assert!(!arbiter.is_blind_dragging());
                }
                4 => {
                    arbiter.on_interactive_mouse_down();
                    assert!(!arbiter.was_blind_drag_consumed());
                    assert!(!arbiter.is_blind_dragging());
                }
                _ => {
                    arbiter.on_text_input_mouse_down();
                    assert!(!arbiter.was_blind_drag_consumed());
                    assert!(!arbiter.is_blind_dragging());
                }
            }
        }
    }
}
