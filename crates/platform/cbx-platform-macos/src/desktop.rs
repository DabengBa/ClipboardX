//! macOS desktop shell integration (`DesktopBackend`): kernel-backed `flock` single-instance
//! locking, App-Translocation-guarded launch-at-startup synchronization, native status-bar tray
//! controller (left-click panel toggle + zero-GPU native `NSMenu` right-click menu).

use cbx_domain::{NativeTrayLabels, OsKind, PlatformError, TrayAction};
use cbx_platform_shared::{
    DesktopBackend, FileSingleInstanceLock, ShutdownFlushHook, ShutdownFlushSlot,
    ShutdownHookGuard, TrayCallbackDispatchSlot, TrayController, sync_launch_at_startup_for_os,
};
#[cfg(target_os = "macos")]
use cbx_platform_shared::{DesktopCapabilityChangeSink, DesktopCapabilitySubscription};

const MENU_ID_SHOW_OR_HIDE: &str = "cbx.tray.show_or_hide";
const MENU_ID_TOGGLE_PAUSE: &str = "cbx.tray.toggle_pause";
const MENU_ID_IGNORE_NEXT: &str = "cbx.tray.ignore_next";
const MENU_ID_SETTINGS: &str = "cbx.tray.settings";
const MENU_ID_QUIT: &str = "cbx.tray.quit";

/// Maps a native macOS `NSMenu` tray item identifier into a semantic [`TrayAction`].
pub fn map_macos_tray_menu_id(id: &str) -> Option<TrayAction> {
    match id {
        MENU_ID_SHOW_OR_HIDE => Some(TrayAction::ShowOrHide),
        MENU_ID_TOGGLE_PAUSE => Some(TrayAction::TogglePause),
        MENU_ID_IGNORE_NEXT => Some(TrayAction::IgnoreNextCopy),
        MENU_ID_SETTINGS => Some(TrayAction::OpenSettings),
        MENU_ID_QUIT => Some(TrayAction::Quit),
        _ => None,
    }
}

static TRAY_DISPATCH_SLOT: TrayCallbackDispatchSlot = TrayCallbackDispatchSlot::new();
static MACOS_SHUTDOWN_SLOT: ShutdownFlushSlot = ShutdownFlushSlot::new();

#[cfg(target_os = "macos")]
fn run_registered_macos_shutdown_flush() {
    MACOS_SHUTDOWN_SLOT.invoke_lock_free();
}

#[cfg(any(target_os = "macos", test))]
const TRAY_RGBA: &[u8; 44 * 44 * 4] = include_bytes!(concat!(env!("OUT_DIR"), "/tray.rgba"));

struct TraySlotGuard<'a> {
    slot: &'a TrayCallbackDispatchSlot,
    active: bool,
}

impl<'a> TraySlotGuard<'a> {
    fn acquire(slot: &'a TrayCallbackDispatchSlot) -> Result<Self, PlatformError> {
        if slot.ensure_single_dispatcher() {
            Ok(Self { slot, active: true })
        } else {
            Err(PlatformError::tray(
                "system tray controller is already active".to_owned(),
            ))
        }
    }

    #[cfg(target_os = "macos")]
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TraySlotGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.slot.release_dispatcher();
        }
    }
}

#[cfg(target_os = "macos")]
type MacosTrayWakeupSlot =
    std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync + 'static>>>>;

#[cfg(target_os = "macos")]
struct MacosTrayController {
    labels: std::cell::RefCell<NativeTrayLabels>,
    _tray: tray_icon::TrayIcon,
    _menu: tray_icon::menu::Menu,
    item_show: tray_icon::menu::MenuItem,
    item_pause: tray_icon::menu::MenuItem,
    item_ignore_next: tray_icon::menu::MenuItem,
    item_settings: tray_icon::menu::MenuItem,
    item_quit: tray_icon::menu::MenuItem,
    rx: std::sync::Mutex<std::sync::mpsc::Receiver<TrayAction>>,
    wakeup: MacosTrayWakeupSlot,
}

#[cfg(target_os = "macos")]
impl TrayController for MacosTrayController {
    fn poll_action(&self) -> Option<TrayAction> {
        self.rx.lock().ok()?.try_recv().ok()
    }

