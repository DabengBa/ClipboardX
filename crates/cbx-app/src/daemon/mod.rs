//! Dual-process architecture separating a zero-GPU thin background daemon (3-8 MiB RSS)
//! from an ephemeral GPUI UI worker process spawned on demand and exited upon panel dismissal.

pub(crate) mod capsule_host;
pub mod host;
pub mod ipc;
pub(crate) mod launch;
pub(crate) mod paste_worker;
pub(crate) mod shared;
pub(crate) mod state;
#[cfg(feature = "gui")]
pub mod worker_bridge;

use std::path::{Path, PathBuf};

pub use cbx_engine::paths::OPEN_SETTINGS_CLI_FLAG;
use cbx_engine::paths::cli_options;
use cbx_model::{PlatformCapabilities, SettingsTab};

/// CLI flag invoking the ephemeral GPUI UI worker spawned by the resident thin daemon.
pub const UI_WORKER_CLI_FLAG: &str = "--ui-worker";
/// CLI flag instructing the thin daemon to run an automated standby + worker-cycle memory check.
pub const DAEMON_SMOKE_CLI_FLAG: &str = "--daemon-smoke-test";
/// CLI flag instructing the ephemeral UI worker to use isolated local key storage (smoke tests).
pub const ISOLATED_SECRET_CLI_FLAG: &str = "--isolated-secret";
/// CLI flag invoking a headless one-shot update check that writes `pending_update.json` and exits.
pub const CHECK_UPDATE_ONCE_CLI_FLAG: &str = "--check-update-once";
/// CLI flag invoking a headless one-shot automatic E2EE WebDAV sync cycle and exiting immediately.
pub const SYNC_WEBDAV_ONCE_CLI_FLAG: &str = "--sync-webdav-once";
/// Environment override forcing single-process GPUI mode for diagnostics or benchmarking.
pub const SINGLE_PROCESS_ENV_VAR: &str = "CLIPBOARDX_SINGLE_PROCESS";

/// Parsed launch parameters for an ephemeral `--ui-worker` child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiWorkerLaunchArgs {
    pub is_ui_worker: bool,
    pub isolated_local_secret: bool,
    pub initial_settings_tab: Option<SettingsTab>,
}

/// Parses `--ui-worker`, `--isolated-secret`, and optional `--open-settings <tab>` arguments.
pub fn parse_ui_worker_args(args: &[String]) -> UiWorkerLaunchArgs {
    let mut is_ui_worker = false;
    let mut isolated_local_secret = false;
    let mut initial_settings_tab = None;
    for (arg, value) in cli_options(args) {
        if arg == UI_WORKER_CLI_FLAG {
            is_ui_worker = true;
        } else if arg == ISOLATED_SECRET_CLI_FLAG {
            isolated_local_secret = true;
        } else if arg == OPEN_SETTINGS_CLI_FLAG {
            initial_settings_tab = value
                .and_then(parse_settings_tab_arg)
                .or(Some(SettingsTab::GeneralPaste));
        } else if let Some(val) = arg.strip_prefix("--open-settings=") {
            initial_settings_tab = parse_settings_tab_arg(val).or(Some(SettingsTab::GeneralPaste));
        }
    }
    UiWorkerLaunchArgs {
        is_ui_worker,
        isolated_local_secret,
        initial_settings_tab,
    }
}

/// Returns `true` when `--daemon-smoke-test` was explicitly requested on the command line.
pub fn is_daemon_smoke_requested(args: &[String]) -> bool {
    has_flag(args, DAEMON_SMOKE_CLI_FLAG)
}

