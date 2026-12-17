//! Windows Win32 and DWM window framing backend for the main floating panel, pin-sticker windows,
//! rounded-corner hit-test pass-through, capture exclusion, and zero-tear atomic transitions.

use cbx_model::{AppConfig, BASE_DPI, ScreenPoint, ScreenRect, WindowResizeEdge};
use cbx_platform_shared::WindowFrameBackend;

const WIN32_WS_POPUP: u32 = 0x8000_0000;
const WIN32_WS_CAPTION: u32 = 0x00C0_0000;
const WIN32_WS_THICKFRAME: u32 = 0x0004_0000;
const WIN32_WS_DLGFRAME: u32 = 0x0040_0000;

/// Returns `true` when a Win32 window style describes a borderless popup candidate suitable
/// for pin-sticker chrome (popup without titlebar, dialog frame, or resizable thick frame).
pub const fn is_win32_pin_sticker_window_style(style: u32) -> bool {
    (style & WIN32_WS_POPUP) != 0
        && (style & (WIN32_WS_CAPTION | WIN32_WS_THICKFRAME | WIN32_WS_DLGFRAME)) == 0
}

/// Computes the outer Win32 `(min_track, max_track)` sizes for `WM_GETMINMAXINFO`, ensuring
/// `max_track` bounds the main panel to `AppConfig` ceilings scaled by `dpi` and never falls
/// below `min_track`.
pub fn compute_win32_main_track_bounds(
    min_outer: (i32, i32),
    dpi: u32,
    shadow_pad: i32,
    nc_delta: (i32, i32),
) -> ((i32, i32), (i32, i32)) {
    let scale = f64::from(dpi.max(48)) / f64::from(BASE_DPI);
    let max_vis_w = (f64::from(AppConfig::DUAL_WIDTH_MAX) * scale).ceil() as i32;
    let max_vis_h = (f64::from(AppConfig::WINDOW_HEIGHT_MAX) * scale).ceil() as i32;
    let pad = shadow_pad.max(0).saturating_mul(2);
    let max_outer_w = max_vis_w
        .saturating_add(pad)
        .saturating_add(nc_delta.0.max(0))
        .max(min_outer.0);
    let max_outer_h = max_vis_h
        .saturating_add(pad)
        .saturating_add(nc_delta.1.max(0))
        .max(min_outer.1);
    (min_outer, (max_outer_w, max_outer_h))
}

/// Windows native implementation of [`WindowFrameBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct WinWindowFrameBackend;

impl WinWindowFrameBackend {
    pub const fn new() -> Self {
        Self
    }
}

/// Returns `true` when moving or resizing across monitors changed the window's effective DPI,
/// requiring a second `SetWindowPos` pass to re-align outer custom-shadow margins.
pub const fn should_realign_win32_mixed_dpi(pre_dpi: u32, post_dpi: u32) -> bool {
    post_dpi != pre_dpi
}

/// Computes the Win32 outer `(x, y)` origin for moving a visual top-left point `(vis_x, vis_y)`
/// given the active physical shadow margin.
pub const fn compute_win32_outer_origin_for_visual(
    vis_x: i32,
    vis_y: i32,
    shadow_pad: i32,
) -> (i32, i32) {
    (vis_x - shadow_pad, vis_y - shadow_pad)
}

/// Computes the Win32 outer `(x, y, w, h)` frame around a visual rectangle `(vis_x, vis_y, vis_w,
/// vis_h)` given the active physical shadow margin and non-client delta.
pub const fn compute_win32_outer_frame_for_visual(
    vis_x: i32,
    vis_y: i32,
    vis_w: i32,
    vis_h: i32,
    shadow_pad: i32,
    nc_w: i32,
    nc_h: i32,
) -> (i32, i32, i32, i32) {
    let (ox, oy) = compute_win32_outer_origin_for_visual(vis_x, vis_y, shadow_pad);
    (
        ox,
        oy,
        vis_w + shadow_pad * 2 + nc_w,
        vis_h + shadow_pad * 2 + nc_h,
    )
}

