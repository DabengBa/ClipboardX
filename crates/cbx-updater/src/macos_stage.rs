//! Stage directory state files, `InstallerLock` flock guard, active reference tracking,
//! and abandoned download cleanup for macOS `.app` bundle transactions.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_domain::UpdaterError;

use crate::macos_verify::{
    APP_NAME, BUNDLE_ID, extract_bundle_archive, install_error, installed_bundle,
    is_app_translocated, is_real_directory, is_valid_active_target_name, normalize_bundle_path,
    plist_value, stage_prefix, validate_stage_path, verify_staged_bundle_for_install,
};

const STARTUP_STATE: &str = "startup-state";
const STARTUP_ERROR: &str = "startup-error";
const INSTALLER_LOCK: &str = "installer.lock";

/// Lifecycle phase persisted beside a staged macOS `.app` bundle during an update transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupState {
    Reserved,
    Waiting,
    OpeningData,
    Ready,
    FailedBeforeData,
}

impl StartupState {
    pub fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Reserved => b"reserved",
            Self::Waiting => b"waiting",
            Self::OpeningData => b"opening-data",
            Self::Ready => b"ready",
            Self::FailedBeforeData => b"failed-before-data",
        }
    }

    pub fn from_bytes(raw: &[u8]) -> Result<Self, UpdaterError> {
        match raw {
            b"reserved" => Ok(Self::Reserved),
            b"waiting" => Ok(Self::Waiting),
            b"opening-data" => Ok(Self::OpeningData),
            b"ready" => Ok(Self::Ready),
            b"failed-before-data" => Ok(Self::FailedBeforeData),
            _ => Err(install_error("invalid ClipboardX update startup state")),
        }
    }
}

/// Owned handle to an extracted, verified `.app` bundle inside a sibling stage directory.
/// Dropping the last reference automatically removes the stage directory if it was never claimed.
#[derive(Debug, PartialEq, Eq)]
pub struct StagedBundle(PathBuf);

impl StagedBundle {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagedBundle {
    fn drop(&mut self) {
        if let Some(directory) = self.0.parent()
            && let Err(err) = discard_unclaimed(directory)
        {
            tracing::warn!(error = %err, "could not discard staged ClipboardX application");
        }
    }
}

/// Exclusive `flock` guard held by an active macOS update installer transaction.
///
/// Explicitly invokes `File::unlock()` on `Drop` before closing the descriptor so the lock
/// releases synchronously even if another thread is concurrently spawning a child process.
#[derive(Debug)]
pub struct InstallerLock(File);

impl Drop for InstallerLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(crate) fn stage_bundle(
    archive: &Path,
    current_exe: &Path,
    version: &str,
) -> Result<Arc<StagedBundle>, UpdaterError> {
    stage_bundle_with_verifier(
        archive,
        current_exe,
        version,
        verify_staged_bundle_for_install,
    )
}

pub(crate) fn stage_bundle_with_verifier(
    archive: &Path,
    current_exe: &Path,
    version: &str,
    verifier: impl Fn(&Path, &Path, &str) -> Result<(), UpdaterError>,
) -> Result<Arc<StagedBundle>, UpdaterError> {
    if is_app_translocated(current_exe) {
        return Err(install_error(
            "macOS App Translocation is active; move ClipboardX.app to Applications before updating",
        ));
    }
    let bundle = installed_bundle(current_exe)?;
    if is_app_translocated(&bundle) {
        return Err(install_error(
            "macOS App Translocation is active; move ClipboardX.app to Applications before updating",
        ));
    }
    let parent = bundle
        .parent()
        .ok_or_else(|| install_error("missing application directory"))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(install_error)?
        .as_nanos();
    let stage = parent.join(format!(
        "{}{}-{stamp}",
        stage_prefix(&bundle),
        std::process::id()
    ));

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(&stage).map_err(install_error)?;
    }
    #[cfg(not(unix))]
    {
        fs::DirBuilder::new()
            .create(&stage)
            .map_err(install_error)?;
    }

    let app = stage.join(APP_NAME);
    let result =
        extract_bundle_archive(archive, &stage).and_then(|()| verifier(&bundle, &app, version));
    if let Err(err) = result {
        let _ = fs::remove_dir_all(&stage);
        return Err(err);
    }
    Ok(Arc::new(StagedBundle(app)))
}

