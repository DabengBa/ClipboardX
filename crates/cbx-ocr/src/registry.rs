//! Process-wide cached OCR availability registry preventing per-frame disk scans and
//! repeated executable SHA-256 hashing on the UI thread while preserving fail-closed
//! integrity checks whenever configuration or installed plugins change.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use cbx_domain::OcrProvider;

use crate::OcrCancellation;
use crate::installer::{OcrPluginManager, verify_installed_plugin_integrity};
use crate::plugin::{ChildCommandConfigurator, JsonRpcOcrProvider};
use cbx_domain::InstalledOcrPlugin;

struct RegistryState {
    active_plugin: Option<String>,
    verified_plugin: Option<InstalledOcrPlugin>,
    stale: bool,
}

/// Thread-safe OCR availability and integrity cache shared across UI rendering,
/// clipboard capture gating, and background OCR workers.
///
/// Stores only verified metadata (never a long-lived child process) so lazy OCR workers
/// can still drop and reclaim external subprocesses after idle timeouts while UI frames
/// query availability via a single lock-free `AtomicBool` load.
pub struct OcrRuntimeRegistry {
    plugins_dir: PathBuf,
    native_fallback: Arc<dyn OcrProvider>,
    command_configurator: Option<ChildCommandConfigurator>,
    available_fast: AtomicBool,
    generation: AtomicU64,
    verify_count: AtomicU64,
    state: RwLock<RegistryState>,
}

impl OcrRuntimeRegistry {
    /// Creates a registry initialized against `initial_active_plugin`.
    ///
    /// When `initial_active_plugin` is empty or `None`, performs zero disk I/O and reflects
    /// `native_fallback.is_available()` immediately.
    pub fn new(
        plugins_dir: PathBuf,
        native_fallback: Arc<dyn OcrProvider>,
        command_configurator: Option<ChildCommandConfigurator>,
        initial_active_plugin: Option<&str>,
    ) -> Self {
        let normalized = normalize_plugin_id(initial_active_plugin);
        // Plugin refresh probes the native provider only if verification fails.
        let native_available = normalized.is_none() && native_fallback.is_available();
        let registry = Self {
            plugins_dir,
            native_fallback,
            command_configurator,
            available_fast: AtomicBool::new(native_available),
            generation: AtomicU64::new(1),
            verify_count: AtomicU64::new(0),
            state: RwLock::new(RegistryState {
                active_plugin: None,
                verified_plugin: None,
                stale: normalized.is_some(),
            }),
        };
        if let Some(id) = normalized.as_deref() {
            registry.refresh(Some(id));
        }
        registry
    }

    /// Returns `true` if either the verified active plugin or OS-native OCR is available.
    ///
    /// Strictly lock-free (`O(1)` atomic load) with zero filesystem I/O or SHA-256 hashing,
    /// safe to call on every UI render frame and every clipboard event.
    pub fn is_available_fast(&self) -> bool {
        self.available_fast.load(Ordering::Acquire)
    }

    /// Returns the monotonic cache generation bumped whenever plugin state is invalidated
    /// or refreshed, allowing background workers to drop stale warm subprocesses.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Returns how many times on-disk plugin integrity verification has run in this registry.
    pub fn verify_count(&self) -> u64 {
        self.verify_count.load(Ordering::Acquire)
    }

    /// Returns the managed plugins directory.
    pub fn plugins_dir(&self) -> &Path {
        &self.plugins_dir
    }

