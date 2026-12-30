//! Process startup and relaunch paths for the desktop binary.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cbx_config::{AppPaths, paths::cli_options};
use cbx_domain::SingleInstanceWakeup;
use cbx_platform::{PlatformBundle, SystemBackend, send_single_instance_wakeup};
use cbx_updater::{UpdateRecoveryNotice, UpdateStartupGuard};
pub use cbx_updater::{
    UpdateSessionLock, allows_update_startup_handoff, begin_locked_startup_session,
    begin_startup_session, handle_updater_cli_args, try_acquire_update_session_lock,
};

use crate::cli;
use crate::diagnose;

/// Locks storage before migration and defers migration during update handoffs.
pub fn prepare_startup_storage(
    update_handoff: bool,
) -> Result<(AppPaths, UpdateStartupGuard), cbx_domain::ClipboardXError> {
    let mut locks = BTreeMap::new();
    let mut lock_dir = |data_dir: &Path| acquire_startup_root_lock(&mut locks, data_dir);
    let paths = if update_handoff {
        let paths = AppPaths::resolve_default()?;
        lock_dir(&paths.data_dir)?;
        paths
    } else {
        AppPaths::reconcile_startup_migration_and_resolve(lock_dir)?.0
    };
    let lock = locks.remove(&paths.data_dir).ok_or_else(|| {
        cbx_domain::ClipboardXError::config("active storage update session lock is missing")
    })?;
    let startup = begin_locked_startup_session(&paths.data_dir, lock);
    Ok((paths, startup))
}

fn acquire_startup_root_lock(
    locks: &mut BTreeMap<PathBuf, UpdateSessionLock>,
    data_dir: &Path,
) -> Result<(), cbx_domain::ClipboardXError> {
    if !locks.contains_key(data_dir) {
        let lock = try_acquire_update_session_lock(data_dir).ok_or_else(|| {
            cbx_domain::ClipboardXError::config("data directory update session is unavailable")
        })?;
        if !allows_update_startup_handoff() {
            return Err(cbx_domain::ClipboardXError::config(
                "invalid ClipboardX update startup request",
            ));
        }
        locks.insert(data_dir.to_owned(), lock);
    }
    Ok(())
}

pub fn detect_saved_locale(config_path: &Path) -> &'static str {
    let Ok(raw) = std::fs::read_to_string(config_path) else {
        return "zh-CN";
    };
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            break;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        if key.trim() == "locale" {
            let val = val.split('#').next().unwrap_or(val).trim();
            let unquoted = val
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(val);
            if unquoted == "en-US" {
                return "en-US";
            }
            if unquoted == "zh-CN" {
                return "zh-CN";
            }
        }
    }
    "zh-CN"
}

pub fn format_bootstrap_failure_dialog(
    locale: &str,
    error_message: &str,
    logs_dir: &Path,
) -> (String, String, String) {
    let logs_display = logs_dir.display().to_string();
    let title = cbx_config::t!("app.startup_failed_title", locale = locale).into_owned();
    let message = cbx_config::t!(
        "app.startup_failed_message",
        locale = locale,
        error = error_message,
        logs_dir = logs_display
    )
    .into_owned();
    let open_logs = cbx_config::t!("app.startup_failed_open_logs", locale = locale).into_owned();
    (title, message, open_logs)
}

/// Presents a native OS error dialog offering to reveal the logs directory when startup fails.
pub fn present_bootstrap_failure_dialog(
    system: &dyn SystemBackend,
    paths: &AppPaths,
    error_message: &str,
) {
    let locale = detect_saved_locale(&paths.config_path);
    cbx_config::i18n::set_locale(locale);
    let (title, message, open_logs_label) =
        format_bootstrap_failure_dialog(locale, error_message, &paths.logs_dir);
    match system.show_native_confirm_dialog(&title, &message, &open_logs_label) {
        Ok(true) => {
            let _ = std::fs::create_dir_all(&paths.logs_dir);
            if let Err(err) = system.reveal_file_in_os(&paths.logs_dir.to_string_lossy()) {
                tracing::warn!(error = %err, "could not open ClipboardX logs directory");
            }
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(error = %err, "could not display ClipboardX startup failure dialog");
        }
    }
}

