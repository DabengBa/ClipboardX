//! OS tray and global-hotkey registration methods of [`AppRuntime`].

use std::sync::Arc;

use cbx_domain::HotkeyCaptureSubscription;
use cbx_domain::{HotkeyEventKind, NativeTrayLabels, TrayAction};
use cbx_platform::{GlobalHotkeySlots, HotkeyRegistrationIssueCallback, HotkeySubscription};

use super::config_persister::push_toast_to_slot;
use super::{AppRuntime, UiEvent, WorkerOwnedHotkeySubscription, trigger_ui_wakeup};

impl AppRuntime {
    fn build_hotkey_issue_callback(&self) -> HotkeyRegistrationIssueCallback {
        Self::hotkey_issue_callback(
            Arc::clone(&self.last_hotkey_issue),
            Arc::clone(&self.ui.pending_toast),
            self.ui.ui_tx.clone(),
            Arc::clone(&self.ui.ui_wakeup),
        )
    }

    pub(super) fn hotkey_issue_callback(
        sink: Arc<std::sync::Mutex<Option<String>>>,
        toast_slot: super::PendingToastSlot,
        ui_tx: std::sync::mpsc::Sender<UiEvent>,
        wakeup: super::UiWakeupSlot,
    ) -> HotkeyRegistrationIssueCallback {
        Arc::new(move |issue| {
            tracing::warn!(
                slot = ?issue.slot,
                shortcut = %issue.shortcut,
                reason = %issue.reason,
                "global hotkey registration reported issue"
            );
            if let Ok(mut guard) = sink.lock() {
                *guard = Some(format!("{}: {}", issue.shortcut, issue.reason));
            }
            if issue.slot == Some(HotkeyEventKind::TogglePanelPressed) {
                let msg = cbx_config::t!(
                    "toast.toggle_hotkey_conflict",
                    shortcut = issue.shortcut.as_str()
                )
                .into_owned();
                push_toast_to_slot(&toast_slot, &ui_tx, &wakeup, msg);
            }
            let _ = ui_tx.send(UiEvent::ConfigUpdated);
            if let Ok(guard) = wakeup.lock()
                && let Some(cb) = guard.as_ref()
            {
                cb();
            }
        })
    }

    /// Returns the most recent asynchronous global hotkey registration diagnostic (e.g. Wayland
    /// Portal cancellation or secondary shortcut conflict), if any.
    pub fn last_hotkey_issue(&self) -> Option<String> {
        self.last_hotkey_issue
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    pub(super) fn register_hotkeys_with_slot(
        &self,
        slots: &GlobalHotkeySlots,
        required_slot: Option<HotkeyEventKind>,
    ) -> Result<Box<dyn HotkeySubscription>, cbx_domain::PlatformError> {
        if let Ok(mut guard) = self.last_hotkey_issue.lock() {
            *guard = None;
        }
        let sub = self.platform.input.register_global_hotkeys(
            slots,
            required_slot,
            self.build_hotkey_issue_callback(),
        )?;
        Self::attach_hotkey_wakeup(sub.as_ref(), Arc::clone(&self.ui.ui_wakeup));
        Ok(sub)
    }

    pub(super) fn attach_hotkey_wakeup(sub: &dyn HotkeySubscription, wakeup: super::UiWakeupSlot) {
        let _ = sub.set_wakeup_callback(Arc::new(move || {
            crate::perf_trace::mark("hotkey_wakeup");
            trigger_ui_wakeup(&wakeup);
        }));
    }

    /// Initializes the tray and any deferred hotkeys **after** GPUI has started its native
    /// application loop (`Application::run`).
    ///
    /// On Wayland sessions backed by `xdg-desktop-portal` (`portal_global_shortcuts == true`),
    /// initial registration runs asynchronously on a background worker thread so interactive
    /// portal permission prompts never block cold-start window rendering.
    pub fn init_desktop_integrations(&self) {
        let cfg = self.snapshot_config();
        if !self.hotkey_sub.lock().is_ok_and(|slot| slot.is_some()) {
            let slots = GlobalHotkeySlots::from_config(&cfg);
            let sub: Option<Box<dyn HotkeySubscription>> = if self.async_portal_hotkey_init {
                if let Ok(mut guard) = self.last_hotkey_issue.lock() {
                    *guard = None;
                }
                let input = Arc::clone(&self.platform.input);
                let issue_cb = self.build_hotkey_issue_callback();
                let ui_tx = self.ui.ui_tx.clone();
                let wakeup = Arc::clone(&self.ui.ui_wakeup);
                let wakeup_on_event = Arc::clone(&self.ui.ui_wakeup);
                let proxy = WorkerOwnedHotkeySubscription::spawn(
                    move || input.register_global_hotkeys(&slots, None, issue_cb),
                    move || {
                        let _ = ui_tx.send(UiEvent::ConfigUpdated);
                        trigger_ui_wakeup(&wakeup);
                    },
                );
                let _ = proxy.set_wakeup_callback(Arc::new(move || {
                    trigger_ui_wakeup(&wakeup_on_event);
                }));
                Some(Box::new(proxy))
            } else {
                match self.register_hotkeys_with_slot(&slots, None) {
                    Ok(sub) => Some(sub),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "global hotkey registration partially unavailable"
                        );
                        None
                    }
                }
            };
            if let Ok(mut guard) = self.hotkey_sub.lock() {
                *guard = sub;
            }
        }

