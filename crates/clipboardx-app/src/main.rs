#![forbid(unsafe_code)]
#![cfg_attr(all(not(test), target_os = "windows"), windows_subsystem = "windows")]

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(test)]
mod headless_ui_tests;
mod history;
mod icons;
mod settings;
mod shell;
mod state;
mod theme;
mod vault;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clipboardx_core::AppPaths;
use clipboardx_model::{CapturedClipboardEvent, ClipboardPayload};
use clipboardx_ocr::native_provider;
use clipboardx_updater::{UpdateRecoveryNotice, begin_startup_session, handle_updater_cli_args};
use gpui_kit::{
    AppContext, Bounds, QuitMode, Styled, WindowBounds, WindowKind, WindowOptions, point, px, size,
};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

use crate::shell::{AppWorkspaceView, ShellController};
use crate::state::AppRuntime;

rust_i18n::i18n!("../../locales", fallback = "zh-CN");

const MAX_LOG_BYTES_PER_SESSION: usize = 16 * 1024 * 1024;
const MAX_CRASH_LOG_BYTES: u64 = 1024 * 1024;
const LOG_TRUNCATED_NOTICE: &[u8] =
    b"\n[ClipboardX] log size limit reached for this session; further log entries suppressed\n";

struct BoundedLogWriter<W: Write> {
    inner: W,
    written_bytes: usize,
    max_bytes: usize,
    truncated: bool,
}

impl<W: Write> BoundedLogWriter<W> {
    fn new(inner: W, max_bytes: usize) -> Self {
        Self {
            inner,
            written_bytes: 0,
            max_bytes,
            truncated: false,
        }
    }
}

impl<W: Write> Write for BoundedLogWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.truncated {
            return Ok(buf.len());
        }
        if self.written_bytes.saturating_add(buf.len()) > self.max_bytes {
            self.truncated = true;
            let _ = self.inner.write_all(LOG_TRUNCATED_NOTICE);
            let _ = self.inner.flush();
            return Ok(buf.len());
        }
        let n = self.inner.write(buf)?;
        self.written_bytes = self.written_bytes.saturating_add(n);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn format_sanitized_panic_record(
    epoch_secs: u64,
    thread_name: &str,
    location: Option<(&str, u32, u32)>,
    static_payload: Option<&'static str>,
    is_dynamic_string: bool,
) -> String {
    let loc = match location {
        Some((file, line, col)) => format!("{file}:{line}:{col}"),
        None => "unknown:0:0".to_owned(),
    };
    let summary = if let Some(msg) = static_payload {
        let single_line: String = msg
            .chars()
            .take(160)
            .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
            .collect();
        single_line
    } else if is_dynamic_string {
        "<redacted dynamic panic payload>".to_owned()
    } else {
        "<non-string panic payload>".to_owned()
    };
    format!("ts={epoch_secs} thread={thread_name} location={loc} reason={summary}\n")
}

fn install_sanitized_panic_hook(logs_dir: PathBuf) {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let epoch_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("unnamed");
        let location = info.location().map(|l| (l.file(), l.line(), l.column()));
        let static_payload = info.payload().downcast_ref::<&'static str>().copied();
        let is_dynamic_string = info.payload().downcast_ref::<String>().is_some();
        let record = format_sanitized_panic_record(
            epoch_secs,
            thread_name,
            location,
            static_payload,
            is_dynamic_string,
        );

        tracing::error!(
            thread = thread_name,
            location = location
                .map(|(f, l, c)| format!("{f}:{l}:{c}"))
                .as_deref()
                .unwrap_or("unknown:0:0"),
            "ClipboardX encountered an unrecoverable panic"
        );

        let crash_path = logs_dir.join("clipboardx-crash.log");
        let _ = std::fs::create_dir_all(&logs_dir);
        let reset_file = std::fs::metadata(&crash_path)
            .map(|m| m.len() >= MAX_CRASH_LOG_BYTES)
            .unwrap_or(false);
        let open_res = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(!reset_file)
            .truncate(reset_file)
            .open(&crash_path);
        if let Ok(mut file) = open_res {
            let _ = file.write_all(record.as_bytes());
            let _ = file.flush();
        }
        prev_hook(info);
    }));
}

