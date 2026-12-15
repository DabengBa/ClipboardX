//! Low-level Win32 clipboard lock guards, hidden `HWND_MESSAGE` owner windows, global memory
//! readers/writers, privacy marker probes, and budget-bounded custom registered format (`>= 0xC000`)
//! enumeration and atomic injection helpers.

use std::cell::RefCell;
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use cbx_model::{
    CapturedNativeFormat, MAX_SINGLE_NATIVE_FORMAT_BYTES, MAX_TOTAL_NATIVE_BATCH_BYTES, OsKind,
    PlatformError,
};
use cbx_platform_shared::{
    NativeFormatBudgetCollector, WINDOWS_DWORD_FLAG_CONFIDENTIAL_FORMATS,
    WINDOWS_PRESENCE_CONFIDENTIAL_FORMATS, is_forbidden_native_raw_format,
    is_windows_confidential_format_value, windows_emitted_confidential_markers,
};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EnumClipboardFormats, GetClipboardData, GetClipboardFormatNameW,
    GetClipboardOwner, IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
    SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_MESSAGE, IsHungAppWindow, RegisterClassW,
    WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
};
use windows::core::PCWSTR;

use super::win32_hwnd::encode_utf16_nul;

pub(crate) const CF_DIB_ID: u32 = 8;
pub(crate) const CF_UNICODETEXT_ID: u32 = 13;
pub(crate) const CF_HDROP_ID: u32 = 15;
pub(crate) const CF_LOCALE_ID: u32 = 16;
pub(crate) const CF_DIBV5_ID: u32 = 17;
pub(crate) const REGISTERED_FORMAT_MIN_ID: u32 = 0xC000;

const OPEN_CLIPBOARD_ATTEMPTS: usize = 6;
const OPEN_CLIPBOARD_RETRY_MS: u64 = 12;
const MAX_ENUMERATED_FORMATS: usize = 256;

pub(crate) struct CachedPrivacyFormats {
    pub(crate) presence_only: Vec<(&'static str, u32)>,
    pub(crate) dword_flags: Vec<(&'static str, u32)>,
}

pub(crate) struct CachedCustomFormats {
    pub(crate) html_id: u32,
    pub(crate) rtf_id: u32,
    pub(crate) png_id: u32,
    pub(crate) mime_png_id: u32,
}

pub(crate) fn register_format_id(name: &str) -> u32 {
    let wide = encode_utf16_nul(name);
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 buffer alive across `RegisterClipboardFormatW`.
    unsafe { RegisterClipboardFormatW(PCWSTR::from_raw(wide.as_ptr())) }
}

pub(crate) fn cached_privacy_formats() -> &'static CachedPrivacyFormats {
    static FORMATS: OnceLock<CachedPrivacyFormats> = OnceLock::new();
    FORMATS.get_or_init(|| {
        let presence_only = WINDOWS_PRESENCE_CONFIDENTIAL_FORMATS
            .iter()
            .filter_map(|&name| {
                let id = register_format_id(name);
                (id != 0).then_some((name, id))
            })
            .collect();
        let dword_flags = WINDOWS_DWORD_FLAG_CONFIDENTIAL_FORMATS
            .iter()
            .filter_map(|&name| {
                let id = register_format_id(name);
                (id != 0).then_some((name, id))
            })
            .collect();
        CachedPrivacyFormats {
            presence_only,
            dword_flags,
        }
    })
}

pub(crate) fn cached_custom_formats() -> &'static CachedCustomFormats {
    static FORMATS: OnceLock<CachedCustomFormats> = OnceLock::new();
    FORMATS.get_or_init(|| CachedCustomFormats {
        html_id: register_format_id("HTML Format"),
        rtf_id: register_format_id("Rich Text Format"),
        png_id: register_format_id("PNG"),
        mime_png_id: register_format_id("image/png"),
    })
}

unsafe extern "system" fn clipboard_msg_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Forwards message-only clipboard window messages to Win32 default window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn ensure_message_window_class() -> &'static [u16] {
    static CLASS_NAME: OnceLock<Vec<u16>> = OnceLock::new();
    CLASS_NAME.get_or_init(|| {
        let name = encode_utf16_nul("ClipboardXNativeMsgWindow");
        // SAFETY: Registers a lightweight message-only window class once per process.
        unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(clipboard_msg_wndproc),
                hInstance: hinstance.into(),
                lpszClassName: PCWSTR::from_raw(name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        }
        name
    })
}

