#![forbid(unsafe_code)]

//! Zero-GPU resident thin daemon binary (`clipboardx-daemon`).
//!
//! Built with `--no-default-features` (no `gpui-kit`, `cbx-ui-primitives`, `wgpu`, `naga`,
//! `fontconfig`, `wayland-client`, or `mimalloc`), eliminating megabytes of ELF Full RELRO
//! `.data.rel.ro` dirty pages and per-thread allocator arenas so standby memory stays in the
//! single-digit MiB range while spawning the sibling `clipboardx --ui-worker` strictly on demand.

pub mod daemon;
pub mod diagnose;
pub mod i18n;
pub mod logging;

/// Minimal zero-GUI runtime module facade sharing the exact storage boundary, confidential
/// scrubber, and background worker modules with `clipboardx` without importing any UI toolkit.
pub mod runtime {
    pub(crate) mod background_workers;
    pub(crate) mod confidential_scrubber;
    pub mod storage_worker;

    pub(crate) mod config_persister {
        pub(crate) use crate::daemon::shared::should_skip_captured_payload;
    }

    /// Minimal UI event placeholder consumed by shared clipboard/OCR background workers.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum UiEvent {
        HistoryUpdated,
    }

    pub(crate) use crate::daemon::shared::{
        UiWakeupSlot, dir_size, take_relaunch_on_exit, trigger_ui_wakeup,
    };
}

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use cbx_engine::AppPaths;
use cbx_platform::PlatformBundle;
use cbx_updater::{begin_startup_session, handle_updater_cli_args};

use crate::daemon::launch;

fn delegate_to_ui_binary(cli_args: &[String]) -> ExitCode {
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::FAILURE;
    };
    let ui_bin = daemon::resolve_sibling_ui_binary(&exe);
    if ui_bin == exe {
        let _ = writeln!(
            std::io::stderr(),
            "clipboardx-daemon: sibling `clipboardx` GUI binary not found"
        );
        return ExitCode::FAILURE;
    }
    match Command::new(ui_bin).args(&cli_args[1..]).status() {
        Ok(status) => status
            .code()
            .and_then(|c| u8::try_from(c).ok())
            .map(ExitCode::from)
            .unwrap_or(ExitCode::FAILURE),
        Err(err) => {
            let _ = writeln!(
                std::io::stderr(),
                "clipboardx-daemon failed to launch GUI binary: {err}"
            );
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let Some(cli_args) = launch::startup_args() else {
        return ExitCode::SUCCESS;
    };

    if daemon::has_flag(&cli_args, "--smoke-test")
        || daemon::has_flag(&cli_args, daemon::UI_WORKER_CLI_FLAG)
        || daemon::has_flag(&cli_args, daemon::CHECK_UPDATE_ONCE_CLI_FLAG)
        || daemon::has_flag(&cli_args, daemon::SYNC_WEBDAV_ONCE_CLI_FLAG)
    {
        return delegate_to_ui_binary(&cli_args);
    }

    let cli_data_dir = cbx_engine::extract_cli_data_dir_arg(&cli_args).or_else(|| {
        std::env::var("CLIPBOARDX_DATA_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    });

    if daemon::is_daemon_smoke_requested(&cli_args) {
        return launch::run_daemon_smoke_test(cli_data_dir);
    }

    let platform = PlatformBundle::detect();
    if !daemon::should_use_ephemeral_ui_worker(
        &platform.capabilities(),
        std::env::var(daemon::SINGLE_PROCESS_ENV_VAR)
            .ok()
            .as_deref(),
    ) {
        return delegate_to_ui_binary(&cli_args);
    }

    if let Some(exit_code) = handle_updater_cli_args(&cli_args, platform.system.as_ref()) {
        return exit_code;
    }

    let toggle_requested = daemon::has_flag(&cli_args, "--toggle");
    let start_minimized = daemon::is_start_minimized_requested(&cli_args, toggle_requested);

    let Some(instance_guard) = launch::acquire_or_wake(&platform, toggle_requested) else {
        return ExitCode::SUCCESS;
    };

    let paths = match AppPaths::reconcile_startup_migration_and_resolve() {
        Ok((paths, _notice)) => paths,
        Err(err) => {
            let err_text = err.to_string();
            let _ = writeln!(
                std::io::stderr(),
                "ClipboardX daemon failed to resolve data directory: {err_text}"
            );
            if !launch::is_update_handoff_launch(&cli_args)
                && let Ok(fallback) =
                    AppPaths::resolve_for_os(platform.capabilities().os_kind(), |k| {
                        std::env::var_os(k)
                    })
            {
                launch::present_bootstrap_failure_dialog(
                    platform.system.as_ref(),
                    &fallback,
                    &err_text,
                );
            }
            return ExitCode::FAILURE;
        }
    };

    let log_guard =
        logging::init_logging_at_with_role(&paths.logs_dir, logging::LogProcessRole::Daemon);
    let mut startup_guard = begin_startup_session(&paths.data_dir);
    if startup_guard.should_abort_startup() {
        tracing::error!("invalid ClipboardX update startup request");
        return ExitCode::FAILURE;
    }

    let exit_code = match launch::run_daemon(
        paths.clone(),
        cli_data_dir.as_deref(),
        start_minimized,
        &mut startup_guard,
        &platform.system,
    ) {
        Ok(code) => code,
        Err(err) => {
            let err_text = err.to_string();
            tracing::error!(error = %err, "ClipboardX zero-GPU thin daemon failed");
            let _ = writeln!(std::io::stderr(), "ClipboardX failed to initialize: {err}");
            if !launch::is_update_handoff_launch(&cli_args) {
                launch::present_bootstrap_failure_dialog(
                    platform.system.as_ref(),
                    &paths,
                    &err_text,
                );
            }
            ExitCode::FAILURE
        }
    };

    drop(log_guard);
    drop(instance_guard);
    launch::relaunch_if_requested(&cli_args);

    exit_code
}
