//! macOS heterogeneous multi-display geometry, global pointer queries, and RAII-guarded
//! CoreGraphics RGBA8 screen pixel-grid sampling (`DisplayBackend`).
//!
//! Reads each `NSScreen`'s independent `backingScaleFactor`, `frame`, and `visibleFrame`,
//! stitching them via [`crate::ffi::cocoa_display::CocoaMultiDisplaySpace`] alongside `NSEvent::mouseLocation`
//! so mixed Retina (2x) and external (1x) monitors map without overlap or coordinate drift.

use crate::ffi::cocoa_display::CocoaMultiDisplaySpace;
use cbx_domain::{ScreenPixelGrid, ScreenPoint, ScreenRect, select_work_area_for_point};
use cbx_platform_shared::{DisplayBackend, clamp_color_picker_grid_radius};

#[cfg(target_os = "macos")]
use crate::ffi::{appkit, objc};

/// Converts a Cocoa global bottom-left mouse location (`[NSEvent mouseLocation]`) into
/// global top-left logical points relative to `primary_height_pts`.
pub fn cocoa_mouse_location_to_top_left_pts(
    primary_height_pts: f64,
    cocoa_x: f64,
    cocoa_y: f64,
) -> (f64, f64) {
    (cocoa_x, primary_height_pts - cocoa_y)
}

/// Resolves the physical monitor work area containing or nearest to `(phys_x, phys_y)` inside `space`.
pub fn resolve_work_area_in_space(
    space: &CocoaMultiDisplaySpace,
    phys_x: i32,
    phys_y: i32,
) -> Option<ScreenRect> {
    space.work_area_at_phys(phys_x, phys_y).or_else(|| {
        let areas = space.all_work_areas_phys();
        select_work_area_for_point(&areas, phys_x, phys_y)
    })
}

/// Resolves the backing scale factor (`1.0` / `2.0`) of the display containing or nearest to
/// `(phys_x, phys_y)` inside `space`, returning `None` when `space` has no active displays.
pub fn resolve_scale_factor_in_space(
    space: &CocoaMultiDisplaySpace,
    phys_x: i32,
    phys_y: i32,
) -> Option<f32> {
    if space.all_work_areas_phys().is_empty() {
        return None;
    }
    let scale = space.scale_for_point_phys(phys_x, phys_y) as f32;
    (scale.is_finite() && scale >= 0.5).then_some(scale)
}

/// Resolves the maximum backing scale factor across all active displays in `space`.
pub fn resolve_max_scale_factor_in_space(space: &CocoaMultiDisplaySpace) -> Option<f32> {
    let scale = space.max_scale_factor()? as f32;
    (scale.is_finite() && scale >= 0.5).then_some(scale)
}

/// Maps a `(2 * radius + 1)^2` stitched physical pixel sampling square centered at
/// `(center_x, center_y)` into CoreGraphics global top-left logical point bounds.
pub fn phys_grid_capture_rect_pts(
    space: &CocoaMultiDisplaySpace,
    center_x: i32,
    center_y: i32,
    radius: u32,
) -> (u32, (f64, f64, f64, f64)) {
    let clamped_radius = clamp_color_picker_grid_radius(radius);
    let side_phys = (clamped_radius * 2 + 1) as i32;
    let phys_left = center_x.saturating_sub(clamped_radius as i32);
    let phys_top = center_y.saturating_sub(clamped_radius as i32);
    let rect_pts = space
        .rect_phys_to_pts(phys_left, phys_top, side_phys, side_phys)
        .unwrap_or((
            f64::from(phys_left),
            f64::from(phys_top),
            f64::from(side_phys),
            f64::from(side_phys),
        ));
    (clamped_radius, rect_pts)
}

#[cfg(target_os = "macos")]
mod cg_capture {
    use std::ffi::c_void;
    use std::ptr::null_mut;

    use cbx_domain::ScreenPixelGrid;
    use cbx_platform_shared::decode_rgba32_grid_to_rgb;

    use crate::ffi::appkit;
    use crate::ffi::ax_cg::K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY;
    use crate::ffi::objc::{CgPoint, CgRect, CgSize};

    const K_CG_NULL_WINDOW_ID: u32 = 0;
    const K_CG_WINDOW_IMAGE_DEFAULT: u32 = 0;
    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
    const K_CG_BITMAP_BYTE_ORDER_32_BIG: u32 = 4 << 12;
    const K_CG_INTERPOLATION_NONE: i32 = 1;

