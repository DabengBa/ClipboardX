//! Cross-platform macOS `.app` bundle transactional directory exchange,
//! startup health confirmation, automatic rollback, and crash-recovery coordination.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use cbx_domain::UpdaterError;
use cbx_platform_shared::SystemBackend;

pub(crate) use crate::macos_stage::stage_bundle;
pub use crate::macos_stage::{
    InstallerLock, StagedBundle, StartupState, activate_stage, active_staged_bundle, claim_stage,
    cleanup_dangling_active_link, deactivate_stage, discard_abandoned_downloads,
    record_startup_error, remove_claimed_stage, set_startup_state, startup_error, startup_state,
    unclaim_stage,
};
use crate::macos_verify::install_error;
pub use crate::macos_verify::{
    APP_NAME, BUNDLE_ID, installed_bundle, is_app_translocated, is_real_directory,
    is_valid_active_target_name, parse_codesign_team_identifier, parse_plist_xml_string,
    plist_value, query_codesign_team_identifier, stage_prefix, validate_stage_path, verify_bundle,
    verify_bundle_metadata, verify_staged_bundle_for_install, verify_team_identifier_consistency,
};

/// Internal helper CLI argument used to launch the detached macOS `.app` installer.
pub const INSTALL_ARG: &str = "--install-macos-update";

/// Internal CLI argument passed to the newly swapped `.app` bundle to validate startup handoff.
pub const START_ARG: &str = "--start-macos-update";

/// Maximum duration the helper waits for the previous UI process to release the session lock.
pub const INSTANCE_LOCK_TIMEOUT: Duration = Duration::from_secs(20);

/// Maximum duration the helper waits for the newly swapped `.app` bundle to report `StartupState::Ready`.
pub const STARTUP_CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);

/// Parsed helper invocation arguments for `--install-macos-update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MacOsInstallArgs {
    pub staged: Option<String>,
    pub version: Option<String>,
    pub locale: Option<String>,
    pub data_dir: Option<PathBuf>,
}

/// Parses `--install-macos-update <staged> <version> [locale] [data_dir]` from CLI arguments,
/// accepting slices both with and without leading `argv[0]`.
pub(crate) fn parse_install_cli_args(args: &[String]) -> Option<MacOsInstallArgs> {
    let start_idx = if args.first().map(String::as_str) == Some(INSTALL_ARG) {
        0
    } else if args.get(1).map(String::as_str) == Some(INSTALL_ARG) {
        1
    } else {
        return None;
    };

    let staged = args.get(start_idx + 1).cloned();
    let version = args.get(start_idx + 2).cloned();
    let locale = args.get(start_idx + 3).cloned().filter(|s| !s.is_empty());
    let data_dir = args
        .get(start_idx + 4)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    Some(MacOsInstallArgs {
        staged,
        version,
        locale,
        data_dir,
    })
}

/// Parses `--start-macos-update <staged_bundle_path>` from OS arguments,
/// accepting slices both with and without leading `argv[0]`.
pub(crate) fn parse_start_cli_arg(args: &[OsString]) -> Option<PathBuf> {
    let start_idx = if args.first().and_then(|s| s.to_str()) == Some(START_ARG) {
        0
    } else if args.get(1).and_then(|s| s.to_str()) == Some(START_ARG) {
        1
    } else {
        return None;
    };
    args.get(start_idx + 1).map(PathBuf::from)
}

/// Returns whether the installer helper may safely roll back to the previous `.app` bundle
/// after launching the replacement failed.
pub fn can_restore_after_launch_failure(
    phase: Option<StartupState>,
    rejected: bool,
    still_active: bool,
) -> bool {
    if !still_active {
        return false;
    }
    match phase {
        Some(StartupState::FailedBeforeData) => true,
        Some(StartupState::Waiting) => rejected,
        _ => false,
    }
}

