//! Unconditional cross-platform update lifecycle facade.
//!
//! Coordinates installation strategy detection, detached helper CLI dispatch, RAII file-lock
//! startup health sessions, recovery notice persistence, and atomic update application across
//! Windows, macOS `.app` bundles, Linux AppImage, and read-only or package-managed environments.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use cbx_domain::{OsKind, SelfUpdateStrategy, UpdaterError};
use cbx_platform_shared::SystemBackend;
use serde::{Deserialize, Serialize};

use crate::installer::{
    StagedUpdate, apply_atomic_binary_replacement, backup_path_for, cleanup_stale_backup,
    is_directory_writable,
};
use crate::macos_bundle::{self, STARTUP_CONFIRM_TIMEOUT};

const RECOVERY_NOTICE_FILE: &str = "update-recovery.json";
const STARTUP_SESSION_LOCK_FILE: &str = "update-session.lock";

/// Maximum startup health window (60 seconds) before an unconfirmed upgrade transaction times out.
pub const STARTUP_HEALTH_TIMEOUT: Duration = STARTUP_CONFIRM_TIMEOUT;

/// Standardized cross-platform outcome returned by [`apply_staged_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateApplyOutcome {
    /// Target executable or AppImage was atomically swapped on disk at `relaunch_target`; the
    /// owning host process must release all single-instance/session/log locks and spawn
    /// `relaunch_target` on exit.
    SwappedPendingExitRelaunch { relaunch_target: PathBuf },
    /// No staged update was ready to apply in the current state.
    NoStagedUpdateReady,
    /// Handed off to a detached installer helper (macOS `.app` bundle transaction or Windows MSI);
    /// current process tree must exit cleanly without self-relaunching so the helper takes over.
    HandoffToHelper,
    /// Current environment is read-only or sandboxed (`SelfUpdateStrategy::ExternalManual`);
    /// opened the official release page in the OS browser for manual update.
    OpenedExternalDownload { release_url: String },
}

impl UpdateApplyOutcome {
    /// Returns `true` when the current process should initiate a graceful exit so either the
    /// post-lock-release relaunch path or detached installer helper can take over.
    pub const fn should_exit_current_process(&self) -> bool {
        matches!(
            self,
            Self::SwappedPendingExitRelaunch { .. } | Self::HandoffToHelper
        )
    }
}

/// Persistent recovery notice recorded when a failed update could not safely roll back
/// because the new version had already started opening user databases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRecoveryNotice {
    pub error_message: String,
    pub retained_previous_path: PathBuf,
}

impl UpdateRecoveryNotice {
    /// Reveals the retained previous application copy inside the OS file manager.
    pub fn reveal_retained_backup(&self, system: &dyn SystemBackend) -> Result<(), UpdaterError> {
        system
            .reveal_file_in_os(&self.retained_previous_path.to_string_lossy())
            .map_err(|err| UpdaterError::install(err.to_string()))
    }
}

/// Exclusive file lock handle synchronizing an exiting primary process with a detached updater.
///
/// Holds the open [`File`] descriptor and explicitly calls [`File::unlock`] on [`Drop`] so the
/// kernel lock releases immediately even when background threads spawn child processes.
#[derive(Debug)]
pub struct UpdateSessionLock {
    data_dir: PathBuf,
    file: File,
}

impl Drop for UpdateSessionLock {
    fn drop(&mut self) {
        crate::fault_log::unlock(&self.file, "startup session lock drop");
    }
}

pub fn try_acquire_update_session_lock(data_dir: &Path) -> Option<UpdateSessionLock> {
    let lock = acquire_installer_session_lock(data_dir)?;
    (!crate::windows_msi::startup_blocked(data_dir)).then_some(lock)
}

pub(crate) fn acquire_installer_session_lock(data_dir: &Path) -> Option<UpdateSessionLock> {
    let file = open_and_lock_session_file(data_dir)?;
    Some(UpdateSessionLock {
        data_dir: data_dir.to_path_buf(),
        file,
    })
}

/// Detects the active self-update installation strategy for the currently running executable.
pub fn detect_self_update_strategy() -> SelfUpdateStrategy {
    let Ok(current_exe) = std::env::current_exe() else {
        return SelfUpdateStrategy::ExternalManual;
    };
    detect_self_update_strategy_for(&current_exe)
}