    #[cfg_attr(
        target_vendor = "apple",
        link(name = "CoreGraphics", kind = "framework")
    )]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
    }

    pub(super) fn supports_screen_color_picker() -> bool {
        // SAFETY: CoreGraphics permission query is thread-safe and does not prompt the user.
        unsafe { CGPreflightScreenCaptureAccess() }
    }

    unsafe extern "C" {
        fn CGWindowListCreateImage(
            screen_bounds: CgRect,
            list_option: u32,
            window_id: u32,
            image_option: u32,
        ) -> *mut c_void;
        fn CGImageGetWidth(image: *const c_void) -> usize;
        fn CGImageGetHeight(image: *const c_void) -> usize;
        fn CGImageRelease(image: *mut c_void);
        fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
        fn CGColorSpaceRelease(space: *mut c_void);
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *const c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
        fn CGContextSetInterpolationQuality(context: *mut c_void, quality: i32);
        fn CGContextDrawImage(context: *mut c_void, rect: CgRect, image: *const c_void);
        fn CGContextRelease(context: *mut c_void);
    }

    struct CgImageGuard(*mut c_void);

    impl CgImageGuard {
        fn from_owned(ptr: *mut c_void) -> Option<Self> {
            if ptr.is_null() { None } else { Some(Self(ptr)) }
        }

        const fn as_ptr(&self) -> *const c_void {
            self.0.cast_const()
        }
    }

    impl Drop for CgImageGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Releases the `CGImageRef` created by `CGWindowListCreateImage`.
                unsafe {
                    CGImageRelease(self.0);
                }
                self.0 = null_mut();
            }
        }
    }

    struct CgColorSpaceGuard(*mut c_void);

    impl CgColorSpaceGuard {
        fn from_owned(ptr: *mut c_void) -> Option<Self> {
            if ptr.is_null() { None } else { Some(Self(ptr)) }
        }

        const fn as_ptr(&self) -> *const c_void {
            self.0.cast_const()
        }
    }

    impl Drop for CgColorSpaceGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Releases the `CGColorSpaceRef` created by `CGColorSpaceCreateDeviceRGB`.
                unsafe {
                    CGColorSpaceRelease(self.0);
                }
                self.0 = null_mut();
            }
        }
    }

    struct CgContextGuard(*mut c_void);

    impl CgContextGuard {
        fn from_owned(ptr: *mut c_void) -> Option<Self> {
            if ptr.is_null() { None } else { Some(Self(ptr)) }
        }

        const fn as_mut_ptr(&self) -> *mut c_void {
            self.0
        }
    }

    impl Drop for CgContextGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Releases the `CGContextRef` created by `CGBitmapContextCreate`.
                unsafe {
                    CGContextRelease(self.0);
                }
                self.0 = null_mut();
            }
        }
    }

    /// Runs a child process with a hard wall-clock budget. Returns `Some(true)` when the child
    /// exited successfully within the budget, `None` on spawn failure or timeout (the child is
    /// killed and reaped on timeout so no orphan lingers).
    pub(super) fn run_child_with_timeout(
        program: &std::path::Path,
        args: &[&str],
        timeout: std::time::Duration,
    ) -> Option<bool> {
        use std::process::{Command, Stdio};
        use std::time::Instant;
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status.success()),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
    }

    /// Runs `/usr/sbin/screencapture` with a hard wall-clock budget. Returns `Some(true)` when the
    /// tool exited successfully within the budget, `None` on spawn failure or timeout.
    fn run_screencapture_with_timeout(region: &str, path: &std::path::Path) -> Option<bool> {
        const SCREENCAPTURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
        run_child_with_timeout(
            std::path::Path::new("/usr/sbin/screencapture"),
            &["-x", "-R", region, path.to_string_lossy().as_ref()],
            SCREENCAPTURE_TIMEOUT,
        )
    }

    /// Private per-invocation temp directory with `0o700` permissions, created via `create_new`
    /// style exclusive checks so no other local user can pre-create it or swap entries.
    pub(super) fn create_private_capture_dir() -> Option<std::path::PathBuf> {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "clipboardx-color-picker-{}-{nanos}",
            std::process::id()
        ));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok()?;
        }
        Some(dir)
    }

    fn capture_via_screencapture(
        capture_bounds: &CgRect,
        center_x: i32,
        center_y: i32,
        clamped_radius: u32,
    ) -> Option<ScreenPixelGrid> {
        // screencapture parses -R as integers on many macOS versions; round to whole points and
        // keep the region at least 1x1 so fractional grid bounds never yield an invalid region.
        let x = capture_bounds.origin.x.round() as i32;
        let y = capture_bounds.origin.y.round() as i32;
        let w = (capture_bounds.size.width.round() as i32).max(1);
        let h = (capture_bounds.size.height.round() as i32).max(1);
        let region = format!("{x},{y},{w},{h}");

        let dir = create_private_capture_dir()?;
        let path = dir.join("capture.png");
        // Pre-create the target with owner-only permissions (create_new) so a pre-existing
        // symlink or file can never be followed/truncated by screencapture.
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let placeholder = match options.open(&path) {
            Ok(file) => file,
            Err(_) => {
                let _ = std::fs::remove_dir_all(&dir);
                return None;
            }
        };
        drop(placeholder);

        let ok = run_screencapture_with_timeout(&region, &path);
        let bytes = if ok == Some(true) {
            std::fs::read(&path).ok()
        } else {
            None
        };
        let _ = std::fs::remove_dir_all(&dir);
        let rgba = image::load_from_memory(&bytes?).ok()?.to_rgba8();
        let side = clamped_radius * 2 + 1;
        if rgba.width() != side || rgba.height() != side {
            return None;
        }
        decode_rgba32_grid_to_rgb(
            center_x,
            center_y,
            clamped_radius,
            rgba.as_raw(),
            (side as usize).checked_mul(4)?,
        )
    }

    pub(super) fn sample_screen_pixel_grid(
        center_x: i32,
        center_y: i32,
        radius: u32,
    ) -> Option<ScreenPixelGrid> {
        let (_, space) = appkit::snapshot_display_space();
        let (clamped_radius, (rx, ry, rw, rh)) =
            super::phys_grid_capture_rect_pts(&space, center_x, center_y, radius);
        if !rx.is_finite()
            || !ry.is_finite()
            || !rw.is_finite()
            || !rh.is_finite()
            || rw <= 0.0
            || rh <= 0.0
        {
            return None;
        }

        let capture_bounds = CgRect {
            origin: CgPoint { x: rx, y: ry },
            size: CgSize {
                width: rw,
                height: rh,
            },
        };

        // SAFETY: Captures an owned `CGImageRef` for the requested global display bounds;
        // `CgImageGuard` unconditionally calls `CGImageRelease` on all return paths.
        let raw_image = unsafe {
            CGWindowListCreateImage(
                capture_bounds,
                K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY,
                K_CG_NULL_WINDOW_ID,
                K_CG_WINDOW_IMAGE_DEFAULT,
            )
        };
        let Some(image) = CgImageGuard::from_owned(raw_image) else {
            return capture_via_screencapture(&capture_bounds, center_x, center_y, clamped_radius);
        };

        // SAFETY: Queries pixel dimensions on a live `CGImageRef`.
        let (img_w, img_h) = unsafe {
            (
                CGImageGetWidth(image.as_ptr()),
                CGImageGetHeight(image.as_ptr()),
            )
        };
        if img_w == 0 || img_h == 0 {
            return capture_via_screencapture(&capture_bounds, center_x, center_y, clamped_radius);
        }

        let side = (clamped_radius * 2 + 1) as usize;
        let row_bytes = side.checked_mul(4)?;
        let mut rgba_buf = vec![0u8; row_bytes.checked_mul(side)?];

        // SAFETY: Allocates an owned DeviceRGB `CGColorSpaceRef` released by `CgColorSpaceGuard`.
        let color_space = CgColorSpaceGuard::from_owned(unsafe { CGColorSpaceCreateDeviceRGB() })?;
        let bitmap_info = K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST | K_CG_BITMAP_BYTE_ORDER_32_BIG;

        // SAFETY: `rgba_buf` has `row_bytes * side` writable bytes and outlives `ctx`, which is
        // explicitly dropped below before `rgba_buf` is read back as an immutable slice.
        let ctx = CgContextGuard::from_owned(unsafe {
            CGBitmapContextCreate(
                rgba_buf.as_mut_ptr().cast::<c_void>(),
                side,
                side,
                8,
                row_bytes,
                color_space.as_ptr(),
                bitmap_info,
            )
        })?;

        let dst_rect = CgRect {
            origin: CgPoint { x: 0.0, y: 0.0 },
            size: CgSize {
                width: side as f64,
                height: side as f64,
            },
        };
        // SAFETY: Draws `image` into the known `RGBA8` (`ByteOrder32Big | PremultipliedLast`)
        // context using nearest-neighbor sampling so individual physical pixels are never blurred.
        unsafe {
            CGContextSetInterpolationQuality(ctx.as_mut_ptr(), K_CG_INTERPOLATION_NONE);
            CGContextDrawImage(ctx.as_mut_ptr(), dst_rect, image.as_ptr());
        }
        drop(ctx);

        decode_rgba32_grid_to_rgb(center_x, center_y, clamped_radius, &rgba_buf, row_bytes)
    }
}

