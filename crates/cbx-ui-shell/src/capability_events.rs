//! Bridges native capability notifications to the existing shell wakeup path.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cbx_domain::PlatformError;
use cbx_platform_shared::{DesktopCapabilityChangeSink, DesktopCapabilitySubscription};
use gpui_kit::App;

use crate::ShellController;

pub(super) struct CapabilityChangeWatch {
    pending: Arc<AtomicBool>,
    _subscription: DesktopCapabilitySubscription,
}

impl CapabilityChangeWatch {
    pub(super) fn subscribe(
        wake: Arc<dyn Fn() + Send + Sync>,
        subscribe: impl FnOnce(
            DesktopCapabilityChangeSink,
        ) -> Result<Option<DesktopCapabilitySubscription>, PlatformError>,
    ) -> Result<Option<Self>, PlatformError> {
        let pending = Arc::new(AtomicBool::new(false));
        let callback_pending = Arc::downgrade(&pending);
        let subscription = subscribe(Arc::new(move || {
            if let Some(pending) = callback_pending.upgrade()
                && !pending.swap(true, Ordering::AcqRel)
            {
                wake();
            }
        }))?;
        Ok(subscription.map(|subscription| Self {
            pending,
            _subscription: subscription,
        }))
    }

    fn take_pending(&self) -> bool {
        self.pending.swap(false, Ordering::AcqRel)
    }
}

impl ShellController {
    pub(super) fn consume_capability_changes(&self, cx: &mut App) {
        // Clear before probing so a concurrent notification can request a fresh probe.
        let Some(watch) = self.capability_changes.as_ref() else {
            return;
        };
        if !watch.take_pending() {
            return;
        }
        self.ports.sync().notify_sync_recovery();
        if self.is_full_panel_visible(cx)
            && let Some((_, workspace)) = &self.active_window
        {
            workspace.update(cx, |view, cx| {
                view.refresh_visible_settings_capabilities(cx)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::AtomicUsize;

    use cbx_domain::{PlatformCapabilities, SettingsTab};
    use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
    use gpui_kit::{AppContext, TestAppContext, VisualTestContext, px, size};

    use super::*;
    use crate::AppWorkspaceView;
    use crate::headless_decoupled_fakes_support::build_fake_bundles;

    #[cfg_attr(
        not(debug_assertions),
        ignore = "GPUI debug selectors stripped in release"
    )]
    #[gpui_kit::test]
    fn capability_events_coalesce_refresh_skip_hidden_and_release_subscription(
        cx: &mut TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let (fake, _, ports) = build_fake_bundles(Vec::new());
        *fake.capabilities.borrow_mut() = PlatformCapabilities::macos_cocoa(false);
        let workspace_ports = ports.workspace.clone();
        let platform = Arc::clone(&ports.platform);
        let workspace_slot = Rc::new(RefCell::new(None));
        let capture = Rc::clone(&workspace_slot);
        let window = cx.open_window(size(px(820.0), px(580.0)), move |window, cx| {
            let workspace = cx.new(|cx| {
                AppWorkspaceView::new_standalone_with_ports(workspace_ports, platform, window, cx)
            });
            workspace.update(cx, |workspace, cx| {
                workspace.open_settings(Some(SettingsTab::AboutUpdates), window, cx);
            });
            *capture.borrow_mut() = Some(workspace.clone());
            cbx_ui_primitives::BorderlessWindowRoot::new(workspace, window, cx)
        });
        let workspace = workspace_slot.borrow_mut().take().expect("workspace view");
        let controller = cx.update(|cx| ShellController::build_with_ports(ports, cx));
        controller.borrow_mut().active_window = Some((window.into(), workspace));
        let mut view = VisualTestContext::from_window(window.into(), cx);
        let has_hint = |view: &mut VisualTestContext| {
            view.update(|window, cx| {
                let _ = window.draw(cx);
            });
            view.debug_bounds("capability-accessibility-hint").is_some()
        };
        assert!(has_hint(&mut view));

        let wakes = Arc::new(AtomicUsize::new(0));
        let releases = Arc::new(AtomicUsize::new(0));
        let wake_count = Arc::clone(&wakes);
        let release_count = Arc::clone(&releases);
        let mut callback = None;
        controller.borrow_mut().capability_changes = CapabilityChangeWatch::subscribe(
            Arc::new(move || {
                wake_count.fetch_add(1, Ordering::Relaxed);
            }),
            |sink| {
                callback = Some(sink);
                Ok(Some(DesktopCapabilitySubscription::new(move || {
                    release_count.fetch_add(1, Ordering::Relaxed);
                })))
            },
        )
        .expect("capability change subscription");
        let signal = callback.expect("native change callback");

        let count = fake.capability_queries.get();
        *fake.capabilities.borrow_mut() = PlatformCapabilities::macos_cocoa(true);
        for _ in 0..4 {
            signal();
        }
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert_eq!(fake.capability_queries.get(), count);
        cx.update(|cx| controller.borrow_mut().drain_and_reconcile(cx));
        assert_eq!(fake.capability_queries.get(), count + 1);
        assert!(!has_hint(&mut view));

        let count = fake.capability_queries.get();
        *fake.capabilities.borrow_mut() = PlatformCapabilities::macos_cocoa(false);
        controller.borrow_mut().main_window_hidden = true;
        signal();
        cx.update(|cx| controller.borrow_mut().drain_and_reconcile(cx));
        assert_eq!(fake.capability_queries.get(), count);
        controller.borrow_mut().main_window_hidden = false;
        cx.update(|cx| controller.borrow_mut().drain_and_reconcile(cx));
        assert_eq!(fake.capability_queries.get(), count);

        signal();
        assert_eq!(wakes.load(Ordering::Relaxed), 3);
        cx.update(|cx| controller.borrow_mut().drain_and_reconcile(cx));
        assert_eq!(fake.capability_queries.get(), count + 1);
        assert!(has_hint(&mut view));

        drop(controller);
        assert_eq!(releases.load(Ordering::Relaxed), 1);
        signal();
        assert_eq!(wakes.load(Ordering::Relaxed), 3);
    }
}
