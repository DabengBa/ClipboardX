//! Managed Windows Installer handoff from a disposable copy of the host executable.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cbx_domain::{OsKind, UpdaterError};
use cbx_platform_shared::SystemBackend;

use crate::fault_log;
use crate::installer::{StagedUpdate, compute_file_sha256};
use crate::macos_bundle::{INSTANCE_LOCK_TIMEOUT, wait_for_instance_lock};
use crate::manifest::{
    DEFAULT_RELEASE_PUBLIC_KEY_HEX, canonical_asset_signing_bytes, is_newer_semver,
    verify_ed25519_hex,
};

const INSTALL_ARG: &str = "--install-windows-msi-update";
const HANDOFF_LOCK: &str = "update-msi-handoff.lock";
const STAGE_PREFIX: &str = "staged-msi-handoff-";
const READY_FILE: &str = "helper.ready";
const PACKAGE: &str = "clipboardx-installer.msi";
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);
/// Identifies the private directory owned by the per-user Windows Setup.
pub const SETUP_STATE_DIR: &str = ".clipboardx-setup";
/// Identifies compatible versions of the ownership marker used by Windows Setup.
pub const SETUP_OWNER: &str = "ClipboardX managed setup 1\n";
static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);

fn install_error(err: impl std::fmt::Display) -> UpdaterError {
    UpdaterError::install(err.to_string())
}

struct HandoffLock(File);

impl Drop for HandoffLock {
    fn drop(&mut self) {
        fault_log::unlock(&self.0, "MSI handoff lock release");
    }
}

fn acquire_handoff_lock(data_dir: &Path) -> Result<HandoffLock, UpdaterError> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data_dir.join(HANDOFF_LOCK))
        .map_err(install_error)?;
    file.try_lock().map_err(install_error)?;
    Ok(HandoffLock(file))
}

pub(crate) fn startup_blocked(data_dir: &Path) -> bool {
    let file = match File::options()
        .read(true)
        .write(true)
        .open(data_dir.join(HANDOFF_LOCK))
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    if file.try_lock().is_err() {
        return true;
    }
    drop(HandoffLock(file));
    false
}

fn reserve_managed_setup(install_image: &Path) -> Result<Option<File>, UpdaterError> {
    if !install_image.is_absolute() {
        return Err(UpdaterError::VerificationFailed);
    }
    let root = install_image
        .parent()
        .ok_or(UpdaterError::VerificationFailed)?;
    let state = root.join(SETUP_STATE_DIR);
    match fs::symlink_metadata(&state) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(install_error(error)),
        _ => return Err(UpdaterError::VerificationFailed),
    }
    let owner = state.join("owner");
    let lock = state.join("lock");
    if !fs::symlink_metadata(&owner)
        .map_err(install_error)?
        .is_file()
        || fs::read_to_string(&owner).map_err(install_error)? != SETUP_OWNER
        || !fs::symlink_metadata(&lock)
            .map_err(install_error)?
            .is_file()
    {
        return Err(UpdaterError::VerificationFailed);
    }
    let file = File::options()
        .read(true)
        .write(true)
        .open(&lock)
        .map_err(install_error)?;
    file.try_lock().map_err(install_error)?;
    Ok(Some(file))
}