/// Formats localized native recovery dialog copy without depending on external locale loaders.
pub fn format_recovery_dialog(
    locale: Option<&str>,
    error: &UpdaterError,
    previous: &Path,
) -> (String, String, String) {
    let is_zh = locale.is_some_and(|loc| loc.trim().to_ascii_lowercase().starts_with("zh"));
    if is_zh {
        (
            "ClipboardX 未能完成更新".to_owned(),
            format!(
                "{error}\n\nClipboardX 无法安全恢复旧版。旧版应用已保留在 {}。",
                previous.display()
            ),
            "在 Finder 中显示".to_owned(),
        )
    } else {
        (
            "ClipboardX could not finish updating".to_owned(),
            format!(
                "{error}\n\nClipboardX could not safely restore the previous application. It was kept at {}.",
                previous.display()
            ),
            "Show in Finder".to_owned(),
        )
    }
}

/// Polls `acquire` every 50ms until the lock is obtained or `timeout` elapses.
pub fn wait_for_instance_lock<T>(
    mut acquire: impl FnMut() -> Option<T>,
    timeout: Duration,
) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(lock) = acquire() {
            return Some(lock);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Claims the staged bundle and spawns the detached installer helper process.
pub fn handoff(
    executable: &Path,
    staged: &Path,
    version: &str,
    locale: &str,
    data_dir: Option<&Path>,
    system: &dyn SystemBackend,
) -> Result<(), UpdaterError> {
    let installed = installed_bundle(executable)?;
    if is_app_translocated(&installed) {
        return Err(install_error(
            "macOS App Translocation is active; move ClipboardX.app to Applications before updating",
        ));
    }
    validate_stage_path(&installed, staged)?;
    claim_stage(staged)?;
    let mut cmd = Command::new(executable);
    cmd.arg(INSTALL_ARG)
        .arg(staged)
        .arg(version)
        .arg(locale)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = data_dir {
        cmd.arg(dir);
    }
    system.configure_background_child_command(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            release_claim(staged);
            return Err(install_error(err));
        }
    };
    let expected = crate::macos_verify::normalize_bundle_path(staged);
    let deadline = Instant::now() + Duration::from_secs(3);
    let failure = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                break install_error(format!("update helper exited before handoff ({status})"));
            }
            Err(err) => break install_error(err),
            Ok(None) => {}
        }
        if active_staged_bundle(&installed).is_ok_and(|active| {
            active.is_some_and(|path| crate::macos_verify::normalize_bundle_path(&path) == expected)
        }) && crate::macos_stage::installer_is_running(staged).unwrap_or(false)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            break install_error("ClipboardX update helper did not reserve the handoff");
        }
        thread::sleep(Duration::from_millis(25));
    };
    crate::fault_log::terminate_child(&mut child, "macOS helper reservation failure");
    cleanup_claimed_stage(&installed, staged);
    Err(failure)
}

/// Executes the detached macOS `.app` bundle replacement transaction using the startup session
/// file lock inside `data_dir` to synchronize with the exiting primary UI process.
pub fn run_installer(
    staged: Option<&OsStr>,
    version: Option<&OsStr>,
    locale: Option<&OsStr>,
    data_dir: Option<&Path>,
    system: &dyn SystemBackend,
) -> Result<(), UpdaterError> {
    run_installer_with_lock(
        staged,
        version,
        locale,
        data_dir,
        system,
        || match data_dir {
            Some(dir) => crate::lifecycle::try_acquire_update_session_lock(dir).map(Some),
            None => Some(None),
        },
    )
}