    /// Marks the cached plugin metadata stale and bumps the generation counter before a
    /// plugin directory is reinstalled or removed.
    pub fn invalidate(&self) {
        let native_available = self.native_fallback.is_available();
        if let Ok(mut guard) = self.state.write() {
            guard.verified_plugin = None;
            guard.stale = true;
            self.available_fast
                .store(native_available, Ordering::Release);
        } else {
            self.available_fast
                .store(native_available, Ordering::Release);
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Re-verifies `active_plugin` on disk (if configured) and atomically updates the cached
    /// availability snapshot without holding locks during SHA-256 hashing.
    pub fn refresh(&self, active_plugin: Option<&str>) -> bool {
        let normalized = normalize_plugin_id(active_plugin);
        let verified = match normalized.as_deref() {
            Some(plugin_id) => {
                self.verify_count.fetch_add(1, Ordering::AcqRel);
                load_verified_plugin(&self.plugins_dir, plugin_id)
            }
            None => None,
        };
        let available = verified.is_some() || self.native_fallback.is_available();
        if let Ok(mut guard) = self.state.write() {
            guard.active_plugin = normalized;
            guard.verified_plugin = verified;
            guard.stale = false;
            self.available_fast.store(available, Ordering::Release);
        } else {
            self.available_fast.store(available, Ordering::Release);
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        available
    }

    /// Builds a fresh [`OcrProvider`] for background worker execution using cached verified
    /// plugin metadata when `active_plugin` matches the current clean snapshot, refreshing
    /// on disk only on cache miss or explicit invalidation.
    pub fn resolve_provider_for_worker(
        &self,
        active_plugin: Option<&str>,
        cancellation: OcrCancellation,
    ) -> Arc<dyn OcrProvider> {
        let normalized = normalize_plugin_id(active_plugin);
        if let Ok(guard) = self.state.read()
            && !guard.stale
            && guard.active_plugin == normalized
        {
            return self.build_provider_from_verified(guard.verified_plugin.as_ref(), cancellation);
        }

        self.refresh(normalized.as_deref());
        if let Ok(guard) = self.state.read()
            && guard.active_plugin == normalized
        {
            return self.build_provider_from_verified(guard.verified_plugin.as_ref(), cancellation);
        }
        Arc::clone(&self.native_fallback)
    }

    fn build_provider_from_verified(
        &self,
        verified: Option<&InstalledOcrPlugin>,
        cancellation: OcrCancellation,
    ) -> Arc<dyn OcrProvider> {
        let Some(plugin) = verified else {
            return Arc::clone(&self.native_fallback);
        };
        let Ok(verified_sha256) = verify_installed_plugin_integrity(plugin) else {
            return Arc::clone(&self.native_fallback);
        };
        let mut provider =
            JsonRpcOcrProvider::new(plugin.manifest.clone(), plugin.install_dir.clone())
                .with_cancellation(cancellation)
                .with_expected_executable_sha256(verified_sha256);
        if let Some(configurator) = self.command_configurator.as_ref() {
            provider = provider.with_command_configurator(Arc::clone(configurator));
        }
        Arc::new(provider)
    }
}

fn normalize_plugin_id(active_plugin: Option<&str>) -> Option<String> {
    active_plugin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn load_verified_plugin(plugins_dir: &Path, plugin_id: &str) -> Option<InstalledOcrPlugin> {
    let mgr = OcrPluginManager::new(plugins_dir.to_path_buf());
    let installed = mgr.list_installed().ok()?;
    let plugin = installed
        .into_iter()
        .find(|item| item.manifest.id == plugin_id)?;
    verify_installed_plugin_integrity(&plugin).ok()?;
    Some(plugin)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::AtomicU64;

    use cbx_domain::{OcrError, OcrOutput};

    use super::*;
    use crate::catalog::compute_file_sha256_hex;
    use cbx_domain::{OcrPluginManifest, OcrPluginProtocol};

    static REGISTRY_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct StubNativeProvider {
        probes: AtomicU64,
        available: bool,
    }

    impl OcrProvider for StubNativeProvider {
        fn id(&self) -> &str {
            if self.available {
                "native.stub"
            } else {
                "native.unavailable"
            }
        }

        fn display_name(&self) -> &str {
            "Stub Native OCR"
        }

        fn is_available(&self) -> bool {
            self.probes.fetch_add(1, Ordering::Relaxed);
            self.available
        }

        fn recognize_png(&self, _: &[u8], _: Option<&str>) -> Result<OcrOutput, OcrError> {
            Err(OcrError::unavailable("stub".to_owned()))
        }
    }

    fn write_valid_plugin(root: &Path, id: &str, exe_bytes: &[u8]) {
        let plugin_dir = root.join(id);
        assert!(fs::create_dir_all(&plugin_dir).is_ok());
        let manifest = OcrPluginManifest {
            id: id.to_owned(),
            name: format!("Plugin {id}"),
            version: "1.0.0".to_owned(),
            description: "Test plugin".to_owned(),
            executable: "runner.bin".to_owned(),
            args: Vec::new(),
            languages: vec!["en".to_owned()],
            protocol: OcrPluginProtocol::JsonRpc,
        };
        let bytes = serde_json::to_vec(&manifest).unwrap_or_default();
        assert!(fs::write(plugin_dir.join("plugin.json"), bytes).is_ok());
        let exe_path = plugin_dir.join("runner.bin");
        assert!(fs::write(&exe_path, exe_bytes).is_ok());
        let sha = compute_file_sha256_hex(&exe_path).unwrap_or_default();
        assert!(fs::write(plugin_dir.join("executable.sha256"), format!("{sha}\n")).is_ok());
    }

    #[test]
    fn counterexample_fast_availability_never_rehashes_plugin_binary() {
        let seq = REGISTRY_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("cbx_ocr_registry_ce_{}_{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        write_valid_plugin(&root, "demo.ocr", b"valid-binary-bytes");

        let fallback = Arc::new(StubNativeProvider {
            probes: AtomicU64::new(0),
            available: false,
        });
        let registry =
            OcrRuntimeRegistry::new(root.clone(), fallback.clone(), None, Some("demo.ocr"));
        assert_eq!(fallback.probes.load(Ordering::Relaxed), 0);
        assert!(registry.is_available_fast());
        assert_eq!(registry.verify_count(), 1);

        for _ in 0..200 {
            assert!(registry.is_available_fast());
        }
        for _ in 0..20 {
            let provider =
                registry.resolve_provider_for_worker(Some("demo.ocr"), OcrCancellation::default());
            assert_eq!(provider.id(), "demo.ocr");
        }
        assert_eq!(
            registry.verify_count(),
            1,
            "repeated UI availability checks and cached worker lookups must perform zero re-hashing"
        );

        // Tampering on disk is caught immediately on explicit refresh (fail-closed).
        assert!(fs::write(root.join("demo.ocr").join("runner.bin"), b"tampered").is_ok());
        let gen_before = registry.generation();
        assert!(!registry.refresh(Some("demo.ocr")));
        assert_eq!(fallback.probes.load(Ordering::Relaxed), 1);
        assert!(!registry.is_available_fast());
        assert_eq!(registry.verify_count(), 2);
        assert!(registry.generation() > gen_before);
        let downgraded =
            registry.resolve_provider_for_worker(Some("demo.ocr"), OcrCancellation::default());
        assert_eq!(downgraded.id(), "native.unavailable");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn property_registry_availability_matches_resolved_provider_across_transitions() {
        let seq = REGISTRY_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "cbx_ocr_registry_prop_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        write_valid_plugin(&root, "valid.ocr", b"ok-bin");
        write_valid_plugin(&root, "tampered.ocr", b"orig-bin");
        assert!(fs::write(root.join("tampered.ocr").join("runner.bin"), b"corrupt-bin").is_ok());

        for native_available in [false, true] {
            let fallback: Arc<dyn OcrProvider> = Arc::new(StubNativeProvider {
                probes: AtomicU64::new(0),
                available: native_available,
            });
            let registry = OcrRuntimeRegistry::new(root.clone(), fallback, None, None);
            assert_eq!(registry.verify_count(), 0);
            assert_eq!(registry.is_available_fast(), native_available);

            for candidate in [
                None,
                Some(""),
                Some("missing.ocr"),
                Some("valid.ocr"),
                Some("tampered.ocr"),
                Some("  valid.ocr  "),
                None,
            ] {
                let refreshed = registry.refresh(candidate);
                let provider =
                    registry.resolve_provider_for_worker(candidate, OcrCancellation::default());
                assert_eq!(refreshed, provider.is_available());
                assert_eq!(registry.is_available_fast(), provider.is_available());
            }

            registry.invalidate();
            assert_eq!(registry.is_available_fast(), native_available);
        }

        let _ = fs::remove_dir_all(&root);
    }
}