#[cfg(target_os = "windows")]
mod frame {
    use cbx_model::{
        BASE_DPI, RoundedBox, ScreenPoint, ScreenRect, WindowResizeEdge, WindowRole,
        clamp_origin_in_work_area, compute_min_track_outer_size, global_subclass_chain_table,
        global_window_chrome, global_window_roles, main_window_interactive_box,
    };
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, ReleaseCapture};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GWL_STYLE, GetCursorPos, GetWindowLongPtrW, GetWindowRect,
        GetWindowThreadProcessId, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTLEFT,
        HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, HTTRANSPARENT, HWND_NOTOPMOST, HWND_TOPMOST,
        ICON_BIG, ICON_SMALL, IMAGE_ICON, IsIconic, IsWindowVisible, LR_DEFAULTSIZE, LR_SHARED,
        LoadImageW, MA_NOACTIVATE, MINMAXINFO, PostMessageW, SW_HIDE, SW_RESTORE, SW_SHOW,
        SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOMOVE, SWP_NOOWNERZORDER,
        SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetWindowPos, ShowWindow,
        WM_ENTERSIZEMOVE, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_MOUSEACTIVATE,
        WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_SETICON,
    };
    use windows::core::{BOOL, PCWSTR};

    use crate::ffi::layered_curtain;
    use crate::ffi::win32_hwnd::{
        apply_capture_protection_to_hwnd, compute_visual_rect_for_main_hwnd,
        corner_radius_for_hwnd, forward_to_original_wndproc, install_wndproc_subclass,
        is_hwnd_live, is_layered_window, is_no_activate_click_mode, is_substantial_visible_hwnd,
        monitor_work_area_at_point, monitor_work_area_for_window, non_client_size_delta,
        query_window_dpi, remember_main_window_hwnd, resize_hit_slop_for_hwnd, resolve_main_hwnd,
        set_no_activate_click_mode, shadow_margin_for_hwnd, suppress_dwm_frame_and_shadow,
    };

    pub(super) fn set_main_window_capture_protection(enabled: bool) -> bool {
        global_window_chrome().set_desired_capture_protection(enabled);
        let roles = global_window_roles();
        roles.prune_pin_stickers(is_hwnd_live);
        let mut handles = roles.all_registered_handles();
        if let Some(main_hwnd) = resolve_main_hwnd() {
            let main_raw = main_hwnd.0 as usize;
            if main_raw != 0 && !handles.contains(&main_raw) {
                handles.insert(0, main_raw);
            }
        }
        let mut any_applied = false;
        for raw in handles {
            if !is_hwnd_live(raw) {
                continue;
            }
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            if apply_capture_protection_to_hwnd(hwnd, enabled) {
                any_applied = true;
            }
        }
        any_applied
    }

    pub(super) fn set_main_window_no_activate_click(enabled: bool) {
        set_no_activate_click_mode(enabled);
    }

    pub(super) fn reset_main_window() {
        set_no_activate_click_mode(false);
        global_window_chrome().set_main_os_size_move_active(false);
        layered_curtain::hide_freeze_curtain();
        // Unregister only the active role binding; keep pending-destroy HWND entries in
        // `global_subclass_chain_table()` until `WM_NCDESTROY` finishes propagating to GPUI.
        global_window_roles().unregister(WindowRole::Main);
    }

    pub(super) fn remember_main_window() {
        remember_main_window_hwnd();
    }

    fn point_inside_visual_rounded_rect(
        hwnd: HWND,
        rect: &RECT,
        screen_x: i32,
        screen_y: i32,
    ) -> bool {
        let margin = shadow_margin_for_hwnd(hwnd);
        let visual_rect = (
            rect.left + margin,
            rect.top + margin,
            rect.right - margin,
            rect.bottom - margin,
        );
        main_window_interactive_box(
            visual_rect,
            corner_radius_for_hwnd(hwnd),
            resize_hit_slop_for_hwnd(hwnd),
        )
        .contains_point(screen_x, screen_y, true)
    }

    unsafe extern "system" fn shadow_passthrough_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_ENTERSIZEMOVE {
            global_window_chrome().set_main_os_size_move_active(true);
        } else if msg == WM_EXITSIZEMOVE || msg == WM_NCDESTROY {
            global_window_chrome().set_main_os_size_move_active(false);
        }
        if msg == WM_ERASEBKGND {
            return LRESULT(1);
        }
        if msg == WM_MOUSEACTIVATE && is_no_activate_click_mode() {
            return LRESULT(MA_NOACTIVATE as isize);
        }
        if msg == WM_GETMINMAXINFO && lparam.0 != 0 {
            // SAFETY: Forward first so Win32/toolkit populate default `ptMaxSize` and `ptMaxPosition`
            // before clamping track bounds in place.
            let _ = unsafe { forward_to_original_wndproc(hwnd, msg, wparam, lparam) };
            let dpi = query_window_dpi(hwnd);
            let min_vis = global_window_chrome().main_min_visual_size_phys(dpi);
            let margin = shadow_margin_for_hwnd(hwnd);
            let nc_delta = non_client_size_delta(hwnd);
            let min_outer = compute_min_track_outer_size(min_vis, margin, nc_delta);
            let ((min_outer_w, min_outer_h), (max_outer_w, max_outer_h)) =
                super::compute_win32_main_track_bounds(min_outer, dpi, margin, nc_delta);
            // SAFETY: For `WM_GETMINMAXINFO`, Win32 passes a valid mutable `MINMAXINFO` pointer in `lparam`.
            let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            mmi.ptMinTrackSize.x = min_outer_w;
            mmi.ptMinTrackSize.y = min_outer_h;
            mmi.ptMaxTrackSize.x = max_outer_w;
            mmi.ptMaxTrackSize.y = max_outer_h;
            return LRESULT(0);
        }
        if msg == WM_NCHITTEST {
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut rect = RECT::default();
            // SAFETY: `GetWindowRect` is a read-only Win32 query on the live `hwnd`.
            if unsafe { GetWindowRect(hwnd, &mut rect).is_ok() }
                && !point_inside_visual_rounded_rect(hwnd, &rect, sx, sy)
            {
                return LRESULT(HTTRANSPARENT as isize);
            }
        }
        // SAFETY: Forwards the message to the original toolkit `WNDPROC` and retires on `WM_NCDESTROY`.
        unsafe { forward_to_original_wndproc(hwnd, msg, wparam, lparam) }
    }

    pub(super) fn configure_custom_shadow_window(phys_shadow_margin: i32, phys_corner_radius: i32) {
        let Some(hwnd) = resolve_main_hwnd() else {
            global_window_chrome().record_main_chrome(
                phys_shadow_margin,
                phys_corner_radius,
                BASE_DPI,
            );
            return;
        };
        let dpi = query_window_dpi(hwnd);
        global_window_chrome().record_main_chrome(phys_shadow_margin, phys_corner_radius, dpi);

        let hwnd_raw = hwnd.0 as usize;
        let wrapper_addr = shadow_passthrough_wndproc as *const () as usize as isize;
        global_subclass_chain_table().register_wrapper_proc(wrapper_addr);
        if global_subclass_chain_table().lookup(hwnd_raw).is_some() {
            return;
        }

        // SAFETY: `hwnd` was validated by `IsWindow`; disables DWM non-client shadow/border/rounding,
        // chains `GWLP_WNDPROC` once per HWND, and binds the embedded executable brand icon.
        unsafe {
            suppress_dwm_frame_and_shadow(hwnd);
            install_wndproc_subclass(hwnd, wrapper_addr);

            if let Ok(hmod) = GetModuleHandleW(None)
                && let Ok(hicon) = LoadImageW(
                    Some(hmod.into()),
                    PCWSTR(std::ptr::without_provenance::<u16>(1)),
                    IMAGE_ICON,
                    0,
                    0,
                    LR_DEFAULTSIZE | LR_SHARED,
                )
            {
                let _ = SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_BIG as usize)),
                    Some(LPARAM(hicon.0 as isize)),
                );
                let _ = SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    Some(LPARAM(hicon.0 as isize)),
                );
            }
        }
    }

    unsafe extern "system" fn pin_sticker_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_ENTERSIZEMOVE {
            global_window_chrome().set_main_os_size_move_active(true);
        } else if msg == WM_EXITSIZEMOVE || msg == WM_NCDESTROY {
            global_window_chrome().set_main_os_size_move_active(false);
        }
        if msg == WM_ERASEBKGND {
            return LRESULT(1);
        }
        if msg == WM_MOUSEACTIVATE && is_no_activate_click_mode() {
            return LRESULT(MA_NOACTIVATE as isize);
        }
        if msg == WM_NCHITTEST {
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut rect = RECT::default();
            // SAFETY: `GetWindowRect` is a read-only Win32 query on the live `hwnd`.
            if unsafe { GetWindowRect(hwnd, &mut rect).is_ok() } {
                let dpi = query_window_dpi(hwnd).max(48) as i32;
                let margin = (10 * dpi + 48) / 96;
                let radius = (13 * dpi + 48) / 96;
                let inside = RoundedBox {
                    left: rect.left + margin,
                    top: rect.top + margin,
                    right: rect.right - margin,
                    bottom: rect.bottom - margin,
                    radius,
                }
                .contains_point(sx, sy, true);
                if !inside {
                    return LRESULT(HTTRANSPARENT as isize);
                }
            }
        }
        // SAFETY: Forwards the message to the original toolkit `WNDPROC` and retires on `WM_NCDESTROY`.
        unsafe { forward_to_original_wndproc(hwnd, msg, wparam, lparam) }
    }

    unsafe fn apply_pin_sticker_chrome(hwnd: HWND) {
        let wrapper_addr = pin_sticker_wndproc as *const () as usize as isize;
        global_subclass_chain_table().register_wrapper_proc(wrapper_addr);
        // SAFETY: Caller guarantees `hwnd` is a validated live window owned by this process.
        unsafe {
            suppress_dwm_frame_and_shadow(hwnd);
            install_wndproc_subclass(hwnd, wrapper_addr);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
            if global_window_chrome().desired_capture_protection() {
                let _ = apply_capture_protection_to_hwnd(hwnd, true);
            }
        }
    }

    unsafe fn is_pin_sticker_hwnd_candidate(hwnd: HWND, self_pid: u32) -> bool {
        let raw = hwnd.0 as usize;
        if global_window_roles().is_reserved_for_other_role(raw, WindowRole::PinSticker) {
            return false;
        }
        let mut pid: u32 = 0;
        // SAFETY: `pid` is a valid stack mutable u32; style and bounds checks are read-only.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != self_pid
                || is_layered_window(hwnd)
                || is_substantial_visible_hwnd(hwnd).is_none()
            {
                return false;
            }
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            super::is_win32_pin_sticker_window_style(style)
        }
    }

    pub(super) fn configure_pin_sticker_window() {
        let self_pid = std::process::id();
        let roles = global_window_roles();

        // SAFETY: Validates process ownership, role mutual exclusion, and borderless popup style
        // before applying idempotent DWM frame suppression, outer-margin hit-test pass-through,
        // and topmost elevation. Prefer the newly activated popup window so unrelated process
        // windows (dialogs or secondary framed windows) are never hijacked.
        unsafe {
            let active = GetActiveWindow();
            if !active.0.is_null() && is_pin_sticker_hwnd_candidate(active, self_pid) {
                let raw = active.0 as usize;
                roles.register_with_liveness(WindowRole::PinSticker, raw, is_hwnd_live);
                apply_pin_sticker_chrome(active);
                return;
            }

            struct StickerSuppressor {
                self_pid: u32,
            }

            unsafe extern "system" fn enum_stickers(hwnd: HWND, lparam: LPARAM) -> BOOL {
                // SAFETY: `lparam` points to stack-pinned `StickerSuppressor` for `EnumWindows`.
                let ctx = unsafe { &*(lparam.0 as *const StickerSuppressor) };
                // SAFETY: `hwnd` is enumerated by Win32; candidate filter checks PID, role, and style.
                if unsafe { is_pin_sticker_hwnd_candidate(hwnd, ctx.self_pid) } {
                    let raw = hwnd.0 as usize;
                    global_window_roles().register_with_liveness(
                        WindowRole::PinSticker,
                        raw,
                        is_hwnd_live,
                    );
                    // SAFETY: `hwnd` is a validated live borderless popup owned by this process.
                    unsafe {
                        apply_pin_sticker_chrome(hwnd);
                    }
                }
                BOOL(1)
            }

            let ctx = StickerSuppressor { self_pid };
            let _ = EnumWindows(
                Some(enum_stickers),
                LPARAM(&ctx as *const StickerSuppressor as isize),
            );
        }
    }

    pub(super) fn main_window_visual_rect() -> Option<ScreenRect> {
        let hwnd = resolve_main_hwnd()?;
        compute_visual_rect_for_main_hwnd(hwnd)
    }

    pub(super) fn main_window_visual_origin() -> Option<ScreenPoint> {
        let hwnd = resolve_main_hwnd()?;
        let shadow_pad = shadow_margin_for_hwnd(hwnd);
        let mut rect = RECT::default();
        // SAFETY: `hwnd` was validated by `IsWindow`; `GetWindowRect` populates `rect`.
        if unsafe { GetWindowRect(hwnd, &mut rect).is_ok() } {
            Some((rect.left + shadow_pad, rect.top + shadow_pad))
        } else {
            None
        }
    }

    pub(super) fn move_main_window_visual_to(phys_visual_x: i32, phys_visual_y: i32) -> bool {
        let Some(hwnd) = resolve_main_hwnd() else {
            return false;
        };
        let pre_dpi = query_window_dpi(hwnd);
        let shadow_pad = shadow_margin_for_hwnd(hwnd);
        let (outer_x, outer_y) =
            super::compute_win32_outer_origin_for_visual(phys_visual_x, phys_visual_y, shadow_pad);
        // SAFETY: `hwnd` was validated by `IsWindow`; `SetWindowPos` translates the outer window
        // origin without altering size, z-order, or active focus. If crossing onto a mixed-DPI
        // monitor changes the window's effective DPI, re-aligns outer shadow origin once.
        unsafe {
            let ok = SetWindowPos(
                hwnd,
                None,
                outer_x,
                outer_y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            )
            .is_ok();
            if ok {
                let post_dpi = query_window_dpi(hwnd);
                if super::should_realign_win32_mixed_dpi(pre_dpi, post_dpi) {
                    let post_pad = shadow_margin_for_hwnd(hwnd);
                    let (rx, ry) = super::compute_win32_outer_origin_for_visual(
                        phys_visual_x,
                        phys_visual_y,
                        post_pad,
                    );
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        rx,
                        ry,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    );
                }
            }
            ok
        }
    }

    pub(super) fn apply_main_window_visual_bounds(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        topmost: Option<bool>,
    ) -> bool {
        let Some(hwnd) = resolve_main_hwnd() else {
            return false;
        };
        let pre_dpi = query_window_dpi(hwnd);
        let shadow_pad = shadow_margin_for_hwnd(hwnd);
        let (nc_w, nc_h) = non_client_size_delta(hwnd);
        let vis_w = phys_vis_w.max(24);
        let vis_h = phys_vis_h.max(24);
        let z_order = topmost.map(|top| if top { HWND_TOPMOST } else { HWND_NOTOPMOST });
        let mut flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOCOPYBITS;
        if z_order.is_none() {
            flags |= SWP_NOZORDER;
        }
        let (outer_x, outer_y, total_w, total_h) = super::compute_win32_outer_frame_for_visual(
            phys_vis_x, phys_vis_y, vis_w, vis_h, shadow_pad, nc_w, nc_h,
        );
        // SAFETY: `hwnd` was validated by `IsWindow`; atomically updates outer window position and size.
        // If moving across mixed-DPI monitors updates the window's effective DPI, re-aligns outer
        // shadow margins once against the destination monitor's DPI.
        unsafe {
            let ok = SetWindowPos(hwnd, z_order, outer_x, outer_y, total_w, total_h, flags).is_ok();
            if ok {
                let post_dpi = query_window_dpi(hwnd);
                if super::should_realign_win32_mixed_dpi(pre_dpi, post_dpi) {
                    let post_pad = shadow_margin_for_hwnd(hwnd);
                    let (post_nc_w, post_nc_h) = non_client_size_delta(hwnd);
                    let (rx, ry, rw, rh) = super::compute_win32_outer_frame_for_visual(
                        phys_vis_x, phys_vis_y, vis_w, vis_h, post_pad, post_nc_w, post_nc_h,
                    );
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        rx,
                        ry,
                        rw,
                        rh,
                        SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOCOPYBITS,
                    );
                }
            }
            ok
        }
    }

    pub(super) fn flush_main_window_paint() {
        let Some(hwnd) = resolve_main_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` was validated by `IsWindow`; triggers a synchronous `WM_PAINT` to present
        // the freshly resized swapchain immediately when no GPUI `App` borrow is held.
        unsafe {
            let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_UPDATENOW);
        }
    }

    pub(super) fn predict_clamped_visual_origin(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<ScreenPoint>,
        phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        let hwnd = resolve_main_hwnd()?;
        let shadow_pad = shadow_margin_for_hwnd(hwnd);
        let vis_w = phys_visual_width.max(24);
        let vis_h = phys_visual_height.max(24);
        let edge_margin = phys_edge_margin.max(0);

        let mut current_rect = RECT::default();
        // SAFETY: Read-only `GetWindowRect` query on the live `hwnd`.
        if unsafe { GetWindowRect(hwnd, &mut current_rect).is_err() } {
            return None;
        }
        let preferred = preferred_visual_origin.unwrap_or((
            current_rect.left + shadow_pad,
            current_rect.top + shadow_pad,
        ));
        let target_work = preferred_visual_origin
            .and_then(|(px, py)| monitor_work_area_at_point(px, py))
            .or_else(|| monitor_work_area_for_window(hwnd));
        if let Some(work_area) = target_work {
            Some(clamp_origin_in_work_area(
                work_area,
                vis_w,
                vis_h,
                preferred,
                edge_margin,
            ))
        } else {
            Some(preferred)
        }
    }

    pub(super) fn resize_main_window_clamped(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<ScreenPoint>,
        phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        let hwnd = resolve_main_hwnd()?;
        let pre_dpi = query_window_dpi(hwnd);
        let shadow_pad = shadow_margin_for_hwnd(hwnd);
        let (nc_w, nc_h) = non_client_size_delta(hwnd);
        let vis_w = phys_visual_width.max(24);
        let vis_h = phys_visual_height.max(24);
        let edge_margin = phys_edge_margin.max(0);

        let mut current_rect = RECT::default();
        // SAFETY: Read-only `GetWindowRect` query on the live `hwnd`.
        if unsafe { GetWindowRect(hwnd, &mut current_rect).is_err() } {
            return None;
        }
        let preferred = preferred_visual_origin.unwrap_or((
            current_rect.left + shadow_pad,
            current_rect.top + shadow_pad,
        ));
        let target_work = preferred_visual_origin
            .and_then(|(px, py)| monitor_work_area_at_point(px, py))
            .or_else(|| monitor_work_area_for_window(hwnd));
        let (vis_x, vis_y) = if let Some(work_area) = target_work {
            clamp_origin_in_work_area(work_area, vis_w, vis_h, preferred, edge_margin)
        } else {
            preferred
        };
        let (outer_x, outer_y, total_w, total_h) = super::compute_win32_outer_frame_for_visual(
            vis_x, vis_y, vis_w, vis_h, shadow_pad, nc_w, nc_h,
        );

        // SAFETY: `hwnd` was validated by `IsWindow`; updates window bounds atomically via
        // `SetWindowPos` without changing z-order or focus. If crossing onto a mixed-DPI monitor
        // changes the window's effective DPI, re-aligns outer shadow margins once against the new DPI.
        unsafe {
            let ok = SetWindowPos(
                hwnd,
                None,
                outer_x,
                outer_y,
                total_w,
                total_h,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOCOPYBITS,
            )
            .is_ok();
            if ok {
                let post_dpi = query_window_dpi(hwnd);
                if super::should_realign_win32_mixed_dpi(pre_dpi, post_dpi) {
                    let post_pad = shadow_margin_for_hwnd(hwnd);
                    let (post_nc_w, post_nc_h) = non_client_size_delta(hwnd);
                    let (rx, ry, rw, rh) = super::compute_win32_outer_frame_for_visual(
                        vis_x, vis_y, vis_w, vis_h, post_pad, post_nc_w, post_nc_h,
                    );
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        rx,
                        ry,
                        rw,
                        rh,
                        SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOCOPYBITS,
                    );
                }
            }
        }
        Some((vis_x, vis_y))
    }

    pub(super) fn set_main_window_topmost(topmost: bool) {
        let Some(hwnd) = resolve_main_hwnd() else {
            return;
        };
        let z_insert = if topmost {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        // SAFETY: `hwnd` was validated by `IsWindow`; flags preserve geometry and avoid focus steal.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(z_insert),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }

    pub(super) fn set_main_window_visible(visible: bool) -> bool {
        if !visible {
            layered_curtain::hide_freeze_curtain();
        }
        let Some(hwnd) = resolve_main_hwnd() else {
            return false;
        };
        if !visible {
            let _ = layered_curtain::set_window_cloaked(hwnd, false);
        }
        let cmd = if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };
        // SAFETY: `hwnd` was validated by `IsWindow`; `ShowWindow(SW_SHOWNOACTIVATE / SW_HIDE)`
        // toggles resident visibility without destroying the surface or stealing external focus.
        unsafe {
            let _ = ShowWindow(hwnd, cmd);
        }
        true
    }

    pub(super) fn bring_main_window_to_front(keep_topmost: bool) {
        let Some(hwnd) = resolve_main_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` was validated by `IsWindow`; restores/shows the window only when needed,
        // promotes z-order without redundant `SetWindowPos` churn, and requests foreground focus.
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else if !IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
            if !keep_topmost {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_NOTOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }

    pub(super) fn show_main_window_no_activate(keep_topmost: bool) {
        let Some(hwnd) = resolve_main_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` was validated by `IsWindow`; shows and raises the window above the target
        // transient popup using `SW_SHOWNOACTIVATE` + `SWP_NOACTIVATE` without calling
        // `SetForegroundWindow` so focus-sensitive browser extension popups never self-dismiss.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
            if !keep_topmost {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_NOTOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
        }
    }

    pub(super) fn begin_native_window_drag() {
        post_nc_lbutton_down(HTCAPTION);
    }

    pub(super) fn begin_native_window_resize(edge: WindowResizeEdge) {
        let hit_test = match edge {
            WindowResizeEdge::Top => HTTOP,
            WindowResizeEdge::TopRight => HTTOPRIGHT,
            WindowResizeEdge::Right => HTRIGHT,
            WindowResizeEdge::BottomRight => HTBOTTOMRIGHT,
            WindowResizeEdge::Bottom => HTBOTTOM,
            WindowResizeEdge::BottomLeft => HTBOTTOMLEFT,
            WindowResizeEdge::Left => HTLEFT,
            WindowResizeEdge::TopLeft => HTTOPLEFT,
        };
        post_nc_lbutton_down(hit_test);
    }

    fn post_nc_lbutton_down(hit_test: u32) {
        let Some(hwnd) = resolve_main_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` was validated by `resolve_main_hwnd`; `GetCursorPos` reads the cursor;
        // `ReleaseCapture` + `PostMessageW` queues `WM_NCLBUTTONDOWN` asynchronously so GPUI
        // releases its active `App` RefCell borrow before Win32 enters its modal move/resize loop.
        unsafe {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let packed_pos =
                (((pt.y as i16 as u16) as usize) << 16) | ((pt.x as i16 as u16) as usize);
            let _ = ReleaseCapture();
            let _ = PostMessageW(
                Some(hwnd),
                WM_NCLBUTTONDOWN,
                WPARAM(hit_test as usize),
                LPARAM(packed_pos as isize),
            );
        }
    }

    #[cfg(test)]
    mod tests {
        use cbx_model::{SubclassChainTable, WindowRoleRegistry};
        use cbx_platform_shared::WindowFrameBackend;
        use windows::Win32::UI::WindowsAndMessaging::{WDA_EXCLUDEFROMCAPTURE, WDA_NONE};

        use super::*;
        use crate::ffi::win32_hwnd::display_affinity_for_capture_protection;
        use crate::window::WinWindowFrameBackend;

        #[test]
        fn shared_window_role_registry_enforces_five_role_mutual_exclusion() {
            let reg = WindowRoleRegistry::new();
            reg.register_with_liveness(WindowRole::Main, 1001, |_| true);
            reg.register_with_liveness(WindowRole::HoverPreview, 2002, |_| true);
            reg.register_with_liveness(WindowRole::TrayMenu, 3003, |_| true);
            reg.register_with_liveness(WindowRole::FreezeCurtain, 4004, |_| true);
            reg.register_with_liveness(WindowRole::PinSticker, 5005, |_| true);
            reg.register_with_liveness(WindowRole::PinSticker, 5006, |_| true);

            assert_eq!(reg.role_of(1001), Some(WindowRole::Main));
            assert_eq!(reg.role_of(2002), Some(WindowRole::HoverPreview));
            assert_eq!(reg.role_of(3003), Some(WindowRole::TrayMenu));
            assert_eq!(reg.role_of(4004), Some(WindowRole::FreezeCurtain));
            assert_eq!(reg.role_of(5005), Some(WindowRole::PinSticker));
            assert_eq!(reg.role_of(5006), Some(WindowRole::PinSticker));
            assert!(reg.is_reserved_for_other_role(2002, WindowRole::Main));
            assert!(!reg.is_reserved_for_other_role(1001, WindowRole::Main));
        }

        #[test]
        fn capture_protection_maps_affinity_and_remembers_desired_state_without_window() {
            assert_eq!(
                display_affinity_for_capture_protection(true),
                WDA_EXCLUDEFROMCAPTURE
            );
            assert_eq!(display_affinity_for_capture_protection(false), WDA_NONE);

            let backend = WinWindowFrameBackend::new();
            backend.reset_main_window();
            assert!(!backend.set_main_window_capture_protection(true));
            assert!(global_window_chrome().desired_capture_protection());
            assert!(!backend.set_main_window_capture_protection(false));
            assert!(!global_window_chrome().desired_capture_protection());
        }

        #[test]
        fn configure_custom_shadow_records_shared_chrome_metrics() {
            let backend = WinWindowFrameBackend::new();
            backend.reset_main_window();
            backend.configure_custom_shadow_window(52, 14);
            assert_eq!(global_window_chrome().main_shadow_margin_phys(96), 52);
            assert_eq!(global_window_chrome().main_corner_radius_phys(96), 14);
            assert_eq!(global_window_chrome().main_shadow_margin_phys(144), 78);
        }

        #[test]
        fn subclass_chain_table_retains_entries_across_reset_until_ncdestroy() {
            let table = SubclassChainTable::new();
            let wrapper_a = shadow_passthrough_wndproc as *const () as usize as isize;
            let wrapper_b = 0x2000_isize;
            table.register_wrapper_proc(wrapper_a);
            table.register_wrapper_proc(wrapper_b);

            assert!(table.try_begin_install(0x101, 0x5000, wrapper_a));
            table.finalize_install(0x101, 0x5000, 0x5000);
            assert!(!table.try_begin_install(0x101, 0x5000, wrapper_a));
            assert!(!table.try_begin_install(0x202, wrapper_a, wrapper_b));
            assert!(table.try_begin_install(0x202, 0x6000, wrapper_b));
            table.finalize_install(0x202, 0x6000, 0x6000);

            // Resetting main window role never touches active subclass forwarding entries.
            reset_main_window();
            assert_eq!(table.lookup(0x101), Some(0x5000));
            assert_eq!(table.lookup(0x202), Some(0x6000));

            assert_eq!(table.take_on_ncdestroy(0x101), Some(0x5000));
            assert_eq!(table.lookup(0x101), None);
            assert_eq!(table.lookup(0x202), Some(0x6000));
        }
    }
}