/// Reclaims abandoned downloads, finished `Ready` updates no longer owned by a live installer,
/// and any dangling `active` reference left behind by a crashed helper.
pub fn discard_abandoned_downloads(installed: &Path) -> Result<(), UpdaterError> {
    for stage in installation_stages(installed)? {
        let staged = stage.join(APP_NAME);
        let result = if matches!(startup_state(&staged), Ok(StartupState::Ready)) {
            discard_confirmed(&stage)
        } else {
            discard_unclaimed(&stage)
        };
        if let Err(err) = result {
            tracing::warn!(error = %err, "could not discard abandoned ClipboardX update");
        }
    }
    cleanup_dangling_active_link(installed);
    Ok(())
}

/// Removes the `active` update reference if its target directory no longer exists or is malformed.
pub fn cleanup_dangling_active_link(installed: &Path) {
    let Ok(link) = active_link(installed) else {
        return;
    };
    if !matches!(read_active_reference(&link), Ok(Some(_))) {
        return;
    }
    let Ok(_reference) = lock_reference(&link) else {
        return;
    };
    let Ok(Some(target)) = read_active_reference(&link) else {
        return;
    };
    let is_dangling = if !is_valid_active_target_name(installed, &target) {
        true
    } else {
        let stage_dir = link.with_file_name(&target);
        !is_real_directory(&stage_dir)
    };
    if is_dangling
        && let Err(err) = fs::remove_file(&link)
        && err.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(
            error = %err,
            "could not remove dangling ClipboardX active update reference"
        );
    }
}

// Keep a stable lock inode across atomic replacements of the active reference.
// Each stage also has its own lifetime lock, which cannot serialize sibling stages.
fn lock_reference(active: &Path) -> Result<InstallerLock, UpdaterError> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(active.with_extension("lock"))
        .map_err(install_error)?;
    file.try_lock().map_err(install_error)?;
    Ok(InstallerLock(file))
}

/// Publishes the stage the installed app must consult before opening its database.
pub fn activate_stage(installed: &Path, staged: &Path) -> Result<InstallerLock, UpdaterError> {
    let active = active_link(installed)?;
    let _reference = lock_reference(&active)?;
    validate_stage_path(installed, staged)?;
    if startup_state(staged)? != StartupState::Reserved {
        return Err(install_error("ClipboardX update stage is not reserved"));
    }
    if let Some(current) = active_staged_bundle(installed)?
        && installer_is_running(&current)?
    {
        return Err(install_error("another ClipboardX update is already active"));
    }
    let directory = stage_directory(staged)?;
    let lock = open_installer_lock(directory).map_err(install_error)?;
    lock.try_lock().map_err(install_error)?;
    let guard = InstallerLock(lock);
    let name = directory
        .file_name()
        .ok_or_else(|| install_error("missing update stage name"))?;
    let temporary = directory.join("activation-link");
    write_active_reference(name, &temporary, &active)?;
    Ok(guard)
}

/// Resolves the single active installation transaction without enumerating the parent directory.
pub fn active_staged_bundle(installed: &Path) -> Result<Option<PathBuf>, UpdaterError> {
    let link = active_link(installed)?;
    let Some(name) = read_active_reference(&link).map_err(install_error)? else {
        return Ok(None);
    };
    if !is_valid_active_target_name(installed, &name) {
        return Err(install_error("invalid active ClipboardX update reference"));
    }
    let staged = link.with_file_name(name).join(APP_NAME);
    match fs::symlink_metadata(stage_directory(&staged)?) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(install_error(err)),
        Ok(_) => validate_stage_path(installed, &staged)?,
    }
    Ok(Some(staged))
}

/// Clear only the transaction that owns this reference.
pub fn deactivate_stage(installed: &Path, staged: &Path) -> Result<(), UpdaterError> {
    validate_stage_path(installed, staged)?;
    let active = active_link(installed)?;
    let _reference = lock_reference(&active)?;
    clear_owned_reference(&active, staged)
}

fn clear_owned_reference(active: &Path, staged: &Path) -> Result<(), UpdaterError> {
    let name = stage_directory(staged)?
        .file_name()
        .ok_or_else(|| install_error("missing update stage name"))?;
    if read_active_reference(active)
        .map_err(install_error)?
        .as_deref()
        != Some(Path::new(name))
    {
        return Ok(());
    }
    match fs::remove_file(active) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(install_error(err)),
    }
}

pub fn claim_stage(staged: &Path) -> Result<(), UpdaterError> {
    let state = state_path(staged)?;
    let mut file = File::create_new(&state).map_err(install_error)?;
    if let Err(err) = file.write_all(StartupState::Reserved.as_bytes()) {
        let _ = fs::remove_file(state);
        return Err(install_error(err));
    }
    Ok(())
}

pub fn unclaim_stage(staged: &Path) -> Result<(), UpdaterError> {
    fs::remove_file(state_path(staged)?).map_err(install_error)
}

