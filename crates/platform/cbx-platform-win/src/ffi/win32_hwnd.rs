//! Shared Win32 window-handle liveness, DPI discovery, DWM non-client frame suppression,
//! per-HWND `WNDPROC` subclass chaining, monitor work-area queries, RAII handle/thread-input
//! guards, and main-window role resolution.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use cbx_model::{
    BASE_DPI, ScreenPoint, ScreenRect, WindowRole, global_subclass_chain_table,
    global_window_chrome, global_window_roles,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMNCRENDERINGPOLICY, DWMNCRP_DISABLED, DWMWA_BORDER_COLOR,
    DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::AttachThreadInput;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetAsyncKeyState};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, EnumWindows, GWL_EXSTYLE, GWL_STYLE, GWLP_WNDPROC,
    GetClientRect, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, IsWindow, IsWindowVisible, SetWindowDisplayAffinity,
    SetWindowLongPtrW, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WINDOW_DISPLAY_AFFINITY, WM_NCDESTROY,
    WNDPROC, WS_CAPTION, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_POPUP,
};
use windows::core::{BOOL, PCSTR, PCWSTR};

/// Encodes a UTF-8 string into a NUL-terminated UTF-16 buffer stripping embedded NUL code units.
pub(crate) fn encode_utf16_nul(text: &str) -> Vec<u16> {
    text.encode_utf16()
        .filter(|&unit| unit != 0)
        .chain(std::iter::once(0))
        .collect()
}

/// Queries whether a physical Win32 virtual key or mouse button is currently pressed.
pub(crate) fn is_vk_down(vk: i32) -> bool {
    // SAFETY: `GetAsyncKeyState` is a thread-safe read-only Win32 query inspecting the MSB down bit.
    let state = unsafe { GetAsyncKeyState(vk) };
    (state as u16 & 0x8000) != 0
}

/// RAII ownership guard closing a Win32 `HANDLE` unconditionally on scope exit.
pub(crate) struct OwnedHandle(HANDLE);

impl OwnedHandle {
    pub(crate) fn from_raw(handle: HANDLE) -> Option<Self> {
        if handle.0.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }

    pub(crate) fn as_raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is a valid Win32 handle uniquely owned by `OwnedHandle`.
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = HANDLE(std::ptr::null_mut());
        }
    }
}

/// RAII guard detaching temporary Win32 thread-input queue sharing on scope exit.
pub(crate) struct ThreadInputAttachGuard {
    from_tid: u32,
    to_tid: u32,
    attached: bool,
}

impl ThreadInputAttachGuard {
    pub(crate) fn try_attach(from_tid: u32, to_tid: u32) -> Self {
        let attached = if from_tid != 0 && to_tid != 0 && from_tid != to_tid {
            // SAFETY: Temporarily shares input state between two valid distinct Win32 thread IDs;
            // `Drop` unconditionally detaches if attachment succeeded.
            unsafe { AttachThreadInput(from_tid, to_tid, true).as_bool() }
        } else {
            false
        };
        Self {
            from_tid,
            to_tid,
            attached,
        }
    }
}

impl Drop for ThreadInputAttachGuard {
    fn drop(&mut self) {
        if self.attached {
            self.attached = false;
            // SAFETY: Pairs the successful `AttachThreadInput(..., true)` call in `try_attach`.
            unsafe {
                let _ = AttachThreadInput(self.from_tid, self.to_tid, false);
            }
        }
    }
}

/// Queries per-window DPI via dynamically resolved `user32!GetDpiForWindow`, falling back to `BASE_DPI`.
pub(crate) fn query_window_dpi(hwnd: HWND) -> u32 {
    type GetDpiForWindowFn = unsafe extern "system" fn(HWND) -> u32;
    static GET_DPI_FOR_WINDOW: OnceLock<Option<GetDpiForWindowFn>> = OnceLock::new();

    let func = *GET_DPI_FOR_WINDOW.get_or_init(|| {
        const USER32_UTF16: &[u16] = &[
            b'u' as u16,
            b's' as u16,
            b'e' as u16,
            b'r' as u16,
            b'3' as u16,
            b'2' as u16,
            b'.' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            0,
        ];
        // SAFETY: `user32.dll` is always loaded in GUI processes; `GetDpiForWindow` matches the
        // documented `UINT WINAPI GetDpiForWindow(HWND)` signature on Windows 10 1607+.
        unsafe {
            let module = GetModuleHandleW(PCWSTR(USER32_UTF16.as_ptr())).ok()?;
            let proc = GetProcAddress(module, PCSTR(c"GetDpiForWindow".as_ptr().cast()))?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                GetDpiForWindowFn,
            >(proc))
        }
    });

    match func {
        Some(f) => {
            // SAFETY: `f` is `user32!GetDpiForWindow`; Win32 returns 0 for invalid handles.
            let dpi = unsafe { f(hwnd) };
            if dpi == 0 { BASE_DPI } else { dpi }
        }
        None => BASE_DPI,
    }
}

