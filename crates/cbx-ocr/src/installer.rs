//! OCR plugin installation lifecycle, bounded ZIP extraction, and Ed25519 manifest updates.

use cbx_domain::{InstalledOcrPlugin, OcrPluginManifest, OcrPluginProtocol};
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "network")]
use std::time::Duration;

use cbx_domain::{OcrError, OsKind};
#[cfg(feature = "network")]
use ureq::{Agent, Error as UreqError};
use zip::ZipArchive;

use crate::archive_gate::{normalized_archive_relative_components, verify_and_extract_7z_archive};
#[cfg(any(feature = "network", test))]
use crate::catalog::resolve_rapidocr_download_sources;
#[cfg(test)]
use crate::catalog::verify_downloaded_rapidocr_archive;
pub use crate::catalog::{
    DEFAULT_OCR_MANIFEST_PUBLIC_KEY_HEX, canonical_ocr_plugin_signing_bytes,
    verify_ocr_manifest_ed25519_hex,
};
use crate::catalog::{
    MAX_PLUGIN_MANIFEST_BYTES, RAPIDOCR_PLUGIN_ID, RAPIDOCR_RELEASE_VERSION, find_file_recursive,
    is_7z_archive, plugin_backup_dir, read_file_with_limit, replace_plugin_dir_atomically,
    validate_plugin_id, verify_file_sha256,
};
#[cfg(feature = "network")]
use crate::catalog::{
    build_http_agent, is_zip_archive, parse_and_verify_manifest_asset,
    resolve_rapidocr_manifest_override, stream_download_to_file, validate_https_url,
    validate_sha256_hex, verify_archive_magic_or_remove,
};
use crate::plugin::{ChildCommandConfigurator, JsonRpcOcrProvider, validate_plugin_executable};

const MAX_ZIP_ENTRIES: usize = 2048;
const MAX_ZIP_TOTAL_UNCOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
const EXECUTABLE_SHA256_FILE: &str = "executable.sha256";
const RAPIDOCR_EXECUTABLE_CANDIDATES: &[&str] = &["RapidOCR-json.exe", "RapidOCR-json"];

static TEMP_NAME_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_temp_suffix() -> String {
    let seq = TEMP_NAME_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}_{seq}", std::process::id())
}

#[cfg(feature = "network")]
struct TempFileGuard {
    path: PathBuf,
}

#[cfg(feature = "network")]
impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(feature = "network")]
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct TempDirGuard {
    path: PathBuf,
    armed: bool,
}

impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[cfg(feature = "network")]
struct ManifestVerifyPolicy<'a> {
    verifying_key_hex: Option<&'a str>,
    require_signature: bool,
    enforce_https_asset: bool,
}

/// Returns whether automatic one-click RapidOCR download is supported for `(os, manifest_url)`.
///
/// Windows ships official pinned mirrors out of the box, while macOS and Linux require a
/// non-empty `CLIPBOARDX_RAPIDOCR_MANIFEST_URL` override.
pub fn supports_automatic_rapidocr_download_for(os: OsKind, manifest_url: Option<&str>) -> bool {
    os.is_windows() || manifest_url.is_some_and(|url| !url.trim().is_empty())
}

/// Returns whether automatic one-click RapidOCR download is supported in the active runtime environment.
pub fn supports_automatic_rapidocr_download() -> bool {
    let manifest_url = std::env::var("CLIPBOARDX_RAPIDOCR_MANIFEST_URL").ok();
    supports_automatic_rapidocr_download_for(OsKind::from_std_env(), manifest_url.as_deref())
}

/// Verifies that an installed OCR plugin's executable stays confined inside `install_dir`,
/// is non-empty, and matches the SHA-256 baseline recorded at installation time in
/// `executable.sha256`.
pub fn verify_installed_plugin_integrity(plugin: &InstalledOcrPlugin) -> Result<String, OcrError> {
    let exe_path = validate_plugin_executable(&plugin.install_dir, &plugin.manifest.executable)?;
    let meta = fs::metadata(&exe_path).map_err(|err| {
        OcrError::plugin_invalid(format!("plugin executable missing or unreadable: {err}"))
    })?;
    if meta.len() == 0 {
        return Err(OcrError::plugin_invalid(
            "plugin executable is empty".to_owned(),
        ));
    }
    let baseline_path = plugin.install_dir.join(EXECUTABLE_SHA256_FILE);
    let baseline_raw = fs::read_to_string(&baseline_path).map_err(|err| {
        OcrError::plugin_invalid(format!(
            "installed plugin integrity baseline ({EXECUTABLE_SHA256_FILE}) missing or unreadable: {err}"
        ))
    })?;
    let expected = baseline_raw.trim();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(OcrError::plugin_invalid(format!(
            "installed plugin integrity baseline ({EXECUTABLE_SHA256_FILE}) is malformed"
        )));
    }
    verify_file_sha256(&exe_path, expected)?;
    Ok(expected.to_ascii_lowercase())
}