pub fn startup_state(staged: &Path) -> Result<StartupState, UpdaterError> {
    let raw = fs::read(state_path(staged)?).map_err(install_error)?;
    StartupState::from_bytes(&raw)
}

pub fn record_startup_error(staged: &Path, message: &str) -> Result<(), UpdaterError> {
    fs::write(stage_directory(staged)?.join(STARTUP_ERROR), message).map_err(install_error)
}

pub fn startup_error(staged: &Path) -> Option<String> {
    fs::read_to_string(staged.parent()?.join(STARTUP_ERROR)).ok()
}

pub fn set_startup_state(staged: &Path, status: StartupState) -> Result<(), UpdaterError> {
    let state = state_path(staged)?;
    let tmp = state.with_extension("tmp");
    fs::write(&tmp, status.as_bytes()).map_err(install_error)?;
    fs::rename(tmp, state).map_err(install_error)
}

/// Removes a claimed stage after successful startup or after restoring the previous application.
pub fn remove_claimed_stage(installed: &Path, staged: &Path) -> Result<(), UpdaterError> {
    validate_stage_path(installed, staged)?;
    startup_state(staged)?;
    if plist_value(
        &staged.join("Contents").join("Info.plist"),
        "CFBundleIdentifier",
    )? != BUNDLE_ID
    {
        return Err(install_error(
            "previous application bundle identifier does not match",
        ));
    }
    let active = active_link(installed)?;
    let _reference = lock_reference(&active)?;
    if installer_is_running(staged)? {
        return Err(install_error("cannot remove a running ClipboardX update"));
    }
    fs::remove_dir_all(stage_directory(staged)?).map_err(install_error)?;
    clear_owned_reference(&active, staged)
}

fn write_active_reference(
    stage_name: &OsStr,
    temporary: &Path,
    active: &Path,
) -> Result<(), UpdaterError> {
    let _ = fs::remove_file(temporary);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(stage_name, temporary).map_err(install_error)?;
    }
    #[cfg(not(unix))]
    {
        let text = stage_name
            .to_str()
            .ok_or_else(|| install_error("non-UTF-8 stage directory name"))?;
        fs::write(temporary, text.as_bytes()).map_err(install_error)?;
    }
    if let Err(err) = fs::rename(temporary, active) {
        let _ = fs::remove_file(temporary);
        return Err(install_error(err));
    }
    Ok(())
}