#[cfg(target_os = "windows")]
impl WindowFrameBackend for WinWindowFrameBackend {
    fn remember_main_window(&self) {
        frame::remember_main_window();
    }

    fn reset_main_window(&self) {
        frame::reset_main_window();
    }

    fn set_main_window_topmost(&self, topmost: bool) {
        frame::set_main_window_topmost(topmost);
    }

    fn set_main_window_visible(&self, visible: bool) -> bool {
        frame::set_main_window_visible(visible)
    }

    fn set_main_window_capture_protection(&self, enabled: bool) -> bool {
        frame::set_main_window_capture_protection(enabled)
    }

    fn bring_main_window_to_front(&self, keep_topmost: bool) {
        frame::bring_main_window_to_front(keep_topmost);
    }

    fn show_main_window_no_activate(&self, keep_topmost: bool) {
        frame::show_main_window_no_activate(keep_topmost);
    }

    fn set_main_window_no_activate_click(&self, enabled: bool) {
        frame::set_main_window_no_activate_click(enabled);
    }

    fn configure_custom_shadow_window(&self, phys_shadow_margin: i32, phys_corner_radius: i32) {
        frame::configure_custom_shadow_window(phys_shadow_margin, phys_corner_radius);
    }

    fn configure_pin_sticker_window(&self) {
        frame::configure_pin_sticker_window();
    }