pub fn is_update_handoff_launch(args: &[String]) -> bool {
    cli::has_flag(args, "--start-macos-update")
}

/// Handle immediate requests without acquiring the single-instance lock or initializing a GUI.
pub fn startup_args(default_bin_name: &str) -> Option<Vec<String>> {
    crate::host::shared::record_initial_launch_executable();
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--native-ocr-worker")) {
        run_native_ocr_worker_and_exit();
    }

    let args: Vec<String> = std::env::args().collect();
    let text = if let Some(early) = cli::detect_early_cli_action(&args) {
        let bin_name = cli::cli_binary_display_name(&args, default_bin_name);
        match early {
            cli::EarlyCliAction::Help => cli::format_cli_help(&bin_name, env!("CARGO_PKG_VERSION")),
            cli::EarlyCliAction::Version => {
                cli::format_cli_version(&bin_name, env!("CARGO_PKG_VERSION"))
            }
        }
    } else if cli::has_flag(&args, "--diagnose") {
        let paths = AppPaths::resolve_default().ok();
        let report = diagnose::collect_diagnostic_report(&PlatformBundle::detect(), paths.as_ref());
        diagnose::format_diagnostic_markdown(&report)
    } else {
        return Some(args);
    };
    let _ = writeln!(std::io::stdout(), "{text}");
    let _ = std::io::stdout().flush();
    None
}

/// Installs or updates the optional desktop-shell companion bridge extension from CLI and prints
/// a concise status summary to stdout/stderr.
pub fn run_install_companion_bridge_cli() -> ExitCode {
    let platform = PlatformBundle::detect();
    match platform.system.install_desktop_companion_bridge() {
        Ok(report) => {
            let _ = writeln!(
                std::io::stdout(),
                "Installed companion bridge to: {}",
                report.install_dir
            );
            if report.status_after.is_active() {
                let _ = writeln!(
                    std::io::stdout(),
                    "Status: active (org.clipboardx.GnomeBridge is live). Restart ClipboardX if it was already running."
                );
            } else if report.restart_session_recommended {
                let _ = writeln!(
                    std::io::stdout(),
                    "Status: installed (inactive). Log out and back into your GNOME Wayland session, then run `gnome-extensions enable clipboardx-bridge@gxszone.github.io`."
                );
            } else {
                let _ = writeln!(
                    std::io::stdout(),
                    "Status: installed (enabled_automatically={}). Enable `ClipboardX Wayland Bridge` in GNOME Extensions if needed.",
                    report.enabled_automatically
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            let _ = writeln!(
                std::io::stderr(),
                "Companion bridge installation failed: {err}"
            );
            ExitCode::FAILURE
        }
    }
}

fn parse_native_ocr_worker_lang_hint(args: &[String]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--lang" {
            return iter
                .next()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
        }
        if let Some(val) = arg.strip_prefix("--lang=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn run_native_ocr_worker_and_exit() -> ! {
    let args: Vec<String> = std::env::args().collect();
    let lang_hint = parse_native_ocr_worker_lang_hint(&args);
    let mut png_bytes = Vec::new();
    let provider = PlatformBundle::detect().system.native_ocr_provider();
    let exit_code = match std::io::stdin().read_to_end(&mut png_bytes) {
        Ok(_) => match provider.recognize_png(&png_bytes, lang_hint.as_deref()) {
            Ok(output) => {
                let _ = std::io::stdout().write_all(output.full_text.as_bytes());
                let _ = std::io::stdout().flush();
                0
            }
            Err(err) => {
                let _ = writeln!(std::io::stderr(), "{err}");
                1
            }
        },
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "read stdin failed: {err}");
            1
        }
    };
    std::process::exit(exit_code);
}

