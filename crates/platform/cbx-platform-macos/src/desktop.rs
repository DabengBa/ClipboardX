//! macOS desktop shell integration (`DesktopBackend`): kernel-backed `flock` single-instance
//! locking, App-Translocation-guarded launch-at-startup synchronization, and status-bar tray
//! controller routing left-click to panel toggle and right-click to the custom GPUI tray popup.

use cbx_model::{NativeTrayLabels, OsKind, PlatformError, TrayAction};
use cbx_platform_shared::{
    BRAND_TRAY_ICON_PNG, DesktopBackend, FileSingleInstanceLock, ShutdownFlushHook,
    ShutdownFlushSlot, ShutdownHookGuard, TrayCallbackDispatchSlot, TrayController,
    sync_launch_at_startup_for_os,
};

static TRAY_DISPATCH_SLOT: TrayCallbackDispatchSlot = TrayCallbackDispatchSlot::new();
static MACOS_SHUTDOWN_SLOT: ShutdownFlushSlot = ShutdownFlushSlot::new();

#[cfg(target_os = "macos")]
fn run_registered_macos_shutdown_flush() {
    MACOS_SHUTDOWN_SLOT.invoke_lock_free();
}

/// Decodes the embedded 64x64 brand tray icon PNG into `(rgba_pixels, width, height)`.
pub fn decode_brand_tray_icon_rgba() -> Result<(Vec<u8>, u32, u32), PlatformError> {
    let decoded = image::load_from_memory(BRAND_TRAY_ICON_PNG)
        .map_err(|err| PlatformError::Tray(format!("decode brand tray icon failed: {err}")))?
        .to_rgba8();
    let (width, height) = decoded.dimensions();
    Ok((decoded.into_raw(), width, height))
}

/// Resolves the stitched multi-display physical anchor `(x, y)` for a macOS tray right-click.
///
/// `tray-icon` scales global AppKit points uniformly by the status item window's backing scale
/// factor (`LogicalPosition(x, y).to_physical(scale)`), which drifts off-screen on mixed-DPI
/// multi-monitor setups (e.g. 2x Retina + 1x external display). When a live stitched
/// `CocoaMultiDisplaySpace` cursor position is available, prefer it and fall back to the rounded
/// finite event coordinates otherwise.
pub fn resolve_macos_tray_menu_anchor(
    live_cursor_phys: Option<(i32, i32)>,
    event_x: f64,
    event_y: f64,
) -> (i32, i32) {
    if let Some(pos) = live_cursor_phys {
        return pos;
    }
    let x = if event_x.is_finite() {
        event_x.round() as i32
    } else {
        0
    };
    let y = if event_y.is_finite() {
        event_y.round() as i32
    } else {
        0
    };
    (x, y)
}

/// Maps a raw macOS status-bar mouse click event into a semantic [`TrayAction`].
///
/// macOS uses `uses_native_tray_menu == false`: left button release toggles the floating panel,
/// while right button release opens the custom borderless GPUI tray menu at the stitched
/// multi-display physical anchor position.
pub fn map_macos_tray_click(
    is_button_up: bool,
    is_left_button: bool,
    is_right_button: bool,
    position_x: f64,
    position_y: f64,
    live_cursor_phys: Option<(i32, i32)>,
) -> Option<TrayAction> {
    if !is_button_up {
        return None;
    }
    if is_left_button {
        Some(TrayAction::ShowOrHide)
    } else if is_right_button {
        let (x, y) = resolve_macos_tray_menu_anchor(live_cursor_phys, position_x, position_y);
        Some(TrayAction::OpenMenu { x, y })
    } else {
        None
    }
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
}