    fn begin_native_window_drag(&self) {
        frame::begin_native_window_drag();
    }

    fn begin_native_window_resize(&self, edge: WindowResizeEdge) {
        frame::begin_native_window_resize(edge);
    }

    fn main_window_visual_rect(&self) -> Option<ScreenRect> {
        frame::main_window_visual_rect()
    }

    fn main_window_visual_origin(&self) -> Option<ScreenPoint> {
        frame::main_window_visual_origin()
    }

    fn move_main_window_visual_to(&self, phys_visual_x: i32, phys_visual_y: i32) -> bool {
        frame::move_main_window_visual_to(phys_visual_x, phys_visual_y)
    }

    fn apply_main_window_visual_bounds(
        &self,
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        topmost: Option<bool>,
    ) -> bool {
        frame::apply_main_window_visual_bounds(
            phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h, topmost,
        )
    }

    fn predict_clamped_visual_origin(
        &self,
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<ScreenPoint>,
        phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        frame::predict_clamped_visual_origin(
            phys_visual_width,
            phys_visual_height,
            preferred_visual_origin,
            phys_edge_margin,
        )
    }

    fn resize_main_window_clamped(
        &self,
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<ScreenPoint>,
        phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        frame::resize_main_window_clamped(
            phys_visual_width,
            phys_visual_height,
            preferred_visual_origin,
            phys_edge_margin,
        )
    }

