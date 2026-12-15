//! Windows system capability detection, local UTC timezone queries, standby working-set trimming,
//! rollback-safe directory swaps, native `MessageBoxW` confirmation alerts, `ShellExecuteW`
//! browser opening, Explorer file reveal, background child flag configuration, and WinRT OCR.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

#[cfg(target_os = "windows")]
use cbx_model::SoundCue;
use cbx_model::{OcrError, OcrOutput, OcrProvider, PlatformCapabilities, PlatformError};
use cbx_platform_shared::{
    SystemBackend, decode_file_uri_path, swap_directories_with_rollback,
    validate_external_http_url, validate_reveal_path,
};

fn is_windows_drive_root(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
}

fn is_windows_drive_prefixed(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'\\')
}

fn strip_windows_verbatim_prefix(path: &str) -> String {
    if let Some(tail) = path.strip_prefix(r"\\?\") {
        if let Some(prefix) = tail.get(..4)
            && prefix.eq_ignore_ascii_case(r"UNC\")
        {
            let rest = &tail[4..];
            if !rest.is_empty() {
                return format!(r"\\{rest}");
            }
        }
        if is_windows_drive_prefixed(tail) {
            return tail.to_owned();
        }
    }
    path.to_owned()
}

/// Decodes optional RFC 8089 `file://` URIs, converts `/` to `\`, strips Win32 extended-length
/// `\\?\` / `\\?\UNC\` prefixes that `explorer.exe` rejects, trims non-root trailing backslashes,
/// and rejects control characters or embedded double quotes.
pub fn normalize_windows_explorer_path(raw_path: &str) -> Result<String, PlatformError> {
    let trimmed = validate_reveal_path(raw_path)?;
    let decoded = if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
    {
        let path = decode_file_uri_path(trimmed).ok_or_else(|| {
            PlatformError::Unsupported("invalid file:// URI for Windows explorer reveal".to_owned())
        })?;
        validate_reveal_path(&path)?.to_owned()
    } else {
        trimmed.to_owned()
    };

    if decoded.contains('"') {
        return Err(PlatformError::Unsupported(
            "Windows explorer reveal path cannot contain double quotes".to_owned(),
        ));
    }

    let replaced = decoded.replace('/', "\\");
    let mut normalized = strip_windows_verbatim_prefix(&replaced);
    while normalized.ends_with('\\') && !is_windows_drive_root(&normalized) && normalized != r"\\" {
        normalized.pop();
    }
    if normalized.is_empty() || normalized == r"\\" {
        return Err(PlatformError::Unsupported(
            "Windows explorer reveal path must point to a concrete target".to_owned(),
        ));
    }
    Ok(normalized)
}

/// Resolves a Windows reveal target into an absolute `explorer.exe`-compatible path, resolving
/// relative non-UNC local paths against `base_dir` while leaving UNC network shares untouched.
pub fn resolve_windows_reveal_path_with_base(
    raw_path: &str,
    base_dir: &Path,
) -> Result<String, PlatformError> {
    let normalized = normalize_windows_explorer_path(raw_path)?;
    if cbx_model::is_network_unc_path(&normalized)
        || is_windows_drive_prefixed(&normalized)
        || normalized.starts_with(r"\\")
    {
        return Ok(normalized);
    }
    let joined: PathBuf = base_dir.join(&normalized);
    normalize_windows_explorer_path(&joined.to_string_lossy())
}

/// Normalizes a Windows directory path for `explorer.exe` by decoding `file://` URIs, stripping
/// `\\?\` / `\\?\UNC\` extended prefixes, converting `/` to `\`, and rejecting quotes/controls.
pub fn normalize_windows_explorer_dir_arg(dir: &Path) -> Result<String, PlatformError> {
    let raw = dir.to_string_lossy();
    normalize_windows_explorer_path(raw.as_ref())
}

/// Formats a raw `explorer.exe` `/select,"<path>"` command-line argument so paths containing
/// spaces (e.g. `C:\Program Files\...`) are quoted around the path rather than wrapping the
/// `/select,` switch itself, while normalizing `file://` URIs and stripping `\\?\` prefixes.
pub fn format_windows_explorer_select_raw_arg(raw_path: &str) -> Result<String, PlatformError> {
    let normalized = normalize_windows_explorer_path(raw_path)?;
    if normalized.ends_with('\\') {
        Ok(format!("/select,{normalized}"))
    } else {
        Ok(format!("/select,\"{normalized}\""))
    }
}

#[cfg(target_os = "windows")]
const FALLBACK_MAX_OCR_DIMENSION: u32 = 2600;

/// Windows native implementation of [`SystemBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct WinSystemBackend;

impl WinSystemBackend {
    pub const fn new() -> Self {
        Self
    }
}

/// Native Windows 10/11 OCR engine backed by safe WinRT `Windows.Media.Ocr`.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsNativeOcrProvider;

impl WindowsNativeOcrProvider {
    pub const fn new() -> Self {
        Self
    }
}

/// Computes aspect-preserving scaled `(width, height)` when either side exceeds WinRT
/// `OcrEngine::MaxImageDimension()`, returning `None` when the image already fits.
#[cfg(any(target_os = "windows", test))]
fn compute_ocr_scaled_dimensions(width: u32, height: u32, max_dim: u32) -> Option<(u32, u32)> {
    let limit = max_dim.max(64);
    let longest = width.max(height);
    if width == 0 || height == 0 || longest <= limit {
        return None;
    }
    let scale = f64::from(limit) / f64::from(longest);
    let scaled_w = ((f64::from(width) * scale).floor() as u32).clamp(1, limit);
    let scaled_h = ((f64::from(height) * scale).floor() as u32).clamp(1, limit);
    Some((scaled_w, scaled_h))
}

#[cfg(any(target_os = "windows", test))]
fn is_cjk_or_fullwidth(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xFF00..=0xFFEF
    )
}

/// Joins WinRT OCR word tokens without injecting spurious spaces between adjacent CJK characters,
/// while preserving standard spaces between Latin/ASCII words and numbers.
#[cfg(any(target_os = "windows", test))]
fn join_ocr_words(words: &[String]) -> String {
    let mut out = String::new();
    let mut prev_last: Option<char> = None;
    for word in words {
        let Some(first) = word.chars().next() else {
            continue;
        };
        if let Some(prev) = prev_last
            && !(is_cjk_or_fullwidth(prev) && is_cjk_or_fullwidth(first))
        {
            out.push(' ');
        }
        out.push_str(word);
        prev_last = word.chars().last();
    }
    out
}

