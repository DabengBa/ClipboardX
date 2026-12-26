//! Windows desktop shell integration: SID/session-isolated Win32 named single-instance mutex
//! (with file-lock fallback), registry launch-at-startup synchronization and Task Manager
//! `StartupApproved\Run` inspection, native Win32 Explorer `DisabledHotkeys` `Win+V` takeover,
//! plus a dedicated hidden top-level lifecycle host thread handling `TaskbarCreated` tray
//! self-healing and lock-free `WM_ENDSESSION` shutdown flushes.

#[cfg(any(target_os = "windows", test))]
use cbx_domain::OsKind;
use cbx_domain::{NativeTrayLabels, PlatformError};
use cbx_platform_shared::{
    DesktopBackend, ShutdownFlushHook, ShutdownFlushSlot, ShutdownHookGuard, TrayController,
};
#[cfg(target_os = "windows")]
use cbx_platform_shared::{
    DesktopCapabilityChangeSink, DesktopCapabilitySubscription,
    is_explorer_win_v_disabled_in_value, is_windows_startup_approved_bytes,
    sync_launch_at_startup_for_os, update_explorer_disabled_hotkeys_value,
};

/// Windows native implementation of [`DesktopBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct WinDesktopBackend;

impl WinDesktopBackend {
    pub const fn new() -> Self {
        Self
    }
}

static GLOBAL_SHUTDOWN_SLOT: ShutdownFlushSlot = ShutdownFlushSlot::new();

/// Formats a sanitized user/SID tag and optional custom data-directory path hash into a
/// session-local Win32 named mutex identifier so portable / custom `--data-dir` instances never
/// collide with the default user profile instance.
#[cfg(any(target_os = "windows", test))]
fn build_single_instance_mutex_name_with_dir(
    raw_identity: &str,
    custom_data_dir: Option<&str>,
) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let trimmed = raw_identity.trim();
    let mut tag = String::with_capacity(48);
    for &b in trimmed.as_bytes() {
        if tag.len() >= 64 {
            break;
        }
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            tag.push(char::from(b));
        } else {
            tag.push('_');
            tag.push(char::from(HEX[(b >> 4) as usize]));
            tag.push(char::from(HEX[(b & 0x0F) as usize]));
        }
    }
    if tag.is_empty() {
        tag.push_str("default");
    }
    if let Some(dir) = custom_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let hash = cbx_platform_shared::data_dir_instance_hash(OsKind::Windows, dir);
        format!("Local\\ClipboardX_SingleInstance_{tag}_{hash:016x}")
    } else {
        format!("Local\\ClipboardX_SingleInstance_{tag}")
    }
}

/// Formats a sanitized user/SID tag into a session-local Win32 named mutex identifier.
#[cfg(test)]
fn build_single_instance_mutex_name(raw_identity: &str) -> String {
    build_single_instance_mutex_name_with_dir(raw_identity, None)
}

/// Parses a binary Windows `SID` slice (`Revision == 1`) into canonical `S-1-...` text.
#[cfg(any(target_os = "windows", test))]
fn format_binary_sid(sid_bytes: &[u8]) -> Option<String> {
    if sid_bytes.len() < 8 {
        return None;
    }
    let revision = sid_bytes[0];
    let sub_count = sid_bytes[1] as usize;
    if revision != 1 || sub_count > 15 {
        return None;
    }
    let needed = 8 + sub_count * 4;
    if sid_bytes.len() < needed {
        return None;
    }
    let authority = ((u64::from(sid_bytes[2])) << 40)
        | ((u64::from(sid_bytes[3])) << 32)
        | ((u64::from(sid_bytes[4])) << 24)
        | ((u64::from(sid_bytes[5])) << 16)
        | ((u64::from(sid_bytes[6])) << 8)
        | u64::from(sid_bytes[7]);

    let mut out = format!("S-1-{authority}");
    let (subs, _) = sid_bytes[8..needed].as_chunks::<4>();
    for chunk in subs {
        let sub = u32::from_le_bytes(*chunk);
        out.push('-');
        out.push_str(&sub.to_string());
    }
    Some(out)
}

#[cfg(target_os = "windows")]
mod win_impl {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::{self, JoinHandle};

