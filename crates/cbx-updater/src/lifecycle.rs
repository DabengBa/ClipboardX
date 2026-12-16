//! Unconditional cross-platform update lifecycle facade.
//!
//! Coordinates installation strategy detection, detached helper CLI dispatch, RAII file-lock
//! startup health sessions, recovery notice persistence, and atomic update application across
//! Windows, macOS `.app` bundles, Linux AppImage, and read-only or package-managed environments.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use cbx_model::{OsKind, SelfUpdateStrategy, UpdaterError};
use cbx_platform_shared::SystemBackend;
use serde::{Deserialize, Serialize};

use crate::installer::{
    StagedUpdate, apply_atomic_binary_replacement, cleanup_stale_backup, is_directory_writable,
};
use crate::macos_bundle::{self, STARTUP_CONFIRM_TIMEOUT};

const RECOVERY_NOTICE_FILE: &str = "update-recovery.json";
const STARTUP_SESSION_LOCK_FILE: &str = "update-session.lock";

/// Maximum startup health window (60 seconds) before an unconfirmed upgrade transaction times out.
pub const STARTUP_HEALTH_TIMEOUT: Duration = STARTUP_CONFIRM_TIMEOUT;

/// Standardized cross-platform outcome returned by [`apply_staged_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateApplyOutcome {
    /// New executable or AppImage replaced atomically and relaunched; current process should exit.
    Relaunched,
    /// New executable or AppImage replaced atomically, but spawning the new process failed;
    /// UI should prompt the user to reopen ClipboardX manually.
    AppliedManualRestartRequired,
    /// Handed off to a detached installer helper (macOS `.app` bundle transaction or Windows MSI);
    /// current process should exit immediately to release locks.
    HandoffToHelper,
    /// Current environment is read-only or sandboxed (`SelfUpdateStrategy::ExternalManual`);
    /// opened the official release page in the OS browser for manual update.
    OpenedExternalDownload { release_url: String },
}

impl UpdateApplyOutcome {
    /// Returns `true` when the current process should initiate a graceful exit so the
    /// replacement binary or detached installer helper can take over.
    pub const fn should_exit_current_process(&self) -> bool {
        matches!(self, Self::Relaunched | Self::HandoffToHelper)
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
            .map_err(|err| UpdaterError::Install(err.to_string()))
    }
}

/// Exclusive file lock handle synchronizing an exiting primary process with a detached updater.
///
/// Holds the open [`File`] descriptor and explicitly calls [`File::unlock`] on [`Drop`] so the
/// kernel lock releases immediately even when background threads spawn child processes.
#[derive(Debug)]
pub(crate) struct SessionFileLock(File);

impl Drop for SessionFileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(crate) fn try_acquire_session_lock(data_dir: &Path) -> Option<SessionFileLock> {
    open_and_lock_session_file(data_dir).map(SessionFileLock)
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

    let Some(parent) = exe_path.parent() else {
        return SelfUpdateStrategy::ExternalManual;
    };
    if is_linux_dual_binary_dir(exe_path, |candidate| candidate.is_file()) {
        // Never overwrite a dual-binary `.tar.gz` installation (`clipboardx` + `clipboardx-daemon`)
        // with a single-file AppImage; defer to manual package upgrade to keep IPC schemas in lockstep.
        return SelfUpdateStrategy::ExternalManual;
    }
    if is_directory_writable(parent) {
        SelfUpdateStrategy::AtomicBinarySwap
    } else {
        SelfUpdateStrategy::ExternalManual
    }
}