/// Returns `true` when the primary instance should enter the zero-GPU thin daemon host loop
/// instead of booting GPUI directly inside the resident process.
pub fn should_use_ephemeral_ui_worker(
    caps: &PlatformCapabilities,
    single_process_env: Option<&str>,
) -> bool {
    if !caps.prefers_ephemeral_ui_worker() {
        return false;
    }
    let forced_single = single_process_env.is_some_and(|raw| {
        let trimmed = raw.trim();
        trimmed == "1"
            || trimmed.eq_ignore_ascii_case("true")
            || trimmed.eq_ignore_ascii_case("yes")
    });
    !forced_single
}

/// Resolves the sibling GPUI worker executable when invoked from the zero-GPU thin daemon:
/// - `<stem>-daemon` / `<stem>-daemon.exe` -> `<stem>` / `<stem>.exe` (Linux / target output)
/// - `<stem>` (e.g. `ClipboardX` inside `ClipboardX.app/Contents/MacOS`) -> `<stem>-ui`
///
/// Falls back to `current_exe` for single-binary installations.
pub fn resolve_sibling_ui_binary(current_exe: &Path) -> PathBuf {
    let Some(file_name) = current_exe.file_name().and_then(|n| n.to_str()) else {
        return current_exe.to_path_buf();
    };
    let candidate_name = if let Some(prefix) = file_name.strip_suffix("-daemon") {
        prefix.to_owned()
    } else if let Some(prefix) = file_name.strip_suffix("-daemon.exe") {
        format!("{prefix}.exe")
    } else if file_name.ends_with("-ui") || file_name.ends_with("-ui.exe") {
        return current_exe.to_path_buf();
    } else if let Some(stem) = file_name.strip_suffix(".exe") {
        format!("{stem}-ui.exe")
    } else {
        format!("{file_name}-ui")
    };
    let candidate = current_exe.with_file_name(candidate_name);
    if candidate.is_file() {
        candidate
    } else {
        current_exe.to_path_buf()
    }
}

/// Resolves the sibling zero-GPU thin daemon executable when invoked from the GPUI binary:
/// - `<stem>-ui` / `<stem>-ui.exe` -> `<stem>` / `<stem>.exe` (macOS `.app` bundle layout)
/// - `<stem>` / `<stem>.exe` -> `<stem>-daemon` / `<stem>-daemon.exe` (Linux / target layout)
///
/// Returns `None` when running in single-binary distributions or already inside the daemon.
pub fn resolve_sibling_daemon_binary(current_exe: &Path) -> Option<PathBuf> {
    let file_name = current_exe.file_name()?.to_str()?;
    if file_name.contains("-daemon") {
        return None;
    }
    let candidate_name = if let Some(prefix) = file_name.strip_suffix("-ui") {
        prefix.to_owned()
    } else if let Some(prefix) = file_name.strip_suffix("-ui.exe") {
        format!("{prefix}.exe")
    } else if let Some(stem) = file_name.strip_suffix(".exe") {
        format!("{stem}-daemon.exe")
    } else {
        format!("{file_name}-daemon")
    };
    let candidate = current_exe.with_file_name(candidate_name);
    candidate.is_file().then_some(candidate)
}

/// Serializes a [`SettingsTab`] into a stable lowercase CLI token.
pub const fn settings_tab_cli_token(tab: SettingsTab) -> &'static str {
    match tab {
        SettingsTab::GeneralPaste => "general",
        SettingsTab::WindowSticker => "window",
        SettingsTab::Hotkeys => "hotkeys",
        SettingsTab::AppearanceTheme => "appearance",
        SettingsTab::AccountVault => "vault",
        SettingsTab::PrivacyFilter => "privacy",
        SettingsTab::StorageBackup => "storage",
        SettingsTab::OcrPlugins => "ocr",
        SettingsTab::AboutUpdates => "about",
    }
}