#[cfg(target_os = "macos")]
impl TrayController for MacosTrayController {
    fn poll_action(&self) -> Option<TrayAction> {
        use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button,
                button_state,
                position,
                ..
            } = ev
            {
                let is_up = matches!(button_state, MouseButtonState::Up);
                let is_left = matches!(button, MouseButton::Left);
                let is_right = matches!(button, MouseButton::Right);
                let live_cursor_phys = if is_up && is_right {
                    crate::ffi::appkit::cursor_screen_pos_phys()
                } else {
                    None
                };
                if let Some(action) = map_macos_tray_click(
                    is_up,
                    is_left,
                    is_right,
                    position.x,
                    position.y,
                    live_cursor_phys,
                ) {
                    return Some(action);
                }
            }
        }
        None
    }

    fn sync_labels(&self, _labels: &NativeTrayLabels) {
        // macOS disables OS-native tray menus (`uses_native_tray_menu == false`) and renders
        // localized labels directly inside the custom GPUI tray popup window.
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
        }
        MACOS_SHUTDOWN_SLOT.register(hook)
    }

    #[cfg(target_os = "macos")]
    fn create_tray(
        &self,
        _initial_labels: &NativeTrayLabels,
    ) -> Result<Box<dyn TrayController>, PlatformError> {
        use cbx_platform_shared::{TRAY_APP_TITLE, TRAY_ICON_ID};
        use tray_icon::{Icon, TrayIconBuilder, TrayIconEvent};

        let mut slot_guard = TraySlotGuard::acquire(&TRAY_DISPATCH_SLOT)?;
        while TrayIconEvent::receiver().try_recv().is_ok() {}

        let (rgba, width, height) = decode_brand_tray_icon_rgba()?;
        let icon = Icon::from_rgba(rgba, width, height)
            .map_err(|err| PlatformError::Tray(format!("build tray icon pixels failed: {err}")))?;

        let tray = TrayIconBuilder::new()
            .with_id(TRAY_ICON_ID)
            .with_tooltip(TRAY_APP_TITLE)
            .with_icon(icon)
            .build()
            .map_err(|err| PlatformError::Tray(format!("create tray icon failed: {err}")))?;

        slot_guard.disarm();
        Ok(Box::new(MacosTrayController { _tray: tray }))
    }

    #[cfg(not(target_os = "macos"))]
    fn create_tray(
        &self,
        _initial_labels: &NativeTrayLabels,
    ) -> Result<Box<dyn TrayController>, PlatformError> {
        let _slot_guard = TraySlotGuard::acquire(&TRAY_DISPATCH_SLOT)?;
        let _ = decode_brand_tray_icon_rgba()?;
        Err(PlatformError::Unsupported(
            "macOS desktop tray requires macOS".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_brand_tray_icon_decodes_to_64x64_rgba_buffer() -> Result<(), PlatformError> {
        let (rgba, width, height) = decode_brand_tray_icon_rgba()?;
        assert_eq!((width, height), (64, 64));
        assert_eq!(rgba.len(), 64 * 64 * 4);
        Ok(())
    }

    #[test]
    fn tray_click_mapper_and_single_consumer_dispatch_slot_behave_accurately() {
        assert_eq!(
            map_macos_tray_click(true, true, false, 120.4, 22.6, None),
            Some(TrayAction::ShowOrHide)
        );
        assert_eq!(
            map_macos_tray_click(true, false, true, 412.6, 28.2, None),
            Some(TrayAction::OpenMenu { x: 413, y: 28 })
        );
        assert_eq!(
            map_macos_tray_click(false, true, false, 100.0, 20.0, None),
            None
        );
        assert_eq!(
            map_macos_tray_click(true, false, false, 100.0, 20.0, None),
            None
        );

        let local_slot = TrayCallbackDispatchSlot::new();
        let g1 = TraySlotGuard::acquire(&local_slot);
        assert!(g1.is_ok());
        assert!(TraySlotGuard::acquire(&local_slot).is_err());
        drop(g1);
        assert!(TraySlotGuard::acquire(&local_slot).is_ok());
    }

    #[test]
    fn counterexample_mixed_dpi_tray_right_click_uses_stitched_multi_display_anchor() {
        use cbx_model::{CocoaMultiDisplaySpace, CocoaScreenMetrics};

        // Topology: 2x Retina primary (1440x900 pt -> [0..2880, 0..1800] phys) on the left,
        // 1x external display (1920x1080 pt -> [2880..4800, 0..1080] phys) on the right.
        let primary_h = 900.0;
        let screens = [
            CocoaScreenMetrics::from_cocoa_frames(
                primary_h,
                (0.0, 0.0, 1440.0, 900.0),
                (0.0, 0.0, 1440.0, 875.0),
                2.0,
            ),
            CocoaScreenMetrics::from_cocoa_frames(
                primary_h,
                (1440.0, -180.0, 1920.0, 1080.0),
                (1440.0, -180.0, 1920.0, 1055.0),
                1.0,
            ),
        ];
        let space = CocoaMultiDisplaySpace::new(&screens);

        // User right-clicks the menu bar on the right 1x display at (x=3000 pt, y=12 pt).
        // `tray-icon` reports naive `(3000.0 * 1.0, 12.0 * 1.0) = (3000, 12)` (1,440 px off!),
        // whereas the stitched space maps it accurately to `(4440, 12)` near the right edge.
        let stitched = space.point_pts_to_phys(3000.0, 12.0);
        assert_eq!(stitched, Some((4440, 12)));
        assert_eq!(
            map_macos_tray_click(true, false, true, 3000.0, 12.0, stitched),
            Some(TrayAction::OpenMenu { x: 4440, y: 12 })
        );
        // Non-finite fallback coordinates still sanitize safely to 0.
        assert_eq!(
            map_macos_tray_click(true, false, true, f64::NAN, f64::INFINITY, None),
            Some(TrayAction::OpenMenu { x: 0, y: 0 })
        );
    }

    #[test]
    fn property_macos_tray_menu_anchor_stays_inside_clicked_display_across_mixed_dpi_layouts() {
        use cbx_model::{CocoaMultiDisplaySpace, CocoaScreenMetrics};

        let topologies = [
            (
                900.0,
                vec![
                    CocoaScreenMetrics::from_cocoa_frames(
                        900.0,
                        (0.0, 0.0, 1440.0, 900.0),
                        (0.0, 0.0, 1440.0, 875.0),
                        2.0,
                    ),
                    CocoaScreenMetrics::from_cocoa_frames(
                        900.0,
                        (1440.0, -180.0, 1920.0, 1080.0),
                        (1440.0, -180.0, 1920.0, 1055.0),
                        1.0,
                    ),
                ],
                1440.0..3360.0,
                1.0,
            ),
            (
                1080.0,
                vec![
                    CocoaScreenMetrics::from_cocoa_frames(
                        1080.0,
                        (0.0, 0.0, 1920.0, 1080.0),
                        (0.0, 0.0, 1920.0, 1055.0),
                        1.0,
                    ),
                    CocoaScreenMetrics::from_cocoa_frames(
                        1080.0,
                        (1920.0, 180.0, 1440.0, 900.0),
                        (1920.0, 180.0, 1440.0, 875.0),
                        2.0,
                    ),
                ],
                1920.0..3360.0,
                2.0,
            ),
        ];

        for (_, screens, x_range, scale) in topologies {
            let space = CocoaMultiDisplaySpace::new(&screens);
            let mut x_pt = x_range.start + 40.0;
            while x_pt < x_range.end - 40.0 {
                let naive_event_x = x_pt * scale;
                let naive_event_y = 14.0 * scale;
                let stitched = space.point_pts_to_phys(x_pt, 14.0);
                let action =
                    map_macos_tray_click(true, false, true, naive_event_x, naive_event_y, stitched);
                assert_eq!(action, stitched.map(|(x, y)| TrayAction::OpenMenu { x, y }));
                if let Some(TrayAction::OpenMenu { x, y }) = action {
                    assert!(
                        space.work_area_at_phys(x, y).is_some(),
                        "resolved anchor ({x}, {y}) fell outside stitched multi-display space for x_pt={x_pt}"
                    );
                }
                x_pt += 180.0;
            }
        }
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
}