/// Detects the self-update installation strategy for a specific executable path in the active OS.
pub fn detect_self_update_strategy_for(exe_path: &Path) -> SelfUpdateStrategy {
    detect_self_update_strategy_for_os(OsKind::from_std_env(), exe_path)
}

/// Detects the self-update installation strategy for `exe_path` under `os`.
pub fn detect_self_update_strategy_for_os(os: OsKind, exe_path: &Path) -> SelfUpdateStrategy {
    match os {
        OsKind::Windows => detect_windows_strategy(exe_path),
        OsKind::MacOs => detect_macos_strategy(exe_path),
        OsKind::Linux => {
            let flatpak_info_exists = Path::new("/.flatpak-info").exists();
            let flatpak_id = std::env::var_os("FLATPAK_ID");
            let snap = std::env::var_os("SNAP");
            let appimage = std::env::var_os("APPIMAGE").map(PathBuf::from);
            detect_linux_strategy(
                exe_path,
                flatpak_info_exists,
                flatpak_id.as_deref(),
                snap.as_deref(),
                appimage.as_deref(),
            )
        }
    }
}

fn detect_windows_strategy(exe_path: &Path) -> SelfUpdateStrategy {
    let Some(parent) = exe_path.parent() else {
        return SelfUpdateStrategy::ExternalManual;
    };
    if is_directory_writable(parent) {
        SelfUpdateStrategy::AtomicBinarySwap
    } else {
        SelfUpdateStrategy::ExternalManual
    }
}

fn detect_macos_strategy(exe_path: &Path) -> SelfUpdateStrategy {
    if macos_bundle::is_app_translocated(exe_path) {
        return SelfUpdateStrategy::ExternalManual;
    }
    let Ok(bundle) = macos_bundle::installed_bundle(exe_path) else {
        return SelfUpdateStrategy::ExternalManual;
    };
    detect_macos_bundle_strategy(&bundle)
}

fn detect_macos_bundle_strategy(bundle_path: &Path) -> SelfUpdateStrategy {
    if macos_bundle::is_app_translocated(bundle_path) {
        return SelfUpdateStrategy::ExternalManual;
    }
    let Some(parent) = bundle_path.parent() else {
        return SelfUpdateStrategy::ExternalManual;
    };
    if is_directory_writable(parent) {
        SelfUpdateStrategy::MacOsAppBundleTransaction
    } else {
        SelfUpdateStrategy::ExternalManual
    }
}

fn detect_linux_strategy(
    exe_path: &Path,
    flatpak_info_exists: bool,
    flatpak_id: Option<&OsStr>,
    snap: Option<&OsStr>,
    appimage: Option<&Path>,
) -> SelfUpdateStrategy {
    let has_non_empty = |val: Option<&OsStr>| val.is_some_and(|v| !v.is_empty());
    if flatpak_info_exists || has_non_empty(flatpak_id) || has_non_empty(snap) {
        return SelfUpdateStrategy::ExternalManual;
    }

    if let Some(appimage_path) = appimage.filter(|p| !p.as_os_str().is_empty()) {
        return if is_writable_appimage_target(appimage_path) {
            SelfUpdateStrategy::LinuxAppImageSwap
        } else {
            SelfUpdateStrategy::ExternalManual
        };
    }

    // Never attempt to overwrite an extracted binary inside an AppImage FUSE mount or system package prefix.
    let raw = exe_path.to_string_lossy();
    if raw.contains("/.mount_")
        || exe_path.starts_with("/usr")
        || exe_path.starts_with("/bin")
        || exe_path.starts_with("/sbin")
        || exe_path.starts_with("/nix/store")
    {
        return SelfUpdateStrategy::ExternalManual;
    }

    // A writable non-AppImage install comes from the release `.tar.gz` and updates from it.
    let Some(parent) = exe_path.parent() else {
        return SelfUpdateStrategy::ExternalManual;
    };
    if is_directory_writable(parent) {
        SelfUpdateStrategy::LinuxTarballSwap
    } else {
        SelfUpdateStrategy::ExternalManual
    }
}

fn is_writable_appimage_target(appimage_path: &Path) -> bool {
    let Ok(meta) = fs::metadata(appimage_path) else {
        return false;
    };
    if !meta.is_file() || meta.permissions().readonly() {
        return false;
    }
    appimage_path.parent().is_some_and(is_directory_writable)
}