/// macOS AppKit / CoreGraphics backend implementing [`DisplayBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct MacosDisplayBackend;

impl MacosDisplayBackend {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "macos")]
impl DisplayBackend for MacosDisplayBackend {
    fn cursor_screen_pos(&self) -> Option<ScreenPoint> {
        let _pool = objc::AutoreleasePool::new();
        let (primary_h, space) = appkit::snapshot_display_space();
        // SAFETY: `[NSEvent mouseLocation]` is a read-only class property returning global Cocoa coordinates.
        let loc = unsafe { objc::msg_point0(objc::cls(c"NSEvent"), objc::sel(c"mouseLocation")) };
        let (pt_x, pt_y) = cocoa_mouse_location_to_top_left_pts(primary_h, loc.x, loc.y);
        Some(
            space
                .point_pts_to_phys(pt_x, pt_y)
                .unwrap_or((pt_x.round() as i32, pt_y.round() as i32)),
        )
    }

    fn main_window_monitor_work_area(&self) -> Option<ScreenRect> {
        let (primary_h, space) = appkit::snapshot_display_space();
        let (cx, cy) = appkit::main_window_center_phys(primary_h, &space)?;
        resolve_work_area_in_space(&space, cx, cy)
    }

    fn monitor_work_area_at(&self, phys_x: i32, phys_y: i32) -> Option<ScreenRect> {
        let (_, space) = appkit::snapshot_display_space();
        resolve_work_area_in_space(&space, phys_x, phys_y)
    }