#[cfg(target_os = "windows")]
mod win_impl {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::Command;

    use cbx_model::PlatformError;
    use windows::Win32::System::Memory::{
        SETPROCESSWORKINGSETSIZEEX_FLAGS, SetProcessWorkingSetSizeEx,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;
    use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    use windows::Win32::UI::WindowsAndMessaging::{
        IDOK, MB_ICONWARNING, MB_OKCANCEL, MB_SETFOREGROUND, MESSAGEBOX_RESULT, MessageBoxW,
    };
    use windows::core::PCWSTR;

    use super::validate_external_http_url;
    use crate::ffi::win32_hwnd::encode_utf16_nul;

    pub(super) const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const SW_SHOWNORMAL_CMD: i32 = 1;

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: *mut c_void,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn K32EmptyWorkingSet(h_process: *mut c_void) -> i32;
    }

    #[cfg(feature = "gui-allocator")]
    unsafe extern "C" {
        fn mi_collect(force: bool);
    }

    pub(super) fn local_utc_offset_seconds() -> i32 {
        let mut tzi = TIME_ZONE_INFORMATION::default();
        // SAFETY: `GetTimeZoneInformation` writes into a valid stack `TIME_ZONE_INFORMATION`.
        let mode = unsafe { GetTimeZoneInformation(&mut tzi) };
        if mode == u32::MAX {
            return 0;
        }
        let bias_minutes = match mode {
            1 => tzi.Bias + tzi.StandardBias,
            2 => tzi.Bias + tzi.DaylightBias,
            _ => tzi.Bias,
        };
        -bias_minutes.saturating_mul(60)
    }

    pub(super) fn trim_allocator_caches() {
        #[cfg(feature = "gui-allocator")]
        {
            // SAFETY: `mi_collect(true)` is statically linked via `mimalloc` when `gui-allocator`
            // is enabled and is thread-safe, purging freed segments on the calling thread directly
            // without relying on dynamic EXE symbol exports that release stripping omits.
            unsafe {
                mi_collect(true);
            }
        }
    }

    pub(super) fn trim_process_working_set() {
        trim_allocator_caches();
        // SAFETY: `GetCurrentProcess()` returns the pseudo-handle for this process;
        // `K32EmptyWorkingSet` and `SetProcessWorkingSetSizeEx(..., -1, -1, 0)` cooperatively
        // trim idle working-set pages without affecting active virtual allocations.
        unsafe {
            let proc = GetCurrentProcess();
            let _ = K32EmptyWorkingSet(proc.0);
            let _ = SetProcessWorkingSetSizeEx(
                proc,
                usize::MAX,
                usize::MAX,
                SETPROCESSWORKINGSETSIZEEX_FLAGS(0),
            );
        }
    }

