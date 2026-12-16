//! Carbon Secure Event Input detection, Security code-signing `TeamIdentifier` probe,
//! CoreFoundation / `osascript` confirmation alerts, and Darwin `renamex_np` directory swaps.

use std::ffi::{CString, c_char, c_int, c_void};
use std::io;
use std::path::Path;
use std::process::Command;
use std::ptr::null;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread;

use super::ax_cg::{CFDictionaryGetValue, CfGuard, cf_str, cfstring_to_rust};

const K_SEC_CS_DEFAULT_FLAGS: u32 = 0;
const K_SEC_CS_SIGNING_INFORMATION: u32 = 1 << 1;
const ERR_SEC_SUCCESS: i32 = 0;

const OSASCRIPT_ALERT_SOURCE: &str = r#"on run argv
    set dlgTitle to item 1 of argv
    set dlgMsg to item 2 of argv
    set confirmBtn to item 3 of argv
    set res to display alert dlgTitle message dlgMsg as warning buttons {"OK", confirmBtn} default button 1
    if button returned of res is confirmBtn then
        return "confirm"
    end if
    return "dismiss"
end run"#;

#[cfg_attr(target_vendor = "apple", link(name = "Carbon", kind = "framework"))]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

#[cfg_attr(
    target_vendor = "apple",
    link(name = "CoreFoundation", kind = "framework")
)]
unsafe extern "C" {
    fn CFUserNotificationDisplayAlert(
        timeout: f64,
        flags: usize,
        icon_url: *const c_void,
        sound_url: *const c_void,
        localization_url: *const c_void,
        title: *const c_void,
        message: *const c_void,
        default_button: *const c_void,
        alternate_button: *const c_void,
        other_button: *const c_void,
        response: *mut usize,
    ) -> i32;
}

#[cfg_attr(target_vendor = "apple", link(name = "Security", kind = "framework"))]
unsafe extern "C" {
    static kSecCodeInfoTeamIdentifier: *const c_void;
    fn SecCodeCopySelf(flags: u32, self_code: *mut *const c_void) -> i32;
    fn SecCodeCopyStaticCode(
        code: *const c_void,
        flags: u32,
        static_code: *mut *const c_void,
    ) -> i32;
    fn SecCodeCopySigningInformation(
        code: *const c_void,
        flags: u32,
        information: *mut *const c_void,
    ) -> i32;
}

unsafe extern "C" {
    fn renamex_np(from: *const c_char, to: *const c_char, flags: u32) -> i32;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn raise(sig: c_int) -> c_int;
    fn pipe(fds: *mut c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
}

const DARWIN_SIGTERM: c_int = 15;
const DARWIN_SIG_DFL: usize = 0;
const DARWIN_SIG_ERR: usize = usize::MAX;
const DARWIN_F_SETFD: c_int = 2;
const DARWIN_F_GETFL: c_int = 3;
const DARWIN_F_SETFL: c_int = 4;
const DARWIN_FD_CLOEXEC: c_int = 1;
const DARWIN_O_NONBLOCK: c_int = 0x0004;
const DARWIN_EINTR: i32 = 4;

static SIGTERM_RECEIVED: AtomicBool = AtomicBool::new(false);
static SIGTERM_WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn sigterm_signal_handler(_sig: c_int) {
    SIGTERM_RECEIVED.store(true, Ordering::Release);
    let fd = SIGTERM_WAKE_WRITE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte: u8 = 1;
        // SAFETY: `write(2)` on a pre-opened pipe file descriptor with a 1-byte stack buffer is
        // POSIX async-signal-safe and wakes the shutdown flush watcher without locks or heap use.
        unsafe {
            let _ = write(fd, (&byte as *const u8).cast::<c_void>(), 1);
        }
    }
}