fn read_active_reference(link: &Path) -> io::Result<Option<PathBuf>> {
    #[cfg(unix)]
    {
        match fs::read_link(link) {
            Ok(name) => Ok(Some(name)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }
    #[cfg(not(unix))]
    {
        match fs::read_link(link) {
            Ok(name) => Ok(Some(name)),
            Err(_) => match fs::read_to_string(link) {
                Ok(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        Ok(None)
                    } else {
                        Ok(Some(PathBuf::from(trimmed)))
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            },
        }
    }
}

fn state_path(staged: &Path) -> Result<PathBuf, UpdaterError> {
    Ok(stage_directory(staged)?.join(STARTUP_STATE))
}

fn stage_directory(staged: &Path) -> Result<&Path, UpdaterError> {
    staged
        .parent()
        .ok_or_else(|| install_error("missing update staging directory"))
}

fn active_link(installed: &Path) -> Result<PathBuf, UpdaterError> {
    let normalized = normalize_bundle_path(installed);
    let parent = normalized
        .parent()
        .ok_or_else(|| install_error("missing application directory"))?;
    Ok(parent.join(format!("{}active", stage_prefix(&normalized))))
}

fn installation_stages(installed: &Path) -> Result<Vec<PathBuf>, UpdaterError> {
    let normalized = normalize_bundle_path(installed);
    let parent = normalized
        .parent()
        .ok_or_else(|| install_error("missing application directory"))?;
    let prefix = stage_prefix(&normalized);
    let mut directories = Vec::new();
    for entry in fs::read_dir(parent).map_err(install_error)? {
        let entry = entry.map_err(install_error)?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix))
            && entry.file_type().map_err(install_error)?.is_dir()
        {
            directories.push(entry.path());
        }
    }
    Ok(directories)
}

fn discard_unclaimed(directory: &Path) -> io::Result<()> {
    if !is_real_directory(directory) {
        return Ok(());
    }
    match fs::symlink_metadata(directory.join(STARTUP_STATE)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => fs::remove_dir_all(directory),
        Ok(_) => Ok(()),
        Err(err) => Err(err),
    }
}

fn discard_confirmed(directory: &Path) -> io::Result<()> {
    let lock = match open_installer_lock(directory) {
        Ok(lock) => lock,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    match lock.try_lock() {
        Ok(()) => {
            let guard = InstallerLock(lock);
            let is_ready = matches!(
                startup_state(&directory.join(APP_NAME)),
                Ok(StartupState::Ready)
            );
            drop(guard);
            if is_ready {
                fs::remove_dir_all(directory)?;
            }
            Ok(())
        }
        Err(fs::TryLockError::WouldBlock) => Ok(()),
        Err(fs::TryLockError::Error(err)) => Err(err),
    }
}

pub(crate) fn installer_is_running(staged: &Path) -> Result<bool, UpdaterError> {
    let lock = match File::options()
        .read(true)
        .write(true)
        .open(stage_directory(staged)?.join(INSTALLER_LOCK))
    {
        Ok(lock) => lock,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(install_error(err)),
    };
    match lock.try_lock() {
        Ok(()) => {
            let _guard = InstallerLock(lock);
            Ok(false)
        }
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(err)) => Err(install_error(err)),
    }
}

fn open_installer_lock(directory: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(INSTALLER_LOCK))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;
    use crate::macos_verify::verify_bundle_metadata;

    fn build_stage_fixture() -> Option<(PathBuf, PathBuf)> {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "cbx-macos-stage-{}-{stamp}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).ok()?;
        let installed = root.join("ClipboardX.app");
        let contents = installed.join("Contents");
        fs::create_dir_all(contents.join("MacOS")).ok()?;
        fs::write(contents.join("MacOS").join("ClipboardX"), b"v1").ok()?;
        fs::write(
            contents.join("Info.plist"),
            "<plist><dict><key>CFBundleIdentifier</key><string>dev.clipboardx.app</string><key>CFBundleShortVersionString</key><string>1.0.0</string></dict></plist>",
        )
        .ok()?;

        let f = File::create(root.join("release.zip")).ok()?;
        let mut zw = ZipWriter::new(f);
        let opts = SimpleFileOptions::default();
        zw.start_file("ClipboardX.app/Contents/MacOS/ClipboardX", opts)
            .ok()?;
        zw.write_all(b"v2").ok()?;
        zw.start_file("ClipboardX.app/Contents/Info.plist", opts)
            .ok()?;
        zw.write_all(
            b"<plist><dict><key>CFBundleIdentifier</key><string>dev.clipboardx.app</string><key>CFBundleShortVersionString</key><string>2.0.0</string></dict></plist>",
        )
        .ok()?;
        zw.finish().ok()?;
        Some((root, installed))
    }

    #[test]
    fn reclaims_unclaimed_and_ready_stages_on_drop_and_next_startup() {
        let (root, installed) = build_stage_fixture().expect("create bundle fixture");
        let exe = installed.join("Contents").join("MacOS").join("ClipboardX");
        let zip = root.join("release.zip");

        let staged_drop =
            stage_bundle_with_verifier(&zip, &exe, "2.0.0", |_, s, v| verify_bundle_metadata(s, v))
                .expect("stage bundle");
        let drop_path = staged_drop.path().to_path_buf();
        let clone_arc = Arc::clone(&staged_drop);
        drop(staged_drop);
        assert!(drop_path.exists());
        drop(clone_arc);
        assert!(!drop_path.exists());

        let abandoned =
            stage_bundle_with_verifier(&zip, &exe, "2.0.0", |_, s, v| verify_bundle_metadata(s, v))
                .expect("stage bundle");
        assert!(claim_stage(abandoned.path()).is_ok());
        let orphan = abandoned.path().to_path_buf();
        drop(abandoned);
        assert!(unclaim_stage(&orphan).is_ok());

        let claimed =
            stage_bundle_with_verifier(&zip, &exe, "2.0.0", |_, s, v| verify_bundle_metadata(s, v))
                .expect("stage bundle");
        assert!(claim_stage(claimed.path()).is_ok());
        let installer_lock = activate_stage(&installed, claimed.path());
        assert!(installer_lock.is_ok());
        assert!(set_startup_state(claimed.path(), StartupState::Ready).is_ok());
        let claimed_dir = claimed.path().parent().map(Path::to_path_buf);
        drop(claimed);

        assert!(discard_abandoned_downloads(&installed).is_ok());
        assert!(!orphan.exists());
        assert!(claimed_dir.as_deref().is_some_and(Path::exists));

        drop(installer_lock);
        assert!(discard_abandoned_downloads(&installed).is_ok());
        assert!(claimed_dir.as_deref().is_some_and(|d| !d.exists()));
        assert!(active_staged_bundle(&installed).ok().flatten().is_none());

        let _ = fs::remove_dir_all(&root);
    }
}
