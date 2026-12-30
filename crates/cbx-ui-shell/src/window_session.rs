//! Coordinates the platform graphics session with production window creation and retirement.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use cbx_platform_shared::{NativeWindowHandle, WindowFrameBackend};
use cbx_ui_core::platform_bridge::extract_native_window_handle;
use gpui_kit::{
    App, AsyncApp, Entity, Global, GraphicalEnvironment, Render, Subscription, Task, Window,
    WindowHandle, WindowId, WindowOptions, WindowingRequest,
};

// Allow slow native destruction without polling during normal standby.
const NATIVE_CLOSE_RETRY_MS: [u64; 10] = [0, 16, 34, 50, 150, 250, 500, 1000, 3000, 5000];

#[derive(Clone, Copy)]
struct TrackedWindow {
    native: NativeWindowHandle,
    closed: bool,
}

#[derive(Default)]
struct WindowLifecycle {
    openings: usize,
    generation: u64,
    scheduled: Option<u64>,
    windows: HashMap<WindowId, TrackedWindow>,
    unknown_native_window: bool,
}

impl WindowLifecycle {
    fn begin_open(&mut self) {
        self.openings += 1;
        self.generation = self.generation.wrapping_add(1);
    }

    fn finish_open(&mut self) {
        self.openings -= 1;
    }

    fn track(&mut self, id: WindowId, native: Option<NativeWindowHandle>) {
        if let Some(native) = native {
            self.windows.insert(
                id,
                TrackedWindow {
                    native,
                    closed: false,
                },
            );
        } else {
            self.unknown_native_window = true;
        }
    }

    fn close(&mut self, id: WindowId) {
        if let Some(window) = self.windows.get_mut(&id)
            && !window.closed
        {
            window.closed = true;
            // A later close needs its own full observation interval.
            self.generation = self.generation.wrapping_add(1);
        }
    }

    fn forget_native_exits(&mut self, is_alive: impl Fn(NativeWindowHandle) -> Option<bool>) {
        self.windows.retain(|_, window| {
            if !window.closed {
                return true;
            }
            is_alive(window.native) != Some(false)
        });
    }

    fn schedule(&mut self, has_gpui_windows: bool) -> Option<u64> {
        if self.scheduled == Some(self.generation)
            || (!self.has_pending_native_exits()
                && !self.can_detach(self.generation, has_gpui_windows))
        {
            return None;
        }
        self.scheduled = Some(self.generation);
        self.scheduled
    }

    fn has_pending_native_exits(&self) -> bool {
        self.windows.values().any(|window| window.closed)
    }

    fn can_detach(&self, generation: u64, has_gpui_windows: bool) -> bool {
        self.generation == generation
            && self.openings == 0
            && self.windows.is_empty()
            && !self.unknown_native_window
            && !has_gpui_windows
    }
}

struct WindowSession {
    active: Cell<bool>,
    lifecycle: RefCell<WindowLifecycle>,
    frame: Arc<dyn WindowFrameBackend>,
}

struct WindowSessionGlobal {
    session: Rc<WindowSession>,
    _closed: Subscription,
}

impl Global for WindowSessionGlobal {}

impl Drop for WindowSessionGlobal {
    fn drop(&mut self) {
        self.session.active.set(false);
    }
}

/// Installs monitoring before the first production window is requested.
pub(crate) fn manage_windowless_session(cx: &mut App, frame: Arc<dyn WindowFrameBackend>) {
    if cx.try_global::<WindowSessionGlobal>().is_some() {
        return;
    }
    let session = Rc::new(WindowSession {
        active: Cell::new(true),
        lifecycle: RefCell::default(),
        frame,
    });
    let weak = Rc::downgrade(&session);
    let closed = cx.on_window_closed(move |cx, id| {
        if let Some(session) = weak.upgrade() {
            session.lifecycle.borrow_mut().close(id);
            schedule_retirement(cx, &session);
        }
    });
    cx.set_global(WindowSessionGlobal {
        session,
        _closed: closed,
    });
}

struct Opening {
    session: Rc<WindowSession>,
    cx: AsyncApp,
}

impl Drop for Opening {
    fn drop(&mut self) {
        self.session.lifecycle.borrow_mut().finish_open();
        let session = Rc::downgrade(&self.session);
        self.cx
            .spawn(async move |cx| {
                if let Some(session) = session.upgrade().filter(|session| session.active.get()) {
                    cx.update(|cx| schedule_retirement(cx, &session));
                }
            })
            .detach();
    }
}

