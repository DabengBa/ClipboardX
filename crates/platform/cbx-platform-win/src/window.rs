//! Windows Win32 and DWM window framing backend for the explicitly bound main floating panel and
//! pin-sticker windows, rounded-corner hit-test pass-through, capture exclusion, and zero-tear
//! atomic transitions.

use cbx_domain::{AppConfig, BASE_DPI, WindowRole};
#[cfg(target_os = "windows")]
use cbx_domain::{ScreenPoint, ScreenRect, WindowResizeEdge};
use cbx_platform_shared::{NativeWindowHandle, WindowFrameBackend};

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
    use crate::ffi::subclass_table::global_subclass_chain_table;
    use cbx_domain::{
        BASE_DPI, RoundedBox, ScreenPoint, ScreenRect, WindowResizeEdge, WindowRole,
        clamp_origin_in_work_area,
    };
    use cbx_platform_shared::{
        NativeWindowHandle, compute_min_track_outer_size, global_window_chrome,
        global_window_roles, main_window_interactive_box,
    };
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetWindowRect, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTLEFT,
        HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, HTTRANSPARENT, HWND_NOTOPMOST, HWND_TOPMOST,
        ICON_BIG, ICON_SMALL, IMAGE_ICON, IsIconic, IsWindowVisible, LR_DEFAULTSIZE, LR_SHARED,
        LoadImageW, MA_NOACTIVATE, MINMAXINFO, PostMessageW, SW_HIDE, SW_RESTORE, SW_SHOW,
        SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOMOVE, SWP_NOOWNERZORDER,
        SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetWindowPos, ShowWindow, WM_ACTIVATE,
        WM_ENTERSIZEMOVE, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_IME_NOTIFY,
        WM_MOUSEACTIVATE, WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_PAINT, WM_SETFOCUS,
        WM_SETICON,
    };
    use windows::core::PCWSTR;

    use crate::ffi::kbd_hook::{
        check_panel_text_ready, request_text_handoff_abort, waiting_for_panel,
    };

    use crate::ffi::layered_curtain;
    use crate::ffi::win32_hwnd::{
        apply_capture_protection_to_hwnd, bind_main_hwnd, compute_visual_rect_for_main_hwnd,
        corner_radius_for_hwnd, force_foreground_window, forward_to_original_wndproc,
        install_wndproc_subclass, is_hwnd_live, is_no_activate_click_mode,
        monitor_work_area_at_point, monitor_work_area_for_window, non_client_size_delta,
        query_window_dpi, resize_hit_slop_for_hwnd, resolve_main_hwnd, restore_main_keyboard_focus,
        set_no_activate_click_mode, shadow_margin_for_hwnd, suppress_dwm_frame_and_shadow,
    };

    pub(super) fn set_main_window_capture_protection(enabled: bool) -> bool {
        apply_capture_protection(
            global_window_chrome(),
            enabled,
            || {
                let roles = global_window_roles();
                roles.prune_pin_stickers(is_hwnd_live);
                let mut handles = roles.all_registered_handles();
                if let Some(main_hwnd) = resolve_main_hwnd() {
                    let main_raw = main_hwnd.0 as usize;
                    if main_raw != 0 && !handles.contains(&main_raw) {
                        handles.insert(0, main_raw);
                    }
                }
                handles
            },
            |raw, target_enabled| {
                if !is_hwnd_live(raw) {
                    return false;
                }
                let hwnd = HWND(raw as *mut core::ffi::c_void);
                apply_capture_protection_to_hwnd(hwnd, target_enabled)
            },
        )
    }

    pub(super) fn apply_capture_protection<H: IntoIterator<Item = usize>>(
        chrome: &cbx_platform_shared::WindowChromeMetrics,
        enabled: bool,
        handles: impl FnOnce() -> H,
        mut apply: impl FnMut(usize, bool) -> bool,
    ) -> bool {
        let targets: Vec<usize> = handles().into_iter().collect();
        if targets.is_empty() {
            chrome.set_desired_capture_protection(enabled);
            return false;
        }
        let prev_desired = chrome.desired_capture_protection();
        let mut succeeded = Vec::with_capacity(targets.len());
        let mut all_applied = true;
        for raw in targets {
            if apply(raw, enabled) {
                succeeded.push(raw);
            } else {
                all_applied = false;
            }
        }
        if all_applied {
            chrome.set_desired_capture_protection(enabled);
            true
        } else {
            if prev_desired != enabled {
                for raw in succeeded {
                    let _ = apply(raw, prev_desired);
                }
            }
            chrome.set_desired_capture_protection(prev_desired);
            false
        }
    }

    pub(super) fn set_main_window_no_activate_click(enabled: bool) {
        set_no_activate_click_mode(enabled);
    }

    fn ensure_main_hwnd_chrome_installed(hwnd: HWND) {
        let hwnd_raw = hwnd.0 as usize;
        let wrapper_addr = shadow_passthrough_wndproc as *const () as usize as isize;
        global_subclass_chain_table().register_wrapper_proc(wrapper_addr);
        if global_subclass_chain_table().lookup(hwnd_raw).is_some() {
            return;
        }

        // SAFETY: `hwnd` was validated by `is_hwnd_live`; disables DWM non-client shadow/border/rounding,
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

    pub(super) fn bind_window_role(role: WindowRole, handle: NativeWindowHandle) {
        let NativeWindowHandle::Win32Hwnd(nz) = handle else {
            return;
        };
        let raw = nz.get() as usize;
        match role {
            WindowRole::Main => {
                bind_main_hwnd(raw);
                if is_hwnd_live(raw) {
                    let hwnd = HWND(raw as *mut core::ffi::c_void);
                    ensure_main_hwnd_chrome_installed(hwnd);
                }
            }
            WindowRole::PinSticker => {
                global_window_roles().register_with_liveness(
                    WindowRole::PinSticker,
                    raw,
                    is_hwnd_live,
                );
                if is_hwnd_live(raw) {
                    let hwnd = HWND(raw as *mut core::ffi::c_void);
                    // SAFETY: `hwnd` was validated by `is_hwnd_live(raw)`.
                    unsafe {
                        apply_pin_sticker_chrome(hwnd);
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn unbind_window_role(role: WindowRole, expected: Option<NativeWindowHandle>) {
        let exp_raw = match expected {
            None => None,
            Some(NativeWindowHandle::Win32Hwnd(nz)) => Some(nz.get() as usize),
            Some(_) => return,
        };
        // Unregister only the active role binding; keep pending-destroy HWND entries in
        // `global_subclass_chain_table()` until `WM_NCDESTROY` finishes propagating to GPUI.
        let removed = global_window_roles().unbind_role(role, exp_raw);
        if removed && role == WindowRole::Main {
            set_no_activate_click_mode(false);
            global_window_chrome().set_main_os_size_move_active(false);
            layered_curtain::cancel_transition();
        }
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
        let result = unsafe { forward_to_original_wndproc(hwnd, msg, wparam, lparam) };
        if msg == WM_PAINT {
            check_panel_text_ready(hwnd);
        } else if affects_text_input(msg, wparam.0) {
            request_input_paint(hwnd);
        }
        result
    }

    const IMN_SETCONVERSIONMODE: usize = 0x0006;
    const IMN_SETOPENSTATUS: usize = 0x0008;

    fn request_input_paint(hwnd: HWND) {
        if waiting_for_panel() {
            // SAFETY: Only invalidate the panel. Let toolkit focus updates
            // finish before the queued paint publishes an input context.
            unsafe {
                let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE);
            }
        }
    }

    const fn affects_text_input(msg: u32, wparam: usize) -> bool {
        match msg {
            WM_SETFOCUS | WM_ACTIVATE => true,
            WM_IME_NOTIFY => matches!(wparam, IMN_SETCONVERSIONMODE | IMN_SETOPENSTATUS),
            _ => false,
        }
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
        ensure_main_hwnd_chrome_installed(hwnd);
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
            layered_curtain::cancel_transition();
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
        }
        // Passive capture swallowed the key that asked for activation, so the foreground lock
        // treats ClipboardX as a background process; `force_foreground_window` first makes it the
        // source of the latest input event.
        let promoted = force_foreground_window(hwnd);
        restore_main_keyboard_focus(hwnd);
        if promoted {
            request_input_paint(hwnd);
        } else {
            request_text_handoff_abort();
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

    /// Packs a screen point into the signed 16-bit `lParam` coordinates of `WM_NCLBUTTONDOWN`.
    ///
    /// Returns `None` when either coordinate lies outside the signed 16-bit range the message can
    /// carry, so the caller aborts instead of posting a click at a silently truncated position.
    pub(crate) fn pack_nc_lbutton_lparam(x: i32, y: i32) -> Option<usize> {
        let x = i16::try_from(x).ok()?;
        let y = i16::try_from(y).ok()?;
        Some(((y as u16 as usize) << 16) | (x as u16 as usize))
    }

    fn post_nc_lbutton_down(hit_test: u32) {
        let Some(hwnd) = resolve_main_hwnd() else {
            return;
        };
        // SAFETY: `hwnd` was validated by `resolve_main_hwnd`; `GetCursorPos` only writes `pt`.
        let mut pt = POINT::default();
        let cursor_read = unsafe { GetCursorPos(&mut pt) };
        {
            // A failed cursor query or an unrepresentable position must abort the native
            // resize: posting (0, 0) or a truncated point starts sizing from the wrong corner.
            if cursor_read.is_err() {
                return;
            }
        }
        let Some(packed_pos) = pack_nc_lbutton_lparam(pt.x, pt.y) else {
            return;
        };
        // SAFETY: `ReleaseCapture` + `PostMessageW` queues `WM_NCLBUTTONDOWN` asynchronously so
        // GPUI releases its active `App` RefCell borrow before Win32 enters its modal loop.
        unsafe {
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
        use crate::ffi::subclass_table::SubclassChainTable;
        use cbx_platform_shared::{WindowFrameBackend, WindowRoleRegistry};
        use windows::Win32::UI::WindowsAndMessaging::{WDA_EXCLUDEFROMCAPTURE, WDA_NONE};

        use super::*;
        use crate::ffi::win32_hwnd::display_affinity_for_capture_protection;
        use crate::window::WinWindowFrameBackend;

        #[test]
        fn counterexample_nc_lbutton_lparam_roundtrips_signed_16bit_points_and_rejects_overflow() {
            // Signed 16-bit packing round-trips exactly what `GET_X_LPARAM`/`GET_Y_LPARAM` decode.
            assert_eq!(
                pack_nc_lbutton_lparam(100, 200),
                Some((200usize << 16) | 100)
            );
            assert_eq!(
                pack_nc_lbutton_lparam(-5, -300),
                Some((0xFED4usize << 16) | 0xFFFB)
            );
            assert_eq!(
                pack_nc_lbutton_lparam(i16::MAX as i32, i16::MIN as i32),
                Some((0x8000usize << 16) | 0x7FFF)
            );

            // Coordinates the message cannot carry are rejected instead of truncated: the previous
            // `as i16` cast turned 40000 into -25536 and i32::MAX into -1.
            assert_eq!(pack_nc_lbutton_lparam(40_000, 0), None);
            assert_eq!(pack_nc_lbutton_lparam(-40_000, 0), None);
            assert_eq!(pack_nc_lbutton_lparam(0, i32::MAX), None);
            assert_eq!(pack_nc_lbutton_lparam(i32::MIN, 0), None);
        }

        #[test]
        fn shared_window_role_registry_enforces_seven_role_mutual_exclusion() {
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

            let chrome = cbx_platform_shared::WindowChromeMetrics::new();
            assert!(!apply_capture_protection(
                &chrome,
                true,
                || [],
                |_, _| false
            ));
            assert!(chrome.desired_capture_protection());
            assert!(!apply_capture_protection(
                &chrome,
                false,
                || [],
                |_, _| false
            ));
            assert!(!chrome.desired_capture_protection());
            let mut visited = Vec::new();
            assert!(apply_capture_protection(
                &chrome,
                true,
                || [1, 2, 3],
                |raw, desired| {
                    visited.push((raw, desired));
                    true
                }
            ));
            assert_eq!(visited, [(1, true), (2, true), (3, true)]);
            assert!(chrome.desired_capture_protection());
        }

        #[test]
        fn configure_custom_shadow_records_shared_chrome_metrics() {
            let backend = WinWindowFrameBackend::new();
            backend.unbind_window_role(WindowRole::Main, None);
            backend.configure_custom_shadow_window(52, 14);
            assert_eq!(global_window_chrome().main_shadow_margin_phys(96), 52);
            assert_eq!(global_window_chrome().main_corner_radius_phys(96), 14);
            assert_eq!(global_window_chrome().main_shadow_margin_phys(144), 78);
        }

        #[test]
        fn subclass_chain_table_retains_entries_across_unbind_until_ncdestroy() {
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

            // Unbinding main window role never touches active subclass forwarding entries.
            unbind_window_role(WindowRole::Main, None);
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
    fn bind_window_role(&self, role: WindowRole, handle: NativeWindowHandle) {
        frame::bind_window_role(role, handle);
    }

    fn unbind_window_role(&self, role: WindowRole, expected: Option<NativeWindowHandle>) {
        frame::unbind_window_role(role, expected);
    }

    fn is_native_window_alive(&self, handle: NativeWindowHandle) -> Option<bool> {
        match handle {
            NativeWindowHandle::Win32Hwnd(_) => {
                Some(crate::ffi::win32_hwnd::is_hwnd_live(handle.raw_token()))
            }
            _ => None,
        }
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
    ) -> Option<u64> {
        crate::ffi::layered_curtain::begin_atomic_window_transition(
            phys_vis_x,
            phys_vis_y,
            phys_vis_w,
            phys_vis_h,
            flush_before_capture,
        )
    }

    fn finish_atomic_window_transition(&self, token: u64, wait_vsync: bool) {
        crate::ffi::layered_curtain::finish_atomic_window_transition(token, wait_vsync);
    }
}

#[cfg(not(target_os = "windows"))]
impl WindowFrameBackend for WinWindowFrameBackend {
    fn bind_window_role(&self, role: WindowRole, handle: NativeWindowHandle) {
        if let NativeWindowHandle::Win32Hwnd(nz) = handle
            && matches!(role, WindowRole::Main | WindowRole::PinSticker)
        {
            cbx_platform_shared::global_window_roles().register(role, nz.get() as usize);
        }
    }

    fn unbind_window_role(&self, role: WindowRole, expected: Option<NativeWindowHandle>) {
        let exp_raw = match expected {
            None => None,
            Some(NativeWindowHandle::Win32Hwnd(nz)) => Some(nz.get() as usize),
            Some(_) => return,
        };
        let _ = cbx_platform_shared::global_window_roles().unbind_role(role, exp_raw);
    }
}

#[cfg(test)]
mod tests {
    use cbx_domain::BASE_DPI;
    use cbx_platform_shared::global_window_roles;

    use super::*;

    #[test]
    fn counterexample_win32_mixed_dpi_realignment_triggers_on_100_to_200_dpi_move() {
        assert!(!should_realign_win32_mixed_dpi(BASE_DPI, BASE_DPI));
        assert!(should_realign_win32_mixed_dpi(96, 144));
        assert!(should_realign_win32_mixed_dpi(96, 192));
        assert!(should_realign_win32_mixed_dpi(192, 96));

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
    fn counterexample_issue63_explicit_main_hwnd_bind_and_cas_unbind_never_clobber_successor() {
        let backend = WinWindowFrameBackend::new();
        let Some(old_h) = NativeWindowHandle::from_win32_isize(0x7010) else {
            return;
        };
        let Some(new_h) = NativeWindowHandle::from_win32_isize(0x7020) else {
            return;
        };
        backend.bind_window_role(WindowRole::Main, old_h);
        assert_eq!(global_window_roles().main_handle_lock_free(), 0x7010);

        backend.bind_window_role(WindowRole::Main, new_h);
        assert_eq!(global_window_roles().main_handle_lock_free(), 0x7020);

        // Stale unbind for `old_h` must NOT clear `new_h`.
        backend.unbind_window_role(WindowRole::Main, Some(old_h));
        assert_eq!(global_window_roles().main_handle_lock_free(), 0x7020);

        backend.unbind_window_role(WindowRole::Main, Some(new_h));
        assert_eq!(global_window_roles().main_handle_lock_free(), 0);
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

    #[cfg(target_os = "windows")]
    #[test]
    fn counterexample_capture_protection_rejects_main_window_failure_and_rolls_back_aux() {
        let chrome = cbx_platform_shared::WindowChromeMetrics::new();
        let mut calls: Vec<(usize, bool)> = Vec::new();
        let ok = frame::apply_capture_protection(
            &chrome,
            true,
            || vec![0x1001, 0x2002],
            |raw, desired| {
                calls.push((raw, desired));
                // Main window fails while auxiliary window succeeds.
                raw != 0x1001
            },
        );
        assert!(
            !ok,
            "auxiliary window success must not mask main window failure"
        );
        assert!(!chrome.desired_capture_protection());
        assert_eq!(
            calls,
            vec![(0x1001, true), (0x2002, true), (0x2002, false)],
            "successful auxiliary windows must be rolled back to prior state"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn property_capture_protection_succeeds_if_and_only_if_every_window_succeeds() {
        for count in 1_usize..=4 {
            let total_masks = 1_u32 << count;
            for mask in 0..total_masks {
                for (initial, target) in [(false, true), (true, false)] {
                    let chrome = cbx_platform_shared::WindowChromeMetrics::new();
                    chrome.set_desired_capture_protection(initial);
                    let handles: Vec<usize> = (0..count).map(|idx| 0x4000 + idx).collect();
                    let ok = frame::apply_capture_protection(
                        &chrome,
                        target,
                        || handles.clone(),
                        |raw, desired| {
                            if desired != target {
                                return true;
                            }
                            let idx = raw - 0x4000;
                            ((mask >> idx) & 1) == 1
                        },
                    );
                    let all_ok = mask == total_masks - 1;
                    assert_eq!(ok, all_ok);
                    assert_eq!(
                        chrome.desired_capture_protection(),
                        if all_ok { target } else { initial }
                    );
                }
            }
        }
    }
}