/// Executes the detached macOS `.app` bundle replacement transaction with a caller-supplied
/// single-instance lock probe.
pub fn run_installer_with_lock<L>(
    staged: Option<&OsStr>,
    version: Option<&OsStr>,
    locale: Option<&OsStr>,
    data_dir: Option<&Path>,
    system: &dyn SystemBackend,
    acquire_lock: impl FnMut() -> Option<L>,
) -> Result<(), UpdaterError> {
    let (Some(staged), Some(version)) = (staged, version.and_then(OsStr::to_str)) else {
        return Err(install_error("missing staged application or version"));
    };
    let executable = std::env::current_exe().map_err(install_error)?;
    let installed = installed_bundle(&executable)?;
    let staged = Path::new(staged);
    validate_stage_path(&installed, staged)?;
    if startup_state(staged)? != StartupState::Reserved {
        return Err(install_error(
            "ClipboardX update stage has already been used",
        ));
    }
    let locale_str = locale.and_then(OsStr::to_str);
    if let Err(failure) = install_and_launch_with(
        BundleTarget {
            installed: &installed,
            staged,
            version,
        },
        system,
        verify_staged_bundle_for_install,
        verify_bundle,
        acquire_lock,
        launch_bundle,
    ) {
        if let Some(previous) = failure.previous {
            tracing::error!(
                error = %failure.error,
                path = %previous.display(),
                "previous ClipboardX application retained"
            );
            if let Some(dir) = data_dir {
                crate::lifecycle::persist_recovery_notice(
                    dir,
                    &failure.error.to_string(),
                    &previous,
                );
            }
            show_recovery(system, locale_str, &failure.error, &previous);
        }
        return Err(failure.error);
    }
    Ok(())
}

pub(crate) struct InstallFailure {
    pub error: UpdaterError,
    pub previous: Option<PathBuf>,
}

impl From<UpdaterError> for InstallFailure {
    fn from(error: UpdaterError) -> Self {
        Self {
            error,
            previous: None,
        }
    }
}

pub(crate) struct LaunchFailure {
    pub error: UpdaterError,
    pub rejected: bool,
}

impl LaunchFailure {
    pub fn rejected(error: UpdaterError) -> Self {
        Self {
            error,
            rejected: true,
        }
    }

    pub fn unconfirmed(error: UpdaterError) -> Self {
        Self {
            error,
            rejected: false,
        }
    }
}

pub(crate) struct BundleTarget<'a> {
    pub installed: &'a Path,
    pub staged: &'a Path,
    pub version: &'a str,
}

pub(crate) fn install_and_launch_with<T>(
    target: BundleTarget<'_>,
    system: &dyn SystemBackend,
    verify_pre_swap: impl Fn(&Path, &Path, &str) -> Result<(), UpdaterError>,
    verify_post_swap: impl Fn(&Path, &str) -> Result<(), UpdaterError>,
    mut acquire_lock: impl FnMut() -> Option<T>,
    launch: impl Fn(&Path, Option<&Path>) -> Result<(), LaunchFailure>,
) -> Result<(), InstallFailure> {
    let installed = target.installed;
    let staged = target.staged;
    let version = target.version;
    let installer = activate_stage(installed, staged)?;
    let Some(guard) = wait_for_instance_lock(&mut acquire_lock, INSTANCE_LOCK_TIMEOUT) else {
        drop(installer);
        cleanup_claimed_stage(installed, staged);
        return Err(install_error("ClipboardX did not quit before the update timeout").into());
    };
    let replace = validate_stage_path(installed, staged)
        .and_then(|()| verify_pre_swap(installed, staged, version))
        .and_then(|()| {
            system
                .atomic_swap_directories(installed, staged)
                .map_err(install_error)
        });
    if let Err(err) = replace {
        drop(installer);
        cleanup_claimed_stage(installed, staged);
        drop(guard);
        relaunch_after_failure(installed, &launch);
        return Err(err.into());
    }
    let verification = verify_post_swap(installed, version)
        .and_then(|()| set_startup_state(staged, StartupState::Waiting));
    if let Err(err) = verification {
        restore_bundle(system, installed, staged, &err)?;
        drop(installer);
        cleanup_claimed_stage(installed, staged);
        drop(guard);
        relaunch_after_failure(installed, &launch);
        return Err(err.into());
    }
    drop(guard);

    if let Err(failure) = launch(installed, Some(staged)) {
        let Some(guard) = acquire_lock() else {
            return Err(retained_bundle_error(failure.error, staged));
        };
        let phase = startup_state(staged).ok();
        let still_active = active_staged_bundle(installed).is_ok_and(|active| {
            active.is_some_and(|a| {
                crate::macos_verify::normalize_bundle_path(&a)
                    == crate::macos_verify::normalize_bundle_path(staged)
            })
        });
        if !can_restore_after_launch_failure(phase, failure.rejected, still_active) {
            return Err(retained_bundle_error(failure.error, staged));
        }
        restore_bundle(system, installed, staged, &failure.error)?;
        drop(installer);
        cleanup_claimed_stage(installed, staged);
        drop(guard);
        relaunch_after_failure(installed, &launch);
        return Err(failure.error.into());
    }
    drop(installer);
    cleanup_claimed_stage(installed, staged);
    Ok(())
}