    pub(super) fn show_native_confirm_dialog(
        title: &str,
        message: &str,
        confirm_label: &str,
    ) -> io::Result<bool> {
        let body = if confirm_label.trim().is_empty() {
            message.to_owned()
        } else {
            format!("{message}\n\n[OK = {}]", confirm_label.trim())
        };
        let title_w = encode_utf16_nul(title);
        let body_w = encode_utf16_nul(&body);

        // SAFETY: Both `body_w` and `title_w` are NUL-terminated UTF-16 buffers alive for the
        // synchronous `MessageBoxW` call; `None` owner HWND is explicitly permitted by Win32.
        let res = unsafe {
            MessageBoxW(
                None,
                PCWSTR(body_w.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                MB_OKCANCEL | MB_ICONWARNING | MB_SETFOREGROUND,
            )
        };
        if res == MESSAGEBOX_RESULT(0) {
            Err(io::Error::last_os_error())
        } else {
            Ok(res == IDOK)
        }
    }

    pub(super) fn open_external_url(url: &str) -> Result<(), PlatformError> {
        let validated = validate_external_http_url(url)?.to_owned();
        // Dispatch `ShellExecuteW` onto a detached background thread so invoking an external
        // browser never blocks the GPUI UI thread on DDE/Shell initialization or triggers
        // synchronous `WM_ACTIVATE` reentrancy while a GPUI `RefCell` borrow is active.
        std::thread::Builder::new()
            .name("cbx-open-url".to_owned())
            .spawn(move || {
                let open_w = encode_utf16_nul("open");
                let url_w = encode_utf16_nul(&validated);
                // SAFETY: `open_w` and `url_w` are NUL-terminated UTF-16 buffers owned by this
                // worker closure, and `validated` is strictly constrained to `http(s)://`.
                let status = unsafe {
                    ShellExecuteW(
                        std::ptr::null_mut(),
                        open_w.as_ptr(),
                        url_w.as_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        SW_SHOWNORMAL_CMD,
                    )
                };
                if status <= 32 {
                    tracing::warn!(
                        code = status,
                        "ShellExecuteW failed to launch default browser"
                    );
                }
            })
            .map_err(|err| PlatformError::Unsupported(format!("spawn url opener failed: {err}")))?;
        Ok(())
    }

    use cbx_platform_shared::spawn_detached_shell_command;

    use super::{
        format_windows_explorer_select_raw_arg, normalize_windows_explorer_dir_arg,
        normalize_windows_explorer_path,
    };

    fn open_directory_in_explorer(dir: &Path) -> Result<(), PlatformError> {
        let normalized = normalize_windows_explorer_dir_arg(dir)?;
        let mut cmd = Command::new("explorer.exe");
        cmd.arg(normalized).creation_flags(CREATE_NO_WINDOW);
        spawn_detached_shell_command(&mut cmd)
            .map_err(|err| PlatformError::Unsupported(format!("open directory failed: {err}")))?;
        Ok(())
    }

    pub(super) fn reveal_file_in_os(raw_path: &str) -> Result<(), PlatformError> {
        let normalized = normalize_windows_explorer_path(raw_path)?;
        if cbx_model::is_network_unc_path(&normalized) {
            let select_arg = format_windows_explorer_select_raw_arg(&normalized)?;
            let mut cmd = Command::new("explorer.exe");
            cmd.raw_arg(select_arg).creation_flags(CREATE_NO_WINDOW);
            spawn_detached_shell_command(&mut cmd).map_err(|err| {
                PlatformError::Unsupported(format!("reveal network file failed: {err}"))
            })?;
            return Ok(());
        }
        let target_buf = {
            let p = Path::new(&normalized);
            if p.is_relative() {
                std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
            } else {
                p.to_path_buf()
            }
        };
        let target = target_buf.as_path();
        if !target.exists() {
            if let Some(parent) = target.parent().filter(|p| p.exists()) {
                return open_directory_in_explorer(parent);
            }
            return Err(PlatformError::Unsupported(
                "target file or directory does not exist".to_owned(),
            ));
        }

        if target.is_dir() {
            return open_directory_in_explorer(target);
        }

        let select_arg = format_windows_explorer_select_raw_arg(&target.to_string_lossy())?;
        let mut cmd = Command::new("explorer.exe");
        cmd.raw_arg(select_arg).creation_flags(CREATE_NO_WINDOW);
        spawn_detached_shell_command(&mut cmd)
            .map_err(|err| PlatformError::Unsupported(format!("reveal file failed: {err}")))?;
        Ok(())
    }

    pub(super) fn configure_background_child_command(cmd: &mut Command) {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

/// Application-session WinMM `waveOutOpen` PCM cue player with lazy 60-second idle device lease.
///
/// Unlike legacy `PlaySoundW` (which routes through the Windows System Notification session and
/// is suppressed under `QUNS_BUSY` / Focus Assist while reopening and closing the codec on every
/// short cue), `waveOutOpen(WAVE_MAPPER)` opens a standard application audio stream on first use,
/// reuses the warm `HWAVEOUT` handle across consecutive copy/paste operations, and automatically
/// closes the handle after 60 seconds of silence so default or idle sessions hold zero audio handles.
#[cfg(target_os = "windows")]
mod win_audio {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::OnceLock;
    use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
    use std::time::Duration;

    use cbx_model::SoundCue;
    use cbx_platform_shared::{AUDIO_CUE_SAMPLE_RATE_HZ, sound_cue_pcm_bytes};
    use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

    use crate::ffi::win32_hwnd::OwnedHandle;

    const WAVE_MAPPER: u32 = u32::MAX;
    const WAVE_FORMAT_PCM: u16 = 1;
    const CALLBACK_EVENT: u32 = 0x0005_0000;
    const WHDR_DONE: u32 = 0x0000_0001;
    const WHDR_PREPARED: u32 = 0x0000_0002;
    const MMSYSERR_NOERROR: u32 = 0;
    const AUDIO_DEVICE_IDLE_LEASE: Duration = Duration::from_secs(15);
    /// 12 ms silent lead-in (16-bit mono PCM) warming cold Bluetooth/USB DAC endpoints.
    const AUDIO_LEAD_IN_SILENCE_BYTES: usize =
        ((AUDIO_CUE_SAMPLE_RATE_HZ as usize) * 12 / 1000) * 2;

    #[repr(C, packed)]
    pub(super) struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[repr(C)]
    pub(super) struct WaveHdr {
        lp_data: *mut u8,
        dw_buffer_length: u32,
        dw_bytes_recorded: u32,
        dw_user: usize,
        dw_flags: u32,
        dw_loops: u32,
        lp_next: *mut WaveHdr,
        reserved: usize,
    }

    #[repr(C)]
    struct WaveOutCapsW {
        w_mid: u16,
        w_pid: u16,
        v_driver_version: u32,
        sz_pname: [u16; 32],
        dw_formats: u32,
        w_channels: u16,
        w_reserved1: u16,
        dw_support: u32,
    }

    #[link(name = "winmm")]
    unsafe extern "system" {
        fn waveOutGetNumDevs() -> u32;
        fn waveOutGetDevCapsW(u_device_id: usize, pwoc: *mut WaveOutCapsW, cbwoc: u32) -> u32;
        fn waveOutOpen(
            phwo: *mut *mut c_void,
            u_device_id: u32,
            pwfx: *const WaveFormatEx,
            dw_callback: usize,
            dw_instance: usize,
            fdw_open: u32,
        ) -> u32;
        fn waveOutPrepareHeader(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutWrite(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutUnprepareHeader(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutReset(hwo: *mut c_void) -> u32;
        fn waveOutClose(hwo: *mut c_void) -> u32;
    }

    fn current_output_device_fingerprint() -> u64 {
        let mut caps = WaveOutCapsW {
            w_mid: 0,
            w_pid: 0,
            v_driver_version: 0,
            sz_pname: [0u16; 32],
            dw_formats: 0,
            w_channels: 0,
            w_reserved1: 0,
            dw_support: 0,
        };
        // SAFETY: Read-only WinMM device count and default mapper capability queries.
        let count = unsafe { waveOutGetNumDevs() };
        let rc = unsafe {
            waveOutGetDevCapsW(
                WAVE_MAPPER as usize,
                &mut caps,
                std::mem::size_of::<WaveOutCapsW>() as u32,
            )
        };
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325 ^ u64::from(count);
        if rc == MMSYSERR_NOERROR {
            for unit in caps.sz_pname {
                hash ^= u64::from(unit);
                hash = hash.wrapping_mul(0x0100_0000_01b3);
                if unit == 0 {
                    break;
                }
            }
        }
        hash
    }

    struct WaveOutLease {
        hwo: *mut c_void,
        done_event: OwnedHandle,
        pcm_scratch: Vec<u8>,
        device_fingerprint: u64,
        needs_lead_in: bool,
    }

    impl WaveOutLease {
        fn open_default() -> Option<Self> {
            // SAFETY: Creates an unnamed auto-reset Win32 event closed automatically by `OwnedHandle`.
            let raw_event = unsafe { CreateEventW(None, false, false, None).ok()? };
            let done_event = OwnedHandle::from_raw(raw_event)?;
            let device_fingerprint = current_output_device_fingerprint();

            let sample_rate = AUDIO_CUE_SAMPLE_RATE_HZ;
            let wfx = WaveFormatEx {
                w_format_tag: WAVE_FORMAT_PCM,
                n_channels: 1,
                n_samples_per_sec: sample_rate,
                n_avg_bytes_per_sec: sample_rate.saturating_mul(2),
                n_block_align: 2,
                w_bits_per_sample: 16,
                cb_size: 0,
            };

            let mut hwo: *mut c_void = ptr::null_mut();
            // SAFETY: `wfx` is a valid 18-byte `WAVE_FORMAT_PCM` descriptor and `done_event`
            // outlives `hwo` because `Drop` closes `hwo` before `done_event` drops.
            let rc = unsafe {
                waveOutOpen(
                    &mut hwo,
                    WAVE_MAPPER,
                    &wfx,
                    done_event.as_raw().0 as usize,
                    0,
                    CALLBACK_EVENT,
                )
            };
            if rc != MMSYSERR_NOERROR || hwo.is_null() {
                return None;
            }

            Some(Self {
                hwo,
                done_event,
                pcm_scratch: Vec::with_capacity(16_384),
                device_fingerprint,
                needs_lead_in: true,
            })
        }

        fn play_pcm_blocking(
            &mut self,
            pcm: &[u8],
            rx: &mpsc::Receiver<SoundCue>,
        ) -> Result<Option<SoundCue>, ()> {
            if pcm.is_empty() {
                return Ok(None);
            }
            self.pcm_scratch.clear();
            if self.needs_lead_in {
                self.pcm_scratch.resize(AUDIO_LEAD_IN_SILENCE_BYTES, 0u8);
                self.needs_lead_in = false;
            }
            self.pcm_scratch.extend_from_slice(pcm);

            let Ok(buf_len) = u32::try_from(self.pcm_scratch.len()) else {
                return Ok(None);
            };
            let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
            let mut hdr = WaveHdr {
                lp_data: self.pcm_scratch.as_mut_ptr(),
                dw_buffer_length: buf_len,
                dw_bytes_recorded: 0,
                dw_user: 0,
                dw_flags: 0,
                dw_loops: 0,
                lp_next: ptr::null_mut(),
                reserved: 0,
            };

            // SAFETY: Resets any stale `WOM_OPEN` signal before preparing and queuing `hdr`.
            // `self.pcm_scratch` and `hdr` remain pinned on this stack frame until `waveOutReset`
            // / `WHDR_DONE` completes and `waveOutUnprepareHeader` returns.
            unsafe {
                let _ = ResetEvent(self.done_event.as_raw());
                if waveOutPrepareHeader(self.hwo, &mut hdr, hdr_size) != MMSYSERR_NOERROR {
                    return Err(());
                }
                let write_rc = waveOutWrite(self.hwo, &mut hdr, hdr_size);
                if write_rc != MMSYSERR_NOERROR {
                    let _ = waveOutUnprepareHeader(self.hwo, &mut hdr, hdr_size);
                    return Err(());
                }

                let mut preempted_cue: Option<SoundCue> = None;
                for _ in 0..16 {
                    let flags = ptr::read_volatile(&hdr.dw_flags);
                    if (flags & WHDR_DONE) != 0 {
                        break;
                    }
                    if let Ok(mut newer) = rx.try_recv() {
                        while let Ok(latest) = rx.try_recv() {
                            newer = latest;
                        }
                        preempted_cue = Some(newer);
                        let _ = waveOutReset(self.hwo);
                        break;
                    }
                    let _ = WaitForSingleObject(self.done_event.as_raw(), 30);
                }

                if (ptr::read_volatile(&hdr.dw_flags) & WHDR_DONE) == 0 {
                    let _ = waveOutReset(self.hwo);
                }
                if (ptr::read_volatile(&hdr.dw_flags) & WHDR_PREPARED) != 0 {
                    let _ = waveOutUnprepareHeader(self.hwo, &mut hdr, hdr_size);
                }
                Ok(preempted_cue)
            }
        }
    }

    impl Drop for WaveOutLease {
        fn drop(&mut self) {
            if !self.hwo.is_null() {
                // SAFETY: `self.hwo` was opened by `waveOutOpen` and has no prepared headers in flight.
                unsafe {
                    let _ = waveOutReset(self.hwo);
                    let _ = waveOutClose(self.hwo);
                }
                self.hwo = ptr::null_mut();
            }
        }
    }

    fn audio_worker_loop(rx: mpsc::Receiver<SoundCue>) {
        let mut lease: Option<WaveOutLease> = None;
        let mut next_cue: Option<SoundCue> = None;

        loop {
            let mut cue = if let Some(pending) = next_cue.take() {
                pending
            } else if lease.is_some() {
                match rx.recv_timeout(AUDIO_DEVICE_IDLE_LEASE) {
                    Ok(c) => c,
                    Err(RecvTimeoutError::Timeout) => {
                        lease = None;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match rx.recv() {
                    Ok(c) => c,
                    Err(_) => break,
                }
            };

            while let Ok(latest) = rx.try_recv() {
                cue = latest;
            }

            let current_fp = current_output_device_fingerprint();
            if lease
                .as_ref()
                .is_some_and(|active| active.device_fingerprint != current_fp)
            {
                lease = None;
            }
            if lease.is_none() {
                lease = WaveOutLease::open_default();
            }

            let pcm = sound_cue_pcm_bytes(cue);
            let mut retry_reopen = false;
            if let Some(active) = lease.as_mut() {
                match active.play_pcm_blocking(pcm, &rx) {
                    Ok(preempted) => next_cue = preempted,
                    Err(()) => retry_reopen = true,
                }
            }
            if retry_reopen {
                lease = WaveOutLease::open_default();
                if let Some(active) = lease.as_mut()
                    && let Ok(preempted) = active.play_pcm_blocking(pcm, &rx)
                {
                    next_cue = preempted;
                }
            }
        }
    }

    pub(super) fn enqueue_sound_cue(cue: SoundCue) {
        static AUDIO_TX: OnceLock<Option<SyncSender<SoundCue>>> = OnceLock::new();
        let sender = AUDIO_TX.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<SoundCue>(4);
            std::thread::Builder::new()
                .name("cbx-win-audio".to_owned())
                .spawn(move || audio_worker_loop(rx))
                .ok()
                .map(|_| tx)
        });
        if let Some(tx) = sender {
            let _ = tx.try_send(cue);
        }
    }
}

/// Maps a canonical OCR language hint into a BCP-47 tag suitable for WinRT
/// `Language::CreateLanguage`, returning `None` for automatic user-profile detection.
pub(crate) fn resolve_winrt_language_tag(lang_hint: Option<&str>) -> Option<&'static str> {
    let hint = lang_hint?.trim();
    if hint.is_empty() || hint.eq_ignore_ascii_case("auto") {
        return None;
    }
    let first = hint.split(',').next().map(str::trim).unwrap_or(hint);
    if first.eq_ignore_ascii_case("zh-hans")
        || first.eq_ignore_ascii_case("zh-cn")
        || first.eq_ignore_ascii_case("zh")
    {
        Some("zh-Hans-CN")
    } else if first.eq_ignore_ascii_case("zh-hant") || first.eq_ignore_ascii_case("zh-tw") {
        Some("zh-Hant-TW")
    } else if first.eq_ignore_ascii_case("en-us") || first.eq_ignore_ascii_case("en") {
        Some("en-US")
    } else {
        None
    }
}

#[cfg(any(target_os = "windows", test))]
fn is_clipboardx_host_binary(exe: &Path) -> bool {
    exe.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| {
            stem.eq_ignore_ascii_case("clipboardx")
                || stem.eq_ignore_ascii_case("clipboardx-daemon")
        })
}

#[cfg(target_os = "windows")]
mod winrt_ocr {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    use cbx_model::{OcrError, OcrOutput};
    use windows::Globalization::Language;
    use windows::Graphics::Imaging::{
        BitmapAlphaMode, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat,
        BitmapTransform, ColorManagementMode, ExifOrientationMode,
    };
    use windows::Media::Ocr::{OcrEngine, OcrResult};
    use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};
    use windows::core::HSTRING;

    use super::{
        FALLBACK_MAX_OCR_DIMENSION, compute_ocr_scaled_dimensions, is_clipboardx_host_binary,
        join_ocr_words, resolve_winrt_language_tag, win_impl,
    };

    const ISOLATED_WORKER_ENV: &str = "CLIPBOARDX_NATIVE_OCR_IN_WORKER";
    const ISOLATED_WORKER_TIMEOUT: Duration = Duration::from_secs(30);

    pub(super) fn is_available() -> bool {
        OcrEngine::TryCreateFromUserProfileLanguages().is_ok()
    }

    pub(super) fn recognize_png(
        provider_id: &str,
        png_bytes: &[u8],
        lang_hint: Option<&str>,
    ) -> Result<OcrOutput, OcrError> {
        if png_bytes.is_empty() {
            return Err(OcrError::Inference("empty image buffer".to_owned()));
        }
        if std::env::var_os(ISOLATED_WORKER_ENV).is_none()
            && let Ok(exe) = std::env::current_exe()
            && is_clipboardx_host_binary(&exe)
            && let Some(result) = run_isolated_worker(&exe, provider_id, png_bytes, lang_hint)
        {
            return result;
        }
        recognize_png_in_process(provider_id, png_bytes, lang_hint)
    }

    fn run_isolated_worker(
        exe: &std::path::Path,
        provider_id: &str,
        png_bytes: &[u8],
        lang_hint: Option<&str>,
    ) -> Option<Result<OcrOutput, OcrError>> {
        let mut cmd = Command::new(exe);
        cmd.arg("--native-ocr-worker")
            .env(ISOLATED_WORKER_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(hint) = lang_hint.map(str::trim).filter(|s| !s.is_empty()) {
            cmd.arg("--lang").arg(hint);
        }
        win_impl::configure_background_child_command(&mut cmd);

        let mut child = cmd.spawn().ok()?;
        let input = png_bytes.to_vec();
        let writer = child.stdin.take().map(|mut stdin| {
            thread::spawn(move || {
                let _ = stdin.write_all(&input);
                let _ = stdin.flush();
            })
        });
        let stdout_reader = child.stdout.take().map(|mut stdout| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stdout.read_to_end(&mut buf);
                buf
            })
        });
        let stderr_reader = child.stderr.take().map(|mut stderr| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stderr.read_to_end(&mut buf);
                buf
            })
        });

        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if started.elapsed() >= ISOLATED_WORKER_TIMEOUT {
                        let _ = child.kill();
                        let _ = child.wait();
                        if let Some(h) = writer {
                            let _ = h.join();
                        }
                        if let Some(h) = stdout_reader {
                            let _ = h.join();
                        }
                        if let Some(h) = stderr_reader {
                            let _ = h.join();
                        }
                        return Some(Err(OcrError::Inference(format!(
                            "isolated Windows native OCR worker timed out after {}s",
                            ISOLATED_WORKER_TIMEOUT.as_secs()
                        ))));
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Some(Err(OcrError::Inference(format!(
                        "wait for Windows native OCR worker failed: {err}"
                    ))));
                }
            }
        };

        if let Some(h) = writer {
            let _ = h.join();
        }
        let stdout = stdout_reader
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let stderr = stderr_reader
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        if !status.success() {
            let err_msg = String::from_utf8_lossy(&stderr).trim().to_owned();
            return Some(Err(OcrError::Inference(if err_msg.is_empty() {
                format!("isolated Windows native OCR worker failed ({status})")
            } else {
                err_msg
            })));
        }
        let text = String::from_utf8_lossy(&stdout).trim().to_owned();
        Some(Ok(OcrOutput {
            full_text: text,
            provider_id: provider_id.to_owned(),
        }))
    }

    fn create_ocr_engine(lang_hint: Option<&str>) -> Result<OcrEngine, OcrError> {
        if let Some(tag) = resolve_winrt_language_tag(lang_hint)
            && let Ok(language) = Language::CreateLanguage(&HSTRING::from(tag))
            && OcrEngine::IsLanguageSupported(&language).unwrap_or(false)
            && let Ok(engine) = OcrEngine::TryCreateFromLanguage(&language)
        {
            return Ok(engine);
        }
        OcrEngine::TryCreateFromUserProfileLanguages()
            .map_err(|err| OcrError::Unavailable(format!("init WinRT OcrEngine failed: {err}")))
    }

    fn recognize_png_in_process(
        provider_id: &str,
        png_bytes: &[u8],
        lang_hint: Option<&str>,
    ) -> Result<OcrOutput, OcrError> {
        let stream = InMemoryRandomAccessStream::new().map_err(|err| {
            OcrError::Inference(format!("create WinRT memory stream failed: {err}"))
        })?;
        let writer = DataWriter::CreateDataWriter(&stream)
            .map_err(|err| OcrError::Inference(format!("create DataWriter failed: {err}")))?;
        writer
            .WriteBytes(png_bytes)
            .map_err(|err| OcrError::Inference(format!("write image bytes failed: {err}")))?;
        writer
            .StoreAsync()
            .map_err(|err| OcrError::Inference(format!("store WinRT buffer failed: {err}")))?
            .join()
            .map_err(|err| OcrError::Inference(format!("await store buffer failed: {err}")))?;
        let _ = writer.DetachStream();
        stream
            .Seek(0)
            .map_err(|err| OcrError::Inference(format!("seek stream failed: {err}")))?;

        let decoder = BitmapDecoder::CreateAsync(&stream)
            .map_err(|err| OcrError::Inference(format!("create BitmapDecoder failed: {err}")))?
            .join()
            .map_err(|err| OcrError::Inference(format!("await BitmapDecoder failed: {err}")))?;

        let max_dim = OcrEngine::MaxImageDimension().unwrap_or(FALLBACK_MAX_OCR_DIMENSION);
        let raw_w = decoder.PixelWidth().unwrap_or(0);
        let raw_h = decoder.PixelHeight().unwrap_or(0);
        let transform = BitmapTransform::new()
            .map_err(|err| OcrError::Inference(format!("create BitmapTransform failed: {err}")))?;
        if let Some((scaled_w, scaled_h)) = compute_ocr_scaled_dimensions(raw_w, raw_h, max_dim) {
            let _ = transform.SetScaledWidth(scaled_w);
            let _ = transform.SetScaledHeight(scaled_h);
            let _ = transform.SetInterpolationMode(BitmapInterpolationMode::Fant);
        }

        let bitmap = decoder
            .GetSoftwareBitmapTransformedAsync(
                BitmapPixelFormat::Bgra8,
                BitmapAlphaMode::Premultiplied,
                &transform,
                ExifOrientationMode::RespectExifOrientation,
                ColorManagementMode::DoNotColorManage,
            )
            .map_err(|err| OcrError::Inference(format!("decode SoftwareBitmap failed: {err}")))?
            .join()
            .map_err(|err| OcrError::Inference(format!("await SoftwareBitmap failed: {err}")))?;

        let engine = create_ocr_engine(lang_hint)?;

        let result = engine
            .RecognizeAsync(&bitmap)
            .map_err(|err| OcrError::Inference(format!("start RecognizeAsync failed: {err}")))?
            .join()
            .map_err(|err| OcrError::Inference(format!("await RecognizeAsync failed: {err}")))?;

        let text = extract_structured_ocr_lines(&result)?;

        Ok(OcrOutput {
            full_text: text,
            provider_id: provider_id.to_owned(),
        })
    }

    fn extract_structured_ocr_lines(result: &OcrResult) -> Result<String, OcrError> {
        let Ok(lines) = result.Lines() else {
            let fallback = result
                .Text()
                .map_err(|err| OcrError::Inference(format!("extract OCR text failed: {err}")))?;
            return Ok(fallback.to_string_lossy().trim().to_owned());
        };

        let count = lines.Size().unwrap_or(0);
        let mut formatted_lines = Vec::with_capacity(count as usize);
        for idx in 0..count {
            let Ok(line) = lines.GetAt(idx) else {
                continue;
            };
            let line_str = if let Ok(words) = line.Words() {
                let wcount = words.Size().unwrap_or(0);
                let mut tokens = Vec::with_capacity(wcount as usize);
                for widx in 0..wcount {
                    if let Ok(word) = words.GetAt(widx)
                        && let Ok(t) = word.Text()
                    {
                        let s = t.to_string_lossy();
                        let trimmed = s.trim();
                        if !trimmed.is_empty() {
                            tokens.push(trimmed.to_owned());
                        }
                    }
                }
                join_ocr_words(&tokens)
            } else if let Ok(t) = line.Text() {
                t.to_string_lossy().trim().to_owned()
            } else {
                String::new()
            };
            if !line_str.is_empty() {
                formatted_lines.push(line_str);
            }
        }

        Ok(formatted_lines.join("\n"))
    }
}

