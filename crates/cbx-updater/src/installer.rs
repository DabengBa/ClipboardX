//! Streaming Ed25519 + SHA-256 verified release downloads and atomic binary replacement.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use cbx_domain::{UpdateReleaseInfo, UpdaterError};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

#[cfg(feature = "network")]
use crate::http::send_get_with_fallback;
use crate::manifest::{canonical_asset_signing_bytes, verify_ed25519_hex};
use crate::{fault_log as fl, macos_bundle::StagedBundle};

/// Maximum permitted download size for a release archive or raw executable payload (256 MiB).
pub const MAX_UPDATE_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum permitted uncompressed size for an executable extracted from a release ZIP (256 MiB).
pub const MAX_EXTRACTED_BINARY_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum StagedPayload {
    Executable(PathBuf),
    MacAppBundle(Arc<StagedBundle>),
    LinuxTarball {
        staging_root: PathBuf,
        binary: PathBuf,
    },
}

#[derive(Debug)]
struct ExecutableStageCleanup {
    path: PathBuf,
    directory: bool,
}

impl ExecutableStageCleanup {
    fn new(path: &Path, directory: bool) -> Arc<Self> {
        Arc::new(Self {
            path: path.to_owned(),
            directory,
        })
    }
}

impl PartialEq for ExecutableStageCleanup {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
    }
}

impl Eq for ExecutableStageCleanup {}

impl Drop for ExecutableStageCleanup {
    fn drop(&mut self) {
        if self.directory {
            fl::remove_dir_all(&self.path, "abandoned staged directory cleanup");
        } else {
            fl::remove_file(&self.path, "abandoned staged binary cleanup");
        }
        forget_staged_marker_entry(&self.path);
    }
}

/// Opaque, platform-neutral handle representing a downloaded and cryptographically verified
/// update payload ready to be applied via [`crate::apply_staged_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    version: String,
    release_url: String,
    locale: Option<String>,
    payload: StagedPayload,
    executable_sha256: Option<String>,
    cleanup: Option<Arc<ExecutableStageCleanup>>,
    msi_signature: Option<(String, String)>,
}

impl StagedUpdate {
    /// Returns the verified target version advertised by the signed manifest.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Returns the official release webpage URL associated with this staged update.
    pub fn release_url(&self) -> &str {
        &self.release_url
    }

    /// Returns the on-disk path of the staged artifact (executable, AppImage, tarball staging
    /// root directory, or `.app` bundle).
    pub fn staged_path(&self) -> &Path {
        match &self.payload {
            StagedPayload::Executable(path) => path.as_path(),
            StagedPayload::MacAppBundle(bundle) => bundle.path(),
            StagedPayload::LinuxTarball { staging_root, .. } => staging_root.as_path(),
        }
    }

    /// Attaches an optional UI locale code (e.g. `"zh-CN"` / `"en-US"`) for native recovery prompts.
    pub fn with_locale(mut self, locale: impl Into<String>) -> Self {
        let loc = locale.into();
        self.locale = if loc.trim().is_empty() {
            None
        } else {
            Some(loc)
        };
        self
    }

    pub(crate) fn locale(&self) -> Option<&str> {
        self.locale.as_deref()
    }

    pub(crate) fn executable_path(&self) -> Option<&Path> {
        match &self.payload {
            StagedPayload::Executable(path) | StagedPayload::LinuxTarball { binary: path, .. } => {
                Some(path.as_path())
            }
            StagedPayload::MacAppBundle(_) => None,
        }
    }

    pub(crate) fn verify_executable_integrity(&self) -> Result<(), UpdaterError> {
        if let Some(path) = self.executable_path() {
            let expected = self
                .executable_sha256
                .as_deref()
                .ok_or(UpdaterError::VerificationFailed)?;
            if compute_file_sha256(path)? != expected {
                return Err(UpdaterError::VerificationFailed);
            }
        }
        Ok(())
    }

    pub(crate) fn signed_msi_metadata(&self) -> Option<(&str, &str, &str)> {
        let (platform, signature) = self.msi_signature.as_ref()?;
        Some((platform, self.executable_sha256.as_deref()?, signature))
    }

    pub(crate) fn discard_executable_stage(&self) {
        match &self.payload {
            StagedPayload::Executable(path) => fl::remove_file(path, "staged executable cleanup"),
            StagedPayload::LinuxTarball { staging_root, .. } => {
                fl::remove_dir_all(staging_root, "staged tarball cleanup");
            }
            StagedPayload::MacAppBundle(_) => {}
        }
    }

