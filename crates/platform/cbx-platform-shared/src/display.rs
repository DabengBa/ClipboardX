//! Pure-safe platform contract for multi-monitor work-area discovery, pointer coordinates,
//! screen magnifier pixel-grid decoding, root-window boundary clipping, EWMH `_NET_WORKAREA`
//! quad parsing, and Wayland display environment detection.

use cbx_domain::{
    MAX_COLOR_PICKER_GRID_RADIUS, RgbColor, ScreenPixelGrid, ScreenPoint, ScreenRect,
    WindowResizeEdge,
};

/// Work areas sampled for one popup placement, including its migration source.
#[derive(Debug, PartialEq, Eq)]
pub struct PopupWorkAreas {
    pub cursor: Option<ScreenRect>,
    pub main: Option<ScreenRect>,
    pub all: Vec<ScreenRect>,
}

/// Multi-monitor HiDPI display work areas, global pointer geometry queries, and native screen
/// pixel-grid sampling for the color picker magnifier.
pub trait DisplayBackend: Send + Sync {
    /// Returns the current OS cursor `(x, y)` coordinates in physical screen pixels.
    fn cursor_screen_pos(&self) -> Option<ScreenPoint>;

    /// Returns the current OS cursor vertical coordinate `y` in physical screen pixels.
    fn cursor_screen_y(&self) -> Option<i32> {
        self.cursor_screen_pos().map(|(_, y)| y)
    }

    /// Use native monitor selection unless the backend can resolve both from one enumeration.
    fn popup_work_areas(&self, cursor: Option<ScreenPoint>) -> PopupWorkAreas {
        PopupWorkAreas {
            cursor: cursor
                .and_then(|(x, y)| self.monitor_work_area_at(x, y))
                .or_else(|| self.cursor_monitor_work_area()),
            main: self.main_window_monitor_work_area(),
            all: self.all_monitor_work_areas(),
        }
    }

    /// Returns the physical monitor work area hosting the main floating window.
    fn main_window_monitor_work_area(&self) -> Option<ScreenRect>;

    /// Returns the physical monitor work area hosting the current OS mouse cursor.
    fn cursor_monitor_work_area(&self) -> Option<ScreenRect> {
        let (cx, cy) = self.cursor_screen_pos()?;
        self.monitor_work_area_at(cx, cy)
    }

    /// Returns the physical monitor work area containing or nearest to `(phys_x, phys_y)`.
    fn monitor_work_area_at(&self, phys_x: i32, phys_y: i32) -> Option<ScreenRect>;

    /// Queries the OS DPI scale factor (`1.0` = 96 DPI) of the monitor containing or nearest
    /// to `(phys_x, phys_y)`, returning `None` when per-monitor DPI discovery is unavailable.
    fn monitor_scale_factor_at(&self, _phys_x: i32, _phys_y: i32) -> Option<f32> {
        None
    }

    /// Returns the maximum valid OS DPI scale factor across all active desktop monitors,
    /// falling back to the cursor monitor when per-monitor enumeration is unavailable.
    fn max_monitor_scale_factor(&self) -> Option<f32> {
        let work_areas = self.all_monitor_work_areas();
        let cursor_pos = self.cursor_screen_pos();
        max_scale_factor_across_monitors(&work_areas, cursor_pos, |x, y| {
            self.monitor_scale_factor_at(x, y)
        })
    }

    /// Returns the physical work areas of all active desktop monitors.
    fn all_monitor_work_areas(&self) -> Vec<ScreenRect>;

    /// Returns `true` when the active desktop session supports reading screen pixels for the
    /// screen color picker magnifier.
    fn supports_screen_color_picker(&self) -> bool {
        false
    }

    /// Samples a `(2 * radius + 1) x (2 * radius + 1)` square pixel grid centered at
    /// `(center_x, center_y)` in global physical virtual-desktop coordinates.
    fn sample_screen_pixel_grid(
        &self,
        center_x: i32,
        center_y: i32,
        radius: u32,
    ) -> Option<ScreenPixelGrid> {
        let _ = (center_x, center_y, radius);
        None
    }

    /// Samples a square pixel grid centered at the current OS cursor position.
    fn sample_cursor_pixel_grid(&self, radius: u32) -> Option<ScreenPixelGrid> {
        let (cx, cy) = self.cursor_screen_pos()?;
        self.sample_screen_pixel_grid(cx, cy, radius)
    }
}

/// Headless / unsupported fallback implementation of [`DisplayBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopDisplayBackend;