pub(crate) struct OwnedMessageWindow(pub(crate) HWND);

impl OwnedMessageWindow {
    pub(crate) fn create() -> Option<Self> {
        let class_name = ensure_message_window_class();
        // SAFETY: Creates a hidden `HWND_MESSAGE` window owned by the calling thread so every
        // `OpenClipboard(Some(hwnd))` call passes a valid non-null process HWND.
        let hwnd = unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                PCWSTR::from_raw(class_name.as_ptr()),
                PCWSTR::null(),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinstance.into()),
                None,
            )
            .ok()?
        };
        if hwnd.0.is_null() {
            None
        } else {
            Some(Self(hwnd))
        }
    }
}

impl Drop for OwnedMessageWindow {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: Destroys the thread-owned message-only window created in `create`.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
}

thread_local! {
    static THREAD_CLIPBOARD_HWND: RefCell<Option<OwnedMessageWindow>> = const { RefCell::new(None) };
}

fn current_thread_owner_hwnd() -> Option<HWND> {
    THREAD_CLIPBOARD_HWND.with(|slot| {
        let mut borrow = slot.borrow_mut();
        if borrow.is_none() {
            *borrow = OwnedMessageWindow::create();
        }
        borrow.as_ref().map(|w| w.0)
    })
}

pub(crate) struct ClipboardOpenGuard;

impl ClipboardOpenGuard {
    pub(crate) fn open() -> Option<Self> {
        let owner_hwnd = current_thread_owner_hwnd()?;
        Self::open_with_hwnd(owner_hwnd)
    }

    pub(crate) fn open_with_hwnd(owner_hwnd: HWND) -> Option<Self> {
        for attempt in 0..OPEN_CLIPBOARD_ATTEMPTS {
            // SAFETY: Passes a valid non-null `HWND_MESSAGE` owned by the current thread;
            // `Drop` unconditionally pairs `CloseClipboard`.
            if unsafe { OpenClipboard(Some(owner_hwnd)).is_ok() } {
                return Some(Self);
            }
            if attempt + 1 < OPEN_CLIPBOARD_ATTEMPTS {
                thread::sleep(Duration::from_millis(OPEN_CLIPBOARD_RETRY_MS));
            }
        }
        None
    }
}

impl Drop for ClipboardOpenGuard {
    fn drop(&mut self) {
        // SAFETY: Paired strictly with a successful `OpenClipboard` call on this thread.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

struct GlobalLockGuard {
    handle: HGLOBAL,
}

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        // SAFETY: Paired strictly with a successful `GlobalLock` on the same live `HGLOBAL`.
        unsafe {
            let _ = GlobalUnlock(self.handle);
        }
    }
}

fn decode_dword_prefix(raw: &[u8]) -> Option<u32> {
    let &[b0, b1, b2, b3, ..] = raw else {
        return None;
    };
    Some(u32::from_le_bytes([b0, b1, b2, b3]))
}

/// Reads a little-endian `DWORD` payload from an already-opened Win32 clipboard format.
///
/// # Safety
/// The calling thread must currently hold the Win32 clipboard open via `OpenClipboard`.
pub(crate) unsafe fn read_clipboard_dword_unlocked(format_id: u32) -> Option<u32> {
    // SAFETY: Caller guarantees clipboard is open; handle is owned by the system clipboard.
    let handle = unsafe { GetClipboardData(format_id).ok()? };
    if handle.0.is_null() {
        return None;
    }
    let hglobal = HGLOBAL(handle.0);
    // SAFETY: `hglobal` is a live clipboard global memory handle while the clipboard is open.
    let size = unsafe { GlobalSize(hglobal) };
    if size < std::mem::size_of::<u32>() {
        return None;
    }
    // SAFETY: Locks `hglobal` to read 4 bytes (`DWORD`) without mutating memory.
    let locked = unsafe { GlobalLock(hglobal) };
    if locked.is_null() {
        return None;
    }
    let _unlock_guard = GlobalLockGuard { handle: hglobal };
    // SAFETY: `size >= 4` and `locked` remains pinned until `_unlock_guard` drops.
    let bytes = unsafe { std::slice::from_raw_parts(locked.cast::<u8>(), 4) };
    decode_dword_prefix(bytes)
}