/// Intercepts internal updater helper CLI arguments (such as `--install-macos-update`)
/// before single-instance lock acquisition.
///
/// - Returns `Some(exit_code)` if the current process was spawned as an internal update helper;
///   the caller must exit immediately with that code.
/// - Returns `None` for normal application launches.
pub fn handle_updater_cli_args(args: &[String], system: &dyn SystemBackend) -> Option<ExitCode> {
    if let Some(exit) = crate::windows_msi::handle_cli(args, system) {
        return Some(exit);
    }
    let parsed = macos_bundle::parse_install_cli_args(args)?;
    if !OsKind::from_std_env().is_macos() {
        tracing::error!("macOS bundle installer helper invoked on non-macOS platform");
        return Some(ExitCode::FAILURE);
    }

    let staged = parsed.staged.as_deref().map(OsStr::new);
    let version = parsed.version.as_deref().map(OsStr::new);
    let locale = parsed.locale.as_deref().map(OsStr::new);
    match macos_bundle::run_installer(staged, version, locale, parsed.data_dir.as_deref(), system) {
        Ok(()) => Some(ExitCode::SUCCESS),
        Err(err) => {
            tracing::error!(error = %err, "ClipboardX application update failed");
            Some(ExitCode::FAILURE)
        }
    }
}

/// Intercepts internal updater helper CLI arguments using a caller-provided single-instance lock probe.
pub fn handle_updater_cli_args_with_lock<L>(
    args: &[String],
    system: &dyn SystemBackend,
    acquire_lock: impl FnMut() -> Option<L>,
) -> Option<ExitCode> {
    let parsed = macos_bundle::parse_install_cli_args(args)?;
    if !OsKind::from_std_env().is_macos() {
        tracing::error!("macOS bundle installer helper invoked on non-macOS platform");
        return Some(ExitCode::FAILURE);
    }

    let staged = parsed.staged.as_deref().map(OsStr::new);
    let version = parsed.version.as_deref().map(OsStr::new);
    let locale = parsed.locale.as_deref().map(OsStr::new);
    match macos_bundle::run_installer_with_lock(
        staged,
        version,
        locale,
        parsed.data_dir.as_deref(),
        system,
        acquire_lock,
    ) {
        Ok(()) => Some(ExitCode::SUCCESS),
        Err(err) => {
            tracing::error!(error = %err, "ClipboardX application update failed");
            Some(ExitCode::FAILURE)
        }
    }
}

/// Cross-platform RAII startup session guard returned by [`begin_startup_session`].
///
/// Retains an open, locked [`File`] handle (`update-session.lock`) throughout the process session
/// and explicitly invokes [`File::unlock`] on [`Drop`], while coordinating post-update backup
/// cleanup, startup-confirmation handoff (`OpeningData` -> `Ready` / `FailedBeforeData`) with a
/// 60-second startup health window, and one-shot crash-recovery notices without platform-conditional
/// compilation in callers.
#[derive(Debug)]
pub struct UpdateStartupGuard {
    data_dir: PathBuf,
    recovery_notice: Option<UpdateRecoveryNotice>,
    abort_startup: bool,
    finalized: bool,
    previous_bundle: Option<PathBuf>,
    pending_backup_cleanup_paths: Vec<PathBuf>,
    session_lock: Option<UpdateSessionLock>,
    started_at: Instant,
}

impl UpdateStartupGuard {
    /// Returns `true` when the process was invoked with a forged or mismatched update startup
    /// handoff argument and must abort startup immediately.
    pub const fn should_abort_startup(&self) -> bool {
        self.abort_startup
    }

    /// Returns `true` when startup health confirmation has exceeded [`STARTUP_HEALTH_TIMEOUT`] (60s).
    pub fn is_startup_timed_out(&self) -> bool {
        !self.finalized && self.started_at.elapsed() >= STARTUP_HEALTH_TIMEOUT
    }

    /// Returns `true` when this startup guard currently holds the exclusive session file lock.
    pub const fn holds_session_lock(&self) -> bool {
        self.session_lock.is_some()
    }