#[cfg(test)]
pub(crate) struct RejectNextOpen;

#[cfg(test)]
impl Global for RejectNextOpen {}

/// Opens a production window after its platform graphics session is ready.
pub(crate) fn open_window<V: 'static + Render>(
    cx: &mut App,
    options: WindowOptions,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
) -> Task<gpui_kit::Result<WindowHandle<V>>> {
    #[cfg(test)]
    if cx.has_global::<RejectNextOpen>() {
        cx.remove_global::<RejectNextOpen>();
        return Task::ready(Err(
            std::io::Error::other("synthetic window rejection").into()
        ));
    }
    let Some(global) = cx.try_global::<WindowSessionGlobal>() else {
        return enqueue_window(cx, None, options, build);
    };
    let session = Rc::clone(&global.session);
    session.lifecycle.borrow_mut().begin_open();
    let permit = Opening {
        session: Rc::clone(&session),
        cx: cx.to_async(),
    };
    if cx.graphical_environment().is_some() {
        let pending = enqueue_window(cx, Some(Rc::clone(&session)), options, build);
        return cx.spawn(async move |_| finish_open(permit, pending).await);
    }

    cx.spawn(async move |cx| {
        if let Some(attach) = cx.update(|cx| {
            cx.graphical_environment().is_none().then(|| {
                cx.request_windowing(WindowingRequest::Windowed(GraphicalEnvironment::detect()))
            })
        }) {
            attach.await?;
            cbx_host::perf_trace::mark("window_session_attached");
        }
        let pending = cx.update(|cx| enqueue_window(cx, Some(session), options, build));
        finish_open(permit, pending).await
    })
}

fn enqueue_window<V: 'static + Render>(
    cx: &mut App,
    session: Option<Rc<WindowSession>>,
    options: WindowOptions,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
) -> Task<gpui_kit::Result<WindowHandle<V>>> {
    cx.open_window(options, move |window, cx| {
        // Let the native window receive focus before font discovery blocks the first view.
        struct ComponentsReady;
        impl Global for ComponentsReady {}
        if !cx.has_global::<ComponentsReady>() {
            cbx_ui_primitives::ensure_embedded_fonts_registered(cx);
            cbx_ui_primitives::init_gpui_kit_with_fonts(cx);
            cx.set_global(ComponentsReady);
        }
        if let Some(session) = session {
            session.lifecycle.borrow_mut().track(
                window.window_handle().window_id(),
                extract_native_window_handle(window),
            );
        }
        build(window, cx)
    })
}

async fn finish_open<V: 'static>(
    permit: Opening,
    pending: Task<gpui_kit::Result<WindowHandle<V>>>,
) -> gpui_kit::Result<WindowHandle<V>> {
    let opened = pending.await;
    if opened.is_err() {
        // A failed platform open can create an HWND before invoking the root builder.
        permit.session.lifecycle.borrow_mut().unknown_native_window = true;
    }
    opened
}

enum RetireCheck {
    Retry,
    Complete,
    Detach(Task<gpui_kit::Result<()>>),
}

