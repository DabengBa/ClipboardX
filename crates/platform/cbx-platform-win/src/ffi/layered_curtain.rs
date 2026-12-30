//! Windows zero-tear atomic window transitions using DWM Cloak (`DWMWA_CLOAK`) paired with a
//! click-through layered freeze-frame curtain (`UpdateLayeredWindow`).

use std::sync::{Mutex, OnceLock};

use cbx_domain::WindowRole;
use cbx_platform_shared::{global_window_chrome, global_window_roles};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmFlush, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, BitBlt, CAPTUREBLT,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SRCCOPY, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GW_HWNDPREV, GWL_EXSTYLE, GetWindow, GetWindowLongPtrW,
    HTTRANSPARENT, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IsIconic, IsWindow, IsWindowVisible,
    RegisterClassExW, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
    SWP_SHOWWINDOW, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WM_ERASEBKGND,
    WM_NCHITTEST, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR};

use crate::ffi::win32_hwnd::{
    apply_capture_protection_to_hwnd, is_hwnd_live, resolve_main_hwnd, shadow_margin_for_hwnd,
};

unsafe extern "system" fn freeze_curtain_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_ERASEBKGND {
        return LRESULT(1);
    }
    if msg == WM_NCHITTEST {
        return LRESULT(HTTRANSPARENT as isize);
    }
    // SAFETY: Delegates all non-passthrough messages for the transient freeze curtain window.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn ensure_freeze_curtain_hwnd() -> Option<HWND> {
    let roles = global_window_roles();
    let cached = roles.get(WindowRole::FreezeCurtain);
    if cached != 0 {
        if is_hwnd_live(cached) {
            return Some(HWND(cached as *mut core::ffi::c_void));
        }
        roles.unregister(WindowRole::FreezeCurtain);
    }

    static CLASS_NAME_UTF16: [u16; 25] = [
        b'C' as u16,
        b'l' as u16,
        b'i' as u16,
        b'p' as u16,
        b'b' as u16,
        b'o' as u16,
        b'a' as u16,
        b'r' as u16,
        b'd' as u16,
        b'X' as u16,
        b'_' as u16,
        b'F' as u16,
        b'r' as u16,
        b'e' as u16,
        b'e' as u16,
        b'z' as u16,
        b'e' as u16,
        b'C' as u16,
        b'u' as u16,
        b'r' as u16,
        b't' as u16,
        b'a' as u16,
        b'i' as u16,
        b'n' as u16,
        0,
    ];
    static CLASS_REGISTERED: OnceLock<bool> = OnceLock::new();

    // SAFETY: Registers a minimal process-local Win32 popup window class once and creates a
    // hidden, click-through, non-activating layered window reused for zero-tear window swaps.
    unsafe {
        let hmodule = GetModuleHandleW(None).ok()?;
        let registered = *CLASS_REGISTERED.get_or_init(|| {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(freeze_curtain_wndproc),
                hInstance: hmodule.into(),
                lpszClassName: PCWSTR(CLASS_NAME_UTF16.as_ptr()),
                ..Default::default()
            };
            RegisterClassExW(&wc) != 0
        });
        if !registered {
            return None;
        }
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            PCWSTR(CLASS_NAME_UTF16.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(hmodule.into()),
            None,
        )
        .ok()?;
        if hwnd.0.is_null() {
            return None;
        }
        roles.register(WindowRole::FreezeCurtain, hwnd.0 as usize);
        if global_window_chrome().desired_capture_protection() {
            let _ = apply_capture_protection_to_hwnd(hwnd, true);
        }
        Some(hwnd)
    }
}

pub(crate) fn set_window_cloaked(hwnd: HWND, cloaked: bool) -> bool {
    let flag = BOOL::from(cloaked);
    // SAFETY: `hwnd` is a validated live window owned by this process; `DWMWA_CLOAK` takes a
    // `BOOL` pointer matching `size_of::<BOOL>()` bytes.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CLOAK,
            (&flag as *const BOOL).cast(),
            std::mem::size_of::<BOOL>() as u32,
        )
        .is_ok()
    }
}