pub(crate) fn shadow_margin_for_hwnd(hwnd: HWND) -> i32 {
    global_window_chrome().main_shadow_margin_phys(query_window_dpi(hwnd))
}

pub(crate) fn corner_radius_for_hwnd(hwnd: HWND) -> i32 {
    global_window_chrome().main_corner_radius_phys(query_window_dpi(hwnd))
}

pub(crate) fn resize_hit_slop_for_hwnd(hwnd: HWND) -> i32 {
    global_window_chrome().main_resize_hit_slop_phys(query_window_dpi(hwnd))
}

pub(crate) fn is_hwnd_live(raw: usize) -> bool {
    if raw == 0 {
        return false;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    // SAFETY: `IsWindow` is a read-only Win32 liveness check.
    unsafe { IsWindow(Some(hwnd)).as_bool() }
}

pub(crate) fn is_layered_window(hwnd: HWND) -> bool {
    // SAFETY: `GetWindowLongPtrW` is a read-only extended style query on `hwnd`.
    unsafe { (GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_LAYERED.0 as isize) != 0 }
}

pub(crate) fn is_substantial_live_hwnd(hwnd: HWND) -> bool {
    // SAFETY: `IsWindow` and `GetWindowRect` are read-only Win32 queries.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return false;
        }
        (rect.right - rect.left) >= 30 && (rect.bottom - rect.top) >= 30
    }
}

/// Pure filter distinguishing a real not-yet-shown borderless GPUI `WindowKind::PopUp` window
/// (`WS_POPUP` without `WS_CAPTION` and a real `>= 30x30` client area) from auxiliary hidden
/// message/lifecycle/tray-host windows (e.g. `WS_OVERLAPPED` or zero-client-area pump windows).
pub(crate) const fn is_hidden_borderless_popup_candidate(
    style: u32,
    client_w: i32,
    client_h: i32,
) -> bool {
    (style & WS_POPUP.0) != 0 && (style & WS_CAPTION.0) == 0 && client_w >= 30 && client_h >= 30
}

/// Returns the client area (`w * h`) when `hwnd` is a live, not-yet-shown borderless GPUI popup
/// window (`WS_POPUP`, no `WS_CAPTION`, client rect `>= 30x30`), rejecting hidden auxiliary
/// message/lifecycle/tray windows.
pub(crate) fn is_substantial_hidden_popup_hwnd(hwnd: HWND) -> Option<i64> {
    // SAFETY: `IsWindow`, `GetWindowLongPtrW`, and `GetClientRect` are read-only Win32 queries.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let mut cr = RECT::default();
        if GetClientRect(hwnd, &mut cr).is_err() {
            return None;
        }
        let cw = cr.right - cr.left;
        let ch = cr.bottom - cr.top;
        if is_hidden_borderless_popup_candidate(style, cw, ch) {
            Some(i64::from(cw) * i64::from(ch))
        } else {
            None
        }
    }
}

pub(crate) fn is_substantial_visible_hwnd(hwnd: HWND) -> Option<i64> {
    // SAFETY: `IsWindow`, `IsWindowVisible`, and `GetWindowRect` are read-only Win32 queries.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        if w >= 30 && h >= 30 {
            Some(i64::from(w) * i64::from(h))
        } else {
            None
        }
    }
}

