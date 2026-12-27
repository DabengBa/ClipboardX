#![allow(unsafe_code)]

//! Isolated Win32 Window Station (`HWINSTA`) and Desktop (`HDESK`) integration test for
//! [`WinClipboardBackend`] single-lock multi-format batch writes, raw binary round-trips,
//! hazardous OLE format filtering, and sequence-based self-write suppression.
//!
//! Spawns a dedicated child test process that creates and binds a private non-interactive
//! Window Station and Desktop before touching any clipboard API, guaranteeing zero interference
//! with the host user's interactive `WinSta0` clipboard.

#[cfg(not(target_os = "windows"))]
#[test]
fn isolated_window_station_clipboard_batch_roundtrip_and_blacklist() {}

#[cfg(target_os = "windows")]
mod win_isolated_winsta {
    use std::ffi::{OsStr, c_void};
    use std::process::Command;
    use std::ptr::{null, null_mut};
    use std::thread;

    use cbx_domain::{CapturedNativeFormat, ClipboardPayload, ClipboardWriteBatch, OsKind};
    use cbx_platform_shared::{
        ClipboardBackend, SelfWriteSuppressor, WIN_FORMAT_CAN_INCLUDE_IN_HISTORY,
        WIN_FORMAT_CAN_UPLOAD_TO_CLOUD, WIN_FORMAT_CLIPBOARD_VIEWER_IGNORE,
        WIN_FORMAT_EXCLUDE_MONITOR, encode_rgba8_to_png,
    };
    use cbx_platform_win::WinClipboardBackend;

    const CHILD_ENV_KEY: &str = "CBX_ISOLATED_WINSTA_CHILD";
    const TEST_FN_NAME: &str =
        "win_isolated_winsta::isolated_window_station_clipboard_batch_roundtrip_and_blacklist";

    const ERROR_ACCESS_DENIED: u32 = 5;
    const WINSTA_ALL_ACCESS: u32 = 0x037F;
    const DESKTOP_ALL_ACCESS: u32 = 0x01FF;
    const CF_DIB_ID: u32 = 8;
    const CF_UNICODETEXT_ID: u32 = 13;
    const CF_HDROP_ID: u32 = 15;
    const GMEM_MOVEABLE_FLAG: u32 = 0x0002;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLastError() -> u32;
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
        fn GetProcessWindowStation() -> *mut c_void;
        fn CreateWindowStationW(
            lpwinsta: *const u16,
            dw_flags: u32,
            dw_desired_access: u32,
            lpsa: *const c_void,
        ) -> *mut c_void;
        fn SetProcessWindowStation(hwinsta: *mut c_void) -> i32;
        fn CloseWindowStation(hwinsta: *mut c_void) -> i32;
        fn CreateDesktopW(
            lpsz_desktop: *const u16,
            lpsz_device: *const u16,
            p_devmode: *const c_void,
            dw_flags: u32,
            dw_desired_access: u32,
            lpsa: *const c_void,
        ) -> *mut c_void;
        fn SetThreadDesktop(hdesktop: *mut c_void) -> i32;
        fn CloseDesktop(hdesktop: *mut c_void) -> i32;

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