    pub(crate) fn macos_bundle(&self) -> Option<Arc<StagedBundle>> {
        match &self.payload {
            StagedPayload::MacAppBundle(bundle) => Some(Arc::clone(bundle)),
            StagedPayload::Executable(_) | StagedPayload::LinuxTarball { .. } => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_executable_for_test(
        version: impl Into<String>,
        release_url: impl Into<String>,
        path: PathBuf,
    ) -> Self {
        Self {
            version: version.into(),
            release_url: release_url.into(),
            locale: None,
            executable_sha256: compute_file_sha256(&path).ok(),
            cleanup: None,
            msi_signature: None,
            payload: StagedPayload::Executable(path),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_tarball_for_test(
        version: impl Into<String>,
        release_url: impl Into<String>,
        staging_root: PathBuf,
        binary: PathBuf,
    ) -> Self {
        Self {
            version: version.into(),
            release_url: release_url.into(),
            locale: None,
            executable_sha256: compute_file_sha256(&binary).ok(),
            cleanup: None,
            msi_signature: None,
            payload: StagedPayload::LinuxTarball {
                staging_root,
                binary,
            },
        }
    }
}

/// Downloads a release artifact over HTTPS, verifies Ed25519 signature first, computes SHA-256
/// while streaming, and stages the verified executable or application bundle.
#[cfg(feature = "network")]
pub fn download_and_verify_release(
    info: &UpdateReleaseInfo,
    staging_dir: &Path,
    public_key_hex: &str,
    platform_key: &str,
    current_exe: &Path,
) -> Result<StagedUpdate, UpdaterError> {
    download_and_verify_release_with_progress(
        info,
        staging_dir,
        public_key_hex,
        platform_key,
        current_exe,
        |_, _| {},
    )
}

/// Downloads a release artifact over HTTPS while streaming `(downloaded_bytes, total_bytes)`
/// progress updates: verifies the Ed25519 manifest signature before network I/O, hashes the
/// payload in a single streaming pass, commits to disk only after SHA-256 verification succeeds,
/// and stages the final installation payload.
#[cfg(feature = "network")]
pub fn download_and_verify_release_with_progress(
    info: &UpdateReleaseInfo,
    staging_dir: &Path,
    public_key_hex: &str,
    platform_key: &str,
    current_exe: &Path,
    on_progress: impl FnMut(u64, Option<u64>),
) -> Result<StagedUpdate, UpdaterError> {
    download_and_verify_release_cancellable(
        info,
        staging_dir,
        public_key_hex,
        platform_key,
        current_exe,
        on_progress,
        || true,
    )
}

#[cfg(feature = "network")]
struct CancellableReader<R, C> {
    reader: R,
    continue_download: C,
}

#[cfg(feature = "network")]
impl<R: Read, C: Fn() -> bool> Read for CancellableReader<R, C> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !(self.continue_download)() {
            return Err(std::io::Error::other("update download cancelled"));
        }
        self.reader.read(buf)
    }
}

/// Verifies and stages an update while its caller still owns the download operation.
#[cfg(feature = "network")]
pub fn download_and_verify_release_cancellable(
    info: &UpdateReleaseInfo,
    staging_dir: &Path,
    public_key_hex: &str,
    platform_key: &str,
    current_exe: &Path,
    on_progress: impl FnMut(u64, Option<u64>),
    continue_download: impl Fn() -> bool,
) -> Result<StagedUpdate, UpdaterError> {
    if !continue_download() {
        return Err(UpdaterError::network(
            "update download cancelled".to_owned(),
        ));
    }
    if !info
        .download_url
        .trim()
        .to_ascii_lowercase()
        .starts_with("https://")
    {
        return Err(UpdaterError::network(
            "release download URL must use https://".to_owned(),
        ));
    }

    // Verify detached Ed25519 signature over the canonical asset digest before downloading bytes.
    let canonical = canonical_asset_signing_bytes(&info.version, platform_key, &info.sha256_hex);
    verify_ed25519_hex(public_key_hex, &canonical, &info.signature_hex)?;

    fs::create_dir_all(staging_dir).map_err(|err| UpdaterError::install(err.to_string()))?;

    let unverified_part = unique_part_path(staging_dir, &info.version);
    let verified_archive = unique_verified_archive_path(staging_dir, &info.version);

    let mut response = send_get_with_fallback(
        Duration::from_secs(120),
        "ClipboardX-Updater",
        &info.download_url,
        None,
    )?;

    let total_bytes = response.body().content_length();
    let mut reader = CancellableReader {
        reader: response.body_mut().as_reader(),
        continue_download: &continue_download,
    };
    stream_download_and_verify_sha256_with_limit(
        &mut reader,
        &unverified_part,
        &verified_archive,
        &info.sha256_hex,
        total_bytes,
        MAX_UPDATE_ARCHIVE_BYTES,
        on_progress,
    )?;

    let staged_res = if continue_download() {
        stage_verified_artifact(
            &verified_archive,
            info,
            staging_dir,
            platform_key,
            current_exe,
        )
    } else {
        Err(UpdaterError::network(
            "update download cancelled".to_owned(),
        ))
    };
    fl::remove_file(&verified_archive, "verified archive cleanup");
    staged_res
}

/// Verifies an already-downloaded artifact with Ed25519 and SHA-256 before staging its
/// platform-specific installation unit.
pub fn verify_staged_file(
    artifact_path: &Path,
    info: &UpdateReleaseInfo,
    staging_dir: &Path,
    public_key_hex: &str,
    platform_key: &str,
    current_exe: &Path,
) -> Result<StagedUpdate, UpdaterError> {
    let canonical = canonical_asset_signing_bytes(&info.version, platform_key, &info.sha256_hex);
    verify_ed25519_hex(public_key_hex, &canonical, &info.signature_hex)?;

    let actual_sha = compute_file_sha256(artifact_path)?;
    if !actual_sha.eq_ignore_ascii_case(info.sha256_hex.trim()) {
        fl::remove_file(artifact_path, "tampered artifact cleanup");
        return Err(UpdaterError::VerificationFailed);
    }

    stage_verified_artifact(artifact_path, info, staging_dir, platform_key, current_exe)
}

const OLE2_COMPOUND_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// Returns `true` when `path` begins with the OLE2 compound document header used by `.msi` files.
pub fn has_msi_ole2_magic(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut header = [0u8; 8];
    file.read_exact(&mut header).is_ok() && header == OLE2_COMPOUND_MAGIC
}

/// Returns `true` when a downloaded Windows artifact is an MSI installer package based on file
/// extension, download URL path suffix, or OLE2 compound document magic bytes.
pub fn is_windows_msi_artifact(artifact_path: &Path, download_url: &str) -> bool {
    if artifact_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("msi"))
    {
        return true;
    }
    let url_path = download_url
        .split(['?', '#'])
        .next()
        .unwrap_or(download_url)
        .trim();
    if url_path.to_ascii_lowercase().ends_with(".msi") {
        return true;
    }
    has_msi_ole2_magic(artifact_path)
}

fn stage_verified_artifact(
    artifact_path: &Path,
    info: &UpdateReleaseInfo,
    staging_dir: &Path,
    platform_key: &str,
    current_exe: &Path,
) -> Result<StagedUpdate, UpdaterError> {
    if matches!(platform_key, "macos-aarch64" | "macos-x86_64") {
        let bundle = crate::macos_bundle::stage_bundle(artifact_path, current_exe, &info.version)?;
        return Ok(StagedUpdate {
            version: info.version.clone(),
            release_url: info.release_url.clone(),
            locale: None,
            payload: StagedPayload::MacAppBundle(bundle),
            executable_sha256: None,
            cleanup: None,
            msi_signature: None,
        });
    }

    if platform_key.ends_with("-tarball") {
        let target_exe = canonical_linux_tarball_target(current_exe);
        let binary_name = target_exe
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| UpdaterError::install("missing current executable name".to_owned()))?;
        let (staging_root, binary) = crate::tarball::stage_tarball_binary(
            artifact_path,
            staging_dir,
            &info.version,
            binary_name,
        )?;
        let sha256 = compute_file_sha256(&binary).inspect_err(|_| {
            fl::remove_dir_all(&staging_root, "failed tarball staging cleanup");
        })?;
        let staged = StagedUpdate {
            version: info.version.clone(),
            release_url: info.release_url.clone(),
            locale: None,
            executable_sha256: Some(sha256),
            cleanup: Some(ExecutableStageCleanup::new(&staging_root, true)),
            msi_signature: None,
            payload: StagedPayload::LinuxTarball {
                staging_root,
                binary,
            },
        };
        mark_staged_update_protected(staging_dir, &staged);
        return Ok(staged);
    }