/// Copies up to `max_copy_bytes` from an already-opened Win32 clipboard format handle.
///
/// # Safety
/// The calling thread must currently hold the Win32 clipboard open via `OpenClipboard`.
pub(crate) unsafe fn read_clipboard_bytes_unlocked(
    format_id: u32,
    max_copy_bytes: usize,
    reject_oversized: bool,
) -> Option<Vec<u8>> {
    // SAFETY: Caller guarantees clipboard is open; handle is owned by the system clipboard.
    let handle = unsafe { GetClipboardData(format_id).ok()? };
    if handle.0.is_null() {
        return None;
    }
    let hglobal = HGLOBAL(handle.0);
    // SAFETY: `hglobal` is a live clipboard memory handle while the clipboard lock is held.
    let total_size = unsafe { GlobalSize(hglobal) };
    if total_size == 0 || (reject_oversized && total_size > max_copy_bytes) {
        return None;
    }
    let copy_len = total_size.min(max_copy_bytes);
    // SAFETY: Locks `hglobal` for read-only access; `GlobalLockGuard` guarantees `GlobalUnlock`.
    let locked = unsafe { GlobalLock(hglobal) };
    if locked.is_null() {
        return None;
    }
    let _unlock_guard = GlobalLockGuard { handle: hglobal };
    // SAFETY: `copy_len <= total_size` and `locked` remains pinned until `_unlock_guard` drops.
    let slice = unsafe { std::slice::from_raw_parts(locked.cast::<u8>(), copy_len) };
    Some(slice.to_vec())
}

const fn standard_format_label(fmt: u32) -> Option<&'static str> {
    match fmt {
        1 => Some("CF_TEXT"),
        2 => Some("CF_BITMAP"),
        3 => Some("CF_METAFILEPICT"),
        4 => Some("CF_SYLK"),
        5 => Some("CF_DIF"),
        6 => Some("CF_TIFF"),
        7 => Some("CF_OEMTEXT"),
        CF_DIB_ID => Some("CF_DIB"),
        9 => Some("CF_PALETTE"),
        10 => Some("CF_PENDATA"),
        11 => Some("CF_RIFF"),
        12 => Some("CF_WAVE"),
        CF_UNICODETEXT_ID => Some("CF_UNICODETEXT"),
        14 => Some("CF_ENHMETAFILE"),
        CF_HDROP_ID => Some("CF_HDROP"),
        CF_LOCALE_ID => Some("CF_LOCALE"),
        CF_DIBV5_ID => Some("CF_DIBV5"),
        0x0080 => Some("CF_OWNERDISPLAY"),
        _ => None,
    }
}

