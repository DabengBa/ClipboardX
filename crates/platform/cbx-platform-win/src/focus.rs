//! Windows Win32 foreground focus tracking, root-owner/PID/IME anchor context equivalence,
//! UAC target elevation probing, native text caret discovery, fullscreen app detection, and
//! explicitly bound hover-preview / transient popup coordination.

#[cfg(any(target_os = "windows", test))]
use cbx_domain::ScreenRect;
#[cfg(target_os = "windows")]
use cbx_domain::{ActiveWindowInfo, HoverPopupPlacement};
use cbx_domain::{ForegroundWindowToken, PlatformError, WindowRole};
use cbx_platform_shared::{NativeWindowHandle, WindowFocusBackend};

/// Windows native implementation of [`WindowFocusBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct WinWindowFocusBackend;

impl WinWindowFocusBackend {
    pub const fn new() -> Self {
        Self
    }
}

/// Pure cross-platform predicate classifying whether a foreground window represents a true
/// fullscreen session (exclusive D3D, presentation mode, or borderless fullscreen video/game)
/// without misclassifying Windows Focus Assist (`QUNS_BUSY`), desktop wallpaper hosts, taskbars,
/// or standard captioned maximized office windows.
#[cfg(any(target_os = "windows", test))]
fn is_true_fullscreen_foreground(
    quns_d3d_or_presentation: bool,
    is_own_or_shell_window: bool,
    is_visible_and_not_iconic: bool,
    has_caption_and_maximized: bool,
    window_rect: ScreenRect,
    monitor_rect: ScreenRect,
) -> bool {
    if quns_d3d_or_presentation {
        return true;
    }
    if is_own_or_shell_window || !is_visible_and_not_iconic || has_caption_and_maximized {
        return false;
    }
    if monitor_rect.2 <= monitor_rect.0 || monitor_rect.3 <= monitor_rect.1 {
        return false;
    }
    window_rect.0 <= monitor_rect.0
        && window_rect.1 <= monitor_rect.1
        && window_rect.2 >= monitor_rect.2
        && window_rect.3 >= monitor_rect.3
}

/// Filters raw Win32 foreground window probes so ClipboardX never captures null handles or its
/// own process/registered windows as external paste targets (matching macOS and Linux X11).
pub const fn accepts_external_win32_window(
    hwnd_raw: usize,
    fg_pid: u32,
    self_pid: u32,
    is_registered_own_role: bool,
) -> bool {
    hwnd_raw != 0 && fg_pid != 0 && fg_pid != self_pid && !is_registered_own_role
}

/// Returns `true` when Win32 `style` / `exstyle` flags identify an auxiliary borderless popup or
/// tool surface (such as Edge Omnibox/Autofill/Extension popups or IDE IntelliSense popups) rather
/// than an independent captioned top-level application window.
pub const fn is_win32_auxiliary_popup_style(style: u32, exstyle: u32) -> bool {
    const WS_POPUP_BIT: u32 = 0x8000_0000;
    const WS_CAPTION_BITS: u32 = 0x00C0_0000;
    const WS_EX_TOOLWINDOW_BIT: u32 = 0x0000_0080;
    const WS_EX_NOACTIVATE_BIT: u32 = 0x0800_0000;
    ((style & WS_POPUP_BIT) != 0 && (style & WS_CAPTION_BITS) == 0)
        || (exstyle & (WS_EX_TOOLWINDOW_BIT | WS_EX_NOACTIVATE_BIT)) != 0
}

/// Returns `true` when `(class_name, exe_stem)` identifies a transient Windows IME / text-input
/// candidate host (`IME`, `MSCTFIME UI`, or `TextInputHost.exe`).
pub fn is_windows_ime_auxiliary_window(class_name: &str, exe_stem: Option<&str>) -> bool {
    let cls = class_name.trim();
    cls.eq_ignore_ascii_case("IME")
        || cls.eq_ignore_ascii_case("MSCTFIME UI")
        || exe_stem.is_some_and(|stem| {
            let s = stem.trim();
            s.eq_ignore_ascii_case("TextInputHost")
                || s.eq_ignore_ascii_case("chsime")
                || s.eq_ignore_ascii_case("imjp15k")
        })
}

/// Snapshot comparing a captured external anchor `HWND` with the live Win32 foreground `HWND`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Win32AnchorContextSample {
    pub anchor_raw: usize,
    pub anchor_is_live: bool,
    pub anchor_root_owner: usize,
    pub anchor_pid: u32,
    pub fg_raw: usize,
    pub fg_root_owner: usize,
    pub fg_pid: u32,
    pub self_pid: u32,
    pub fg_is_own_role: bool,
    pub fg_is_same_pid_popup_or_tool: bool,
    pub fg_is_ime_auxiliary: bool,
}