    let executable_name = current_exe
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| UpdaterError::install("missing current executable name".to_owned()))?;
    fs::create_dir_all(staging_dir).map_err(|err| UpdaterError::install(err.to_string()))?;

    let is_zip = is_zip_archive(artifact_path)?;
    let is_win_msi = platform_key.starts_with("windows-")
        && !is_zip
        && is_windows_msi_artifact(artifact_path, &info.download_url);
    let staged_name = if is_win_msi {
        "clipboardx-installer.msi"
    } else {
        executable_name
    };
    let staged_binary = unique_staged_binary_path(staging_dir, &info.version, staged_name);
    fl::remove_file(&staged_binary, "stale staged binary cleanup");

    let prepare = || {
        if is_zip {
            extract_binary_from_zip(artifact_path, executable_name, &staged_binary)?;
        } else {
            fs::copy(artifact_path, &staged_binary)
                .map_err(|err| UpdaterError::install(err.to_string()))?;
        }
        if !is_win_msi {
            ensure_executable_permissions(&staged_binary, None)?;
        }
        compute_file_sha256(&staged_binary)
    };
    let sha256 = prepare().inspect_err(|_| {
        fl::remove_file(&staged_binary, "failed executable staging cleanup");
    })?;
    let staged = StagedUpdate {
        version: info.version.clone(),
        release_url: info.release_url.clone(),
        locale: None,
        cleanup: Some(ExecutableStageCleanup::new(&staged_binary, false)),
        msi_signature: is_win_msi.then(|| (platform_key.to_owned(), info.signature_hex.clone())),
        payload: StagedPayload::Executable(staged_binary),
        executable_sha256: Some(sha256),
    };
    mark_staged_update_protected(staging_dir, &staged);
    Ok(staged)
}