impl NoopDisplayBackend {
    pub const fn new() -> Self {
        Self
    }
}

impl DisplayBackend for NoopDisplayBackend {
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
}

/// Resolves the maximum valid finite monitor scale factor (`>= 0.5`) across all connected
/// monitor work areas and an optional cursor fallback coordinate.
pub fn max_scale_factor_across_monitors<F>(
    work_areas: &[ScreenRect],
    cursor_pos: Option<ScreenPoint>,
    mut query_scale_at: F,
) -> Option<f32>
where
    F: FnMut(i32, i32) -> Option<f32>,
{
    let mut max_scale: Option<f32> = None;
    let mut consider = |candidate: Option<f32>| {
        if let Some(scale) = candidate
            && scale.is_finite()
            && scale >= 0.5
        {
            max_scale = Some(max_scale.map_or(scale, |prev| prev.max(scale)));
        }
    };

    for &(left, top, right, bottom) in work_areas {
        if right <= left || bottom <= top {
            continue;
        }
        let center_x = ((i64::from(left) + i64::from(right)) / 2) as i32;
        let center_y = ((i64::from(top) + i64::from(bottom)) / 2) as i32;
        consider(query_scale_at(center_x, center_y));
    }

    if let Some((cursor_x, cursor_y)) = cursor_pos {
        consider(query_scale_at(cursor_x, cursor_y));
    }

    max_scale
}

/// Clamps a requested screen color picker radius into `0..=MAX_COLOR_PICKER_GRID_RADIUS`.
pub const fn clamp_color_picker_grid_radius(radius: u32) -> u32 {
    if radius > MAX_COLOR_PICKER_GRID_RADIUS {
        MAX_COLOR_PICKER_GRID_RADIUS
    } else {
        radius
    }
}

fn decode_32bpp_grid_to_rgb(
    center_x: i32,
    center_y: i32,
    radius: u32,
    raw_bytes: &[u8],
    row_stride_bytes: usize,
    bgra_order: bool,
) -> Option<ScreenPixelGrid> {
    if radius > MAX_COLOR_PICKER_GRID_RADIUS {
        return None;
    }
    let side_u32 = radius.checked_mul(2)?.checked_add(1)?;
    let side = side_u32 as usize;
    let row_pixel_bytes = side.checked_mul(4)?;
    if row_stride_bytes < row_pixel_bytes {
        return None;
    }
    let total_pixels = side.checked_mul(side)?;
    let mut pixels = Vec::with_capacity(total_pixels);

    for row in 0..side {
        let row_start = row.checked_mul(row_stride_bytes)?;
        let row_end = row_start.checked_add(row_pixel_bytes)?;
        let row_slice = raw_bytes.get(row_start..row_end)?;
        for &[c0, c1, c2, _alpha] in row_slice.as_chunks::<4>().0 {
            if bgra_order {
                pixels.push(RgbColor::new(c2, c1, c0));
            } else {
                pixels.push(RgbColor::new(c0, c1, c2));
            }
        }
    }

    ScreenPixelGrid::new(center_x, center_y, radius, pixels)
}

/// Decodes a top-down 32-bit `BGRA` (`[B, G, R, A]` / Win32 `BI_RGB` DIB) byte buffer with
/// arbitrary `row_stride_bytes` (`>= side_len * 4`) into a validated [`ScreenPixelGrid`].
pub fn decode_bgra32_grid_to_rgb(
    center_x: i32,
    center_y: i32,
    radius: u32,
    bgra_bytes: &[u8],
    row_stride_bytes: usize,
) -> Option<ScreenPixelGrid> {
    decode_32bpp_grid_to_rgb(
        center_x,
        center_y,
        radius,
        bgra_bytes,
        row_stride_bytes,
        true,
    )
}

/// Decodes a top-down 32-bit `RGBA` (`[R, G, B, A]` / CoreGraphics `ByteOrder32Big` +
/// `PremultipliedLast`) byte buffer with arbitrary `row_stride_bytes` (`>= side_len * 4`) into a
/// validated [`ScreenPixelGrid`].
pub fn decode_rgba32_grid_to_rgb(
    center_x: i32,
    center_y: i32,
    radius: u32,
    rgba_bytes: &[u8],
    row_stride_bytes: usize,
) -> Option<ScreenPixelGrid> {
    decode_32bpp_grid_to_rgb(
        center_x,
        center_y,
        radius,
        rgba_bytes,
        row_stride_bytes,
        false,
    )
}