/// Evaluates whether the external editing context represented by `anchor_raw` remains active on
/// screen for passive-overlay lifetime tracking.
///
/// Tolerates:
/// 1. Exact foreground `HWND` identity;
/// 2. Sub-millisecond transient `NULL` `GetForegroundWindow()` handoffs while `anchor_is_live`;
/// 3. Owned child/popup dialogs sharing the same `GA_ROOTOWNER`;
/// 4. Unowned auxiliary popups (`WS_POPUP` without `WS_CAPTION` or `WS_EX_TOOLWINDOW`, such as
///    Chromium/Edge Omnibox & extension popups) belonging to the same external PID, while still
///    treating a second independent captioned browser window in the same PID as a context switch;
/// 5. Transient Windows IME / `TextInputHost.exe` candidate popups while `anchor_is_live`.
pub const fn is_win32_anchor_context_active(s: Win32AnchorContextSample) -> bool {
    if s.anchor_raw == 0 || !s.anchor_is_live {
        return false;
    }
    if s.fg_raw == 0 {
        return true;
    }
    if s.fg_raw == s.anchor_raw {
        return true;
    }
    if s.fg_is_own_role || (s.fg_pid != 0 && s.fg_pid == s.self_pid) {
        return false;
    }
    let anchor_root = if s.anchor_root_owner != 0 {
        s.anchor_root_owner
    } else {
        s.anchor_raw
    };
    let fg_root = if s.fg_root_owner != 0 {
        s.fg_root_owner
    } else {
        s.fg_raw
    };
    if fg_root == anchor_root || fg_root == s.anchor_raw || s.fg_raw == anchor_root {
        return true;
    }
    if s.fg_pid != 0
        && s.fg_pid == s.anchor_pid
        && s.anchor_pid != s.self_pid
        && s.fg_is_same_pid_popup_or_tool
    {
        return true;
    }
    s.fg_is_ime_auxiliary
}

/// Returns `true` when `class_name` identifies a Windows desktop host or taskbar shell surface
/// whose bounds span the monitor without constituting a user fullscreen application.
#[cfg(any(target_os = "windows", test))]
fn is_windows_desktop_or_shell_class(class_name: &str) -> bool {
    let trimmed = class_name.trim();
    trimmed.eq_ignore_ascii_case("Progman")
        || trimmed.eq_ignore_ascii_case("WorkerW")
        || trimmed.eq_ignore_ascii_case("Shell_TrayWnd")
        || trimmed.eq_ignore_ascii_case("Shell_SecondaryTrayWnd")
}

#[cfg(target_os = "windows")]
mod foreground {
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::sync::OnceLock;