/// Atomically replaces `target_binary` with `staged_binary`, preserving a `.old` backup,
/// applying Unix executable permission bits *before* moving the replacement into place,
/// and reporting explicit rollback status when replacement fails.
pub fn apply_atomic_binary_replacement(
    staged_binary: &Path,
    target_binary: &Path,
) -> Result<PathBuf, UpdaterError> {
    // The startup session serializes processes. Serialize competing requests within it too.
    static REPLACEMENT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = REPLACEMENT
        .lock()
        .map_err(|_| UpdaterError::install("replacement interrupted".to_owned()))?;
    let backup_path = backup_path_for(target_binary);
    match fs::symlink_metadata(&backup_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(UpdaterError::install(format!(
                "cannot inspect rollback copy: {err}"
            )));
        }
        Ok(_) => {
            return Err(UpdaterError::install(
                "previous update awaiting recovery or startup confirmation".to_owned(),
            ));
        }
    }
    let meta = fs::symlink_metadata(staged_binary)
        .map_err(|err| UpdaterError::install(format!("staged binary inaccessible: {err}")))?;
    if !meta.is_file() || staged_binary == target_binary || staged_binary == backup_path {
        return Err(UpdaterError::install(
            "expected an independent staged file".to_owned(),
        ));
    }
    if meta.len() == 0 {
        return Err(UpdaterError::install("staged binary is empty".to_owned()));
    }
    let target_is_msi = target_binary
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("msi"));
    if !target_is_msi && has_msi_ole2_magic(staged_binary) {
        return Err(UpdaterError::install(
            "refusing to overwrite executable binary with an MSI installer package".to_owned(),
        ));
    }

    apply_atomic_binary_replacement_with_ops(
        staged_binary,
        target_binary,
        &backup_path,
        ensure_executable_permissions,
        snapshot_live_binary_to_backup,
        |staged, target, mode| match fs::rename(staged, target) {
            Ok(()) => Ok(()),
            Err(_) => copy_then_atomic_rename(staged, target, mode, true),
        },
        |backup, target| fs::rename(backup, target),
    )?;
    Ok(backup_path)
}

/// Snapshots the live executable to its `.old` backup without unlinking or moving the live path.
/// Prefers a zero-copy hard link; falls back to an atomic copy when the filesystem cannot link.
fn snapshot_live_binary_to_backup(live: &Path, backup: &Path) -> std::io::Result<()> {
    match fs::hard_link(live, backup) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(err),
        Err(_) => copy_then_atomic_rename(live, backup, existing_unix_mode(live), false),
    }
}