fn build_rolling_log_appender(
    logs_dir: &Path,
) -> Option<tracing_appender::rolling::RollingFileAppender> {
    tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("clipboardx.log")
        .max_log_files(7)
        .build(logs_dir)
        .ok()
}

fn init_logging() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let paths = AppPaths::resolve_default().ok()?;
    let _ = std::fs::create_dir_all(&paths.logs_dir);
    let appender = build_rolling_log_appender(&paths.logs_dir)?;
    let bounded = BoundedLogWriter::new(appender, MAX_LOG_BYTES_PER_SESSION);
    let (non_blocking, guard) = tracing_appender::non_blocking(bounded);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(non_blocking))
        .try_init();

    install_sanitized_panic_hook(paths.logs_dir);
    Some(guard)
}

fn run_native_ocr_worker_and_exit() -> ! {
    let mut png_bytes = Vec::new();
    let exit_code = match std::io::stdin().read_to_end(&mut png_bytes) {
        Ok(_) => match native_provider().recognize_png(&png_bytes, None) {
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

fn present_update_recovery_notice(notice: &UpdateRecoveryNotice) {
    let title = rust_i18n::t!("settings.about.recovery_title");
    let message = rust_i18n::t!(
        "settings.about.recovery_message",
        error = notice.error_message,
        path = notice.retained_previous_path.display()
    );
    let reveal = rust_i18n::t!("settings.about.recovery_reveal");
    match clipboardx_platform::show_native_confirm_dialog(&title, &message, &reveal) {
        Ok(true) => {
            if let Err(err) = notice.reveal_retained_backup() {
                tracing::warn!(error = %err, "could not reveal previous ClipboardX application");
            }
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(error = %err, "could not display ClipboardX update recovery dialog");
        }
    }
}

fn detect_saved_locale(config_path: &Path) -> &'static str {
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

fn format_bootstrap_failure_dialog(
    locale: &str,
    error_message: &str,
    logs_dir: &Path,
) -> (String, String, String) {
    let logs_display = logs_dir.display().to_string();
    let title = rust_i18n::t!("app.startup_failed_title", locale = locale).into_owned();
    let message = rust_i18n::t!(
        "app.startup_failed_message",
        locale = locale,
        error = error_message,
        logs_dir = logs_display
    )
    .into_owned();
    let open_logs = rust_i18n::t!("app.startup_failed_open_logs", locale = locale).into_owned();
    (title, message, open_logs)
}

fn present_bootstrap_failure_dialog(paths: &AppPaths, error_message: &str) {
    let locale = detect_saved_locale(&paths.config_path);
    rust_i18n::set_locale(locale);
    let (title, message, open_logs_label) =
        format_bootstrap_failure_dialog(locale, error_message, &paths.logs_dir);
    match clipboardx_platform::show_native_confirm_dialog(&title, &message, &open_logs_label) {
        Ok(true) => {
            let _ = std::fs::create_dir_all(&paths.logs_dir);
            if let Err(err) =
                clipboardx_platform::reveal_file_in_os(&paths.logs_dir.to_string_lossy())
            {
                tracing::warn!(error = %err, "could not open ClipboardX logs directory");
            }
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(error = %err, "could not display ClipboardX startup failure dialog");
        }
    }
}

fn is_update_handoff_launch(args: &[String]) -> bool {
    args.iter().skip(1).any(|arg| arg == "--start-macos-update")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SmokeLaunchConfig {
    enabled: bool,
    data_dir: Option<PathBuf>,
}

fn parse_smoke_launch_config(
    args: &[String],
    env_smoke: Option<&str>,
    env_data_dir: Option<&str>,
) -> SmokeLaunchConfig {
    let cli_smoke = args.iter().skip(1).any(|arg| arg == "--smoke-test");
    let env_smoke_on = env_smoke.is_some_and(|v| {
        let trimmed = v.trim();
        trimmed == "1"
            || trimmed.eq_ignore_ascii_case("true")
            || trimmed.eq_ignore_ascii_case("yes")
    });

    let mut cli_data_dir: Option<PathBuf> = None;
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if let Some(val) = arg.strip_prefix("--data-dir=") {
            if !val.trim().is_empty() {
                cli_data_dir = Some(PathBuf::from(val));
            }
        } else if arg == "--data-dir"
            && let Some(next) = iter.next()
            && !next.trim().is_empty()
        {
            cli_data_dir = Some(PathBuf::from(next));
        }
    }

    let data_dir = cli_data_dir.or_else(|| {
        env_data_dir
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    });

    SmokeLaunchConfig {
        enabled: cli_smoke || env_smoke_on,
        data_dir,
    }
}

struct TempSmokeDirGuard(Option<PathBuf>);

impl Drop for TempSmokeDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn run_smoke_test(data_dir_override: Option<PathBuf>) -> ExitCode {
    let (data_dir, _cleanup_guard) = match data_dir_override {
        Some(dir) => (dir, TempSmokeDirGuard(None)),
        None => {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir()
                .join(format!("clipboardx_smoke_{}_{nanos}", std::process::id()));
            (dir.clone(), TempSmokeDirGuard(Some(dir)))
        }
    };

    let completed = Arc::new(AtomicBool::new(false));
    let watchdog_done = Arc::clone(&completed);
    let _ = std::thread::Builder::new()
        .name("clipboardx-smoke-watchdog".to_owned())
        .spawn(move || {
            std::thread::sleep(Duration::from_secs(25));
            if !watchdog_done.load(Ordering::Acquire) {
                let _ = writeln!(
                    std::io::stderr(),
                    "CLIPBOARDX_SMOKE_TIMEOUT: native startup smoke test did not finish within 25s"
                );
                std::process::exit(2);
            }
        });

    let paths = AppPaths::from_root(data_dir);
    let runtime = match AppRuntime::bootstrap_smoke(paths) {
        Ok(rt) => rt,
        Err(err) => {
            completed.store(true, Ordering::Release);
            let _ = writeln!(std::io::stderr(), "CLIPBOARDX_SMOKE_BOOTSTRAP_ERR: {err}");
            return ExitCode::FAILURE;
        }
    };

    let cfg = runtime.snapshot_config();
    let smoke_event = CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: "ClipboardX smoke check".to_owned(),
        },
        source_app_name: Some("SmokeTest".to_owned()),
        source_app_id: None,
        captured_at_ms: 1_700_000_000_000,
    };
    if let Err(err) = runtime.service.ingest_event(smoke_event, &cfg) {
        completed.store(true, Ordering::Release);
        runtime.shutdown_gracefully();
        let _ = writeln!(std::io::stderr(), "CLIPBOARDX_SMOKE_STORAGE_ERR: {err}");
        return ExitCode::FAILURE;
    }

    let ok_flag = Arc::new(AtomicBool::new(false));
    let ok_in_app = Arc::clone(&ok_flag);
    let completed_in_app = Arc::clone(&completed);

    gpui_kit::application()
        .with_assets(crate::icons::AppAssets)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            gpui_kit::init(cx);
            crate::theme::register_embedded_fonts(cx);

            if clipboardx_platform::detect_capabilities().uses_native_tray_menu {
                if !runtime.ensure_tray_created() {
                    let _ = writeln!(
                        std::io::stderr(),
                        "CLIPBOARDX_SMOKE_TRAY_ERR: tray creation failed"
                    );
                    completed_in_app.store(true, Ordering::Release);
                    runtime.shutdown_gracefully();
                    // On Linux, the event loop starts after this callback returns.
                    cx.spawn(async move |cx| cx.update(|cx| cx.quit())).detach();
                    return;
                }
                // Exercise live D-Bus menu label updates via the KSNI menu watcher thread.
                let _ = runtime.toggle_pause();
                let _ = runtime.toggle_pause();
                runtime.ignore_next_copy();
            }

            let make_smoke_options = |compositor_name: &str| {
                crate::shell::policy::apply_borderless_window_chrome(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            point(px(32.0), px(32.0)),
                            size(px(680.0), px(420.0)),
                        ))),
                        focus: false,
                        show: true,
                        kind: WindowKind::PopUp,
                        is_movable: false,
                        is_resizable: false,
                        is_minimizable: false,
                        ..Default::default()
                    },
                    compositor_name,
                )
            };

            let rt_for_win = Rc::clone(&runtime);
            let opened = cx.open_window(make_smoke_options(cx.compositor_name()), |window, cx| {
                crate::shell::policy::restore_borderless_window_decorations(
                    window,
                    cx.compositor_name(),
                );
                clipboardx_platform::remember_own_window_hwnd();
                let scale = window.scale_factor().max(0.5);
                clipboardx_platform::configure_custom_shadow_window(
                    (crate::shell::window_shadow_margin() * scale).round() as i32,
                    (clipboardx_model::LayoutSpec::WINDOW_RADIUS * scale).round() as i32,
                );
                let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt_for_win, window, cx));
                cx.new(|cx| {
                    gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
                })
            });

            let Ok(first_handle) = opened else {
                completed_in_app.store(true, Ordering::Release);
                runtime.shutdown_gracefully();
                cx.quit();
                return;
            };
            cx.spawn(async move |_| {
                let _ = clipboardx_platform::apply_own_window_visual_bounds(48, 48, 680, 420, None);
            })
            .detach();

            let active_handle = Rc::new(std::cell::RefCell::new(Some(first_handle)));
            let finish_once = Arc::new(AtomicBool::new(false));
            let finish = {
                let finish_once = Arc::clone(&finish_once);
                let ok_flag = Arc::clone(&ok_in_app);
                let completed = Arc::clone(&completed_in_app);
                let rt = Rc::clone(&runtime);
                let active_handle = Rc::clone(&active_handle);
                Rc::new(move |cx: &mut gpui_kit::App| {
                    if finish_once.swap(true, Ordering::AcqRel) {
                        return;
                    }
                    if let Some(handle) = active_handle.borrow_mut().take() {
                        let _ = handle.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                    }
                    clipboardx_platform::reset_own_window_hwnd();
                    rt.shutdown_gracefully();
                    ok_flag.store(true, Ordering::Release);
                    completed.store(true, Ordering::Release);
                    cx.quit();
                })
            };

            // Exercise the full window close -> async DestroyWindow -> reopen lifecycle so
            // subclass forwarding (`WM_DESTROY`/`WM_NCDESTROY`) and non-reentrant positioning
            // are verified on live native windows.
            let finish_cycle = Rc::clone(&finish);
            let active_for_cycle = Rc::clone(&active_handle);
            let rt_for_reopen = Rc::clone(&runtime);
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                cx.update(|cx| {
                    if let Some(handle) = active_for_cycle.borrow_mut().take() {
                        let _ = handle.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                    }
                    clipboardx_platform::reset_own_window_hwnd();
                });

                // Give GPUI's asynchronous native window teardown time to deliver WM_NCDESTROY.
                cx.background_executor()
                    .timer(Duration::from_millis(180))
                    .await;

                cx.update(|cx| {
                    let rt_second = Rc::clone(&rt_for_reopen);
                    if let Ok(second_handle) =
                        cx.open_window(make_smoke_options(cx.compositor_name()), |window, cx| {
                            crate::shell::policy::restore_borderless_window_decorations(
                                window,
                                cx.compositor_name(),
                            );
                            clipboardx_platform::remember_own_window_hwnd();
                            let scale = window.scale_factor().max(0.5);
                            clipboardx_platform::configure_custom_shadow_window(
                                (crate::shell::window_shadow_margin() * scale).round() as i32,
                                (clipboardx_model::LayoutSpec::WINDOW_RADIUS * scale).round()
                                    as i32,
                            );
                            let view = cx
                                .new(|cx| AppWorkspaceView::new_standalone(rt_second, window, cx));
                            cx.new(|cx| {
                                gpui_kit::base::Root::new(view, window, cx)
                                    .bg(gpui_kit::transparent_black())
                            })
                        })
                    {
                        *active_for_cycle.borrow_mut() = Some(second_handle);
                        let finish_on_second = Rc::clone(&finish_cycle);
                        let _ = second_handle.update(cx, |_, window, _| {
                            window.refresh();
                            window.on_next_frame(move |_, cx| {
                                finish_on_second(cx);
                            });
                        });
                    } else {
                        finish_cycle(cx);
                    }
                });

                // Fallback timer for headless runners without a hardware VSync signal.
                cx.background_executor()
                    .timer(Duration::from_millis(700))
                    .await;
                cx.update(|cx| {
                    finish_cycle(cx);
                });
            })
            .detach();
        });

    completed.store(true, Ordering::Release);
    if ok_flag.load(Ordering::Acquire) {
        let _ = writeln!(std::io::stdout(), "CLIPBOARDX_SMOKE_OK");
        ExitCode::SUCCESS
    } else {
        let _ = writeln!(
            std::io::stderr(),
            "CLIPBOARDX_SMOKE_FAILED: GPUI application exited before window verification completed"
        );
        ExitCode::FAILURE
    }
}