fn record_installed_executable_sha256(
    install_dir: &Path,
    executable: &str,
) -> Result<String, OcrError> {
    let exe_path = validate_plugin_executable(install_dir, executable)?;
    let meta = fs::metadata(&exe_path).map_err(|err| {
        OcrError::plugin_invalid(format!("installed plugin executable not found: {err}"))
    })?;
    if meta.len() == 0 {
        return Err(OcrError::plugin_invalid(
            "installed plugin executable is empty".to_owned(),
        ));
    }
    let digest = crate::catalog::compute_file_sha256_hex(&exe_path)?;
    fs::write(
        install_dir.join(EXECUTABLE_SHA256_FILE),
        format!("{digest}\n"),
    )
    .map_err(|err| {
        OcrError::plugin_invalid(format!(
            "write plugin integrity baseline ({EXECUTABLE_SHA256_FILE}) failed: {err}"
        ))
    })?;
    Ok(digest)
}

/// Audits an extracted plugin directory tree (e.g. from `.7z` extraction) against symbolic links,
/// entry-count floods, and total uncompressed byte ceilings.
pub(crate) fn audit_extracted_plugin_tree(
    root: &Path,
    max_entries: usize,
    max_total_bytes: u64,
) -> Result<(), OcrError> {
    let mut stack = vec![root.to_path_buf()];
    let mut entries = 0usize;
    let mut total_bytes = 0u64;

    while let Some(dir) = stack.pop() {
        for entry_res in fs::read_dir(&dir)
            .map_err(|err| OcrError::plugin_invalid(format!("audit extracted dir failed: {err}")))?
        {
            let entry = entry_res.map_err(|err| {
                OcrError::plugin_invalid(format!("audit extracted entry failed: {err}"))
            })?;
            entries = entries.saturating_add(1);
            if entries > max_entries {
                return Err(OcrError::plugin_invalid(format!(
                    "plugin archive exceeds maximum entry limit ({max_entries})"
                )));
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|err| {
                OcrError::plugin_invalid(format!("inspect extracted entry failed: {err}"))
            })?;
            if meta.file_type().is_symlink() {
                return Err(OcrError::plugin_invalid(
                    "symbolic links are forbidden inside OCR plugin archives".to_owned(),
                ));
            }
            if meta.is_dir() {
                stack.push(path);
            } else {
                total_bytes = total_bytes.saturating_add(meta.len());
                if total_bytes > max_total_bytes {
                    return Err(OcrError::plugin_invalid(format!(
                        "plugin archive exceeds maximum extracted size ({max_total_bytes} bytes)"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn find_rapidocr_executable(root: &Path) -> Option<(PathBuf, String)> {
    for candidate in RAPIDOCR_EXECUTABLE_CANDIDATES {
        if let Some(path) = find_file_recursive(root, candidate, 3)
            && let Some(file_name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned)
        {
            return Some((path, file_name));
        }
    }
    None
}

/// Manages local ZIP/7z import, Ed25519-verified HTTPS plugin downloads,
/// streaming SHA-256 verification, hot loading, and clean uninstallation.
#[derive(Clone)]
pub struct OcrPluginManager {
    plugins_dir: PathBuf,
    command_configurator: Option<ChildCommandConfigurator>,
    cancellation: crate::OcrCancellation,
    commit: std::sync::Arc<std::sync::Mutex<()>>,
}

impl fmt::Debug for OcrPluginManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcrPluginManager")
            .field("plugins_dir", &self.plugins_dir)
            .field(
                "has_command_configurator",
                &self.command_configurator.is_some(),
            )
            .finish()
    }
}

impl OcrPluginManager {
    pub fn new(plugins_dir: PathBuf) -> Self {
        Self {
            plugins_dir,
            command_configurator: None,
            cancellation: crate::OcrCancellation::default(),
            commit: std::sync::Arc::new(std::sync::Mutex::new(())),
        }
    }

    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    fn commit_install(&self, staged: &Path, target: &Path) -> Result<(), OcrError> {
        let _guard = self
            .commit
            .lock()
            .map_err(|_| OcrError::plugin_invalid("OCR install commit unavailable".to_owned()))?;
        self.cancellation.check()?;
        replace_plugin_dir_atomically(staged, target)
    }

    /// Attaches an optional child command configurator propagated to spawned helper tools and workers.
    pub fn with_command_configurator(mut self, configurator: ChildCommandConfigurator) -> Self {
        self.command_configurator = Some(configurator);
        self
    }

    pub fn plugins_dir(&self) -> &Path {
        &self.plugins_dir
    }

    /// Scans `<plugins_dir>` and returns all valid installed OCR plugins.
    pub fn list_installed(&self) -> Result<Vec<InstalledOcrPlugin>, OcrError> {
        if !self.plugins_dir.exists() {
            return Ok(Vec::new());
        }

        let entries = fs::read_dir(&self.plugins_dir)
            .map_err(|err| OcrError::plugin_invalid(format!("read plugins dir failed: {err}")))?;

        let mut list = Vec::new();
        for entry in entries.flatten() {
            let dir = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let manifest_path = dir.join("plugin.json");
            if !manifest_path.exists() {
                continue;
            }
            if let Ok(raw) = read_file_with_limit(&manifest_path, MAX_PLUGIN_MANIFEST_BYTES)
                && let Ok(manifest) = serde_json::from_slice::<OcrPluginManifest>(&raw)
                && validate_plugin_id(&manifest.id).is_ok()
                && validate_plugin_executable(&dir, &manifest.executable).is_ok()
            {
                let installed = InstalledOcrPlugin {
                    manifest,
                    install_dir: dir,
                };
                let target = self.plugins_dir.join(&installed.manifest.id);
                let backup = plugin_backup_dir(&target);
                if installed.install_dir == target
                    || (installed.install_dir == backup
                        && fs::symlink_metadata(target)
                            .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
                        && verify_installed_plugin_integrity(&installed).is_ok())
                {
                    list.push(installed);
                }
            }
        }
        list.sort_by(|a, b| a.manifest.name.cmp(&b.manifest.name));
        Ok(list)
    }

    /// Verifies an installed plugin's executable confinement and SHA-256 baseline integrity.
    pub fn verify_installed_plugin_integrity(&self, plugin_id: &str) -> Result<String, OcrError> {
        let installed = self
            .list_installed()?
            .into_iter()
            .find(|p| p.manifest.id == plugin_id)
            .ok_or_else(|| {
                OcrError::unavailable(format!("OCR plugin not installed: {plugin_id}"))
            })?;
        verify_installed_plugin_integrity(&installed)
    }

    /// Instantiates a JSON-RPC worker provider for an installed plugin ID after verifying its
    /// executable confinement and SHA-256 baseline integrity.
    pub fn load_provider(&self, plugin_id: &str) -> Result<JsonRpcOcrProvider, OcrError> {
        let installed = self
            .list_installed()?
            .into_iter()
            .find(|p| p.manifest.id == plugin_id)
            .ok_or_else(|| {
                OcrError::unavailable(format!("OCR plugin not installed: {plugin_id}"))
            })?;
        let verified_sha256 = verify_installed_plugin_integrity(&installed)?;
        Ok(
            JsonRpcOcrProvider::new(installed.manifest, installed.install_dir)
                .with_expected_executable_sha256(verified_sha256)
                .with_optional_command_configurator(self.command_configurator.clone()),
        )
    }

    /// Installs a plugin from a local `.zip` or `.7z` archive with optional SHA-256 verification.
    pub fn install_from_local_zip(
        &self,
        zip_path: &Path,
        expected_sha256: Option<&str>,
    ) -> Result<InstalledOcrPlugin, OcrError> {
        self.cancellation.check()?;
        if !zip_path.exists() {
            return Err(OcrError::plugin_invalid(format!(
                "plugin archive not found: {}",
                zip_path.display()
            )));
        }

        if let Some(expected) = expected_sha256.filter(|s| !s.trim().is_empty()) {
            verify_file_sha256(zip_path, expected)?;
        }

        if is_7z_archive(zip_path)? {
            return self.extract_rapidocr_7z_archive(zip_path);
        }

        self.extract_verified_zip(zip_path)
    }

    /// Downloads an OCR plugin package over HTTPS, enforces strict SHA-256 checksum
    /// verification before extraction, and installs it under `<plugins_dir>`.
    #[cfg(feature = "network")]
    pub fn install_from_url(
        &self,
        url: &str,
        expected_sha256: &str,
    ) -> Result<InstalledOcrPlugin, OcrError> {
        self.install_from_url_with_progress(url, expected_sha256, |_, _, _| {})
    }

    /// Downloads an OCR plugin package over HTTPS while reporting streaming progress
    /// `(downloaded_bytes, total_bytes, stage)` before verifying SHA-256 and extracting.
    #[cfg(feature = "network")]
    pub fn install_from_url_with_progress(
        &self,
        url: &str,
        expected_sha256: &str,
        on_progress: impl FnMut(u64, Option<u64>, &'static str),
    ) -> Result<InstalledOcrPlugin, OcrError> {
        let trimmed_url = validate_https_url(url, "remote OCR plugin download")?;
        let agent = build_http_agent(
            Duration::from_secs(15),
            Duration::from_secs(120),
            None,
            true,
        );
        self.install_from_agent_url(&agent, trimmed_url, expected_sha256, None, on_progress)
    }

    #[cfg(feature = "network")]
    fn install_from_agent_url(
        &self,
        agent: &Agent,
        url: &str,
        expected_sha256: &str,
        expected_plugin_id: Option<&str>,
        mut on_progress: impl FnMut(u64, Option<u64>, &'static str),
    ) -> Result<InstalledOcrPlugin, OcrError> {
        self.cancellation.check()?;
        let expected = validate_sha256_hex(expected_sha256)?;

        fs::create_dir_all(&self.plugins_dir)
            .map_err(|err| OcrError::plugin_invalid(format!("create plugins dir failed: {err}")))?;

        let tmp_zip = TempFileGuard::new(
            self.plugins_dir
                .join(format!(".download_{}.zip.tmp", next_temp_suffix())),
        );

        on_progress(0, None, "connecting");

        let downloaded = stream_download_to_file(
            agent,
            url,
            tmp_zip.path(),
            expected,
            &mut on_progress,
            &self.cancellation,
        )
        .map_err(OcrError::plugin_invalid)?;

        on_progress(downloaded, Some(downloaded), "verifying");
        if !is_zip_archive(tmp_zip.path())? {
            return Err(OcrError::plugin_invalid(
                "downloaded plugin package is not a valid ZIP archive".to_owned(),
            ));
        }

        on_progress(downloaded, Some(downloaded), "extracting");
        self.extract_verified_zip_for_plugin(tmp_zip.path(), expected_plugin_id)
    }

    /// Downloads and installs a remote OCR plugin catalog after verifying its Ed25519 signature.
    #[cfg(feature = "network")]
    pub fn install_from_signed_manifest_url_with_progress(
        &self,
        manifest_url: &str,
        public_key_hex: &str,
        on_progress: impl FnMut(u64, Option<u64>, &'static str),
    ) -> Result<InstalledOcrPlugin, OcrError> {
        let trimmed_url = validate_https_url(manifest_url, "signed OCR plugin manifest")?;
        let agent = build_http_agent(Duration::from_secs(10), Duration::from_secs(20), None, true);
        let download_agent = build_http_agent(
            Duration::from_secs(15),
            Duration::from_secs(120),
            None,
            true,
        );
        self.install_from_manifest_with_agents(
            &agent,
            &download_agent,
            trimmed_url,
            ManifestVerifyPolicy {
                verifying_key_hex: Some(public_key_hex),
                require_signature: true,
                enforce_https_asset: true,
            },
            on_progress,
        )
    }

    /// Downloads and installs the official upstream `RapidOCR-json` offline engine,
    /// falling back across pinned mirror URLs, verifying SHA-256 and archive format before
    /// extracting and generating `plugin.json`.
    #[cfg(feature = "network")]
    pub fn install_official_rapidocr_with_progress(
        &self,
        mut on_progress: impl FnMut(u64, Option<u64>, &'static str),
    ) -> Result<InstalledOcrPlugin, OcrError> {
        self.cancellation.check()?;
        let env_manifest_url = std::env::var("CLIPBOARDX_RAPIDOCR_MANIFEST_URL").ok();
        let (allow_custom_pub_key, env_custom_pub_key): (bool, Option<String>) = {
            #[cfg(test)]
            {
                (true, std::env::var("CLIPBOARDX_RAPIDOCR_PUBLIC_KEY").ok())
            }
            #[cfg(not(test))]
            {
                (false, None)
            }
        };
        if let Some((manifest_url, verifying_key)) = resolve_rapidocr_manifest_override(
            env_manifest_url.as_deref(),
            allow_custom_pub_key,
            env_custom_pub_key.as_deref(),
        ) {
            let trimmed_url =
                validate_https_url(&manifest_url, "CLIPBOARDX_RAPIDOCR_MANIFEST_URL")?;
            let manifest_agent =
                build_http_agent(Duration::from_secs(10), Duration::from_secs(20), None, true);
            let download_agent = build_http_agent(
                Duration::from_secs(15),
                Duration::from_secs(120),
                None,
                true,
            );
            return self.install_from_manifest_with_agents(
                &manifest_agent,
                &download_agent,
                trimmed_url,
                ManifestVerifyPolicy {
                    verifying_key_hex: Some(&verifying_key),
                    require_signature: true,
                    enforce_https_asset: true,
                },
                on_progress,
            );
        }

        if !OsKind::from_std_env().is_windows() {
            return Err(OcrError::plugin_invalid(
                "automatic RapidOCR-json download is currently provided for Windows; use local archive import on this OS".to_owned(),
            ));
        }

        let (custom_url, custom_sha256): (Option<String>, Option<String>) = {
            #[cfg(test)]
            {
                (
                    std::env::var("CLIPBOARDX_RAPIDOCR_URL").ok(),
                    std::env::var("CLIPBOARDX_RAPIDOCR_SHA256").ok(),
                )
            }
            #[cfg(not(test))]
            {
                (None, None)
            }
        };
        let candidate_sources =
            resolve_rapidocr_download_sources(custom_url.as_deref(), custom_sha256.as_deref())?;

        fs::create_dir_all(&self.plugins_dir)
            .map_err(|err| OcrError::plugin_invalid(format!("create plugins dir failed: {err}")))?;

        let tmp_archive = TempFileGuard::new(
            self.plugins_dir
                .join(format!(".rapidocr_download_{}.tmp", next_temp_suffix())),
        );

        let agent = build_http_agent(
            Duration::from_secs(15),
            Duration::from_secs(300),
            Some("ClipboardX-OCR-Installer/0.1"),
            true,
        );

        let mut last_err = String::new();
        let mut downloaded_ok = false;

        for source in &candidate_sources {
            self.cancellation.check()?;
            on_progress(0, None, "connecting");
            match stream_download_to_file(
                &agent,
                &source.url,
                tmp_archive.path(),
                &source.expected_sha256,
                &mut on_progress,
                &self.cancellation,
            ) {
                Ok(total) => {
                    on_progress(total, Some(total), "verifying");
                    match verify_archive_magic_or_remove(tmp_archive.path()) {
                        Ok(()) => {
                            downloaded_ok = true;
                            break;
                        }
                        Err(err) => {
                            last_err = format!("{} ({err})", source.url);
                        }
                    }
                }
                Err(err) => {
                    let _ = fs::remove_file(tmp_archive.path());
                    last_err = err;
                }
            }
        }

        if !downloaded_ok {
            return Err(OcrError::plugin_invalid(format!(
                "RapidOCR download failed across all mirrors ({last_err}); you can also import a local .7z/.zip package below"
            )));
        }

        on_progress(1, Some(1), "extracting");
        tracing::info!(
            plugin_id = RAPIDOCR_PLUGIN_ID,
            "extracting verified RapidOCR archive"
        );
        if is_7z_archive(tmp_archive.path())? {
            self.extract_rapidocr_7z_archive(tmp_archive.path())
        } else {
            self.extract_verified_zip(tmp_archive.path())
        }
    }

    #[cfg(feature = "network")]
    fn install_from_manifest_with_agents(
        &self,
        manifest_agent: &Agent,
        download_agent: &Agent,
        manifest_url: &str,
        policy: ManifestVerifyPolicy<'_>,
        mut on_progress: impl FnMut(u64, Option<u64>, &'static str),
    ) -> Result<InstalledOcrPlugin, OcrError> {
        on_progress(0, None, "connecting");

        let mut resp = manifest_agent
            .get(manifest_url)
            .call()
            .map_err(|err| match err {
                UreqError::StatusCode(code) => {
                    OcrError::plugin_invalid(format!("rapidocr manifest unavailable (HTTP {code})"))
                }
                other => {
                    OcrError::plugin_invalid(format!("rapidocr manifest request failed: {other}"))
                }
            })?;

        if let Some(len) = resp.body().content_length()
            && len > MAX_PLUGIN_MANIFEST_BYTES
        {
            return Err(OcrError::plugin_invalid(format!(
                "rapidocr manifest exceeds size limit ({len} > {MAX_PLUGIN_MANIFEST_BYTES} bytes)"
            )));
        }

        let mut raw = Vec::new();
        resp.body_mut()
            .as_reader()
            .take(MAX_PLUGIN_MANIFEST_BYTES.saturating_add(1))
            .read_to_end(&mut raw)
            .map_err(|err| {
                OcrError::plugin_invalid(format!("read rapidocr manifest failed: {err}"))
            })?;
        if raw.len() as u64 > MAX_PLUGIN_MANIFEST_BYTES {
            return Err(OcrError::plugin_invalid(format!(
                "rapidocr manifest exceeds size limit ({MAX_PLUGIN_MANIFEST_BYTES} bytes)"
            )));
        }

        let target_key = cbx_domain::current_release_platform_key()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH));
        let asset = parse_and_verify_manifest_asset(
            &raw,
            &target_key,
            policy.verifying_key_hex,
            policy.require_signature,
            policy.enforce_https_asset,
        )?;

        // The signature covers the manifest's plugin id; the archive's embedded plugin.json.id
        // must match it or a valid signed package could overwrite another plugin's directory.
        self.install_from_agent_url(
            download_agent,
            &asset.url,
            &asset.sha256,
            Some(&asset.plugin_id),
            on_progress,
        )
    }

    fn extract_rapidocr_7z_archive(
        &self,
        archive_path: &Path,
    ) -> Result<InstalledOcrPlugin, OcrError> {
        self.cancellation.check()?;
        fs::create_dir_all(&self.plugins_dir)
            .map_err(|err| OcrError::plugin_invalid(format!("create plugins dir failed: {err}")))?;

        let staging_root = TempDirGuard::new(
            self.plugins_dir
                .join(format!(".staging_7z_{}", next_temp_suffix())),
        );
        if staging_root.path().exists() {
            let _ = fs::remove_dir_all(staging_root.path());
        }
        fs::create_dir_all(staging_root.path())
            .map_err(|err| OcrError::plugin_invalid(format!("create staging dir failed: {err}")))?;

        verify_and_extract_7z_archive(
            archive_path,
            staging_root.path(),
            MAX_ZIP_ENTRIES,
            MAX_ZIP_TOTAL_UNCOMPRESSED_BYTES,
            self.command_configurator.as_ref(),
            &self.cancellation,
        )?;
        audit_extracted_plugin_tree(
            staging_root.path(),
            MAX_ZIP_ENTRIES,
            MAX_ZIP_TOTAL_UNCOMPRESSED_BYTES,
        )?;

        let Some((exe_path, exe_name)) = find_rapidocr_executable(staging_root.path()) else {
            return Err(OcrError::plugin_invalid(
                "extracted archive does not contain RapidOCR-json executable".to_owned(),
            ));
        };
        let Some(package_root) = exe_path.parent().map(Path::to_path_buf) else {
            return Err(OcrError::plugin_invalid(
                "failed to resolve RapidOCR-json directory".to_owned(),
            ));
        };
        let manifest_dest = package_root.join("plugin.json");
        if fs::symlink_metadata(&manifest_dest).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(OcrError::plugin_invalid(
                "symbolic links are forbidden inside OCR plugin archives".to_owned(),
            ));
        }
        #[cfg(unix)]
        if exe_path.is_file() {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&exe_path, fs::Permissions::from_mode(0o755));
        }

        let manifest = OcrPluginManifest {
            id: RAPIDOCR_PLUGIN_ID.to_owned(),
            name: "RapidOCR ONNX".to_owned(),
            version: RAPIDOCR_RELEASE_VERSION.to_owned(),
            description: "PP-OCRv4 offline recognition via RapidOCR-json".to_owned(),
            executable: exe_name,
            args: vec!["--ensureAscii=1".to_owned()],
            languages: vec!["zh".to_owned(), "en".to_owned()],
            protocol: OcrPluginProtocol::RapidOcrJson,
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|err| OcrError::plugin_invalid(format!("serialize plugin.json: {err}")))?;
        fs::write(package_root.join("plugin.json"), manifest_bytes)
            .map_err(|err| OcrError::plugin_invalid(format!("write plugin.json: {err}")))?;
        record_installed_executable_sha256(&package_root, &manifest.executable)?;

        let target_dir = self.plugins_dir.join(RAPIDOCR_PLUGIN_ID);
        self.commit_install(&package_root, &target_dir)?;

        Ok(InstalledOcrPlugin {
            manifest,
            install_dir: target_dir,
        })
    }

    /// Removes an installed plugin directory cleanly.
    pub fn uninstall(&self, plugin_id: &str) -> Result<(), OcrError> {
        let _guard = self
            .commit
            .lock()
            .map_err(|_| OcrError::plugin_invalid("OCR install commit unavailable".to_owned()))?;
        self.cancellation.check()?;
        validate_plugin_id(plugin_id)?;
        let target = self.plugins_dir.join(plugin_id);
        for path in [plugin_backup_dir(&target), target] {
            if let Err(err) = fs::remove_dir_all(path)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Err(OcrError::plugin_invalid(format!(
                    "remove plugin failed: {err}"
                )));
            }
        }
        Ok(())
    }

    fn extract_verified_zip(&self, zip_path: &Path) -> Result<InstalledOcrPlugin, OcrError> {
        self.extract_verified_zip_for_plugin(zip_path, None)
    }

    /// Extracts a verified plugin archive. When `expected_plugin_id` is `Some`, the archive's
    /// root `plugin.json.id` must equal it exactly (used for signed-manifest downloads so a
    /// signed package cannot silently replace a different installed plugin directory).
    fn extract_verified_zip_for_plugin(
        &self,
        zip_path: &Path,
        expected_plugin_id: Option<&str>,
    ) -> Result<InstalledOcrPlugin, OcrError> {
        self.extract_verified_zip_with_limits(
            zip_path,
            expected_plugin_id,
            MAX_PLUGIN_MANIFEST_BYTES,
            MAX_ZIP_ENTRIES,
            MAX_ZIP_TOTAL_UNCOMPRESSED_BYTES,
        )
    }

    fn extract_verified_zip_with_limits(
        &self,
        zip_path: &Path,
        expected_plugin_id: Option<&str>,
        max_manifest_bytes: u64,
        max_entries: usize,
        max_total_bytes: u64,
    ) -> Result<InstalledOcrPlugin, OcrError> {
        self.cancellation.check()?;
        fs::create_dir_all(&self.plugins_dir)
            .map_err(|err| OcrError::plugin_invalid(format!("create plugins dir failed: {err}")))?;

        let file = File::open(zip_path)
            .map_err(|err| OcrError::plugin_invalid(format!("open plugin zip failed: {err}")))?;
        let mut zip = ZipArchive::new(file)
            .map_err(|err| OcrError::plugin_invalid(format!("invalid plugin zip: {err}")))?;

        if zip.len() > max_entries {
            return Err(OcrError::plugin_invalid(format!(
                "plugin archive entry count exceeds limit ({} > {max_entries})",
                zip.len()
            )));
        }

        let manifest: OcrPluginManifest = {
            let mf = zip.by_name("plugin.json").map_err(|_| {
                OcrError::plugin_invalid("plugin package missing root plugin.json".to_owned())
            })?;
            let mut raw = Vec::new();
            mf.take(max_manifest_bytes.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    OcrError::plugin_invalid(format!("read plugin.json failed: {err}"))
                })?;
            if raw.len() as u64 > max_manifest_bytes {
                return Err(OcrError::plugin_invalid(format!(
                    "plugin.json exceeds maximum size ({max_manifest_bytes} bytes)"
                )));
            }
            serde_json::from_slice(&raw)
                .map_err(|err| OcrError::plugin_invalid(format!("invalid plugin.json: {err}")))?
        };

        validate_plugin_id(&manifest.id)?;
        if let Some(expected) = expected_plugin_id
            && manifest.id != expected
        {
            return Err(OcrError::plugin_invalid(format!(
                "plugin archive id `{}` does not match signed manifest plugin id `{expected}`",
                manifest.id
            )));
        }

        let target_dir = self.plugins_dir.join(&manifest.id);
        validate_plugin_executable(&target_dir, &manifest.executable)?;

        let mut staging_dir = TempDirGuard::new(self.plugins_dir.join(format!(
            ".staging_{}_{}",
            manifest.id,
            next_temp_suffix()
        )));
        if staging_dir.path().exists() {
            let _ = fs::remove_dir_all(staging_dir.path());
        }
        fs::create_dir_all(staging_dir.path())
            .map_err(|err| OcrError::plugin_invalid(format!("create staging dir failed: {err}")))?;

        let mut total_extracted = 0u64;
        let mut seen_normalized_paths = HashSet::new();
        for i in 0..zip.len() {
            self.cancellation.check()?;
            let entry = zip
                .by_index(i)
                .map_err(|err| OcrError::plugin_invalid(format!("read zip entry failed: {err}")))?;
            if entry.is_symlink() {
                return Err(OcrError::plugin_invalid(
                    "symbolic links are forbidden in plugin archives".to_owned(),
                ));
            }
            let components = normalized_archive_relative_components(entry.name())?;
            let normalized_key = components.join("/").to_ascii_lowercase();
            if !seen_normalized_paths.insert(normalized_key) {
                return Err(OcrError::plugin_invalid(format!(
                    "duplicate archive entry path in plugin package: {}",
                    entry.name()
                )));
            }
            let mut rel_path = PathBuf::new();
            for component in &components {
                rel_path.push(component);
            }
            let dest = staging_dir.path().join(&rel_path);
            if entry.is_dir() {
                fs::create_dir_all(&dest)
                    .map_err(|err| OcrError::plugin_invalid(format!("mkdir failed: {err}")))?;
            } else {
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|err| OcrError::plugin_invalid(format!("mkdir failed: {err}")))?;
                }
                let unix_mode = entry.unix_mode();
                let mut out = File::create(&dest).map_err(|err| {
                    OcrError::plugin_invalid(format!("create file failed: {err}"))
                })?;
                let remaining = max_total_bytes.saturating_sub(total_extracted);
                let mut limited = self
                    .cancellation
                    .reader(entry.take(remaining.saturating_add(1)));
                let written = io::copy(&mut limited, &mut out).map_err(|err| {
                    OcrError::plugin_invalid(format!("extract file failed: {err}"))
                })?;
                total_extracted = total_extracted.saturating_add(written);
                if total_extracted > max_total_bytes {
                    drop(out);
                    return Err(OcrError::plugin_invalid(format!(
                        "plugin archive uncompressed size exceeds limit ({max_total_bytes} bytes)"
                    )));
                }
                drop(out);
                #[cfg(unix)]
                if let Some(mode) = unix_mode {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(mode & 0o777));
                }
                #[cfg(not(unix))]
                let _ = unix_mode;
            }
        }

        let staged_exe = validate_plugin_executable(staging_dir.path(), &manifest.executable)?;
        #[cfg(unix)]
        if staged_exe.is_file() {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&staged_exe, fs::Permissions::from_mode(0o755));
        }
        #[cfg(not(unix))]
        let _ = staged_exe;
        record_installed_executable_sha256(staging_dir.path(), &manifest.executable)?;

        self.commit_install(staging_dir.path(), &target_dir)?;
        staging_dir.disarm();

        Ok(InstalledOcrPlugin {
            manifest,
            install_dir: target_dir,
        })
    }
}

#[cfg(test)]
#[path = "installer_tests.rs"]
mod tests;