fn apply_atomic_binary_replacement_with_ops(
    staged_binary: &Path,
    target_binary: &Path,
    backup_path: &Path,
    mut prepare_permissions: impl FnMut(&Path, Option<u32>) -> Result<(), UpdaterError>,
    mut stage_backup: impl FnMut(&Path, &Path) -> std::io::Result<()>,
    mut install_replacement: impl FnMut(&Path, &Path, Option<u32>) -> std::io::Result<()>,
    mut restore_backup: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), UpdaterError> {
    // Apply executable permissions to the staged file BEFORE touching the live target so a
    // permission failure never leaves the live installation displaced without rollback.
    let original_mode = existing_unix_mode(target_binary);
    prepare_permissions(staged_binary, original_mode)?;

    let target_exists = || {
        target_binary.try_exists().map_err(|err| {
            UpdaterError::install(format!("cannot inspect current executable: {err}"))
        })
    };
    let had_target = target_exists()?;
    if had_target {
        stage_backup(target_binary, backup_path).map_err(|err| {
            UpdaterError::install(format!(
                "cannot snapshot current executable (check folder write permissions): {err}"
            ))
        })?;
    }

    if let Err(err) = install_replacement(staged_binary, target_binary, original_mode) {
        if had_target && target_exists()? {
            // A failed atomic rename leaves the original live. Renaming a hard link
            // over the same inode can succeed without consuming the extra name.
            fl::remove_file(backup_path, "unused replacement snapshot");
            return Err(UpdaterError::install(format!(
                "failed to install updated binary (current executable retained): {err}"
            )));
        }
        if had_target {
            return match restore_backup(backup_path, target_binary) {
                Ok(()) => Err(UpdaterError::install(format!(
                    "failed to install updated binary (restored previous executable): {err}"
                ))),
                Err(rb_err) => Err(UpdaterError::install(format!(
                    "failed to install updated binary ({err}); rollback from {} also failed ({rb_err}) — previous executable remains at backup path",
                    backup_path.display()
                ))),
            };
        }
        return Err(UpdaterError::install(format!(
            "failed to install updated binary: {err}"
        )));
    }

    Ok(())
}

/// Cleans up leftover `.old` executable backups from a prior successful restart update.
pub fn cleanup_stale_backup(current_exe: &Path) {
    let backup = backup_path_for(current_exe);
    // A retired daemon's replacement lives at the canonical tarball path.
    if backup.exists()
        && fs::metadata(canonical_linux_tarball_target(current_exe))
            .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    {
        fl::remove_file(&backup, "stale backup cleanup");
    }
}

const ACTIVE_STAGED_UPDATE_MARKER: &str = ".active-staged-update.json";
static STAGING_MARKER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(serde::Serialize, serde::Deserialize)]
struct ActiveStagedMarker {
    entries: Vec<String>,
}

fn top_level_entry_name_under(updates_dir: &Path, staged_path: &Path) -> Option<String> {
    let rel = staged_path.strip_prefix(updates_dir).ok()?;
    let first = rel.components().next()?;
    first.as_os_str().to_str().map(str::to_owned)
}

/// Records the staged update's top-level entry under `updates_dir` so periodic hourly cache
/// pruning never deletes an artifact currently awaiting user restart confirmation.
pub fn mark_staged_update_protected(updates_dir: &Path, staged: &StagedUpdate) {
    let Some(entry_name) = top_level_entry_name_under(updates_dir, staged.staged_path()) else {
        return;
    };
    let Ok(_guard) = STAGING_MARKER_LOCK.lock() else {
        return;
    };
    let mut entries = load_protected_staging_entries(updates_dir);
    if !entries.contains(&entry_name) {
        entries.push(entry_name);
        write_staged_marker(updates_dir, entries);
    }
}

fn forget_staged_marker_entry(path: &Path) {
    let Some(updates_dir) = path.parent() else {
        return;
    };
    let Some(entry) = top_level_entry_name_under(updates_dir, path) else {
        return;
    };
    let Ok(_guard) = STAGING_MARKER_LOCK.lock() else {
        return;
    };
    let mut entries = load_protected_staging_entries(updates_dir);
    let prior = entries.len();
    entries.retain(|name| name != &entry);
    if entries.len() != prior {
        if entries.is_empty() {
            fl::clear_staged_marker(updates_dir);
        } else {
            write_staged_marker(updates_dir, entries);
        }
    }
}

fn write_staged_marker(updates_dir: &Path, entries: Vec<String>) {
    let marker_path = updates_dir.join(ACTIVE_STAGED_UPDATE_MARKER);
    let payload = ActiveStagedMarker { entries };
    if let Ok(raw) = serde_json::to_vec(&payload) {
        fl::create_dir_all(updates_dir, "staged marker dir");
        let tmp = updates_dir.join(format!(
            ".{ACTIVE_STAGED_UPDATE_MARKER}.{}.tmp",
            std::process::id()
        ));
        if fs::write(&tmp, raw).is_ok() {
            if fs::rename(&tmp, &marker_path).is_err() {
                fl::remove_file(&marker_path, "staged marker replace");
                fl::rename(&tmp, &marker_path, "staged marker replace");
            }
            fl::remove_file(&tmp, "staged marker temp cleanup");
        }
    }
}