    /// Explicitly unlocks and closes the session lock file before exiting for a helper handoff.
    pub fn release_session_lock(&mut self) {
        drop(self.session_lock.take());
    }

    /// Marks the boundary right before opening encrypted databases and running schema migrations.
    ///
    /// Transitions any active bundle transaction to `StartupState::OpeningData`, preventing
    /// automatic rollback after database migrations have started.
    pub fn mark_opening_data(&mut self) -> Result<(), UpdaterError> {
        if self.abort_startup || self.session_lock.is_none() {
            return Err(UpdaterError::install(
                "ClipboardX update session is unavailable for data initialization".to_owned(),
            ));
        }
        if self.is_startup_timed_out() {
            return Err(UpdaterError::install(format!(
                "ClipboardX startup exceeded {}s health deadline before opening databases",
                STARTUP_HEALTH_TIMEOUT.as_secs()
            )));
        }
        if let Some(previous) = self.previous_bundle.as_deref() {
            macos_bundle::set_startup_state(previous, macos_bundle::StartupState::OpeningData)?;
        }
        Ok(())
    }

    /// Returns whether any tracked executable or AppImage path currently has an on-disk `.old`
    /// backup awaiting post-handshake cleanup.
    pub fn has_pending_backup_cleanup(&self) -> bool {
        self.pending_backup_cleanup_paths
            .iter()
            .any(|path| backup_path_for(path).exists())
    }

    /// Confirms that the desktop UI and core runtime finished initializing cleanly.
    ///
    /// On Windows and Linux, leftover `.old` executable backups from a prior in-place upgrade
    /// are reclaimed only here—after storage, core engine, and UI initialization succeed—
    /// so an early startup failure preserves `.old` intact for recovery.
    pub fn confirm_startup_ready(&mut self) {
        if self.finalized || self.abort_startup || self.session_lock.is_none() {
            return;
        }
        self.finalized = true;
        for path in self.pending_backup_cleanup_paths.drain(..) {
            cleanup_stale_backup(&path);
        }
        if let Some(previous) = self.previous_bundle.as_deref()
            && let Err(err) =
                macos_bundle::set_startup_state(previous, macos_bundle::StartupState::Ready)
        {
            tracing::error!(error = %err, "could not confirm ClipboardX upgrade startup");
        }
    }

    /// Reports a fatal startup error so an active update transaction can either roll back safely
    /// (if databases have not yet been opened) or retain the recovery copy with diagnostics.
    pub fn mark_startup_failed(&mut self, reason: &str) {
        if self.finalized || self.abort_startup || self.session_lock.is_none() {
            return;
        }
        self.finalized = true;
        if let Some(previous) = self.previous_bundle.as_deref() {
            if let Err(err) = macos_bundle::record_startup_error(previous, reason) {
                tracing::warn!(error = %err, "could not record ClipboardX startup error");
            }
            if matches!(
                macos_bundle::startup_state(previous),
                Ok(macos_bundle::StartupState::Waiting)
            ) && let Err(err) = macos_bundle::set_startup_state(
                previous,
                macos_bundle::StartupState::FailedBeforeData,
            ) {
                tracing::error!(error = %err, "could not report ClipboardX startup failure");
            }
        }
    }

    /// Consumes any pending crash-recovery notice recorded by a previous failed update,
    /// clearing the persisted marker file so it is shown only once.
    pub fn take_recovery_notice(&mut self) -> Option<UpdateRecoveryNotice> {
        if self.abort_startup || self.session_lock.is_none() {
            return None;
        }
        let notice = self.recovery_notice.take()?;
        crate::fault_log::remove_file(
            &recovery_notice_path(&self.data_dir),
            "recovery notice clear",
        );
        Some(notice)
    }
}

impl Drop for UpdateStartupGuard {
    fn drop(&mut self) {
        if !self.finalized && !self.abort_startup {
            self.mark_startup_failed("ClipboardX exited unexpectedly before confirming startup");
        }
        self.release_session_lock();
    }
}