impl OcrProvider for WindowsNativeOcrProvider {
    fn id(&self) -> &str {
        "native.windows.winrt"
    }

    fn display_name(&self) -> &str {
        "Windows WinRT OCR"
    }

    fn is_available(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            winrt_ocr::is_available()
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    fn recognize_png(
        &self,
        png_bytes: &[u8],
        lang_hint: Option<&str>,
    ) -> Result<OcrOutput, OcrError> {
        #[cfg(target_os = "windows")]
        {
            winrt_ocr::recognize_png(self.id(), png_bytes, lang_hint)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (png_bytes, lang_hint);
            Err(OcrError::Unavailable(
                "Windows WinRT OCR is unavailable on non-Windows targets".to_owned(),
            ))
        }
    }
}

#[cfg(target_os = "windows")]
impl SystemBackend for WinSystemBackend {
    fn detect_capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities::windows_desktop()
    }

    fn local_utc_offset_seconds(&self) -> i32 {
        win_impl::local_utc_offset_seconds()
    }

    fn trim_process_working_set(&self) {
        win_impl::trim_process_working_set();
    }

    fn trim_allocator_caches(&self) {
        win_impl::trim_allocator_caches();
    }

    fn atomic_swap_directories(&self, a: &Path, b: &Path) -> io::Result<()> {
        swap_directories_with_rollback(a, b)
    }