/// Clears the active staged-update protection marker under `updates_dir`.
pub fn clear_staged_update_protection(updates_dir: &Path) {
    if let Ok(_guard) = STAGING_MARKER_LOCK.lock() {
        fl::clear_staged_marker(updates_dir);
    }
}

fn load_protected_staging_entries(updates_dir: &Path) -> Vec<String> {
    let marker_path = updates_dir.join(ACTIVE_STAGED_UPDATE_MARKER);
    let Ok(bytes) = fs::read(&marker_path) else {
        return Vec::new();
    };
    serde_json::from_slice::<ActiveStagedMarker>(&bytes)
        .map(|marker| marker.entries)
        .unwrap_or_default()
}

fn is_updater_staging_entry(name: &str) -> bool {
    (name.starts_with(".unverified-release-") && name.ends_with(".part"))
        || (name.starts_with("verified-release-") && name.ends_with(".bin"))
        || name.starts_with("staged-")
        || name.starts_with(".clipboardx-update-probe-")
}

/// Removes abandoned updater staging files and subdirectories under `updates_dir` whose
/// modification time is at least `min_age` old (or all managed staging entries when `min_age`
/// is zero, such as during cold startup before any download starts).
///
/// Unrelated user files in `updates_dir` are never touched, symlinks are never traversed,
/// and entries pinned by [`mark_staged_update_protected`] are spared whenever `min_age` is non-zero.
/// Returns the number of stale staging entries removed.
pub fn prune_stale_updates_dir(updates_dir: &Path, min_age: Duration) -> usize {
    prune_stale_updates_dir_at(updates_dir, min_age, SystemTime::now())
}

fn prune_stale_updates_dir_at(updates_dir: &Path, min_age: Duration, now: SystemTime) -> usize {
    if min_age.is_zero() {
        clear_staged_update_protection(updates_dir);
    }
    let protected = if min_age.is_zero() {
        Vec::new()
    } else {
        load_protected_staging_entries(updates_dir)
    };
    let Ok(entries) = fs::read_dir(updates_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_updater_staging_entry(&name) {
            continue;
        }
        if protected.iter().any(|entry_name| entry_name == &name) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !min_age.is_zero() {
            let expired = meta
                .modified()
                .ok()
                .and_then(|mtime| now.duration_since(mtime).ok())
                .is_some_and(|age| age >= min_age);
            if !expired {
                continue;
            }
        }
        let ok = if meta.file_type().is_symlink() || meta.is_file() {
            fs::remove_file(&path).is_ok()
        } else if meta.is_dir() {
            fs::remove_dir_all(&path).is_ok()
        } else {
            false
        };
        if ok {
            removed = removed.saturating_add(1);
        }
    }
    removed
}

/// Checks whether the installation directory permits in-app self-update.
pub fn can_self_update_directory(exe_path: &Path) -> bool {
    crate::lifecycle::detect_self_update_strategy_for(exe_path).supports_in_app_update()
}

/// Probes whether `dir` currently accepts file creation by the running user.
pub(crate) fn is_directory_writable(dir: &Path) -> bool {
    let (pid, seq) = next_temp_id();
    let probe = dir.join(format!(".clipboardx-update-probe-{pid}-{seq}"));
    match File::create_new(&probe) {
        Ok(file) => {
            drop(file);
            fl::remove_file(&probe, "write probe cleanup");
            true
        }
        Err(_) => false,
    }
}

pub(crate) fn next_temp_id() -> (u32, u64) {
    static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    (
        std::process::id(),
        NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed),
    )
}

#[cfg(any(feature = "network", test))]
fn unique_part_path(staging_dir: &Path, version: &str) -> PathBuf {
    let (pid, seq) = next_temp_id();
    staging_dir.join(format!(
        ".unverified-release-{}-{pid}-{seq}.part",
        sanitize_tag(version)
    ))
}

#[cfg(any(feature = "network", test))]
fn unique_verified_archive_path(staging_dir: &Path, version: &str) -> PathBuf {
    let (pid, seq) = next_temp_id();
    staging_dir.join(format!(
        "verified-release-{}-{pid}-{seq}.bin",
        sanitize_tag(version)
    ))
}

fn unique_staged_binary_path(staging_dir: &Path, version: &str, executable_name: &str) -> PathBuf {
    let (pid, seq) = next_temp_id();
    staging_dir.join(format!(
        "staged-{}-{pid}-{seq}-{executable_name}",
        sanitize_tag(version)
    ))
}

fn unique_temp_target_path(target_binary: &Path) -> PathBuf {
    let name = target_binary
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("clipboardx-app");
    let (pid, seq) = next_temp_id();
    target_binary.with_file_name(format!(".{name}.new-{pid}-{seq}"))
}