/// Enumerates all advertised Win32 clipboard format names and optionally captures safe custom
/// registered formats (`fmt >= 0xC000`) into a [`NativeFormatBudgetCollector`] within the same
/// `OpenClipboard` lock.
///
/// # Safety
/// The calling thread must currently hold the Win32 clipboard open via `OpenClipboard`.
pub(crate) unsafe fn enumerate_formats_and_native_raw_unlocked(
    collect_native_raw: bool,
) -> (Vec<String>, Vec<CapturedNativeFormat>) {
    let mut names = Vec::new();
    let mut custom_candidates: Vec<(u32, String)> = Vec::new();
    let mut fmt = 0u32;
    let mut name_buf = [0u16; 256];

    // First pass: enumerate all advertised format names without materializing any clipboard payload.
    for _ in 0..MAX_ENUMERATED_FORMATS {
        // SAFETY: `EnumClipboardFormats` iterates registered formats while clipboard is open.
        fmt = unsafe { EnumClipboardFormats(fmt) };
        if fmt == 0 {
            break;
        }
        if fmt < REGISTERED_FORMAT_MIN_ID {
            if let Some(std_name) = standard_format_label(fmt) {
                names.push(std_name.to_owned());
            }
            continue;
        }

        // SAFETY: `GetClipboardFormatNameW` writes at most `name_buf.len()` UTF-16 code units.
        let len = unsafe { GetClipboardFormatNameW(fmt, &mut name_buf) };
        if len <= 0 || (len as usize) > name_buf.len() {
            continue;
        }
        let name = String::from_utf16_lossy(&name_buf[..len as usize]);
        names.push(name.clone());
        if collect_native_raw {
            custom_candidates.push((fmt, name));
        }
    }

    // Second pass: materialize safe custom registered formats only when not a deferred Word link
    // object and the clipboard owner window is responsive (avoiding 5s `WM_RENDERFORMAT` stalls).
    let mut collector = NativeFormatBudgetCollector::new(OsKind::Windows);
    // SAFETY: Read-only Win32 queries testing whether the clipboard owner window is currently hung.
    let owner_is_hung = unsafe {
        GetClipboardOwner()
            .ok()
            .filter(|owner| !owner.0.is_null())
            .is_some_and(|owner| IsHungAppWindow(owner).as_bool())
    };
    if owner_is_hung {
        tracing::debug!("skipping custom Win32 clipboard format materialization for hung owner");
    }
    if collect_native_raw
        && !owner_is_hung
        && !cbx_platform_shared::has_deferred_word_link_formats(&names)
    {
        for (fmt, name) in custom_candidates {
            if collector.remaining_budget_bytes() == 0 || !collector.can_accept_name(&name) {
                continue;
            }

            // SAFETY: Clipboard is open and `name` passed `is_forbidden_native_raw_format`
            // pre-check, avoiding hazardous OLE/GDI/Shell delayed-rendering handles.
            let Ok(handle) = (unsafe { GetClipboardData(fmt) }) else {
                continue;
            };
            if handle.0.is_null() {
                continue;
            }
            let hglobal = HGLOBAL(handle.0);
            // SAFETY: `hglobal` is a live clipboard global memory block while the clipboard lock is held.
            let total_size = unsafe { GlobalSize(hglobal) };
            if !collector.can_accept_len(total_size) {
                continue;
            }
            // SAFETY: Locks `hglobal` only after confirming `1 <= total_size <= 16 MiB` and remaining
            // batch budget sufficiency; `GlobalLockGuard` guarantees `GlobalUnlock`.
            let locked = unsafe { GlobalLock(hglobal) };
            if locked.is_null() {
                continue;
            }
            let _unlock_guard = GlobalLockGuard { handle: hglobal };
            // SAFETY: `total_size` bytes are valid and pinned for the lifetime of `_unlock_guard`.
            let bytes =
                unsafe { std::slice::from_raw_parts(locked.cast::<u8>(), total_size).to_vec() };
            let _ = collector.try_push(name, bytes);
        }
    }

    (names, collector.finish())
}

/// Checks OS confidential markers inside an already-opened Win32 clipboard session.
///
/// # Safety
/// The calling thread must currently hold the Win32 clipboard open via `OpenClipboard`.
pub(crate) unsafe fn check_confidential_unlocked() -> bool {
    let formats = cached_privacy_formats();
    for &(name, fmt_id) in &formats.presence_only {
        // SAFETY: `IsClipboardFormatAvailable` is safe while holding the clipboard lock.
        if unsafe { IsClipboardFormatAvailable(fmt_id).is_ok() }
            && is_windows_confidential_format_value(name, None)
        {
            return true;
        }
    }
    for &(name, fmt_id) in &formats.dword_flags {
        // SAFETY: Safe query while clipboard is open.
        if unsafe { IsClipboardFormatAvailable(fmt_id).is_ok() } {
            // SAFETY: Clipboard is open on the current thread.
            let dword_val = unsafe { read_clipboard_dword_unlocked(fmt_id) };
            if is_windows_confidential_format_value(name, dword_val) {
                return true;
            }
        }
    }
    false
}