/// Clipped intersection between a `(2 * radius + 1)^2` sampling square centered at
/// `(center_x, center_y)` and a `[0, root_width) x [0, root_height)` root window drawable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootClippedGridRegion {
    /// Clamped sampling radius (`0..=MAX_COLOR_PICKER_GRID_RADIUS`).
    pub radius: u32,
    /// Full square side length (`2 * radius + 1`).
    pub side_len: u32,
    /// Non-empty `(src_x, src_y, width, height)` inside `[0, root_width) x [0, root_height)`,
    /// or `None` when the sampling square lies completely outside the root window.
    pub root_subrect: Option<(i32, i32, u32, u32)>,
    /// Destination `(col_offset, row_offset)` inside the `side_len x side_len` output grid where
    /// `root_subrect` pixels begin.
    pub dst_offset: (u32, u32),
}

/// Intersects a `(2 * radius + 1)^2` pixel grid centered at `(center_x, center_y)` against an
/// arbitrary signed virtual-desktop bounding rectangle
/// `[desktop_x, desktop_x + desktop_width) x [desktop_y, desktop_y + desktop_height)`.
///
/// Preserves negative coordinates on secondary monitors positioned left of or above the primary
/// display while preventing out-of-bounds screen blits at the outer virtual-desktop perimeter.
pub fn compute_virtual_desktop_clipped_grid_region(
    center_x: i32,
    center_y: i32,
    radius: u32,
    desktop_x: i32,
    desktop_y: i32,
    desktop_width: i32,
    desktop_height: i32,
) -> Option<RootClippedGridRegion> {
    if desktop_width <= 0 || desktop_height <= 0 {
        return None;
    }
    let clamped_radius = clamp_color_picker_grid_radius(radius);
    let side_len = clamped_radius * 2 + 1;

    let desk_left = i64::from(desktop_x);
    let desk_top = i64::from(desktop_y);
    let desk_right = desk_left + i64::from(desktop_width);
    let desk_bottom = desk_top + i64::from(desktop_height);

    let req_left = i64::from(center_x) - i64::from(clamped_radius);
    let req_top = i64::from(center_y) - i64::from(clamped_radius);
    let req_right = req_left + i64::from(side_len);
    let req_bottom = req_top + i64::from(side_len);

    let clip_left = req_left.max(desk_left);
    let clip_top = req_top.max(desk_top);
    let clip_right = req_right.min(desk_right);
    let clip_bottom = req_bottom.min(desk_bottom);

    if clip_right <= clip_left || clip_bottom <= clip_top {
        return Some(RootClippedGridRegion {
            radius: clamped_radius,
            side_len,
            root_subrect: None,
            dst_offset: (0, 0),
        });
    }

    let src_x = i32::try_from(clip_left).ok()?;
    let src_y = i32::try_from(clip_top).ok()?;
    let width = u32::try_from(clip_right - clip_left).ok()?;
    let height = u32::try_from(clip_bottom - clip_top).ok()?;
    let dst_col = u32::try_from(clip_left - req_left).ok()?;
    let dst_row = u32::try_from(clip_top - req_top).ok()?;

    Some(RootClippedGridRegion {
        radius: clamped_radius,
        side_len,
        root_subrect: Some((src_x, src_y, width, height)),
        dst_offset: (dst_col, dst_row),
    })
}

/// Intersects a `(2 * radius + 1)^2` pixel grid centered at `(center_x, center_y)` against a
/// `[0, root_width) x [0, root_height)` root window so `XGetImage` never exceeds drawable bounds.
pub fn compute_root_clipped_grid_region(
    center_x: i32,
    center_y: i32,
    radius: u32,
    root_width: i32,
    root_height: i32,
) -> Option<RootClippedGridRegion> {
    compute_virtual_desktop_clipped_grid_region(
        center_x,
        center_y,
        radius,
        0,
        0,
        root_width,
        root_height,
    )
}

fn extract_masked_channel_u8(pixel: u64, mask: u64) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    if max_val == 0 {
        return 0;
    }
    let raw = (pixel & mask) >> shift;
    if max_val == 0xFF {
        raw as u8
    } else {
        let scaled = ((u128::from(raw) * 255) + (u128::from(max_val) / 2)) / u128::from(max_val);
        scaled.min(255) as u8
    }
}