    fn flush_main_window_paint(&self) {
        frame::flush_main_window_paint();
    }

    fn begin_atomic_window_transition(
        &self,
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        flush_before_capture: bool,
    ) -> bool {
        crate::ffi::layered_curtain::begin_atomic_window_transition(
            phys_vis_x,
            phys_vis_y,
            phys_vis_w,
            phys_vis_h,
            flush_before_capture,
        )
    }

    fn finish_atomic_window_transition(&self, wait_vsync: bool) {
        crate::ffi::layered_curtain::finish_atomic_window_transition(wait_vsync);
    }
}

#[cfg(not(target_os = "windows"))]
impl WindowFrameBackend for WinWindowFrameBackend {
    fn remember_main_window(&self) {}

    fn reset_main_window(&self) {}

    fn set_main_window_topmost(&self, _topmost: bool) {}

    fn set_main_window_visible(&self, _visible: bool) -> bool {
        false
    }

    fn set_main_window_capture_protection(&self, _enabled: bool) -> bool {
        false
    }

    fn bring_main_window_to_front(&self, _keep_topmost: bool) {}

    fn configure_custom_shadow_window(&self, _phys_shadow_margin: i32, _phys_corner_radius: i32) {}

    fn configure_pin_sticker_window(&self) {}

    fn begin_native_window_drag(&self) {}