        if cfg.portable.show_tray_icon {
            let _ = self.ensure_tray_created();
        } else {
            self.destroy_tray();
        }

        // Rewrite the launch-at-startup entry so it always names the running executable, also
        // after the install moved or an older layout registered a different binary.
        if cfg.local.launch_at_startup {
            let desktop = Arc::clone(&self.platform.desktop);
            if let Err(err) = super::worker_supervisor::spawn_named_worker(
                "clipboardx-autostart-refresh",
                Box::new(move || {
                    if let Err(err) = desktop.sync_launch_at_startup(true) {
                        tracing::warn!(error = %err, "launch-at-startup entry refresh failed");
                    }
                }),
            ) {
                tracing::warn!(error = %err, "failed to spawn launch-at-startup refresh");
            }
        }
    }

    /// Starts an interactive global hotkey capture session for Settings when supported by the OS.
    pub fn start_hotkey_capture(&self) -> Option<Box<dyn HotkeyCaptureSubscription>> {
        self.platform.input.start_hotkey_capture().ok().flatten()
    }

    /// Returns `true` when the system tray icon is currently registered and active.
    pub fn has_tray(&self) -> bool {
        self.tray.lock().is_ok_and(|g| g.is_some())
    }

    /// Builds a localized snapshot of OS-native tray menu labels matching current pause,
    /// one-shot privacy bypass, and active UI locale state.
    pub fn current_tray_labels(&self) -> NativeTrayLabels {
        let pause_toggle = if self.is_paused() {
            cbx_config::t!("tray.resume").into_owned()
        } else {
            cbx_config::t!("tray.pause_manual").into_owned()
        };
        let ignore_next_copy = if self.is_ignore_next_copy_armed() {
            cbx_config::t!("tray.ignore_next_copy_armed").into_owned()
        } else {
            cbx_config::t!("tray.ignore_next_copy").into_owned()
        };
        NativeTrayLabels {
            show_hide: cbx_config::t!("tray.show_hide").into_owned(),
            pause_toggle,
            ignore_next_copy,
            settings: cbx_config::t!("tray.settings").into_owned(),
            quit: cbx_config::t!("tray.quit").into_owned(),
        }
    }

    /// Synchronizes live OS-native tray menu labels in place when the tray is active.
    pub fn sync_tray_labels(&self) {
        let labels = self.current_tray_labels();
        if let Ok(guard) = self.tray.lock()
            && let Some(tray) = guard.as_ref()
        {
            tray.sync_labels(&labels);
        }
    }

    /// Attempts to create and attach the OS tray icon if not already present.
    pub fn ensure_tray_created(&self) -> bool {
        if self.has_tray() {
            return true;
        }
        let labels = self.current_tray_labels();
        match self.platform.desktop.create_tray(&labels) {
            Ok(svc) => {
                let wakeup = Arc::clone(&self.ui.ui_wakeup);
                let _ = svc.set_wakeup_callback(Arc::new(move || {
                    crate::perf_trace::mark("tray_wakeup");
                    trigger_ui_wakeup(&wakeup);
                }));
                if let Ok(mut guard) = self.tray.lock() {
                    *guard = Some(svc);
                }
                true
            }
            Err(err) => {
                tracing::warn!(error = %err, "system tray initialization failed");
                false
            }
        }
    }

    /// Explicitly removes and drops the OS tray icon when `show_tray_icon` is disabled or on exit.
    pub fn destroy_tray(&self) {
        if let Ok(mut guard) = self.tray.lock() {
            *guard = None;
        }
    }

    pub fn poll_tray_action(&self) -> Option<TrayAction> {
        let guard = self.tray.lock().ok()?;
        guard.as_ref()?.poll_action()
    }
}
