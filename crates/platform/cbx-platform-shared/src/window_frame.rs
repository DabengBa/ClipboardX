//! Pure-safe platform contract for borderless window framing, rounded corners, custom drop shadows,
//! screen-capture exclusion, native move/resize, and zero-tear atomic window transitions.

use std::sync::Arc;

use cbx_domain::{ScreenPoint, ScreenRect, WindowResizeEdge, WindowRole};

use crate::window_identity::NativeWindowHandle;

/// Platform backend contract for main floating panel and pin-sticker native window chrome.
///
/// Compositors without client-driven global placement (such as native Wayland) inherit the
/// honest no-op / `None` / `false` default implementations instead of duplicating stubs.
pub trait WindowFrameBackend: Send + Sync {
    /// A bound resident window may be positioned and activated on the current UI turn
    /// only if native calls cannot synchronously re-enter the toolkit.
    fn can_activate_resident_inline(&self, _handle: NativeWindowHandle) -> bool {
        false
    }

    /// Deterministically binds an explicit `NativeWindowHandle` to `role` (`WindowRole::Main` or
    /// `WindowRole::PinSticker`), applying native borderless chrome and role exclusivity in O(1).
    fn bind_window_role(&self, _role: WindowRole, _handle: NativeWindowHandle) {}

    /// Unbinds `role` (conditionally matching `expected` when provided so delayed teardown of a
    /// superseded window never clears a newer handle).
    fn unbind_window_role(&self, _role: WindowRole, _expected: Option<NativeWindowHandle>) {}

    /// Checks whether a previously recorded native window handle still names a window.
    /// Unknown liveness or a reused live handle must keep the graphics session alive.
    fn is_native_window_alive(&self, _handle: NativeWindowHandle) -> Option<bool> {
        None
    }

    /// Updates the always-on-top z-order of the main floating window without stealing focus.
    fn set_main_window_topmost(&self, _topmost: bool) {}

    /// Shows or hides the resident main window without destroying its backing surface when supported.
    fn set_main_window_visible(&self, _visible: bool) -> bool {
        false
    }

    /// Requests a managed hide, returning a one-shot confirmation for this window.
    /// Drop the confirmation when a newer presentation supersedes the hide.
    fn request_managed_hide(&self) -> Option<Box<dyn FnOnce()>> {
        None
    }

    /// Enables or disables OS-level screen-capture / screen-sharing exclusion on the main window.
    fn set_main_window_capture_protection(&self, _enabled: bool) -> bool {
        false
    }

    /// Raises the main floating window to the visual front and requests foreground activation.
    fn bring_main_window_to_front(&self, _keep_topmost: bool) {}

    /// Shows and raises the main floating window at the visual front without stealing OS
    /// foreground activation (`SW_SHOWNOACTIVATE` + `SWP_NOACTIVATE`).
    fn show_main_window_no_activate(&self, keep_topmost: bool) {
        let _ = self.set_main_window_visible(true);
        self.set_main_window_topmost(keep_topmost);
    }

    /// Shows the main floating panel ready for passive keyboard navigation without activating
    /// the ClipboardX application process (`NonactivatingPanel` key window on macOS; non-activating
    /// `SW_SHOWNOACTIVATE` paired with low-level key routing on Windows).
    fn show_main_window_passive_key(&self, keep_topmost: bool) {
        self.show_main_window_no_activate(keep_topmost);
    }

    /// Controls whether mouse clicks on the main floating window suppress automatic OS foreground
    /// activation (`WM_MOUSEACTIVATE -> MA_NOACTIVATE`) so transient external popups stay open.
    fn set_main_window_no_activate_click(&self, _enabled: bool) {}

    /// Configures custom transparent shadow margins and rounded-corner hit-test pass-through.
    fn configure_custom_shadow_window(&self, _phys_shadow_margin: i32, _phys_corner_radius: i32) {}

    /// Supplies the active main window's toolkit scale for physical native resize hints.
    fn set_main_window_visual_scale(&self, _scale: f32) {}

    /// Updates the stage-aware minimum logical visual dimensions `(min_logical_w, min_logical_h)`
    /// enforced by the OS native resize loop (`WM_GETMINMAXINFO` / `NSWindow.contentMinSize`).
    fn set_main_window_min_visual_size(&self, min_logical_w: f32, min_logical_h: f32) {
        crate::global_window_chrome()
            .set_main_min_visual_size_logical(min_logical_w, min_logical_h);
    }

    /// Updates the stage-aware maximum logical visual dimensions `(max_logical_w, max_logical_h)`
    /// enforced during interactive borderless resizing.
    fn set_main_window_max_visual_size(&self, max_logical_w: f32, max_logical_h: f32) {
        crate::global_window_chrome()
            .set_main_max_visual_size_logical(max_logical_w, max_logical_h);
    }

    /// Initiates an OS-native borderless window drag on the currently active window.
    fn begin_native_window_drag(&self) {}

    /// Initiates an OS-native borderless window resize from the specified edge or corner.
    fn begin_native_window_resize(&self, _edge: WindowResizeEdge) {}

    /// Returns the physical screen visual rect `(l, t, r, b)` of the main floating window.
    fn main_window_visual_rect(&self) -> Option<ScreenRect> {
        None
    }

    /// Returns the physical screen visual top-left origin `(x, y)` of the main floating window.
    fn main_window_visual_origin(&self) -> Option<ScreenPoint> {
        self.main_window_visual_rect().map(|(l, t, _, _)| (l, t))
    }