    fn show_native_confirm_dialog(
        &self,
        title: &str,
        message: &str,
        confirm_label: &str,
    ) -> io::Result<bool> {
        win_impl::show_native_confirm_dialog(title, message, confirm_label)
    }

    fn open_external_url(&self, url: &str) -> Result<(), PlatformError> {
        win_impl::open_external_url(url)
    }

    fn reveal_file_in_os(&self, raw_path: &str) -> Result<(), PlatformError> {
        win_impl::reveal_file_in_os(raw_path)
    }

    fn native_ocr_provider(&self) -> Arc<dyn OcrProvider> {
        Arc::new(WindowsNativeOcrProvider::new())
    }

    fn configure_background_child_command(&self, cmd: &mut Command) {
        win_impl::configure_background_child_command(cmd);
    }

    fn play_sound_cue(&self, cue: SoundCue) {
        if cbx_platform_shared::try_acquire_global_audio_cue_slot() {
            win_audio::enqueue_sound_cue(cue);
        }
    }
}

#[cfg(not(target_os = "windows"))]
impl SystemBackend for WinSystemBackend {
    fn detect_capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities::windows_desktop()
    }

    fn local_utc_offset_seconds(&self) -> i32 {
        0
    }

    fn trim_process_working_set(&self) {}

    fn atomic_swap_directories(&self, a: &Path, b: &Path) -> io::Result<()> {
        swap_directories_with_rollback(a, b)
    }

    fn show_native_confirm_dialog(
        &self,
        _title: &str,
        _message: &str,
        _confirm_label: &str,
    ) -> io::Result<bool> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Windows native dialog is unavailable on non-Windows targets",
        ))
    }

    fn open_external_url(&self, url: &str) -> Result<(), PlatformError> {
        let _ = validate_external_http_url(url)?;
        Err(PlatformError::Unsupported(
            "Windows browser launcher is unavailable on non-Windows targets".to_owned(),
        ))
    }

    fn reveal_file_in_os(&self, raw_path: &str) -> Result<(), PlatformError> {
        let _ = validate_reveal_path(raw_path)?;
        Err(PlatformError::Unsupported(
            "Windows Explorer reveal is unavailable on non-Windows targets".to_owned(),
        ))
    }

    fn native_ocr_provider(&self) -> Arc<dyn OcrProvider> {
        Arc::new(WindowsNativeOcrProvider::new())
    }

    fn configure_background_child_command(&self, _cmd: &mut Command) {}
}