/// Converts a raw packed X11 `XGetPixel` value and visual channel bitmasks into 8-bit [`RgbColor`].
pub fn extract_masked_pixel_rgb(
    pixel: u64,
    red_mask: u64,
    green_mask: u64,
    blue_mask: u64,
) -> RgbColor {
    let (rm, gm, bm) = if red_mask == 0 && green_mask == 0 && blue_mask == 0 {
        (0x00FF_0000, 0x0000_FF00, 0x0000_00FF)
    } else {
        (red_mask, green_mask, blue_mask)
    };
    RgbColor::new(
        extract_masked_channel_u8(pixel, rm),
        extract_masked_channel_u8(pixel, gm),
        extract_masked_channel_u8(pixel, bm),
    )
}

/// Parses X11 `WM_CLASS` property bytes (`instance\0class\0`) into `(instance, class)`.
pub fn parse_wm_class_bytes(bytes: &[u8]) -> (Option<String>, Option<String>) {
    let normalise = |seg: &[u8]| {
        let text = String::from_utf8_lossy(seg).trim().to_owned();
        if text.is_empty() { None } else { Some(text) }
    };
    let mut parts = bytes.split(|&b| b == 0);
    let instance = normalise(parts.next().unwrap_or(&[]));
    let class_name = normalise(parts.next().unwrap_or(&[]));
    (instance, class_name)
}

/// Parses EWMH `_NET_WORKAREA` 4-tuples `(x, y, width, height)` into `(left, top, right, bottom)` rects.
pub fn parse_net_workarea_quads(values: &[u64]) -> Vec<ScreenRect> {
    values
        .as_chunks::<4>()
        .0
        .iter()
        .filter_map(|&[raw_x, raw_y, raw_w, raw_h]| {
            let x = i32::try_from(raw_x).ok()?;
            let y = i32::try_from(raw_y).ok()?;
            let w = i32::try_from(raw_w).ok()?;
            let h = i32::try_from(raw_h).ok()?;
            if w > 0 && h > 0 {
                Some((x, y, x.saturating_add(w), y.saturating_add(h)))
            } else {
                None
            }
        })
        .collect()
}

/// Maps [`WindowResizeEdge`] to EWMH `_NET_WM_MOVERESIZE_*` direction constants.
pub const fn x11_moveresize_direction(edge: WindowResizeEdge) -> i64 {
    match edge {
        WindowResizeEdge::TopLeft => 0,
        WindowResizeEdge::Top => 1,
        WindowResizeEdge::TopRight => 2,
        WindowResizeEdge::Right => 3,
        WindowResizeEdge::BottomRight => 4,
        WindowResizeEdge::Bottom => 5,
        WindowResizeEdge::BottomLeft => 6,
        WindowResizeEdge::Left => 7,
    }
}

/// Detects whether Wayland environment variables indicate a Wayland desktop session.
pub fn is_wayland_env(has_wayland_display: bool, xdg_session_type: Option<&str>) -> bool {
    has_wayland_display
        || xdg_session_type
            .map(|s| s.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false)
}

/// Reads `WAYLAND_DISPLAY` and `XDG_SESSION_TYPE` from the current process environment.
pub fn is_wayland_env_from_process() -> bool {
    let has_wayland_display = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let xdg_session_type = std::env::var("XDG_SESSION_TYPE").ok();
    is_wayland_env(has_wayland_display, xdg_session_type.as_deref())
}

/// Returns `true` when ClipboardX's own GPUI windows are backed by X11 and can be queried or
/// managed via EWMH.
///
/// Matches `gpui-pre-linux`'s exact backend selection: GPUI uses native Wayland (`wl_surface`,
/// never present in XWayland's `_NET_CLIENT_LIST`) iff `WAYLAND_DISPLAY` is set and non-empty,
/// regardless of `XDG_SESSION_TYPE`.
pub fn should_use_x11_own_window_bridge(wayland_display: Option<&str>) -> bool {
    wayland_display.is_none_or(str::is_empty)
}

/// Decides whether `PlatformBundle` should wire the native Wayland window/clipboard/input
/// backends (`true`) or the X11 backends (`false`), aligning with `gpui-pre-linux`'s display
/// selection so XWayland-forced launches (`WAYLAND_DISPLAY=""` with a valid `DISPLAY` under
/// `XDG_SESSION_TYPE=wayland`) retain full X11 own-window EWMH management.
pub const fn should_use_linux_wayland_backends(
    has_wayland_display: bool,
    has_x11_display: bool,
    is_wayland_session: bool,
) -> bool {
    has_wayland_display || (!has_x11_display && is_wayland_session)
}