    use cbx_domain::{NativeTrayLabels, OsKind, PlatformError, TrayAction};
    use cbx_platform_shared::{
        BRAND_TRAY_ICON_PNG, FileSingleInstanceLock, TRAY_APP_TITLE, TRAY_ICON_ID,
        TrayCallbackDispatchSlot, TrayController,
    };
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA,
        ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM,
        LRESULT, WPARAM,
    };
    use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TokenUser};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
        RRF_RT_ANY, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW,
        RegOpenKeyExW, RegSetValueExW,
    };
    use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, OpenProcessToken};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, IsWindow,
        MSG, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SendMessageW,
        TranslateMessage, WM_APP, WM_DESTROY, WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSW,
        WS_EX_TOOLWINDOW, WS_OVERLAPPED,
    };
    use windows::core::PCWSTR;

    use super::{
        GLOBAL_SHUTDOWN_SLOT, build_single_instance_mutex_name_with_dir, format_binary_sid,
        is_windows_startup_approved_bytes, update_explorer_disabled_hotkeys_value,
    };
    use crate::ffi::win32_hwnd::{OwnedHandle, encode_utf16_nul};

    static TRAY_DISPATCH_SLOT: TrayCallbackDispatchSlot = TrayCallbackDispatchSlot::new();
    static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
    static TRAY_OP_LOCK: Mutex<()> = Mutex::new(());
    static LAST_TRAY_CREATE_ERROR: Mutex<Option<String>> = Mutex::new(None);
    static GLOBAL_LIFECYCLE_HOST: Mutex<Option<Arc<WinLifecycleHost>>> = Mutex::new(None);

    pub(super) const WM_APP_CREATE_TRAY: u32 = WM_APP + 1;
    pub(super) const WM_APP_DESTROY_TRAY: u32 = WM_APP + 2;
    const WM_APP_SHUTDOWN_HOST: u32 = WM_APP + 3;

    const STARTUP_APPROVED_RUN_SUBKEY: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    const STARTUP_APPROVED_VALUE_NAME: &str = "ClipboardX";

    pub(super) const EXPLORER_ADVANCED_SUBKEY: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced";
    pub(super) const DISABLED_HOTKEYS_VALUE_NAME: &str = "DisabledHotkeys";

    const LIFECYCLE_HOST_CLASS_UTF16: &[u16] = &[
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
        b'L' as u16,
        b'i' as u16,
        b'f' as u16,
        b'e' as u16,
        b'c' as u16,
        b'y' as u16,
        b'c' as u16,
        b'l' as u16,
        b'e' as u16,
        0,
    ];

    #[derive(Default)]
    struct HostedTraySlot {
        active_tray: Option<TrayIcon>,
        should_maintain: bool,
    }

    thread_local! {
        static THREAD_TRAY_SLOT: RefCell<HostedTraySlot> = RefCell::new(HostedTraySlot::default());
    }

    #[derive(Debug)]
    pub(super) struct WinNamedMutexGuard(isize);

    impl Drop for WinNamedMutexGuard {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: `self.0` is an owned mutex `HANDLE` returned by `CreateMutexW`.
                unsafe {
                    let _ = CloseHandle(HANDLE(self.0 as *mut core::ffi::c_void));
                }
                self.0 = 0;
            }
        }
    }

    pub(super) enum NamedMutexOutcome {
        Acquired(WinNamedMutexGuard),
        AlreadyRunning,
        Failed,
    }

    fn query_current_user_sid_string() -> Option<String> {
        let mut raw_token = HANDLE::default();
        // SAFETY: `GetCurrentProcess()` returns a pseudo-handle; `raw_token` is closed via `OwnedHandle`.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token).is_err() } {
            return None;
        }
        let token = OwnedHandle::from_raw(raw_token)?;

        let mut buf = [0u8; 128];
        let mut returned_len = 0u32;
        // SAFETY: `token` is a valid `TOKEN_QUERY` handle and `buf` is a 128-byte stack buffer.
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw(),
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                buf.len() as u32,
                &mut returned_len,
            )
            .is_ok()
        };
        drop(token);

        let used = returned_len as usize;
        let ptr_size = std::mem::size_of::<usize>();
        if !ok || used < ptr_size * 2 || used > buf.len() {
            return None;
        }
        let mut ptr_bytes = [0u8; std::mem::size_of::<usize>()];
        ptr_bytes.copy_from_slice(&buf[..ptr_size]);
        let sid_addr = usize::from_ne_bytes(ptr_bytes);
        let buf_addr = buf.as_ptr() as usize;
        if sid_addr < buf_addr || sid_addr >= buf_addr + used {
            return None;
        }
        let offset = sid_addr - buf_addr;
        format_binary_sid(&buf[offset..used])
    }

    fn current_user_mutex_name() -> String {
        let normalized_dir = cbx_platform_shared::current_explicit_data_dir();
        let identity = query_current_user_sid_string()
            .unwrap_or_else(|| std::env::var("USERNAME").unwrap_or_else(|_| "user".to_owned()));
        build_single_instance_mutex_name_with_dir(&identity, normalized_dir.as_deref())
    }

    pub(super) fn try_acquire_named_mutex(mutex_name: &str) -> NamedMutexOutcome {
        let wide = encode_utf16_nul(mutex_name);
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 buffer alive across `CreateMutexW`;
        // `GetLastError` immediately checks whether another instance already owns the mutex.
        unsafe {
            let Ok(handle) = CreateMutexW(None, false, PCWSTR(wide.as_ptr())) else {
                return NamedMutexOutcome::Failed;
            };
            if handle.0.is_null() {
                return NamedMutexOutcome::Failed;
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                NamedMutexOutcome::AlreadyRunning
            } else {
                NamedMutexOutcome::Acquired(WinNamedMutexGuard(handle.0 as isize))
            }
        }
    }

    /// Process-lifetime single-instance guard holding BOTH the per-user named mutex and the
    /// cross-platform file lock. Holding both ensures a second launch is rejected regardless of
    /// which primitive a peer instance (or an older build) uses.
    pub(super) struct CombinedSingleInstanceGuard {
        _mutex: WinNamedMutexGuard,
        _file: FileSingleInstanceLock,
    }

    pub(super) fn try_acquire_single_instance_checked()
    -> Result<Option<Box<dyn Send>>, cbx_platform_shared::SingleInstanceLockError> {
        let name = current_user_mutex_name();
        match try_acquire_named_mutex(&name) {
            NamedMutexOutcome::Acquired(mutex_guard) => {
                match FileSingleInstanceLock::acquire_for_os(OsKind::Windows) {
                    Ok(Some(file_lock)) => Ok(Some(Box::new(CombinedSingleInstanceGuard {
                        _mutex: mutex_guard,
                        _file: file_lock,
                    }) as Box<dyn Send>)),
                    Ok(None) => Ok(None),
                    Err(err) => {
                        // Drop the named mutex (via guard) before surfacing the I/O failure.
                        drop(mutex_guard);
                        Err(err)
                    }
                }
            }
            NamedMutexOutcome::AlreadyRunning => Ok(None),
            NamedMutexOutcome::Failed => {
                // Named mutex creation failed (e.g. restricted object namespace); fall back to the
                // file lock and surface any I/O error instead of pretending another instance runs.
                match FileSingleInstanceLock::acquire_for_os(OsKind::Windows) {
                    Ok(Some(file_lock)) => Ok(Some(Box::new(file_lock) as Box<dyn Send>)),
                    Ok(None) => Ok(None),
                    Err(err) => Err(err),
                }
            }
        }
    }

    pub(super) fn try_acquire_single_instance() -> Option<Box<dyn Send>> {
        match try_acquire_single_instance_checked() {
            Ok(guard) => guard,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "single-instance lock failed with I/O error; treating as unavailable"
                );
                None
            }
        }
    }

    pub(super) fn map_tray_click_event(
        button: MouseButton,
        button_state: MouseButtonState,
        phys_x: f64,
        phys_y: f64,
    ) -> Option<TrayAction> {
        if button_state != MouseButtonState::Up {
            return None;
        }
        match button {
            MouseButton::Left => Some(TrayAction::ShowOrHide),
            MouseButton::Right => Some(TrayAction::OpenMenu {
                x: phys_x.round() as i32,
                y: phys_y.round() as i32,
            }),
            MouseButton::Middle => None,
        }
    }

    fn build_brand_tray_icon() -> Result<Icon, PlatformError> {
        let decoded = image::load_from_memory(BRAND_TRAY_ICON_PNG)
            .map_err(|err| PlatformError::tray(format!("decode brand tray icon failed: {err}")))?
            .to_rgba8();
        let (width, height) = decoded.dimensions();
        Icon::from_rgba(decoded.into_raw(), width, height)
            .map_err(|err| PlatformError::tray(format!("build tray icon pixels failed: {err}")))
    }

    fn build_native_tray_icon() -> Result<TrayIcon, PlatformError> {
        let icon = build_brand_tray_icon()?;
        TrayIconBuilder::new()
            .with_id(TRAY_ICON_ID)
            .with_tooltip(TRAY_APP_TITLE)
            .with_icon(icon)
            .build()
            .map_err(|err| PlatformError::tray(format!("create tray icon failed: {err}")))
    }

    fn recreate_hosted_tray_on_taskbar_created() {
        THREAD_TRAY_SLOT.with(|cell| {
            let Ok(mut slot) = cell.try_borrow_mut() else {
                return;
            };
            if !slot.should_maintain {
                return;
            }
            slot.active_tray = None;
            match build_native_tray_icon() {
                Ok(new_tray) => {
                    slot.active_tray = Some(new_tray);
                    tracing::info!(
                        "recreated Windows system tray icon after TaskbarCreated broadcast"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed to recreate Windows system tray icon after TaskbarCreated broadcast"
                    );
                }
            }
        });
    }

    unsafe extern "system" fn lifecycle_host_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        crate::ffi::desktop_capabilities::report_if_changed(msg, wparam.0 as u32);
        let taskbar_msg = TASKBAR_CREATED_MSG.load(Ordering::Acquire);
        if taskbar_msg != 0 && msg == taskbar_msg {
            recreate_hosted_tray_on_taskbar_created();
            return LRESULT(0);
        }

        match msg {
            WM_APP_CREATE_TRAY => {
                let outcome = THREAD_TRAY_SLOT.with(|cell| {
                    let Ok(mut slot) = cell.try_borrow_mut() else {
                        return Err("tray host state already borrowed".to_owned());
                    };
                    slot.active_tray = None;
                    match build_native_tray_icon() {
                        Ok(tray) => {
                            slot.active_tray = Some(tray);
                            slot.should_maintain = true;
                            Ok(())
                        }
                        Err(err) => {
                            slot.should_maintain = false;
                            Err(err.to_string())
                        }
                    }
                });
                match outcome {
                    Ok(()) => LRESULT(1),
                    Err(err_text) => {
                        if let Ok(mut err_slot) = LAST_TRAY_CREATE_ERROR.lock() {
                            *err_slot = Some(err_text);
                        }
                        LRESULT(0)
                    }
                }
            }
            WM_APP_DESTROY_TRAY => {
                THREAD_TRAY_SLOT.with(|cell| {
                    if let Ok(mut slot) = cell.try_borrow_mut() {
                        slot.should_maintain = false;
                        slot.active_tray = None;
                    }
                });
                LRESULT(0)
            }
            WM_APP_SHUTDOWN_HOST => {
                // SAFETY: `hwnd` was created on this lifecycle thread and is destroyed on-thread.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_QUERYENDSESSION => LRESULT(1),
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    GLOBAL_SHUTDOWN_SLOT.invoke_lock_free();
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                crate::ffi::desktop_capabilities::unregister(hwnd);
                // SAFETY: Terminates the `GetMessageW` loop running on this lifecycle thread.
                unsafe {
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            _ => {
                // SAFETY: Delegates unhandled window messages to the default Win32 procedure.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }

    pub(super) struct WinLifecycleHost {
        hwnd_raw: usize,
        worker: Mutex<Option<JoinHandle<()>>>,
    }

    impl WinLifecycleHost {
        pub(super) fn spawn() -> Result<Self, PlatformError> {
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<usize, String>>(1);
            let handle = thread::Builder::new()
                .name("cbx-win-desktop-host".to_owned())
                .spawn(move || {
                    let taskbar_wide = encode_utf16_nul("TaskbarCreated");
                    // SAFETY: `taskbar_wide` is a valid NUL-terminated UTF-16 message name.
                    let taskbar_id =
                        unsafe { RegisterWindowMessageW(PCWSTR(taskbar_wide.as_ptr())) };
                    if taskbar_id != 0 {
                        TASKBAR_CREATED_MSG.store(taskbar_id, Ordering::Release);
                    }

                    // SAFETY: Registers a top-level hidden window class (idempotent if already
                    // registered) and creates a hidden top-level `WS_EX_TOOLWINDOW | WS_OVERLAPPED`
                    // window with `hWndParent = None` (never `HWND_MESSAGE`) so shell broadcasts
                    // (`TaskbarCreated`, `WM_QUERYENDSESSION`, `WM_ENDSESSION`) are delivered.
                    let created_hwnd = unsafe {
                        GetModuleHandleW(None)
                            .map_err(|err| format!("GetModuleHandleW failed: {err}"))
                            .and_then(|hmod| {
                                let hinstance = HINSTANCE(hmod.0);
                                let wc = WNDCLASSW {
                                    lpfnWndProc: Some(lifecycle_host_wndproc),
                                    hInstance: hinstance,
                                    lpszClassName: PCWSTR(LIFECYCLE_HOST_CLASS_UTF16.as_ptr()),
                                    ..Default::default()
                                };
                                let _ = RegisterClassW(&wc);
                                CreateWindowExW(
                                    WS_EX_TOOLWINDOW,
                                    PCWSTR(LIFECYCLE_HOST_CLASS_UTF16.as_ptr()),
                                    PCWSTR(LIFECYCLE_HOST_CLASS_UTF16.as_ptr()),
                                    WS_OVERLAPPED,
                                    0,
                                    0,
                                    0,
                                    0,
                                    None,
                                    None,
                                    Some(hinstance),
                                    None,
                                )
                                .map_err(|err| {
                                    format!("CreateWindowExW lifecycle host failed: {err}")
                                })
                            })
                    };

                    let hwnd = match created_hwnd {
                        Ok(h) if !h.0.is_null() => h,
                        Ok(_) => {
                            let _ =
                                ready_tx
                                    .send(Err("CreateWindowExW returned null lifecycle host HWND"
                                        .to_owned()));
                            return;
                        }
                        Err(err) => {
                            let _ = ready_tx.send(Err(err));
                            return;
                        }
                    };

                    let _ = ready_tx.send(Ok(hwnd.0 as usize));

                    let mut msg = MSG::default();
                    loop {
                        // SAFETY: Passes `None` as the HWND filter to pump every message queued on
                        // this thread, preserving `TrayIcon` internal hidden-window click events.
                        let res = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                        if res.0 <= 0 {
                            break;
                        }
                        // SAFETY: Translates and dispatches `msg` to its target window procedure.
                        unsafe {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }

                    THREAD_TRAY_SLOT.with(|cell| {
                        *cell.borrow_mut() = HostedTraySlot::default();
                    });
                })
                .map_err(|err| {
                    PlatformError::tray(format!("spawn desktop lifecycle thread failed: {err}"))
                })?;

            let hwnd_raw = ready_rx
                .recv()
                .map_err(|_| {
                    PlatformError::tray("desktop lifecycle thread exited before init".to_owned())
                })?
                .map_err(PlatformError::tray)?;

            Ok(Self {
                hwnd_raw,
                worker: Mutex::new(Some(handle)),
            })
        }

        pub(super) fn hwnd(&self) -> HWND {
            HWND(self.hwnd_raw as *mut core::ffi::c_void)
        }
    }

    impl Drop for WinLifecycleHost {
        fn drop(&mut self) {
            let hwnd = self.hwnd();
            // SAFETY: Checks `IsWindow` before posting `WM_APP_SHUTDOWN_HOST` so the owning thread
            // destroys `hwnd`, posts `WM_QUIT` via `WM_DESTROY`, and exits `GetMessageW`.
            unsafe {
                if !hwnd.0.is_null() && IsWindow(Some(hwnd)).as_bool() {
                    let _ = PostMessageW(Some(hwnd), WM_APP_SHUTDOWN_HOST, WPARAM(0), LPARAM(0));
                }
            }
            if let Ok(mut guard) = self.worker.lock()
                && let Some(handle) = guard.take()
                && handle.thread().id() != thread::current().id()
            {
                let _ = handle.join();
            }
        }
    }

    pub(super) fn ensure_global_lifecycle_host() -> Result<Arc<WinLifecycleHost>, PlatformError> {
        let mut guard = GLOBAL_LIFECYCLE_HOST
            .lock()
            .map_err(|_| PlatformError::tray("lifecycle host mutex poisoned".to_owned()))?;
        if let Some(existing) = guard.as_ref() {
            // SAFETY: Read-only liveness check on the cached lifecycle host `HWND`.
            let alive = unsafe { IsWindow(Some(existing.hwnd())).as_bool() };
            if alive {
                return Ok(Arc::clone(existing));
            }
        }
        let fresh = Arc::new(WinLifecycleHost::spawn()?);
        *guard = Some(Arc::clone(&fresh));
        Ok(fresh)
    }

    pub(super) fn existing_lifecycle_host() -> Result<Option<Arc<WinLifecycleHost>>, PlatformError>
    {
        GLOBAL_LIFECYCLE_HOST
            .lock()
            .map(|slot| slot.clone())
            .map_err(|_| PlatformError::window("desktop lifecycle host state is unavailable"))
    }

    pub(super) fn query_launch_at_startup_approved() -> Option<bool> {
        let subkey = encode_utf16_nul(STARTUP_APPROVED_RUN_SUBKEY);
        let value_name = encode_utf16_nul(STARTUP_APPROVED_VALUE_NAME);
        let mut stack_buf = [0u8; 64];
        let mut byte_len = stack_buf.len() as u32;
        // SAFETY: Read-only `RegGetValueW` query against `HKEY_CURRENT_USER` writing at most
        // `byte_len` bytes into `stack_buf`.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                PCWSTR(value_name.as_ptr()),
                RRF_RT_ANY,
                None,
                Some(stack_buf.as_mut_ptr().cast()),
                Some(&mut byte_len),
            )
        };
        if status == ERROR_SUCCESS {
            let used = (byte_len as usize).min(stack_buf.len());
            return Some(is_windows_startup_approved_bytes(&stack_buf[..used]));
        }
        if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
            return Some(true);
        }
        if status == ERROR_MORE_DATA && byte_len > 0 && byte_len <= 4096 {
            let mut heap_buf = vec![0u8; byte_len as usize];
            let mut retry_len = byte_len;
            // SAFETY: `heap_buf` has capacity `retry_len` bytes for the second read-only query.
            let retry_status = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    PCWSTR(subkey.as_ptr()),
                    PCWSTR(value_name.as_ptr()),
                    RRF_RT_ANY,
                    None,
                    Some(heap_buf.as_mut_ptr().cast()),
                    Some(&mut retry_len),
                )
            };
            if retry_status == ERROR_SUCCESS {
                let used = (retry_len as usize).min(heap_buf.len());
                return Some(is_windows_startup_approved_bytes(&heap_buf[..used]));
            }
        }
        None
    }

    /// RAII ownership guard closing an opened or created Win32 `HKEY` via `RegCloseKey` on drop.
    struct OwnedRegKey(HKEY);

    impl OwnedRegKey {
        const fn new(hkey: HKEY) -> Self {
            Self(hkey)
        }

        const fn as_raw(&self) -> HKEY {
            self.0
        }
    }

    impl Drop for OwnedRegKey {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` is a valid opened/created Win32 registry handle owned by `Self`.
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
                self.0 = HKEY::default();
            }
        }
    }

    fn decode_reg_sz_utf16(units: &[u16], byte_len: u32) -> String {
        let u16_len = ((byte_len as usize) / 2).min(units.len());
        let slice = &units[..u16_len];
        let nul_pos = slice.iter().position(|&u| u == 0).unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..nul_pos])
    }

    /// Reads the `DisabledHotkeys` `REG_SZ` value under `HKCU\<subkey>` using pure in-process
    /// Win32 Registry APIs (`RegOpenKeyExW` + `RegGetValueW` + `RegCloseKey`) without spawning
    /// any external shell or command-line utility.
    pub(super) fn read_disabled_hotkeys_at(subkey: &str) -> Result<Option<String>, PlatformError> {
        let subkey_wide = encode_utf16_nul(subkey);
        let value_wide = encode_utf16_nul(DISABLED_HOTKEYS_VALUE_NAME);
        let mut raw_key = HKEY::default();
        // SAFETY: Opens `HKCU\<subkey>` with read-only `KEY_QUERY_VALUE` permissions; on success
        // `raw_key` is immediately wrapped in `OwnedRegKey` to guarantee `RegCloseKey`.
        let open_status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_wide.as_ptr()),
                Some(0),
                KEY_QUERY_VALUE,
                &mut raw_key,
            )
        };
        if open_status == ERROR_FILE_NOT_FOUND || open_status == ERROR_PATH_NOT_FOUND {
            return Ok(None);
        }
        if open_status != ERROR_SUCCESS {
            return Err(PlatformError::hotkey(format!(
                "open registry key HKCU\\{subkey} failed (Win32 error {})",
                open_status.0
            )));
        }
        let key = OwnedRegKey::new(raw_key);

        let mut stack_units = [0u16; 128];
        let mut byte_len = (stack_units.len() * std::mem::size_of::<u16>()) as u32;
        // SAFETY: Queries `DisabledHotkeys` (`RRF_RT_REG_SZ`) from `key.as_raw()` into `stack_units`
        // bounded by `byte_len` bytes.
        let status = unsafe {
            RegGetValueW(
                key.as_raw(),
                PCWSTR::null(),
                PCWSTR(value_wide.as_ptr()),
                RRF_RT_REG_SZ,
                None,
                Some(stack_units.as_mut_ptr().cast()),
                Some(&mut byte_len),
            )
        };
        if status == ERROR_SUCCESS {
            return Ok(Some(decode_reg_sz_utf16(&stack_units, byte_len)));
        }
        if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
            return Ok(None);
        }
        if status == ERROR_MORE_DATA && byte_len > 0 && byte_len <= 8192 {
            let unit_cap = (byte_len as usize).div_ceil(2) + 1;
            let mut heap_units = vec![0u16; unit_cap];
            let mut retry_bytes = (heap_units.len() * std::mem::size_of::<u16>()) as u32;
            // SAFETY: `heap_units` provides `retry_bytes` capacity for the second `RegGetValueW` read.
            let retry_status = unsafe {
                RegGetValueW(
                    key.as_raw(),
                    PCWSTR::null(),
                    PCWSTR(value_wide.as_ptr()),
                    RRF_RT_REG_SZ,
                    None,
                    Some(heap_units.as_mut_ptr().cast()),
                    Some(&mut retry_bytes),
                )
            };
            if retry_status == ERROR_SUCCESS {
                return Ok(Some(decode_reg_sz_utf16(&heap_units, retry_bytes)));
            }
            return Err(PlatformError::hotkey(format!(
                "read registry value DisabledHotkeys failed on retry (Win32 error {})",
                retry_status.0
            )));
        }
        Err(PlatformError::hotkey(format!(
            "read registry value DisabledHotkeys failed (Win32 error {})",
            status.0
        )))
    }

    /// Non-destructively sets or clears `'V'` inside `HKCU\<subkey>\DisabledHotkeys` using pure
    /// in-process Win32 Registry APIs (`RegCreateKeyExW` / `RegSetValueExW` / `RegDeleteValueW` /
    /// `RegCloseKey`), preserving any other disabled shortcut letters and deleting the value
    /// cleanly when the resulting string becomes empty.
    pub(super) fn write_win_v_disabled_at(
        subkey: &str,
        disable_v: bool,
    ) -> Result<(), PlatformError> {
        let existing = read_disabled_hotkeys_at(subkey)?;
        let updated = update_explorer_disabled_hotkeys_value(existing.as_deref(), disable_v);
        let subkey_wide = encode_utf16_nul(subkey);
        let value_wide = encode_utf16_nul(DISABLED_HOTKEYS_VALUE_NAME);

        match updated {
            Some(new_value) => {
                let mut raw_key = HKEY::default();
                // SAFETY: Opens or creates `HKCU\<subkey>` with `KEY_SET_VALUE | KEY_QUERY_VALUE`;
                // `raw_key` is wrapped in `OwnedRegKey` so `RegCloseKey` always executes.
                let create_status = unsafe {
                    RegCreateKeyExW(
                        HKEY_CURRENT_USER,
                        PCWSTR(subkey_wide.as_ptr()),
                        Some(0),
                        PCWSTR::null(),
                        REG_OPTION_NON_VOLATILE,
                        KEY_SET_VALUE | KEY_QUERY_VALUE,
                        None,
                        &mut raw_key,
                        None,
                    )
                };
                if create_status != ERROR_SUCCESS {
                    return Err(PlatformError::hotkey(format!(
                        "create or open registry key HKCU\\{subkey} failed (Win32 error {})",
                        create_status.0
                    )));
                }
                let key = OwnedRegKey::new(raw_key);

                let data_units = encode_utf16_nul(&new_value);
                let mut data_bytes = Vec::with_capacity(data_units.len() * 2);
                for unit in data_units {
                    data_bytes.extend_from_slice(&unit.to_ne_bytes());
                }

                // SAFETY: Writes a NUL-terminated UTF-16 `REG_SZ` byte slice to `DisabledHotkeys`.
                let set_status = unsafe {
                    RegSetValueExW(
                        key.as_raw(),
                        PCWSTR(value_wide.as_ptr()),
                        Some(0),
                        REG_SZ,
                        Some(&data_bytes),
                    )
                };
                if set_status != ERROR_SUCCESS {
                    return Err(PlatformError::hotkey(format!(
                        "write registry value DisabledHotkeys failed (Win32 error {})",
                        set_status.0
                    )));
                }
                Ok(())
            }
            None => {
                let mut raw_key = HKEY::default();
                // SAFETY: Opens `HKCU\<subkey>` with `KEY_SET_VALUE` to remove `DisabledHotkeys`.
                let open_status = unsafe {
                    RegOpenKeyExW(
                        HKEY_CURRENT_USER,
                        PCWSTR(subkey_wide.as_ptr()),
                        Some(0),
                        KEY_SET_VALUE,
                        &mut raw_key,
                    )
                };
                if open_status == ERROR_FILE_NOT_FOUND || open_status == ERROR_PATH_NOT_FOUND {
                    return Ok(());
                }
                if open_status != ERROR_SUCCESS {
                    return Err(PlatformError::hotkey(format!(
                        "open registry key HKCU\\{subkey} for delete failed (Win32 error {})",
                        open_status.0
                    )));
                }
                let key = OwnedRegKey::new(raw_key);

                // SAFETY: Deletes `DisabledHotkeys` from `key.as_raw()`; `ERROR_FILE_NOT_FOUND`
                // means the value is already absent.
                let del_status =
                    unsafe { RegDeleteValueW(key.as_raw(), PCWSTR(value_wide.as_ptr())) };
                if del_status == ERROR_SUCCESS || del_status == ERROR_FILE_NOT_FOUND {
                    Ok(())
                } else {
                    Err(PlatformError::hotkey(format!(
                        "delete registry value DisabledHotkeys failed (Win32 error {})",
                        del_status.0
                    )))
                }
            }
        }
    }

    type TrayWakeupSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync + 'static>>>>;

    struct WinTrayController {
        host: Arc<WinLifecycleHost>,
        owns_dispatch: AtomicBool,
        rx: Mutex<std::sync::mpsc::Receiver<TrayAction>>,
        wakeup: TrayWakeupSlot,
    }

    impl TrayController for WinTrayController {
        fn poll_action(&self) -> Option<TrayAction> {
            if !self.owns_dispatch.load(Ordering::Acquire) {
                return None;
            }
            self.rx.lock().ok()?.try_recv().ok()
        }

        fn sync_labels(&self, _labels: &NativeTrayLabels) {}

        fn set_wakeup_callback(&self, callback: Arc<dyn Fn() + Send + Sync + 'static>) -> bool {
            if let Ok(mut slot) = self.wakeup.lock() {
                *slot = Some(callback);
                true
            } else {
                false
            }
        }
    }

    impl Drop for WinTrayController {
        fn drop(&mut self) {
            if self.owns_dispatch.swap(false, Ordering::AcqRel) {
                TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
                TRAY_DISPATCH_SLOT.release_dispatcher();
            }
            if let Ok(mut slot) = self.wakeup.lock() {
                *slot = None;
            }
            let hwnd = self.host.hwnd();
            // SAFETY: Synchronously instructs the owning lifecycle thread to drop its hosted
            // `TrayIcon` instance before releasing the single-consumer dispatch slot.
            unsafe {
                if !hwnd.0.is_null() && IsWindow(Some(hwnd)).as_bool() {
                    let _ =
                        SendMessageW(hwnd, WM_APP_DESTROY_TRAY, Some(WPARAM(0)), Some(LPARAM(0)));
                }
            }
        }
    }

    pub(super) fn create_tray(
        _initial_labels: &NativeTrayLabels,
    ) -> Result<Box<dyn TrayController>, PlatformError> {
        let host = ensure_global_lifecycle_host()?;
        let _op_guard = TRAY_OP_LOCK
            .lock()
            .map_err(|_| PlatformError::tray("tray operation mutex poisoned".to_owned()))?;
        if let Ok(mut err_slot) = LAST_TRAY_CREATE_ERROR.lock() {
            *err_slot = None;
        }
        // SAFETY: Synchronously dispatches `WM_APP_CREATE_TRAY` to the live lifecycle host window
        // so `TrayIcon` is constructed and pumped on the dedicated lifecycle message thread.
        let created = unsafe {
            SendMessageW(
                host.hwnd(),
                WM_APP_CREATE_TRAY,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
        };
        if created.0 == 0 {
            let detail = LAST_TRAY_CREATE_ERROR
                .lock()
                .ok()
                .and_then(|mut g| g.take())
                .unwrap_or_else(|| "create tray icon on lifecycle host failed".to_owned());
            return Err(PlatformError::tray(detail));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let wakeup: TrayWakeupSlot = Arc::new(Mutex::new(None));
        let owns_dispatch = TRAY_DISPATCH_SLOT.ensure_single_dispatcher();
        if owns_dispatch {
            let handler_wakeup = Arc::clone(&wakeup);
            TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
                if let TrayIconEvent::Click {
                    button,
                    button_state,
                    position,
                    ..
                } = ev
                    && let Some(action) =
                        map_tray_click_event(button, button_state, position.x, position.y)
                    && tx.send(action).is_ok()
                {
                    let cb = handler_wakeup.lock().ok().and_then(|g| g.clone());
                    if let Some(cb) = cb {
                        cb();
                    }
                }
            }));
        }
        Ok(Box::new(WinTrayController {
            host,
            owns_dispatch: AtomicBool::new(owns_dispatch),
            rx: Mutex::new(rx),
            wakeup,
        }))
    }
}

#[cfg(target_os = "windows")]
impl DesktopBackend for WinDesktopBackend {
    fn watch_capability_changes(
        &self,
        on_change: DesktopCapabilityChangeSink,
    ) -> Result<Option<DesktopCapabilitySubscription>, PlatformError> {
        let Some(host) = win_impl::existing_lifecycle_host()? else {
            return Ok(None);
        };
        crate::ffi::desktop_capabilities::watch(host.hwnd(), on_change).map(Some)
    }

    fn try_acquire_single_instance(&self) -> Option<Box<dyn Send>> {
        win_impl::try_acquire_single_instance()
    }

    fn try_acquire_single_instance_checked(
        &self,
    ) -> Result<Option<Box<dyn Send>>, cbx_platform_shared::SingleInstanceLockError> {
        win_impl::try_acquire_single_instance_checked()
    }

    fn sync_launch_at_startup(&self, enabled: bool) -> Result<(), PlatformError> {
        sync_launch_at_startup_for_os(OsKind::Windows, enabled)
    }

    fn is_launch_at_startup_approved(&self) -> Option<bool> {
        win_impl::query_launch_at_startup_approved()
    }

    fn register_shutdown_flush(&self, hook: ShutdownFlushHook) -> ShutdownHookGuard {
        let _ = win_impl::ensure_global_lifecycle_host();
        GLOBAL_SHUTDOWN_SLOT.register(hook)
    }

    fn create_tray(
        &self,
        initial_labels: &NativeTrayLabels,
    ) -> Result<Box<dyn TrayController>, PlatformError> {
        win_impl::create_tray(initial_labels)
    }

    fn supports_native_win_v_takeover(&self) -> bool {
        true
    }

    fn is_native_win_v_takeover_enabled(&self) -> bool {
        win_impl::read_disabled_hotkeys_at(win_impl::EXPLORER_ADVANCED_SUBKEY)
            .ok()
            .is_some_and(|val| is_explorer_win_v_disabled_in_value(val.as_deref()))
    }

    fn set_native_win_v_takeover(&self, enabled: bool) -> Result<(), PlatformError> {
        win_impl::write_win_v_disabled_at(win_impl::EXPLORER_ADVANCED_SUBKEY, enabled)
    }
}

#[cfg(not(target_os = "windows"))]
impl DesktopBackend for WinDesktopBackend {
    fn try_acquire_single_instance(&self) -> Option<Box<dyn Send>> {
        None
    }

    fn sync_launch_at_startup(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::unsupported(
            "Windows desktop backend is unavailable on non-Windows targets".to_owned(),
        ))
    }

    fn register_shutdown_flush(&self, hook: ShutdownFlushHook) -> ShutdownHookGuard {
        GLOBAL_SHUTDOWN_SLOT.register(hook)
    }

    fn create_tray(
        &self,
        _initial_labels: &NativeTrayLabels,
    ) -> Result<Box<dyn TrayController>, PlatformError> {
        Err(PlatformError::unsupported(
            "Windows desktop backend is unavailable on non-Windows targets".to_owned(),
        ))
    }
}

#[cfg(test)]
#[path = "desktop_tests.rs"]
mod tests;