/// Initializes the updater startup session right after single-instance lock acquisition:
///
/// - Acquires and retains the open `update-session.lock` file descriptor with RAII `File::unlock()`.
/// - Windows / Linux: records current executable and AppImage paths so leftover `.old` backups
///   are deferred for cleanup until [`UpdateStartupGuard::confirm_startup_ready`] succeeds.
/// - macOS: reclaims abandoned download stages and dangling `active` references, discovers any
///   in-flight bundle replacement transaction, and validates `--start-macos-update` arguments.
/// - All platforms: loads any persisted crash-recovery notice from `data_dir`.
pub fn begin_startup_session(data_dir: &Path) -> UpdateStartupGuard {
    begin_startup_session_for_runtime(data_dir, try_acquire_update_session_lock(data_dir))
}

/// Initializes startup using the lock already acquired before data-directory reconciliation.
pub fn begin_locked_startup_session(
    data_dir: &Path,
    lock: UpdateSessionLock,
) -> UpdateStartupGuard {
    let lock = (lock.data_dir == data_dir).then_some(lock);
    begin_startup_session_for_runtime(data_dir, lock)
}

fn begin_startup_session_for_runtime(
    data_dir: &Path,
    lock: Option<UpdateSessionLock>,
) -> UpdateStartupGuard {
    let os = OsKind::from_std_env();
    let current_exe = std::env::current_exe().ok();
    let appimage_env = std::env::var_os("APPIMAGE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    build_startup_guard(
        data_dir,
        os,
        current_exe.as_deref(),
        appimage_env.as_deref(),
        lock,
    )
}

#[cfg(test)]
fn begin_startup_session_with_paths(
    data_dir: &Path,
    os: OsKind,
    current_exe: Option<&Path>,
    appimage_env: Option<&Path>,
) -> UpdateStartupGuard {
    build_startup_guard(
        data_dir,
        os,
        current_exe,
        appimage_env,
        try_acquire_update_session_lock(data_dir),
    )
}

fn build_startup_guard(
    data_dir: &Path,
    os: OsKind,
    current_exe: Option<&Path>,
    appimage_env: Option<&Path>,
    session_lock: Option<UpdateSessionLock>,
) -> UpdateStartupGuard {
    if session_lock.is_none() {
        return UpdateStartupGuard {
            data_dir: data_dir.to_path_buf(),
            recovery_notice: None,
            abort_startup: true,
            finalized: false,
            previous_bundle: None,
            pending_backup_cleanup_paths: Vec::new(),
            session_lock,
            started_at: Instant::now(),
        };
    }
    let recovery_notice = load_recovery_notice(data_dir);

    if !os.is_macos() {
        let mut pending_backup_cleanup_paths = Vec::new();
        if let Some(exe) = current_exe {
            pending_backup_cleanup_paths.push(exe.to_path_buf());
            if os.is_linux() {
                let legacy_daemon = exe.with_file_name("clipboardx-daemon");
                if !pending_backup_cleanup_paths
                    .iter()
                    .any(|p| p == &legacy_daemon)
                {
                    pending_backup_cleanup_paths.push(legacy_daemon);
                }
            }
        }
        if os.is_linux()
            && let Some(appimage) = appimage_env
            && !pending_backup_cleanup_paths.iter().any(|p| p == appimage)
        {
            pending_backup_cleanup_paths.push(appimage.to_path_buf());
        }
        // A snapshot created later belongs to the next launch, not this handshake.
        pending_backup_cleanup_paths.retain(|path| backup_path_for(path).is_file());

        return UpdateStartupGuard {
            data_dir: data_dir.to_path_buf(),
            recovery_notice,
            abort_startup: false,
            finalized: false,
            previous_bundle: None,
            pending_backup_cleanup_paths,
            session_lock,
            started_at: Instant::now(),
        };
    }

    let args: Vec<OsString> = std::env::args_os().collect();
    let requested_stage = macos_bundle::parse_start_cli_arg(&args);

    let installed = current_exe.and_then(|exe| macos_bundle::installed_bundle(exe).ok());

    if let Some(installed) = installed.as_deref()
        && let Err(err) = macos_bundle::discard_abandoned_downloads(installed)
    {
        tracing::warn!(error = %err, "could not check for abandoned ClipboardX updates");
    }

    let (previous_bundle, abort_startup) =
        authorize_macos_startup(installed.as_deref(), requested_stage.as_deref());
    if abort_startup {
        tracing::error!("invalid ClipboardX update startup request");
    }

    UpdateStartupGuard {
        data_dir: data_dir.to_path_buf(),
        recovery_notice,
        abort_startup,
        finalized: false,
        previous_bundle,
        pending_backup_cleanup_paths: Vec::new(),
        session_lock,
        started_at: Instant::now(),
    }
}