    fn begin_native_window_resize(&self, _edge: WindowResizeEdge) {}

    fn main_window_visual_rect(&self) -> Option<ScreenRect> {
        None
    }

    fn move_main_window_visual_to(&self, _phys_visual_x: i32, _phys_visual_y: i32) -> bool {
        false
    }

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

    fn predict_clamped_visual_origin(
        &self,
        _phys_visual_width: i32,
        _phys_visual_height: i32,
        _preferred_visual_origin: Option<ScreenPoint>,
        _phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        None
    }

    fn resize_main_window_clamped(
        &self,
        _phys_visual_width: i32,
        _phys_visual_height: i32,
        _preferred_visual_origin: Option<ScreenPoint>,
        _phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        None
    }

    fn flush_main_window_paint(&self) {}

    fn begin_atomic_window_transition(
        &self,
        _phys_vis_x: i32,
        _phys_vis_y: i32,
        _phys_vis_w: i32,
        _phys_vis_h: i32,
        _flush_before_capture: bool,
    ) -> bool {
        false
    }

    fn finish_atomic_window_transition(&self, _wait_vsync: bool) {}
}

#[cfg(test)]
mod tests {
    use cbx_model::BASE_DPI;

    use super::*;

    #[test]
    fn counterexample_win32_mixed_dpi_realignment_triggers_on_100_to_200_dpi_move() {
        assert!(!should_realign_win32_mixed_dpi(BASE_DPI, BASE_DPI));
        assert!(should_realign_win32_mixed_dpi(96, 144));
        assert!(should_realign_win32_mixed_dpi(96, 192));
        assert!(should_realign_win32_mixed_dpi(192, 96));

        // Moving a 700x500 visual card from 100% DPI (14px shadow) to 200% DPI (28px shadow)
        // must re-expand the outer frame by 28px on each side so the visual rect stays pinned.
        let pre = compute_win32_outer_frame_for_visual(1920, 100, 700, 500, 14, 0, 0);
        let post = compute_win32_outer_frame_for_visual(1920, 100, 700, 500, 28, 0, 0);
        assert_eq!(pre, (1906, 86, 728, 528));
        assert_eq!(post, (1892, 72, 756, 556));
        assert_eq!(
            compute_win32_outer_origin_for_visual(1920, 100, 14),
            (1906, 86)
        );
        assert_eq!(
            compute_win32_outer_origin_for_visual(1920, 100, 28),
            (1892, 72)
        );
    }