/// Parses a lowercase CLI token back into [`SettingsTab`].
pub fn parse_settings_tab_arg(raw: &str) -> Option<SettingsTab> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "general" => Some(SettingsTab::GeneralPaste),
        "window" => Some(SettingsTab::WindowSticker),
        "hotkeys" => Some(SettingsTab::Hotkeys),
        "appearance" => Some(SettingsTab::AppearanceTheme),
        "vault" => Some(SettingsTab::AccountVault),
        "privacy" => Some(SettingsTab::PrivacyFilter),
        "storage" => Some(SettingsTab::StorageBackup),
        "ocr" => Some(SettingsTab::OcrPlugins),
        "about" => Some(SettingsTab::AboutUpdates),
        _ => None,
    }
}

/// Immediate read-only CLI query handled before single-instance locking or GUI initialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EarlyCliAction {
    Help,
    Version,
}

pub(crate) fn has_flag(args: &[String], flag: &str) -> bool {
    cli_options(args).any(|(arg, _)| arg == flag)
}

/// Detects the first help or version option in command-line order.
pub fn detect_early_cli_action(args: &[String]) -> Option<EarlyCliAction> {
    cli_options(args).find_map(|(arg, _)| match arg {
        "-h" | "--help" => Some(EarlyCliAction::Help),
        "-V" | "--version" => Some(EarlyCliAction::Version),
        _ => None,
    })
}

/// A toggle takes precedence over all silent launch aliases.
pub fn is_start_minimized_requested(args: &[String], toggle_requested: bool) -> bool {
    !toggle_requested
        && cli_options(args)
            .any(|(arg, _)| matches!(arg, "--minimized" | "--silent" | "--background"))
}