    fn verify_clipboard_inside_isolated_desktop() -> Result<(), String> {
        let backend = WinClipboardBackend::new();
        let suppressor = SelfWriteSuppressor::new();

        // Prime the freshly created isolated Window Station clipboard so its sequence counter is >= 1.
        backend
            .clear(&SelfWriteSuppressor::new())
            .map_err(|e| format!("initial isolated clipboard clear failed: {e}"))?;

        let Some(seq_before) = backend.sequence_number() else {
            return Err("expected non-zero clipboard sequence number after priming".to_owned());
        };
        verify_confidential_write_ownership(&backend, &suppressor)?;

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
        suppressor: &SelfWriteSuppressor,
    ) -> Result<(), String> {
        const SECRET: &str = "V01-FAKE-TRACKED-CREDENTIAL";
        let prior = ClipboardWriteBatch::primary_only(ClipboardPayload::Text {
            plain: "V01-PRIOR-CLIPBOARD".to_owned(),
        });
        for external in [SECRET, "V01-EXTERNAL-DIFFERENT"] {
            let receipt = backend
                .write_owned_confidential_text(SECRET, None, suppressor)
                .map_err(|err| err.to_string())?;
            assert_eq!(backend.sequence_number(), Some(receipt.sequence));
            let external = ClipboardPayload::Text {
                plain: external.to_owned(),
            };
            backend
                .write_payload(&external, suppressor)
                .map_err(|err| err.to_string())?;
            assert!(
                backend
                    .write_owned_confidential_text(SECRET, Some(receipt.sequence), suppressor)
                    .is_err()
            );
            assert!(
                !backend
                    .finish_confidential_write(receipt, None, suppressor)
                    .map_err(|err| err.to_string())?
            );
            assert!(
                !backend
                    .finish_confidential_write(receipt, Some(&prior), suppressor)
                    .map_err(|err| err.to_string())?
            );
            assert_eq!(
                backend.read_snapshot().map_err(|err| err.to_string())?,
                Some(external)
            );
        }
        let receipt = backend
            .write_owned_confidential_text(SECRET, None, suppressor)
            .map_err(|err| err.to_string())?;
        assert!(
            backend
                .finish_confidential_write(receipt, Some(&prior), suppressor)
                .map_err(|err| err.to_string())?
        );
        assert_eq!(
            backend.read_snapshot().map_err(|err| err.to_string())?,
            Some(prior.primary)
        );
        let receipt = backend
            .write_owned_confidential_text(SECRET, None, suppressor)
            .map_err(|err| err.to_string())?;
        assert!(
            backend
                .finish_confidential_write(receipt, None, suppressor)
                .map_err(|err| err.to_string())?
        );
        assert!(
            backend
                .read_snapshot()
                .map_err(|err| err.to_string())?
                .is_none()
        );
        println!("isolated confidential clipboard ownership, restoration, and cleanup verified");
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

    fn run_isolated_child() -> Result<(), String> {
        let pid = std::process::id();
        let winsta_name = encode_wide_nul(&format!("CbxIsoWinSta_{pid}"));
        let desk_name = encode_wide_nul(&format!("CbxIsoDesk_{pid}"));

        // SAFETY: Queries the child process's initial Window Station handle so it can be restored
        // before closing the private isolated Window Station.
        let orig_winsta = unsafe { GetProcessWindowStation() };

        // SAFETY: Creates a private Window Station uniquely named for this child PID with clipboard,
        // global-atom, and desktop-creation rights.
        let hwinsta =
            unsafe { CreateWindowStationW(winsta_name.as_ptr(), 0, WINSTA_ALL_ACCESS, null()) };
        if hwinsta.is_null() {
            // SAFETY: Reads thread-local Win32 error immediately after `CreateWindowStationW` failed.
            let err = unsafe { GetLastError() };
            if err == ERROR_ACCESS_DENIED {
                println!(
                    "Skipping isolated Window Station clipboard test: CreateWindowStationW denied by OS sandbox (ERROR_ACCESS_DENIED)"
                );
                return Ok(());
            }
            return Err(format!(
                "CreateWindowStationW failed unexpectedly with Win32 error {err}"
            ));
        }

        if hwinsta == orig_winsta {
            // SAFETY: Closes the duplicate Window Station handle without touching `WinSta0`.
            unsafe {
                let _ = CloseWindowStation(hwinsta);
            }
            return Err(
                "CreateWindowStationW unexpectedly returned the host Window Station".to_owned(),
            );
        }

        // SAFETY: Switches this dedicated child process to the newly created private Window Station
        // before any `HWND` or clipboard connection is initialized.
        if unsafe { SetProcessWindowStation(hwinsta) } == 0 {
            // SAFETY: Captures failure code and releases `hwinsta` without touching host clipboard.
            let err = unsafe { GetLastError() };
            // SAFETY: `hwinsta` is not bound to the process because `SetProcessWindowStation` failed.
            unsafe {
                let _ = CloseWindowStation(hwinsta);
            }
            if err == ERROR_ACCESS_DENIED {
                println!(
                    "Skipping isolated Window Station clipboard test: SetProcessWindowStation denied by OS sandbox (ERROR_ACCESS_DENIED)"
                );
                return Ok(());
            }
            return Err(format!(
                "SetProcessWindowStation failed with Win32 error {err}"
            ));
        }

        // SAFETY: Creates an isolated Desktop inside `hwinsta` with `DESKTOP_CREATEWINDOW` rights.
        let hdesk = unsafe {
            CreateDesktopW(
                desk_name.as_ptr(),
                null(),
                null(),
                0,
                DESKTOP_ALL_ACCESS,
                null(),
            )
        };
        if hdesk.is_null() {
            // SAFETY: Reads Win32 error code immediately after `CreateDesktopW` failure.
            let err = unsafe { GetLastError() };
            if !orig_winsta.is_null() {
                // SAFETY: Restores original Window Station before closing `hwinsta`.
                unsafe {
                    let _ = SetProcessWindowStation(orig_winsta);
                }
            }
            // SAFETY: Closes the private `hwinsta` created above.
            unsafe {
                let _ = CloseWindowStation(hwinsta);
            }
            if err == ERROR_ACCESS_DENIED {
                println!(
                    "Skipping isolated Window Station clipboard test: CreateDesktopW denied by OS sandbox (ERROR_ACCESS_DENIED)"
                );
                return Ok(());
            }
            return Err(format!("CreateDesktopW failed with Win32 error {err}"));
        }

        // Execute all clipboard operations on a fresh worker thread that binds `SetThreadDesktop`
        // prior to creating its thread-local `HWND_MESSAGE` owner window, ensuring all window
        // handles on `hdesk` are destroyed when the worker thread exits.
        let hdesk_addr = hdesk as usize;
        let worker_join = thread::spawn(move || -> Result<(), String> {
            let desk_ptr = hdesk_addr as *mut c_void;
            // SAFETY: Binds this fresh GUI-free thread to the isolated desktop `desk_ptr`.
            if unsafe { SetThreadDesktop(desk_ptr) } == 0 {
                // SAFETY: Reads thread-local Win32 error immediately after `SetThreadDesktop` failure.
                let err = unsafe { GetLastError() };
                return Err(format!("SetThreadDesktop failed with Win32 error {err}"));
            }
            verify_clipboard_inside_isolated_desktop()
        })
        .join();

        // SAFETY: Worker thread has exited and destroyed its thread-local `HWND_MESSAGE`, so
        // `hdesk` has zero attached threads or windows and can be closed cleanly.
        unsafe {
            let _ = CloseDesktop(hdesk);
        }
        if !orig_winsta.is_null() {
            // SAFETY: Restores the child process's original Window Station prior to closing `hwinsta`.
            unsafe {
                let _ = SetProcessWindowStation(orig_winsta);
            }
        }
        // SAFETY: Releases the private Window Station handle created by this child process.
        unsafe {
            let _ = CloseWindowStation(hwinsta);
        }

        match worker_join {
            Ok(res) => res,
            Err(_) => Err("isolated desktop worker thread terminated unexpectedly".to_owned()),
        }
    }

    #[test]
    fn isolated_window_station_clipboard_batch_roundtrip_and_blacklist() -> Result<(), String> {
        if std::env::var_os(CHILD_ENV_KEY).as_deref() == Some(OsStr::new("1")) {
            return run_isolated_child();
        }

        let current_exe = std::env::current_exe()
            .map_err(|e| format!("failed to resolve current test executable path: {e}"))?;
        let output = Command::new(current_exe)
            .env(CHILD_ENV_KEY, "1")
            .args(["--exact", TEST_FN_NAME, "--nocapture", "--test-threads=1"])
            .output()
            .map_err(|e| format!("failed to spawn isolated Window Station child process: {e}"))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stdout.trim().is_empty() {
            print!("{stdout}");
        }
        if !stderr.trim().is_empty() {
            eprint!("{stderr}");
        }

        if !output.status.success() {
            return Err(format!(
                "isolated Window Station child test process failed (status={}): stdout={stdout}, stderr={stderr}",
                output.status
            ));
        }
        if !stdout.contains("1 passed") {
            return Err(format!(
                "isolated Window Station child process did not execute target test `{TEST_FN_NAME}`: stdout={stdout}"
            ));
        }
        Ok(())
    }
}
