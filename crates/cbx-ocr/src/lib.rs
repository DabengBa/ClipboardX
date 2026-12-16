#![forbid(unsafe_code)]

//! Pure-safe pluggable OCR subsystem for ClipboardX.
//!
//! Manages verified external JSON-RPC / RapidOCR worker plugins with warm subprocess pooling,
//! idle reclamation, bounded stdio parsing, and seamless fallback to the injected OS-native
//! [`OcrProvider`] without platform-conditional branches.

mod catalog;
pub mod installer;
pub mod plugin;

use std::path::Path;
use std::sync::Arc;

use cbx_model::{OcrError, OcrOutput, OcrProvider};

pub use catalog::compute_file_sha256_hex;
pub use installer::{
    DEFAULT_OCR_MANIFEST_PUBLIC_KEY_HEX, InstalledOcrPlugin, OcrPluginManager,
    canonical_ocr_plugin_signing_bytes, supports_automatic_rapidocr_download,
    supports_automatic_rapidocr_download_for, verify_installed_plugin_integrity,
    verify_ocr_manifest_ed25519_hex,
};
pub use plugin::{
    ChildCommandConfigurator, ChildCommandHook, JsonRpcOcrProvider, OcrPluginManifest,
    OcrPluginProtocol, cleanup_stale_ocr_temp_pngs, cleanup_stale_ocr_temp_pngs_in,
    validate_plugin_executable,
};

/// Fallback no-op native OCR provider on platforms without built-in OS OCR APIs,
/// guiding users toward downloadable JSON-RPC plugins in Settings.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableNativeOcrProvider;

impl OcrProvider for UnavailableNativeOcrProvider {
    fn id(&self) -> &str {
        "native.unavailable"
    }

    fn display_name(&self) -> &str {
        "Native OS OCR Unavailable (Install Plugin)"
    }

    fn is_available(&self) -> bool {
        false
    }

    fn recognize_png(&self, _: &[u8], _: Option<&str>) -> Result<OcrOutput, OcrError> {
        Err(OcrError::Unavailable(
            "no built-in OS OCR on this platform; install an OCR plugin in Settings".to_owned(),
        ))
    }
}

/// Resolves the active [`OcrProvider`] according to user settings, preferring `active_plugin`
/// when installed under `plugins_dir` and falling back to `native_fallback`.
pub fn resolve_active_provider(
    active_plugin: Option<&str>,
    plugins_dir: &Path,
    native_fallback: Arc<dyn OcrProvider>,
) -> Arc<dyn OcrProvider> {
    resolve_active_provider_with_configurator(active_plugin, plugins_dir, native_fallback, None)
}

/// Resolves the active [`OcrProvider`] with an optional background child command configurator
/// attached to any loaded external plugin worker.
pub fn resolve_active_provider_with_configurator(
    active_plugin: Option<&str>,
    plugins_dir: &Path,
    native_fallback: Arc<dyn OcrProvider>,
    command_configurator: Option<ChildCommandConfigurator>,
) -> Arc<dyn OcrProvider> {
    if let Some(id) = active_plugin.map(str::trim).filter(|s| !s.is_empty()) {
        let mut mgr = OcrPluginManager::new(plugins_dir.to_path_buf());
        if let Some(configurator) = command_configurator {
            mgr = mgr.with_command_configurator(configurator);
        }
        if let Ok(provider) = mgr.load_provider(id) {
            return Arc::new(provider);
        }
    }
    native_fallback
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static LIB_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn resolve_active_provider_prefers_valid_plugin_and_falls_back_cleanly() {
        let seq = LIB_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("cbx_ocr_resolve_{}_{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        assert!(fs::create_dir_all(&root).is_ok());

        let fallback: Arc<dyn OcrProvider> = Arc::new(UnavailableNativeOcrProvider);
        assert!(!fallback.is_available());
        assert!(fallback.recognize_png(b"png", None).is_err());

        let resolved_none = resolve_active_provider(None, &root, Arc::clone(&fallback));
        assert_eq!(resolved_none.id(), "native.unavailable");

        let resolved_missing =
            resolve_active_provider(Some("missing.ocr"), &root, Arc::clone(&fallback));
        assert_eq!(resolved_missing.id(), "native.unavailable");

        let plugin_dir = root.join("demo.ocr");
        assert!(fs::create_dir_all(&plugin_dir).is_ok());
        let manifest = OcrPluginManifest {
            id: "demo.ocr".to_owned(),
            name: "Demo OCR".to_owned(),
            version: "1.0.0".to_owned(),
            description: "Demo".to_owned(),
            executable: "runner.bin".to_owned(),
            args: Vec::new(),
            languages: vec!["en".to_owned()],
            protocol: OcrPluginProtocol::JsonRpc,
        };
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap_or_default();
        assert!(fs::write(plugin_dir.join("plugin.json"), manifest_bytes).is_ok());
        assert!(fs::write(plugin_dir.join("runner.bin"), b"bin").is_ok());

        // Without an `executable.sha256` integrity baseline, `load_provider` must fail closed.
        let resolved_unverified =
            resolve_active_provider(Some("demo.ocr"), &root, Arc::clone(&fallback));
        assert_eq!(resolved_unverified.id(), "native.unavailable");

        let sha = compute_file_sha256_hex(&plugin_dir.join("runner.bin")).unwrap_or_default();
        assert!(fs::write(plugin_dir.join("executable.sha256"), format!("{sha}\n")).is_ok());

        let resolved_plugin = resolve_active_provider_with_configurator(
            Some("demo.ocr"),
            &root,
            Arc::clone(&fallback),
            Some(Arc::new(|cmd| {
                cmd.env("CBX_TEST", "1");
            })),
        );
        assert_eq!(resolved_plugin.id(), "demo.ocr");
        assert_eq!(resolved_plugin.display_name(), "Demo OCR");
        assert!(resolved_plugin.is_available());

        // Tampering with the executable after install must fail closed on reload.
        assert!(fs::write(plugin_dir.join("runner.bin"), b"tampered-bin").is_ok());
        let resolved_tampered =
            resolve_active_provider(Some("demo.ocr"), &root, Arc::clone(&fallback));
        assert_eq!(resolved_tampered.id(), "native.unavailable");

        let _ = fs::remove_dir_all(&root);
    }
}
