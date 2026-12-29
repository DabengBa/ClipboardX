//! Runtime filesystem directory resolution across Windows, macOS, and Linux
//! driven by [`OsKind`] without compile-time OS conditionals.
//!
//! Resolution precedence (highest to lowest):
//! 1. `--data-dir <PATH>` / `--data-dir=<PATH>` CLI argument (`DataDirSource::CliArg`)
//! 2. `CLIPBOARDX_DATA_DIR` environment variable (`DataDirSource::EnvVar`)
//! 3. Portable marker (`clipboardx.portable` or `portable`) alongside the executable,
//!    Linux `$APPIMAGE` host directory, or macOS `.app` parent folder (`DataDirSource::Portable`)
//! 4. Custom path recorded in `<bootstrap_dir>/storage-location.toml` (`DataDirSource::CustomPointer`)
//! 5. Standard OS per-user application data directory (`DataDirSource::OsDefault`)

use std::env;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use cbx_domain::{ClipboardXError, OsKind};

use crate::storage_migration::{
    MigrationNotice, load_storage_location_config, reconcile_pending_storage_migration_with,
};

/// Bootstrap pointer file stored inside the OS default data directory when using a custom path.
pub const STORAGE_LOCATION_POINTER_FILE: &str = "storage-location.toml";
/// Marker filenames activating zero-C-drive portable mode when placed beside the application.
pub const PORTABLE_MARKER_FILES: &[&str] = &["clipboardx.portable", "portable"];
/// Subdirectory created next to the portable marker to hold all ClipboardX data.
pub const PORTABLE_DATA_SUBDIR: &str = "data";

/// Origin from which the active ClipboardX data directory was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataDirSource {
    /// Overridden via `--data-dir` command-line flag.
    CliArg,
    /// Overridden via `CLIPBOARDX_DATA_DIR` environment variable.
    EnvVar,
    /// Activated by a `clipboardx.portable` or `portable` marker next to the executable/bundle.
    Portable,
    /// Redirected by `<bootstrap_dir>/storage-location.toml`.
    CustomPointer,
    /// Default per-user OS application data directory.
    OsDefault,
}

impl DataDirSource {
    /// Returns `true` when the active path is controlled by CLI flags, environment variables,
    /// or a portable marker file rather than the mutable `storage-location.toml` pointer.
    pub const fn is_externally_locked(self) -> bool {
        matches!(self, Self::CliArg | Self::EnvVar | Self::Portable)
    }

    /// Returns `true` when the active path comes from a user-configured custom pointer.
    pub const fn is_custom_pointer(self) -> bool {
        matches!(self, Self::CustomPointer)
    }
}

/// Canonical filesystem layout for ClipboardX runtime data and configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub data_dir: PathBuf,
    pub bootstrap_dir: PathBuf,
    pub source: DataDirSource,
    pub config_path: PathBuf,
    pub window_state_path: PathBuf,
    pub history_db_path: PathBuf,
    pub vault_db_path: PathBuf,
    pub blobs_dir: PathBuf,
    pub plugins_dir: PathBuf,
    pub updates_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub paste_staging_dir: PathBuf,
    pub editor_scratch_dir: PathBuf,
}

impl AppPaths {
    /// Resolves active runtime paths honoring CLI, environment, portable marker, custom pointer,
    /// and OS default precedence.
    pub fn resolve_default() -> Result<Self, ClipboardXError> {
        let cli_args: Vec<String> = env::args().collect();
        let current_exe = env::current_exe().ok();
        Self::resolve_with_inputs(
            OsKind::from_std_env(),
            &cli_args,
            current_exe.as_deref(),
            |key| env::var_os(key),
        )
    }

