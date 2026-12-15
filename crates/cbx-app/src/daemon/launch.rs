//! Shared process startup and relaunch paths for the desktop binary and the thin daemon.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cbx_engine::{AppPaths, paths::cli_options};
use cbx_model::{ClipboardXError, SingleInstanceWakeup};
use cbx_platform::{PlatformBundle, SystemBackend, send_single_instance_wakeup};
use cbx_updater::{UpdateRecoveryNotice, UpdateStartupGuard};

use crate::{daemon, diagnose, logging, runtime};

pub(crate) fn detect_saved_locale(config_path: &Path) -> &'static str {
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

pub(crate) fn format_bootstrap_failure_dialog(
    locale: &str,
    error_message: &str,
    logs_dir: &Path,
) -> (String, String, String) {
    let logs_display = logs_dir.display().to_string();
    let title = crate::t!("app.startup_failed_title", locale = locale).into_owned();
    let message = crate::t!(
        "app.startup_failed_message",
        locale = locale,
        error = error_message,
        logs_dir = logs_display
    )
    .into_owned();
    let open_logs = crate::t!("app.startup_failed_open_logs", locale = locale).into_owned();
    (title, message, open_logs)
}

/// Presents a native OS error dialog offering to reveal the logs directory when startup fails.
pub(crate) fn present_bootstrap_failure_dialog(
    system: &dyn SystemBackend,
    paths: &AppPaths,
    error_message: &str,
) {
    let locale = detect_saved_locale(&paths.config_path);
    crate::i18n::set_locale(locale);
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

pub(crate) fn is_update_handoff_launch(args: &[String]) -> bool {
    daemon::has_flag(args, "--start-macos-update")
}

/// Handle immediate requests without acquiring the single-instance lock or initializing a GUI.
pub(crate) fn startup_args() -> Option<Vec<String>> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--native-ocr-worker")) {
        run_native_ocr_worker_and_exit();
    }

    let args: Vec<String> = std::env::args().collect();
    let text = if let Some(early) = daemon::detect_early_cli_action(&args) {
        let bin_name = daemon::cli_binary_display_name(&args, env!("CARGO_BIN_NAME"));
        match early {
            daemon::EarlyCliAction::Help => {
                daemon::format_cli_help(&bin_name, env!("CARGO_PKG_VERSION"))
            }
            daemon::EarlyCliAction::Version => {
                daemon::format_cli_version(&bin_name, env!("CARGO_PKG_VERSION"))
            }
        }
    } else if daemon::has_flag(&args, "--diagnose") {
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

pub(crate) fn confirm_startup(
    guard: &mut UpdateStartupGuard,
    system: &Arc<dyn SystemBackend>,
    recovery_notice: Option<UpdateRecoveryNotice>,
) {
    guard.confirm_startup_ready();
    if let Some(notice) = recovery_notice {
        let system = Arc::clone(system);
        std::thread::spawn(move || present_update_recovery_notice(&notice, system.as_ref()));
    }
}

fn present_update_recovery_notice(notice: &UpdateRecoveryNotice, system: &dyn SystemBackend) {
    let title = crate::t!("settings.about.recovery_title");
    let message = crate::t!(
        "settings.about.recovery_message",
        error = notice.error_message,
        path = notice.retained_previous_path.display()
    );
    let reveal = crate::t!("settings.about.recovery_reveal");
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

pub(crate) fn run_daemon(
    paths: AppPaths,
    cli_data_dir: Option<&Path>,
    start_minimized: bool,
    startup_guard: &mut UpdateStartupGuard,
    system: &Arc<dyn SystemBackend>,
) -> Result<ExitCode, ClipboardXError> {
    let recovery_notice = startup_guard.take_recovery_notice();
    let guard = RefCell::new(startup_guard);
    daemon::host::run_thin_daemon(
        paths,
        cli_data_dir,
        start_minimized,
        false,
        || {
            guard
                .borrow_mut()
                .mark_opening_data()
                .map_err(ClipboardXError::from)
        },
        || confirm_startup(&mut guard.borrow_mut(), system, recovery_notice),
    )
    .inspect_err(|err| guard.borrow_mut().mark_startup_failed(&err.to_string()))
}

pub(crate) fn acquire_or_wake(
    platform: &PlatformBundle,
    toggle_requested: bool,
) -> Option<Box<dyn Send>> {
    let guard = platform.desktop.try_acquire_single_instance();
    if guard.is_none()
        && let Ok(paths) = AppPaths::resolve_default()
    {
        let sig = wakeup_signal_kind(toggle_requested);
        if !platform.desktop.send_wakeup_fast(&paths.data_dir, sig) {
            let _ = send_single_instance_wakeup(&paths.data_dir, sig);
        }
    }
    guard
}

pub(crate) const fn wakeup_signal_kind(toggle_requested: bool) -> SingleInstanceWakeup {
    if toggle_requested {
        SingleInstanceWakeup::Toggle
    } else {
        SingleInstanceWakeup::Wake
    }
}

pub(crate) fn build_relaunch_args(args: &[String]) -> Vec<String> {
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

fn resolve_relaunch_executable() -> Option<PathBuf> {
    if let Some(appimage) = std::env::var_os("APPIMAGE").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(appimage);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    std::env::current_exe().ok()
}

/// Both the log handle and single-instance lock must be released before this call.
pub(crate) fn relaunch_if_requested(cli_args: &[String]) {
    if !runtime::take_relaunch_on_exit() {
        return;
    }
    let Some(exe) = resolve_relaunch_executable() else {
        return;
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(build_relaunch_args(cli_args));
    let _ = cmd.spawn();
}

pub(crate) struct TempSmokeDirGuard(Option<PathBuf>);

impl Drop for TempSmokeDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

pub(crate) fn smoke_dir(data_dir: Option<PathBuf>, prefix: &str) -> (PathBuf, TempSmokeDirGuard) {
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

pub(crate) fn smoke_watchdog(name: &str, seconds: u64, message: &'static str) -> Arc<AtomicBool> {
    let completed = Arc::new(AtomicBool::new(false));
    let watchdog_done = Arc::clone(&completed);
    let _ = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            std::thread::sleep(Duration::from_secs(seconds));
            if !watchdog_done.load(Ordering::Acquire) {
                let _ = writeln!(std::io::stderr(), "{message}");
                std::process::exit(2);
            }
        });
    completed
}

pub(crate) fn run_daemon_smoke_test(data_dir_override: Option<PathBuf>) -> ExitCode {
    let (data_dir, _cleanup_guard) = smoke_dir(data_dir_override, "clipboardx_daemon_smoke");
    let completed = smoke_watchdog(
        "clipboardx-daemon-smoke-watchdog",
        30,
        "CLIPBOARDX_DAEMON_SMOKE_TIMEOUT: thin daemon smoke test did not finish within 30s",
    );
    let paths = AppPaths::from_root(data_dir.clone());
    let _log_guard =
        logging::init_logging_at_with_role(&paths.logs_dir, logging::LogProcessRole::Daemon);
    let outcome =
        daemon::host::run_thin_daemon(paths, Some(&data_dir), true, true, || Ok(()), || {});
    completed.store(true, Ordering::Release);
    match outcome {
        Ok(code) => {
            let _ = writeln!(std::io::stdout(), "CLIPBOARDX_DAEMON_SMOKE_OK");
            code
        }
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "CLIPBOARDX_DAEMON_SMOKE_ERR: {err}");
            ExitCode::FAILURE
        }
    }
}