pub fn confirm_startup(
    guard: &mut UpdateStartupGuard,
    system: &Arc<dyn SystemBackend>,
    recovery_notice: Option<UpdateRecoveryNotice>,
) {
    guard.confirm_startup_ready();
    if let Some(notice) = recovery_notice {
        let system = Arc::clone(system);
        if let Err(err) = std::thread::Builder::new()
            .name("clipboardx-update-recovery-notice".to_owned())
            .spawn(move || present_update_recovery_notice(&notice, system.as_ref()))
        {
            tracing::warn!(error = %err, "failed to spawn update recovery notice thread");
        }
    }
}

fn present_update_recovery_notice(notice: &UpdateRecoveryNotice, system: &dyn SystemBackend) {
    let title = cbx_config::t!("settings.about.recovery_title");
    let message = cbx_config::t!(
        "settings.about.recovery_message",
        error = notice.error_message,
        path = notice.retained_previous_path.display()
    );
    let reveal = cbx_config::t!("settings.about.recovery_reveal");
    match system.show_native_confirm_dialog(&title, &message, &reveal) {
        Ok(true) => {
            if let Err(err) = notice.reveal_retained_backup(system) {
                tracing::warn!(error = %err, "could not reveal previous ClipboardX application");
            }
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(error = %err, "could not display ClipboardX update recovery dialog");
        }
    }
}

pub fn parse_cli_paste_slot_or_report(args: &[String]) -> Result<Option<u8>, ExitCode> {
    match cli::parse_paste_slot_arg(args) {
        cli::PasteSlotCliArg::NotProvided => Ok(None),
        cli::PasteSlotCliArg::Slot(slot) => Ok(Some(slot)),
        cli::PasteSlotCliArg::Invalid => {
            let _ = writeln!(
                std::io::stderr(),
                "ClipboardX: invalid --paste-slot value (expected an integer between 1 and 9)"
            );
            Err(ExitCode::FAILURE)
        }
    }
}

pub enum SingleInstanceAttempt {
    Acquired(Box<dyn Send>),
    SignaledExisting,
    SignalFailed(String),
    /// The single-instance lock could not be created/opened due to an OS I/O failure; this is
    /// NOT "another instance is running" and must abort startup without sending a wakeup.
    LockFailed,
}

pub fn acquire_or_wake(
    platform: &PlatformBundle,
    toggle_requested: bool,
    paste_slot: Option<u8>,
) -> SingleInstanceAttempt {
    match platform.desktop.try_acquire_single_instance_checked() {
        Ok(Some(guard)) => return SingleInstanceAttempt::Acquired(guard),
        Ok(None) => {}
        Err(err) => {
            let _ = writeln!(
                std::io::stderr(),
                "ClipboardX failed to acquire single-instance lock: {err}"
            );
            return SingleInstanceAttempt::LockFailed;
        }
    }
    let paths = match AppPaths::resolve_default() {
        Ok(paths) => paths,
        Err(err) => return SingleInstanceAttempt::SignalFailed(err.to_string()),
    };
    let sig = wakeup_signal_kind(toggle_requested, paste_slot);
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    match deliver_wakeup(
        &paths.data_dir,
        sig,
        || platform.desktop.send_wakeup_fast(&paths.data_dir, sig),
        || {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(25)));
            true
        },
    ) {
        Ok(()) => SingleInstanceAttempt::SignaledExisting,
        Err(err) => SingleInstanceAttempt::SignalFailed(err.to_string()),
    }
}

/// Retry only before a transport has accepted the command.
fn deliver_wakeup(
    dir: &Path,
    signal: SingleInstanceWakeup,
    mut native: impl FnMut() -> bool,
    mut retry: impl FnMut() -> bool,
) -> std::io::Result<()> {
    loop {
        if native() {
            return Ok(());
        }
        match send_single_instance_wakeup(dir, signal) {
            Err(err)
                if err.kind() == std::io::ErrorKind::NotConnected
                    && !matches!(signal, SingleInstanceWakeup::PasteSlot(_))
                    && retry() =>
            {
                continue;
            }
            result => return result,
        }
    }
}

pub const fn wakeup_signal_kind(
    toggle_requested: bool,
    paste_slot: Option<u8>,
) -> SingleInstanceWakeup {
    if let Some(slot) = paste_slot {
        SingleInstanceWakeup::PasteSlot(slot)
    } else if toggle_requested {
        SingleInstanceWakeup::Toggle
    } else {
        SingleInstanceWakeup::Wake
    }
}