/// Installs an async-signal-safe `SIGTERM` flag + wake-pipe watcher once per process.
///
/// When `SIGTERM` arrives, the signal handler sets an atomic flag and writes 1 byte to a
/// `FD_CLOEXEC` pipe; a lightweight watcher thread wakes up, invokes `on_sigterm` lock-free in
/// normal thread context, and then restores `SIG_DFL` and re-raises `SIGTERM`.
pub(crate) fn install_sigterm_flush_watcher(on_sigterm: fn()) {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let mut fds = [-1 as c_int; 2];
        // SAFETY: `fds` points to a writable 2-element `c_int` array for `pipe(2)`.
        if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
            return;
        }
        let read_fd = fds[0];
        let write_fd = fds[1];
        // SAFETY: Marks both pipe descriptors `FD_CLOEXEC` and makes `write_fd` non-blocking
        // so `sigterm_signal_handler` can never block inside signal context.
        unsafe {
            let _ = fcntl(read_fd, DARWIN_F_SETFD, DARWIN_FD_CLOEXEC);
            let _ = fcntl(write_fd, DARWIN_F_SETFD, DARWIN_FD_CLOEXEC);
            let flags = fcntl(write_fd, DARWIN_F_GETFL, 0);
            if flags >= 0 {
                let _ = fcntl(write_fd, DARWIN_F_SETFL, flags | DARWIN_O_NONBLOCK);
            }
        }
        SIGTERM_WAKE_WRITE_FD.store(write_fd, Ordering::Release);

        let handler_addr = sigterm_signal_handler as *const () as usize;
        // SAFETY: Registers an async-signal-safe `extern "C"` handler for `SIGTERM`.
        let prev = unsafe { signal(DARWIN_SIGTERM, handler_addr) };
        if prev == DARWIN_SIG_ERR {
            SIGTERM_WAKE_WRITE_FD.store(-1, Ordering::Release);
            // SAFETY: Closes both freshly opened pipe descriptors on registration failure.
            unsafe {
                let _ = close(read_fd);
                let _ = close(write_fd);
            }
            return;
        }

        if thread::Builder::new()
            .name("cbx-macos-sigterm-flush".to_owned())
            .spawn(move || {
                let mut buf = [0u8; 8];
                loop {
                    // SAFETY: Blocks on the private wake pipe `read_fd` using zero idle CPU.
                    let n = unsafe { read(read_fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
                    if n > 0 || SIGTERM_RECEIVED.load(Ordering::Acquire) {
                        break;
                    }
                    if n == 0 {
                        return;
                    }
                    if io::Error::last_os_error().raw_os_error() != Some(DARWIN_EINTR) {
                        return;
                    }
                }
                if SIGTERM_RECEIVED.load(Ordering::Acquire) {
                    on_sigterm();
                    // SAFETY: Restores default `SIGTERM` termination disposition and re-raises
                    // `SIGTERM` after synchronous persistence flushing completes.
                    unsafe {
                        let _ = signal(DARWIN_SIGTERM, DARWIN_SIG_DFL);
                        let _ = raise(DARWIN_SIGTERM);
                    }
                }
            })
            .is_err()
        {
            SIGTERM_WAKE_WRITE_FD.store(-1, Ordering::Release);
            // SAFETY: Restores previous `SIGTERM` handler and closes pipe FDs when thread spawn fails.
            unsafe {
                let _ = signal(DARWIN_SIGTERM, prev);
                let _ = close(read_fd);
                let _ = close(write_fd);
            }
        }
    });
}

pub(crate) fn is_secure_event_input_active() -> bool {
    // SAFETY: `IsSecureEventInputEnabled` is a thread-safe, read-only Carbon query.
    unsafe { IsSecureEventInputEnabled() != 0 }
}