/// Reads `WAYLAND_DISPLAY`, `DISPLAY`, and `XDG_SESSION_TYPE` to select between Linux native
/// Wayland backends and X11/XWayland backends consistently with GPUI's own window backend.
pub fn should_use_linux_wayland_backends_from_process() -> bool {
    let has_wayland_display = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let has_x11_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let xdg_session_type = std::env::var("XDG_SESSION_TYPE").ok();
    let is_wayland_session = is_wayland_env(has_wayland_display, xdg_session_type.as_deref());
    should_use_linux_wayland_backends(has_wayland_display, has_x11_display, is_wayland_session)
}

#[cfg(test)]
mod tests {
    use cbx_domain::DEFAULT_COLOR_PICKER_GRID_RADIUS;
    use proptest::prelude::*;

    use super::*;

    struct CursorStubBackend {
        cursor: Option<ScreenPoint>,
    }

    impl DisplayBackend for CursorStubBackend {
        fn cursor_screen_pos(&self) -> Option<ScreenPoint> {
            self.cursor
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
            true
        }

        fn sample_screen_pixel_grid(
            &self,
            center_x: i32,
            center_y: i32,
            radius: u32,
        ) -> Option<ScreenPixelGrid> {
            let r = clamp_color_picker_grid_radius(radius);
            let side = (r * 2 + 1) as usize;
            let pixels = vec![RgbColor::new(0x12, 0x34, 0x56); side * side];
            ScreenPixelGrid::new(center_x, center_y, r, pixels)
        }
    }

    #[test]
    fn parses_x11_wm_class_workarea_and_wayland_env() {
        assert_eq!(
            parse_wm_class_bytes(b"code\0Code\0"),
            (Some("code".to_owned()), Some("Code".to_owned()))
        );
        assert_eq!(parse_wm_class_bytes(b"\0\0"), (None, None));
        assert_eq!(
            parse_net_workarea_quads(&[0, 32, 1920, 1048, 0, 0, 0, 0]),
            vec![(0, 32, 1920, 1080)]
        );
        assert_eq!(x11_moveresize_direction(WindowResizeEdge::BottomRight), 4);
        assert!(is_wayland_env(true, None));
        assert!(is_wayland_env(false, Some("Wayland")));
        assert!(!is_wayland_env(false, Some("x11")));

        assert!(!should_use_x11_own_window_bridge(Some("wayland-0")));
        assert!(!should_use_x11_own_window_bridge(Some("wayland-1")));
        assert!(should_use_x11_own_window_bridge(None));
        assert!(should_use_x11_own_window_bridge(Some("")));

        // Native Wayland (`WAYLAND_DISPLAY` non-empty, with or without XWayland `DISPLAY`).
        assert!(should_use_linux_wayland_backends(true, true, true));
        assert!(should_use_linux_wayland_backends(true, false, true));
        // XWayland-forced launch (`WAYLAND_DISPLAY=""`, `DISPLAY=":0"`, `XDG_SESSION_TYPE=wayland`).
        assert!(!should_use_linux_wayland_backends(false, true, true));
        // Pure X11 desktop (`WAYLAND_DISPLAY` unset/empty, `DISPLAY=":0"`).
        assert!(!should_use_linux_wayland_backends(false, true, false));
        // Socketless Wayland container (`WAYLAND_DISPLAY=""`, no `DISPLAY`, `XDG_SESSION_TYPE=wayland`).
        assert!(should_use_linux_wayland_backends(false, false, true));
    }

    #[test]
    fn noop_and_cursor_delegation_defaults_behave_safely() {
        let noop = NoopDisplayBackend::new();
        assert!(!noop.supports_screen_color_picker());
        assert_eq!(
            noop.sample_screen_pixel_grid(10, 20, DEFAULT_COLOR_PICKER_GRID_RADIUS),
            None
        );
        assert_eq!(
            noop.sample_cursor_pixel_grid(DEFAULT_COLOR_PICKER_GRID_RADIUS),
            None
        );

        let no_cursor = CursorStubBackend { cursor: None };
        assert_eq!(
            no_cursor.sample_cursor_pixel_grid(DEFAULT_COLOR_PICKER_GRID_RADIUS),
            None
        );

        let with_cursor = CursorStubBackend {
            cursor: Some((-640, -120)),
        };
        let sampled = with_cursor.sample_cursor_pixel_grid(DEFAULT_COLOR_PICKER_GRID_RADIUS);
        assert!(sampled.is_some());
        if let Some(grid) = sampled {
            assert_eq!((grid.center_x, grid.center_y), (-640, -120));
            assert_eq!(grid.side_len, 9);
            assert_eq!(grid.center_color(), Some(RgbColor::new(0x12, 0x34, 0x56)));
        }
    }