pub(crate) fn non_client_size_delta(hwnd: HWND) -> (i32, i32) {
    let mut wr = RECT::default();
    let mut cr = RECT::default();
    // SAFETY: `hwnd` was validated by `IsWindow`; both queries populate stack `RECT`s.
    if unsafe { GetWindowRect(hwnd, &mut wr).is_ok() && GetClientRect(hwnd, &mut cr).is_ok() } {
        let win_w = (wr.right - wr.left).max(0);
        let win_h = (wr.bottom - wr.top).max(0);
        let cli_w = (cr.right - cr.left).max(0);
        let cli_h = (cr.bottom - cr.top).max(0);
        ((win_w - cli_w).max(0), (win_h - cli_h).max(0))
    } else {
        (0, 0)
    }
}

pub(crate) const fn display_affinity_for_capture_protection(
    enabled: bool,
) -> WINDOW_DISPLAY_AFFINITY {
    if enabled {
        WDA_EXCLUDEFROMCAPTURE
    } else {
        WDA_NONE
    }
}

pub(crate) fn apply_capture_protection_to_hwnd(hwnd: HWND, enabled: bool) -> bool {
    let affinity = display_affinity_for_capture_protection(enabled);
    // SAFETY: `hwnd` is a live top-level window belonging to the current process;
    // `SetWindowDisplayAffinity` atomically updates OS screen-capture exclusion.
    unsafe { SetWindowDisplayAffinity(hwnd, affinity).is_ok() }
}

pub(crate) fn apply_no_activate_exstyle(hwnd: HWND, enabled: bool) {
    // SAFETY: `hwnd` is a live top-level window owned by the current process; updates only the
    // `WS_EX_NOACTIVATE` bit in `GWL_EXSTYLE` so passive overlay clicks and drags never trigger
    // `WM_ACTIVATEAPP(FALSE)` on focus-sensitive external popups such as IDEA Search Everywhere.
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let bit = WS_EX_NOACTIVATE.0 as isize;
        let next = if enabled { cur | bit } else { cur & !bit };
        if next != cur {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
        }
    }
}

pub(crate) fn register_main_hwnd(raw: usize) {
    global_window_roles().register(WindowRole::Main, raw);
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    if global_window_chrome().desired_capture_protection() {
        let _ = apply_capture_protection_to_hwnd(hwnd, true);
    }
    apply_no_activate_exstyle(hwnd, is_no_activate_click_mode());
}

/// Selects the authoritative main window candidate from a Win32 `EnumWindows` pass, preferring
/// the largest substantial visible top-level window and falling back to the largest substantial
/// live (not-yet-shown) top-level window during non-activating cold startup.
pub(crate) const fn select_best_main_hwnd_candidate(
    best_visible: usize,
    best_hidden: usize,
) -> Option<usize> {
    if best_visible != 0 {
        Some(best_visible)
    } else if best_hidden != 0 {
        Some(best_hidden)
    } else {
        None
    }
}