pub(crate) fn handoff(
    staged: &StagedUpdate,
    current_exe: &Path,
    data_dir: &Path,
    system: &dyn SystemBackend,
) -> Result<(), UpdaterError> {
    let (platform, digest, signature) = staged
        .signed_msi_metadata()
        .ok_or(UpdaterError::VerificationFailed)?;
    let package = staged
        .executable_path()
        .ok_or(UpdaterError::VerificationFailed)?;
    let updates = data_dir.join("updates");
    fs::create_dir_all(&updates).map_err(install_error)?;
    let directory = updates.join(format!(
        "{STAGE_PREFIX}{}-{}",
        std::process::id(),
        NEXT_STAGE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&directory).map_err(install_error)?;
    let result = (|| {
        let helper = directory.join("clipboardx-msi-helper.exe");
        fs::copy(current_exe, &helper).map_err(install_error)?;
        fs::copy(package, directory.join(PACKAGE)).map_err(install_error)?;
        let mut selected_root = std::ffi::OsString::from("--data-dir=");
        selected_root.push(data_dir.as_os_str());
        let mut command = Command::new(helper);
        command
            .arg(selected_root)
            .arg(INSTALL_ARG)
            .arg(data_dir)
            .arg(current_exe)
            .args([staged.version(), platform, digest, signature])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        system.configure_background_child_command(&mut command);
        let mut child = command.spawn().map_err(install_error)?;
        let deadline = Instant::now() + HANDOFF_TIMEOUT;
        let error = loop {
            match child.try_wait() {
                Ok(None) => {}
                Ok(Some(status)) => {
                    break install_error(format!("MSI helper exited before handoff ({status})"));
                }
                Err(err) => break install_error(err),
            }
            if directory.join(READY_FILE).is_file() && startup_blocked(data_dir) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                break install_error("ClipboardX MSI helper did not reserve the handoff");
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        fault_log::terminate_child(&mut child, "MSI helper reservation failure");
        Err(error)
    })();
    if result.is_err() {
        fault_log::remove_dir_all(&directory, "failed MSI handoff cleanup");
    }
    result
}

pub(crate) fn handle_cli(args: &[String], system: &dyn SystemBackend) -> Option<ExitCode> {
    let pos = args.iter().position(|arg| arg == INSTALL_ARG)?;
    let result = (|| {
        if !OsKind::from_std_env().is_windows() {
            return Err(install_error(
                "Windows installer helper invoked on another platform",
            ));
        }
        let fields = args
            .get(pos + 1..)
            .ok_or(UpdaterError::VerificationFailed)?;
        let [data, installed, version, platform, digest, signature] = fields else {
            return Err(UpdaterError::VerificationFailed);
        };
        if !platform.starts_with("windows-") || !is_newer_semver(env!("CARGO_PKG_VERSION"), version)
        {
            return Err(UpdaterError::VerificationFailed);
        }
        let data_dir = Path::new(data);
        let executable = std::env::current_exe().map_err(install_error)?;
        let directory = validate_helper_directory(&executable, data_dir)?;
        let package = directory.join(PACKAGE);
        let verify = || {
            let canonical = canonical_asset_signing_bytes(version, platform, digest);
            verify_ed25519_hex(DEFAULT_RELEASE_PUBLIC_KEY_HEX, &canonical, signature)?;
            if !compute_file_sha256(&package)?.eq_ignore_ascii_case(digest)
                || !crate::installer::has_msi_ole2_magic(&package)
            {
                return Err(UpdaterError::VerificationFailed);
            }
            Ok(())
        };
        // Reserve the installation before publishing READY, while the source process is still
        // holding its update session. Manual Setup probes both locks without waiting.
        let _setup = reserve_managed_setup(Path::new(installed))?;
        run_handoff(data_dir, &directory, verify, || {
            let system_root = std::env::var_os("SystemRoot")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| install_error("Windows system directory unavailable"))?;
            let mut command = Command::new(PathBuf::from(system_root).join("System32/msiexec.exe"));
            command.arg("/i").arg(&package).arg("/norestart");
            system.configure_background_child_command(&mut command);
            let status = command.status().map_err(install_error)?;
            if status.success() || status.code() == Some(3010) {
                Ok(())
            } else {
                Err(install_error(format!(
                    "Windows Installer exited with {status}"
                )))
            }
        })
    })();
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "ClipboardX MSI update handoff failed");
            ExitCode::FAILURE
        }
    })
}

fn validate_helper_directory(exe: &Path, data_dir: &Path) -> Result<PathBuf, UpdaterError> {
    let directory = exe.parent().ok_or(UpdaterError::VerificationFailed)?;
    let name = directory.file_name().and_then(|name| name.to_str());
    let parent = directory.parent().ok_or(UpdaterError::VerificationFailed)?;
    if !name.is_some_and(|name| name.starts_with(STAGE_PREFIX))
        || fs::canonicalize(parent).map_err(install_error)?
            != fs::canonicalize(data_dir.join("updates")).map_err(install_error)?
        || !fs::symlink_metadata(directory)
            .map_err(install_error)?
            .file_type()
            .is_dir()
    {
        return Err(UpdaterError::VerificationFailed);
    }
    Ok(directory.to_owned())
}

