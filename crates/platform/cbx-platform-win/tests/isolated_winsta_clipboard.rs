#![allow(unsafe_code)]
#![cfg(target_os = "windows")]

//! Isolated Win32 Window Station (`HWINSTA`) and Desktop (`HDESK`) integration test for
//! [`WinClipboardBackend`] single-lock multi-format batch writes, raw binary round-trips,
//! hazardous OLE format filtering, and sequence-based self-write suppression.
//!
//! Spawns a dedicated child test process that creates and binds a private non-interactive
//! Window Station and Desktop before touching any clipboard API, guaranteeing zero interference
//! with the host user's interactive `WinSta0` clipboard.

mod win_isolated_winsta {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use std::ptr::null_mut;
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    use windows::Win32::Foundation::{HANDLE, HWND, WAIT_OBJECT_0};
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows::Win32::System::DataExchange::GetClipboardOwner;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, CloseWindowStation, CreateDesktopW, CreateWindowStationW,
        DESKTOP_CONTROL_FLAGS, GetProcessWindowStation, GetThreadDesktop,
        GetUserObjectInformationW, HDESK, HWINSTA, SetProcessWindowStation, SetThreadDesktop,
        UOI_FLAGS, UOI_NAME, USEROBJECTFLAGS,
    };
    use windows::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessWithLogonW, GetCurrentThreadId,
        GetExitCodeProcess, LOGON_NETCREDENTIALS_ONLY, PROCESS_INFORMATION, STARTUPINFOW,
        TerminateProcess, WaitForSingleObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        MSG, PM_NOREMOVE, PeekMessageW, WM_DESTROYCLIPBOARD,
    };
    use windows::core::{PCWSTR, PWSTR, w};

    use cbx_domain::{CapturedNativeFormat, ClipboardPayload, ClipboardWriteBatch, OsKind};
    use cbx_platform_shared::{
        ClipboardBackend, ClipboardWriteReceipt, SelfWriteSuppressor,
        WIN_FORMAT_CAN_INCLUDE_IN_HISTORY, WIN_FORMAT_CAN_UPLOAD_TO_CLOUD,
        WIN_FORMAT_CLIPBOARD_VIEWER_IGNORE, WIN_FORMAT_EXCLUDE_MONITOR, encode_rgba8_to_png,
    };
    use cbx_platform_win::WinClipboardBackend;

    const CHILD_ENV_KEY: &str = "CBX_ISOLATED_WINSTA_CHILD";
    const TEST_FN_NAME: &str =
        "win_isolated_winsta::isolated_window_station_clipboard_batch_roundtrip_and_blacklist";

    const CWF_CREATE_ONLY: u32 = 1;
    const WSF_VISIBLE: u32 = 1;
    const TEST_WINSTA_ACCESS: u32 = 0x001F;
    const SUCCESS_MARKER: &str = "CBX_PRIVATE_CLIPBOARD_OK";
    const DESKTOP_ALL_ACCESS: u32 = 0x01FF;
    const CF_DIB_ID: u32 = 8;
    const CF_UNICODETEXT_ID: u32 = 13;
    const CF_HDROP_ID: u32 = 15;
    const GMEM_MOVEABLE_FLAG: u32 = 0x0002;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut c_void;
        fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalSize(h_mem: *mut c_void) -> usize;
        fn GlobalUnlock(h_mem: *mut c_void) -> i32;
        fn GlobalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn DragQueryFileW(hdrop: *mut c_void, i_file: u32, lpsz_file: *mut u16, cch: u32) -> u32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn OpenClipboard(hwnd_new_owner: *mut c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn GetClipboardData(u_format: u32) -> *mut c_void;
        fn SetClipboardData(u_format: u32, h_mem: *mut c_void) -> *mut c_void;
        fn CloseClipboard() -> i32;
    }

    fn encode_wide_nul(text: &str) -> Vec<u16> {
        text.encode_utf16()
            .filter(|&u| u != 0)
            .chain(std::iter::once(0))
            .collect()
    }

    fn register_format(name: &str) -> u32 {
        let wide = encode_wide_nul(name);
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string alive across `RegisterClipboardFormatW`.
        unsafe { RegisterClipboardFormatW(wide.as_ptr()) }
    }

    fn is_format_present(format_id: u32) -> bool {
        if format_id == 0 {
            return false;
        }
        // SAFETY: `IsClipboardFormatAvailable` is a read-only query against the active Window Station.
        unsafe { IsClipboardFormatAvailable(format_id) != 0 }
    }

    fn put_raw_global_bytes_unlocked(format_id: u32, bytes: &[u8]) -> Result<(), String> {
        // SAFETY: Allocates moveable Win32 global heap memory for `SetClipboardData`.
        let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE_FLAG, bytes.len().max(1)) };
        if hmem.is_null() {
            return Err("GlobalAlloc returned null in simulated external writer".to_owned());
        }
        // SAFETY: Locks newly allocated `hmem` for exclusive write before clipboard handoff.
        let ptr = unsafe { GlobalLock(hmem) };
        if ptr.is_null() {
            // SAFETY: `SetClipboardData` was not called yet; caller owns and frees `hmem`.
            unsafe {
                let _ = GlobalFree(hmem);
            }
            return Err("GlobalLock returned null in simulated external writer".to_owned());
        }
        if !bytes.is_empty() {
            // SAFETY: `ptr` points to at least `bytes.len()` writable bytes without overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            }
        }
        // SAFETY: Unlocks `hmem` before transferring ownership to the OS clipboard.
        unsafe {
            let _ = GlobalUnlock(hmem);
        }
        // SAFETY: Clipboard is open on the current thread; transfers `hmem` ownership on non-null return.
        let placed = unsafe { SetClipboardData(format_id, hmem) };
        if placed.is_null() {
            // SAFETY: `SetClipboardData` failed, so caller retains ownership and frees `hmem`.
            unsafe {
                let _ = GlobalFree(hmem);
            }
            return Err(format!("SetClipboardData({format_id}) failed"));
        }
        Ok(())
    }

    /// Simulates a third-party application placing `CF_UNICODETEXT`, a safe custom binary stream,
    /// and a hazardous `"ObjectLink"` stream onto the isolated Window Station clipboard.
    fn simulate_external_app_clipboard_with_hazardous_format(
        plain_text: &str,
        biff_fmt_id: u32,
        biff_bytes: &[u8],
        object_link_fmt_id: u32,
    ) -> Result<(), String> {
        // SAFETY: Opens the isolated Window Station clipboard on the dedicated worker thread.
        if unsafe { OpenClipboard(null_mut()) } == 0 {
            return Err("OpenClipboard failed in simulated external writer".to_owned());
        }
        let write_res = (|| -> Result<(), String> {
            // SAFETY: Clipboard is open on this thread; takes ownership to populate test formats.
            if unsafe { EmptyClipboard() } == 0 {
                return Err("EmptyClipboard failed in simulated external writer".to_owned());
            }
            let utf16_bytes: Vec<u8> = plain_text
                .encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_le_bytes)
                .collect();
            put_raw_global_bytes_unlocked(CF_UNICODETEXT_ID, &utf16_bytes)?;
            put_raw_global_bytes_unlocked(biff_fmt_id, biff_bytes)?;
            put_raw_global_bytes_unlocked(object_link_fmt_id, b"external-ole-object-link-stream")?;
            Ok(())
        })();
        // SAFETY: Paired unconditionally with the successful `OpenClipboard` above.
        unsafe {
            let _ = CloseClipboard();
        }
        write_res
    }

    fn verify_clipboard_inside_isolated_desktop(
        desktop: HDESK,
        log: &mut File,
    ) -> Result<(), String> {
        let backend = WinClipboardBackend::new();
        let suppressor = SelfWriteSuppressor::new();

        // Prime the freshly created isolated Window Station clipboard so its sequence counter is >= 1.
        backend
            .clear(&SelfWriteSuppressor::new())
            .map_err(|e| format!("initial isolated clipboard clear failed: {e}"))?;

        let Some(seq_before) = backend.sequence_number() else {
            return Err("expected non-zero clipboard sequence number after priming".to_owned());
        };
        verify_confidential_write_ownership(&backend, desktop, log)?;

        let custom_biff_name = "ClipboardX.Spreadsheet.Biff12";
        let biff_payload: Vec<u8> = vec![
            0x09, 0x08, 0x00, 0x00, 0xB1, 0xFF, 0x12, 0xFE, 0x00, 0x42, 0x7F, 0xA5,
        ];
        let expected_plain = "Revenue\tQ4\r\n1024\t2048";
        let expected_html_fragment = "<table><tr><td>Revenue</td><td>Q4</td></tr><tr><td>1024</td><td>2048</td></tr></table>";

        let batch = ClipboardWriteBatch::with_native_formats(
            ClipboardPayload::RichText {
                plain: expected_plain.to_owned(),
                html: Some(expected_html_fragment.to_owned()),
                rtf: Some("{\\rtf1\\ansi Revenue Q4}".to_owned()),
            },
            vec![
                CapturedNativeFormat {
                    os_kind: OsKind::Windows,
                    format_name: custom_biff_name.to_owned(),
                    bytes: biff_payload.clone(),
                },
                CapturedNativeFormat {
                    os_kind: OsKind::Windows,
                    format_name: "ObjectLink".to_owned(),
                    bytes: b"hazardous-ole-link-must-be-rejected".to_vec(),
                },
                CapturedNativeFormat {
                    os_kind: OsKind::MacOs,
                    format_name: "com.apple.iWork.TSPNativeData".to_owned(),
                    bytes: vec![0xCA, 0xFE],
                },
            ],
        );

        backend
            .write_batch(&batch, &suppressor)
            .map_err(|e| format!("WinClipboardBackend::write_batch failed: {e}"))?;

        let Some(seq_after) = backend.sequence_number() else {
            return Err("expected sequence number after write_batch".to_owned());
        };
        if seq_after <= seq_before {
            return Err(format!(
                "expected clipboard sequence to advance: before={seq_before}, after={seq_after}"
            ));
        }
        if !suppressor.should_ignore_sequence(Some(seq_after)) {
            return Err(format!(
                "expected SelfWriteSuppressor to suppress post-write sequence {seq_after}"
            ));
        }
        if suppressor.should_ignore_sequence(Some(seq_after + 100)) {
            return Err("unexpected suppression of future unrelated sequence number".to_owned());
        }

        let biff_fmt_id = register_format(custom_biff_name);
        let object_link_fmt_id = register_format("ObjectLink");
        let macos_fmt_id = register_format("com.apple.iWork.TSPNativeData");

        if !is_format_present(biff_fmt_id) {
            return Err("expected custom Biff12 format to be present on clipboard".to_owned());
        }
        if is_format_present(object_link_fmt_id) {
            return Err(
                "ObjectLink must be rejected during write_batch and never placed on clipboard"
                    .to_owned(),
            );
        }
        if is_format_present(macos_fmt_id) {
            return Err("foreign-OS native format must not be injected on Windows".to_owned());
        }

        let read_back = backend
            .read_batch_snapshot()
            .map_err(|e| format!("WinClipboardBackend::read_batch_snapshot failed: {e}"))?
            .ok_or_else(|| "read_batch_snapshot returned None after write_batch".to_owned())?;

        verify_isolated_rich_text_readback(
            &read_back.primary,
            expected_plain,
            expected_html_fragment,
        )?;

        if read_back
            .native_formats
            .iter()
            .any(|nf| nf.format_name.eq_ignore_ascii_case("ObjectLink"))
        {
            return Err("ObjectLink must never appear in captured native_formats".to_owned());
        }

        let biff_captured = read_back
            .native_formats
            .iter()
            .find(|nf| nf.format_name == custom_biff_name)
            .ok_or_else(|| {
                format!(
                    "expected `{custom_biff_name}` in read_batch_snapshot native_formats, got {:?}",
                    read_back
                        .native_formats
                        .iter()
                        .map(|f| &f.format_name)
                        .collect::<Vec<_>>()
                )
            })?;
        if biff_captured.os_kind != OsKind::Windows || biff_captured.bytes != biff_payload {
            return Err("custom Biff12 binary stream corrupted during batch roundtrip".to_owned());
        }

        // Verify read-side blacklist filtering when an external app genuinely places `ObjectLink`
        // onto the isolated clipboard alongside canonical text and safe `Biff12` bytes.
        let ext_biff_bytes: Vec<u8> = vec![0xDE, 0xAD, 0x00, 0xBE, 0xEF];
        simulate_external_app_clipboard_with_hazardous_format(
            "External Calc Copy",
            biff_fmt_id,
            &ext_biff_bytes,
            object_link_fmt_id,
        )?;
        if !is_format_present(object_link_fmt_id) {
            return Err("simulated external writer failed to advertise ObjectLink".to_owned());
        }

        let ext_seq = backend.sequence_number();
        if suppressor.should_ignore_sequence(ext_seq) {
            return Err(
                "SelfWriteSuppressor must not suppress subsequent external copy".to_owned(),
            );
        }

        let ext_snap = backend
            .read_batch_snapshot()
            .map_err(|e| format!("external read_batch_snapshot failed: {e}"))?
            .ok_or_else(|| "external read_batch_snapshot returned None".to_owned())?;

        if ext_snap.primary
            != (ClipboardPayload::Text {
                plain: "External Calc Copy".to_owned(),
            })
        {
            return Err(format!(
                "unexpected external primary payload: {:?}",
                ext_snap.primary
            ));
        }
        if ext_snap
            .native_formats
            .iter()
            .any(|nf| nf.format_name.eq_ignore_ascii_case("ObjectLink"))
        {
            return Err(
                "read_batch_snapshot failed to filter hazardous ObjectLink advertised on clipboard"
                    .to_owned(),
            );
        }
        let ext_biff = ext_snap
            .native_formats
            .iter()
            .find(|nf| nf.format_name == custom_biff_name)
            .ok_or_else(|| "missing Biff12 from external read_batch_snapshot".to_owned())?;
        if ext_biff.bytes != ext_biff_bytes {
            return Err("external Biff12 bytes mismatch".to_owned());
        }

        verify_dual_channel_image_staged_hdrop_write(&backend)?;

        Ok(())
    }

    fn verify_confidential_write_ownership(
        backend: &WinClipboardBackend,
        desktop: HDESK,
        log: &mut File,
    ) -> Result<(), String> {
        const SECRET: &str = "V01-FAKE-TRACKED-CREDENTIAL";
        let suppressor = SelfWriteSuppressor::new();
        let prior = ClipboardWriteBatch::primary_only(ClipboardPayload::Text {
            plain: "V01-PRIOR-CLIPBOARD".to_owned(),
        });
        let before = backend
            .sequence_number()
            .ok_or("missing initial clipboard sequence")?;
        let receipt = backend
            .write_owned_confidential_text(SECRET, Some(before), &suppressor)
            .map_err(|err| err.to_string())?;
        assert_eq!(backend.sequence_number(), Some(receipt.sequence));
        assert!((1..=32).contains(&receipt.sequence.saturating_sub(before)));
        assert!(!suppressor.should_ignore_sequence(Some(before)));
        assert!(
            ((before + 1)..=receipt.sequence)
                .all(|sequence| suppressor.should_ignore_sequence(Some(sequence)))
        );
        assert!(!suppressor.should_ignore_sequence(receipt.sequence.checked_add(1)));
        log_step(
            log,
            format_args!(
                "owned_write_suppressed={before}..={}; excludes_start=true; excludes_next=true",
                receipt.sequence
            ),
        )?;

        // A later write through the same message-window owner must not revive the old receipt,
        // even when every secret byte is identical and the new write is also confidential.
        let replacement = backend
            .write_owned_confidential_text(
                SECRET,
                Some(receipt.sequence),
                &SelfWriteSuppressor::new(),
            )
            .map_err(|err| err.to_string())?;
        assert_eq!(replacement.owner, receipt.owner);
        assert_ne!(replacement.sequence, receipt.sequence);
        assert!(!suppressor.should_ignore_sequence(Some(replacement.sequence)));
        verify_stale_receipt(backend, receipt, &prior, &suppressor)?;
        assert_eq!(backend.sequence_number(), Some(replacement.sequence));
        assert!(backend.has_confidential_marker());
        log_step(log, "same_owner_identical_replacement=preserved")?;

        // The desktop was already proven private by the caller. The other worker obtains its
        // own message-only window, so this case replaces the secret with a different HWND owner.
        let address = desktop.0 as usize;
        let contender_prior = prior.clone();
        let worker = thread::Builder::new()
            .name("cbx-private-clipboard-contender".to_owned())
            .spawn(move || {
                // SAFETY: The supplying thread keeps this verified private desktop live through join.
                unsafe { SetThreadDesktop(HDESK(address as *mut c_void)) }.map_err(|error| {
                    format!("bind competing writer to private desktop: {error}")
                })?;
                let contender = WinClipboardBackend::new();
                let external = ClipboardPayload::Text {
                    plain: "V01-EXTERNAL-DIFFERENT".to_owned(),
                };
                contender
                    .write_payload(&external, &SelfWriteSuppressor::new())
                    .map_err(|err| err.to_string())?;
                // SAFETY: The test process and competing worker are bound to the verified private station.
                let owner = unsafe { GetClipboardOwner() }.map_err(|err| err.to_string())?;
                assert_ne!(owner.0 as usize as u64, replacement.owner);
                assert!(!suppressor.should_ignore_sequence(contender.sequence_number()));
                verify_stale_receipt(&contender, replacement, &contender_prior, &suppressor)?;
                assert_eq!(
                    contender.read_snapshot().map_err(|err| err.to_string())?,
                    Some(external)
                );
                Ok::<_, String>(())
            })
            .map_err(|error| format!("spawn competing clipboard writer: {error}"))?;
        let owner = HWND(replacement.owner as usize as *mut c_void);
        while !worker.is_finished() {
            let mut message = MSG::default();
            // SAFETY: Allows synchronous WM_DESTROYCLIPBOARD delivery to this worker's own
            // private message window while the contender takes ownership. No input is retrieved.
            unsafe {
                let _ = PeekMessageW(
                    &mut message,
                    Some(owner),
                    WM_DESTROYCLIPBOARD,
                    WM_DESTROYCLIPBOARD,
                    PM_NOREMOVE,
                );
            }
            thread::sleep(std::time::Duration::from_millis(1));
        }
        worker
            .join()
            .map_err(|_| "competing clipboard writer panicked".to_owned())??;
        log_step(log, "different_owner_replacement=preserved")?;

        let suppressor = SelfWriteSuppressor::new();
        let receipt = backend
            .write_owned_confidential_text(SECRET, None, &suppressor)
            .map_err(|err| err.to_string())?;
        assert!(
            backend
                .finish_confidential_write(receipt, Some(&prior), &suppressor)
                .map_err(|err| err.to_string())?
        );
        assert_eq!(
            backend.read_snapshot().map_err(|err| err.to_string())?,
            Some(prior.primary)
        );
        assert!(!backend.has_confidential_marker());
        log_step(log, "unchanged_owner_restore=passed")?;

        let receipt = backend
            .write_owned_confidential_text(SECRET, None, &suppressor)
            .map_err(|err| err.to_string())?;
        assert!(
            backend
                .finish_confidential_write(receipt, None, &suppressor)
                .map_err(|err| err.to_string())?
        );
        assert!(
            backend
                .read_snapshot()
                .map_err(|err| err.to_string())?
                .is_none()
        );
        assert!(!backend.has_confidential_marker());
        assert!(suppressor.should_ignore_sequence(backend.sequence_number()));
        log_step(log, "unchanged_owner_clear_and_suppression=passed")
    }

    fn verify_stale_receipt(
        backend: &WinClipboardBackend,
        receipt: ClipboardWriteReceipt,
        prior: &ClipboardWriteBatch,
        suppressor: &SelfWriteSuppressor,
    ) -> Result<(), String> {
        assert!(
            backend
                .write_owned_confidential_text("V01-STALE", Some(receipt.sequence), suppressor)
                .is_err()
        );
        assert!(
            !backend
                .finish_confidential_write(receipt, None, suppressor)
                .map_err(|err| err.to_string())?
        );
        assert!(
            !backend
                .finish_confidential_write(receipt, Some(prior), suppressor)
                .map_err(|err| err.to_string())?
        );
        Ok(())
    }

    fn verify_isolated_rich_text_readback(
        primary: &ClipboardPayload,
        expected_plain: &str,
        expected_html_fragment: &str,
    ) -> Result<(), String> {
        match primary {
            ClipboardPayload::RichText { plain, html, rtf } => {
                if plain != expected_plain {
                    return Err(format!(
                        "plain text mismatch: actual={plain:?}, expected={expected_plain:?}"
                    ));
                }
                let Some(html_str) = html.as_deref() else {
                    return Err("expected HTML representation in RichText readback".to_owned());
                };
                if !html_str.contains(expected_html_fragment) {
                    return Err(format!(
                        "HTML readback missing expected table fragment: {html_str:?}"
                    ));
                }
                let Some(rtf_str) = rtf.as_deref() else {
                    return Err("expected RTF representation in RichText readback".to_owned());
                };
                if !rtf_str.contains("Revenue Q4") {
                    return Err(format!("RTF readback missing expected text: {rtf_str:?}"));
                }
            }
            other => {
                return Err(format!(
                    "expected RichText primary payload, got {:?}",
                    other.kind()
                ));
            }
        }
        Ok(())
    }

    struct TempImageDirGuard(std::path::PathBuf);

    impl Drop for TempImageDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn read_isolated_hdrop_and_png(png_fmt_id: u32) -> Result<(Vec<String>, Vec<u8>), String> {
        // SAFETY: Opens the isolated Window Station clipboard on the bound worker thread.
        if unsafe { OpenClipboard(null_mut()) } == 0 {
            return Err(
                "OpenClipboard failed while verifying dual-channel image formats".to_owned(),
            );
        }
        let read_res = (|| -> Result<(Vec<String>, Vec<u8>), String> {
            // SAFETY: Clipboard is open on this thread; handle belongs to the system clipboard.
            let hdrop = unsafe { GetClipboardData(CF_HDROP_ID) };
            if hdrop.is_null() {
                return Err("GetClipboardData(CF_HDROP) returned null".to_owned());
            }
            // SAFETY: `u32::MAX` queries the dropped file count inside `hdrop`.
            let count = unsafe { DragQueryFileW(hdrop, u32::MAX, null_mut(), 0) };
            let mut paths = Vec::with_capacity(count as usize);
            for idx in 0..count {
                // SAFETY: Passing null buffer queries the required character count (excluding NUL).
                let chars = unsafe { DragQueryFileW(hdrop, idx, null_mut(), 0) };
                let mut wide = vec![0u16; (chars as usize) + 1];
                // SAFETY: `wide` holds `chars + 1` UTF-16 code units for `DragQueryFileW`.
                let copied =
                    unsafe { DragQueryFileW(hdrop, idx, wide.as_mut_ptr(), wide.len() as u32) };
                if copied > 0 && (copied as usize) < wide.len() {
                    paths.push(String::from_utf16_lossy(&wide[..copied as usize]));
                }
            }

            // SAFETY: Clipboard is open on this thread; queries the registered `"PNG"` stream.
            let hpng = unsafe { GetClipboardData(png_fmt_id) };
            if hpng.is_null() {
                return Err("GetClipboardData(PNG) returned null".to_owned());
            }
            // SAFETY: Queries byte capacity and locks `hpng` while clipboard remains open.
            let raw_png = unsafe {
                let sz = GlobalSize(hpng);
                let ptr = GlobalLock(hpng);
                if ptr.is_null() || sz == 0 {
                    return Err("GlobalLock(PNG) failed".to_owned());
                }
                let slice = std::slice::from_raw_parts(ptr.cast::<u8>(), sz);
                let vec = slice.to_vec();
                let _ = GlobalUnlock(hpng);
                vec
            };

            Ok((paths, raw_png))
        })();
        // SAFETY: Paired unconditionally with the successful `OpenClipboard` above.
        unsafe {
            let _ = CloseClipboard();
        }
        read_res
    }

    fn verify_dual_channel_image_staged_hdrop_write(
        backend: &WinClipboardBackend,
    ) -> Result<(), String> {
        let dir =
            std::env::temp_dir().join(format!("cbx_iso_winsta_dual_img_{}", std::process::id()));
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("create temp staging dir failed: {e}"))?;
        let _guard = TempImageDirGuard(dir.clone());

        let width = 4u32;
        let height = 3u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for idx in 0..(width * height) {
            rgba.extend_from_slice(&[(idx * 17) as u8, (idx * 31) as u8, 0x9A, 0xFF]);
        }
        let (png_bytes, _, _) = encode_rgba8_to_png(width, height, rgba)
            .ok_or_else(|| "encode test PNG failed".to_owned())?;
        let png_path = dir.join("ClipboardX_staged_dual_paste.png");
        std::fs::write(&png_path, &png_bytes)
            .map_err(|e| format!("write staged PNG file failed: {e}"))?;
        let png_path_str = png_path.to_string_lossy().into_owned();

        let Some(seq_before) = backend.sequence_number() else {
            return Err(
                "expected non-zero sequence number before dual-channel image write".to_owned(),
            );
        };

        let img_suppressor = SelfWriteSuppressor::new();
        let img_batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
            png_bytes: png_bytes.clone(),
            width,
            height,
        })
        .with_staged_file_paths(vec![png_path_str.clone()]);

        backend
            .write_batch(&img_batch, &img_suppressor)
            .map_err(|e| format!("dual-channel image write_batch failed: {e}"))?;

        let Some(seq_after) = backend.sequence_number() else {
            return Err("expected sequence number after dual-channel image write".to_owned());
        };
        if seq_after <= seq_before || (seq_after - seq_before) > 8 {
            return Err(format!(
                "expected bounded single-transaction sequence advance on dual-channel image write: before={seq_before}, after={seq_after}"
            ));
        }
        for transitioned_seq in (seq_before + 1)..=seq_after {
            if !img_suppressor.should_ignore_sequence(Some(transitioned_seq)) {
                return Err(format!(
                    "expected SelfWriteSuppressor to suppress atomic write sequence {transitioned_seq}"
                ));
            }
        }
        if img_suppressor.should_ignore_sequence(Some(seq_after + 1)) {
            return Err(
                "SelfWriteSuppressor must not suppress the next external sequence after dual-channel write"
                    .to_owned(),
            );
        }

        let png_fmt_id = register_format("PNG");
        if !is_format_present(png_fmt_id) {
            return Err("expected registered `PNG` format on isolated clipboard".to_owned());
        }
        if !is_format_present(CF_DIB_ID) {
            return Err("expected `CF_DIB` format on isolated clipboard".to_owned());
        }
        if !is_format_present(CF_HDROP_ID) {
            return Err("expected staged `CF_HDROP` format on isolated clipboard".to_owned());
        }

        let (hdrop_paths, clip_png) = read_isolated_hdrop_and_png(png_fmt_id)?;
        if hdrop_paths != vec![png_path_str] {
            return Err(format!(
                "staged CF_HDROP paths mismatch: got {hdrop_paths:?}"
            ));
        }
        if clip_png.len() < png_bytes.len() || &clip_png[..png_bytes.len()] != png_bytes.as_slice()
        {
            return Err("clipboard PNG payload mismatch in dual-channel write".to_owned());
        }

        // Verify confidential text batch atomically writes CF_UNICODETEXT + all 4 Windows
        // privacy/history-exclusion markers (with DWORD == 0 for History & Cloud flags) inside
        // a single clipboard lock acquisition.
        let Some(seq_before_conf) = backend.sequence_number() else {
            return Err("expected sequence number before confidential write".to_owned());
        };
        let conf_suppressor = SelfWriteSuppressor::new();
        let conf_batch = ClipboardWriteBatch::confidential_text("Vault$ecret#2026");
        backend
            .write_batch(&conf_batch, &conf_suppressor)
            .map_err(|e| format!("confidential write_batch failed: {e}"))?;

        let Some(seq_after_conf) = backend.sequence_number() else {
            return Err("expected sequence number after confidential write".to_owned());
        };
        // EmptyClipboard (+1) + CF_UNICODETEXT (+1) + Win32 auto-synthesized CF_LOCALE/CF_TEXT/CF_OEMTEXT (+3)
        // + 4 atomic privacy formats (+4) yields ~9 sequence steps inside a single OpenClipboard lock,
        // well within SelfWriteSuppressor's MAX_SEQUENCE_SPAN (16).
        if seq_after_conf <= seq_before_conf || (seq_after_conf - seq_before_conf) > 16 {
            return Err(format!(
                "expected bounded single-transaction sequence advance on confidential write: before={seq_before_conf}, after={seq_after_conf}"
            ));
        }
        for transitioned_seq in (seq_before_conf + 1)..=seq_after_conf {
            if !conf_suppressor.should_ignore_sequence(Some(transitioned_seq)) {
                return Err(format!(
                    "expected SelfWriteSuppressor to suppress confidential sequence {transitioned_seq}"
                ));
            }
        }
        if !backend.has_confidential_marker() {
            return Err(
                "WinClipboardBackend::has_confidential_marker() must return true after confidential write"
                    .to_owned(),
            );
        }

        for presence_name in [
            WIN_FORMAT_EXCLUDE_MONITOR,
            WIN_FORMAT_CLIPBOARD_VIEWER_IGNORE,
        ] {
            let fmt_id = register_format(presence_name);
            if !is_format_present(fmt_id) {
                return Err(format!(
                    "expected presence privacy format `{presence_name}` on isolated clipboard"
                ));
            }
        }
        for dword_name in [
            WIN_FORMAT_CAN_INCLUDE_IN_HISTORY,
            WIN_FORMAT_CAN_UPLOAD_TO_CLOUD,
        ] {
            let fmt_id = register_format(dword_name);
            if !is_format_present(fmt_id) {
                return Err(format!(
                    "expected DWORD privacy format `{dword_name}` on isolated clipboard"
                ));
            }
            let dword_val = read_isolated_dword(fmt_id)?;
            if dword_val != 0 {
                return Err(format!(
                    "expected DWORD privacy format `{dword_name}` == 0, got {dword_val}"
                ));
            }
        }

        // Ordinary write afterward must clear confidential markers completely.
        let std_suppressor = SelfWriteSuppressor::new();
        backend
            .write_batch(
                &ClipboardWriteBatch::primary_only(ClipboardPayload::Text {
                    plain: "ordinary-text-after-secret".to_owned(),
                }),
                &std_suppressor,
            )
            .map_err(|e| format!("standard write_batch after confidential failed: {e}"))?;
        if backend.has_confidential_marker() {
            return Err(
                "confidential privacy markers must not linger after a subsequent standard write"
                    .to_owned(),
            );
        }

        Ok(())
    }

    fn read_isolated_dword(format_id: u32) -> Result<u32, String> {
        // SAFETY: Opens the isolated Window Station clipboard on the dedicated worker thread.
        if unsafe { OpenClipboard(null_mut()) } == 0 {
            return Err("OpenClipboard failed while reading isolated DWORD format".to_owned());
        }
        let read_res = (|| -> Result<u32, String> {
            // SAFETY: Clipboard is open on this thread.
            let handle = unsafe { GetClipboardData(format_id) };
            if handle.is_null() {
                return Err(format!("GetClipboardData({format_id}) returned null"));
            }
            // SAFETY: `handle` is a live clipboard `HGLOBAL` while the clipboard is open.
            let size = unsafe { GlobalSize(handle) };
            if size < 4 {
                return Err(format!("DWORD format {format_id} too small: {size} bytes"));
            }
            // SAFETY: Locks `handle` to read 4 little-endian bytes.
            let ptr = unsafe { GlobalLock(handle) };
            if ptr.is_null() {
                return Err(format!("GlobalLock({format_id}) returned null"));
            }
            // SAFETY: `size >= 4` bytes are pinned until `GlobalUnlock`.
            let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), 4) };
            let val = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            // SAFETY: Unlocks `handle` paired with `GlobalLock` above.
            unsafe {
                let _ = GlobalUnlock(handle);
            }
            Ok(val)
        })();
        // SAFETY: Paired unconditionally with `OpenClipboard` above.
        unsafe {
            let _ = CloseClipboard();
        }
        read_res
    }

    fn object_name(handle: HANDLE) -> Result<String, String> {
        let mut name = [0u16; 256];
        // SAFETY: The caller supplies a live user-object handle and the buffer is writable.
        unsafe {
            GetUserObjectInformationW(handle, UOI_NAME, Some(name.as_mut_ptr().cast()), 512, None)
        }
        .map_err(|error| format!("GetUserObjectInformationW(UOI_NAME): {error}"))?;
        let end = name
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(name.len());
        String::from_utf16(&name[..end])
            .map_err(|error| format!("invalid user-object name: {error}"))
    }

    fn station_identity(station: HWINSTA) -> Result<(String, bool), String> {
        let handle = HANDLE(station.0);
        let mut flags = USEROBJECTFLAGS::default();
        // SAFETY: The station is live and `flags` is sized for UOI_FLAGS.
        unsafe {
            GetUserObjectInformationW(
                handle,
                UOI_FLAGS,
                Some(std::ptr::from_mut(&mut flags).cast()),
                std::mem::size_of::<USEROBJECTFLAGS>() as u32,
                None,
            )
        }
        .map_err(|error| format!("GetUserObjectInformationW(UOI_FLAGS): {error}"))?;
        Ok((object_name(handle)?, flags.dwFlags & WSF_VISIBLE != 0))
    }

    fn current_station() -> Result<HWINSTA, String> {
        // SAFETY: Retrieves the process-owned station handle without changing state.
        unsafe { GetProcessWindowStation() }
            .map_err(|error| format!("GetProcessWindowStation: {error}"))
    }

    fn log_step(log: &mut File, step: impl std::fmt::Display) -> Result<(), String> {
        writeln!(log, "{step}").map_err(|error| format!("write private clipboard receipt: {error}"))
    }

    fn verify_on_desktop(
        log: &mut File,
        desktop: HDESK,
        name: &str,
        station_name: &str,
    ) -> Result<(), String> {
        // SAFETY: This fresh worker explicitly binds the desktop created for this test.
        unsafe { SetThreadDesktop(desktop) }
            .map_err(|error| format!("SetThreadDesktop: {error}"))?;
        // SAFETY: Queries the desktop of this worker thread. The handle is borrowed from Windows.
        let bound = unsafe { GetThreadDesktop(GetCurrentThreadId()) }
            .map_err(|error| format!("GetThreadDesktop: {error}"))?;
        let actual = object_name(HANDLE(bound.0))?;
        if actual != name
            || station_identity(current_station()?)? != (station_name.to_owned(), false)
        {
            return Err(format!(
                "unexpected worker desktop or station: desktop={actual}"
            ));
        }
        log_step(log, format_args!("desktop_verified={actual}"))?;
        verify_clipboard_inside_isolated_desktop(desktop, log)?;
        log_step(log, "clipboard_assertions=passed")
    }

    fn verify_isolated_station(
        log: &mut File,
        original: HWINSTA,
        station: HWINSTA,
    ) -> Result<(), String> {
        let (original_name, _) = station_identity(original)?;
        let (name, visible) = station_identity(station)?;
        if visible
            || name.eq_ignore_ascii_case(&original_name)
            || name.eq_ignore_ascii_case("WinSta0")
        {
            return Err(format!(
                "isolation refused: original={original_name} candidate={name} interactive={visible}"
            ));
        }
        // SAFETY: The new, invisible station has been checked before binding this dedicated process.
        unsafe { SetProcessWindowStation(station) }
            .map_err(|error| format!("SetProcessWindowStation: {error}"))?;
        let result = (|| {
            if station_identity(current_station()?)? != (name.clone(), false) {
                return Err("process did not bind the new noninteractive station".to_owned());
            }
            log_step(
                log,
                format_args!("station_verified={name}; inherited={original_name}; visible=false"),
            )?;
            let desktop_name = format!("CbxIsoDesk_{}", std::process::id());
            let desktop_wide = encode_wide_nul(&desktop_name);
            let (desktop, result) = thread::scope(|scope| {
                thread::Builder::new()
                    .name("cbx-private-clipboard".to_owned())
                    .spawn_scoped(scope, || {
                        // SAFETY: Creates a desktop in the already-verified private process station.
                        let desktop = unsafe {
                            CreateDesktopW(
                                PCWSTR(desktop_wide.as_ptr()),
                                PCWSTR::null(),
                                None,
                                DESKTOP_CONTROL_FLAGS(0),
                                DESKTOP_ALL_ACCESS,
                                None,
                            )
                        }
                        .map_err(|error| format!("CreateDesktopW: {error}"))?;
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            verify_on_desktop(log, desktop, &desktop_name, &name)
                        }))
                        .unwrap_or_else(|panic| {
                            let message = panic
                                .downcast_ref::<String>()
                                .map(String::as_str)
                                .or_else(|| panic.downcast_ref::<&str>().copied())
                                .unwrap_or("non-string panic payload");
                            Err(format!("desktop worker panicked: {message}"))
                        });
                        Ok::<_, String>((desktop.0 as usize, result))
                    })
                    .map_err(|error| format!("spawn desktop worker: {error}"))?
                    .join()
                    .map_err(|_| "desktop worker panicked".to_owned())?
            })?;
            // SAFETY: Worker and its thread-local clipboard window have exited; the handle is owned.
            let closed = unsafe { CloseDesktop(HDESK(desktop as *mut c_void)) }
                .map_err(|error| format!("CloseDesktop: {error}"))
                .and_then(|()| log_step(log, "desktop_closed=true"));
            combine_results(result, closed)
        })();
        // SAFETY: Restores the process's borrowed original station before closing the new station.
        let restored = unsafe { SetProcessWindowStation(original) }
            .map_err(|error| format!("restore original station: {error}"))
            .and_then(|()| log_step(log, "station_restored=true"));
        combine_results(result, restored)
    }

    fn combine_results(
        result: Result<(), String>,
        cleanup: Result<(), String>,
    ) -> Result<(), String> {
        match (result, cleanup) {
            (Err(problem), Err(cleanup)) => Err(format!("{problem}; cleanup: {cleanup}")),
            (result, cleanup) => result.and(cleanup),
        }
    }

    fn run_isolated_child(log: &mut File) -> Result<(), String> {
        let original = current_station()?;
        // SAFETY: A null name uses this child logon session's station name. CREATE_ONLY forbids
        // opening any pre-existing station, including in a service or concurrent CI session.
        let station = unsafe {
            CreateWindowStationW(PCWSTR::null(), CWF_CREATE_ONLY, TEST_WINSTA_ACCESS, None)
        }
        .map_err(|error| format!("CreateWindowStationW(create-only): {error}"))?;
        let result = verify_isolated_station(log, original, station);
        // SAFETY: The process has attempted to restore the original station. The result is checked.
        let closed = unsafe { CloseWindowStation(station) }
            .map_err(|error| format!("CloseWindowStation: {error}"))
            .and_then(|()| log_step(log, "station_closed=true"));
        combine_results(result, closed)
    }

    fn require_fixed_disk(path: &Path) -> Result<(), String> {
        use std::path::{Component, Prefix};
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return Err(format!("expected local drive path: {}", path.display()));
        };
        let drive = match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
            _ => return Err(format!("refusing non-drive path: {}", path.display())),
        };
        let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
        // SAFETY: Passes a null-terminated UTF-16 drive root without opening a remote resource.
        if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != 3 {
            return Err(format!("refusing non-fixed drive: {}", path.display()));
        }
        Ok(())
    }

    fn launch_private_test(exe: &Path, directory: &Path) -> Result<u32, String> {
        require_fixed_disk(exe)?;
        require_fixed_disk(directory)?;
        let mut command = vec![u16::from(b'"')];
        command.extend(exe.as_os_str().encode_wide());
        command.extend(encode_wide_nul(&format!(
            "\" --exact {TEST_FN_NAME} --nocapture --test-threads=1"
        )));
        let exe = exe.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        let wide_directory = directory
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>();
        // Supply only local paths to the child and avoid loading a profile for the synthetic identity.
        let mut environment = Vec::new();
        for key in [CHILD_ENV_KEY, "TEMP", "TMP"] {
            environment.extend(format!("{key}=").encode_utf16());
            environment.extend(&wide_directory);
        }
        environment.push(0);
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut child = PROCESS_INFORMATION::default();
        // SAFETY: Buffers and process structures are valid for the call. NETCREDENTIALS_ONLY
        // retains local permissions and opens a fresh logon session without validating this fixture
        // identity. The worker uses local paths and never requests a network connection.
        unsafe {
            CreateProcessWithLogonW(
                w!("cbx-synthetic"),
                w!("cbx.invalid"),
                w!("cbx-test"),
                LOGON_NETCREDENTIALS_ONLY,
                PCWSTR(exe.as_ptr()),
                Some(PWSTR(command.as_mut_ptr())),
                CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                Some(environment.as_ptr().cast()),
                PCWSTR(wide_directory.as_ptr()),
                &startup,
                &mut child,
            )
        }
        .map_err(|error| format!("CreateProcessWithLogonW(private test): {error}"))?;
        // SAFETY: A successful launch transfers unique process and primary thread handles.
        let _process = unsafe { OwnedHandle::from_raw_handle(child.hProcess.0) };
        // SAFETY: This is the other unique handle returned by the same launch.
        let _thread = unsafe { OwnedHandle::from_raw_handle(child.hThread.0) };
        // SAFETY: The process handle is valid and remains owned until the function returns.
        let wait = unsafe { WaitForSingleObject(child.hProcess, 30_000) };
        if wait != WAIT_OBJECT_0 {
            // SAFETY: Stops only the dedicated test child, using the owned launch handle.
            unsafe { TerminateProcess(child.hProcess, 124) }
                .map_err(|error| format!("wait={wait:?}; terminate private child: {error}"))?;
            // SAFETY: Reaps the terminated dedicated child before releasing the handle.
            let reaped = unsafe { WaitForSingleObject(child.hProcess, 3_000) };
            return Err(format!(
                "private child wait={wait:?}; post-termination wait={reaped:?}"
            ));
        }
        let mut code = 0;
        // SAFETY: `code` is writable and the child is still represented by an owned handle.
        unsafe { GetExitCodeProcess(child.hProcess, &mut code) }
            .map_err(|error| format!("GetExitCodeProcess(private test): {error}"))?;
        Ok(code)
    }

    #[test]
    fn isolated_window_station_clipboard_batch_roundtrip_and_blacklist() -> Result<(), String> {
        if let Some(path) = std::env::var_os(CHILD_ENV_KEY) {
            let directory = PathBuf::from(path);
            require_fixed_disk(&directory)?;
            let mut log = File::create_new(directory.join("receipt.log"))
                .map_err(|error| format!("create private worker receipt: {error}"))?;
            log_step(&mut log, "child_started=true")?;
            let result = run_isolated_child(&mut log);
            if let Err(error) = &result {
                log_step(&mut log, format_args!("failure={error}"))?;
            }
            return result.and_then(|()| log_step(&mut log, SUCCESS_MARKER));
        }

        let exe =
            std::env::current_exe().map_err(|error| format!("resolve test binary: {error}"))?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| format!("measure fixture lifetime: {error}"))?
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "cbx-private-clipboard-{}-{stamp}",
            std::process::id()
        ));
        require_fixed_disk(&directory)?;
        std::fs::create_dir(&directory)
            .map_err(|error| format!("create private clipboard fixture: {error}"))?;
        let guard = TempImageDirGuard(directory);
        let outcome = launch_private_test(&exe, &guard.0);
        let receipt = std::fs::read_to_string(guard.0.join("receipt.log"));
        let result = match (outcome, receipt) {
            (Ok(0), Ok(log)) if log.lines().last() == Some(SUCCESS_MARKER) => {
                print!("{log}");
                Ok(())
            }
            (outcome, receipt) => Err(format!(
                "private clipboard child returned {outcome:?}; receipt={receipt:?}"
            )),
        };
        let cleanup = std::fs::remove_dir_all(&guard.0)
            .map_err(|error| format!("remove private clipboard fixture: {error}"));
        if cleanup.is_ok() {
            println!("isolated_fixture_removed=true");
        }
        combine_results(result, cleanup)
    }
}