    /// Moves the main floating window's visual top-left corner directly to `(phys_visual_x, phys_visual_y)`.
    fn move_main_window_visual_to(&self, _phys_visual_x: i32, _phys_visual_y: i32) -> bool {
        false
    }

    /// Atomically applies exact physical visual bounds and optional topmost state without stealing focus.
    fn apply_main_window_visual_bounds(
        &self,
        _phys_vis_x: i32,
        _phys_vis_y: i32,
        _phys_vis_w: i32,
        _phys_vis_h: i32,
        _topmost: Option<bool>,
    ) -> bool {
        false
    }

    /// Predicts the settled clamped visual origin for a resize without mutating the native window.
    fn predict_clamped_visual_origin(
        &self,
        _phys_visual_width: i32,
        _phys_visual_height: i32,
        _preferred_visual_origin: Option<ScreenPoint>,
        _phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        None
    }

    /// Atomically resizes the main floating window while clamping its visual box inside the monitor work area.
    fn resize_main_window_clamped(
        &self,
        _phys_visual_width: i32,
        _phys_visual_height: i32,
        _preferred_visual_origin: Option<ScreenPoint>,
        _phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        None
    }

    /// Forces an immediate synchronous paint of the main window when supported by the OS.
    fn flush_main_window_paint(&self) {}

    /// Returns the identity of the acquired transition, or none when no curtain is active.
    fn begin_atomic_window_transition(
        &self,
        _phys_vis_x: i32,
        _phys_vis_y: i32,
        _phys_vis_w: i32,
        _phys_vis_h: i32,
        _flush_before_capture: bool,
    ) -> Option<u64> {
        None
    }

    /// Finishes a successfully acquired transition.
    fn finish_atomic_window_transition(&self, _token: u64, _wait_vsync: bool) {}
}

/// RAII guard guaranteeing that an active atomic window transition always uncloaks on drop.
pub struct AtomicWindowTransitionGuard {
    backend: Arc<dyn WindowFrameBackend>,
    token: Option<u64>,
}

impl AtomicWindowTransitionGuard {
    pub fn enter(
        backend: Arc<dyn WindowFrameBackend>,
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        flush_before_capture: bool,
    ) -> Self {
        let token = backend.begin_atomic_window_transition(
            phys_vis_x,
            phys_vis_y,
            phys_vis_w,
            phys_vis_h,
            flush_before_capture,
        );
        Self { backend, token }
    }

    pub const fn is_active(&self) -> bool {
        self.token.is_some()
    }

    pub fn finish_after_paint(mut self) {
        if let Some(token) = self.token.take() {
            self.backend.finish_atomic_window_transition(token, true);
        }
    }
}

impl Drop for AtomicWindowTransitionGuard {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            self.backend.finish_atomic_window_transition(token, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct MockFrame {
        finish_vsync: AtomicUsize,
        finish_drop: AtomicUsize,
    }

    impl WindowFrameBackend for MockFrame {
        fn begin_atomic_window_transition(
            &self,
            _: i32,
            _: i32,
            _: i32,
            _: i32,
            _: bool,
        ) -> Option<u64> {
            Some(7)
        }
        fn finish_atomic_window_transition(&self, token: u64, wait_vsync: bool) {
            assert_eq!(token, 7);
            if wait_vsync {
                self.finish_vsync.fetch_add(1, Ordering::AcqRel);
            } else {
                self.finish_drop.fetch_add(1, Ordering::AcqRel);
            }
        }
        fn main_window_visual_rect(&self) -> Option<ScreenRect> {
            Some((10, 20, 310, 420))
        }
    }

    #[test]
    fn unsupported_transition_never_finishes() {
        struct Unsupported;
        impl WindowFrameBackend for Unsupported {
            fn finish_atomic_window_transition(&self, _: u64, _: bool) {
                panic!("inactive transition must not be released");
            }
        }
        if let Some(handle) = NativeWindowHandle::from_x11_window(1) {
            assert!(!Unsupported.can_activate_resident_inline(handle));
        }
        let guard = AtomicWindowTransitionGuard::enter(Arc::new(Unsupported), 0, 0, 10, 10, false);
        assert!(!guard.is_active());
        guard.finish_after_paint();
        drop(AtomicWindowTransitionGuard::enter(
            Arc::new(Unsupported),
            0,
            0,
            10,
            10,
            false,
        ));
    }

    #[test]
    fn atomic_transition_guard_uncloaks_once_on_finish_or_drop() {
        let mock = Arc::new(MockFrame {
            finish_vsync: AtomicUsize::new(0),
            finish_drop: AtomicUsize::new(0),
        });
        let dyn_frame: Arc<dyn WindowFrameBackend> = mock.clone();
        assert_eq!(dyn_frame.main_window_visual_origin(), Some((10, 20)));

        let g1 = AtomicWindowTransitionGuard::enter(dyn_frame.clone(), 0, 0, 100, 100, true);
        assert!(g1.is_active());
        g1.finish_after_paint();
        assert_eq!(mock.finish_vsync.load(Ordering::Acquire), 1);
        assert_eq!(mock.finish_drop.load(Ordering::Acquire), 0);

        let g2 = AtomicWindowTransitionGuard::enter(dyn_frame, 0, 0, 100, 100, false);
        drop(g2);
        assert_eq!(mock.finish_drop.load(Ordering::Acquire), 1);
    }
}