/// Checks a pending macOS helper handoff before the startup path may migrate data directories.
pub fn allows_update_startup_handoff() -> bool {
    if !OsKind::from_std_env().is_macos() {
        return true;
    }
    let args: Vec<OsString> = std::env::args_os().collect();
    let requested = macos_bundle::parse_start_cli_arg(&args);
    let installed = std::env::current_exe()
        .ok()
        .and_then(|exe| macos_bundle::installed_bundle(&exe).ok());
    !authorize_macos_startup(installed.as_deref(), requested.as_deref()).1
}

pub(crate) fn authorize_macos_startup(
    installed: Option<&Path>,
    requested_stage: Option<&Path>,
) -> (Option<PathBuf>, bool) {
    let Some(installed) = installed else {
        return (None, requested_stage.is_some());
    };
    let stage = match macos_bundle::active_staged_bundle(installed) {
        Ok(stage) => stage,
        Err(err) => {
            tracing::warn!(error = %err, "could not locate the active ClipboardX update");
            return (None, true);
        }
    };
    let Some(stage) = stage else {
        return (None, requested_stage.is_some());
    };
    match crate::macos_stage::installer_is_running(&stage) {
        Ok(false) => (None, requested_stage.is_some()),
        Ok(true)
            if requested_stage == Some(stage.as_path())
                && matches!(
                    macos_bundle::startup_state(&stage),
                    Ok(macos_bundle::StartupState::Waiting)
                ) =>
        {
            (Some(stage), false)
        }
        Ok(true) | Err(_) => (None, true),
    }
}

fn open_and_lock_session_file(data_dir: &Path) -> Option<File> {
    crate::fault_log::create_dir_all(data_dir, "startup session lock dir");
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data_dir.join(STARTUP_SESSION_LOCK_FILE))
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// Applies an opaque, verified [`StagedUpdate`] using the detected cross-platform strategy:
///
/// - Windows: launches `.msi` installers or atomically swaps the portable executable and relaunches.
/// - macOS: hands off to the detached `.app` bundle transaction helper.
/// - Linux AppImage: atomically swaps `$APPIMAGE` (preserving executable permissions) and relaunches.
/// - Linux user-writable binary: atomically swaps the current executable and relaunches.
/// - Read-only / sandboxed (`ExternalManual`): opens the release webpage via `system` for manual download.
struct ApplyEnv<'a> {
    data_dir: &'a Path,
    current_exe: &'a Path,
    strategy: SelfUpdateStrategy,
    appimage_path: Option<&'a Path>,
}

pub fn apply_staged_update(
    staged: StagedUpdate,
    data_dir: &Path,
    system: &dyn SystemBackend,
) -> Result<UpdateApplyOutcome, UpdaterError> {
    let current_exe =
        std::env::current_exe().map_err(|err| UpdaterError::install(err.to_string()))?;
    let strategy = detect_self_update_strategy_for(&current_exe);
    let appimage_override = std::env::var_os("APPIMAGE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    apply_staged_update_with(
        staged,
        ApplyEnv {
            data_dir,
            current_exe: &current_exe,
            strategy,
            appimage_path: appimage_override.as_deref(),
        },
        system,
        |url| {
            system
                .open_external_url(url)
                .map_err(|err| UpdaterError::install(err.to_string()))
        },
    )
}