pub(crate) fn hide_freeze_curtain() {
    let roles = global_window_roles();
    let cached = roles.get(WindowRole::FreezeCurtain);
    if cached == 0 {
        return;
    }
    let hwnd = HWND(cached as *mut core::ffi::c_void);
    // SAFETY: `IsWindow` validates the cached curtain HWND before hiding it via `ShowWindow`.
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = ShowWindow(hwnd, SW_HIDE);
        } else {
            roles.unregister(WindowRole::FreezeCurtain);
        }
    }
}

fn sync_curtain_topmost_band(curtain_hwnd: HWND, target_topmost: bool) {
    // SAFETY: Both `curtain_hwnd` and `target_topmost` apply strictly to our process-owned
    // freeze curtain. Win32 `SetWindowPos` cannot promote or demote across the topmost/non-topmost
    // Z-order boundary by passing a sibling HWND, so we align the band explicitly first.
    unsafe {
        let curtain_topmost =
            (GetWindowLongPtrW(curtain_hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0;
        if curtain_topmost != target_topmost {
            let band = if target_topmost {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            let _ = SetWindowPos(
                curtain_hwnd,
                Some(band),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }
}

fn show_curtain_directly_above_main(curtain_hwnd: HWND, main_hwnd: HWND) -> bool {
    // SAFETY: `curtain_hwnd` and `main_hwnd` are validated live handles owned by this process.
    // Places `curtain_hwnd` strictly above `main_hwnd` within the exact same topmost band.
    unsafe {
        let main_topmost =
            (GetWindowLongPtrW(main_hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0;
        sync_curtain_topmost_band(curtain_hwnd, main_topmost);

        let mut prev = GetWindow(main_hwnd, GW_HWNDPREV).ok();
        let same_band_prev = loop {
            match prev {
                Some(h) if !h.0.is_null() => {
                    if h == curtain_hwnd {
                        prev = GetWindow(h, GW_HWNDPREV).ok();
                        continue;
                    }
                    let h_topmost =
                        (GetWindowLongPtrW(h, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0;
                    if h_topmost == main_topmost {
                        break Some(h);
                    }
                    break None;
                }
                _ => break None,
            }
        };

        let z_insert = same_band_prev.unwrap_or(if main_topmost { HWND_TOPMOST } else { HWND_TOP });
        SetWindowPos(
            curtain_hwnd,
            Some(z_insert),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
        )
        .is_ok()
    }
}

#[derive(Default)]
struct CurtainOwner {
    generation: u64,
    window: Option<usize>,
}

impl CurtainOwner {
    fn acquire(&mut self, raw: usize) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.window = Some(raw);
        self.generation
    }

    fn take(&mut self, token: u64) -> Option<usize> {
        if self.generation != token {
            return None;
        }
        self.window.take()
    }

    fn retire(&mut self, raw: usize) -> bool {
        if self.window != Some(raw) {
            return false;
        }
        self.window = None;
        true
    }
}

static OWNER: Mutex<CurtainOwner> = Mutex::new(CurtainOwner {
    generation: 0,
    window: None,
});

fn owner() -> std::sync::MutexGuard<'static, CurtainOwner> {
    OWNER.lock().unwrap_or_else(|poison| poison.into_inner())
}

pub(crate) fn retire_destroyed_window(raw: usize) {
    let retired = owner().retire(raw);
    if retired {
        hide_freeze_curtain();
    }
}

pub(crate) fn cancel_transition() {
    let token = owner().generation;
    finish_atomic_window_transition(token, false);
}

pub(crate) fn begin_atomic_window_transition(
    phys_vis_x: i32,
    phys_vis_y: i32,
    phys_vis_w: i32,
    phys_vis_h: i32,
    flush_before_capture: bool,
) -> Option<u64> {
    let main_hwnd = resolve_main_hwnd()?;
    let shadow_pad = shadow_margin_for_hwnd(main_hwnd);
    let cap_x = phys_vis_x.checked_sub(shadow_pad)?;
    let cap_y = phys_vis_y.checked_sub(shadow_pad)?;
    let padding = shadow_pad.checked_mul(2)?;
    let cap_w = phys_vis_w.max(24).checked_add(padding)?;
    let cap_h = phys_vis_h.max(24).checked_add(padding)?;
    if !(1..=4096).contains(&cap_w) || !(1..=4096).contains(&cap_h) {
        return None;
    }
    cancel_transition();
    if resolve_main_hwnd() != Some(main_hwnd) {
        return None;
    }
    let token = {
        let mut state = owner();
        if state.window.is_some() {
            return None;
        }
        state.acquire(main_hwnd.0 as usize)
    };
    if !capture_curtain(
        token,
        main_hwnd,
        cap_x,
        cap_y,
        cap_w,
        cap_h,
        flush_before_capture,
    ) {
        let _ = owner().take(token);
        return None;
    }
    let state = owner();
    (state.generation == token && state.window.is_some()).then_some(token)
}

fn owns_curtain(token: u64, hwnd: HWND) -> bool {
    let state = owner();
    state.generation == token && state.window == Some(hwnd.0 as usize)
}

fn capture_curtain(
    token: u64,
    main_hwnd: HWND,
    cap_x: i32,
    cap_y: i32,
    cap_w: i32,
    cap_h: i32,
    flush_before_capture: bool,
) -> bool {
    // SAFETY: Validates `main_hwnd` visibility, ensures no stale curtain obscures the screen,
    // optionally flushes DWM so a just-presented frame is composed, snapshots its screen pixels
    // into a temporary 32bpp DIB, presents them synchronously onto the click-through layered
    // curtain directly above `main_hwnd`, waits one DWM composition cycle so the curtain is
    // latched before cloaking `main_hwnd`, and releases all GDI handles cleanly.
    unsafe {
        if !IsWindowVisible(main_hwnd).as_bool() || IsIconic(main_hwnd).as_bool() {
            return false;
        }
        let Some(curtain_hwnd) = ensure_freeze_curtain_hwnd() else {
            return false;
        };
        let mut need_flush = flush_before_capture;
        if IsWindowVisible(curtain_hwnd).as_bool() {
            let _ = ShowWindow(curtain_hwnd, SW_HIDE);
            let _ = set_window_cloaked(main_hwnd, false);
            need_flush = true;
        }
        if need_flush {
            let _ = DwmFlush();
        }

        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return false;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(None, screen_dc);
            return false;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: cap_w,
                biHeight: -cap_h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbm) = CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return false;
        };

        let old_obj = SelectObject(mem_dc, hbm.into());
        if old_obj.is_invalid() || old_obj.0.is_null() || (old_obj.0 as isize) == -1 {
            let _ = DeleteObject(hbm.into());
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return false;
        }
        let blit_ok = BitBlt(
            mem_dc,
            0,
            0,
            cap_w,
            cap_h,
            Some(screen_dc),
            cap_x,
            cap_y,
            SRCCOPY | CAPTUREBLT,
        )
        .is_ok();

        let layered_ok = if blit_ok {
            let pt_dst = POINT { x: cap_x, y: cap_y };
            let pt_src = POINT { x: 0, y: 0 };
            let sz = SIZE {
                cx: cap_w,
                cy: cap_h,
            };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: 0,
            };
            UpdateLayeredWindow(
                curtain_hwnd,
                Some(screen_dc),
                Some(&pt_dst),
                Some(&sz),
                Some(mem_dc),
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .is_ok()
        } else {
            false
        };

        let _ = SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(hbm.into());
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);

        if !layered_ok {
            return false;
        }

        if !owns_curtain(token, main_hwnd)
            || !show_curtain_directly_above_main(curtain_hwnd, main_hwnd)
        {
            return false;
        }

        // Wait one VSync so DWM latches the newly revealed layered curtain before cloaking
        // `main_hwnd`, preventing a single-frame empty cutout at VSync boundaries.
        let _ = DwmFlush();

        if !owns_curtain(token, main_hwnd) {
            return false;
        }
        if !set_window_cloaked(main_hwnd, true) {
            hide_freeze_curtain();
            return false;
        }
        true
    }
}

pub(crate) fn finish_atomic_window_transition(token: u64, wait_vsync: bool) {
    // Never hold the ownership lock across a reentrant window operation.
    let window = owner().take(token);
    let Some(raw) = window else { return };
    if is_hwnd_live(raw) {
        let _ = set_window_cloaked(HWND(raw as *mut core::ffi::c_void), false);
    }
    if wait_vsync {
        // SAFETY: DwmFlush waits for composition without accessing caller memory.
        unsafe {
            let _ = DwmFlush();
        }
    }
    if owner().generation == token {
        hide_freeze_curtain();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_or_superseded_curtain_cannot_release_a_reused_handle() {
        let mut state = CurtainOwner::default();
        let first = state.acquire(11);
        assert!(!state.retire(22));
        assert!(state.retire(11));
        let second = state.acquire(11);
        assert_eq!(state.take(first), None);
        let third = state.acquire(22);
        assert_eq!(state.take(second), None);
        assert!(!state.retire(11));
        assert_eq!(state.take(third), Some(22));
        assert_eq!(state.take(third), None);
    }

    #[test]
    fn atomic_window_transition_degrades_safely_without_main_window_or_oversized_bounds() {
        hide_freeze_curtain();
        global_window_roles().unregister(WindowRole::Main);
        assert!(begin_atomic_window_transition(100, 100, 328, 420, false).is_none());
        assert!(begin_atomic_window_transition(0, 0, 8192, 420, true).is_none());
        cancel_transition();
        hide_freeze_curtain();
    }

    #[test]
    fn freeze_curtain_window_supports_layered_dib_and_dwm_cloak_roundtrip() {
        let Some(curtain) = ensure_freeze_curtain_hwnd() else {
            eprintln!("SKIP: native curtain handle unavailable");
            return;
        };
        assert_eq!(
            global_window_roles().role_of(curtain.0 as usize),
            Some(WindowRole::FreezeCurtain)
        );

        // SAFETY: Operates strictly on our process-owned hidden `curtain` HWND and frees all GDI
        // handles before returning.
        unsafe {
            let screen_dc = GetDC(None);
            assert!(!screen_dc.is_invalid());
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            assert!(!mem_dc.is_invalid());
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: 16,
                    biHeight: -16,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let hbm = CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
            assert!(hbm.is_ok());
            if let Ok(hbm) = hbm {
                let old_obj = SelectObject(mem_dc, hbm.into());
                let pt_dst = POINT {
                    x: -32000,
                    y: -32000,
                };
                let pt_src = POINT { x: 0, y: 0 };
                let sz = SIZE { cx: 16, cy: 16 };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: 0,
                };
                let layered = UpdateLayeredWindow(
                    curtain,
                    Some(screen_dc),
                    Some(&pt_dst),
                    Some(&sz),
                    Some(mem_dc),
                    Some(&pt_src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );
                assert!(layered.is_ok());
                let _ = SelectObject(mem_dc, old_obj);
                let _ = DeleteObject(hbm.into());
            }
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
        }

        assert!(set_window_cloaked(curtain, true));
        assert!(set_window_cloaked(curtain, false));

        sync_curtain_topmost_band(curtain, true);
        // SAFETY: Read-only extended style query on our process-owned hidden `curtain` HWND.
        let is_topmost_after_promote =
            unsafe { (GetWindowLongPtrW(curtain, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0 };
        assert!(is_topmost_after_promote);

        sync_curtain_topmost_band(curtain, false);
        // SAFETY: Read-only extended style query on our process-owned hidden `curtain` HWND.
        let is_topmost_after_demote =
            unsafe { (GetWindowLongPtrW(curtain, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0 };
        assert!(!is_topmost_after_demote);

        hide_freeze_curtain();
        eprintln!("Native curtain DIB and cloak verified");
    }
}