/// Probes the running binary's code-signing dictionary for a stable developer `TeamIdentifier`.
///
/// Fail-closed: returns `None` on ad-hoc signatures, unsigned binaries, or any Security framework
/// error so ad-hoc upgrades never trigger repeated macOS Keychain password prompts.
pub(crate) fn query_process_team_identifier() -> Option<String> {
    let mut code_raw: *const c_void = null();
    // SAFETY: `SecCodeCopySelf` writes an owned `SecCodeRef` into `code_raw` on `errSecSuccess`.
    let status = unsafe { SecCodeCopySelf(K_SEC_CS_DEFAULT_FLAGS, &mut code_raw) };
    if status != ERR_SEC_SUCCESS {
        return None;
    }
    // SAFETY: `code_raw` was created by `SecCodeCopySelf` under the CoreFoundation Copy Rule.
    let code = unsafe { CfGuard::from_owned(code_raw) }?;

    let mut static_code_raw: *const c_void = null();
    // SAFETY: `code` is a valid live `SecCodeRef`; `static_code_raw` follows the Copy Rule.
    let static_status = unsafe {
        SecCodeCopyStaticCode(code.as_ptr(), K_SEC_CS_DEFAULT_FLAGS, &mut static_code_raw)
    };
    if static_status != ERR_SEC_SUCCESS {
        return None;
    }
    // SAFETY: `static_code_raw` was created by `SecCodeCopyStaticCode` under the Copy Rule.
    let static_code = unsafe { CfGuard::from_owned(static_code_raw) }?;

    let mut info_raw: *const c_void = null();
    // SAFETY: `static_code` is a valid live `SecStaticCodeRef`; `K_SEC_CS_SIGNING_INFORMATION`
    // populates `kSecCodeInfoTeamIdentifier` into an owned `CFDictionaryRef`.
    let info_status = unsafe {
        SecCodeCopySigningInformation(
            static_code.as_ptr(),
            K_SEC_CS_SIGNING_INFORMATION,
            &mut info_raw,
        )
    };
    if info_status != ERR_SEC_SUCCESS {
        return None;
    }
    // SAFETY: `info_raw` was created by `SecCodeCopySigningInformation` under the Copy Rule.
    let info = unsafe { CfGuard::from_owned(info_raw) }?;

    // SAFETY: `kSecCodeInfoTeamIdentifier` is an immutable `CFStringRef` symbol exported by
    // `Security.framework`; `CFDictionaryGetValue` follows the Get Rule (borrowed while `info` lives).
    let team_val = unsafe {
        let key = kSecCodeInfoTeamIdentifier;
        if key.is_null() {
            return None;
        }
        CFDictionaryGetValue(info.as_ptr(), key)
    };
    cfstring_to_rust(team_val).filter(|id| !id.contains('\u{FFFD}'))
}

pub(crate) fn try_darwin_renamex_swap(a: &Path, b: &Path, swap_flag: u32) -> io::Result<()> {
    let from = CString::new(a.as_os_str().as_encoded_bytes())?;
    let to = CString::new(b.as_os_str().as_encoded_bytes())?;
    // SAFETY: Both `from` and `to` are NUL-terminated C strings valid across `renamex_np`.
    if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), swap_flag) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn run_osascript_confirm_fallback(
    title: &str,
    message: &str,
    confirm_label: &str,
) -> io::Result<bool> {
    let output = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(OSASCRIPT_ALERT_SOURCE)
        .arg(title)
        .arg(message)
        .arg(confirm_label)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "osascript alert failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim() == "confirm")
}

pub(crate) fn show_confirm_dialog(
    title: &str,
    message: &str,
    confirm_label: &str,
) -> io::Result<bool> {
    const CAUTION_ALERT_LEVEL: usize = 2;
    const RESPONSE_MASK: usize = 3;
    const ALTERNATE_RESPONSE: usize = 1;

    if let (Some(cf_title), Some(cf_msg), Some(cf_confirm)) =
        (cf_str(title), cf_str(message), cf_str(confirm_label))
    {
        let mut response: usize = 0;
        // SAFETY: The three owned `CFStringRef`s and writable `response` out-parameter remain
        // valid throughout the synchronous `CFUserNotificationDisplayAlert` call.
        let status = unsafe {
            CFUserNotificationDisplayAlert(
                0.0,
                CAUTION_ALERT_LEVEL,
                null(),
                null(),
                null(),
                cf_title.as_ptr(),
                cf_msg.as_ptr(),
                null(),
                cf_confirm.as_ptr(),
                null(),
                &mut response,
            )
        };
        if status == 0 {
            return Ok((response & RESPONSE_MASK) == ALTERNATE_RESPONSE);
        }
    }

    run_osascript_confirm_fallback(title, message, confirm_label)
}
