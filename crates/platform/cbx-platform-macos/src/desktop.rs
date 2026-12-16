//! macOS desktop shell integration (`DesktopBackend`): kernel-backed `flock` single-instance
//! locking, App-Translocation-guarded launch-at-startup synchronization, native status-bar tray
//! controller (left-click panel toggle + zero-GPU native `NSMenu` right-click menu), lightweight
//! accessory daemon event loop pumping, and native zero-Metal standby mini-capsule hosting.

use std::time::Duration;

use cbx_model::{NativeTrayLabels, OsKind, PlatformError, TrayAction};
use cbx_platform_shared::{
    BRAND_TRAY_TEMPLATE_PNG, DesktopBackend, FileSingleInstanceLock, NativeCapsuleController,
    ShutdownFlushHook, ShutdownFlushSlot, ShutdownHookGuard, TrayCallbackDispatchSlot,
    TrayController, sync_launch_at_startup_for_os,
};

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

fn decode_tray_template() -> Result<image::RgbaImage, PlatformError> {
    image::load_from_memory(BRAND_TRAY_TEMPLATE_PNG)
        .map(image::DynamicImage::into_rgba8)
        .map_err(|err| {
            PlatformError::Tray(format!("decode macOS tray template icon failed: {err}"))
        })
}

struct TraySlotGuard<'a> {
    slot: &'a TrayCallbackDispatchSlot,
    active: bool,
}

impl<'a> TraySlotGuard<'a> {
    fn acquire(slot: &'a TrayCallbackDispatchSlot) -> Result<Self, PlatformError> {
        if slot.ensure_single_dispatcher() {
            Ok(Self { slot, active: true })
        } else {
            Err(PlatformError::Tray(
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
struct MacosTrayController {
    _tray: tray_icon::TrayIcon,
    _menu: tray_icon::menu::Menu,
    item_show: tray_icon::menu::MenuItem,
    item_pause: tray_icon::menu::MenuItem,
    item_ignore_next: tray_icon::menu::MenuItem,
    item_settings: tray_icon::menu::MenuItem,
    item_quit: tray_icon::menu::MenuItem,
}

#[cfg(target_os = "macos")]
impl TrayController for MacosTrayController {
    fn poll_action(&self) -> Option<TrayAction> {
        use tray_icon::menu::MenuEvent;
        use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if let Some(action) = map_macos_tray_menu_id(ev.id.0.as_str()) {
                return Some(action);
            }
        }

        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button,
                button_state,
                ..
            } = ev
                && matches!(button_state, MouseButtonState::Up)
                && matches!(button, MouseButton::Left)
            {
                return Some(TrayAction::ShowOrHide);
            }
        }
        None
    }

    fn sync_labels(&self, labels: &NativeTrayLabels) {
        self.item_show.set_text(&labels.show_hide);
        self.item_pause.set_text(&labels.pause_toggle);
        self.item_ignore_next.set_text(&labels.ignore_next_copy);
        self.item_settings.set_text(&labels.settings);
        self.item_quit.set_text(&labels.quit);
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacosTrayController {
    fn drop(&mut self) {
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
    fn try_acquire_single_instance(&self) -> Option<Box<dyn Send>> {
        FileSingleInstanceLock::try_acquire_default().map(|lock| Box::new(lock) as Box<dyn Send>)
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
            crate::ffi::daemon_host::set_daemon_terminate_callback(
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
        use tray_icon::{Icon, TrayIconBuilder, TrayIconEvent};

        let mut slot_guard = TraySlotGuard::acquire(&TRAY_DISPATCH_SLOT)?;
        while TrayIconEvent::receiver().try_recv().is_ok() {}
        while MenuEvent::receiver().try_recv().is_ok() {}

        let template = decode_tray_template()?;
        let (width, height) = template.dimensions();
        let icon = Icon::from_rgba(template.into_raw(), width, height)
            .map_err(|err| PlatformError::Tray(format!("build tray icon pixels failed: {err}")))?;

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
            PlatformError::Tray(format!("build native macOS tray menu failed: {err}"))
        })?;

        let tray = TrayIconBuilder::new()
            .with_id(TRAY_ICON_ID)
            .with_tooltip(TRAY_APP_TITLE)
            .with_icon_templated(icon)
            .with_menu(Box::new(menu.clone()))
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(true)
            .build()
            .map_err(|err| PlatformError::Tray(format!("create tray icon failed: {err}")))?;

        slot_guard.disarm();
        Ok(Box::new(MacosTrayController {
            _tray: tray,
            _menu: menu,
            item_show,
            item_pause,
            item_ignore_next,
            item_settings,
            item_quit,
        }))
    }

    #[cfg(not(target_os = "macos"))]
    fn create_tray(
        &self,
        _initial_labels: &NativeTrayLabels,
    ) -> Result<Box<dyn TrayController>, PlatformError> {
        let _slot_guard = TraySlotGuard::acquire(&TRAY_DISPATCH_SLOT)?;
        decode_tray_template()?;
        Err(PlatformError::Unsupported(
            "macOS desktop tray requires macOS".to_owned(),
        ))
    }

    fn prepare_resident_daemon_host(&self) {
        #[cfg(target_os = "macos")]
        {
            crate::ffi::daemon_host::prepare_accessory_daemon_app();
        }
    }

    fn pump_resident_daemon_events(&self, timeout: Duration) {
        #[cfg(target_os = "macos")]
        {
            crate::ffi::daemon_host::pump_appkit_events(timeout);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = timeout;
        }
    }

    fn wake_resident_daemon_event_pump(&self) {
        #[cfg(target_os = "macos")]
        {
            crate::ffi::daemon_host::wake_appkit_event_pump();
        }
    }

    fn create_native_capsule(
        &self,
    ) -> Result<Option<Box<dyn NativeCapsuleController>>, PlatformError> {
        #[cfg(target_os = "macos")]
        {
            crate::ffi::capsule::create_macos_native_capsule()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_macos_tray_template_is_a_monochrome_mask() -> Result<(), PlatformError> {
        let template = decode_tray_template()?;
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
}