    #[test]
    fn counterexample_negative_secondary_monitor_coordinates_are_never_clamped_to_zero() {
        let bgra = [0xAAu8, 0x55, 0x33, 0xFF];
        let grid_bgra = decode_bgra32_grid_to_rgb(-1920, -400, 0, &bgra, 4);
        assert!(grid_bgra.is_some());
        if let Some(grid) = grid_bgra {
            assert_eq!(grid.center_x, -1920);
            assert_eq!(grid.center_y, -400);
            assert_eq!(grid.side_len, 1);
            assert_eq!(grid.center_color(), Some(RgbColor::new(0x33, 0x55, 0xAA)));
        }

        let rgba = [0x33u8, 0x55, 0xAA, 0x80];
        let grid_rgba = decode_rgba32_grid_to_rgb(-1920, -400, 0, &rgba, 4);
        assert!(grid_rgba.is_some());
        if let Some(grid) = grid_rgba {
            assert_eq!(grid.center_x, -1920);
            assert_eq!(grid.center_y, -400);
            assert_eq!(grid.center_color(), Some(RgbColor::new(0x33, 0x55, 0xAA)));
        }
    }

    #[test]
    fn counterexample_padded_row_stride_decodes_without_row_skew() {
        // 3x3 grid (`radius = 1`), 12 pixel bytes per row + 20 bytes padding => 32-byte stride.
        let side = 3usize;
        let stride = 32usize;
        let mut bgra_buf = vec![0xEEu8; side * stride];
        let mut rgba_buf = vec![0xCCu8; side * stride];

        for row in 0..side {
            for col in 0..side {
                let r = (row * 40 + col * 7 + 11) as u8;
                let g = (row * 25 + col * 13 + 50) as u8;
                let b = (row * 15 + col * 29 + 90) as u8;
                let off = row * stride + col * 4;
                bgra_buf[off..off + 4].copy_from_slice(&[b, g, r, 0xFF]);
                rgba_buf[off..off + 4].copy_from_slice(&[r, g, b, 0xFF]);
            }
        }

        let bgra_grid = decode_bgra32_grid_to_rgb(-320, 480, 1, &bgra_buf, stride);
        let rgba_grid = decode_rgba32_grid_to_rgb(-320, 480, 1, &rgba_buf, stride);
        assert_eq!(bgra_grid, rgba_grid);
        assert!(bgra_grid.is_some());
        if let Some(grid) = bgra_grid {
            assert_eq!(grid.pixel_at(-1, -1), Some(RgbColor::new(11, 50, 90)));
            assert_eq!(
                grid.center_color(),
                Some(RgbColor::new(40 + 7 + 11, 25 + 13 + 50, 15 + 29 + 90))
            );
            assert_eq!(
                grid.pixel_at(1, 1),
                Some(RgbColor::new(80 + 14 + 11, 50 + 26 + 50, 30 + 58 + 90))
            );
        }
    }

    #[test]
    fn counterexample_undersized_pixel_buffer_returns_none_without_out_of_bounds() {
        // 9x9 grid requires at least 9 * 36 = 324 bytes when stride is 36.
        let short = vec![0u8; 323];
        assert_eq!(decode_bgra32_grid_to_rgb(100, 100, 4, &short, 36), None);
        assert_eq!(decode_rgba32_grid_to_rgb(100, 100, 4, &short, 36), None);
        // Stride smaller than `side_len * 4` must fail closed even if buffer is huge.
        let large = vec![0u8; 1024];
        assert_eq!(decode_bgra32_grid_to_rgb(100, 100, 4, &large, 32), None);
        assert_eq!(decode_rgba32_grid_to_rgb(100, 100, 4, &large, 32), None);
        // Radius above MAX_COLOR_PICKER_GRID_RADIUS must fail closed.
        assert_eq!(
            decode_bgra32_grid_to_rgb(0, 0, MAX_COLOR_PICKER_GRID_RADIUS + 1, &large, 76),
            None
        );
    }

