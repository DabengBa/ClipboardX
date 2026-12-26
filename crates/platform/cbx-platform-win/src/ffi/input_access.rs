//! Read-only input desktop and integrity level verification for sensitive keyboard input.

use cbx_domain::{ForegroundWindowToken, RuntimeCapabilityState};
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, HANDLE, HWND};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel,
};
use windows::Win32::System::StationsAndDesktops::{
    GetThreadDesktop, GetUserObjectInformationW, UOI_IO,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
use windows::core::{BOOL, Error};

use super::win32_hwnd::OwnedHandle;

fn desktop_receives_input(thread_id: u32) -> Option<bool> {
    // SAFETY: The ID was supplied by Win32. The returned desktop handle is borrowed.
    let desktop = unsafe { GetThreadDesktop(thread_id) }.ok()?;
    let mut input = BOOL(0);
    // SAFETY: The desktop handle is live and `input` is writable BOOL-sized storage.
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_IO,
            Some((&mut input as *mut BOOL).cast()),
            size_of::<BOOL>() as u32,
            None,
        )
    }
    .ok()?;
    Some(input.as_bool())
}

fn integrity_level(process: HANDLE) -> Result<Option<u32>, Error> {
    let mut token = HANDLE::default();
    // SAFETY: The caller provides a live process handle and token points to writable storage.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }?;
    let Some(token) = OwnedHandle::from_raw(token) else {
        return Ok(None);
    };
    let mut bytes = 0;
    // SAFETY: A null result buffer with zero length asks for the required size.
    let _ =
        unsafe { GetTokenInformation(token.as_raw(), TokenIntegrityLevel, None, 0, &mut bytes) };
    let requested = bytes;
    if !(size_of::<TOKEN_MANDATORY_LABEL>()..=4096).contains(&(requested as usize)) {
        return Ok(None);
    }
    let mut buffer = vec![0_usize; (requested as usize).div_ceil(size_of::<usize>())];
    // SAFETY: The allocation is aligned for TOKEN_MANDATORY_LABEL and provides at least
    // `requested` writable bytes. The returned SID in the buffer remains live until the function returns.
    unsafe {
        GetTokenInformation(
            token.as_raw(),
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            requested,
            &mut bytes,
        )?;
        if bytes > requested || (bytes as usize) < size_of::<TOKEN_MANDATORY_LABEL>() {
            return Ok(None);
        }
        let label = &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        if label.Label.Sid.0.is_null() {
            return Ok(None);
        }
        let sid = label.Label.Sid;
        let count = GetSidSubAuthorityCount(sid).as_ref().copied().unwrap_or(0);
        let level = count
            .checked_sub(1)
            .and_then(|index| GetSidSubAuthority(sid, u32::from(index)).as_ref().copied());
        Ok(level)
    }
}

fn error_state(error: &Error) -> RuntimeCapabilityState {
    if error.code() == ERROR_ACCESS_DENIED.to_hresult() {
        RuntimeCapabilityState::Denied
    } else {
        RuntimeCapabilityState::Failed
    }
}

pub(crate) fn probe_sensitive_input(target: ForegroundWindowToken) -> RuntimeCapabilityState {
    let mut pid = 0;
    // SAFETY: Read-only window lookup with a writable process ID out parameter.
    let thread = unsafe { GetWindowThreadProcessId(HWND(target.0 as *mut _), Some(&mut pid)) };
    if thread == 0 || pid == 0 {
        return RuntimeCapabilityState::TemporarilyUnavailable;
    }
    if pid == std::process::id() {
        return RuntimeCapabilityState::Denied;
    }
    // SAFETY: The returned current thread ID and process pseudo-handle may be queried and must not be closed.
    let (current_thread, current_process) = unsafe { (GetCurrentThreadId(), GetCurrentProcess()) };
    match (
        desktop_receives_input(current_thread),
        desktop_receives_input(thread),
    ) {
        (Some(true), Some(true)) => {}
        (Some(false), _) | (_, Some(false)) => {
            return RuntimeCapabilityState::TemporarilyUnavailable;
        }
        _ => return RuntimeCapabilityState::Unknown,
    }
    // SAFETY: Requests limited query access only; the returned handle is owned by this function.
    let target_process = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
    {
        Ok(handle) => OwnedHandle::from_raw(handle),
        Err(error) => return error_state(&error),
    };
    let Some(target_process) = target_process else {
        return RuntimeCapabilityState::Unknown;
    };
    match (
        integrity_level(current_process),
        integrity_level(target_process.as_raw()),
    ) {
        (Ok(Some(ours)), Ok(Some(theirs))) if ours >= theirs => RuntimeCapabilityState::Supported,
        (Ok(Some(_)), Ok(Some(_))) => RuntimeCapabilityState::Denied,
        (Err(error), _) | (_, Err(error)) => error_state(&error),
        _ => RuntimeCapabilityState::Unknown,
    }
}