fn release_claim(staged: &Path) {
    if let Err(err) = unclaim_stage(staged) {
        tracing::warn!(error = %err, "could not release staged ClipboardX update");
    }
}

fn restore_bundle(
    system: &dyn SystemBackend,
    installed: &Path,
    previous: &Path,
    cause: &UpdaterError,
) -> Result<(), InstallFailure> {
    system
        .atomic_swap_directories(installed, previous)
        .map_err(|err| {
            retained_bundle_error(
                install_error(format!(
                    "{cause}; restoring the previous application failed: {err}"
                )),
                previous,
            )
        })?;
    if let Err(err) = deactivate_stage(installed, previous) {
        tracing::warn!(error = %err, "could not clear the restored ClipboardX update reference");
    }
    Ok(())
}

fn launch_bundle(installed: &Path, previous: Option<&Path>) -> Result<(), LaunchFailure> {
    let mut command = Command::new("/usr/bin/open");
    command.arg("-n");
    if let Some(previous) = previous {
        let child = command
            .arg("-W")
            .arg(installed)
            .args(["--args", START_ARG])
            .arg(previous)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| LaunchFailure::rejected(install_error(err)))?;
        return wait_for_startup(child, previous);
    }
    let output = command
        .arg(installed)
        .output()
        .map_err(|err| LaunchFailure::rejected(install_error(err)))?;
    if !output.status.success() {
        return Err(LaunchFailure::rejected(install_error(format!(
            "LaunchServices could not open ClipboardX: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))));
    }
    Ok(())
}

pub(crate) fn wait_for_startup(mut child: Child, previous: &Path) -> Result<(), LaunchFailure> {
    let result = observe_startup(&mut child, previous);
    if !matches!(child.try_wait(), Ok(Some(_))) {
        crate::fault_log::terminate_child(&mut child, "macOS startup observer cleanup");
    }
    result
}

fn observe_startup(child: &mut Child, previous: &Path) -> Result<(), LaunchFailure> {
    let deadline = Instant::now() + STARTUP_CONFIRM_TIMEOUT;
    loop {
        let exited = child
            .try_wait()
            .map_err(|err| LaunchFailure::unconfirmed(install_error(err)))?;
        let phase = startup_state(previous).map_err(LaunchFailure::unconfirmed)?;
        if phase == StartupState::Ready {
            return Ok(());
        }
        if let Some(status) = exited {
            let reason = startup_error(previous).unwrap_or_else(|| {
                format!("ClipboardX exited before confirming startup ({status}, {phase:?})")
            });
            let error = install_error(reason);
            return Err(if status.success() {
                LaunchFailure::unconfirmed(error)
            } else {
                LaunchFailure::rejected(error)
            });
        }
        if Instant::now() >= deadline {
            return Err(LaunchFailure::unconfirmed(install_error(format!(
                "ClipboardX did not confirm startup within {}s ({phase:?})",
                STARTUP_CONFIRM_TIMEOUT.as_secs()
            ))));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn relaunch_after_failure(
    installed: &Path,
    launch: impl Fn(&Path, Option<&Path>) -> Result<(), LaunchFailure>,
) {
    if let Err(err) = launch(installed, None) {
        tracing::error!(error = %err.error, "could not reopen ClipboardX after update failure");
    }
}

fn cleanup_claimed_stage(installed: &Path, staged: &Path) {
    if let Err(err) = remove_claimed_stage(installed, staged) {
        tracing::warn!(error = %err, "could not clean up ClipboardX update staging directory");
    }
}

fn retained_bundle_error(error: UpdaterError, previous: &Path) -> InstallFailure {
    InstallFailure {
        error,
        previous: Some(previous.to_owned()),
    }
}

fn show_recovery(
    system: &dyn SystemBackend,
    locale: Option<&str>,
    error: &UpdaterError,
    previous: &Path,
) {
    let (title, message, reveal) = format_recovery_dialog(locale, error, previous);
    match system.show_native_confirm_dialog(&title, &message, &reveal) {
        Ok(true) => {
            if let Err(err) = system.reveal_file_in_os(&previous.to_string_lossy()) {
                tracing::warn!(error = %err, "could not reveal previous ClipboardX application");
            }
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(error = %err, "could not display ClipboardX update recovery");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs::{self, File};
    use std::io::{self, Write};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{SystemTime, UNIX_EPOCH};

    use cbx_domain::{PlatformCapabilities, PlatformError};
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;
    use crate::macos_stage::stage_bundle_with_verifier;

    struct MockSystem;

    impl SystemBackend for MockSystem {
        fn detect_capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities::macos_cocoa(true)
        }

        fn local_utc_offset_seconds(&self) -> i32 {
            0
        }

        fn trim_allocator_caches(&self) {}

        fn show_native_confirm_dialog(&self, _: &str, _: &str, _: &str) -> io::Result<bool> {
            Ok(false)
        }

        fn open_external_url(&self, _: &str) -> Result<(), PlatformError> {
            Ok(())
        }

        fn reveal_file_in_os(&self, _: &str) -> Result<(), PlatformError> {
            Ok(())
        }
    }

    struct CrossPlatformFixture {
        root: PathBuf,
        installed: PathBuf,
    }

    impl CrossPlatformFixture {
        fn new() -> Self {
            static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(1);
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let id = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("cbx-macos-tx-{}-{stamp}-{id}", std::process::id()));

            fs::create_dir(&root).expect("create unique bundle fixture");
            let installed = root.join("Renamed ClipboardX.app");
            let fixture = Self { root, installed };
            write_mock_bundle(&fixture.installed, "1.0.0").expect("write installed application");
            write_bundle_zip(&fixture.root.join("release.zip"), "2.0.0")
                .expect("write update archive");
            fixture
        }

        fn executable(&self) -> PathBuf {
            self.installed
                .join("Contents")
                .join("MacOS")
                .join("ClipboardX")
        }

        fn stage(&self) -> Arc<StagedBundle> {
            stage_bundle_with_verifier(
                &self.root.join("release.zip"),
                &self.executable(),
                "2.0.0",
                |_, staged, ver| verify_bundle_metadata(staged, ver),
            )
            .expect("stage and verify update archive")
        }

        fn lock(&self) -> Option<crate::lifecycle::UpdateSessionLock> {
            crate::lifecycle::try_acquire_update_session_lock(&self.root)
        }
    }

    impl Drop for CrossPlatformFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn write_mock_bundle(bundle: &Path, version: &str) -> io::Result<()> {
        let contents = bundle.join("Contents");
        fs::create_dir_all(contents.join("MacOS"))?;
        fs::create_dir_all(contents.join("Resources"))?;
        fs::write(contents.join("MacOS").join("ClipboardX"), b"stub-bin")?;
        fs::write(contents.join("Resources").join("version.txt"), version)?;
        fs::write(
            contents.join("Info.plist"),
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\n<key>CFBundleIdentifier</key><string>dev.clipboardx.app</string>\n<key>CFBundleShortVersionString</key><string>v{version}</string>\n</dict></plist>"
            ),
        )
    }

    fn write_bundle_zip(zip_path: &Path, version: &str) -> io::Result<()> {
        let f = File::create(zip_path)?;
        let mut zw = ZipWriter::new(f);
        let opts = SimpleFileOptions::default();
        zw.start_file("ClipboardX.app/Contents/MacOS/ClipboardX", opts)?;
        zw.write_all(b"stub-bin-v2")?;
        zw.start_file("ClipboardX.app/Contents/Resources/version.txt", opts)?;
        zw.write_all(version.as_bytes())?;
        zw.start_file("ClipboardX.app/Contents/Info.plist", opts)?;
        let plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\n<key>CFBundleIdentifier</key><string>dev.clipboardx.app</string>\n<key>CFBundleShortVersionString</key><string>v{version}</string>\n</dict></plist>"
        );
        zw.write_all(plist.as_bytes())?;
        zw.finish()?;
        Ok(())
    }

    fn spawn_fast_exit_child() -> Result<Child, LaunchFailure> {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.args(["/C", "exit 0"]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args(["-c", "exit 0"]);
            c
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| LaunchFailure::rejected(install_error(err)))
    }

    #[test]
    fn startup_state_cli_args_rollback_matrix_and_recovery_copy_work() {
        for state in [
            StartupState::Reserved,
            StartupState::Waiting,
            StartupState::OpeningData,
            StartupState::Ready,
            StartupState::FailedBeforeData,
        ] {
            assert_eq!(StartupState::from_bytes(state.as_bytes()).ok(), Some(state));
        }
        assert!(StartupState::from_bytes(b"corrupt").is_err());

        let with_argv0 = vec![
            "ClipboardX".to_owned(),
            INSTALL_ARG.to_owned(),
            "/Applications/.clipboardx-update-1/ClipboardX.app".to_owned(),
            "0.7.0".to_owned(),
            "zh-CN".to_owned(),
            "/tmp/data".to_owned(),
        ];
        assert_eq!(
            parse_install_cli_args(&with_argv0),
            Some(MacOsInstallArgs {
                staged: Some("/Applications/.clipboardx-update-1/ClipboardX.app".to_owned()),
                version: Some("0.7.0".to_owned()),
                locale: Some("zh-CN".to_owned()),
                data_dir: Some(PathBuf::from("/tmp/data")),
            })
        );
        assert!(parse_install_cli_args(&["ClipboardX".to_owned()]).is_none());
        assert_eq!(
            parse_start_cli_arg(&[OsString::from(START_ARG), OsString::from("/tmp/s")]),
            Some(PathBuf::from("/tmp/s"))
        );

        assert!(can_restore_after_launch_failure(
            Some(StartupState::FailedBeforeData),
            false,
            true
        ));
        assert!(can_restore_after_launch_failure(
            Some(StartupState::Waiting),
            true,
            true
        ));
        assert!(!can_restore_after_launch_failure(
            Some(StartupState::OpeningData),
            true,
            true
        ));

        let attempts = AtomicUsize::new(0);
        let acquired = wait_for_instance_lock(
            || {
                if attempts.fetch_add(1, Ordering::Relaxed) >= 2 {
                    Some("ok")
                } else {
                    None
                }
            },
            Duration::from_secs(2),
        );
        assert_eq!(acquired, Some("ok"));

        let err = UpdaterError::install("db migration failed".to_owned());
        let (zh_title, _, zh_btn) =
            format_recovery_dialog(Some("zh-CN"), &err, Path::new("/tmp/ClipboardX.app"));
        assert_eq!(zh_title, "ClipboardX 未能完成更新");
        assert_eq!(zh_btn, "在 Finder 中显示");
    }

    #[test]
    fn concurrent_installer_cannot_replace_a_live_handoff() {
        let fixture = CrossPlatformFixture::new();
        let first = fixture.stage();
        let second = fixture.stage();
        claim_stage(first.path()).expect("reserve first update");
        claim_stage(second.path()).expect("reserve second update");
        let _owner =
            activate_stage(&fixture.installed, first.path()).expect("activate first update");
        assert!(activate_stage(&fixture.installed, second.path()).is_err());
        assert!(remove_claimed_stage(&fixture.installed, first.path()).is_err());
        cleanup_claimed_stage(&fixture.installed, first.path());
        assert_eq!(
            startup_state(first.path()).expect("reserved stage"),
            StartupState::Reserved
        );
        assert!(first.path().exists());
        cleanup_claimed_stage(&fixture.installed, second.path());
        assert_eq!(
            active_staged_bundle(&fixture.installed)
                .expect("active update")
                .as_deref(),
            Some(first.path())
        );
        assert!(!second.path().exists());
    }

    #[test]
    fn stale_installer_cleanup_preserves_the_new_handoff() {
        let fixture = CrossPlatformFixture::new();
        let first = fixture.stage();
        let second = fixture.stage();
        claim_stage(first.path()).expect("reserve first update");
        claim_stage(second.path()).expect("reserve second update");
        drop(activate_stage(&fixture.installed, first.path()).expect("activate first update"));
        let _owner =
            activate_stage(&fixture.installed, second.path()).expect("replace inactive owner");
        remove_claimed_stage(&fixture.installed, first.path()).expect("discard old update");
        assert_eq!(
            active_staged_bundle(&fixture.installed)
                .expect("active update")
                .as_deref(),
            Some(second.path())
        );
        assert!(!first.path().exists());
    }

    #[test]
    fn installs_bundle_atomically_after_old_instance_releases_lock() {
        let fixture = CrossPlatformFixture::new();
        let staged = fixture.stage();
        assert!(claim_stage(staged.path()).is_ok());
        let old = fixture.lock().expect("acquire original session");
        let (release, quit) = mpsc::channel();
        let exiting = thread::spawn(move || {
            let _ = quit.recv_timeout(Duration::from_secs(5));
            drop(old);
        });
        let mut observed_lock = false;
        let system = MockSystem;
        let res = install_and_launch_with(
            BundleTarget {
                installed: &fixture.installed,
                staged: staged.path(),
                version: "2.0.0",
            },
            &system,
            |_, s, v| verify_bundle_metadata(s, v),
            verify_bundle_metadata,
            || {
                let lock = fixture.lock();
                if lock.is_none() && !observed_lock {
                    assert!(verify_bundle_metadata(&fixture.installed, "1.0.0").is_ok());
                    assert_eq!(
                        crate::lifecycle::authorize_macos_startup(Some(&fixture.installed), None),
                        (None, true)
                    );
                    assert!(
                        crate::macos_stage::installer_is_running(staged.path())
                            .is_ok_and(|running| running)
                    );
                    observed_lock = true;
                    let _ = release.send(());
                }
                lock
            },
            |installed, previous| {
                assert_eq!(previous, Some(staged.path()));
                assert_eq!(
                    crate::lifecycle::authorize_macos_startup(Some(installed), None),
                    (None, true)
                );
                assert_eq!(
                    crate::lifecycle::authorize_macos_startup(Some(installed), previous),
                    (previous.map(Path::to_path_buf), false)
                );
                verify_bundle_metadata(installed, "2.0.0").map_err(LaunchFailure::unconfirmed)?;
                verify_bundle_metadata(staged.path(), "1.0.0")
                    .map_err(LaunchFailure::unconfirmed)?;
                set_startup_state(staged.path(), StartupState::Ready)
                    .map_err(LaunchFailure::unconfirmed)
            },
        );
        let _ = exiting.join();
        assert!(res.is_ok());
        assert!(observed_lock);
        let version_file = fixture
            .installed
            .join("Contents")
            .join("Resources")
            .join("version.txt");
        assert_eq!(
            fs::read_to_string(version_file).ok().as_deref(),
            Some("2.0.0")
        );
        assert!(!staged.path().exists());
    }

    #[test]
    fn rolls_back_on_failure_before_data_and_retains_after_opening_data() {
        let fixture = CrossPlatformFixture::new();
        let system = MockSystem;

        let staged1 = fixture.stage();
        assert!(claim_stage(staged1.path()).is_ok());
        let reopened = Cell::new(false);
        let target1 = BundleTarget {
            installed: &fixture.installed,
            staged: staged1.path(),
            version: "2.0.0",
        };
        let res1 = install_and_launch_with(
            target1,
            &system,
            |_, s, v| verify_bundle_metadata(s, v),
            verify_bundle_metadata,
            || fixture.lock(),
            |app, previous| {
                if previous.is_some() {
                    return Err(LaunchFailure::rejected(install_error("injected failure")));
                }
                verify_bundle_metadata(app, "1.0.0").map_err(LaunchFailure::unconfirmed)?;
                reopened.set(true);
                Ok(())
            },
        );
        assert!(res1.is_err());
        assert!(reopened.get());
        assert!(verify_bundle_metadata(&fixture.installed, "1.0.0").is_ok());

        let staged2 = fixture.stage();
        assert!(claim_stage(staged2.path()).is_ok());
        let reopened2 = Cell::new(false);
        let target2 = BundleTarget {
            installed: &fixture.installed,
            staged: staged2.path(),
            version: "2.0.0",
        };
        let res2 = install_and_launch_with(
            target2,
            &system,
            |_, s, v| verify_bundle_metadata(s, v),
            verify_bundle_metadata,
            || fixture.lock(),
            |app, previous| {
                if let Some(prev) = previous {
                    set_startup_state(prev, StartupState::FailedBeforeData)
                        .map_err(LaunchFailure::unconfirmed)?;
                    return wait_for_startup(spawn_fast_exit_child()?, prev);
                }
                verify_bundle_metadata(app, "1.0.0").map_err(LaunchFailure::unconfirmed)?;
                reopened2.set(true);
                Ok(())
            },
        );
        assert!(res2.is_err());
        assert!(reopened2.get());
        assert!(!staged2.path().exists());

        let staged3 = fixture.stage();
        assert!(claim_stage(staged3.path()).is_ok());
        let target3 = BundleTarget {
            installed: &fixture.installed,
            staged: staged3.path(),
            version: "2.0.0",
        };
        let res3 = install_and_launch_with(
            target3,
            &system,
            |_, s, v| verify_bundle_metadata(s, v),
            verify_bundle_metadata,
            || fixture.lock(),
            |app, previous| {
                let prev = previous.ok_or_else(|| {
                    LaunchFailure::unconfirmed(install_error("unexpected fallback relaunch"))
                })?;
                assert_eq!(
                    active_staged_bundle(app).ok().flatten().as_deref(),
                    Some(prev)
                );
                set_startup_state(prev, StartupState::OpeningData)
                    .map_err(LaunchFailure::unconfirmed)?;
                record_startup_error(prev, "schema migration failed")
                    .map_err(LaunchFailure::unconfirmed)?;
                wait_for_startup(spawn_fast_exit_child()?, prev)
            },
        );
        assert!(res3.is_err());
        assert!(verify_bundle_metadata(&fixture.installed, "2.0.0").is_ok());
        assert!(verify_bundle_metadata(staged3.path(), "1.0.0").is_ok());
    }
}