fn run_handoff(
    data_dir: &Path,
    directory: &Path,
    verify: impl Fn() -> Result<(), UpdaterError>,
    install: impl FnOnce() -> Result<(), UpdaterError>,
) -> Result<(), UpdaterError> {
    let handoff = acquire_handoff_lock(data_dir)?;
    let ready = directory.join(READY_FILE);
    let result = (|| {
        verify()?;
        fs::write(&ready, b"ready").map_err(install_error)?;
        let _session = wait_for_instance_lock(
            || crate::lifecycle::acquire_installer_session_lock(data_dir),
            INSTANCE_LOCK_TIMEOUT,
        )
        .ok_or_else(|| install_error("ClipboardX did not quit before the MSI update timeout"))?;
        verify()?;
        install()
    })();
    fault_log::remove_file(&ready, "MSI handoff readiness cleanup");
    fault_log::remove_file(&directory.join(PACKAGE), "MSI handoff package cleanup");
    drop(handoff);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    const ROOT_ENV: &str = "CBX_V02_ISOLATED_MSI_ROOT";
    const INSTALL_IMAGE: &str = "ClipboardX.exe";
    const FAIL_ENV: &str = "CBX_V02_ISOLATED_MSI_FAIL";

    fn wait_for_fixture_marker(path: &Path, child: &mut std::process::Child) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !path.exists() {
            assert!(Instant::now() < deadline, "fixture timeout: {path:?}");
            assert!(child.try_wait().expect("probe helper status").is_none());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn isolated_msi_helper_process() {
        let Some(root) = std::env::var_os(ROOT_ENV) else {
            return;
        };
        let root = PathBuf::from(root);
        let data = root.join("data");
        let stage = root
            .join("data")
            .join("updates")
            .join("staged-msi-handoff-fixture");
        let fail = std::env::var_os(FAIL_ENV).is_some();
        let image = root.join("program").join(INSTALL_IMAGE);
        let _setup = reserve_managed_setup(&image)
            .expect("reserve actual installation")
            .expect("managed installation");
        let result = run_handoff(
            &data,
            &stage,
            || {
                let bytes = fs::read(stage.join(PACKAGE)).map_err(install_error)?;
                if bytes == b"V02-SYNTHETIC-INSTALLER" {
                    return Ok(());
                }
                Err(UpdaterError::VerificationFailed)
            },
            || {
                assert!(startup_blocked(&data));
                assert!(crate::lifecycle::acquire_installer_session_lock(&data).is_none());
                fs::write(
                    root.join("installer-entered"),
                    std::process::id().to_string(),
                )
                .map_err(install_error)?;
                let mut release = [0_u8; 1];
                std::io::stdin()
                    .read_exact(&mut release)
                    .map_err(install_error)?;
                if fail {
                    return Err(install_error("synthetic installer rejected"));
                }
                Ok(())
            },
        );
        assert_eq!(result.is_err(), fail);
        assert!(!stage.join(PACKAGE).exists());
        assert!(!stage.join(READY_FILE).exists());
    }

    #[test]
    fn msi_handoff_serializes_real_helpers_and_cleans_success_and_failure() {
        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if !matches!(self.0.try_wait(), Ok(Some(_))) {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }
        struct TempRoot(PathBuf);
        impl Drop for TempRoot {
            fn drop(&mut self) {
                fault_log::remove_dir_all(&self.0, "isolated MSI test directory cleanup");
            }
        }

        for fail in [false, true] {
            let root = TempRoot(std::env::temp_dir().join(format!(
                "cbx-v02-managed-msi-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            )));
            let data = root.0.join("data");
            fs::create_dir_all(&data).expect("data fixture");
            let program = root.0.join("program");
            let image = program.join(INSTALL_IMAGE);
            assert!(
                reserve_managed_setup(&image)
                    .expect("unmanaged legacy installation")
                    .is_none()
            );
            let setup_state = program.join(SETUP_STATE_DIR);
            fs::create_dir_all(&setup_state).expect("setup state");
            fs::write(setup_state.join("owner"), SETUP_OWNER).expect("setup ownership");
            fs::File::create(setup_state.join("lock")).expect("setup lock");
            let updates = data.join("updates");
            let stage = updates.join("staged-msi-handoff-fixture");
            fs::create_dir_all(&stage).expect("staging fixture");
            let unrelated = updates.join("unrelated.fixture");
            fs::write(&unrelated, b"PRESERVE").expect("unrelated fixture");
            fs::write(stage.join(PACKAGE), b"V02-SYNTHETIC-INSTALLER").expect("installer fixture");
            let sentinel = data.join("history.fixture");
            fs::write(&sentinel, b"V02-SYNTHETIC-HISTORY").expect("data sentinel");
            let old = crate::try_acquire_update_session_lock(&data).expect("old update session");
            let copied_helper = stage.join("clipboardx-msi-helper.exe");
            fs::copy(
                std::env::current_exe().expect("test executable"),
                &copied_helper,
            )
            .expect("copy isolated helper executable");
            let mut command = Command::new(&copied_helper);
            command
                .args(["--exact", "windows_msi::tests::isolated_msi_helper_process"])
                .env(ROOT_ENV, &root.0)
                .env_remove(FAIL_ENV)
                .stdin(Stdio::piped());
            if fail {
                command.env(FAIL_ENV, "1");
            }
            let mut helper = ChildGuard(command.spawn().expect("isolated helper"));
            wait_for_fixture_marker(&stage.join(READY_FILE), &mut helper.0);
            assert!(reserve_managed_setup(&image).is_err());
            assert!(!root.0.join("installer-entered").exists());
            assert!(
                stage.join(PACKAGE).exists(),
                "helper needs the package after parent exit"
            );
            drop(old);
            wait_for_fixture_marker(&root.0.join("installer-entered"), &mut helper.0);
            assert!(crate::try_acquire_update_session_lock(&data).is_none());
            helper
                .0
                .stdin
                .take()
                .expect("release pipe")
                .write_all(b"1")
                .expect("release helper");
            assert!(helper.0.wait().expect("reap helper").success());
            assert!(!stage.join(PACKAGE).exists());
            assert!(!stage.join(READY_FILE).exists());
            let next = crate::try_acquire_update_session_lock(&data).expect("next update session");
            let _setup = reserve_managed_setup(&image)
                .expect("next manual setup")
                .expect("managed setup");
            assert!(copied_helper.exists());
            assert_eq!(crate::prune_stale_updates_dir(&updates, Duration::ZERO), 1);
            assert!(!stage.exists());
            assert_eq!(fs::read(unrelated).expect("unrelated fixture"), b"PRESERVE");
            assert_eq!(
                fs::read(&sentinel).expect("data sentinel"),
                b"V02-SYNTHETIC-HISTORY"
            );
            drop(next);
            println!(
                "synthetic MSI success={} helper-pid={} reaped; stage pruned, data unchanged",
                !fail,
                helper.0.id()
            );
        }
    }
}