    /// Resolves storage and acquires the caller's session locks before any migration writes.
    pub fn reconcile_startup_migration_and_resolve(
        lock_dir: impl FnMut(&Path) -> Result<(), ClipboardXError>,
    ) -> Result<(Self, Option<MigrationNotice>), ClipboardXError> {
        let cli_args: Vec<String> = env::args().collect();
        let current_exe = env::current_exe().ok();
        Self::reconcile_and_resolve_with_inputs(
            OsKind::from_std_env(),
            &cli_args,
            current_exe.as_deref(),
            |key| env::var_os(key),
            lock_dir,
        )
    }

    /// Dependency-injected startup migration reconciliation + active path resolution.
    pub fn reconcile_and_resolve_with_inputs(
        os: OsKind,
        cli_args: &[String],
        current_exe: Option<&Path>,
        get_env: impl Fn(&str) -> Option<OsString>,
        mut lock_dir: impl FnMut(&Path) -> Result<(), ClipboardXError>,
    ) -> Result<(Self, Option<MigrationNotice>), ClipboardXError> {
        // High-priority external overrides never touch the OS default bootstrap directory.
        if let Some(external) = resolve_external_override(cli_args, current_exe, &get_env) {
            lock_dir(&external.data_dir)?;
            return Ok((external, None));
        }

        let bootstrap_dir = resolve_os_data_root(os, &get_env)?;
        let current = load_storage_location_config(&bootstrap_dir)?;
        current.validate_pending_source(&bootstrap_dir)?;
        let active_root = current.custom_data_dir.as_deref().unwrap_or(&bootstrap_dir);
        let migrating_current = current
            .pending_migration
            .as_ref()
            .is_some_and(|pending| pending.from_dir == active_root);
        if !migrating_current
            || active_root.try_exists().map_err(|err| {
                ClipboardXError::config(format!("cannot inspect startup data directory: {err}"))
            })?
        {
            lock_dir(active_root)?;
        }
        let notice = reconcile_pending_storage_migration_with(&bootstrap_dir, &mut lock_dir)?;
        let ptr_cfg = load_storage_location_config(&bootstrap_dir)?;
        let paths = match ptr_cfg.custom_data_dir {
            Some(custom) if custom != bootstrap_dir => {
                Self::from_root_with_meta(custom, bootstrap_dir, DataDirSource::CustomPointer)
            }
            _ => Self::from_root_with_meta(
                bootstrap_dir.clone(),
                bootstrap_dir,
                DataDirSource::OsDefault,
            ),
        };
        lock_dir(&paths.data_dir)?;
        Ok((paths, notice))
    }