/// Returns `true` when `exe_path` belongs to a dual-binary Linux tarball directory containing
/// sibling `clipboardx` and `clipboardx-daemon` executables.
pub fn is_linux_dual_binary_dir(exe_path: &Path, sibling_exists: impl Fn(&Path) -> bool) -> bool {
    let Some(name) = exe_path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let sibling_name = if name.ends_with("-daemon") {
        name.trim_end_matches("-daemon").to_owned()
    } else {
        format!("{name}-daemon")
    };
    if sibling_name.is_empty() {
        return false;
    }
    let sibling = exe_path.with_file_name(sibling_name);
    sibling_exists(&sibling)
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
    session_lock: Option<File>,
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
        if let Some(lock_file) = self.session_lock.take() {
            let _ = lock_file.unlock();
        }
    }

    /// Marks the boundary right before opening encrypted databases and running schema migrations.
    ///
    /// Transitions any active bundle transaction to `StartupState::OpeningData`, preventing
    /// automatic rollback after database migrations have started.
    pub fn mark_opening_data(&mut self) -> Result<(), UpdaterError> {
        if self.abort_startup {
            return Err(UpdaterError::Install(
                "invalid ClipboardX update startup request".to_owned(),
            ));
        }
        if self.is_startup_timed_out() {
            return Err(UpdaterError::Install(format!(
                "ClipboardX startup exceeded {}s health deadline before opening databases",
                STARTUP_HEALTH_TIMEOUT.as_secs()
            )));
        }
        if let Some(previous) = self.previous_bundle.as_deref() {
            macos_bundle::set_startup_state(previous, macos_bundle::StartupState::OpeningData)?;
        }
        Ok(())
    }

    /// Confirms that the desktop UI and core runtime finished initializing cleanly.
    pub fn confirm_startup_ready(&mut self) {
        if self.finalized {
            return;
        }
        self.finalized = true;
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
        if self.finalized {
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
        let notice = self.recovery_notice.take()?;
        let _ = fs::remove_file(recovery_notice_path(&self.data_dir));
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
/// - Windows / Linux: cleans up leftover `.old` executable and AppImage backups.
/// - macOS: reclaims abandoned download stages and dangling `active` references, discovers any
///   in-flight bundle replacement transaction, and validates `--start-macos-update` arguments.
/// - All platforms: loads any persisted crash-recovery notice from `data_dir`.
pub fn begin_startup_session(data_dir: &Path) -> UpdateStartupGuard {
    let session_lock = open_and_lock_session_file(data_dir);
    let recovery_notice = load_recovery_notice(data_dir);
    let os = OsKind::from_std_env();

    if !os.is_macos() {
        if let Ok(current_exe) = std::env::current_exe() {
            cleanup_stale_backup(&current_exe);
        }
        if os.is_linux()
            && let Some(appimage) = std::env::var_os("APPIMAGE").filter(|v| !v.is_empty())
        {
            cleanup_stale_backup(Path::new(&appimage));
        }

        return UpdateStartupGuard {
            data_dir: data_dir.to_path_buf(),
            recovery_notice,
            abort_startup: false,
            finalized: false,
            previous_bundle: None,
            session_lock,
            started_at: Instant::now(),
        };
    }

    let args: Vec<OsString> = std::env::args_os().collect();
    let requested_stage = macos_bundle::parse_start_cli_arg(&args);

    let installed = std::env::current_exe()
        .ok()
        .and_then(|exe| macos_bundle::installed_bundle(&exe).ok());

    if let Some(installed) = installed.as_deref()
        && let Err(err) = macos_bundle::discard_abandoned_downloads(installed)
    {
        tracing::warn!(error = %err, "could not check for abandoned ClipboardX updates");
    }

    let previous_bundle = installed.as_deref().and_then(|installed| {
        match macos_bundle::active_staged_bundle(installed) {
            Ok(staged) => staged.filter(|staged| {
                matches!(
                    macos_bundle::startup_state(staged),
                    Ok(macos_bundle::StartupState::Waiting
                        | macos_bundle::StartupState::OpeningData
                        | macos_bundle::StartupState::FailedBeforeData)
                )
            }),
            Err(err) => {
                tracing::warn!(error = %err, "could not locate the active ClipboardX update");
                None
            }
        }
    });

    let abort_startup = requested_stage.is_some() && requested_stage != previous_bundle;
    if abort_startup {
        tracing::error!("invalid ClipboardX update startup request");
    }

    UpdateStartupGuard {
        data_dir: data_dir.to_path_buf(),
        recovery_notice,
        abort_startup,
        finalized: false,
        previous_bundle,
        session_lock,
        started_at: Instant::now(),
    }
}

fn open_and_lock_session_file(data_dir: &Path) -> Option<File> {
    let _ = fs::create_dir_all(data_dir);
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
        std::env::current_exe().map_err(|err| UpdaterError::Install(err.to_string()))?;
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
        |target| spawn_relaunch_process(target, system),
        |url| {
            system
                .open_external_url(url)
                .map_err(|err| UpdaterError::Install(err.to_string()))
        },
    )
}

fn apply_staged_update_with(
    staged: StagedUpdate,
    env: ApplyEnv<'_>,
    system: &dyn SystemBackend,
    relaunch: impl Fn(&Path) -> bool,
    open_url: impl Fn(&str) -> Result<(), UpdaterError>,
) -> Result<UpdateApplyOutcome, UpdaterError> {
    let data_dir = env.data_dir;
    let current_exe = env.current_exe;
    let strategy = env.strategy;
    let appimage_path = env.appimage_path;
    match strategy {
        SelfUpdateStrategy::ExternalManual => {
            let release_url = staged.release_url().trim().to_owned();
            if release_url.is_empty() {
                return Err(UpdaterError::Install(
                    "current installation is read-only and no release URL is available".to_owned(),
                ));
            }
            open_url(&release_url)?;
            Ok(UpdateApplyOutcome::OpenedExternalDownload { release_url })
        }
        SelfUpdateStrategy::MacOsAppBundleTransaction => {
            let bundle = staged.macos_bundle().ok_or_else(|| {
                UpdaterError::Install(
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
                    UpdaterError::Install(
                        "APPIMAGE environment variable is missing for AppImage update".to_owned(),
                    )
                })?;
            let staged_binary = staged.executable_path().ok_or_else(|| {
                UpdaterError::Install("staged update is missing AppImage binary payload".to_owned())
            })?;
            apply_atomic_binary_replacement(staged_binary, target_appimage)?;
            if relaunch(target_appimage) {
                Ok(UpdateApplyOutcome::Relaunched)
            } else {
                Ok(UpdateApplyOutcome::AppliedManualRestartRequired)
            }
        }
        SelfUpdateStrategy::AtomicBinarySwap => {
            let staged_binary = staged.executable_path().ok_or_else(|| {
                UpdaterError::Install("staged update is missing executable payload".to_owned())
            })?;
            if OsKind::from_std_env().is_windows() && is_windows_msi_installer(staged_binary) {
                launch_windows_msi_installer(staged_binary, system)?;
                return Ok(UpdateApplyOutcome::HandoffToHelper);
            }
            apply_atomic_binary_replacement(staged_binary, current_exe)?;
            if relaunch(current_exe) {
                Ok(UpdateApplyOutcome::Relaunched)
            } else {
                Ok(UpdateApplyOutcome::AppliedManualRestartRequired)
            }
        }
    }
}

fn spawn_relaunch_process(target: &Path, system: &dyn SystemBackend) -> bool {
    let mut cmd = Command::new(target);
    let _ = system;
    cmd.spawn().is_ok()
}

fn is_windows_msi_installer(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("msi"))
        || crate::installer::has_msi_ole2_magic(path)
}

fn launch_windows_msi_installer(
    msi_path: &Path,
    system: &dyn SystemBackend,
) -> Result<(), UpdaterError> {
    let mut cmd = Command::new("msiexec");
    cmd.arg("/i").arg(msi_path);
    system.configure_background_child_command(&mut cmd);
    cmd.spawn()
        .map_err(|err| UpdaterError::Install(format!("failed to launch MSI installer: {err}")))?;
    Ok(())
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
            let _ = fs::remove_file(path);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use cbx_model::{PlatformCapabilities, PlatformError};

    use super::*;

    struct TestSystem {
        revealed: std::sync::Mutex<Vec<String>>,
    }

    impl TestSystem {
        fn new() -> Self {
            Self {
                revealed: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl SystemBackend for TestSystem {
        fn detect_capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities::windows_desktop()
        }

        fn local_utc_offset_seconds(&self) -> i32 {
            0
        }

        fn trim_process_working_set(&self) {}

        fn show_native_confirm_dialog(&self, _: &str, _: &str, _: &str) -> io::Result<bool> {
            Ok(false)
        }

        fn open_external_url(&self, _: &str) -> Result<(), PlatformError> {
            Ok(())
        }

        fn reveal_file_in_os(&self, raw_path: &str) -> Result<(), PlatformError> {
            if let Ok(mut g) = self.revealed.lock() {
                g.push(raw_path.to_owned());
            }
            Ok(())
        }
    }

    fn temp_test_dir(tag: &str) -> PathBuf {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "cbx-lifecycle-{tag}-{}-{stamp}-{id}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn detects_linux_sandbox_appimage_package_manager_and_writable_strategies() {
        let root = temp_test_dir("linux-strategy");
        let appimage = root.join("ClipboardX.AppImage");
        let exe = root.join("clipboardx-app");
        let _ = fs::write(&appimage, b"appimage");
        let _ = fs::write(&exe, b"bin");

        assert_eq!(
            detect_linux_strategy(&exe, true, None, None, Some(&appimage)),
            SelfUpdateStrategy::ExternalManual
        );
        assert_eq!(
            detect_linux_strategy(
                &exe,
                false,
                Some(OsStr::new("dev.clipboardx.app")),
                None,
                Some(&appimage)
            ),
            SelfUpdateStrategy::ExternalManual
        );
        assert_eq!(
            detect_linux_strategy(
                &exe,
                false,
                None,
                Some(OsStr::new("/snap/clipboardx/current")),
                Some(&appimage)
            ),
            SelfUpdateStrategy::ExternalManual
        );
        assert_eq!(
            detect_linux_strategy(&exe, false, None, None, Some(&appimage)),
            SelfUpdateStrategy::LinuxAppImageSwap
        );
        let missing_appimage = root.join("missing.AppImage");
        assert_eq!(
            detect_linux_strategy(&exe, false, None, None, Some(&missing_appimage)),
            SelfUpdateStrategy::ExternalManual
        );
        assert_eq!(
            detect_linux_strategy(
                Path::new("/tmp/.mount_Clipbo1234/usr/bin/clipboardx-app"),
                false,
                None,
                None,
                None
            ),
            SelfUpdateStrategy::ExternalManual
        );
        assert_eq!(
            detect_linux_strategy(Path::new("/usr/bin/clipboardx"), false, None, None, None),
            SelfUpdateStrategy::ExternalManual
        );
        assert_eq!(
            detect_linux_strategy(&exe, false, None, None, None),
            SelfUpdateStrategy::AtomicBinarySwap
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_macos_translocation_and_windows_writable_strategies() {
        let root = temp_test_dir("macos-win-strategy");
        let bundle = root.join("ClipboardX.app");
        let macos_exe = bundle.join("Contents").join("MacOS").join("ClipboardX");
        let _ = fs::create_dir_all(bundle.join("Contents").join("MacOS"));
        let _ = fs::write(&macos_exe, b"bin");

        assert_eq!(
            detect_macos_bundle_strategy(&bundle),
            SelfUpdateStrategy::MacOsAppBundleTransaction
        );
        assert_eq!(
            detect_self_update_strategy_for_os(OsKind::MacOs, &macos_exe),
            SelfUpdateStrategy::MacOsAppBundleTransaction
        );
        assert_eq!(
            detect_macos_bundle_strategy(Path::new(
                "/private/var/folders/aa/bb/T/AppTranslocation/UUID/d/ClipboardX.app"
            )),
            SelfUpdateStrategy::ExternalManual
        );

        let exe = root.join("ClipboardX.exe");
        let _ = fs::write(&exe, b"exe");
        assert_eq!(
            detect_self_update_strategy_for_os(OsKind::Windows, &exe),
            SelfUpdateStrategy::AtomicBinarySwap
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn startup_guard_holds_flock_unlocks_on_drop_and_consumes_recovery_notice_once() {
        let data_dir = temp_test_dir("recovery-flock");
        let retained = data_dir.join("PreviousClipboardX.app");
        persist_recovery_notice(&data_dir, "migration failed", &retained);

        let mut guard = begin_startup_session(&data_dir);
        assert!(guard.holds_session_lock());
        assert!(!guard.should_abort_startup());
        assert!(!guard.is_startup_timed_out());
        assert!(guard.mark_opening_data().is_ok());

        // While guard is alive, a competing try_acquire_session_lock must fail with WouldBlock.
        assert!(try_acquire_session_lock(&data_dir).is_none());

        let system = TestSystem::new();
        let notice = guard.take_recovery_notice();
        assert_eq!(
            notice.as_ref().map(|n| n.error_message.as_str()),
            Some("migration failed")
        );
        if let Some(n) = notice {
            assert!(n.reveal_retained_backup(&system).is_ok());
            assert_eq!(system.revealed.lock().map(|g| g.len()).unwrap_or(0), 1);
        }
        assert!(guard.take_recovery_notice().is_none());
        assert!(!recovery_notice_path(&data_dir).exists());

        guard.confirm_startup_ready();
        drop(guard);

        // Once guard drops and invokes File::unlock(), the lock can be acquired immediately.
        let reacquired = try_acquire_session_lock(&data_dir);
        assert!(reacquired.is_some());
        drop(reacquired);

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn handle_updater_cli_args_ignores_normal_startup() {
        let system = TestSystem::new();
        let normal = vec!["ClipboardX".to_owned(), "--minimized".to_owned()];
        assert!(handle_updater_cli_args(&normal, &system).is_none());
    }

    #[test]
    fn apply_staged_update_handles_appimage_swap_atomic_swap_and_external_manual() {
        let root = temp_test_dir("apply");
        let data_dir = root.join("data");
        let _ = fs::create_dir_all(&data_dir);
        let system = TestSystem::new();

        let staged_ai = root.join("staged.AppImage");
        let target_ai = root.join("ClipboardX.AppImage");
        let fake_mount_exe = root.join("mount-exe");
        let _ = fs::write(&staged_ai, b"NEW-APPIMAGE-V2");
        let _ = fs::write(&target_ai, b"OLD-APPIMAGE-V1");
        let _ = fs::write(&fake_mount_exe, b"MOUNTED-INNER");

        let relaunched_target = RefCell::new(None::<PathBuf>);
        let staged_update = StagedUpdate::from_executable_for_test(
            "0.7.0",
            "https://github.com/GXSZone/ClipboardX/releases/tag/v0.7.0",
            staged_ai,
        );
        let outcome = apply_staged_update_with(
            staged_update,
            ApplyEnv {
                data_dir: &data_dir,
                current_exe: &fake_mount_exe,
                strategy: SelfUpdateStrategy::LinuxAppImageSwap,
                appimage_path: Some(&target_ai),
            },
            &system,
            |p| {
                *relaunched_target.borrow_mut() = Some(p.to_path_buf());
                true
            },
            |_| Ok(()),
        );
        assert_eq!(outcome.ok(), Some(UpdateApplyOutcome::Relaunched));
        assert_eq!(
            relaunched_target.borrow().as_deref(),
            Some(target_ai.as_path())
        );
        assert_eq!(
            fs::read(&target_ai).ok().as_deref(),
            Some(b"NEW-APPIMAGE-V2".as_slice())
        );
        assert_eq!(
            fs::read(&fake_mount_exe).ok().as_deref(),
            Some(b"MOUNTED-INNER".as_slice())
        );

        let staged_bin = root.join("staged-bin");
        let target_bin = root.join("clipboardx-app");
        let _ = fs::write(&staged_bin, b"NEW-BIN");
        let _ = fs::write(&target_bin, b"OLD-BIN");
        let staged_update = StagedUpdate::from_executable_for_test(
            "0.7.0",
            "https://github.com/GXSZone/ClipboardX/releases/tag/v0.7.0",
            staged_bin,
        );
        let outcome = apply_staged_update_with(
            staged_update,
            ApplyEnv {
                data_dir: &data_dir,
                current_exe: &target_bin,
                strategy: SelfUpdateStrategy::AtomicBinarySwap,
                appimage_path: None,
            },
            &system,
            |_| false,
            |_| Ok(()),
        );
        assert_eq!(
            outcome.ok(),
            Some(UpdateApplyOutcome::AppliedManualRestartRequired)
        );
        assert_eq!(
            fs::read(&target_bin).ok().as_deref(),
            Some(b"NEW-BIN".as_slice())
        );

        let opened = RefCell::new(String::new());
        let staged_readonly = StagedUpdate::from_executable_for_test(
            "0.7.0",
            "https://github.com/GXSZone/ClipboardX/releases/tag/v0.7.0",
            root.join("unused"),
        );
        let outcome = apply_staged_update_with(
            staged_readonly,
            ApplyEnv {
                data_dir: &data_dir,
                current_exe: &target_bin,
                strategy: SelfUpdateStrategy::ExternalManual,
                appimage_path: None,
            },
            &system,
            |_| true,
            |url| {
                *opened.borrow_mut() = url.to_owned();
                Ok(())
            },
        );
        assert_eq!(
            outcome.ok(),
            Some(UpdateApplyOutcome::OpenedExternalDownload {
                release_url: "https://github.com/GXSZone/ClipboardX/releases/tag/v0.7.0".to_owned(),
            })
        );
        assert_eq!(
            opened.borrow().as_str(),
            "https://github.com/GXSZone/ClipboardX/releases/tag/v0.7.0"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn counterexample_linux_dual_binary_tarball_falls_back_to_external_manual() {
        let root = std::env::temp_dir().join(format!(
            "cbx_updater_dual_bin_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = fs::remove_dir_all(&root);
        assert!(fs::create_dir_all(&root).is_ok());

        let ui_exe = root.join("clipboardx");
        let daemon_exe = root.join("clipboardx-daemon");
        assert!(fs::write(&ui_exe, b"ui").is_ok());
        assert!(fs::write(&daemon_exe, b"daemon").is_ok());

        assert!(is_linux_dual_binary_dir(&ui_exe, |p| p.is_file()));
        assert!(is_linux_dual_binary_dir(&daemon_exe, |p| p.is_file()));
        assert_eq!(
            detect_self_update_strategy_for_os(OsKind::Linux, &ui_exe),
            SelfUpdateStrategy::ExternalManual
        );
        assert_eq!(
            detect_self_update_strategy_for_os(OsKind::Linux, &daemon_exe),
            SelfUpdateStrategy::ExternalManual
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn counterexample_windows_msi_magic_never_overwrites_exe_via_atomic_binary_swap() {
        let root = std::env::temp_dir().join(format!(
            "cbx_updater_msi_guard_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = fs::remove_dir_all(&root);
        assert!(fs::create_dir_all(&root).is_ok());

        let fake_msi = root.join("verified-release-0.8.13.bin");
        let ole2_payload = [0xD0u8, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0x00, 0x01];
        assert!(fs::write(&fake_msi, ole2_payload).is_ok());
        assert!(crate::installer::is_windows_msi_artifact(
            &fake_msi,
            "https://github.com/GXSZone/ClipboardX/releases/download/v0.8.13/ClipboardX.msi"
        ));
        assert!(is_windows_msi_installer(&fake_msi));

        let target_exe = root.join("ClipboardX.exe");
        assert!(fs::write(&target_exe, b"MZ-ORIGINAL-EXE").is_ok());
        let replace_res = apply_atomic_binary_replacement(&fake_msi, &target_exe);
        assert!(
            replace_res.is_err(),
            "atomic binary replacement must refuse writing an OLE2 MSI over an .exe"
        );
        assert_eq!(
            fs::read(&target_exe).ok().as_deref(),
            Some(b"MZ-ORIGINAL-EXE".as_slice())
        );

        let _ = fs::remove_dir_all(&root);
    }
}