fn apply_staged_update_with(
    staged: StagedUpdate,
    env: ApplyEnv<'_>,
    system: &dyn SystemBackend,
    open_url: impl Fn(&str) -> Result<(), UpdaterError>,
) -> Result<UpdateApplyOutcome, UpdaterError> {
    let data_dir = env.data_dir;
    let current_exe = env.current_exe;
    let strategy = env.strategy;
    let appimage_path = env.appimage_path;
    let result = (|| {
        if !matches!(strategy, SelfUpdateStrategy::ExternalManual) {
            staged.verify_executable_integrity()?;
        }
        match strategy {
            SelfUpdateStrategy::ExternalManual => {
                let release_url = staged.release_url().trim().to_owned();
                if release_url.is_empty() {
                    return Err(UpdaterError::install(
                        "current installation is read-only and no release URL is available"
                            .to_owned(),
                    ));
                }
                open_url(&release_url)?;
                Ok(UpdateApplyOutcome::OpenedExternalDownload { release_url })
            }
            SelfUpdateStrategy::MacOsAppBundleTransaction => {
                let bundle = staged.macos_bundle().ok_or_else(|| {
                    UpdaterError::install(
                        "staged update does not contain a macOS .app bundle".to_owned(),
                    )
                })?;
                let locale = staged.locale().unwrap_or("en-US");
                macos_bundle::handoff(
                    current_exe,
                    bundle.path(),
                    staged.version(),
                    locale,
                    Some(data_dir),
                    system,
                )?;
                Ok(UpdateApplyOutcome::HandoffToHelper)
            }
            SelfUpdateStrategy::LinuxAppImageSwap => {
                let target_appimage = appimage_path
                    .filter(|p| !p.as_os_str().is_empty())
                    .ok_or_else(|| {
                        UpdaterError::install(
                            "APPIMAGE environment variable is missing for AppImage update"
                                .to_owned(),
                        )
                    })?;
                let staged_binary = staged.executable_path().ok_or_else(|| {
                    UpdaterError::install(
                        "staged update is missing AppImage binary payload".to_owned(),
                    )
                })?;
                apply_atomic_binary_replacement(staged_binary, target_appimage)?;
                Ok(UpdateApplyOutcome::SwappedPendingExitRelaunch {
                    relaunch_target: target_appimage.to_path_buf(),
                })
            }
            SelfUpdateStrategy::LinuxTarballSwap => {
                let staged_binary = staged.executable_path().ok_or_else(|| {
                    UpdaterError::install("staged update is missing tarball executable".to_owned())
                })?;
                let target_exe = crate::installer::canonical_linux_tarball_target(current_exe);
                apply_atomic_binary_replacement(staged_binary, &target_exe)?;
                Ok(UpdateApplyOutcome::SwappedPendingExitRelaunch {
                    relaunch_target: target_exe,
                })
            }
            SelfUpdateStrategy::AtomicBinarySwap => {
                let staged_binary = staged.executable_path().ok_or_else(|| {
                    UpdaterError::install("staged update is missing executable payload".to_owned())
                })?;
                if OsKind::from_std_env().is_windows() && is_windows_msi_installer(staged_binary) {
                    crate::windows_msi::handoff(&staged, current_exe, data_dir, system)?;
                    return Ok(UpdateApplyOutcome::HandoffToHelper);
                }
                apply_atomic_binary_replacement(staged_binary, current_exe)?;
                Ok(UpdateApplyOutcome::SwappedPendingExitRelaunch {
                    relaunch_target: current_exe.to_path_buf(),
                })
            }
        }
    })();
    staged.discard_executable_stage();
    result
}

fn is_windows_msi_installer(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("msi"))
        || crate::installer::has_msi_ole2_magic(path)
}

fn recovery_notice_path(data_dir: &Path) -> PathBuf {
    data_dir.join(RECOVERY_NOTICE_FILE)
}

pub(crate) fn persist_recovery_notice(data_dir: &Path, error_message: &str, previous_path: &Path) {
    if let Err(err) = fs::create_dir_all(data_dir) {
        tracing::warn!(error = %err, "could not create data directory for update recovery notice");
        return;
    }
    let notice = UpdateRecoveryNotice {
        error_message: error_message.to_owned(),
        retained_previous_path: previous_path.to_path_buf(),
    };
    let Ok(json) = serde_json::to_vec_pretty(&notice) else {
        return;
    };
    if let Err(err) = fs::write(recovery_notice_path(data_dir), json) {
        tracing::warn!(error = %err, "could not persist update recovery notice");
    }
}

fn load_recovery_notice(data_dir: &Path) -> Option<UpdateRecoveryNotice> {
    let path = recovery_notice_path(data_dir);
    let raw = fs::read(&path).ok()?;
    match serde_json::from_slice::<UpdateRecoveryNotice>(&raw) {
        Ok(notice) => Some(notice),
        Err(err) => {
            tracing::warn!(error = %err, "discarding malformed update recovery notice");
            crate::fault_log::remove_file(&path, "malformed recovery notice cleanup");
            None
        }
    }
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;