pub fn build_relaunch_args(args: &[String]) -> Vec<String> {
    let mut kept = Vec::new();
    for (arg, value) in cli_options(args) {
        if arg == "--data-dir"
            && let Some(path) = value
        {
            kept.push(arg.to_owned());
            kept.push(path.to_owned());
        } else if arg.starts_with("--data-dir=") {
            kept.push(arg.to_owned());
        }
    }
    kept
}

fn resolve_relaunch_executable(explicit_target: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(explicit) = explicit_target.filter(|p| !p.as_os_str().is_empty()) {
        return Some(crate::host::shared::strip_cbx_prev_backup_suffix(explicit));
    }
    if let Some(appimage) = std::env::var_os("APPIMAGE").filter(|v| !v.is_empty()) {
        let candidate = crate::host::shared::strip_cbx_prev_backup_suffix(PathBuf::from(appimage));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    crate::host::shared::initial_launch_executable()
        .or_else(|| std::env::current_exe().ok())
        .map(crate::host::shared::strip_cbx_prev_backup_suffix)
}

/// Startup-session, rolling-log, and single-instance locks MUST be dropped before this call so the
/// successor acquires all locks cleanly and inherits a clean-room host loader environment.
///
/// Returns `Ok(false)` when no relaunch was requested, `Ok(true)` when the successor spawned,
/// or `Err` when a requested relaunch could not resolve or spawn the target executable.
pub fn relaunch_if_requested(
    cli_args: &[String],
    system: &dyn SystemBackend,
) -> Result<bool, String> {
    let Some(explicit_target) = crate::host::shared::take_relaunch_request_on_exit() else {
        return Ok(false);
    };
    let Some(exe) = resolve_relaunch_executable(explicit_target) else {
        return Err("could not resolve relaunch executable path".to_owned());
    };
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(build_relaunch_args(cli_args));
    system.configure_external_child_command(&mut cmd);
    cmd.spawn()
        .map(|_| true)
        .map_err(|err| format!("failed to spawn relaunch target `{}`: {err}", exe.display()))
}

pub struct TempSmokeDirGuard(Option<PathBuf>);

impl Drop for TempSmokeDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

pub fn smoke_dir(data_dir: Option<PathBuf>, prefix: &str) -> (PathBuf, TempSmokeDirGuard) {
    if let Some(dir) = data_dir {
        return (dir, TempSmokeDirGuard(None));
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("{prefix}_{}_{nanos}", std::process::id()));
    (dir.clone(), TempSmokeDirGuard(Some(dir)))
}

pub fn smoke_watchdog(name: &str, seconds: u64, message: &'static str) -> Arc<AtomicBool> {
    let completed = Arc::new(AtomicBool::new(false));
    let watchdog_done = Arc::clone(&completed);
    if let Err(err) = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            std::thread::sleep(Duration::from_secs(seconds));
            if !watchdog_done.load(Ordering::Acquire) {
                let _ = writeln!(std::io::stderr(), "{message}");
                std::process::exit(2);
            }
        })
    {
        let _ = writeln!(
            std::io::stderr(),
            "smoke_watchdog({name}): failed to spawn watchdog thread: {err}"
        );
    }
    completed
}

#[cfg(test)]
mod relaunch_tests {
    use std::path::PathBuf;

    use cbx_platform::PlatformBundle;

    use super::*;

