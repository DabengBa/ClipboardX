//! OCR plugin installation lifecycle, bounded ZIP extraction, and Ed25519 manifest updates.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "network")]
use std::time::Duration;

use cbx_model::{OcrError, OsKind};
#[cfg(feature = "network")]
use ureq::{Agent, Error as UreqError};
use zip::ZipArchive;

pub use crate::catalog::{
    DEFAULT_OCR_MANIFEST_PUBLIC_KEY_HEX, canonical_ocr_plugin_signing_bytes,
    verify_ocr_manifest_ed25519_hex,
};
use crate::catalog::{
    MAX_PLUGIN_MANIFEST_BYTES, RAPIDOCR_PLUGIN_ID, RAPIDOCR_RELEASE_VERSION,
    extract_7z_via_system_tool, find_file_recursive, is_7z_archive, read_file_with_limit,
    validate_plugin_id, verify_file_sha256,
};
#[cfg(feature = "network")]
use crate::catalog::{
    build_http_agent, parse_and_verify_manifest_asset, stream_download_to_file, validate_https_url,
    validate_sha256_hex,
};
#[cfg(any(feature = "network", test))]
use crate::catalog::{resolve_rapidocr_download_sources, verify_downloaded_rapidocr_archive};
use crate::plugin::{
    ChildCommandConfigurator, JsonRpcOcrProvider, OcrPluginManifest, OcrPluginProtocol,
    validate_plugin_executable,
};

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

/// Locally installed OCR plugin metadata resolved from `<plugins_dir>/<id>/plugin.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledOcrPlugin {
    pub manifest: OcrPluginManifest,
    pub install_dir: PathBuf,
}