    use cbx_domain::{
        ActiveWindowInfo, ForegroundWindowToken, PlatformError, ScreenRect, WindowRole,
    };
    use cbx_platform_shared::global_window_roles;
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, HANDLE, HWND, LPARAM, POINT, RECT};
    use windows::Win32::Graphics::Gdi::{
        ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::Shell::{
        QUERY_USER_NOTIFICATION_STATE, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
        SHQueryUserNotificationState,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GA_ROOTOWNER, GUITHREADINFO, GWL_EXSTYLE, GWL_STYLE, GetAncestor,
        GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetWindowLongW, GetWindowRect,
        GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
        IsWindowVisible, SW_RESTORE, ShowWindow, WS_CAPTION, WS_MAXIMIZE,
    };
    use windows::core::{BOOL, PWSTR};

    use crate::ffi::win32_hwnd::{
        OwnedHandle, force_foreground_window, set_no_activate_click_mode,
    };

    fn read_window_title(hwnd: HWND) -> Option<String> {
        const MAX_TITLE_UNITS: usize = 512;
        // SAFETY: `GetWindowTextLengthW` is a read-only query that does not send `WM_GETTEXT`
        // across process boundaries, avoiding cross-process deadlocks.
        let raw_len = unsafe { GetWindowTextLengthW(hwnd) };
        if raw_len <= 0 {
            return None;
        }
        let cap = (raw_len as usize).min(MAX_TITLE_UNITS) + 1;
        let mut buf = vec![0u16; cap];
        // SAFETY: `buf` has space for `cap` UTF-16 code units including the trailing NUL.
        let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if copied <= 0 {
            return None;
        }
        let title = String::from_utf16_lossy(&buf[..copied as usize]);
        let trimmed = title.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    fn read_window_class_name(hwnd: HWND) -> String {
        let mut class_buf = [0u16; 64];
        // SAFETY: `class_buf` provides space for 64 UTF-16 code units; `GetClassNameW` returns
        // the number of characters copied excluding the terminating NUL.
        let copied = unsafe { GetClassNameW(hwnd, &mut class_buf) };
        if copied <= 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&class_buf[..(copied as usize).min(63)])
        }
    }

    fn query_process_exe_path(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        // SAFETY: Requests read-only limited process information for `pid`; closed via `OwnedHandle`.
        let proc_handle = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
            .ok()
            .and_then(OwnedHandle::from_raw)?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: `proc_handle` is an open process handle and `buf` holds `len` writable UTF-16 units.
        let ok = unsafe {
            QueryFullProcessImageNameW(
                proc_handle.as_raw(),
                PROCESS_NAME_WIN32,
                PWSTR::from_raw(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok()
        };
        if ok && len > 0 {
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        } else {
            None
        }
    }

    fn is_exclusive_fullscreen_notification_state(state: QUERY_USER_NOTIFICATION_STATE) -> bool {
        state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_PRESENTATION_MODE
    }

    fn is_shell_or_own_foreground_hwnd(hwnd: HWND) -> bool {
        if global_window_roles().role_of(hwnd.0 as usize).is_some() {
            return true;
        }
        let mut fg_pid: u32 = 0;
        // SAFETY: `GetWindowThreadProcessId` and `GetCurrentProcessId` are read-only Win32 queries.
        let own_pid = unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut fg_pid));
            GetCurrentProcessId()
        };
        if fg_pid != 0 && fg_pid == own_pid {
            return true;
        }
        let class_name = read_window_class_name(hwnd);
        super::is_windows_desktop_or_shell_class(&class_name)
    }

    pub(super) fn is_fullscreen_app_active() -> bool {
        // SAFETY: `SHQueryUserNotificationState` is a read-only Windows Shell query. `QUNS_BUSY`
        // is intentionally excluded because Windows 11 raises `QUNS_BUSY` for Focus Assist / DND
        // and ordinary maximized windows, which previously caused the docked capsule to vanish.
        let quns_exclusive = (unsafe { SHQueryUserNotificationState() })
            .map(is_exclusive_fullscreen_notification_state)
            .unwrap_or(false);
        if quns_exclusive {
            return true;
        }

        // SAFETY: `GetForegroundWindow` returns the current foreground HWND or null.
        let fg = unsafe { GetForegroundWindow() };
        if fg.0.is_null() {
            return false;
        }

        // SAFETY: Read-only window visibility, iconic state, style, and screen-rect queries on `fg`.
        let (visible_not_iconic, has_caption_and_maximized, win_rect, mon_rect) = unsafe {
            let visible = IsWindowVisible(fg).as_bool() && !IsIconic(fg).as_bool();
            let style = GetWindowLongW(fg, GWL_STYLE) as u32;
            let captioned_max =
                (style & WS_CAPTION.0) == WS_CAPTION.0 && (style & WS_MAXIMIZE.0) != 0;

            let mut wr = RECT::default();
            if GetWindowRect(fg, &mut wr).is_err() {
                return false;
            }
            let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
            if mon.is_invalid() {
                return false;
            }
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(mon, &mut mi).as_bool() {
                return false;
            }
            (
                visible,
                captioned_max,
                (wr.left, wr.top, wr.right, wr.bottom),
                (
                    mi.rcMonitor.left,
                    mi.rcMonitor.top,
                    mi.rcMonitor.right,
                    mi.rcMonitor.bottom,
                ),
            )
        };

        let is_own_or_shell = is_shell_or_own_foreground_hwnd(fg);
        super::is_true_fullscreen_foreground(
            false,
            is_own_or_shell,
            visible_not_iconic,
            has_caption_and_maximized,
            win_rect,
            mon_rect,
        )
    }

    pub(super) fn query_active_window_info() -> ActiveWindowInfo {
        // SAFETY: `GetForegroundWindow` returns the current foreground HWND or null.
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.0.is_null() {
            return ActiveWindowInfo::default();
        }

        let window_title = read_window_title(hwnd);

        let mut pid: u32 = 0;
        // SAFETY: `hwnd` is a valid foreground handle and `pid` is a mutable stack u32.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        let Some(exe_path) = query_process_exe_path(pid) else {
            return ActiveWindowInfo {
                app_name: None,
                app_id: None,
                window_title,
            };
        };
        let app_name = Path::new(&exe_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_owned);

        ActiveWindowInfo {
            app_name,
            app_id: Some(exe_path),
            window_title,
        }
    }

    pub(super) fn capture_foreground_window() -> Option<ForegroundWindowToken> {
        // SAFETY: Read the currently active window without changing desktop state.
        let owner = crate::ffi::foreground_target::Target::read(unsafe { GetForegroundWindow() })?;
        if !super::accepts_external_win32_window(
            owner.raw,
            owner.process,
            std::process::id(),
            global_window_roles().role_of(owner.raw).is_some(),
        ) {
            return None;
        }
        crate::ffi::foreground_target::remember(owner)
    }

    pub(super) fn restore_foreground_window(
        token: ForegroundWindowToken,
    ) -> Result<(), PlatformError> {
        let owner = crate::ffi::foreground_target::resolve(token)
            .ok_or_else(|| PlatformError::window("foreground target expired".to_owned()))?;
        let hwnd = owner.hwnd();

        // SAFETY: Validates window liveness, restores minimized windows, attempts direct foreground
        // activation first, and falls back to an RAII-guarded `AttachThreadInput` handoff if blocked
        // by Windows foreground lock.
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return Err(PlatformError::window(
                    "target foreground window no longer exists".to_owned(),
                ));
            }
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
        }
        if crate::ffi::foreground_target::resolve(token) == Some(owner)
            && force_foreground_window(hwnd)
        {
            Ok(())
        } else {
            Err(PlatformError::window(
                "SetForegroundWindow returned false".to_owned(),
            ))
        }
    }

    pub(super) fn is_foreground_window(token: ForegroundWindowToken) -> bool {
        // SAFETY: Read the current foreground HWND before checking its live owner.
        let fg = unsafe { GetForegroundWindow() };
        crate::ffi::foreground_target::resolve(token).is_some_and(|target| target.hwnd() == fg)
    }

    pub(super) fn is_anchor_context_foreground(token: ForegroundWindowToken) -> bool {
        let Some(owner) = crate::ffi::foreground_target::resolve(token) else {
            return false;
        };
        let anchor_raw = owner.raw;
        let anchor_hwnd = owner.hwnd();
        // SAFETY: `IsWindow` and `GetForegroundWindow` are read-only Win32 queries.
        let (anchor_is_live, fg) = unsafe {
            let live = IsWindow(Some(anchor_hwnd)).as_bool();
            let fg = GetForegroundWindow();
            (live, fg)
        };
        if !anchor_is_live {
            return false;
        }
        let fg_raw = fg.0 as usize;
        if fg_raw == 0 || fg_raw == anchor_raw {
            return true;
        }

        let self_pid = std::process::id();
        let fg_is_own_role = global_window_roles().role_of(fg_raw).is_some();
        // SAFETY: Read-only Win32 ancestor, thread/process ID, and window-style queries on
        // validated `anchor_hwnd` and current foreground `fg`.
        let (anchor_root_owner, anchor_pid, fg_root_owner, fg_pid, style, exstyle) = unsafe {
            let a_root = GetAncestor(anchor_hwnd, GA_ROOTOWNER).0 as usize;
            let mut a_pid: u32 = 0;
            GetWindowThreadProcessId(anchor_hwnd, Some(&mut a_pid));

            let f_root = GetAncestor(fg, GA_ROOTOWNER).0 as usize;
            let mut f_pid: u32 = 0;
            GetWindowThreadProcessId(fg, Some(&mut f_pid));
            let st = GetWindowLongW(fg, GWL_STYLE) as u32;
            let ex = GetWindowLongW(fg, GWL_EXSTYLE) as u32;
            (a_root, a_pid, f_root, f_pid, st, ex)
        };

        let fg_is_same_pid_popup_or_tool = super::is_win32_auxiliary_popup_style(style, exstyle);
        let class_name = read_window_class_name(fg);
        let fg_is_ime_auxiliary = if super::is_windows_ime_auxiliary_window(&class_name, None) {
            true
        } else if class_name.eq_ignore_ascii_case("Windows.UI.Core.CoreWindow")
            || class_name.eq_ignore_ascii_case("ApplicationFrameWindow")
        {
            let exe = query_process_exe_path(fg_pid);
            let stem = exe
                .as_deref()
                .and_then(|p| Path::new(p).file_stem())
                .and_then(|s| s.to_str());
            super::is_windows_ime_auxiliary_window(&class_name, stem)
        } else {
            false
        };

        super::is_win32_anchor_context_active(super::Win32AnchorContextSample {
            anchor_raw,
            anchor_is_live,
            anchor_root_owner,
            anchor_pid,
            fg_raw,
            fg_root_owner,
            fg_pid,
            self_pid,
            fg_is_own_role,
            fg_is_same_pid_popup_or_tool,
            fg_is_ime_auxiliary,
        })
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TargetElevationProbe {
        Elevated,
        NotElevated,
        AccessDenied,
        Unavailable,
    }

    const fn should_block_for_uac_elevation(
        self_elevated: Option<bool>,
        target_probe: TargetElevationProbe,
    ) -> bool {
        match self_elevated {
            Some(false) => matches!(
                target_probe,
                TargetElevationProbe::Elevated | TargetElevationProbe::AccessDenied
            ),
            Some(true) | None => false,
        }
    }

    fn query_token_elevation(token_handle: HANDLE) -> Option<bool> {
        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned_len: u32 = 0;
        let buf_len = std::mem::size_of::<TOKEN_ELEVATION>() as u32;
        // SAFETY: `token_handle` is an open `TOKEN_QUERY` handle; `elevation` is a writable stack
        // `TOKEN_ELEVATION` whose exact byte size is passed in `buf_len`.
        let ok = unsafe {
            GetTokenInformation(
                token_handle,
                TokenElevation,
                Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
                buf_len,
                &mut returned_len,
            )
            .is_ok()
        };
        if ok && (returned_len as usize) >= std::mem::size_of::<TOKEN_ELEVATION>() {
            Some(elevation.TokenIsElevated != 0)
        } else {
            None
        }
    }

    fn current_process_is_elevated() -> Option<bool> {
        static SELF_ELEVATED: OnceLock<Option<bool>> = OnceLock::new();
        *SELF_ELEVATED.get_or_init(|| {
            let mut raw_token = HANDLE::default();
            // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle (never closed);
            // on success `raw_token` is an owned token handle immediately wrapped in `OwnedHandle`.
            if unsafe {
                OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token).is_err()
            } {
                return None;
            }
            let token = OwnedHandle::from_raw(raw_token)?;
            query_token_elevation(token.as_raw())
        })
    }

    fn probe_process_elevation(pid: u32) -> TargetElevationProbe {
        if pid == 0 {
            return TargetElevationProbe::Unavailable;
        }

        // SAFETY: Requests read-only limited process access for `pid`; handle is closed via `OwnedHandle`.
        let proc_handle =
            match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
                Ok(h) => match OwnedHandle::from_raw(h) {
                    Some(owned) => owned,
                    None => return TargetElevationProbe::Unavailable,
                },
                Err(err) => {
                    return if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
                        TargetElevationProbe::AccessDenied
                    } else {
                        TargetElevationProbe::Unavailable
                    };
                }
            };

        let mut raw_token = HANDLE::default();
        // SAFETY: `proc_handle` is a live process handle opened with `PROCESS_QUERY_LIMITED_INFORMATION`;
        // on success `raw_token` is owned and unconditionally closed via `OwnedHandle`.
        if let Err(err) =
            unsafe { OpenProcessToken(proc_handle.as_raw(), TOKEN_QUERY, &mut raw_token) }
        {
            return if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
                TargetElevationProbe::AccessDenied
            } else {
                TargetElevationProbe::Unavailable
            };
        }

        let Some(token) = OwnedHandle::from_raw(raw_token) else {
            return TargetElevationProbe::Unavailable;
        };
        match query_token_elevation(token.as_raw()) {
            Some(true) => TargetElevationProbe::Elevated,
            Some(false) => TargetElevationProbe::NotElevated,
            None => TargetElevationProbe::Unavailable,
        }
    }

    pub(super) fn is_foreground_target_elevated(token: ForegroundWindowToken) -> bool {
        let Some(owner) = crate::ffi::foreground_target::resolve(token) else {
            return false;
        };
        let pid = owner.process;
        let self_elevated = current_process_is_elevated();
        if self_elevated != Some(false) {
            return false;
        }

        let target_probe = probe_process_elevation(pid);
        should_block_for_uac_elevation(self_elevated, target_probe)
    }

    pub(super) fn relinquish_own_window_focus() {
        set_no_activate_click_mode(true);
    }

    pub(super) fn is_own_process_foreground() -> bool {
        let roles = global_window_roles();
        // SAFETY: `GetForegroundWindow` and `GetWindowThreadProcessId` are read-only Win32 queries.
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return false;
            }
            let raw = hwnd.0 as usize;
            if matches!(
                roles.role_of(raw),
                Some(WindowRole::PinSticker | WindowRole::FreezeCurtain)
            ) {
                return false;
            }
            if roles.role_of(raw).is_some() {
                return true;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            pid == std::process::id()
        }
    }

    pub(super) fn list_running_desktop_apps() -> Vec<String> {
        struct Collector {
            self_pid: u32,
            names: BTreeSet<String>,
        }

        unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            // SAFETY: `lparam` points to the stack-pinned `Collector` for the duration of `EnumWindows`.
            let collector = unsafe { &mut *(lparam.0 as *mut Collector) };
            // SAFETY: `IsWindowVisible` is a read-only query on `hwnd`.
            if !unsafe { IsWindowVisible(hwnd).as_bool() } {
                return BOOL(1);
            }
            let mut pid: u32 = 0;
            // SAFETY: `pid` is a valid stack mutable u32.
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            if pid == 0 || pid == collector.self_pid {
                return BOOL(1);
            }
            if let Some(exe_path) = query_process_exe_path(pid)
                && let Some(stem) = Path::new(&exe_path).file_stem().and_then(|s| s.to_str())
            {
                let trimmed = stem.trim();
                if !trimmed.is_empty()
                    && !trimmed.eq_ignore_ascii_case("ApplicationFrameHost")
                    && !trimmed.eq_ignore_ascii_case("TextInputHost")
                    && !trimmed.eq_ignore_ascii_case("ShellExperienceHost")
                    && !trimmed.eq_ignore_ascii_case("explorer")
                {
                    collector.names.insert(trimmed.to_owned());
                }
            }
            BOOL(1)
        }

        let mut collector = Collector {
            self_pid: std::process::id(),
            names: BTreeSet::new(),
        };
        // SAFETY: `enum_cb` runs synchronously within `EnumWindows` while `collector` stays pinned on stack.
        let _ = unsafe {
            EnumWindows(
                Some(enum_cb),
                LPARAM(&mut collector as *mut Collector as isize),
            )
        };
        collector.names.into_iter().collect()
    }

    fn validate_and_normalize_caret_rect(
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    ) -> Option<ScreenRect> {
        const MAX_CARET_WIDTH_PHYS: i32 = 200;
        const MAX_CARET_HEIGHT_PHYS: i32 = 400;

        if left == 0 && top == 0 && right == 0 && bottom == 0 {
            return None;
        }
        let width = right.saturating_sub(left);
        let height = bottom.saturating_sub(top);
        if width < 0
            || height <= 0
            || width > MAX_CARET_WIDTH_PHYS
            || height > MAX_CARET_HEIGHT_PHYS
        {
            return None;
        }
        Some((left, top, right.max(left.saturating_add(1)), bottom))
    }

    pub(super) fn foreground_caret_screen_rect() -> Option<ScreenRect> {
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `GetGUIThreadInfo(0, &mut info)` queries the foreground GUI thread atomically
        // into a stack-allocated `GUITHREADINFO` whose `cbSize` matches the struct byte size.
        let ok = unsafe { GetGUIThreadInfo(0, &mut info).is_ok() };
        if !ok || info.hwndCaret.0.is_null() {
            return None;
        }
        // SAFETY: `IsWindow` is a read-only Win32 liveness check on `hwndCaret`.
        if !unsafe { IsWindow(Some(info.hwndCaret)).as_bool() } {
            return None;
        }
        let rc = info.rcCaret;
        let (l, t, r, b) = validate_and_normalize_caret_rect(rc.left, rc.top, rc.right, rc.bottom)?;

        let mut top_left = POINT { x: l, y: t };
        let mut bottom_right = POINT { x: r, y: b };
        // SAFETY: `info.hwndCaret` was validated by `IsWindow`; `ClientToScreen` converts the
        // caret's client coordinates into physical screen pixels.
        let converted = unsafe {
            ClientToScreen(info.hwndCaret, &mut top_left).as_bool()
                && ClientToScreen(info.hwndCaret, &mut bottom_right).as_bool()
        };
        if !converted {
            return None;
        }
        if top_left.x <= -30_000 || top_left.y <= -30_000 || bottom_right.y <= top_left.y {
            return None;
        }
        Some((
            top_left.x,
            top_left.y,
            bottom_right.x.max(top_left.x.saturating_add(1)),
            bottom_right.y,
        ))
    }

    #[cfg(test)]
    mod tests {
        use cbx_platform_shared::WindowFocusBackend;

        use super::*;
        use crate::focus::WinWindowFocusBackend;

        #[test]
        fn caret_rect_validator_filters_synthetic_zero_and_oversized_rects() {
            assert_eq!(validate_and_normalize_caret_rect(0, 0, 0, 0), None);
            assert_eq!(validate_and_normalize_caret_rect(50, 20, 40, 40), None);
            assert_eq!(validate_and_normalize_caret_rect(10, 20, 12, 20), None);
            assert_eq!(validate_and_normalize_caret_rect(0, 0, 800, 600), None);
            assert_eq!(validate_and_normalize_caret_rect(0, 0, 250, 20), None);

            assert_eq!(
                validate_and_normalize_caret_rect(120, 44, 120, 62),
                Some((120, 44, 121, 62))
            );
            assert_eq!(
                validate_and_normalize_caret_rect(120, 44, 122, 62),
                Some((120, 44, 122, 62))
            );
        }

        #[test]
        fn is_foreground_window_rejects_null_and_invalid_tokens() {
            let backend = WinWindowFocusBackend::new();
            assert!(!backend.is_foreground_window(ForegroundWindowToken(0)));
            assert!(!backend.is_foreground_window(ForegroundWindowToken(-1)));
            assert!(!backend.is_anchor_context_foreground(ForegroundWindowToken(0)));
            assert!(!backend.is_anchor_context_foreground(ForegroundWindowToken(-1)));
            assert!(
                backend
                    .restore_foreground_window(ForegroundWindowToken(0))
                    .is_err()
            );
            assert!(
                backend
                    .restore_foreground_window(ForegroundWindowToken(-1))
                    .is_err()
            );
            assert!(!backend.is_foreground_target_elevated(ForegroundWindowToken(0)));
            assert!(!backend.is_foreground_target_elevated(ForegroundWindowToken(-1)));
        }

        #[test]
        fn uac_elevation_decision_matrix_blocks_only_higher_privilege_targets() {
            assert!(should_block_for_uac_elevation(
                Some(false),
                TargetElevationProbe::Elevated
            ));
            assert!(should_block_for_uac_elevation(
                Some(false),
                TargetElevationProbe::AccessDenied
            ));
            assert!(!should_block_for_uac_elevation(
                Some(false),
                TargetElevationProbe::NotElevated
            ));
            assert!(!should_block_for_uac_elevation(
                Some(false),
                TargetElevationProbe::Unavailable
            ));
            assert!(!should_block_for_uac_elevation(
                Some(true),
                TargetElevationProbe::Elevated
            ));
            assert!(!should_block_for_uac_elevation(
                Some(true),
                TargetElevationProbe::AccessDenied
            ));
            assert!(!should_block_for_uac_elevation(
                None,
                TargetElevationProbe::Elevated
            ));
        }

        #[test]
        fn self_process_token_elevation_probe_succeeds_without_false_access_denied() {
            let self_elevated = current_process_is_elevated();
            assert!(self_elevated.is_some());
            let expected_probe = if self_elevated == Some(true) {
                TargetElevationProbe::Elevated
            } else {
                TargetElevationProbe::NotElevated
            };
            assert_eq!(probe_process_elevation(std::process::id()), expected_probe);
            assert_eq!(
                probe_process_elevation(0),
                TargetElevationProbe::Unavailable
            );
        }

        #[test]
        fn exclusive_fullscreen_notification_state_excludes_quns_busy_focus_assist() {
            use windows::Win32::UI::Shell::{
                QUNS_ACCEPTS_NOTIFICATIONS, QUNS_APP, QUNS_BUSY, QUNS_NOT_PRESENT, QUNS_QUIET_TIME,
            };

            assert!(is_exclusive_fullscreen_notification_state(
                QUNS_RUNNING_D3D_FULL_SCREEN
            ));
            assert!(is_exclusive_fullscreen_notification_state(
                QUNS_PRESENTATION_MODE
            ));

            assert!(!is_exclusive_fullscreen_notification_state(QUNS_BUSY));
            assert!(!is_exclusive_fullscreen_notification_state(
                QUNS_ACCEPTS_NOTIFICATIONS
            ));
            assert!(!is_exclusive_fullscreen_notification_state(
                QUNS_NOT_PRESENT
            ));
            assert!(!is_exclusive_fullscreen_notification_state(QUNS_APP));
            assert!(!is_exclusive_fullscreen_notification_state(QUNS_QUIET_TIME));
        }
    }
}

