//! Linux X11 native [`ClipboardBackend`] implementation with zero third-party clipboard crate.
//!
//! Consumes the deduplicated dynamic `libX11.so.6` + `libXfixes.so.3` selection engine, listening
//! for event-driven `XFixesSelectSelectionInput` selection owner notifications, reading/writing
//! multi-target X11 selections (`UTF8_STRING`, `text/html`, `text/rtf`, `image/png`,
//! `text/uri-list`), and filtering confidential X11 targets (`x-kde-passwordManagerHint`,
//! KeePassXC, CopyQ, and secret MIME hints).

#[cfg(target_os = "linux")]
use std::sync::Arc;

use cbx_domain::{
    ClipboardEventHandler, ClipboardPayload, ClipboardWatchMode, ClipboardWriteBatch, PlatformError,
};
use cbx_platform_shared::{
    CaptureGate, ClipboardBackend, ClipboardWatchSubscription, ForegroundWindowProbe,
    SelfWriteSuppressor,
};
#[cfg(target_os = "linux")]
use cbx_platform_shared::{
    ClipboardWriteReceipt, execute_suppressed_clear, execute_suppressed_write,
    execute_suppressed_write_batch,
};

/// Isolated Linux X11 clipboard reading, writing, and event-driven change monitoring backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxX11ClipboardBackend;

impl LinuxX11ClipboardBackend {
    pub const fn new() -> Self {
        Self
    }
}

impl ClipboardBackend for LinuxX11ClipboardBackend {
    #[cfg(target_os = "linux")]
    fn write_owned_confidential_text(
        &self,
        secret: &str,
        expected: Option<u64>,
        _suppressor: &SelfWriteSuppressor,
    ) -> Result<ClipboardWriteReceipt, PlatformError> {
        if expected.is_some() {
            return Err(PlatformError::unsupported(
                "X11 clipboard does not support conditional credential replacement".to_owned(),
            ));
        }
        crate::ffi::x11_clipboard::write_owned_confidential_text(secret)
    }

    #[cfg(target_os = "linux")]
    fn finish_confidential_write(
        &self,
        receipt: ClipboardWriteReceipt,
        restore: Option<&ClipboardWriteBatch>,
        _suppressor: &SelfWriteSuppressor,
    ) -> Result<bool, PlatformError> {
        if restore.is_some() {
            return Err(PlatformError::unsupported(
                "X11 clipboard does not support conditional restoration".to_owned(),
            ));
        }
        crate::ffi::x11_clipboard::finish_confidential_write(receipt)
    }
    fn detect_watch_mode(&self) -> ClipboardWatchMode {
        #[cfg(target_os = "linux")]
        {
            crate::ffi::x11_clipboard::detect_watch_mode()
        }
        #[cfg(not(target_os = "linux"))]
        {
            ClipboardWatchMode::Unavailable
        }
    }

    fn sequence_number(&self) -> Option<u64> {
        None
    }

    fn has_confidential_marker(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            crate::ffi::x11_clipboard::has_confidential_marker()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn native_png_format_name(&self) -> &'static str {
        "image/png"
    }

    fn check_native_png_format_before_read(&self) -> bool {
        false
    }

    fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
        #[cfg(target_os = "linux")]
        {
            crate::ffi::x11_clipboard::read_snapshot()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(PlatformError::unsupported(
                "Linux X11 clipboard backend is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }

    fn read_batch_snapshot(&self) -> Result<Option<ClipboardWriteBatch>, PlatformError> {
        #[cfg(target_os = "linux")]
        {
            crate::ffi::x11_clipboard::read_batch_snapshot()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(PlatformError::unsupported(
                "Linux X11 clipboard backend is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }

    fn write_payload(
        &self,
        payload: &ClipboardPayload,
        suppressor: &SelfWriteSuppressor,
    ) -> Result<(), PlatformError> {
        #[cfg(target_os = "linux")]
        {
            execute_suppressed_write(self, payload, suppressor, || {
                crate::ffi::x11_clipboard::write_payload(payload)
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (payload, suppressor);
            Err(PlatformError::unsupported(
                "Linux X11 clipboard backend is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }

    fn write_batch(
        &self,
        batch: &ClipboardWriteBatch,
        suppressor: &SelfWriteSuppressor,
    ) -> Result<(), PlatformError> {
        #[cfg(target_os = "linux")]
        {
            execute_suppressed_write_batch(self, batch, suppressor, || {
                crate::ffi::x11_clipboard::write_batch(batch)
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (batch, suppressor);
            Err(PlatformError::unsupported(
                "Linux X11 clipboard backend is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }

    fn clear(&self, suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
        #[cfg(target_os = "linux")]
        {
            execute_suppressed_clear(self, suppressor, crate::ffi::x11_clipboard::clear_clipboard)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = suppressor;
            Err(PlatformError::unsupported(
                "Linux X11 clipboard backend is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }

    fn start_watcher(
        &self,
        gate: CaptureGate,
        suppressor: SelfWriteSuppressor,
        foreground_probe: ForegroundWindowProbe,
        on_event: ClipboardEventHandler,
    ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
        #[cfg(target_os = "linux")]
        {
            crate::ffi::x11_clipboard::start_native_watcher(
                Arc::new(*self),
                gate,
                suppressor,
                foreground_probe,
                on_event,
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (gate, suppressor, foreground_probe, on_event);
            Err(PlatformError::unsupported(
                "Linux X11 clipboard watcher is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use cbx_domain::AppConfig;
    use cbx_platform_shared::LINUX_CONFIDENTIAL_TARGET_NAMES;

    use super::*;

    #[test]
    fn x11_clipboard_contract_properties_and_privacy_mime_filtering_match_spec() {
        let backend = LinuxX11ClipboardBackend::new();
        assert_eq!(backend.sequence_number(), None);
        assert!(!backend.has_confidential_marker());
        assert_eq!(backend.native_png_format_name(), "image/png");
        assert!(!backend.check_native_png_format_before_read());
        assert!(!backend.prefer_windows_multi_format_png_write());

        let default_gate = CaptureGate::from_config(&AppConfig::default());
        assert!(default_gate.should_skip_capture_with_os_marker(
            Some("KeePassXC"),
            Some("keepassxc"),
            None,
            &[
                "UTF8_STRING".to_owned(),
                LINUX_CONFIDENTIAL_TARGET_NAMES[0].to_owned(),
            ],
            backend.has_confidential_marker(),
        ));

        let mut opted_out_cfg = AppConfig::default();
        opted_out_cfg.portable.ignore_confidential_clipboard = false;
        let opted_out_gate = CaptureGate::from_config(&opted_out_cfg);
        assert!(!opted_out_gate.should_skip_capture_with_os_marker(
            Some("KeePassXC"),
            Some("keepassxc"),
            None,
            &[
                "UTF8_STRING".to_owned(),
                LINUX_CONFIDENTIAL_TARGET_NAMES[0].to_owned(),
            ],
            backend.has_confidential_marker(),
        ));

        let gate = default_gate;
        for &mime in LINUX_CONFIDENTIAL_TARGET_NAMES {
            let formats = vec!["UTF8_STRING".to_owned(), mime.to_owned()];
            assert!(
                gate.should_skip_capture_with_os_marker(
                    Some("KeePassXC"),
                    Some("keepassxc"),
                    None,
                    &formats,
                    backend.has_confidential_marker(),
                ),
                "expected confidential X11 target `{mime}` to be blocked by CaptureGate"
            );
        }

        let normal_formats = vec!["UTF8_STRING".to_owned(), "text/plain".to_owned()];
        assert!(!gate.should_skip_capture_with_os_marker(
            Some("Alacritty"),
            Some("alacritty"),
            None,
            &normal_formats,
            backend.has_confidential_marker(),
        ));
    }
}