    #[test]
    fn counterexample_x11_root_edge_clipping_prevents_badmatch_and_handles_visual_masks() {
        // Cursor at top-left corner `(0, 0)` with `radius = 4` (`9x9` grid):
        // requested `[-4..5) x [-4..5)` clips to `[0..5) x [0..5)` placed at dst offset `(4, 4)`.
        let clipped = compute_root_clipped_grid_region(0, 0, 4, 1920, 1080);
        assert_eq!(
            clipped,
            Some(RootClippedGridRegion {
                radius: 4,
                side_len: 9,
                root_subrect: Some((0, 0, 5, 5)),
                dst_offset: (4, 4),
            })
        );

        // Cursor completely outside root drawable produces empty intersection (`None` subrect).
        let offscreen = compute_root_clipped_grid_region(-20, 500, 4, 1920, 1080);
        assert_eq!(
            offscreen,
            Some(RootClippedGridRegion {
                radius: 4,
                side_len: 9,
                root_subrect: None,
                dst_offset: (0, 0),
            })
        );

        assert_eq!(compute_root_clipped_grid_region(0, 0, 4, 0, 1080), None);

        // TrueColor 24-bit RGB, BGR, and 30-bit 10bpc DeepColor bitmasks.
        assert_eq!(
            extract_masked_pixel_rgb(0x003B_82F6, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF),
            RgbColor::new(0x3B, 0x82, 0xF6)
        );
        assert_eq!(
            extract_masked_pixel_rgb(0x00F6_823B, 0x0000_00FF, 0x0000_FF00, 0x00FF_0000),
            RgbColor::new(0x3B, 0x82, 0xF6)
        );
        assert_eq!(
            extract_masked_pixel_rgb(
                (1023u64 << 20) | (512u64 << 10),
                0x3FF0_0000,
                0x000F_FC00,
                0x0000_03FF
            ),
            RgbColor::new(255, 128, 0)
        );
    }