/// Verifies that an installed OCR plugin's executable stays confined inside `install_dir`,
/// is non-empty, and matches the SHA-256 baseline recorded at installation time in
/// `executable.sha256`.
pub fn verify_installed_plugin_integrity(plugin: &InstalledOcrPlugin) -> Result<String, OcrError> {
    let exe_path = validate_plugin_executable(&plugin.install_dir, &plugin.manifest.executable)?;
    let meta = fs::metadata(&exe_path).map_err(|err| {
        OcrError::PluginInvalid(format!("plugin executable missing or unreadable: {err}"))
    })?;
    if meta.len() == 0 {
        return Err(OcrError::PluginInvalid(
            "plugin executable is empty".to_owned(),
        ));
    }
    let baseline_path = plugin.install_dir.join(EXECUTABLE_SHA256_FILE);
    let baseline_raw = fs::read_to_string(&baseline_path).map_err(|err| {
        OcrError::PluginInvalid(format!(
            "installed plugin integrity baseline ({EXECUTABLE_SHA256_FILE}) missing or unreadable: {err}"
        ))
    })?;
    let expected = baseline_raw.trim();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(OcrError::PluginInvalid(format!(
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
        OcrError::PluginInvalid(format!("installed plugin executable not found: {err}"))
    })?;
    if meta.len() == 0 {
        return Err(OcrError::PluginInvalid(
            "installed plugin executable is empty".to_owned(),
        ));
    }
    let digest = crate::catalog::compute_file_sha256_hex(&exe_path)?;
    fs::write(
        install_dir.join(EXECUTABLE_SHA256_FILE),
        format!("{digest}\n"),
    )
    .map_err(|err| {
        OcrError::PluginInvalid(format!(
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
            .map_err(|err| OcrError::PluginInvalid(format!("audit extracted dir failed: {err}")))?
        {
            let entry = entry_res.map_err(|err| {
                OcrError::PluginInvalid(format!("audit extracted entry failed: {err}"))
            })?;
            entries = entries.saturating_add(1);
            if entries > max_entries {
                return Err(OcrError::PluginInvalid(format!(
                    "plugin archive exceeds maximum entry limit ({max_entries})"
                )));
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|err| {
                OcrError::PluginInvalid(format!("inspect extracted entry failed: {err}"))
            })?;
            if meta.file_type().is_symlink() {
                return Err(OcrError::PluginInvalid(
                    "symbolic links are forbidden inside OCR plugin archives".to_owned(),
                ));
            }
            if meta.is_dir() {
                stack.push(path);
            } else {
                total_bytes = total_bytes.saturating_add(meta.len());
                if total_bytes > max_total_bytes {
                    return Err(OcrError::PluginInvalid(format!(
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
        }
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
            .map_err(|err| OcrError::PluginInvalid(format!("read plugins dir failed: {err}")))?;

        let mut list = Vec::new();
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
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
                list.push(InstalledOcrPlugin {
                    manifest,
                    install_dir: dir,
                });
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
                OcrError::Unavailable(format!("OCR plugin not installed: {plugin_id}"))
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
                OcrError::Unavailable(format!("OCR plugin not installed: {plugin_id}"))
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
        if !zip_path.exists() {
            return Err(OcrError::PluginInvalid(format!(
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
        self.install_from_agent_url(&agent, trimmed_url, expected_sha256, on_progress)
    }

    #[cfg(feature = "network")]
    fn install_from_agent_url(
        &self,
        agent: &Agent,
        url: &str,
        expected_sha256: &str,
        mut on_progress: impl FnMut(u64, Option<u64>, &'static str),
    ) -> Result<InstalledOcrPlugin, OcrError> {
        let expected = validate_sha256_hex(expected_sha256)?;

        fs::create_dir_all(&self.plugins_dir)
            .map_err(|err| OcrError::PluginInvalid(format!("create plugins dir failed: {err}")))?;

        let tmp_zip = TempFileGuard::new(
            self.plugins_dir
                .join(format!(".download_{}.zip.tmp", next_temp_suffix())),
        );

        on_progress(0, None, "connecting");

        let downloaded =
            stream_download_to_file(agent, url, tmp_zip.path(), expected, &mut on_progress)
                .map_err(OcrError::PluginInvalid)?;

        on_progress(downloaded, Some(downloaded), "verifying");
        verify_file_sha256(tmp_zip.path(), expected)?;

        on_progress(downloaded, Some(downloaded), "extracting");
        self.extract_verified_zip(tmp_zip.path())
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
        #[cfg(test)]
        if let Ok(manifest_url) = std::env::var("CLIPBOARDX_RAPIDOCR_MANIFEST_URL")
            && !manifest_url.trim().is_empty()
        {
            let trimmed_url =
                validate_https_url(manifest_url.trim(), "CLIPBOARDX_RAPIDOCR_MANIFEST_URL")?;
            let custom_key = std::env::var("CLIPBOARDX_RAPIDOCR_PUBLIC_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty());
            let verifying_key = custom_key
                .as_deref()
                .unwrap_or(DEFAULT_OCR_MANIFEST_PUBLIC_KEY_HEX);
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
                    verifying_key_hex: Some(verifying_key),
                    require_signature: true,
                    enforce_https_asset: true,
                },
                on_progress,
            );
        }

        if !OsKind::from_std_env().is_windows() {
            return Err(OcrError::PluginInvalid(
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
            .map_err(|err| OcrError::PluginInvalid(format!("create plugins dir failed: {err}")))?;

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
            on_progress(0, None, "connecting");
            match stream_download_to_file(
                &agent,
                &source.url,
                tmp_archive.path(),
                &source.expected_sha256,
                &mut on_progress,
            ) {
                Ok(total) => {
                    on_progress(total, Some(total), "verifying");
                    match verify_downloaded_rapidocr_archive(
                        tmp_archive.path(),
                        &source.expected_sha256,
                    ) {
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
            return Err(OcrError::PluginInvalid(format!(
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
                    OcrError::PluginInvalid(format!("rapidocr manifest unavailable (HTTP {code})"))
                }
                other => {
                    OcrError::PluginInvalid(format!("rapidocr manifest request failed: {other}"))
                }
            })?;

        if let Some(len) = resp.body().content_length()
            && len > MAX_PLUGIN_MANIFEST_BYTES
        {
            return Err(OcrError::PluginInvalid(format!(
                "rapidocr manifest exceeds size limit ({len} > {MAX_PLUGIN_MANIFEST_BYTES} bytes)"
            )));
        }

        let mut raw = Vec::new();
        resp.body_mut()
            .as_reader()
            .take(MAX_PLUGIN_MANIFEST_BYTES.saturating_add(1))
            .read_to_end(&mut raw)
            .map_err(|err| {
                OcrError::PluginInvalid(format!("read rapidocr manifest failed: {err}"))
            })?;
        if raw.len() as u64 > MAX_PLUGIN_MANIFEST_BYTES {
            return Err(OcrError::PluginInvalid(format!(
                "rapidocr manifest exceeds size limit ({MAX_PLUGIN_MANIFEST_BYTES} bytes)"
            )));
        }

        let target_key = cbx_model::current_release_platform_key()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH));
        let (asset_url, asset_sha256) = parse_and_verify_manifest_asset(
            &raw,
            &target_key,
            policy.verifying_key_hex,
            policy.require_signature,
            policy.enforce_https_asset,
        )?;

        self.install_from_agent_url(download_agent, &asset_url, &asset_sha256, on_progress)
    }

    fn extract_rapidocr_7z_archive(
        &self,
        archive_path: &Path,
    ) -> Result<InstalledOcrPlugin, OcrError> {
        fs::create_dir_all(&self.plugins_dir)
            .map_err(|err| OcrError::PluginInvalid(format!("create plugins dir failed: {err}")))?;

        let staging_root = TempDirGuard::new(
            self.plugins_dir
                .join(format!(".staging_7z_{}", next_temp_suffix())),
        );
        if staging_root.path().exists() {
            let _ = fs::remove_dir_all(staging_root.path());
        }
        fs::create_dir_all(staging_root.path())
            .map_err(|err| OcrError::PluginInvalid(format!("create staging dir failed: {err}")))?;

        extract_7z_via_system_tool(
            archive_path,
            staging_root.path(),
            self.command_configurator.as_ref(),
        )?;
        audit_extracted_plugin_tree(
            staging_root.path(),
            MAX_ZIP_ENTRIES,
            MAX_ZIP_TOTAL_UNCOMPRESSED_BYTES,
        )?;

        let Some((exe_path, exe_name)) = find_rapidocr_executable(staging_root.path()) else {
            return Err(OcrError::PluginInvalid(
                "extracted archive does not contain RapidOCR-json executable".to_owned(),
            ));
        };
        let Some(package_root) = exe_path.parent().map(Path::to_path_buf) else {
            return Err(OcrError::PluginInvalid(
                "failed to resolve RapidOCR-json directory".to_owned(),
            ));
        };
        let manifest_dest = package_root.join("plugin.json");
        if fs::symlink_metadata(&manifest_dest).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(OcrError::PluginInvalid(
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
            .map_err(|err| OcrError::PluginInvalid(format!("serialize plugin.json: {err}")))?;
        fs::write(package_root.join("plugin.json"), manifest_bytes)
            .map_err(|err| OcrError::PluginInvalid(format!("write plugin.json: {err}")))?;
        record_installed_executable_sha256(&package_root, &manifest.executable)?;

        let target_dir = self.plugins_dir.join(RAPIDOCR_PLUGIN_ID);
        if target_dir.exists() {
            fs::remove_dir_all(&target_dir).map_err(|err| {
                OcrError::PluginInvalid(format!("replace existing rapidocr plugin: {err}"))
            })?;
        }
        fs::rename(&package_root, &target_dir)
            .map_err(|err| OcrError::PluginInvalid(format!("finalize rapidocr install: {err}")))?;

        Ok(InstalledOcrPlugin {
            manifest,
            install_dir: target_dir,
        })
    }

    /// Removes an installed plugin directory cleanly.
    pub fn uninstall(&self, plugin_id: &str) -> Result<(), OcrError> {
        validate_plugin_id(plugin_id)?;
        let target = self.plugins_dir.join(plugin_id);
        if target.exists() {
            fs::remove_dir_all(&target)
                .map_err(|err| OcrError::PluginInvalid(format!("remove plugin failed: {err}")))?;
        }
        Ok(())
    }

    fn extract_verified_zip(&self, zip_path: &Path) -> Result<InstalledOcrPlugin, OcrError> {
        self.extract_verified_zip_with_limits(
            zip_path,
            MAX_PLUGIN_MANIFEST_BYTES,
            MAX_ZIP_ENTRIES,
            MAX_ZIP_TOTAL_UNCOMPRESSED_BYTES,
        )
    }

    fn extract_verified_zip_with_limits(
        &self,
        zip_path: &Path,
        max_manifest_bytes: u64,
        max_entries: usize,
        max_total_bytes: u64,
    ) -> Result<InstalledOcrPlugin, OcrError> {
        fs::create_dir_all(&self.plugins_dir)
            .map_err(|err| OcrError::PluginInvalid(format!("create plugins dir failed: {err}")))?;

        let file = File::open(zip_path)
            .map_err(|err| OcrError::PluginInvalid(format!("open plugin zip failed: {err}")))?;
        let mut zip = ZipArchive::new(file)
            .map_err(|err| OcrError::PluginInvalid(format!("invalid plugin zip: {err}")))?;

        if zip.len() > max_entries {
            return Err(OcrError::PluginInvalid(format!(
                "plugin archive entry count exceeds limit ({} > {max_entries})",
                zip.len()
            )));
        }

        let manifest: OcrPluginManifest = {
            let mf = zip.by_name("plugin.json").map_err(|_| {
                OcrError::PluginInvalid("plugin package missing root plugin.json".to_owned())
            })?;
            let mut raw = Vec::new();
            mf.take(max_manifest_bytes.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    OcrError::PluginInvalid(format!("read plugin.json failed: {err}"))
                })?;
            if raw.len() as u64 > max_manifest_bytes {
                return Err(OcrError::PluginInvalid(format!(
                    "plugin.json exceeds maximum size ({max_manifest_bytes} bytes)"
                )));
            }
            serde_json::from_slice(&raw)
                .map_err(|err| OcrError::PluginInvalid(format!("invalid plugin.json: {err}")))?
        };

        validate_plugin_id(&manifest.id)?;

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
            .map_err(|err| OcrError::PluginInvalid(format!("create staging dir failed: {err}")))?;

        let mut total_extracted = 0u64;
        for i in 0..zip.len() {
            let entry = zip
                .by_index(i)
                .map_err(|err| OcrError::PluginInvalid(format!("read zip entry failed: {err}")))?;
            if entry.is_symlink() {
                return Err(OcrError::PluginInvalid(
                    "symbolic links are forbidden in plugin archives".to_owned(),
                ));
            }
            let Some(rel_path) = entry.enclosed_name() else {
                return Err(OcrError::PluginInvalid(
                    "forbidden path traversal in plugin archive".to_owned(),
                ));
            };
            let dest = staging_dir.path().join(&rel_path);
            if entry.is_dir() {
                fs::create_dir_all(&dest)
                    .map_err(|err| OcrError::PluginInvalid(format!("mkdir failed: {err}")))?;
            } else {
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|err| OcrError::PluginInvalid(format!("mkdir failed: {err}")))?;
                }
                let unix_mode = entry.unix_mode();
                let mut out = File::create(&dest)
                    .map_err(|err| OcrError::PluginInvalid(format!("create file failed: {err}")))?;
                let remaining = max_total_bytes.saturating_sub(total_extracted);
                let mut limited = entry.take(remaining.saturating_add(1));
                let written = io::copy(&mut limited, &mut out).map_err(|err| {
                    OcrError::PluginInvalid(format!("extract file failed: {err}"))
                })?;
                total_extracted = total_extracted.saturating_add(written);
                if total_extracted > max_total_bytes {
                    drop(out);
                    return Err(OcrError::PluginInvalid(format!(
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

        if target_dir.exists() {
            fs::remove_dir_all(&target_dir).map_err(|err| {
                OcrError::PluginInvalid(format!("replace existing plugin: {err}"))
            })?;
        }
        fs::rename(staging_dir.path(), &target_dir)
            .map_err(|err| OcrError::PluginInvalid(format!("finalize plugin install: {err}")))?;
        staging_dir.disarm();

        Ok(InstalledOcrPlugin {
            manifest,
            install_dir: target_dir,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};
    #[cfg(feature = "network")]
    use std::net::TcpListener;
    #[cfg(feature = "network")]
    use std::thread;

    #[cfg(feature = "network")]
    use ed25519_dalek::{Signer, SigningKey};
    use sha2::{Digest, Sha256};
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;
    use crate::catalog::{
        RAPIDOCR_MIRROR_URLS, RAPIDOCR_WIN_V020_SHA256, copy_limited_download_stream,
    };

    fn make_test_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}_{}", next_temp_suffix()));
        let _ = fs::remove_dir_all(&dir);
        assert!(fs::create_dir_all(&dir).is_ok());
        dir
    }

    fn build_custom_plugin_zip(
        path: &Path,
        id: &str,
        executable: &str,
        traversal_entry: bool,
        extra_entries: usize,
        payload_bytes: &[u8],
    ) -> Result<String, String> {
        let file = File::create(path).map_err(|e| e.to_string())?;
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default();

        let manifest = serde_json::json!({
            "id": id,
            "name": "Test RapidOCR",
            "version": "1.0.0",
            "description": "Local OCR test plugin",
            "executable": executable,
            "args": [],
            "languages": ["zh", "en"]
        });
        zip.start_file("plugin.json", opts)
            .map_err(|e| e.to_string())?;
        zip.write_all(manifest.to_string().as_bytes())
            .map_err(|e| e.to_string())?;

        zip.start_file("runner.bin", opts)
            .map_err(|e| e.to_string())?;
        zip.write_all(payload_bytes).map_err(|e| e.to_string())?;

        for idx in 0..extra_entries {
            zip.start_file(format!("extra_{idx}.txt"), opts)
                .map_err(|e| e.to_string())?;
            zip.write_all(b"x").map_err(|e| e.to_string())?;
        }

        if traversal_entry {
            zip.start_file("../escape.txt", opts)
                .map_err(|e| e.to_string())?;
            zip.write_all(b"bad").map_err(|e| e.to_string())?;
        }
        zip.finish().map_err(|e| e.to_string())?;

        let bytes = fs::read(path).map_err(|e| e.to_string())?;
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        Ok(hex::encode(hasher.finalize()))
    }

    fn build_test_plugin_zip(
        path: &Path,
        id: &str,
        traversal_entry: bool,
    ) -> Result<String, String> {
        build_custom_plugin_zip(
            path,
            id,
            "runner.bin",
            traversal_entry,
            0,
            b"binary-content",
        )
    }

    #[test]
    fn plugin_installer_verifies_sha256_prevents_traversal_and_uninstalls() {
        let dir = make_test_dir("cbx_plugin_test");

        let mgr = OcrPluginManager::new(dir.join("plugins"));
        let good_zip = dir.join("good.zip");
        let sha_res = build_test_plugin_zip(&good_zip, "rapidocr.onnx", false);
        assert!(sha_res.is_ok());
        let Ok(sha) = sha_res else {
            return;
        };

        assert!(
            mgr.install_from_local_zip(&good_zip, Some(&"0".repeat(64)))
                .is_err()
        );

        let installed = mgr.install_from_local_zip(&good_zip, Some(&sha));
        assert!(installed.is_ok());
        assert_eq!(mgr.list_installed().map(|v| v.len()).unwrap_or(0), 1);

        let evil_zip = dir.join("evil.zip");
        assert!(build_test_plugin_zip(&evil_zip, "evil.ocr", true).is_ok());
        assert!(mgr.install_from_local_zip(&evil_zip, None).is_err());

        assert!(mgr.uninstall("rapidocr.onnx").is_ok());
        assert_eq!(mgr.list_installed().map(|v| v.len()).unwrap_or(99), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "network")]
    #[test]
    fn loopback_http_signed_manifest_verifies_ed25519_and_installs_plugin() {
        let dir = make_test_dir("cbx_loopback_manifest");
        let zip_path = dir.join("signed_plugin.zip");
        let Ok(zip_sha) = build_test_plugin_zip(&zip_path, "signed.ocr", false) else {
            return;
        };
        let Ok(zip_bytes) = fs::read(&zip_path) else {
            return;
        };

        let signing_key = SigningKey::from_bytes(&[19u8; 32]);
        let pub_hex = hex::encode(signing_key.verifying_key().to_bytes());
        let target_key = cbx_model::current_release_platform_key()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH));
        let msg = canonical_ocr_plugin_signing_bytes("signed.ocr", "1.0.0", &target_key, &zip_sha);
        let sig_hex = hex::encode(signing_key.sign(&msg).to_bytes());

        let bad_msg =
            canonical_ocr_plugin_signing_bytes("signed.ocr", "1.0.1", &target_key, &zip_sha);
        assert!(verify_ocr_manifest_ed25519_hex(&pub_hex, &bad_msg, &sig_hex).is_err());

        let Ok(listener) = TcpListener::bind("127.0.0.1:0") else {
            return;
        };
        let Ok(addr) = listener.local_addr() else {
            return;
        };

        let manifest_body = serde_json::json!({
            "id": "signed.ocr",
            "version": "1.0.0",
            "platforms": {
                target_key: {
                    "url": format!("http://{addr}/signed_plugin.zip"),
                    "sha256": zip_sha,
                    "signature_hex": sig_hex
                }
            }
        })
        .to_string();

        let server = thread::spawn(move || {
            for idx in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let body: &[u8] = if idx == 0 {
                    manifest_body.as_bytes()
                } else {
                    &zip_bytes
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        });

        let mgr = OcrPluginManager::new(dir.join("plugins"));
        let loopback_agent =
            build_http_agent(Duration::from_secs(5), Duration::from_secs(10), None, false);
        let manifest_url = format!("http://{addr}/manifest.json");
        let installed = mgr.install_from_manifest_with_agents(
            &loopback_agent,
            &loopback_agent,
            &manifest_url,
            ManifestVerifyPolicy {
                verifying_key_hex: Some(&pub_hex),
                require_signature: true,
                enforce_https_asset: false,
            },
            |_, _, _| {},
        );
        let _ = server.join();

        assert!(installed.is_ok());
        assert_eq!(
            installed.ok().map(|p| p.manifest.id),
            Some("signed.ocr".to_owned())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "network")]
    #[test]
    fn remote_install_rejects_non_https_and_invalid_sha256_before_network() {
        let dir = make_test_dir("cbx_plugin_validation_test");
        let mgr = OcrPluginManager::new(dir.clone());

        let valid_sha = "a".repeat(64);
        assert!(
            mgr.install_from_url("http://example.com/plugin.zip", &valid_sha)
                .is_err()
        );
        assert!(
            mgr.install_from_url("https://example.com/plugin.zip", "not-a-sha256")
                .is_err()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rapidocr_sources_enforce_https_and_sha256_pinning() {
        assert!(
            resolve_rapidocr_download_sources(Some("http://evil.example/rapidocr.7z"), None)
                .is_err()
        );
        assert!(
            resolve_rapidocr_download_sources(
                Some("https://mirror.example/rapidocr.7z"),
                Some("deadbeef"),
            )
            .is_err()
        );

        let default_pinned =
            resolve_rapidocr_download_sources(Some("https://mirror.example/rapidocr.7z"), None);
        assert!(default_pinned.is_ok());
        if let Ok(sources) = default_pinned {
            assert_eq!(sources.len(), RAPIDOCR_MIRROR_URLS.len() + 1);
            assert_eq!(sources[0].url, "https://mirror.example/rapidocr.7z");
            assert_eq!(sources[0].expected_sha256, RAPIDOCR_WIN_V020_SHA256);
        }

        let custom_sha = "b".repeat(64);
        let custom_pinned = resolve_rapidocr_download_sources(
            Some("https://mirror.example/custom.7z"),
            Some(&custom_sha),
        );
        assert!(custom_pinned.is_ok());
        if let Ok(sources) = custom_pinned {
            assert_eq!(sources[0].expected_sha256, custom_sha);
            for mirror in &sources[1..] {
                assert_eq!(mirror.expected_sha256, RAPIDOCR_WIN_V020_SHA256);
            }
        }
    }

    #[test]
    fn verify_downloaded_rapidocr_archive_and_stream_limits_work() {
        let dir = make_test_dir("cbx_rapidocr_sha_check");
        let fake_7z = dir.join("tampered.7z");
        let mut content = vec![0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
        content.extend_from_slice(b"tampered-payload");
        assert!(fs::write(&fake_7z, &content).is_ok());

        assert!(verify_downloaded_rapidocr_archive(&fake_7z, RAPIDOCR_WIN_V020_SHA256).is_err());
        assert!(!fake_7z.exists());

        let valid_7z = dir.join("valid.7z");
        assert!(fs::write(&valid_7z, &content).is_ok());
        let expected = hex::encode(Sha256::digest(&content));
        assert!(verify_downloaded_rapidocr_archive(&valid_7z, &expected).is_ok());
        assert!(valid_7z.exists());

        let dest_header = dir.join("header_over.tmp");
        let mut cursor = Cursor::new(b"small".to_vec());
        assert!(
            copy_limited_download_stream(
                &mut cursor,
                Some(1024),
                &dest_header,
                512,
                None,
                &mut |_, _, _| {}
            )
            .is_err()
        );
        assert!(!dest_header.exists());

        let dest_stream = dir.join("stream_over.tmp");
        let mut cursor = Cursor::new(vec![0xAB; 2048]);
        assert!(
            copy_limited_download_stream(
                &mut cursor,
                None,
                &dest_stream,
                1024,
                None,
                &mut |_, _, _| {}
            )
            .is_err()
        );
        assert!(!dest_stream.exists());

        let ok_payload = vec![0xCD; 512];
        let ok_sha = hex::encode(Sha256::digest(&ok_payload));
        let dest_ok = dir.join("within_limit.tmp");
        let mut cursor = Cursor::new(ok_payload);
        assert_eq!(
            copy_limited_download_stream(
                &mut cursor,
                Some(512),
                &dest_ok,
                1024,
                Some(&ok_sha),
                &mut |_, _, _| {}
            )
            .ok(),
            Some(512)
        );
        assert!(dest_ok.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zip_extraction_enforces_limits_cleans_staging_and_blocks_traversal() {
        let dir = make_test_dir("cbx_zip_limits");
        let plugins_dir = dir.join("plugins");
        let mgr = OcrPluginManager::new(plugins_dir.clone());

        let many_zip = dir.join("many_entries.zip");
        assert!(
            build_custom_plugin_zip(&many_zip, "many.ocr", "runner.bin", false, 5, b"ok").is_ok()
        );
        assert!(
            mgr.extract_verified_zip_with_limits(&many_zip, 1024 * 1024, 4, 1024 * 1024)
                .is_err()
        );

        let big_manifest_zip = dir.join("big_manifest.zip");
        assert!(
            build_custom_plugin_zip(
                &big_manifest_zip,
                "bigmf.ocr",
                "runner.bin",
                false,
                0,
                b"ok"
            )
            .is_ok()
        );
        assert!(
            mgr.extract_verified_zip_with_limits(&big_manifest_zip, 32, 16, 1024 * 1024)
                .is_err()
        );

        let bomb_zip = dir.join("bomb.zip");
        assert!(
            build_custom_plugin_zip(
                &bomb_zip,
                "bomb.ocr",
                "runner.bin",
                false,
                0,
                &vec![b'A'; 4096]
            )
            .is_ok()
        );
        assert!(
            mgr.extract_verified_zip_with_limits(&bomb_zip, 1024 * 1024, 16, 1024)
                .is_err()
        );

        let leftover_staging = fs::read_dir(&plugins_dir)
            .ok()
            .map(|rd| {
                rd.flatten()
                    .filter(|e| {
                        e.file_name()
                            .to_str()
                            .is_some_and(|name| name.starts_with(".staging_"))
                    })
                    .count()
            })
            .unwrap_or(99);
        assert_eq!(leftover_staging, 0);

        for (idx, bad_exe) in [
            "/bin/sh",
            "C:\\Windows\\System32\\cmd.exe",
            "../outside.exe",
            "sub/../../escape.exe",
        ]
        .iter()
        .enumerate()
        {
            let bad_zip = dir.join(format!("bad_exe_{idx}.zip"));
            assert!(
                build_custom_plugin_zip(&bad_zip, "bad.exe.ocr", bad_exe, false, 0, b"x").is_ok()
            );
            assert!(mgr.install_from_local_zip(&bad_zip, None).is_err());
        }

        let planted_dir = plugins_dir.join("planted.evil");
        assert!(fs::create_dir_all(&planted_dir).is_ok());
        let evil_manifest = serde_json::json!({
            "id": "planted.evil",
            "name": "Planted Evil",
            "version": "1.0.0",
            "executable": "../evil.exe",
            "args": [],
            "languages": ["en"]
        });
        assert!(
            fs::write(
                planted_dir.join("plugin.json"),
                evil_manifest.to_string().as_bytes()
            )
            .is_ok()
        );
        assert_eq!(mgr.list_installed().map(|v| v.len()).unwrap_or(99), 0);
        assert!(mgr.load_provider("planted.evil").is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn automatic_rapidocr_download_probe_and_temp_suffix_work() {
        assert_ne!(next_temp_suffix(), next_temp_suffix());
        assert!(supports_automatic_rapidocr_download_for(
            OsKind::Windows,
            None
        ));
        for non_win in [OsKind::MacOs, OsKind::Linux] {
            assert!(!supports_automatic_rapidocr_download_for(non_win, None));
            assert!(!supports_automatic_rapidocr_download_for(
                non_win,
                Some("  ")
            ));
            assert!(supports_automatic_rapidocr_download_for(
                non_win,
                Some("https://mirror.example.com/rapidocr-manifest.json")
            ));
        }
        if OsKind::from_std_env().is_windows() {
            assert!(supports_automatic_rapidocr_download());
        }
    }

    #[test]
    fn counterexample_installed_plugin_integrity_detects_tampering_and_missing_baseline() {
        let dir = make_test_dir("cbx_plugin_integrity");
        let mgr = OcrPluginManager::new(dir.join("plugins"));
        let zip_path = dir.join("integrity.zip");
        assert!(build_test_plugin_zip(&zip_path, "integrity.ocr", false).is_ok());

        let installed = mgr.install_from_local_zip(&zip_path, None);
        assert!(installed.is_ok());
        let Ok(plugin) = installed else {
            return;
        };

        // Fresh install records executable.sha256 and passes integrity verification.
        let verified = mgr.verify_installed_plugin_integrity("integrity.ocr");
        assert!(verified.is_ok());
        assert_eq!(
            verified.ok(),
            verify_installed_plugin_integrity(&plugin).ok()
        );

        // Tampering with the executable on disk after installation must fail verification.
        let exe_path = plugin.install_dir.join(&plugin.manifest.executable);
        assert!(fs::write(&exe_path, b"tampered-binary-content").is_ok());
        assert!(verify_installed_plugin_integrity(&plugin).is_err());

        // Restoring content while removing executable.sha256 must fail closed.
        assert!(fs::write(&exe_path, b"binary-content").is_ok());
        assert!(fs::remove_file(plugin.install_dir.join(EXECUTABLE_SHA256_FILE)).is_ok());
        assert!(verify_installed_plugin_integrity(&plugin).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn counterexample_rapidocr_executable_lookup_supports_unix_and_windows_binaries() {
        let dir = make_test_dir("cbx_rapidocr_bin_lookup");
        let linux_sub = dir.join("RapidOCR-json_linux");
        assert!(fs::create_dir_all(&linux_sub).is_ok());
        assert!(fs::write(linux_sub.join("RapidOCR-json"), b"elf").is_ok());

        let found = find_rapidocr_executable(&dir);
        assert_eq!(
            found.as_ref().map(|(_, name)| name.as_str()),
            Some("RapidOCR-json")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn counterexample_audit_extracted_plugin_tree_and_load_provider_enforce_integrity() {
        let dir = make_test_dir("cbx_plugin_tree_audit");
        assert!(fs::create_dir_all(dir.join("sub")).is_ok());
        assert!(fs::write(dir.join("sub/model.bin"), vec![1u8; 256]).is_ok());

        assert!(audit_extracted_plugin_tree(&dir, 10, 1024).is_ok());
        assert!(audit_extracted_plugin_tree(&dir, 10, 64).is_err());
        assert!(audit_extracted_plugin_tree(&dir, 1, 1024).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