    #[test]
    fn property_win32_outer_frame_insets_back_to_exact_visual_rect() {
        for pad in [0_i32, 14, 21, 28, 35] {
            for (nc_w, nc_h) in [(0_i32, 0_i32), (2, 2), (16, 39)] {
                for (vx, vy, vw, vh) in [
                    (-1920, -200, 360, 480),
                    (0, 0, 700, 500),
                    (2560, 120, 840, 620),
                ] {
                    let (ox, oy, ow, oh) =
                        compute_win32_outer_frame_for_visual(vx, vy, vw, vh, pad, nc_w, nc_h);
                    assert_eq!(ox + pad, vx);
                    assert_eq!(oy + pad, vy);
                    assert_eq!(ow - pad * 2 - nc_w, vw);
                    assert_eq!(oh - pad * 2 - nc_h, vh);
                }
            }
        }
    }

    #[test]
    fn counterexample_pin_sticker_style_filter_rejects_framed_dialogs_and_resizable_windows() {
        // Pure borderless WS_POPUP sticker passes.
        assert!(is_win32_pin_sticker_window_style(WIN32_WS_POPUP));
        // Standard overlapped / file-dialog / resizable window styles are rejected.
        assert!(!is_win32_pin_sticker_window_style(0));
        assert!(!is_win32_pin_sticker_window_style(
            WIN32_WS_POPUP | WIN32_WS_CAPTION
        ));
        assert!(!is_win32_pin_sticker_window_style(
            WIN32_WS_POPUP | WIN32_WS_DLGFRAME
        ));
        assert!(!is_win32_pin_sticker_window_style(
            WIN32_WS_POPUP | WIN32_WS_THICKFRAME
        ));
    }

    #[test]
    fn property_win32_main_track_bounds_always_dominate_min_track_and_scale_with_dpi() {
        for dpi in [96_u32, 120, 144, 192, 240] {
            for pad in [0_i32, 14, 28] {
                let min_outer = (360, 380);
                let (min_b, max_b) = compute_win32_main_track_bounds(min_outer, dpi, pad, (2, 2));
                assert_eq!(min_b, min_outer);
                assert!(max_b.0 >= min_b.0);
                assert!(max_b.1 >= min_b.1);
                let min_expected_w =
                    (f64::from(AppConfig::DUAL_WIDTH_MAX) * f64::from(dpi) / 96.0).ceil() as i32;
                assert!(max_b.0 >= min_expected_w);
            }
        }
    }
}