    /// Dependency-injected path resolver honoring all 5 precedence tiers without side effects.
    pub fn resolve_with_inputs(
        os: OsKind,
        cli_args: &[String],
        current_exe: Option<&Path>,
        get_env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, ClipboardXError> {
        if let Some(external) = resolve_external_override(cli_args, current_exe, &get_env) {
            return Ok(external);
        }

        let bootstrap_dir = resolve_os_data_root(os, &get_env)?;
        let ptr_cfg = load_storage_location_config(&bootstrap_dir)?;
        ptr_cfg.validate_pending_source(&bootstrap_dir)?;
        match ptr_cfg.custom_data_dir {
            Some(custom) if custom != bootstrap_dir => Ok(Self::from_root_with_meta(
                custom,
                bootstrap_dir,
                DataDirSource::CustomPointer,
            )),
            _ => Ok(Self::from_root_with_meta(
                bootstrap_dir.clone(),
                bootstrap_dir,
                DataDirSource::OsDefault,
            )),
        }
    }

    /// Resolves OS-standard default user directories for a specified [`OsKind`] using an injected
    /// environment variable lookup function.
    pub fn resolve_for_os(
        os: OsKind,
        get_env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, ClipboardXError> {
        let base = resolve_os_data_root(os, get_env)?;
        Ok(Self::from_root(base))
    }

    /// Derives all canonical file and directory paths underneath `root`.
    pub fn from_root(root: PathBuf) -> Self {
        let bootstrap = root.clone();
        Self::from_root_with_meta(root, bootstrap, DataDirSource::OsDefault)
    }

    /// Derives all canonical file and directory paths underneath `root` with explicit provenance.
    pub fn from_root_with_meta(
        root: PathBuf,
        bootstrap_dir: PathBuf,
        source: DataDirSource,
    ) -> Self {
        Self {
            config_path: root.join("config.toml"),
            window_state_path: root.join("window-state.toml"),
            history_db_path: root.join("history.db"),
            vault_db_path: root.join("vault.db"),
            blobs_dir: root.join("blobs"),
            plugins_dir: root.join("plugins"),
            updates_dir: root.join("updates"),
            logs_dir: root.join("logs"),
            paste_staging_dir: root.join("paste_staging"),
            editor_scratch_dir: root.join("editor_scratch"),
            bootstrap_dir,
            source,
            data_dir: root,
        }
    }
}

use crate::cli_spec::{CliValueArity, cli_option_arity};

/// Walks options after argv[0] up to the first unbound `--` or positional updater-helper command.
/// Separate option values travel with their flag even if they resemble another flag, while inline
/// assignments stay intact.
pub fn cli_options(args: &[String]) -> impl Iterator<Item = (&str, Option<&str>)> {
    let mut tokens = args.iter().skip(1).map(String::as_str);
    let mut terminated = false;
    std::iter::from_fn(move || {
        if terminated {
            return None;
        }
        let arg = tokens.next()?;
        if arg == "--" {
            terminated = true;
            return None;
        }
        let value = match cli_option_arity(arg) {
            CliValueArity::Terminator => {
                terminated = true;
                None
            }
            CliValueArity::SingleValue => tokens.next(),
            CliValueArity::None => None,
        };
        Some((arg, value))
    })
    .fuse()
}

/// Returns the last nonempty `--data-dir=<PATH>` or `--data-dir <PATH>` override.
pub fn extract_cli_data_dir_arg(args: &[String]) -> Option<PathBuf> {
    cli_options(args)
        .filter_map(|(arg, value)| match arg {
            "--data-dir" => value,
            _ => arg.strip_prefix("--data-dir="),
        })
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .last()
        .map(PathBuf::from)
}

fn dir_has_portable_marker(dir: &Path) -> bool {
    PORTABLE_MARKER_FILES
        .iter()
        .any(|marker| dir.join(marker).is_file())
}

/// Detects zero-C-drive portable mode from a marker file (`clipboardx.portable` or `portable`)
/// placed next to:
/// 1. The outer Linux `$APPIMAGE` file on the host filesystem,
/// 2. The executable binary itself (Windows portable folder / standalone binary), or
/// 3. The outer folder containing a macOS `ClipboardX.app` bundle (`.../ClipboardX.app/Contents/MacOS/<bin>`).
pub fn detect_portable_data_dir(
    current_exe: Option<&Path>,
    appimage_env: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(appimage) = appimage_env.filter(|v| !v.is_empty())
        && let Some(host_dir) = Path::new(appimage).parent()
        && dir_has_portable_marker(host_dir)
    {
        return Some(host_dir.join(PORTABLE_DATA_SUBDIR));
    }

    let exe_dir = current_exe?.parent()?;
    if dir_has_portable_marker(exe_dir) {
        return Some(exe_dir.join(PORTABLE_DATA_SUBDIR));
    }

    // macOS bundle layout: `<outer>/<App>.app/Contents/MacOS/<exe>`
    if exe_dir.file_name().and_then(|n| n.to_str()) == Some("MacOS")
        && let Some(contents_dir) = exe_dir.parent()
        && contents_dir.file_name().and_then(|n| n.to_str()) == Some("Contents")
        && let Some(bundle_dir) = contents_dir.parent()
        && bundle_dir
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        && let Some(outer_dir) = bundle_dir.parent()
        && dir_has_portable_marker(outer_dir)
    {
        return Some(outer_dir.join(PORTABLE_DATA_SUBDIR));
    }

    None
}

fn resolve_external_override(
    cli_args: &[String],
    current_exe: Option<&Path>,
    get_env: &impl Fn(&str) -> Option<OsString>,
) -> Option<AppPaths> {
    if let Some(cli_dir) = extract_cli_data_dir_arg(cli_args) {
        return Some(AppPaths::from_root_with_meta(
            cli_dir.clone(),
            cli_dir,
            DataDirSource::CliArg,
        ));
    }

    if let Some(env_raw) = non_empty_env(get_env, "CLIPBOARDX_DATA_DIR") {
        let trimmed = env_raw.to_string_lossy();
        let clean = trimmed.trim();
        if !clean.is_empty() {
            let env_dir = PathBuf::from(clean);
            return Some(AppPaths::from_root_with_meta(
                env_dir.clone(),
                env_dir,
                DataDirSource::EnvVar,
            ));
        }
    }

    let appimage = non_empty_env(get_env, "APPIMAGE");
    if let Some(portable_dir) = detect_portable_data_dir(current_exe, appimage.as_deref()) {
        return Some(AppPaths::from_root_with_meta(
            portable_dir.clone(),
            portable_dir,
            DataDirSource::Portable,
        ));
    }

    None
}

fn non_empty_env(get_env: &impl Fn(&str) -> Option<OsString>, key: &str) -> Option<OsString> {
    get_env(key).filter(|val| !val.is_empty())
}

fn resolve_os_data_root(
    os: OsKind,
    get_env: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf, ClipboardXError> {
    match os {
        OsKind::Windows => {
            if let Some(local) = non_empty_env(&get_env, "LOCALAPPDATA") {
                return Ok(PathBuf::from(local).join("ClipboardX"));
            }
            if let Some(profile) = non_empty_env(&get_env, "USERPROFILE") {
                return Ok(PathBuf::from(profile)
                    .join("AppData")
                    .join("Local")
                    .join("ClipboardX"));
            }
            Err(ClipboardXError::config(
                "neither LOCALAPPDATA nor USERPROFILE is set".to_owned(),
            ))
        }
        OsKind::MacOs => {
            if let Some(home) = non_empty_env(&get_env, "HOME") {
                return Ok(PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("ClipboardX"));
            }
            Err(ClipboardXError::config("HOME is not set".to_owned()))
        }
        OsKind::Linux => {
            if let Some(xdg) = non_empty_env(&get_env, "XDG_DATA_HOME") {
                return Ok(PathBuf::from(xdg).join("clipboardx"));
            }
            if let Some(home) = non_empty_env(&get_env, "HOME") {
                return Ok(PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("clipboardx"));
            }
            Err(ClipboardXError::config("HOME is not set".to_owned()))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::storage_migration::{StorageLocationConfig, save_storage_location_config_atomic};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_temp_sandbox(tag: &str) -> (PathBuf, TempDirGuard) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = env::temp_dir().join(format!("cbx_paths_{tag}_{}_{nanos}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        (dir.clone(), TempDirGuard(dir))
    }

    #[test]
    fn property_data_dir_ignores_bound_values_and_terminated_options() {
        for prefix in ["--", "--open-settings"] {
            for fake in ["--data-dir=wrong", "--data-dir"] {
                let args = ["cbx", "--data-dir=expected", prefix, fake, "wrong"].map(String::from);
                assert_eq!(
                    extract_cli_data_dir_arg(&args),
                    Some(PathBuf::from("expected")),
                    "{args:?}"
                );
            }
        }
        for value in ["--", "--help", "--toggle", "path with spaces", "a=b"] {
            let split = ["cbx", "--data-dir", value].map(String::from);
            let joined = ["cbx".to_owned(), format!("--data-dir={value}")];
            assert_eq!(extract_cli_data_dir_arg(&split), Some(PathBuf::from(value)));
            assert_eq!(
                extract_cli_data_dir_arg(&split),
                extract_cli_data_dir_arg(&joined)
            );
        }
    }

    #[test]
    fn counterexample_updater_helper_args_never_trigger_early_flags_or_data_dir_override() {
        let install_args = [
            "cbx",
            "--install-macos-update",
            "/tmp/stage",
            "0.9.0",
            "zh-CN",
            "--help",
            "--data-dir=wrong",
        ]
        .map(String::from);
        let parsed_install: Vec<(&str, Option<&str>)> = cli_options(&install_args).collect();
        assert_eq!(parsed_install, vec![("--install-macos-update", None)]);
        assert_eq!(extract_cli_data_dir_arg(&install_args), None);

        let start_args = [
            "cbx",
            "--start-macos-update",
            "--help",
            "--toggle",
            "--data-dir=expected",
        ]
        .map(String::from);
        let parsed_start: Vec<(&str, Option<&str>)> = cli_options(&start_args).collect();
        assert_eq!(
            parsed_start,
            vec![
                ("--start-macos-update", Some("--help")),
                ("--toggle", None),
                ("--data-dir=expected", None),
            ]
        );
        assert_eq!(
            extract_cli_data_dir_arg(&start_args),
            Some(PathBuf::from("expected"))
        );
    }

    #[test]
    fn property_cli_options_binds_updater_values_and_stops_after_install_helper() {
        for decoy in [
            "--help",
            "-h",
            "--version",
            "-V",
            "--diagnose",
            "--toggle",
            "--data-dir=wrong",
        ] {
            let install = ["cbx", "--install-macos-update", decoy, "--toggle"].map(String::from);
            let install_opts: Vec<&str> = cli_options(&install).map(|(arg, _)| arg).collect();
            assert_eq!(install_opts, vec!["--install-macos-update"]);

            let start = ["cbx", "--start-macos-update", decoy].map(String::from);
            let start_opts: Vec<(&str, Option<&str>)> = cli_options(&start).collect();
            assert_eq!(start_opts, vec![("--start-macos-update", Some(decoy))]);
        }
    }

    #[test]
    fn resolves_subpaths_under_root() {
        let root = PathBuf::from("test_root");
        let paths = AppPaths::from_root(root.clone());
        assert_eq!(paths.data_dir, root);
        assert_eq!(paths.bootstrap_dir, root);
        assert_eq!(paths.source, DataDirSource::OsDefault);
        assert_eq!(paths.config_path, root.join("config.toml"));
        assert_eq!(paths.history_db_path, root.join("history.db"));
        assert_eq!(paths.vault_db_path, root.join("vault.db"));
        assert_eq!(paths.blobs_dir, root.join("blobs"));
        assert_eq!(paths.plugins_dir, root.join("plugins"));
        assert_eq!(paths.updates_dir, root.join("updates"));
        assert_eq!(paths.logs_dir, root.join("logs"));
        assert_eq!(paths.paste_staging_dir, root.join("paste_staging"));
        assert_eq!(paths.editor_scratch_dir, root.join("editor_scratch"));
    }

    #[test]
    fn resolves_windows_localappdata_and_userprofile_fallback() -> TestResult {
        let primary = AppPaths::resolve_for_os(OsKind::Windows, |key| match key {
            "LOCALAPPDATA" => Some(OsString::from(r"C:\Users\Alice\AppData\Local")),
            "USERPROFILE" => Some(OsString::from(r"C:\Users\Alice")),
            _ => None,
        })?;
        assert_eq!(
            primary.data_dir,
            PathBuf::from(r"C:\Users\Alice\AppData\Local").join("ClipboardX")
        );

        let fallback = AppPaths::resolve_for_os(OsKind::Windows, |key| match key {
            "LOCALAPPDATA" => Some(OsString::new()),
            "USERPROFILE" => Some(OsString::from(r"C:\Users\Bob")),
            _ => None,
        })?;
        assert_eq!(
            fallback.data_dir,
            PathBuf::from(r"C:\Users\Bob")
                .join("AppData")
                .join("Local")
                .join("ClipboardX")
        );

        let missing = AppPaths::resolve_for_os(OsKind::Windows, |_| None);
        assert!(matches!(missing, Err(ClipboardXError::Config(_))));
        Ok(())
    }

    #[test]
    fn resolves_macos_application_support_directory() -> TestResult {
        let mac = AppPaths::resolve_for_os(OsKind::MacOs, |key| match key {
            "HOME" => Some(OsString::from("/Users/alice")),
            _ => None,
        })?;
        assert_eq!(
            mac.data_dir,
            PathBuf::from("/Users/alice")
                .join("Library")
                .join("Application Support")
                .join("ClipboardX")
        );

        let missing = AppPaths::resolve_for_os(OsKind::MacOs, |_| None);
        assert!(matches!(missing, Err(ClipboardXError::Config(_))));
        Ok(())
    }

    #[test]
    fn resolves_linux_xdg_data_home_and_home_fallback() -> TestResult {
        let xdg = AppPaths::resolve_for_os(OsKind::Linux, |key| match key {
            "XDG_DATA_HOME" => Some(OsString::from("/home/alice/.xdg-data")),
            "HOME" => Some(OsString::from("/home/alice")),
            _ => None,
        })?;
        assert_eq!(
            xdg.data_dir,
            PathBuf::from("/home/alice/.xdg-data").join("clipboardx")
        );

        let fallback = AppPaths::resolve_for_os(OsKind::Linux, |key| match key {
            "XDG_DATA_HOME" => Some(OsString::new()),
            "HOME" => Some(OsString::from("/home/alice")),
            _ => None,
        })?;
        assert_eq!(
            fallback.data_dir,
            PathBuf::from("/home/alice")
                .join(".local")
                .join("share")
                .join("clipboardx")
        );

        let missing = AppPaths::resolve_for_os(OsKind::Linux, |_| None);
        assert!(matches!(missing, Err(ClipboardXError::Config(_))));
        Ok(())
    }

    #[test]
    fn five_tier_precedence_and_portable_mode_zero_c_drive_touch() -> TestResult {
        let (sandbox, _guard) = make_temp_sandbox("precedence");
        let fake_local_appdata = sandbox.join("c_localappdata");
        let bootstrap_dir = fake_local_appdata.join("ClipboardX");
        let custom_dir = sandbox.join("d_custom_data");
        let portable_bin_dir = sandbox.join("usb_portable");
        let portable_exe = portable_bin_dir.join("clipboardx.exe");
        let env_dir = sandbox.join("e_env_data");
        let cli_dir = sandbox.join("f_cli_data");

        fs::create_dir_all(&portable_bin_dir)?;
        fs::write(&portable_exe, b"bin")?;

        // Tier 5: OS Default when no pointer/portable/env/cli is set.
        let p_default = AppPaths::resolve_with_inputs(
            OsKind::Windows,
            &["clipboardx".to_owned()],
            Some(&portable_exe),
            |k| match k {
                "LOCALAPPDATA" => Some(fake_local_appdata.clone().into_os_string()),
                _ => None,
            },
        )?;
        assert_eq!(p_default.source, DataDirSource::OsDefault);
        assert_eq!(p_default.data_dir, bootstrap_dir);

        // Tier 4: CustomPointer from `storage-location.toml`.
        save_storage_location_config_atomic(
            &bootstrap_dir,
            &StorageLocationConfig {
                version: 1,
                custom_data_dir: Some(custom_dir.clone()),
                pending_migration: None,
                last_notice: None,
            },
        )?;
        let p_custom = AppPaths::resolve_with_inputs(
            OsKind::Windows,
            &["clipboardx".to_owned()],
            Some(&portable_exe),
            |k| match k {
                "LOCALAPPDATA" => Some(fake_local_appdata.clone().into_os_string()),
                _ => None,
            },
        )?;
        assert_eq!(p_custom.source, DataDirSource::CustomPointer);
        assert_eq!(p_custom.data_dir, custom_dir);
        assert_eq!(p_custom.bootstrap_dir, bootstrap_dir);

        // Tier 3: Portable marker overrides CustomPointer and NEVER reads `LOCALAPPDATA`
        // (verified by poisoning `storage-location.toml` with invalid TOML and confirming
        // portable mode still succeeds with zero C-drive reads!).
        fs::write(
            bootstrap_dir.join(STORAGE_LOCATION_POINTER_FILE),
            b"BROKEN = [",
        )?;
        fs::write(portable_bin_dir.join("clipboardx.portable"), b"")?;
        let p_portable = AppPaths::resolve_with_inputs(
            OsKind::Windows,
            &["clipboardx".to_owned()],
            Some(&portable_exe),
            |k| match k {
                "LOCALAPPDATA" => Some(fake_local_appdata.clone().into_os_string()),
                _ => None,
            },
        )?;
        assert_eq!(p_portable.source, DataDirSource::Portable);
        assert_eq!(p_portable.data_dir, portable_bin_dir.join("data"));

        // Tier 2: EnvVar overrides Portable.
        let p_env = AppPaths::resolve_with_inputs(
            OsKind::Windows,
            &["clipboardx".to_owned()],
            Some(&portable_exe),
            |k| match k {
                "CLIPBOARDX_DATA_DIR" => Some(env_dir.clone().into_os_string()),
                "LOCALAPPDATA" => Some(fake_local_appdata.clone().into_os_string()),
                _ => None,
            },
        )?;
        assert_eq!(p_env.source, DataDirSource::EnvVar);
        assert_eq!(p_env.data_dir, env_dir);

        // Tier 1: CliArg overrides EnvVar.
        let p_cli = AppPaths::resolve_with_inputs(
            OsKind::Windows,
            &[
                "clipboardx".to_owned(),
                "--data-dir".to_owned(),
                cli_dir.to_string_lossy().into_owned(),
            ],
            Some(&portable_exe),
            |k| match k {
                "CLIPBOARDX_DATA_DIR" => Some(env_dir.clone().into_os_string()),
                _ => None,
            },
        )?;
        assert_eq!(p_cli.source, DataDirSource::CliArg);
        assert_eq!(p_cli.data_dir, cli_dir);
        Ok(())
    }

    #[test]
    fn portable_detection_supports_linux_appimage_and_macos_app_bundle() -> TestResult {
        let (sandbox, _guard) = make_temp_sandbox("portable_layouts");

        // Linux AppImage layout: FUSE inner exe vs host `$APPIMAGE` folder.
        let usb_linux = sandbox.join("linux_usb");
        fs::create_dir_all(&usb_linux)?;
        let appimage_file = usb_linux.join("ClipboardX-x86_64.AppImage");
        fs::write(&appimage_file, b"elf")?;
        fs::write(usb_linux.join("portable"), b"")?;
        let fuse_exe = Path::new("/tmp/.mount_cbx123/usr/bin/clipboardx");
        assert_eq!(
            detect_portable_data_dir(Some(fuse_exe), Some(appimage_file.as_os_str())),
            Some(usb_linux.join("data"))
        );

        // macOS `.app` bundle layout: `<outer>/ClipboardX.app/Contents/MacOS/clipboardx`.
        let usb_mac = sandbox.join("mac_usb");
        let mac_exe_dir = usb_mac
            .join("ClipboardX.app")
            .join("Contents")
            .join("MacOS");
        fs::create_dir_all(&mac_exe_dir)?;
        let mac_exe = mac_exe_dir.join("clipboardx");
        fs::write(&mac_exe, b"macho")?;
        fs::write(usb_mac.join("clipboardx.portable"), b"")?;
        assert_eq!(
            detect_portable_data_dir(Some(&mac_exe), None),
            Some(usb_mac.join("data"))
        );
        Ok(())
    }
}