/// Extracts a clean executable basename from `args[0]`, falling back to `default_name`.
pub fn cli_binary_display_name(args: &[String], default_name: &'static str) -> String {
    args.first()
        .and_then(|raw| Path::new(raw).file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(default_name)
        .to_owned()
}

/// Formats the single-line `--version` output string.
pub fn format_cli_version(bin_name: &str, version: &str) -> String {
    format!("{bin_name} {version}")
}

/// Formats the user-facing `--help` reference shared by `clipboardx` and `clipboardx-daemon`.
pub fn format_cli_help(bin_name: &str, version: &str) -> String {
    format!(
        "ClipboardX {version} — Offline-first cross-platform clipboard manager & encrypted vault\n\
         \n\
         USAGE:\n\
         \x20   {bin_name} [OPTIONS]\n\
         \n\
         OPTIONS:\n\
         \x20   -h, --help                Print this command-line usage guide and exit\n\
         \x20   -V, --version             Print version information and exit\n\
         \x20       --minimized           Start silently in the background without opening the main window\n\
         \x20       --silent, --background\n\
         \x20                             Aliases for `--minimized`\n\
         \x20       --toggle              Toggle the main panel of an already-running instance\n\
         \x20       --diagnose            Print a privacy-redacted Markdown environment diagnostic report and exit\n\
         \x20       --data-dir <PATH>     Override the active data directory (or set `CLIPBOARDX_DATA_DIR`)\n\
         \n\
         EXAMPLES:\n\
         \x20   # Autostart silently on standalone Wayland compositors (Niri / Hyprland / Sway):\n\
         \x20   {bin_name} --minimized"
    )
}

#[cfg(test)]
mod tests {
    use cbx_model::ClipboardWatchMode;

    use super::*;

    #[test]
    fn ephemeral_ui_worker_policy_enables_on_linux_and_macos_and_honors_single_process_override() {
        assert!(!should_use_ephemeral_ui_worker(
            &PlatformCapabilities::windows_desktop(),
            None
        ));
        assert!(should_use_ephemeral_ui_worker(
            &PlatformCapabilities::macos_cocoa(true),
            None
        ));
        assert!(!should_use_ephemeral_ui_worker(
            &PlatformCapabilities::macos_cocoa(true),
            Some("1")
        ));
        let linux_wl = PlatformCapabilities::linux_wayland(
            true,
            ClipboardWatchMode::WaylandDataControlEventStream,
        );
        assert!(should_use_ephemeral_ui_worker(&linux_wl, None));
        assert!(should_use_ephemeral_ui_worker(
            &PlatformCapabilities::linux_x11(),
            Some("0")
        ));
        assert!(!should_use_ephemeral_ui_worker(&linux_wl, Some("1")));
        assert!(!should_use_ephemeral_ui_worker(&linux_wl, Some("true")));
    }

    #[test]
    fn property_worker_and_smoke_flags_only_apply_in_option_position() {
        for flag in [
            UI_WORKER_CLI_FLAG,
            ISOLATED_SECRET_CLI_FLAG,
            DAEMON_SMOKE_CLI_FLAG,
            "--open-settings=vault",
        ] {
            for prefix in ["--data-dir", OPEN_SETTINGS_CLI_FLAG, "--"] {
                let args = ["cbx", prefix, flag].map(String::from);
                let parsed = parse_ui_worker_args(&args);
                assert!(
                    !parsed.is_ui_worker && !parsed.isolated_local_secret,
                    "{args:?}"
                );
                assert!(!is_daemon_smoke_requested(&args), "{args:?}");
                assert_eq!(
                    parsed.initial_settings_tab,
                    (prefix == OPEN_SETTINGS_CLI_FLAG).then_some(SettingsTab::GeneralPaste),
                    "{args:?}"
                );
            }
        }
    }

    #[test]
    fn ui_worker_cli_args_and_settings_tab_tokens_roundtrip() {
        let parsed = parse_ui_worker_args(&[
            "clipboardx".to_owned(),
            UI_WORKER_CLI_FLAG.to_owned(),
            ISOLATED_SECRET_CLI_FLAG.to_owned(),
            OPEN_SETTINGS_CLI_FLAG.to_owned(),
            "vault".to_owned(),
        ]);
        assert!(parsed.is_ui_worker);
        assert!(parsed.isolated_local_secret);
        assert_eq!(parsed.initial_settings_tab, Some(SettingsTab::AccountVault));

        for &tab in SettingsTab::ALL {
            assert_eq!(
                parse_settings_tab_arg(settings_tab_cli_token(tab)),
                Some(tab)
            );
        }
    }

    #[test]
    fn sibling_daemon_and_ui_binary_resolution_handles_unix_macos_bundle_and_windows_names() {
        let dir = std::env::temp_dir().join(format!("cbx_sibling_bin_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let ui = dir.join("clipboardx");
        let daemon = dir.join("clipboardx-daemon");
        let _ = std::fs::write(&ui, b"");
        let _ = std::fs::write(&daemon, b"");

        assert_eq!(resolve_sibling_ui_binary(&daemon), ui);
        assert_eq!(resolve_sibling_daemon_binary(&ui), Some(daemon.clone()));
        assert_eq!(resolve_sibling_daemon_binary(&daemon), None);

        // macOS `.app/Contents/MacOS/` dual-binary bundle layout: `ClipboardX` (daemon) + `ClipboardX-ui`.
        let mac_dir = dir.join("MacOS");
        let _ = std::fs::create_dir_all(&mac_dir);
        let mac_daemon = mac_dir.join("ClipboardX");
        let mac_ui = mac_dir.join("ClipboardX-ui");
        let _ = std::fs::write(&mac_daemon, b"");
        let _ = std::fs::write(&mac_ui, b"");

        assert_eq!(resolve_sibling_ui_binary(&mac_daemon), mac_ui);
        assert_eq!(resolve_sibling_ui_binary(&mac_ui), mac_ui);
        assert_eq!(
            resolve_sibling_daemon_binary(&mac_ui),
            Some(mac_daemon.clone())
        );
        assert_eq!(resolve_sibling_daemon_binary(&mac_daemon), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counterexample_help_and_version_flags_short_circuit_before_window_launch() {
        for flag in ["--help", "-h"] {
            let args = vec!["clipboardx".to_owned(), flag.to_owned()];
            assert_eq!(detect_early_cli_action(&args), Some(EarlyCliAction::Help));
        }
        for flag in ["--version", "-V"] {
            let args = vec!["clipboardx-daemon".to_owned(), flag.to_owned()];
            assert_eq!(
                detect_early_cli_action(&args),
                Some(EarlyCliAction::Version)
            );
        }

        // Values bound to `--data-dir` or placed after `--` must never be mistaken for flags.
        assert_eq!(
            detect_early_cli_action(&[
                "clipboardx".to_owned(),
                "--data-dir".to_owned(),
                "--help".to_owned(),
            ]),
            None
        );
        assert_eq!(
            detect_early_cli_action(&[
                "clipboardx".to_owned(),
                "--".to_owned(),
                "--version".to_owned(),
            ]),
            None
        );

        let help = format_cli_help("clipboardx-daemon", "0.8.8");
        for expected in [
            "--help",
            "--version",
            "--minimized",
            "--silent",
            "--background",
            "--toggle",
            "--diagnose",
            "--data-dir <PATH>",
            "clipboardx-daemon --minimized",
        ] {
            assert!(
                help.contains(expected),
                "help output missing `{expected}`:\n{help}"
            );
        }
        assert_eq!(
            format_cli_version("clipboardx", "0.8.8"),
            "clipboardx 0.8.8"
        );
    }

    #[test]
    fn property_early_cli_and_minimized_parser_invariants_hold_across_arg_permutations() {
        let mut seed: u64 = 0xCB10_0034_5EED_CAFE;
        let mut next_u64 = || -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        let silent_flags = ["--minimized", "--silent", "--background"];
        let early_tokens = [
            ("-h", EarlyCliAction::Help),
            ("--help", EarlyCliAction::Help),
            ("-V", EarlyCliAction::Version),
            ("--version", EarlyCliAction::Version),
        ];

        for _ in 0..256 {
            let mut args = vec!["/usr/bin/clipboardx-daemon".to_owned()];
            let mut expected_early: Option<EarlyCliAction> = None;
            let mut saw_silent = false;
            let mut saw_terminator = false;
            let len = (next_u64() % 7) as usize;

            for _ in 0..len {
                match next_u64() % 7 {
                    0 => {
                        args.push("--data-dir".to_owned());
                        let val = if next_u64().is_multiple_of(2) {
                            "--help"
                        } else {
                            "--minimized"
                        };
                        args.push(val.to_owned());
                    }
                    1 => {
                        args.push(OPEN_SETTINGS_CLI_FLAG.to_owned());
                        args.push("-V".to_owned());
                    }
                    2 => {
                        let flag = silent_flags[(next_u64() as usize) % silent_flags.len()];
                        args.push(flag.to_owned());
                        if !saw_terminator {
                            saw_silent = true;
                        }
                    }
                    3 => {
                        let (tok, act) = early_tokens[(next_u64() as usize) % early_tokens.len()];
                        args.push(tok.to_owned());
                        if !saw_terminator && expected_early.is_none() {
                            expected_early = Some(act);
                        }
                    }
                    4 => {
                        args.push("--".to_owned());
                        saw_terminator = true;
                    }
                    5 => {
                        args.push("--toggle".to_owned());
                    }
                    _ => {
                        args.push("--unknown-extra-flag".to_owned());
                    }
                }
            }

            assert_eq!(
                detect_early_cli_action(&args),
                expected_early,
                "early action mismatch for args={args:?}"
            );
            assert_eq!(
                is_start_minimized_requested(&args, false),
                saw_silent,
                "minimized detection mismatch when toggle=false for args={args:?}"
            );
            assert!(
                !is_start_minimized_requested(&args, true),
                "`--toggle` must always override minimized startup for args={args:?}"
            );
            assert_eq!(
                cli_binary_display_name(&args, "clipboardx"),
                "clipboardx-daemon"
            );
        }
    }
}