    fn sync_labels(&self, labels: &NativeTrayLabels) {
        if *self.labels.borrow() == *labels {
            return;
        }
        let previous = self.labels.replace(labels.clone());
        let _pool = crate::ffi::objc::AutoreleasePool::new();
        if previous.show_hide != labels.show_hide {
            self.item_show.set_text(&labels.show_hide);
        }
        if previous.pause_toggle != labels.pause_toggle {
            self.item_pause.set_text(&labels.pause_toggle);
        }
        if previous.ignore_next_copy != labels.ignore_next_copy {
            self.item_ignore_next.set_text(&labels.ignore_next_copy);
        }
        if previous.settings != labels.settings {
            self.item_settings.set_text(&labels.settings);
        }
        if previous.quit != labels.quit {
            self.item_quit.set_text(&labels.quit);
        }
    }

    fn set_wakeup_callback(
        &self,
        callback: std::sync::Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> bool {
        if let Ok(mut slot) = self.wakeup.lock() {
            *slot = Some(callback);
            true
        } else {
            false
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacosTrayController {
    fn drop(&mut self) {
        tray_icon::TrayIconEvent::set_event_handler(None::<fn(tray_icon::TrayIconEvent)>);
        tray_icon::menu::MenuEvent::set_event_handler(None::<fn(tray_icon::menu::MenuEvent)>);
        if let Ok(mut slot) = self.wakeup.lock() {
            *slot = None;
        }
        TRAY_DISPATCH_SLOT.release_dispatcher();
    }
}

/// macOS desktop integration backend implementing [`DesktopBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct MacosDesktopBackend;

impl MacosDesktopBackend {
    pub const fn new() -> Self {
        Self
    }
}

impl DesktopBackend for MacosDesktopBackend {
    #[cfg(target_os = "macos")]
    fn watch_capability_changes(
        &self,
        on_change: DesktopCapabilityChangeSink,
    ) -> Result<Option<DesktopCapabilitySubscription>, PlatformError> {
        crate::ffi::desktop_capabilities::watch(on_change).map(Some)
    }

    fn try_acquire_single_instance(&self) -> Option<Box<dyn Send>> {
        FileSingleInstanceLock::try_acquire_for_os(OsKind::MacOs)
            .ok()
            .flatten()
            .map(|lock| Box::new(lock) as Box<dyn Send>)
    }

    fn try_acquire_single_instance_checked(
        &self,
    ) -> Result<Option<Box<dyn Send>>, cbx_platform_shared::SingleInstanceLockError> {
        FileSingleInstanceLock::acquire_for_os(OsKind::MacOs)
            .map(|lock| lock.map(|guard| Box::new(guard) as Box<dyn Send>))
    }

    fn sync_launch_at_startup(&self, enabled: bool) -> Result<(), PlatformError> {
        sync_launch_at_startup_for_os(OsKind::MacOs, enabled)
    }

    fn register_shutdown_flush(&self, hook: ShutdownFlushHook) -> ShutdownHookGuard {
        #[cfg(target_os = "macos")]
        {
            crate::ffi::vision_sec::install_sigterm_flush_watcher(
                run_registered_macos_shutdown_flush,
            );
        }
        MACOS_SHUTDOWN_SLOT.register(hook)
    }

    #[cfg(target_os = "macos")]
    fn create_tray(
        &self,
        initial_labels: &NativeTrayLabels,
    ) -> Result<Box<dyn TrayController>, PlatformError> {
        use cbx_platform_shared::{TRAY_APP_TITLE, TRAY_ICON_ID};
        use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
        use tray_icon::{TrayIconBuilder, TrayIconEvent};

        let _pool = crate::ffi::objc::AutoreleasePool::new();
        let mut slot_guard = TraySlotGuard::acquire(&TRAY_DISPATCH_SLOT)?;
        while TrayIconEvent::receiver().try_recv().is_ok() {}
        while MenuEvent::receiver().try_recv().is_ok() {}

        let item_show =
            MenuItem::with_id(MENU_ID_SHOW_OR_HIDE, &initial_labels.show_hide, true, None);
        let item_pause = MenuItem::with_id(
            MENU_ID_TOGGLE_PAUSE,
            &initial_labels.pause_toggle,
            true,
            None,
        );
        let item_ignore_next = MenuItem::with_id(
            MENU_ID_IGNORE_NEXT,
            &initial_labels.ignore_next_copy,
            true,
            None,
        );
        let item_settings =
            MenuItem::with_id(MENU_ID_SETTINGS, &initial_labels.settings, true, None);
        let item_quit = MenuItem::with_id(MENU_ID_QUIT, &initial_labels.quit, true, None);
        let sep1 = PredefinedMenuItem::separator();
        let sep2 = PredefinedMenuItem::separator();

        let menu = Menu::new();
        menu.append_items(&[
            &item_show,
            &sep1,
            &item_pause,
            &item_ignore_next,
            &item_settings,
            &sep2,
            &item_quit,
        ])
        .map_err(|err| {
            PlatformError::tray(format!("build native macOS tray menu failed: {err}"))
        })?;

        let tray = TrayIconBuilder::new()
            .with_id(TRAY_ICON_ID)
            .with_menu(Box::new(menu.clone()))
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(true)
            .build()
            .map_err(|err| PlatformError::tray(format!("create tray icon failed: {err}")))?;
        if !crate::ffi::appkit::install_status_template(&tray, TRAY_RGBA) {
            return Err(PlatformError::tray(
                "cannot install status item template".to_owned(),
            ));
        }
        // Setting the tooltip after the image refreshes the tray target's hit area.
        tray.set_tooltip(Some(TRAY_APP_TITLE))
            .map_err(|err| PlatformError::tray(format!("set status item tooltip failed: {err}")))?;

        let (tx, rx) = std::sync::mpsc::channel();
        let wakeup: MacosTrayWakeupSlot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let menu_tx = tx.clone();
        let menu_wakeup = std::sync::Arc::clone(&wakeup);
        MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
            if let Some(action) = map_macos_tray_menu_id(ev.id.0.as_str())
                && menu_tx.send(action).is_ok()
            {
                let cb = menu_wakeup.lock().ok().and_then(|g| g.clone());
                if let Some(cb) = cb {
                    cb();
                }
            }
        }));
        let click_wakeup = std::sync::Arc::clone(&wakeup);
        TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button,
                button_state,
                ..
            } = ev
                && matches!(button_state, tray_icon::MouseButtonState::Up)
                && matches!(button, tray_icon::MouseButton::Left)
                && tx.send(TrayAction::ShowOrHide).is_ok()
            {
                let cb = click_wakeup.lock().ok().and_then(|g| g.clone());
                if let Some(cb) = cb {
                    cb();
                }
            }
        }));

        slot_guard.disarm();
        Ok(Box::new(MacosTrayController {
            labels: std::cell::RefCell::new(initial_labels.clone()),
            _tray: tray,
            _menu: menu,
            item_show,
            item_pause,
            item_ignore_next,
            item_settings,
            item_quit,
            rx: std::sync::Mutex::new(rx),
            wakeup,
        }))
    }

    #[cfg(not(target_os = "macos"))]
    fn create_tray(
        &self,
        _initial_labels: &NativeTrayLabels,
    ) -> Result<Box<dyn TrayController>, PlatformError> {
        let _slot_guard = TraySlotGuard::acquire(&TRAY_DISPATCH_SLOT)?;
        Err(PlatformError::unsupported(
            "macOS desktop tray requires macOS".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_macos_tray_template_is_a_monochrome_mask() -> Result<(), PlatformError> {
        let template = image::load_from_memory(cbx_platform_shared::BRAND_TRAY_TEMPLATE_PNG)
            .map_err(|err| PlatformError::tray(err.to_string()))?
            .into_rgba8();
        assert_eq!(template.as_raw().as_slice(), TRAY_RGBA);
        let (width, height) = template.dimensions();
        assert_eq!((width, height), (44, 44));
        assert_eq!(template.as_raw().len(), (width * height * 4) as usize);

        let mut visible_pixels = 0;
        for (x, y, &image::Rgba([r, g, b, a])) in template.enumerate_pixels() {
            if a == 0 {
                continue;
            }
            assert!(
                x > 0 && x < width - 1 && y > 0 && y < height - 1,
                "border pixel ({x}, {y}) must be transparent"
            );
            assert_eq!((r, g, b), (0, 0, 0), "pixel ({x}, {y}) must be black");
            visible_pixels += 1;
        }
        assert!(
            visible_pixels > 200 && visible_pixels < width * height / 2,
            "unexpected template coverage: {visible_pixels} visible pixels"
        );
        Ok(())
    }

    #[test]
    fn single_consumer_tray_dispatch_slot_enforces_mutual_exclusion() {
        let local_slot = TrayCallbackDispatchSlot::new();
        let g1 = TraySlotGuard::acquire(&local_slot);
        assert!(g1.is_ok());
        assert!(TraySlotGuard::acquire(&local_slot).is_err());
        drop(g1);
        assert!(TraySlotGuard::acquire(&local_slot).is_ok());
    }

    #[test]
    fn shutdown_flush_slot_executes_lock_free_and_unregisters_on_guard_drop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static TEST_SLOT: ShutdownFlushSlot = ShutdownFlushSlot::new();
        let count = Arc::new(AtomicUsize::new(0));
        let count_clone = Arc::clone(&count);
        let guard = TEST_SLOT.register(Arc::new(move || {
            count_clone.fetch_add(1, Ordering::AcqRel);
            let _nested = TEST_SLOT.register(Arc::new(|| {}));
        }));
        TEST_SLOT.invoke_lock_free();
        assert_eq!(count.load(Ordering::Acquire), 1);
        drop(guard);
        TEST_SLOT.invoke_lock_free();
        assert_eq!(count.load(Ordering::Acquire), 1);
    }

    #[test]
    fn macos_native_tray_menu_ids_map_bijectively_to_tray_actions() {
        assert_eq!(
            map_macos_tray_menu_id(MENU_ID_SHOW_OR_HIDE),
            Some(TrayAction::ShowOrHide)
        );
        assert_eq!(
            map_macos_tray_menu_id(MENU_ID_TOGGLE_PAUSE),
            Some(TrayAction::TogglePause)
        );
        assert_eq!(
            map_macos_tray_menu_id(MENU_ID_IGNORE_NEXT),
            Some(TrayAction::IgnoreNextCopy)
        );
        assert_eq!(
            map_macos_tray_menu_id(MENU_ID_SETTINGS),
            Some(TrayAction::OpenSettings)
        );
        assert_eq!(map_macos_tray_menu_id(MENU_ID_QUIT), Some(TrayAction::Quit));
        assert_eq!(map_macos_tray_menu_id("unknown"), None);
    }

    #[test]
    fn macos_app_icon_asset_respects_apple_hig_safe_area_padding() -> Result<(), PlatformError> {
        let icon_bytes = include_bytes!("../../../../assets/brand/app_icon_macos_1024.png");
        let rgba = image::load_from_memory(icon_bytes)
            .map_err(|err| {
                PlatformError::tray(format!("failed to decode macOS app icon PNG: {err}"))
            })?
            .to_rgba8();
        let (width, height) = rgba.dimensions();
        assert_eq!((width, height), (1024, 1024));

        let mut min_x = width;
        let mut min_y = height;
        let mut max_x = 0u32;
        let mut max_y = 0u32;
        let mut opaque_found = false;

        for (x, y, pixel) in rgba.enumerate_pixels() {
            if pixel[3] > 0 {
                opaque_found = true;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }

        assert!(opaque_found, "macOS app icon must contain visible pixels");

        let left_margin = min_x;
        let top_margin = min_y;
        let right_margin = width - 1 - max_x;
        let bottom_margin = height - 1 - max_y;
        assert!(
            left_margin >= 90 && top_margin >= 90 && right_margin >= 90 && bottom_margin >= 90,
            "macOS app icon must keep >= 90px transparent HIG safe-area padding on all sides; got L={left_margin}, T={top_margin}, R={right_margin}, B={bottom_margin}"
        );

        let content_width = max_x - min_x + 1;
        let content_height = max_y - min_y + 1;
        assert!(
            (800..=844).contains(&content_width) && (800..=844).contains(&content_height),
            "macOS app icon foreground span should match the 824x824 Apple HIG grid; got {content_width}x{content_height}"
        );

        let horiz_diff = left_margin.abs_diff(right_margin);
        let vert_diff = top_margin.abs_diff(bottom_margin);
        assert!(
            horiz_diff <= 2 && vert_diff <= 2,
            "macOS app icon foreground must remain centered; horizontal diff={horiz_diff}, vertical diff={vert_diff}"
        );
        Ok(())
    }
}