    #[test]
    fn cold_launch_waits_for_receiver_and_never_enqueues_twice() -> std::io::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "cbx-cold-wakeup-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(std::io::Error::other)?
                .as_nanos()
        ));
        let signal = SingleInstanceWakeup::Toggle;
        assert!(deliver_wakeup(&dir, signal, || false, || false).is_err());
        let mut retries = 0;
        assert!(
            deliver_wakeup(
                &dir,
                SingleInstanceWakeup::PasteSlot(1),
                || false,
                || {
                    retries += 1;
                    false
                }
            )
            .is_err()
        );
        assert_eq!(retries, 0);
        let mut attempts = 0;
        deliver_wakeup(
            &dir,
            signal,
            || {
                attempts += 1;
                attempts == 2
            },
            || true,
        )?;
        assert_eq!(attempts, 2);
        assert!(!dir.exists());
        let mut inbox = None;
        deliver_wakeup(
            &dir,
            signal,
            || false,
            || {
                if inbox.is_some() {
                    return false;
                }
                inbox = cbx_platform::FileWakeupInbox::open(&dir).ok();
                inbox.is_some()
            },
        )?;
        let inbox = inbox.ok_or_else(|| std::io::Error::other("missing inbox"))?;
        deliver_wakeup(&dir, signal, || true, || false)?;
        assert_eq!(inbox.poll(), Some(signal));
        assert_eq!(inbox.poll(), None);
        drop(inbox);
        std::fs::remove_dir_all(dir)
    }

    #[test]
    fn held_update_lock_preserves_the_pending_storage_migration()
    -> Result<(), Box<dyn std::error::Error>> {
        use cbx_config::{PendingStorageMigration, StorageLocationConfig, StorageSwitchMode};
        use std::fs;

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let base = std::env::temp_dir().join(format!(
            "cbx-startup-lock-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir(&base)?;
        let fixture = Fixture(base);
        let bootstrap = fixture.0.join("ClipboardX");
        let source = fixture.0.join("source");
        let target = fixture.0.join("target");
        fs::create_dir(&source)?;
        fs::write(source.join("history.db"), b"synthetic history")?;
        cbx_config::save_storage_location_config_atomic(
            &bootstrap,
            &StorageLocationConfig {
                custom_data_dir: Some(source.clone()),
                pending_migration: Some(PendingStorageMigration {
                    from_dir: source.clone(),
                    to_dir: target.clone(),
                    target_is_default: false,
                    mode: StorageSwitchMode::MigrateCurrent,
                }),
                ..StorageLocationConfig::default()
            },
        )?;
        let pointer = cbx_config::storage_location_pointer_path(&bootstrap);
        let saved = fs::read(&pointer)?;
        let competing =
            try_acquire_update_session_lock(&target).ok_or("failed to reserve test lock")?;
        let mut locks = BTreeMap::new();
        let result = AppPaths::reconcile_and_resolve_with_inputs(
            cbx_domain::OsKind::Windows,
            &[],
            None,
            |key| (key == "LOCALAPPDATA").then(|| fixture.0.as_os_str().to_owned()),
            |dir| acquire_startup_root_lock(&mut locks, dir),
        );
        assert!(result.is_err());
        assert_eq!(fs::read(pointer)?, saved);
        assert_eq!(fs::read(source.join("history.db"))?, b"synthetic history");
        assert!(!target.join("history.db").exists());
        drop(locks);
        drop(competing);
        assert!(try_acquire_update_session_lock(&target).is_some());
        Ok(())
    }

    #[test]
    fn counterexample_relaunch_missing_executable_returns_error() {
        let _guard = crate::host::shared::relaunch_test_guard();
        let _ = crate::host::shared::take_relaunch_request_on_exit();
        let missing =
            std::env::temp_dir().join(format!("cbx_missing_relaunch_bin_{}", std::process::id()));
        let _ = std::fs::remove_file(&missing);
        crate::host::shared::request_relaunch_on_exit(Some(missing));
        let platform = PlatformBundle::detect();
        let res = relaunch_if_requested(&["clipboardx".to_owned()], platform.system.as_ref());
        assert!(
            res.is_err(),
            "relaunch must return Err so main exits non-zero when spawn fails"
        );

        // Control: no relaunch requested returns Ok(false).
        let none_res = relaunch_if_requested(&["clipboardx".to_owned()], platform.system.as_ref());
        assert_eq!(none_res, Ok(false));

        // Verify resolve_relaunch_executable strips `.cbx-prev` suffix cleanly.
        let suffixed = PathBuf::from("/tmp/ClipboardX.AppImage.cbx-prev");
        assert_eq!(
            resolve_relaunch_executable(Some(suffixed)),
            Some(PathBuf::from("/tmp/ClipboardX.AppImage"))
        );
    }
}