#[cfg(test)]
mod tests {
    use cbx_model::SecretStorePolicy;

    use super::*;

    #[test]
    fn windows_capabilities_and_url_reveal_validation_behave_accurately() {
        let backend = WinSystemBackend::new();
        let caps = backend.detect_capabilities();
        assert_eq!(caps.secret_store_policy, SecretStorePolicy::OsKeyring);
        assert!(caps.supports_trusted_vault_keyring());
        assert!(caps.capture_protection_supported);
        assert!(caps.strict_os_foreground_focus);
        assert!(!caps.remember_window_on_launch);
        assert!(!caps.primary_modifier_is_command);
        assert!(!caps.uses_native_tray_menu);
        assert!(caps.prefer_semibold_for_ui_bold);
        assert!(!backend.is_secure_event_input_enabled());

        let offset = backend.local_utc_offset_seconds();
        assert!((-14 * 3600..=14 * 3600).contains(&offset));

        assert!(
            backend
                .open_external_url("file:///C:/Windows/win.ini")
                .is_err()
        );
        assert!(backend.open_external_url("javascript:alert(1)").is_err());
        assert!(backend.reveal_file_in_os("   ").is_err());
        assert!(
            backend
                .reveal_file_in_os(r"Z:\__definitely_missing__\a\b\c.txt")
                .is_err()
        );
    }

