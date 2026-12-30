use std::cell::RefCell;
use std::io;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_domain::{PlatformCapabilities, PlatformError};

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

    fn trim_allocator_caches(&self) {}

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
        SelfUpdateStrategy::LinuxTarballSwap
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

    // While guard is alive, a competing try_acquire_update_session_lock must fail with WouldBlock.
    assert!(try_acquire_update_session_lock(&data_dir).is_none());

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
    let reacquired = try_acquire_update_session_lock(&data_dir);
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
        |_| Ok(()),
    );
    assert_eq!(
        outcome.ok(),
        Some(UpdateApplyOutcome::SwappedPendingExitRelaunch {
            relaunch_target: target_ai.clone(),
        })
    );
    assert!(
        UpdateApplyOutcome::SwappedPendingExitRelaunch {
            relaunch_target: target_ai.clone(),
        }
        .should_exit_current_process()
    );
    assert!(!UpdateApplyOutcome::NoStagedUpdateReady.should_exit_current_process());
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
        |_| Ok(()),
    );
    assert_eq!(
        outcome.ok(),
        Some(UpdateApplyOutcome::SwappedPendingExitRelaunch {
            relaunch_target: target_bin.clone(),
        })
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
fn counterexample_linux_tarball_install_selects_tarball_swap_and_replaces_the_binary() {
    let root = std::env::temp_dir().join(format!(
        "cbx_updater_tarball_{}_{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let _ = fs::remove_dir_all(&root);
    assert!(fs::create_dir_all(&root).is_ok());

    let exe = root.join("clipboardx");
    assert!(fs::write(&exe, b"OLD").is_ok());
    assert_eq!(
        detect_self_update_strategy_for_os(OsKind::Linux, &exe),
        SelfUpdateStrategy::LinuxTarballSwap
    );
    assert_eq!(
        crate::release_asset_platform_key("linux-x86_64", SelfUpdateStrategy::LinuxTarballSwap),
        "linux-x86_64-tarball"
    );
    assert_eq!(
        crate::release_asset_platform_key("linux-x86_64", SelfUpdateStrategy::LinuxAppImageSwap),
        "linux-x86_64"
    );

    assert_eq!(
        crate::release_asset_platform_key("linux-aarch64", SelfUpdateStrategy::LinuxTarballSwap),
        "linux-aarch64-tarball"
    );
    assert_eq!(
        crate::release_asset_platform_key("linux-aarch64", SelfUpdateStrategy::LinuxAppImageSwap),
        "linux-aarch64"
    );

    let stage_dir = root.join("staged-tar-0.9.0");
    assert!(fs::create_dir_all(&stage_dir).is_ok());
    let staged_bin = stage_dir.join("clipboardx");
    assert!(fs::write(&staged_bin, b"NEW").is_ok());
    let staged = StagedUpdate::from_tarball_for_test(
        "0.9.0",
        "https://github.com/GXSZone/ClipboardX/releases/tag/v0.9.0",
        stage_dir,
        staged_bin,
    );
    let data_dir = root.join("data");
    assert!(fs::create_dir_all(&data_dir).is_ok());
    let system = TestSystem::new();
    let outcome = apply_staged_update_with(
        staged,
        ApplyEnv {
            data_dir: &data_dir,
            current_exe: &exe,
            strategy: SelfUpdateStrategy::LinuxTarballSwap,
            appimage_path: None,
        },
        &system,
        |_| Ok(()),
    );
    assert_eq!(
        outcome,
        Ok(UpdateApplyOutcome::SwappedPendingExitRelaunch {
            relaunch_target: exe.clone(),
        })
    );
    assert_eq!(fs::read(&exe).ok().as_deref(), Some(b"NEW".as_slice()));

    // The `.old` backup survives early startup and is reclaimed only on `confirm_startup_ready`.
    let backup = root.join("clipboardx.old");
    assert!(backup.exists());
    let mut guard = begin_startup_session_with_paths(&data_dir, OsKind::Linux, Some(&exe), None);
    assert!(backup.exists());
    guard.confirm_startup_ready();
    assert!(!backup.exists());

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

#[test]
fn startup_confirmation_cannot_retire_a_later_update() {
    for os in [OsKind::Windows, OsKind::Linux] {
        let root = temp_test_dir("later-update");
        let data = root.join("data");
        fs::create_dir_all(&data).expect("data");
        let live = root.join("clipboardx");
        let staged = root.join("next");
        fs::write(&live, b"confirmed").expect("current");
        fs::write(&staged, b"pending").expect("pending");
        let mut first = begin_startup_session_with_paths(&data, os, Some(&live), None);
        let backup = apply_atomic_binary_replacement(&staged, &live).expect("replace");
        assert!(!first.has_pending_backup_cleanup());
        first.confirm_startup_ready();
        drop(first);
        assert_eq!(fs::read(&backup).expect("rollback"), b"confirmed");
        let mut second = begin_startup_session_with_paths(&data, os, Some(&live), None);
        assert!(second.has_pending_backup_cleanup());
        second.confirm_startup_ready();
        drop(second);
        assert!(!backup.exists());
        fs::remove_dir_all(root).expect("cleanup");
    }
}

#[test]
fn counterexample_non_macos_old_backup_survives_startup_failure_and_cleans_only_on_ready() {
    for os in [OsKind::Windows, OsKind::Linux] {
        let root = std::env::temp_dir().join(format!(
            "cbx_updater_deferred_old_{}_{:?}_{}",
            std::process::id(),
            os,
            rand::random::<u64>()
        ));
        let _ = fs::remove_dir_all(&root);
        let data_dir = root.join("data");
        assert!(fs::create_dir_all(&data_dir).is_ok());

        let exe_name = if os == OsKind::Windows {
            "ClipboardX.exe"
        } else {
            "clipboardx"
        };
        let target_exe = root.join(exe_name);
        let staged_exe = root.join("staged.bin");
        assert!(fs::write(&target_exe, b"old-working-binary").is_ok());
        assert!(fs::write(&staged_exe, b"new-updated-binary").is_ok());
        let backup_path = apply_atomic_binary_replacement(&staged_exe, &target_exe)
            .expect("atomic replacement creates .old backup");
        assert!(backup_path.is_file());

        // Startup begins, then fails before confirm_startup_ready() -> .old must stay intact.
        {
            let mut guard =
                begin_startup_session_with_paths(&data_dir, os, Some(&target_exe), None);
            assert!(
                guard.has_pending_backup_cleanup(),
                "startup guard must detect on-disk .old backup before confirmation ({os:?})"
            );
            assert!(
                backup_path.is_file(),
                ".old backup must NOT be deleted inside begin_startup_session"
            );
            guard.mark_startup_failed("simulated storage migration failure");
            assert!(
                backup_path.is_file(),
                ".old backup must remain available after startup failure"
            );
        }
        assert!(backup_path.is_file());

        // Control: subsequent healthy startup removes .old only when confirm_startup_ready runs.
        let mut ready_guard =
            begin_startup_session_with_paths(&data_dir, os, Some(&target_exe), None);
        assert!(backup_path.is_file());
        ready_guard.confirm_startup_ready();
        assert!(
            !backup_path.exists(),
            ".old backup must be reclaimed once startup is confirmed ready"
        );

        drop(ready_guard);
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn counterexample_linux_startup_ready_cleans_legacy_daemon_backup_and_normalizes_target() {
    let root = std::env::temp_dir().join(format!(
        "cbx-legacy-daemon-cleanup-ce-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let bin_dir = root.join("bin");
    let data_dir = root.join("data");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    assert!(fs::create_dir_all(&data_dir).is_ok());

    let primary_exe = bin_dir.join("clipboardx");
    let legacy_daemon = bin_dir.join("clipboardx-daemon");
    let legacy_backup = crate::installer::backup_path_for(&legacy_daemon);
    assert!(fs::write(&primary_exe, b"new-bin").is_ok());
    assert!(fs::write(&legacy_backup, b"old-daemon").is_ok());

    assert_eq!(
        crate::installer::canonical_linux_tarball_target(&legacy_daemon),
        primary_exe,
        "legacy daemon launch must normalize tarball updates to the sibling primary binary"
    );

    let mut guard =
        begin_startup_session_with_paths(&data_dir, OsKind::Linux, Some(&primary_exe), None);
    assert!(legacy_backup.is_file());
    guard.confirm_startup_ready();
    assert!(
        !legacy_backup.exists(),
        "legacy clipboardx-daemon.old must be removed once startup is confirmed ready"
    );

    drop(guard);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn property_canonical_linux_tarball_target_never_points_to_legacy_daemon_when_primary_exists() {
    for dir in ["/usr/local/bin", "/opt/clipboardx", "/home/user/.local/bin"] {
        let legacy = Path::new(dir).join("clipboardx-daemon");
        let primary = Path::new(dir).join("clipboardx");
        assert_eq!(
            crate::installer::canonical_linux_tarball_target_with(&legacy, |p| p == primary),
            primary
        );
        assert_eq!(
            crate::installer::canonical_linux_tarball_target_with(&primary, |_| true),
            primary
        );
        assert_eq!(
            crate::installer::canonical_linux_tarball_target_with(&legacy, |_| false),
            legacy
        );
    }
}
#[test]
fn update_session_child_fixture() {
    let Some(root) = std::env::var_os("CBX_TEST_UPDATE_SESSION_CHILD") else {
        return;
    };
    let root = PathBuf::from(root);
    let data = root.join("data");
    let mut guard = begin_startup_session(&data);
    if std::env::var_os("CBX_TEST_UPDATE_SESSION_BUSY").is_some() {
        assert!(guard.should_abort_startup());
        assert!(guard.mark_opening_data().is_err());
        assert!(guard.take_recovery_notice().is_none());
        return;
    }
    assert!(guard.holds_session_lock());
    assert!(guard.mark_opening_data().is_ok());
    fs::write(root.join("ready"), std::process::id().to_string()).expect("publish ready");
    let mut signal = [0_u8; 1];
    std::io::Read::read_exact(&mut std::io::stdin(), &mut signal).ok();
}

#[test]
fn counterexample_competing_process_cannot_enter_data_before_session_released() -> io::Result<()> {
    let root = temp_test_dir("update-session-subprocess");
    let outcome = (|| {
        let data = root.join("data");
        fs::create_dir(&data)?;
        fs::write(data.join("history.fixture"), b"V02-SYNTHETIC-DATA")?;
        let current_exe = std::env::current_exe()?;
        let command = || {
            let mut proc = Command::new(&current_exe);
            proc.args(["--exact", "lifecycle::tests::update_session_child_fixture"])
                .env("CBX_TEST_UPDATE_SESSION_CHILD", &root);
            proc
        };
        let mut child = command().stdin(std::process::Stdio::piped()).spawn()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let ready = root.join("ready");
        while !ready.is_file() && Instant::now() < deadline && child.try_wait()?.is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let held = ready.is_file();
        let contender = if held {
            command().env("CBX_TEST_UPDATE_SESSION_BUSY", "1").status()
        } else {
            Err(io::Error::other("update session holder failed to start"))
        };
        let exited = child.kill().and_then(|()| child.wait());
        assert!(contender?.success());
        assert!(!exited?.success());
        let mut next = begin_startup_session(&data);
        assert!(next.holds_session_lock());
        assert!(next.mark_opening_data().is_ok());
        println!(
            "holder pid {} reaped; successor acquired update session",
            child.id()
        );
        assert_eq!(
            fs::read(data.join("history.fixture"))?,
            b"V02-SYNTHETIC-DATA"
        );
        let mut files = fs::read_dir(&data)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        files.sort();
        assert_eq!(
            files,
            ["history.fixture", "update-session.lock"].map(OsString::from)
        );
        assert_eq!(fs::metadata(data.join("update-session.lock"))?.len(), 0);
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    outcome
}

#[test]
fn counterexample_mutated_stage_cannot_replace_runnable_previous_version() -> io::Result<()> {
    let root = temp_test_dir("update-mutated-stage");
    let outcome = (|| {
        let installed = root.join(if OsKind::from_std_env().is_windows() {
            "clipboardx.exe"
        } else {
            "clipboardx"
        });
        let staged = root.join("staged-binary");
        let data = root.join("data");
        fs::create_dir(&data)?;
        fs::write(data.join("history.fixture"), b"V02-SYNTHETIC-DATA")?;
        fs::copy(std::env::current_exe()?, &installed)?;
        let old = crate::installer::compute_file_sha256(&installed).expect("old binary digest");
        fs::write(&staged, b"V02-SYNTHETIC-VERIFIED")?;
        let staged_update = StagedUpdate::from_executable_for_test("9.0.0", "", staged.clone());
        fs::write(&staged, b"V02-SYNTHETIC-MUTATED")?;
        let result = apply_staged_update_with(
            staged_update,
            ApplyEnv {
                data_dir: &data,
                current_exe: &installed,
                strategy: SelfUpdateStrategy::AtomicBinarySwap,
                appimage_path: None,
            },
            &TestSystem::new(),
            |_| Ok(()),
        );
        assert!(matches!(result, Err(UpdaterError::VerificationFailed)));
        assert!(!staged.exists());
        assert!(!backup_path_for(&installed).exists());
        assert_eq!(
            crate::installer::compute_file_sha256(&installed)
                .ok()
                .as_deref(),
            Some(old.as_str())
        );
        assert!(
            Command::new(&installed)
                .arg("--list")
                .stdout(std::process::Stdio::null())
                .status()?
                .success()
        );
        assert_eq!(
            fs::read(data.join("history.fixture"))?,
            b"V02-SYNTHETIC-DATA"
        );
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    outcome
}