    fn monitor_scale_factor_at(&self, phys_x: i32, phys_y: i32) -> Option<f32> {
        let (_, space) = appkit::snapshot_display_space();
        resolve_scale_factor_in_space(&space, phys_x, phys_y)
    }

    fn max_monitor_scale_factor(&self) -> Option<f32> {
        let (_, space) = appkit::snapshot_display_space();
        resolve_max_scale_factor_in_space(&space)
    }

    fn all_monitor_work_areas(&self) -> Vec<ScreenRect> {
        appkit::snapshot_display_space().1.all_work_areas_phys()
    }

    fn supports_screen_color_picker(&self) -> bool {
        cg_capture::supports_screen_color_picker()
    }

    fn sample_screen_pixel_grid(
        &self,
        center_x: i32,
        center_y: i32,
        radius: u32,
    ) -> Option<ScreenPixelGrid> {
        cg_capture::sample_screen_pixel_grid(center_x, center_y, radius)
    }
}

#[cfg(not(target_os = "macos"))]
impl DisplayBackend for MacosDisplayBackend {
    fn cursor_screen_pos(&self) -> Option<ScreenPoint> {
        None
    }

    fn main_window_monitor_work_area(&self) -> Option<ScreenRect> {
        None
    }

    fn monitor_work_area_at(&self, _phys_x: i32, _phys_y: i32) -> Option<ScreenRect> {
        None
    }

    fn all_monitor_work_areas(&self) -> Vec<ScreenRect> {
        Vec::new()
    }

    fn supports_screen_color_picker(&self) -> bool {
        false
    }

    fn sample_screen_pixel_grid(
        &self,
        _center_x: i32,
        _center_y: i32,
        _radius: u32,
    ) -> Option<ScreenPixelGrid> {
        None
    }
}

#[cfg(test)]
mod tests {
    use crate::ffi::cocoa_display::CocoaScreenMetrics;
    use cbx_domain::DEFAULT_COLOR_PICKER_GRID_RADIUS;

    use super::*;