/// Discovers and registers the current process's main floating window handle under `WindowRole::Main`.
pub(crate) fn remember_main_window_hwnd() {
    let roles = global_window_roles();
    let cached = roles.get(WindowRole::Main);
    if cached != 0 {
        let cached_hwnd = HWND(cached as *mut core::ffi::c_void);
        if !roles.is_reserved_for_other_role(cached, WindowRole::Main)
            && is_substantial_live_hwnd(cached_hwnd)
        {
            return;
        }
        roles.unregister(WindowRole::Main);
    }

    let self_pid = std::process::id();

    // SAFETY: Queries the active/foreground window of the current process and validates
    // process ownership via `GetWindowThreadProcessId` before caching the HWND.
    unsafe {
        let mut hwnd = GetActiveWindow();
        if hwnd.0.is_null() {
            hwnd = GetForegroundWindow();
        }
        if !hwnd.0.is_null() {
            let raw = hwnd.0 as usize;
            if !roles.is_reserved_for_other_role(raw, WindowRole::Main) && !is_layered_window(hwnd)
            {
                let mut pid: u32 = 0;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid == self_pid && is_substantial_visible_hwnd(hwnd).is_some() {
                    register_main_hwnd(raw);
                    return;
                }
            }
        }
    }

    struct MainFinder {
        self_pid: u32,
        best_visible_hwnd: usize,
        best_visible_area: i64,
        best_hidden_hwnd: usize,
        best_hidden_area: i64,
    }

    unsafe extern "system" fn enum_main(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to the stack-pinned `MainFinder` for the duration of `EnumWindows`.
        let finder = unsafe { &mut *(lparam.0 as *mut MainFinder) };
        let raw = hwnd.0 as usize;
        if global_window_roles().is_reserved_for_other_role(raw, WindowRole::Main)
            || is_layered_window(hwnd)
        {
            return BOOL(1);
        }
        let mut pid: u32 = 0;
        // SAFETY: `pid` is a valid stack mutable u32.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid != finder.self_pid {
            return BOOL(1);
        }
        if let Some(area) = is_substantial_visible_hwnd(hwnd) {
            if area > finder.best_visible_area {
                finder.best_visible_area = area;
                finder.best_visible_hwnd = raw;
            }
        } else if let Some(area) = is_substantial_hidden_popup_hwnd(hwnd)
            && area > finder.best_hidden_area
        {
            finder.best_hidden_area = area;
            finder.best_hidden_hwnd = raw;
        }
        BOOL(1)
    }

    let mut finder = MainFinder {
        self_pid,
        best_visible_hwnd: 0,
        best_visible_area: 0,
        best_hidden_hwnd: 0,
        best_hidden_area: 0,
    };
    // SAFETY: `enum_main` executes synchronously while `finder` lives on the stack.
    let _ = unsafe {
        EnumWindows(
            Some(enum_main),
            LPARAM(&mut finder as *mut MainFinder as isize),
        )
    };
    if let Some(best) =
        select_best_main_hwnd_candidate(finder.best_visible_hwnd, finder.best_hidden_hwnd)
    {
        register_main_hwnd(best);
    }
}

/// Resolves the live `WindowRole::Main` handle without triggering `EnumWindows` auto-discovery.
pub(crate) fn resolve_registered_main_hwnd() -> Option<HWND> {
    let roles = global_window_roles();
    let raw = roles.get(WindowRole::Main);
    if raw == 0 {
        return None;
    }
    if is_hwnd_live(raw) {
        Some(HWND(raw as *mut core::ffi::c_void))
    } else {
        roles.unregister(WindowRole::Main);
        None
    }
}

/// Returns `true` without `EnumWindows` when the registered main HWND is currently live and visible.
pub(crate) fn is_registered_main_hwnd_visible() -> bool {
    resolve_registered_main_hwnd().is_some_and(|hwnd| {
        // SAFETY: `hwnd` was validated by `is_hwnd_live`; `IsWindowVisible` is a read-only query.
        unsafe { IsWindowVisible(hwnd).as_bool() }
    })
}

/// Resolves the live `WindowRole::Main` handle, running auto-discovery once if currently unset.
pub(crate) fn resolve_main_hwnd() -> Option<HWND> {
    if global_window_roles().get(WindowRole::Main) == 0 {
        remember_main_window_hwnd();
    }
    resolve_registered_main_hwnd()
}

/// Computes the inner visual screen rectangle `(left, top, right, bottom)` for a live main HWND.
pub(crate) fn compute_visual_rect_for_main_hwnd(hwnd: HWND) -> Option<ScreenRect> {
    let shadow_pad = shadow_margin_for_hwnd(hwnd);
    let (nc_w, nc_h) = non_client_size_delta(hwnd);
    let mut rect = RECT::default();
    // SAFETY: `hwnd` was validated by `IsWindow`; `GetWindowRect` populates `rect`.
    if unsafe { GetWindowRect(hwnd, &mut rect).is_ok() } {
        Some((
            rect.left + shadow_pad,
            rect.top + shadow_pad,
            rect.right - shadow_pad - nc_w,
            rect.bottom - shadow_pad - nc_h,
        ))
    } else {
        None
    }
}

pub(crate) fn cursor_screen_pos() -> Option<ScreenPoint> {
    let mut pt = POINT::default();
    // SAFETY: `GetCursorPos` writes physical screen cursor coordinates into a stack `POINT`.
    if unsafe { GetCursorPos(&mut pt).is_ok() } {
        Some((pt.x, pt.y))
    } else {
        None
    }
}

pub(crate) fn monitor_work_area_at_point(phys_x: i32, phys_y: i32) -> Option<ScreenRect> {
    let pt = POINT {
        x: phys_x,
        y: phys_y,
    };
    // SAFETY: Read-only Win32 monitor lookup for `(phys_x, phys_y)`.
    unsafe {
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let w = info.rcWork;
            Some((w.left, w.top, w.right, w.bottom))
        } else {
            None
        }
    }
}