    #[test]
    fn atomic_swap_directories_exchanges_contents_and_rejects_missing_dirs() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let backend = WinSystemBackend::new();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "clipboardx-win-swap-{}-{nanos}",
            std::process::id()
        ));
        let dir_a = root.join("a");
        let dir_b = root.join("b");
        assert!(std::fs::create_dir_all(&dir_a).is_ok());
        assert!(std::fs::create_dir_all(&dir_b).is_ok());
        assert!(std::fs::write(dir_a.join("marker.txt"), b"from-a").is_ok());
        assert!(std::fs::write(dir_b.join("marker.txt"), b"from-b").is_ok());

        let swap_res = backend.atomic_swap_directories(&dir_a, &dir_b);
        assert!(swap_res.is_ok());
        assert_eq!(
            std::fs::read_to_string(dir_a.join("marker.txt")).ok(),
            Some("from-b".to_owned())
        );
        assert_eq!(
            std::fs::read_to_string(dir_b.join("marker.txt")).ok(),
            Some("from-a".to_owned())
        );

        let missing = root.join("missing");
        assert!(backend.atomic_swap_directories(&dir_a, &missing).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn win_audio_mm_headers_match_exact_win32_abi_sizes() {
        assert_eq!(std::mem::size_of::<win_audio::WaveFormatEx>(), 18);
        assert_eq!(
            std::mem::size_of::<win_audio::WaveHdr>(),
            if cfg!(target_pointer_width = "64") {
                48
            } else {
                32
            }
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn background_child_command_and_working_set_trim_execute_cleanly() {
        let backend = WinSystemBackend::new();
        backend.trim_process_working_set();

        let mut cmd = Command::new("cmd.exe");
        backend.configure_background_child_command(&mut cmd);
        let ocr = backend.native_ocr_provider();
        assert_eq!(ocr.id(), "native.windows.winrt");
    }

    #[test]
    fn winrt_ocr_provider_initializes_without_panic() {
        let provider = WindowsNativeOcrProvider::new();
        assert_eq!(provider.id(), "native.windows.winrt");
        assert_eq!(provider.display_name(), "Windows WinRT OCR");
        let _available = provider.is_available();
    }

    #[test]
    fn joins_cjk_words_tightly_while_keeping_latin_spaces() {
        let cjk = vec![
            "跨".to_owned(),
            "平".to_owned(),
            "台".to_owned(),
            "Rust".to_owned(),
            "剪".to_owned(),
            "贴".to_owned(),
            "板".to_owned(),
        ];
        assert_eq!(join_ocr_words(&cjk), "跨平台 Rust 剪贴板");

        let code = vec![
            "pub".to_owned(),
            "fn".to_owned(),
            "main()".to_owned(),
            "{".to_owned(),
        ];
        assert_eq!(join_ocr_words(&code), "pub fn main() {");
    }

    #[test]
    fn scales_oversized_tall_or_4k_images_within_winrt_limit() {
        assert_eq!(compute_ocr_scaled_dimensions(1920, 1080, 2600), None);
        assert_eq!(compute_ocr_scaled_dimensions(2600, 1200, 2600), None);
        let scaled = compute_ocr_scaled_dimensions(1200, 5200, 2600);
        assert_eq!(scaled, Some((600, 2600)));
        let wide = compute_ocr_scaled_dimensions(3840, 2160, 2600);
        assert_eq!(wide, Some((2600, 1462)));
    }

    #[test]
    fn counterexample_windows_explorer_select_quotes_only_path_and_normalizes_slashes() {
        // Paths containing spaces must produce `/select,"<path>"` (never wrapping `/select,` in
        // outer quotes) and convert `/` to `\` while stripping trailing slashes on non-root paths.
        assert_eq!(
            format_windows_explorer_select_raw_arg(r"C:\Program Files\ClipboardX\My Shot 01.png"),
            Ok(r#"/select,"C:\Program Files\ClipboardX\My Shot 01.png""#.to_owned())
        );
        assert_eq!(
            format_windows_explorer_select_raw_arg("D:/My Docs/Team A/report.pdf"),
            Ok(r#"/select,"D:\My Docs\Team A\report.pdf""#.to_owned())
        );
        assert_eq!(
            format_windows_explorer_select_raw_arg(r"\\nas-box\My Share\a b.txt"),
            Ok(r#"/select,"\\nas-box\My Share\a b.txt""#.to_owned())
        );
        assert_eq!(
            format_windows_explorer_select_raw_arg(r"C:\My Folder\"),
            Ok(r#"/select,"C:\My Folder""#.to_owned())
        );
        assert_eq!(
            format_windows_explorer_select_raw_arg("C:/"),
            Ok(r"/select,C:\".to_owned())
        );
        assert!(format_windows_explorer_select_raw_arg(r#"C:\bad"quote\file.txt"#).is_err());
        assert!(format_windows_explorer_select_raw_arg("C:\\bad\nfile.txt").is_err());

        assert_eq!(
            normalize_windows_explorer_dir_arg(Path::new("C:/Users/Alice/My Docs")),
            Ok(r"C:\Users\Alice\My Docs".to_owned())
        );
        assert!(normalize_windows_explorer_dir_arg(Path::new(r#"C:\bad"dir"#)).is_err());
    }

    #[test]
    fn counterexample_windows_explorer_strips_verbatim_prefixes_decodes_file_uris_and_resolves_relative()
     {
        // `explorer.exe` rejects `\\?\` and `\\?\UNC\` extended-length prefixes and fails to
        // navigate raw `file://` URIs or relative paths.
        assert_eq!(
            format_windows_explorer_select_raw_arg(r"\\?\C:\Users\Demo\My Shot 01.png"),
            Ok(r#"/select,"C:\Users\Demo\My Shot 01.png""#.to_owned())
        );
        assert_eq!(
            format_windows_explorer_select_raw_arg(r"\\?\UNC\nas-box\My Share\a b.txt"),
            Ok(r#"/select,"\\nas-box\My Share\a b.txt""#.to_owned())
        );
        assert_eq!(
            format_windows_explorer_select_raw_arg(r"\\?\unc\corp-nas\team\spec.pdf"),
            Ok(r#"/select,"\\corp-nas\team\spec.pdf""#.to_owned())
        );
        assert_eq!(
            normalize_windows_explorer_dir_arg(Path::new(r"\\?\D:\Work\Team A\")),
            Ok(r"D:\Work\Team A".to_owned())
        );
        assert_eq!(
            format_windows_explorer_select_raw_arg("file:///C:/My%20Docs/report%201.pdf"),
            Ok(r#"/select,"C:\My Docs\report 1.pdf""#.to_owned())
        );
        assert_eq!(
            format_windows_explorer_select_raw_arg("file://nas-box/My%20Share/hero%201.png"),
            Ok(r#"/select,"\\nas-box\My Share\hero 1.png""#.to_owned())
        );
        assert!(format_windows_explorer_select_raw_arg("file://nas-only").is_err());

        // Relative local paths resolve cleanly against base directory without introducing `\\?\`.
        assert_eq!(
            resolve_windows_reveal_path_with_base(
                r"logs\clip 1.log",
                Path::new(r"C:\Users\Demo\ClipboardX")
            ),
            Ok(r"C:\Users\Demo\ClipboardX\logs\clip 1.log".to_owned())
        );
        // UNC shares stay untouched by base_dir.
        assert_eq!(
            resolve_windows_reveal_path_with_base(
                "file://nas-box/share/a%20b.txt",
                Path::new(r"C:\Users\Demo")
            ),
            Ok(r"\\nas-box\share\a b.txt".to_owned())
        );
    }

    #[test]
    fn property_windows_explorer_select_raw_arg_invariants_hold() {
        const ROOTS: &[&str] = &[
            "C:",
            "D:",
            r"\\?\C:",
            r"\\server\share",
            r"\\?\UNC\server\share",
            "file:///C:",
            "file://server/share",
        ];
        const DIRS: &[&str] = &["Users", "Program Files", "My Docs/2026", "中文 目录"];
        const FILES: &[&str] = &["a.png", "my file 1.txt", "a,b(1).pdf", "截图 01.png"];

        for root in ROOTS {
            for dir in DIRS {
                for file in FILES {
                    let raw = if root.starts_with("file://") {
                        format!(
                            "{root}/{}/{}",
                            dir.replace(' ', "%20"),
                            file.replace(' ', "%20")
                        )
                    } else {
                        format!("{root}/{dir}/{file}")
                    };
                    let formatted = format_windows_explorer_select_raw_arg(&raw);
                    assert!(formatted.is_ok(), "unexpected error for {raw}");
                    if let Ok(arg) = formatted {
                        assert!(
                            arg.starts_with(r#"/select,""#),
                            "missing /select prefix: {arg}"
                        );
                        assert!(arg.ends_with('"'), "unterminated quote: {arg}");
                        assert!(!arg.ends_with(r#"\""#), "escaped closing quote: {arg}");
                        let path_part = &arg["/select,".len()..];
                        assert!(
                            !path_part.contains('/'),
                            "forward slash leaked in path: {arg}"
                        );
                        assert!(
                            !path_part.starts_with(r#""\\?\"#),
                            "verbatim prefix leaked into explorer arg: {arg}"
                        );
                        assert!(
                            !path_part.to_ascii_lowercase().contains("file:"),
                            "raw file:// scheme leaked into explorer arg: {arg}"
                        );
                        assert_eq!(arg.matches('"').count(), 2, "unexpected quote count: {arg}");
                    }
                }
            }
        }
    }

    #[test]
    fn counterexample_windows_allocator_and_working_set_trim_are_safe_and_idempotent() {
        let backend = WinSystemBackend::new();
        backend.trim_allocator_caches();
        backend.trim_process_working_set();
    }

    #[test]
    fn property_winrt_language_hint_and_host_binary_detection_behave_accurately() {
        assert_eq!(resolve_winrt_language_tag(None), None);
        assert_eq!(resolve_winrt_language_tag(Some("")), None);
        assert_eq!(resolve_winrt_language_tag(Some("auto")), None);
        assert_eq!(
            resolve_winrt_language_tag(Some("zh,en")),
            Some("zh-Hans-CN")
        );
        assert_eq!(
            resolve_winrt_language_tag(Some("zh-Hans")),
            Some("zh-Hans-CN")
        );
        assert_eq!(resolve_winrt_language_tag(Some("en-US")), Some("en-US"));

        assert!(is_clipboardx_host_binary(Path::new(
            r"C:\Program Files\ClipboardX\clipboardx.exe"
        )));
        assert!(is_clipboardx_host_binary(Path::new(
            r"C:\Program Files\ClipboardX\clipboardx-daemon.exe"
        )));
        assert!(!is_clipboardx_host_binary(Path::new(
            r"C:\target\debug\deps\cbx_platform_win-1234.exe"
        )));
    }
}