#[cfg(any(feature = "network", test))]
fn stream_download_and_verify_sha256_with_limit<R: Read>(
    reader: &mut R,
    unverified_part_path: &Path,
    verified_output_path: &Path,
    expected_sha256_hex: &str,
    declared_content_length: Option<u64>,
    max_bytes: u64,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<u64, UpdaterError> {
    if let Some(len) = declared_content_length
        && len > max_bytes
    {
        fl::remove_file(unverified_part_path, "release download cleanup");
        return Err(UpdaterError::network(format!(
            "release archive size ({len} bytes) exceeds maximum allowed limit ({max_bytes} bytes)"
        )));
    }

    fl::remove_file(unverified_part_path, "release download cleanup");
    fl::remove_file(verified_output_path, "stale verified output cleanup");
    let mut out =
        File::create(unverified_part_path).map_err(|err| UpdaterError::install(err.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    let mut downloaded = 0u64;

    loop {
        let read = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(err) => {
                drop(out);
                fl::remove_file(unverified_part_path, "release download cleanup");
                return Err(UpdaterError::network(err.to_string()));
            }
        };
        if read == 0 {
            break;
        }
        let next_downloaded = downloaded.saturating_add(read as u64);
        if next_downloaded > max_bytes {
            drop(out);
            fl::remove_file(unverified_part_path, "release download cleanup");
            return Err(UpdaterError::network(format!(
                "release archive download exceeded maximum allowed limit ({max_bytes} bytes)"
            )));
        }
        hasher.update(&buf[..read]);
        if let Err(err) = out.write_all(&buf[..read]) {
            drop(out);
            fl::remove_file(unverified_part_path, "release download cleanup");
            return Err(UpdaterError::install(err.to_string()));
        }
        downloaded = next_downloaded;
        on_progress(downloaded, declared_content_length);
    }

    if let Err(err) = out.flush().and_then(|()| out.sync_all()) {
        drop(out);
        fl::remove_file(unverified_part_path, "release download cleanup");
        return Err(UpdaterError::install(err.to_string()));
    }
    drop(out);

    let actual_sha = hex::encode(hasher.finalize());
    if !actual_sha.eq_ignore_ascii_case(expected_sha256_hex.trim()) {
        fl::remove_file(unverified_part_path, "release download cleanup");
        return Err(UpdaterError::VerificationFailed);
    }

    if let Err(err) = fs::rename(unverified_part_path, verified_output_path) {
        fl::remove_file(unverified_part_path, "release download cleanup");
        return Err(UpdaterError::install(err.to_string()));
    }
    Ok(downloaded)
}

pub(crate) fn backup_path_for(target: &Path) -> PathBuf {
    let mut name = target
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("clipboardx-app"))
        .to_owned();
    name.push(".old");
    target.with_file_name(name)
}

/// Copies `source` over `target_binary` via a sibling temp file + atomic rename. When
/// `remove_source` is `true` the source is a disposable staged binary unlinked after a successful
/// rename; snapshot callers copying the live executable pass `false` so a hard-link-unsupported
/// filesystem (exFAT/FAT32/network shares) never loses the live path.
pub(crate) fn copy_then_atomic_rename(
    source: &Path,
    target_binary: &Path,
    original_mode: Option<u32>,
    remove_source: bool,
) -> std::io::Result<()> {
    let temp_target = unique_temp_target_path(target_binary);
    fl::remove_file(&temp_target, "atomic copy temp pre-clean");

    let copy_res = (|| -> std::io::Result<()> {
        let mut src = File::open(source)?;
        let mut dst = File::create(&temp_target)?;
        std::io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
        Ok(())
    })();

    if let Err(err) = copy_res {
        fl::remove_file(&temp_target, "atomic copy temp cleanup");
        return Err(err);
    }

    if let Err(err) = ensure_executable_permissions(&temp_target, original_mode) {
        fl::remove_file(&temp_target, "atomic copy temp cleanup");
        return Err(std::io::Error::other(err.to_string()));
    }

    if let Err(err) = fs::rename(&temp_target, target_binary) {
        fl::remove_file(&temp_target, "atomic copy temp cleanup");
        return Err(err);
    }

    if remove_source {
        fl::remove_file(source, "atomic copy source cleanup");
    }
    Ok(())
}

pub(crate) fn existing_unix_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .ok()
            .map(|meta| meta.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

pub(crate) fn compute_file_sha256(path: &Path) -> Result<String, UpdaterError> {
    let file = File::open(path).map_err(|err| UpdaterError::install(err.to_string()))?;
    compute_stream_sha256(file)
}

/// Hashes a release payload without retaining its contents in memory.
pub fn compute_stream_sha256(mut file: impl Read) -> Result<String, UpdaterError> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| UpdaterError::install(err.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn is_zip_archive(path: &Path) -> Result<bool, UpdaterError> {
    let mut file = File::open(path).map_err(|err| UpdaterError::install(err.to_string()))?;
    let mut magic = [0u8; 4];
    let n = file
        .read(&mut magic)
        .map_err(|err| UpdaterError::install(err.to_string()))?;
    Ok(n == 4 && &magic == b"PK\x03\x04")
}

fn extract_binary_from_zip(
    zip_path: &Path,
    executable_name: &str,
    dest_path: &Path,
) -> Result<(), UpdaterError> {
    extract_binary_from_zip_with_limit(
        zip_path,
        executable_name,
        dest_path,
        MAX_EXTRACTED_BINARY_BYTES,
    )
}

fn extract_binary_from_zip_with_limit(
    zip_path: &Path,
    executable_name: &str,
    dest_path: &Path,
    max_bytes: u64,
) -> Result<(), UpdaterError> {
    let file = File::open(zip_path).map_err(|err| UpdaterError::install(err.to_string()))?;
    let mut archive =
        ZipArchive::new(file).map_err(|err| UpdaterError::install(err.to_string()))?;

    let target_lower = executable_name.to_ascii_lowercase();
    let mut fallback_idx: Option<usize> = None;
    let mut selected_idx: Option<usize> = None;

    for idx in 0..archive.len() {
        let entry = archive
            .by_index(idx)
            .map_err(|err| UpdaterError::install(err.to_string()))?;
        if entry.is_dir() {
            continue;
        }
        let Some(safe_path) = entry.enclosed_name() else {
            continue;
        };
        let Some(name) = safe_path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };

        if name == executable_name {
            selected_idx = Some(idx);
            break;
        }
        if fallback_idx.is_none()
            && (name.eq_ignore_ascii_case(&target_lower)
                || name.eq_ignore_ascii_case("ClipboardX.exe")
                || name.eq_ignore_ascii_case("clipboardx"))
        {
            fallback_idx = Some(idx);
        }
    }

    if let Some(idx) = selected_idx.or(fallback_idx) {
        let entry = archive
            .by_index(idx)
            .map_err(|err| UpdaterError::install(err.to_string()))?;
        let mut limited = entry.take(max_bytes.saturating_add(1));
        let mut out =
            File::create(dest_path).map_err(|err| UpdaterError::install(err.to_string()))?;
        let copy_res =
            std::io::copy(&mut limited, &mut out).and_then(|copied| out.flush().map(|()| copied));
        drop(out);
        return match copy_res {
            Ok(copied) if copied > max_bytes => {
                fl::remove_file(dest_path, "zip extraction cleanup");
                Err(UpdaterError::install(format!(
                    "extracted executable exceeds maximum allowed limit ({max_bytes} bytes)"
                )))
            }
            Ok(_) => Ok(()),
            Err(err) => {
                fl::remove_file(dest_path, "zip extraction cleanup");
                Err(UpdaterError::install(err.to_string()))
            }
        };
    }

    Err(UpdaterError::install(format!(
        "executable '{executable_name}' not found inside release archive"
    )))
}

pub(crate) fn ensure_executable_permissions(
    path: &Path,
    preserved_mode: Option<u32>,
) -> Result<(), UpdaterError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = preserved_mode
            .map(|m| (m & 0o0777) | 0o700)
            .unwrap_or(0o755);
        let perms = fs::Permissions::from_mode(mode);
        fs::set_permissions(path, perms).map_err(|err| UpdaterError::install(err.to_string()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, preserved_mode);
    }
    Ok(())
}

/// Normalizes a Linux tarball update target so an installation still launched through the legacy
/// `clipboardx-daemon` compatibility binary updates and relaunches the sibling `clipboardx`
/// executable whenever present.
pub(crate) fn canonical_linux_tarball_target(current_exe: &Path) -> PathBuf {
    canonical_linux_tarball_target_with(current_exe, |path| path.is_file())
}

pub(crate) fn canonical_linux_tarball_target_with(
    current_exe: &Path,
    file_exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    if current_exe.file_name().and_then(|name| name.to_str()) == Some("clipboardx-daemon") {
        let primary = current_exe.with_file_name("clipboardx");
        if file_exists(&primary) {
            return primary;
        }
    }
    current_exe.to_path_buf()
}

pub(crate) fn sanitize_tag(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
#[path = "installer_tests.rs"]
mod tests;