pub(crate) fn monitor_work_area_for_window(hwnd: HWND) -> Option<ScreenRect> {
    // SAFETY: Read-only Win32 monitor lookup for a live `hwnd`.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let w = info.rcWork;
            Some((w.left, w.top, w.right, w.bottom))
        } else {
            None
        }
    }
}

/// Queries per-monitor effective DPI scale factor (`1.0` = 96 DPI) at `(phys_x, phys_y)` via
/// dynamically resolved `shcore!GetDpiForMonitor` (`MDT_EFFECTIVE_DPI = 0`).
pub(crate) fn monitor_scale_factor_at_point(phys_x: i32, phys_y: i32) -> Option<f32> {
    type GetDpiForMonitorFn = unsafe extern "system" fn(HMONITOR, i32, *mut u32, *mut u32) -> i32;
    static GET_DPI_FOR_MONITOR: OnceLock<Option<GetDpiForMonitorFn>> = OnceLock::new();

    let func = (*GET_DPI_FOR_MONITOR.get_or_init(|| {
        const SHCORE_UTF16: &[u16] = &[
            b's' as u16,
            b'h' as u16,
            b'c' as u16,
            b'o' as u16,
            b'r' as u16,
            b'e' as u16,
            b'.' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            0,
        ];
        // SAFETY: `LoadLibraryW("shcore.dll")` + `GetProcAddress("GetDpiForMonitor")` dynamically
        // resolves the Windows 8.1+ per-monitor DPI query without hard import assumptions.
        unsafe {
            let module = GetModuleHandleW(PCWSTR(SHCORE_UTF16.as_ptr()))
                .or_else(|_| LoadLibraryW(PCWSTR(SHCORE_UTF16.as_ptr())))
                .ok()?;
            let proc = GetProcAddress(module, PCSTR(c"GetDpiForMonitor".as_ptr().cast()))?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                GetDpiForMonitorFn,
            >(proc))
        }
    }))?;

    let pt = POINT {
        x: phys_x,
        y: phys_y,
    };
    // SAFETY: `MonitorFromPoint` returns a valid `HMONITOR` handle and `GetDpiForMonitor` writes
    // effective horizontal/vertical DPI into stack `u32` variables (`S_OK == 0`).
    unsafe {
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if monitor.is_invalid() {
            return None;
        }
        let mut dpi_x: u32 = 0;
        let mut dpi_y: u32 = 0;
        if func(monitor, 0, &mut dpi_x, &mut dpi_y) == 0 && dpi_x > 0 {
            let scale = dpi_x as f32 / BASE_DPI as f32;
            scale.is_finite().then(|| scale.clamp(0.5, 4.0))
        } else {
            None
        }
    }
}

/// Disables OS DWM non-client shadow, system rounding, and 1px rectangular border so custom
/// transparent shadows fade cleanly without rectangular frame artifacts.
///
/// # Safety
/// `hwnd` must be a live Win32 window handle belonging to the current process.
pub(crate) unsafe fn suppress_dwm_frame_and_shadow(hwnd: HWND) {
    const DWM_COLOR_NONE: u32 = 0xFFFF_FFFE;
    let nc_policy: DWMNCRENDERINGPOLICY = DWMNCRP_DISABLED;
    // SAFETY: Caller guarantees `hwnd` is live; stack attribute pointers match byte sizes.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            (&nc_policy as *const DWMNCRENDERINGPOLICY).cast(),
            std::mem::size_of::<DWMNCRENDERINGPOLICY>() as u32,
        );
        let corner_pref: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner_pref as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&DWM_COLOR_NONE as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

static NO_ACTIVATE_CLICK_MODE: AtomicBool = AtomicBool::new(false);

/// Controls whether Win32 mouse clicks and borderless drags on the main ClipboardX surface
/// return `MA_NOACTIVATE` and carry `WS_EX_NOACTIVATE` so external focus-sensitive popups stay open.
pub(crate) fn set_no_activate_click_mode(enabled: bool) {
    NO_ACTIVATE_CLICK_MODE.store(enabled, Ordering::Release);
    if let Some(hwnd) = resolve_registered_main_hwnd() {
        apply_no_activate_exstyle(hwnd, enabled);
    }
}