#[cfg(target_os = "windows")]
#[path = "focus_foreground_watch.rs"]
mod foreground_watch;

#[cfg(target_os = "windows")]
#[path = "focus_fullscreen_watch.rs"]
mod fullscreen_watch;

#[cfg(target_os = "windows")]
impl WindowFocusBackend for WinWindowFocusBackend {
    fn watch_foreground_changes(
        &self,
        sink: Option<cbx_platform_shared::ForegroundChangeSink>,
    ) -> bool {
        foreground_watch::watch(sink)
    }

    fn watch_fullscreen(&self, sink: Option<cbx_platform_shared::FullscreenChangeSink>) -> bool {
        fullscreen_watch::watch(sink)
    }

    fn query_active_window_info(&self) -> ActiveWindowInfo {
        foreground::query_active_window_info()
    }

    fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
        foreground::capture_foreground_window()
    }

    fn restore_foreground_window(&self, token: ForegroundWindowToken) -> Result<(), PlatformError> {
        foreground::restore_foreground_window(token)
    }

    fn is_foreground_window(&self, token: ForegroundWindowToken) -> bool {
        foreground::is_foreground_window(token)
    }

    fn is_anchor_context_foreground(&self, anchor: ForegroundWindowToken) -> bool {
        foreground::is_anchor_context_foreground(anchor)
    }

    fn is_foreground_target_elevated(&self, token: ForegroundWindowToken) -> bool {
        foreground::is_foreground_target_elevated(token)
    }

    fn relinquish_own_window_focus(&self) {
        foreground::relinquish_own_window_focus();
    }

    fn is_own_process_foreground(&self) -> bool {
        foreground::is_own_process_foreground()
    }

    fn list_running_desktop_apps(&self) -> Vec<String> {
        foreground::list_running_desktop_apps()
    }

    fn foreground_caret_screen_rect(&self) -> Option<ScreenRect> {
        foreground::foreground_caret_screen_rect()
    }

    fn is_fullscreen_app_active(&self) -> bool {
        foreground::is_fullscreen_app_active()
    }

    fn bind_popup_window_role(&self, role: WindowRole, handle: NativeWindowHandle) {
        crate::ffi::popup_hwnd::bind_popup_window_role(role, handle);
    }

    fn unbind_popup_window_role(&self, role: WindowRole, expected: Option<NativeWindowHandle>) {
        crate::ffi::popup_hwnd::unbind_popup_window_role(role, expected);
    }

    fn configure_transient_popup_window(
        &self,
        phys_anchor_x: i32,
        phys_anchor_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
    ) {
        crate::ffi::popup_hwnd::configure_transient_popup_window(
            phys_anchor_x,
            phys_anchor_y,
            phys_visual_w,
            phys_visual_h,
            phys_shadow_margin,
        );
    }

    fn place_transient_popup_exact(
        &self,
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
        activate: bool,
        exclude_from_capture: bool,
    ) -> bool {
        crate::ffi::popup_hwnd::place_transient_popup_exact(
            phys_vis_x,
            phys_vis_y,
            phys_visual_w,
            phys_visual_h,
            phys_shadow_margin,
            activate,
            exclude_from_capture,
        )
    }

    fn position_hover_preview_popup(&self, placement: HoverPopupPlacement) -> bool {
        crate::ffi::popup_hwnd::position_hover_preview_popup(placement)
    }

    fn hide_hover_preview_popup(&self) {
        crate::ffi::popup_hwnd::hide_hover_preview_popup();
    }

    fn activate_hover_preview_popup(&self) {
        crate::ffi::popup_hwnd::activate_hover_preview_popup(
            foreground::is_own_process_foreground(),
        );
    }

    fn restore_main_window_focus_from_hover_preview(&self) {
        crate::ffi::popup_hwnd::restore_main_window_focus_from_hover_preview();
    }

    fn is_cursor_over_main_window(&self) -> Option<bool> {
        crate::ffi::popup_hwnd::is_cursor_over_main_window()
    }

    fn is_cursor_over_hover_preview(&self) -> Option<bool> {
        crate::ffi::popup_hwnd::is_cursor_over_hover_preview()
    }

    fn is_cursor_over_tray_menu(&self) -> Option<bool> {
        crate::ffi::popup_hwnd::is_cursor_over_tray_menu()
    }
}