    #[test]
    fn cocoa_mouse_location_maps_accurately_across_heterogeneous_2x_and_1x_screens() {
        let primary_h = 900.0;
        let primary = CocoaScreenMetrics::from_cocoa_frames(
            primary_h,
            (0.0, 0.0, 1440.0, 900.0),
            (0.0, 55.0, 1440.0, 820.0),
            2.0,
        );
        let external = CocoaScreenMetrics::from_cocoa_frames(
            primary_h,
            (1440.0, 0.0, 1920.0, 1080.0),
            (1440.0, 0.0, 1920.0, 1055.0),
            1.0,
        );
        let space = CocoaMultiDisplaySpace::new(&[primary, external]);

        // Top-left corner of primary Retina screen in Cocoa coordinates is (0, 900).
        let (pt_x, pt_y) = cocoa_mouse_location_to_top_left_pts(primary_h, 100.0, 850.0);
        assert_eq!((pt_x, pt_y), (100.0, 50.0));
        assert_eq!(space.point_pts_to_phys(pt_x, pt_y), Some((200, 100)));

        // 9x9 physical grid on 2x Retina display spans 4.5 x 4.5 logical points centered at (100.0, 50.0).
        let (r_retina, rect_retina) =
            phys_grid_capture_rect_pts(&space, 200, 100, DEFAULT_COLOR_PICKER_GRID_RADIUS);
        assert_eq!(r_retina, 4);
        assert_eq!(rect_retina, (98.0, 48.0, 4.5, 4.5));

        // Cursor on the 1x external monitor (bottom-aligned in Cocoa: top_pts = -180 -> phys_y = -360).
        let (ext_x, ext_y) = cocoa_mouse_location_to_top_left_pts(primary_h, 1640.0, 700.0);
        assert_eq!((ext_x, ext_y), (1640.0, 200.0));
        assert_eq!(space.point_pts_to_phys(ext_x, ext_y), Some((3080, 20)));
        assert_eq!(space.point_phys_to_pts(3080, 20), Some((1640.0, 200.0)));
        assert_eq!(
            resolve_work_area_in_space(&space, 3080, 20),
            Some((2880, -335, 4800, 720))
        );
        assert_eq!(resolve_scale_factor_in_space(&space, 200, 100), Some(2.0));
        assert_eq!(resolve_scale_factor_in_space(&space, 3080, 20), Some(1.0));
        assert_eq!(resolve_max_scale_factor_in_space(&space), Some(2.0));
        assert_eq!(
            resolve_scale_factor_in_space(&CocoaMultiDisplaySpace::new(&[]), 0, 0),
            None
        );
        assert_eq!(
            resolve_max_scale_factor_in_space(&CocoaMultiDisplaySpace::new(&[])),
            None
        );

        // Negative-Y physical coordinates on the taller external display preserve negative CG logical Y.
        let (r_ext, rect_ext) = phys_grid_capture_rect_pts(&space, 3080, -300, 99);
        assert_eq!(r_ext, 8);
        assert_eq!(rect_ext, (1632.0, -128.0, 17.0, 17.0));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_macos_host_reports_color_picker_unsupported() {
        let backend = MacosDisplayBackend::new();
        assert!(!backend.supports_screen_color_picker());
        assert_eq!(
            backend.sample_screen_pixel_grid(0, 0, DEFAULT_COLOR_PICKER_GRID_RADIUS),
            None
        );
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn counterexample_color_picker_temp_dir_is_private_and_child_has_timeout() {
        use std::os::unix::fs::PermissionsExt;

        // 1. Private capture directory is freshly created with 0o700 owner-only permissions.
        let created = super::cg_capture::create_private_capture_dir();
        assert!(created.is_some(), "private capture dir must be created");
        let dir = created.unwrap_or_else(std::env::temp_dir);
        let mode = std::fs::metadata(&dir)
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0);
        assert_eq!(mode, 0o700, "capture temp dir must be owner-only 0700");
        assert!(dir.starts_with(std::env::temp_dir()));
        let _ = std::fs::remove_dir_all(&dir);

        // 2. A child that overruns the budget is killed and reported as failure (None), not left
        //    hanging or treated as success.
        let start = std::time::Instant::now();
        let timed_out = super::cg_capture::run_child_with_timeout(
            std::path::Path::new("/bin/sleep"),
            &["5"],
            std::time::Duration::from_millis(120),
        );
        assert_eq!(timed_out, None);
        assert!(start.elapsed() < std::time::Duration::from_secs(3));

        // 3. A quick successful child reports Some(true); failing exit reports Some(false).
        assert_eq!(
            super::cg_capture::run_child_with_timeout(
                std::path::Path::new("/usr/bin/true"),
                &[],
                std::time::Duration::from_secs(2),
            ),
            Some(true)
        );
        assert_eq!(
            super::cg_capture::run_child_with_timeout(
                std::path::Path::new("/usr/bin/false"),
                &[],
                std::time::Duration::from_secs(2),
            ),
            Some(false)
        );
    }
}