    proptest! {
        #[test]
        fn prop_bgra_and_rgba_grid_decoders_roundtrip_arbitrary_coords_and_padded_strides(
            center_x in any::<i32>(),
            center_y in any::<i32>(),
            radius in 0u32..=MAX_COLOR_PICKER_GRID_RADIUS,
            extra_stride in 0usize..=68,
            tail_bytes in 0usize..=32,
            seed in any::<u64>(),
        ) {
            let side = (radius * 2 + 1) as usize;
            let stride = side * 4 + extra_stride;
            let total_len = side * stride + tail_bytes;
            let mut bgra = vec![0xA5u8; total_len];
            let mut rgba = vec![0x5Au8; total_len];
            let mut expected = Vec::with_capacity(side * side);

            let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
            for row in 0..side {
                for col in 0..side {
                    state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    let r = (state >> 16) as u8;
                    let g = (state >> 24) as u8;
                    let b = (state >> 32) as u8;
                    let a = (state >> 40) as u8;
                    let off = row * stride + col * 4;
                    bgra[off..off + 4].copy_from_slice(&[b, g, r, a]);
                    rgba[off..off + 4].copy_from_slice(&[r, g, b, a]);
                    expected.push(RgbColor::new(r, g, b));
                }
            }

            let decoded_bgra = decode_bgra32_grid_to_rgb(center_x, center_y, radius, &bgra, stride);
            let decoded_rgba = decode_rgba32_grid_to_rgb(center_x, center_y, radius, &rgba, stride);
            prop_assert!(decoded_bgra.is_some());
            prop_assert_eq!(&decoded_bgra, &decoded_rgba);

            if let Some(grid) = decoded_bgra {
                prop_assert_eq!(grid.center_x, center_x);
                prop_assert_eq!(grid.center_y, center_y);
                prop_assert_eq!(grid.radius, radius);
                prop_assert_eq!(grid.side_len, side as u32);
                prop_assert_eq!(&grid.pixels, &expected);
                prop_assert_eq!(grid.center_color(), grid.pixel_at(0, 0));
            }
        }

        #[test]
        fn prop_truncated_buffers_always_return_none_cleanly(
            center_x in any::<i32>(),
            center_y in any::<i32>(),
            radius in 0u32..=MAX_COLOR_PICKER_GRID_RADIUS,
            extra_stride in 0usize..=48,
            missing in 1usize..=64,
        ) {
            let side = (radius * 2 + 1) as usize;
            let row_bytes = side * 4;
            let stride = row_bytes + extra_stride;
            let min_required = (side - 1) * stride + row_bytes;
            let truncated_len = min_required.saturating_sub(missing.min(min_required));
            if truncated_len < min_required {
                let buf = vec![0x7Fu8; truncated_len];
                prop_assert_eq!(decode_bgra32_grid_to_rgb(center_x, center_y, radius, &buf, stride), None);
                prop_assert_eq!(decode_rgba32_grid_to_rgb(center_x, center_y, radius, &buf, stride), None);
            }
        }

        #[test]
        fn prop_root_clipped_grid_region_stays_strictly_inside_root_bounds(
            center_x in any::<i32>(),
            center_y in any::<i32>(),
            radius in 0u32..=32,
            desk_x in -16384i32..=16384,
            desk_y in -16384i32..=16384,
            desk_w in 1i32..=16384,
            desk_h in 1i32..=16384,
        ) {
            let region = compute_virtual_desktop_clipped_grid_region(
                center_x, center_y, radius, desk_x, desk_y, desk_w, desk_h,
            );
            prop_assert!(region.is_some());
            if let Some(reg) = region {
                prop_assert!(reg.radius <= MAX_COLOR_PICKER_GRID_RADIUS);
                prop_assert_eq!(reg.side_len, reg.radius * 2 + 1);
                if let Some((sx, sy, w, h)) = reg.root_subrect {
                    prop_assert!(w >= 1 && h >= 1);
                    prop_assert!(i64::from(sx) >= i64::from(desk_x));
                    prop_assert!(i64::from(sy) >= i64::from(desk_y));
                    prop_assert!(i64::from(sx) + i64::from(w) <= i64::from(desk_x) + i64::from(desk_w));
                    prop_assert!(i64::from(sy) + i64::from(h) <= i64::from(desk_y) + i64::from(desk_h));
                    prop_assert!(reg.dst_offset.0 + w <= reg.side_len);
                    prop_assert!(reg.dst_offset.1 + h <= reg.side_len);

                    let req_left = i64::from(center_x) - i64::from(reg.radius);
                    let req_top = i64::from(center_y) - i64::from(reg.radius);
                    prop_assert_eq!(req_left + i64::from(reg.dst_offset.0), i64::from(sx));
                    prop_assert_eq!(req_top + i64::from(reg.dst_offset.1), i64::from(sy));
                }
            }
        }

        #[test]
        fn prop_max_scale_across_monitors_is_order_independent_and_picks_highest_valid_scale(
            scales in proptest::collection::vec(1u8..=8, 1..=6),
        ) {
            let areas: Vec<ScreenRect> = scales
                .iter()
                .enumerate()
                .map(|(i, _)| {
                    let left = (i as i32) * 1000;
                    (left, 0, left + 800, 600)
                })
                .collect();
            let f_scales: Vec<f32> = scales.iter().map(|&s| f32::from(s) * 0.5).collect();
            let expected = f_scales.iter().copied().reduce(f32::max);

            let query = |x: i32, _y: i32| -> Option<f32> {
                let idx = usize::try_from(x / 1000).ok()?;
                f_scales.get(idx).copied()
            };

            let forward = max_scale_factor_across_monitors(&areas, Some((100, 100)), query);
            let mut reversed = areas.clone();
            reversed.reverse();
            let backward = max_scale_factor_across_monitors(&reversed, Some((100, 100)), query);

            prop_assert_eq!(forward, expected);
            prop_assert_eq!(backward, expected);
        }
    }

    #[test]
    fn counterexample_mixed_dpi_monitors_report_hidpi_scale_even_when_cursor_is_on_1x_display() {
        let retina = (0, 0, 2880, 1800);
        let external_1080p = (2880, 0, 4800, 1080);
        let query =
            |x: i32, _y: i32| -> Option<f32> { if x < 2880 { Some(2.0) } else { Some(1.0) } };

        // Cursor starts on the 1x external display: max scale must still observe the 2x Retina panel.
        assert_eq!(
            max_scale_factor_across_monitors(&[retina, external_1080p], Some((3400, 500)), query),
            Some(2.0)
        );
        // All-1x setup stays at 1.0.
        assert_eq!(
            max_scale_factor_across_monitors(&[external_1080p], Some((3400, 500)), query),
            Some(1.0)
        );
        // Degenerate rects and non-finite/non-positive scales are ignored safely.
        assert_eq!(
            max_scale_factor_across_monitors(
                &[(0, 0, 0, 0), (10, 10, 5, 5), (0, 0, 1920, 1080)],
                Some((500, 500)),
                |x, _| if x == 500 { Some(f32::NAN) } else { Some(0.0) },
            ),
            None
        );
        // Falls back to cursor scale when monitor enumeration is empty.
        assert_eq!(
            max_scale_factor_across_monitors(&[], Some((200, 200)), query),
            Some(2.0)
        );
    }
}