fn should_preinit_logging_for_cli(args: &[String]) -> bool {
    args.iter().skip(1).any(|arg| {
        arg != "--minimized"
            && arg != "--silent"
            && arg != "--toggle"
            && arg != "--smoke-test"
            && arg != "--data-dir"
            && !arg.starts_with("--data-dir=")
    })
}

fn wakeup_signal_kind(toggle_requested: bool) -> clipboardx_platform::SingleInstanceWakeup {
    if toggle_requested {
        clipboardx_platform::SingleInstanceWakeup::Toggle
    } else {
        clipboardx_platform::SingleInstanceWakeup::Wake
    }
}

fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--native-ocr-worker")) {
        run_native_ocr_worker_and_exit();
    }

    let cli_args: Vec<String> = std::env::args().collect();
    let smoke_cfg = parse_smoke_launch_config(
        &cli_args,
        std::env::var("CLIPBOARDX_SMOKE_TEST").ok().as_deref(),
        std::env::var("CLIPBOARDX_DATA_DIR").ok().as_deref(),
    );
    if smoke_cfg.enabled {
        return run_smoke_test(smoke_cfg.data_dir);
    }

    let _helper_log_guard = if should_preinit_logging_for_cli(&cli_args) {
        init_logging()
    } else {
        None
    };
    if let Some(exit_code) = handle_updater_cli_args(&cli_args) {
        return exit_code;
    }

    let toggle_requested = cli_args.iter().skip(1).any(|arg| arg == "--toggle");
    let start_minimized = !toggle_requested
        && cli_args
            .iter()
            .skip(1)
            .any(|arg| arg == "--minimized" || arg == "--silent");

    let Some(_instance_guard) = clipboardx_platform::try_acquire_single_instance() else {
        if let Ok(paths) = AppPaths::resolve_default() {
            let _ = clipboardx_platform::send_single_instance_wakeup(
                &paths.data_dir,
                wakeup_signal_kind(toggle_requested),
            );
        }
        return ExitCode::SUCCESS;
    };

    let _log_guard = _helper_log_guard.or_else(init_logging);

    let paths = match AppPaths::resolve_default() {
        Ok(paths) => paths,
        Err(err) => {
            tracing::error!(error = %err, "failed to resolve ClipboardX data directory");
            eprintln!("ClipboardX failed to resolve data directory: {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut startup_guard = begin_startup_session(&paths.data_dir);
    if startup_guard.should_abort_startup() {
        tracing::error!("invalid ClipboardX update startup request");
        return ExitCode::FAILURE;
    }

    let runtime = match AppRuntime::bootstrap(|| {
        startup_guard
            .mark_opening_data()
            .map_err(clipboardx_model::ClipboardXError::from)
    }) {
        Ok(rt) => rt,
        Err(err) => {
            let err_text = err.to_string();
            startup_guard.mark_startup_failed(&err_text);
            tracing::error!(error = %err, "ClipboardX runtime bootstrap failed");
            eprintln!("ClipboardX failed to initialize: {err}");
            if !is_update_handoff_launch(&cli_args) {
                present_bootstrap_failure_dialog(&paths, &err_text);
            }
            return ExitCode::FAILURE;
        }
    };

    let recovery_notice = startup_guard.take_recovery_notice();

    tracing::info!(
        start_minimized,
        toggle_requested,
        "ClipboardX runtime initialized; starting GPUI event loop"
    );

    gpui_kit::application()
        .with_assets(crate::icons::AppAssets)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            gpui_kit::init(cx);
            crate::theme::register_embedded_fonts(cx);
            runtime.init_desktop_integrations();
            if crate::shell::policy::should_remember_window_on_launch() {
                clipboardx_platform::remember_own_window_hwnd();
            }
            ShellController::start(runtime, start_minimized, cx);
            startup_guard.confirm_startup_ready();
            if let Some(notice) = recovery_notice {
                std::thread::spawn(move || present_update_recovery_notice(&notice));
            }
        });

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    fn extract_yaml_leaf_keys(yaml: &str) -> BTreeSet<String> {
        let mut stack: Vec<(usize, String)> = Vec::new();
        let mut keys = BTreeSet::new();
        for raw_line in yaml.lines() {
            let trimmed_end = raw_line.trim_end();
            let trimmed = trimmed_end.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = trimmed_end.len() - trimmed.len();
            let Some((key_part, val_part)) = trimmed.split_once(':') else {
                continue;
            };
            let key = key_part.trim().to_owned();
            while stack.last().is_some_and(|(d, _)| *d >= indent) {
                stack.pop();
            }
            let val = val_part.trim();
            if val.is_empty() {
                stack.push((indent, key));
            } else {
                let mut full = Vec::with_capacity(stack.len() + 1);
                for (_, seg) in &stack {
                    full.push(seg.as_str());
                }
                full.push(key.as_str());
                keys.insert(full.join("."));
                assert!(
                    val != "\"\"" && val != "''",
                    "locale value must not be empty for key {}",
                    full.join(".")
                );
            }
        }
        keys
    }

    #[test]
    fn i18n_loads_both_locales_and_translates_keys() {
        let locales = rust_i18n::available_locales!();
        assert!(locales.iter().any(|l| l == "zh-CN"));
        assert!(locales.iter().any(|l| l == "en-US"));

        rust_i18n::set_locale("zh-CN");
        assert_ne!(rust_i18n::t!("search.placeholder"), "search.placeholder");
        assert_eq!(rust_i18n::t!("filter.all"), "全部");

        rust_i18n::set_locale("en-US");
        assert_eq!(rust_i18n::t!("filter.all"), "All");
        rust_i18n::set_locale("zh-CN");
    }

    #[test]
    fn zh_and_en_locale_yaml_keys_match_one_to_one() {
        let zh = include_str!("../../../locales/zh-CN.yml");
        let en = include_str!("../../../locales/en-US.yml");
        let zh_keys = extract_yaml_leaf_keys(zh);
        let en_keys = extract_yaml_leaf_keys(en);
        assert!(!zh_keys.is_empty());
        let missing_in_en: Vec<_> = zh_keys.difference(&en_keys).collect();
        let missing_in_zh: Vec<_> = en_keys.difference(&zh_keys).collect();
        assert!(
            missing_in_en.is_empty() && missing_in_zh.is_empty(),
            "locale key mismatch: missing_in_en={missing_in_en:?}, missing_in_zh={missing_in_zh:?}"
        );
    }

    #[test]
    fn cli_wakeup_signal_and_helper_logging_heuristics_work() {
        assert_eq!(
            super::wakeup_signal_kind(false),
            clipboardx_platform::SingleInstanceWakeup::Wake
        );
        assert_eq!(
            super::wakeup_signal_kind(true),
            clipboardx_platform::SingleInstanceWakeup::Toggle
        );

        assert!(!super::should_preinit_logging_for_cli(&[
            "ClipboardX".to_owned(),
            "--toggle".to_owned(),
        ]));
        assert!(!super::should_preinit_logging_for_cli(&[
            "ClipboardX".to_owned(),
            "--minimized".to_owned(),
        ]));
        assert!(super::should_preinit_logging_for_cli(&[
            "ClipboardX".to_owned(),
            "--install-macos-update".to_owned(),
        ]));
    }

    #[test]
    fn format_bootstrap_failure_dialog_includes_error_and_logs_dir() {
        let logs_dir = std::path::Path::new("/tmp/clipboardx/logs");
        let err = "keyring access denied by user";

        let (zh_title, zh_msg, zh_btn) =
            super::format_bootstrap_failure_dialog("zh-CN", err, logs_dir);
        assert_ne!(zh_title, "app.startup_failed_title");
        assert!(zh_msg.contains(err), "zh message missing error: {zh_msg}");
        assert!(
            zh_msg.contains(&logs_dir.display().to_string()),
            "zh message missing logs_dir: {zh_msg}"
        );
        assert_eq!(zh_btn, "打开日志目录");

        let (en_title, en_msg, en_btn) =
            super::format_bootstrap_failure_dialog("en-US", err, logs_dir);
        assert_ne!(en_title, "app.startup_failed_title");
        assert!(en_msg.contains(err), "en message missing error: {en_msg}");
        assert!(
            en_msg.contains(&logs_dir.display().to_string()),
            "en message missing logs_dir: {en_msg}"
        );
        assert_eq!(en_btn, "Open Logs Folder");
    }

    #[test]
    fn update_handoff_and_saved_locale_detection_work() {
        assert!(!super::is_update_handoff_launch(&["ClipboardX".to_owned()]));
        assert!(!super::is_update_handoff_launch(&[
            "ClipboardX".to_owned(),
            "--minimized".to_owned(),
        ]));
        assert!(super::is_update_handoff_launch(&[
            "ClipboardX".to_owned(),
            "--start-macos-update".to_owned(),
            "/Applications/Previous.app".to_owned(),
        ]));

        let temp_path = std::env::temp_dir().join(format!(
            "clipboardx_startup_locale_{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&temp_path);
        assert_eq!(super::detect_saved_locale(&temp_path), "zh-CN");

        let write_ok = std::fs::write(&temp_path, "locale = \"en-US\" # preferred\n[retention]\n");
        assert!(write_ok.is_ok());
        assert_eq!(super::detect_saved_locale(&temp_path), "en-US");
        let _ = std::fs::remove_file(&temp_path);
    }

    #[test]
    fn rolling_log_appender_builder_creates_bounded_daily_writer() {
        let dir = std::env::temp_dir().join(format!(
            "clipboardx_log_builder_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let appender = super::build_rolling_log_appender(&dir);
        assert!(appender.is_some());
        drop(appender);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bounded_log_writer_caps_session_output_and_emits_notice_once() {
        use std::io::Write;

        let mut writer = super::BoundedLogWriter::new(Vec::<u8>::new(), 16);
        assert_eq!(writer.write(b"12345678").ok(), Some(8));
        assert_eq!(writer.write(b"abcdefgh").ok(), Some(8));
        // Exceeding the 16-byte budget triggers the single truncation notice and drops floods.
        assert_eq!(writer.write(b"overflow").ok(), Some(8));
        assert_eq!(writer.write(b"more-flood").ok(), Some(10));
        assert!(writer.flush().is_ok());

        let out = String::from_utf8_lossy(&writer.inner);
        assert!(out.starts_with("12345678abcdefgh"));
        assert!(!out.contains("overflow"));
        assert!(!out.contains("more-flood"));
        assert_eq!(
            out.matches("log size limit reached for this session")
                .count(),
            1
        );
    }

    #[test]
    fn sanitized_panic_record_preserves_static_literals_and_redacts_dynamic_strings() {
        let static_rec = super::format_sanitized_panic_record(
            1_700_000_000,
            "main",
            Some(("crates/clipboardx-app/src/main.rs", 42, 9)),
            Some("already borrowed: BorrowMutError"),
            false,
        );
        assert!(static_rec.contains("thread=main"));
        assert!(static_rec.contains("location=crates/clipboardx-app/src/main.rs:42:9"));
        assert!(static_rec.contains("already borrowed: BorrowMutError"));

        let dynamic_rec =
            super::format_sanitized_panic_record(1_700_000_001, "worker", None, None, true);
        assert!(dynamic_rec.contains("location=unknown:0:0"));
        assert!(dynamic_rec.contains("<redacted dynamic panic payload>"));
    }

    #[test]
    fn smoke_launch_config_parses_cli_and_env_overrides() {
        let disabled = super::parse_smoke_launch_config(&["ClipboardX".to_owned()], None, None);
        assert!(!disabled.enabled);
        assert!(disabled.data_dir.is_none());

        let cli = super::parse_smoke_launch_config(
            &[
                "ClipboardX".to_owned(),
                "--smoke-test".to_owned(),
                "--data-dir".to_owned(),
                "/tmp/cbx-smoke".to_owned(),
            ],
            None,
            None,
        );
        assert!(cli.enabled);
        assert_eq!(
            cli.data_dir,
            Some(std::path::PathBuf::from("/tmp/cbx-smoke"))
        );

        let env_cfg = super::parse_smoke_launch_config(
            &["ClipboardX".to_owned()],
            Some("1"),
            Some("/tmp/env-smoke"),
        );
        assert!(env_cfg.enabled);
        assert_eq!(
            env_cfg.data_dir,
            Some(std::path::PathBuf::from("/tmp/env-smoke"))
        );

        assert!(!super::should_preinit_logging_for_cli(&[
            "ClipboardX".to_owned(),
            "--smoke-test".to_owned(),
            "--data-dir=/tmp/cbx".to_owned(),
        ]));
    }
}