/// Returns whether non-activating click passthrough is currently armed across ClipboardX HWNDs.
pub(crate) fn is_no_activate_click_mode() -> bool {
    NO_ACTIVATE_CLICK_MODE.load(Ordering::Acquire)
}

/// Installs `wrapper_proc` on `hwnd` at most once using the shared [`SubclassChainTable`].
///
/// # Safety
/// `hwnd` must be a live Win32 window handle belonging to the current process, and `wrapper_proc`
/// must be a valid `WNDPROC` function address.
pub(crate) unsafe fn install_wndproc_subclass(hwnd: HWND, wrapper_proc: isize) {
    let hwnd_raw = hwnd.0 as usize;
    let table = global_subclass_chain_table();
    table.register_wrapper_proc(wrapper_proc);
    // SAFETY: Caller guarantees `hwnd` is live; `GetWindowLongPtrW` is a read-only query.
    let current_proc = unsafe { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) };
    if !table.try_begin_install(hwnd_raw, current_proc, wrapper_proc) {
        return;
    }
    // SAFETY: Caller guarantees `hwnd` is live and `wrapper_proc` is a valid `WNDPROC`.
    let prev = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, wrapper_proc) };
    table.finalize_install(hwnd_raw, prev, current_proc);
}

/// Forwards a message to the original toolkit `WNDPROC` and retires the entry after `WM_NCDESTROY`.
///
/// # Safety
/// Must only be invoked from a Win32 `WNDPROC` callback for `hwnd`.
pub(crate) unsafe fn forward_to_original_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let hwnd_raw = hwnd.0 as usize;
    let table = global_subclass_chain_table();
    let result = if let Some(orig_ptr) = table.lookup(hwnd_raw) {
        // SAFETY: `orig_ptr` was captured from `GWLP_WNDPROC` for this exact `hwnd` and remains
        // valid through the completion of `WM_NCDESTROY`.
        unsafe {
            let orig: WNDPROC = std::mem::transmute(orig_ptr);
            CallWindowProcW(orig, hwnd, msg, wparam, lparam)
        }
    } else {
        // SAFETY: Standard Win32 fallback when no subclass entry is active for `hwnd`.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    };
    if msg == WM_NCDESTROY {
        let _ = table.take_on_ncdestroy(hwnd_raw);
    }
    result
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::{WS_CAPTION, WS_OVERLAPPED, WS_POPUP};

    use super::{is_hidden_borderless_popup_candidate, select_best_main_hwnd_candidate};

    #[test]
    fn counterexample_cold_start_non_activating_hidden_main_hwnd_is_registered_when_visible_absent()
    {
        assert_eq!(select_best_main_hwnd_candidate(0, 0x2048), Some(0x2048));
        assert_eq!(
            select_best_main_hwnd_candidate(0x1024, 0x2048),
            Some(0x1024)
        );
        assert_eq!(select_best_main_hwnd_candidate(0, 0), None);
    }

    #[test]
    fn counterexample_hidden_hwnd_filter_rejects_lifecycle_and_hotkey_pump_auxiliary_windows() {
        // Desktop lifecycle host (`WS_OVERLAPPED`, 0x0 client rect despite 136x39 outer frame).
        assert!(!is_hidden_borderless_popup_candidate(WS_OVERLAPPED.0, 0, 0));
        assert!(!is_hidden_borderless_popup_candidate(
            WS_OVERLAPPED.0,
            136,
            39
        ));
        // Keyboard hook pump window (`WS_POPUP`, 0x0 client rect).
        assert!(!is_hidden_borderless_popup_candidate(WS_POPUP.0, 0, 0));
        // Framed dialog (`WS_POPUP | WS_CAPTION`).
        assert!(!is_hidden_borderless_popup_candidate(
            WS_POPUP.0 | WS_CAPTION.0,
            400,
            300
        ));
        // Real borderless GPUI main/popup window prior to `ShowWindow`.
        assert!(is_hidden_borderless_popup_candidate(WS_POPUP.0, 760, 520));
        assert!(is_hidden_borderless_popup_candidate(WS_POPUP.0, 236, 296));
    }
}