/// Allocates moveable global memory and places `bytes` onto an already-opened Win32 clipboard.
///
/// # Safety
/// The calling thread must hold the Win32 clipboard open and own it via `EmptyClipboard`.
pub(crate) unsafe fn set_clipboard_bytes_unlocked(
    format_id: u32,
    bytes: &[u8],
) -> Result<(), PlatformError> {
    if format_id == 0 {
        return Err(PlatformError::Clipboard(
            "invalid zero Win32 clipboard format ID".to_owned(),
        ));
    }
    // SAFETY: Allocates moveable global heap block sized to `bytes.len().max(1)`.
    let hglobal = unsafe {
        GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))
            .map_err(|err| PlatformError::Clipboard(format!("GlobalAlloc failed: {err}")))?
    };
    // SAFETY: Locks newly allocated `hglobal` to copy `bytes`.
    let locked = unsafe { GlobalLock(hglobal) };
    if locked.is_null() {
        // SAFETY: `SetClipboardData` was not called yet; caller still owns `hglobal` and must free it.
        unsafe {
            let _ = GlobalFree(Some(hglobal));
        }
        return Err(PlatformError::Clipboard(
            "GlobalLock returned null".to_owned(),
        ));
    }
    if !bytes.is_empty() {
        // SAFETY: `locked` has at least `bytes.len()` writable bytes and does not overlap `bytes`.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), locked.cast::<u8>(), bytes.len());
        }
    }
    // SAFETY: Unlocks `hglobal` prior to transferring ownership to `SetClipboardData`.
    unsafe {
        let _ = GlobalUnlock(hglobal);
    }

    // SAFETY: Transfers ownership of `hglobal` to the OS clipboard on `Ok`; on `Err`, free it.
    let set_res = unsafe { SetClipboardData(format_id, Some(HANDLE(hglobal.0))) };
    if let Err(err) = set_res {
        // SAFETY: `SetClipboardData` failed, so ownership remained with the caller.
        unsafe {
            let _ = GlobalFree(Some(hglobal));
        }
        return Err(PlatformError::Clipboard(format!(
            "SetClipboardData({format_id}) failed: {err}"
        )));
    }
    Ok(())
}

/// Atomically writes all Windows standard confidential/history-exclusion clipboard formats
/// (`ExcludeClipboardContentFromMonitorProcessing`, `Clipboard Viewer Ignore`,
/// `CanIncludeInClipboardHistory = 0`, `CanUploadToCloudClipboard = 0`) inside an already-opened
/// and emptied Win32 clipboard lock.
///
/// # Safety
/// The calling thread must hold the Win32 clipboard open and own it via `EmptyClipboard`.
pub(crate) unsafe fn write_confidential_markers_unlocked() -> Result<(), PlatformError> {
    let cached = cached_privacy_formats();
    for marker in windows_emitted_confidential_markers() {
        let fmt_id = cached
            .presence_only
            .iter()
            .chain(cached.dword_flags.iter())
            .find(|&&(name, _)| name.eq_ignore_ascii_case(marker.format_name))
            .map(|&(_, id)| id)
            .unwrap_or_else(|| register_format_id(marker.format_name));
        if fmt_id == 0 {
            return Err(PlatformError::Clipboard(format!(
                "register Win32 privacy format `{}` failed",
                marker.format_name
            )));
        }
        // SAFETY: Caller holds the emptied clipboard open on this thread.
        unsafe {
            set_clipboard_bytes_unlocked(fmt_id, marker.payload)?;
        }
    }
    Ok(())
}

/// Registers and writes all safe Windows-native raw formats from `native_formats` inside an
/// already-opened and emptied Win32 clipboard lock.
///
/// # Safety
/// The calling thread must hold the Win32 clipboard open and own it via `EmptyClipboard`.
pub(crate) unsafe fn write_registered_native_formats_unlocked(
    native_formats: &[CapturedNativeFormat],
) -> Result<(), PlatformError> {
    let mut seen_names: Vec<&str> = Vec::new();
    let mut total_written: usize = 0;

    for nf in native_formats {
        if nf.os_kind != OsKind::Windows {
            continue;
        }
        let trimmed = nf.format_name.trim();
        if trimmed.is_empty()
            || nf.bytes.is_empty()
            || nf.bytes.len() > MAX_SINGLE_NATIVE_FORMAT_BYTES
            || is_forbidden_native_raw_format(trimmed)
            || seen_names
                .iter()
                .any(|prev| prev.eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        let Some(next_total) = total_written.checked_add(nf.bytes.len()) else {
            continue;
        };
        if next_total > MAX_TOTAL_NATIVE_BATCH_BYTES {
            continue;
        }

        let fmt_id = register_format_id(trimmed);
        if fmt_id >= REGISTERED_FORMAT_MIN_ID {
            // SAFETY: Caller holds the emptied clipboard open on this thread.
            unsafe {
                set_clipboard_bytes_unlocked(fmt_id, &nf.bytes)?;
            }
            seen_names.push(trimmed);
            total_written = next_total;
        }
    }
    Ok(())
}