fn schedule_retirement(cx: &App, session: &Rc<WindowSession>) {
    let Some(generation) = session
        .lifecycle
        .borrow_mut()
        .schedule(!cx.windows().is_empty())
    else {
        return;
    };
    let session = Rc::downgrade(session);
    cx.spawn(async move |cx| {
        for delay in NATIVE_CLOSE_RETRY_MS {
            if delay != 0 {
                cx.background_executor()
                    .timer(Duration::from_millis(delay))
                    .await;
            }
            let Some(active) = session.upgrade().filter(|session| session.active.get()) else {
                return;
            };
            let check = cx.update(|cx| {
                let mut lifecycle = active.lifecycle.borrow_mut();
                if lifecycle.generation != generation || lifecycle.scheduled != Some(generation) {
                    return RetireCheck::Complete;
                }
                lifecycle.forget_native_exits(|native| active.frame.is_native_window_alive(native));
                if lifecycle.has_pending_native_exits() {
                    return RetireCheck::Retry;
                }
                let detach = lifecycle.can_detach(generation, !cx.windows().is_empty());
                drop(lifecycle);
                if detach && cx.graphical_environment().is_some() {
                    RetireCheck::Detach(cx.request_windowing(WindowingRequest::Headless))
                } else {
                    RetireCheck::Complete
                }
            });
            drop(active);
            match check {
                RetireCheck::Retry => continue,
                RetireCheck::Complete => break,
                RetireCheck::Detach(detach) => {
                    match detach.await {
                        Ok(()) => cbx_host::perf_trace::mark("window_session_detached"),
                        Err(error) => {
                            tracing::warn!(%error, "could not release the window graphics session");
                        }
                    }
                    break;
                }
            }
        }
        let Some(session) = session.upgrade() else {
            return;
        };
        let mut lifecycle = session.lifecycle.borrow_mut();
        if lifecycle.scheduled == Some(generation) {
            lifecycle.scheduled = None;
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native(id: u64) -> NativeWindowHandle {
        NativeWindowHandle::from_win32_isize(id as isize).expect("nonzero HWND fixture")
    }

    #[test]
    fn constant_main_window_does_not_accumulate_closed_popup_records() {
        let main = WindowId::from(1);
        let mut lifecycle = WindowLifecycle::default();
        lifecycle.track(main, Some(native(1)));
        for id in 2..132 {
            let popup = WindowId::from(id);
            lifecycle.begin_open();
            lifecycle.track(popup, Some(native(id)));
            lifecycle.finish_open();
            lifecycle.close(popup);
            let sweep = lifecycle
                .schedule(true)
                .expect("sweep with visible main window");
            lifecycle.forget_native_exits(|_| Some(false));
            assert_eq!(lifecycle.windows.len(), 1);
            assert!(lifecycle.windows.contains_key(&main));
            assert!(!lifecycle.can_detach(sweep, true));
        }
    }

    #[test]
    fn delayed_native_exit_requires_positive_confirmation() {
        let mut lifecycle = WindowLifecycle::default();
        let closing = WindowId::from(1);
        let known = native(1);
        lifecycle.track(closing, Some(known));
        lifecycle.close(closing);
        let sweep = lifecycle.schedule(false).expect("closing-window sweep");
        let mut elapsed = 0;
        for delay in NATIVE_CLOSE_RETRY_MS {
            elapsed += delay;
            lifecycle.forget_native_exits(|_| Some(elapsed < 1500));
            if elapsed >= 1500 {
                break;
            }
            assert!(!lifecycle.can_detach(sweep, false));
        }
        assert!(lifecycle.can_detach(sweep, false));

        lifecycle.track(WindowId::from(2), None);
        assert!(lifecycle.unknown_native_window);
        assert!(!lifecycle.can_detach(sweep, false));
    }

    #[test]
    fn a_later_close_gets_a_fresh_sweep_and_transient_unknowns_are_rechecked() {
        let mut lifecycle = WindowLifecycle::default();
        let first = WindowId::from(1);
        let second = WindowId::from(3);
        lifecycle.track(first, Some(native(1)));
        lifecycle.track(second, Some(native(3)));
        lifecycle.close(first);
        let old = lifecycle.schedule(true).expect("first close");
        lifecycle.forget_native_exits(|_| Some(true));
        lifecycle.close(second);
        let latest = lifecycle.schedule(false).expect("second close");
        assert_ne!(old, latest);
        lifecycle.close(second);
        assert_eq!(lifecycle.generation, latest);
        assert!(lifecycle.schedule(false).is_none());
        lifecycle.forget_native_exits(|handle| (handle == native(1)).then_some(false));
        assert_eq!(lifecycle.windows.len(), 1);
        assert!(!lifecycle.can_detach(latest, false));
        lifecycle.forget_native_exits(|_| None);
        assert!(!lifecycle.can_detach(latest, false));
        lifecycle.forget_native_exits(|_| Some(false));
        assert!(!lifecycle.can_detach(old, false));
        assert!(lifecycle.can_detach(latest, false));
    }

    #[test]
    fn new_and_concurrent_opens_invalidate_old_retirement() {
        let mut lifecycle = WindowLifecycle::default();
        let old = lifecycle.schedule(false).expect("initial retirement");
        lifecycle.begin_open();
        lifecycle.begin_open();
        assert!(!lifecycle.can_detach(old, false));
        lifecycle.finish_open();
        assert!(lifecycle.schedule(false).is_none());
        lifecycle.finish_open();
        let next = lifecycle
            .schedule(false)
            .expect("retirement after cancellation");
        assert_ne!(old, next);
        assert!(lifecycle.can_detach(next, false));
    }
}