#[cfg(not(target_os = "windows"))]
impl WindowFocusBackend for WinWindowFocusBackend {
    fn restore_foreground_window(
        &self,
        _token: ForegroundWindowToken,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::unsupported(
            "Windows focus backend is unavailable on non-Windows targets".to_owned(),
        ))
    }

    fn bind_popup_window_role(&self, role: WindowRole, handle: NativeWindowHandle) {
        if let NativeWindowHandle::Win32Hwnd(nz) = handle
            && (role == WindowRole::HoverPreview || role.is_transient_popup())
        {
            cbx_platform_shared::global_window_roles().register(role, nz.get() as usize);
        }
    }

    fn unbind_popup_window_role(&self, role: WindowRole, expected: Option<NativeWindowHandle>) {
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
    use super::*;

    #[test]
    fn counterexample_issue63_edge_omnibox_root_owner_and_ime_keep_anchor_context_active() {
        let base = Win32AnchorContextSample {
            anchor_raw: 0x1000,
            anchor_is_live: true,
            anchor_root_owner: 0x1000,
            anchor_pid: 4242,
            fg_raw: 0x1000,
            fg_root_owner: 0x1000,
            fg_pid: 4242,
            self_pid: 9001,
            fg_is_own_role: false,
            fg_is_same_pid_popup_or_tool: false,
            fg_is_ime_auxiliary: false,
        };
        assert!(is_win32_anchor_context_active(base));

        // 1. Edge Omnibox / Autofill borderless popup (`WS_POPUP` without `WS_CAPTION`) in same PID:
        assert!(is_win32_auxiliary_popup_style(0x8000_0000, 0));
        assert!(!is_win32_auxiliary_popup_style(0x80C0_0000, 0));
        let omnibox = Win32AnchorContextSample {
            fg_raw: 0x2008,
            fg_root_owner: 0x2008,
            fg_is_same_pid_popup_or_tool: true,
            ..base
        };
        assert!(is_win32_anchor_context_active(omnibox));

        // 2. Owned modal/find popup sharing `GA_ROOTOWNER == 0x1000`:
        let owned_popup = Win32AnchorContextSample {
            fg_raw: 0x2010,
            fg_root_owner: 0x1000,
            fg_is_same_pid_popup_or_tool: false,
            ..base
        };
        assert!(is_win32_anchor_context_active(owned_popup));

        // 3. Second independent captioned Edge browser window in the same PID MUST count as a switch:
        let second_browser_window = Win32AnchorContextSample {
            fg_raw: 0x3000,
            fg_root_owner: 0x3000,
            fg_is_same_pid_popup_or_tool: false,
            ..base
        };
        assert!(!is_win32_anchor_context_active(second_browser_window));

        // 4. Windows 11 `TextInputHost.exe` / `MSCTFIME UI` candidate popup keeps anchor active:
        assert!(is_windows_ime_auxiliary_window("MSCTFIME UI", None));
        assert!(is_windows_ime_auxiliary_window(
            "Windows.UI.Core.CoreWindow",
            Some("TextInputHost"),
        ));
        let ime_fg = Win32AnchorContextSample {
            fg_raw: 0x5500,
            fg_root_owner: 0x5500,
            fg_pid: 7788,
            fg_is_ime_auxiliary: true,
            ..base
        };
        assert!(is_win32_anchor_context_active(ime_fg));

        // 5. Destroyed anchor HWND always returns false even if IME or transient NULL fg occurs:
        assert!(!is_win32_anchor_context_active(Win32AnchorContextSample {
            anchor_is_live: false,
            fg_raw: 0,
            ..base
        }));
    }

    #[test]
    fn counterexample_quns_busy_with_maximized_or_desktop_window_never_hides_capsule() {
        let monitor: ScreenRect = (0, 0, 2560, 1440);

        let maximized_with_taskbar: ScreenRect = (-8, -8, 2568, 1400);
        assert!(!is_true_fullscreen_foreground(
            false,
            false,
            true,
            true,
            maximized_with_taskbar,
            monitor,
        ));

        let maximized_autohide_taskbar: ScreenRect = (-8, -8, 2568, 1448);
        assert!(!is_true_fullscreen_foreground(
            false,
            false,
            true,
            true,
            maximized_autohide_taskbar,
            monitor,
        ));

        assert!(is_windows_desktop_or_shell_class("Progman"));
        assert!(is_windows_desktop_or_shell_class("WorkerW"));
        assert!(is_windows_desktop_or_shell_class("Shell_TrayWnd"));
        assert!(!is_windows_desktop_or_shell_class("Chrome_WidgetWin_1"));
        assert!(!is_true_fullscreen_foreground(
            false, true, true, false, monitor, monitor,
        ));

        assert!(is_true_fullscreen_foreground(
            false, false, true, false, monitor, monitor,
        ));

        assert!(is_true_fullscreen_foreground(
            true,
            false,
            false,
            true,
            (0, 0, 800, 600),
            monitor,
        ));
    }

    #[test]
    fn property_true_fullscreen_detection_invariants() {
        let monitor: ScreenRect = (0, 0, 1920, 1080);
        let mut seed: u64 = 0x51A7_2026_1210_9981;

        for _ in 0..512 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let quns_exclusive = (seed & 1) != 0;
            let own_or_shell = ((seed >> 1) & 1) != 0;
            let visible = ((seed >> 2) & 1) != 0;
            let captioned_max = ((seed >> 3) & 1) != 0;
            let dl = (((seed >> 8) & 0x3F) as i32) - 24;
            let dt = (((seed >> 14) & 0x3F) as i32) - 24;
            let dr = (((seed >> 20) & 0x3F) as i32) - 24;
            let db = (((seed >> 26) & 0x3F) as i32) - 24;
            let win: ScreenRect = (dl, dt, 1920 + dr, 1080 + db);

            let detected = is_true_fullscreen_foreground(
                quns_exclusive,
                own_or_shell,
                visible,
                captioned_max,
                win,
                monitor,
            );

            if quns_exclusive {
                assert!(detected);
            } else if own_or_shell || !visible || captioned_max {
                assert!(!detected);
            } else {
                let covers = win.0 <= 0 && win.1 <= 0 && win.2 >= 1920 && win.3 >= 1080;
                assert_eq!(detected, covers);
            }
        }
    }

    #[test]
    fn counterexample_win32_capture_foreground_filters_own_pid_and_roles() {
        assert!(!accepts_external_win32_window(0, 4000, 1234, false));
        assert!(!accepts_external_win32_window(0x1024, 0, 1234, false));
        assert!(!accepts_external_win32_window(0x1024, 1234, 1234, false));
        assert!(!accepts_external_win32_window(0x1024, 4000, 1234, true));
        assert!(accepts_external_win32_window(0x1024, 4000, 1234, false));
    }

    #[test]
    fn property_win32_capture_foreground_never_captures_null_own_pid_or_own_role() {
        let mut seed: u64 = 0xC0DE_51A7_2026_4411;
        for _ in 0..512 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let hwnd_raw = if (seed & 0x7) == 0 {
                0
            } else {
                ((seed >> 8) as usize) & 0x7FFF_FFFF
            };
            let self_pid = (((seed >> 24) as u32) % 64_000).saturating_add(1);
            let fg_pid = if ((seed >> 40) & 0x3) == 0 {
                self_pid
            } else {
                (((seed >> 42) as u32) % 64_000).saturating_add(1)
            };
            let is_own_role = ((seed >> 60) & 1) != 0;

            let captured = accepts_external_win32_window(hwnd_raw, fg_pid, self_pid, is_own_role);
            let should_accept = hwnd_raw != 0 && fg_pid != self_pid && !is_own_role;
            assert_eq!(captured, should_accept);
        }
    }
}
