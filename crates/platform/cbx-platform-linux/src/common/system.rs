//! Linux X11 / Wayland [`SystemBackend`] implementation.
//!
//! Performs live session protocol classification (`LinuxX11`, `LinuxWaylandWithXWayland`,
//! `LinuxWaylandPure`), pure-Rust `zbus` fail-closed D-Bus Secret Service
//! (`org.freedesktop.secrets`) availability and unlock probing, Portal `GlobalShortcuts` version
//! probing, glibc `malloc_trim(0)` working-set reclamation, atomic directory exchange, native
//! `zenity`/`kdialog` confirmation alerts, `xdg-open` URL launching, and pure-Rust `zbus`
//! `org.freedesktop.FileManager1.ShowItems` file reveal with `xdg-open` parent-directory fallback.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use cbx_model::{
    ClipboardWatchMode, OcrError, OcrOutput, OcrProvider, PlatformCapabilities, PlatformError,
    SecretStorePolicy, SoundCue,
};
use cbx_platform_shared::{
    SystemBackend, normalize_unix_shell_path_arg, query_unix_utc_offset_seconds,
    should_use_linux_wayland_backends, swap_directories_with_rollback, validate_external_http_url,
    validate_reveal_path,
};

pub use crate::ffi::dbus::{
    encode_dbus_file_uri, has_dbus_session_bus_with, is_portal_global_shortcuts_supported,
    is_portal_remote_desktop_supported, is_secret_collection_unlocked,
    parse_portal_global_shortcuts_version_reply, parse_secret_collection_unlocked_reply,
};
pub use crate::ffi::gpu_affinity::{
    DrmGpuDevice, DrmRuntimeStatus, ExistingGpuEnv, GpuVendorClass, PCI_VENDOR_AMD,
    PCI_VENDOR_INTEL, PCI_VENDOR_NVIDIA, VulkanIcdEntry, VulkanImplicitLayerEntry,
    arch_hint_matches_target, classify_vulkan_artifact_vendor, detect_gpu_env_overrides_at,
    infer_vulkan_arch_hint, is_pure_suspended_idle_gpu, is_wgpu_renderer_explicitly_requested,
    parse_drm_hex_id, parse_drm_runtime_status, plan_linux_gpu_affinity_overrides,
    scan_drm_gpus_in, scan_vulkan_icds_in, scan_vulkan_implicit_layers_in,
    vulkan_search_dirs_from_env,
};

/// Maps a canonical ClipboardX OCR language hint to a Tesseract `-l` language specification.
pub fn map_lang_hint_to_tesseract_langs(lang_hint: Option<&str>) -> Option<&'static str> {
    let hint = lang_hint?.trim();
    if hint.is_empty() || hint.eq_ignore_ascii_case("auto") {
        return None;
    }
    let lower = hint.to_ascii_lowercase();
    let has_zh = lower.contains("zh");
    let has_en = lower.contains("en");
    match (has_zh, has_en) {
        (true, true) => Some("chi_sim+eng"),
        (true, false) => Some("chi_sim"),
        (false, true) => Some("eng"),
        (false, false) => None,
    }
}

fn find_tesseract_in_path_var(path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    std::env::split_paths(path_var)
        .map(|dir| dir.join("tesseract"))
        .find(|candidate| candidate.is_file())
}

static TESSERACT_BINARY_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

fn resolved_tesseract_path() -> Option<&'static Path> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    TESSERACT_BINARY_PATH
        .get_or_init(|| find_tesseract_in_path_var(std::env::var_os("PATH").as_deref()))
        .as_deref()
}

/// Out-of-the-box Linux native OCR provider delegating to system `tesseract` over stdio pipes
/// with zero temporary files, bounded timeouts, and graceful degradation when absent.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxTesseractOcrProvider;

impl LinuxTesseractOcrProvider {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "linux")]
fn invoke_tesseract_stdin(
    bin: &Path,
    png_bytes: &[u8],
    lang_spec: Option<&str>,
) -> Result<std::process::Output, OcrError> {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    const TESSERACT_TIMEOUT: Duration = Duration::from_secs(30);

    let mut cmd = Command::new(bin);
    cmd.args(["stdin", "stdout", "--psm", "6"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(langs) = lang_spec {
        cmd.arg("-l").arg(langs);
    }

    let mut child = cmd
        .spawn()
        .map_err(|err| OcrError::Unavailable(format!("spawn tesseract failed: {err}")))?;
    let payload = png_bytes.to_vec();
    let writer = child.stdin.take().map(|mut stdin| {
        thread::spawn(move || {
            let _ = stdin.write_all(&payload);
            let _ = stdin.flush();
        })
    });
    let stdout_reader = child.stdout.take().map(|mut stdout| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_reader = child.stderr.take().map(|mut stderr| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        })
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() >= TESSERACT_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = writer {
                        let _ = h.join();
                    }
                    if let Some(h) = stdout_reader {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_reader {
                        let _ = h.join();
                    }
                    return Err(OcrError::Inference(
                        "Linux Tesseract OCR timed out".to_owned(),
                    ));
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(OcrError::Inference(format!(
                    "wait for tesseract OCR failed: {err}"
                )));
            }
        }
    };

    if let Some(h) = writer {
        let _ = h.join();
    }
    let stdout = stdout_reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

impl OcrProvider for LinuxTesseractOcrProvider {
    fn id(&self) -> &str {
        "native.linux.tesseract"
    }

    fn display_name(&self) -> &str {
        "Linux Tesseract OCR"
    }

    fn is_available(&self) -> bool {
        resolved_tesseract_path().is_some()
    }

    fn recognize_png(
        &self,
        png_bytes: &[u8],
        lang_hint: Option<&str>,
    ) -> Result<OcrOutput, OcrError> {
        if png_bytes.is_empty() {
            return Err(OcrError::Inference("empty image buffer".to_owned()));
        }
        #[cfg(target_os = "linux")]
        {
            let Some(bin) = resolved_tesseract_path() else {
                return Err(OcrError::Unavailable(
                    "tesseract is not installed in PATH; install tesseract-ocr or an OCR plugin"
                        .to_owned(),
                ));
            };
            let preferred = map_lang_hint_to_tesseract_langs(lang_hint);
            let mut output = invoke_tesseract_stdin(bin, png_bytes, preferred)?;
            if !output.status.success() && preferred.is_some() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if stderr.contains("Failed loading language")
                    || stderr.contains("Error opening data file")
                {
                    output = invoke_tesseract_stdin(bin, png_bytes, None)?;
                }
            }
            if !output.status.success() {
                let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                return Err(OcrError::Inference(format!(
                    "Tesseract OCR exited with error: {err_msg}"
                )));
            }
            let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            Ok(OcrOutput {
                full_text: text,
                provider_id: self.id().to_owned(),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = lang_hint;
            Err(OcrError::Unavailable(
                "Linux Tesseract OCR is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }
}

/// Isolated Linux system capability probe, shell integration, and working-set backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxSystemBackend;

impl LinuxSystemBackend {
    pub const fn new() -> Self {
        Self
    }
}

/// Detects whether environment variables indicate a Wayland desktop session.
pub fn is_linux_wayland_env(has_wayland_display: bool, xdg_session_type: Option<&str>) -> bool {
    has_wayland_display
        || xdg_session_type
            .map(|s| s.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false)
}

/// Maps verified Linux Secret Service availability to [`SecretStorePolicy`] (fail-closed).
pub const fn linux_secret_store_policy(secret_service_unlocked: bool) -> SecretStorePolicy {
    if secret_service_unlocked {
        SecretStorePolicy::OsKeyring
    } else {
        SecretStorePolicy::LocalProtectedFileWithKeyringMigration
    }
}

/// Pure capability classifier distinguishing native X11, Wayland+XWayland, and pure Wayland
/// sessions while applying fail-closed Secret Service policy, Portal GlobalShortcuts availability,
/// and XTest paste availability.
pub const fn classify_linux_capabilities(
    is_wayland: bool,
    has_wayland_display: bool,
    has_x11_bridge: bool,
    has_xtest: bool,
    secret_service_unlocked: bool,
) -> PlatformCapabilities {
    classify_linux_capabilities_with_portal(
        is_wayland,
        has_wayland_display,
        has_x11_bridge,
        has_xtest,
        secret_service_unlocked,
        false,
    )
}

/// Extended Linux capability classifier incorporating XDG Desktop Portal `GlobalShortcuts` state.
pub const fn classify_linux_capabilities_with_portal(
    is_wayland: bool,
    has_wayland_display: bool,
    has_x11_bridge: bool,
    has_xtest: bool,
    secret_service_unlocked: bool,
    portal_global_shortcuts: bool,
) -> PlatformCapabilities {
    classify_linux_capabilities_with_portals(
        is_wayland,
        has_wayland_display,
        has_x11_bridge,
        has_xtest,
        secret_service_unlocked,
        portal_global_shortcuts,
        false,
    )
}

/// Full Linux capability classifier incorporating XDG Desktop Portal `GlobalShortcuts` and
/// `RemoteDesktop` (`ConnectToEIS`) auto-paste support.
pub const fn classify_linux_capabilities_with_portals(
    is_wayland: bool,
    has_wayland_display: bool,
    has_x11_bridge: bool,
    has_xtest: bool,
    secret_service_unlocked: bool,
    portal_global_shortcuts: bool,
    portal_remote_desktop: bool,
) -> PlatformCapabilities {
    let secret_policy = linux_secret_store_policy(secret_service_unlocked);
    let use_wayland_backends =
        should_use_linux_wayland_backends(has_wayland_display, has_x11_bridge, is_wayland);
    if use_wayland_backends {
        let watch_mode = if has_wayland_display {
            ClipboardWatchMode::WaylandDataControlEventStream
        } else {
            ClipboardWatchMode::Unavailable
        };
        PlatformCapabilities::linux_wayland(has_x11_bridge, watch_mode)
            .with_secret_store_policy(secret_policy)
            .with_portal_global_shortcuts(portal_global_shortcuts)
            .with_wayland_portal_auto_paste(portal_remote_desktop)
    } else {
        let mut caps = PlatformCapabilities::linux_x11().with_secret_store_policy(secret_policy);
        caps.auto_paste = has_x11_bridge && has_xtest;
        caps.foreground_window_capture = has_x11_bridge;
        caps.confidential_marker_probe = has_x11_bridge;
        caps.global_hotkey_supported = has_x11_bridge;
        caps.native_drag_out = has_x11_bridge;
        caps.absolute_screen_coords = has_x11_bridge;
        caps
    }
}

/// Builds `zenity` confirmation dialog arguments with `--no-markup` so literal `&`, `<`, and `>`
/// characters in file paths or error messages are never parsed as Pango XML markup.
pub fn build_zenity_confirm_args(title: &str, message: &str, confirm_label: &str) -> Vec<String> {
    vec![
        "--question".to_owned(),
        "--no-markup".to_owned(),
        format!("--title={title}"),
        format!("--text={message}"),
        format!("--ok-label={confirm_label}"),
    ]
}

/// Builds `kdialog` confirmation dialog arguments using Qt `QCommandLineParser` `--option=value`
/// assignment syntax so payloads starting with `-` are never misinterpreted as extra CLI switches.
pub fn build_kdialog_confirm_args(title: &str, message: &str, confirm_label: &str) -> Vec<String> {
    vec![
        format!("--title={title}"),
        format!("--yes-label={confirm_label}"),
        format!("--yesno={message}"),
    ]
}

/// Normalizes a directory or file path passed to `xdg-open`, guarding empty paths (`"."`) and
/// leading-`-` relative filenames (`"./-..."`) against shell-script option parsing.
pub fn build_xdg_open_path_arg(path: &Path) -> OsString {
    normalize_unix_shell_path_arg(path)
}

#[cfg(target_os = "linux")]
mod linux_imp {
    use std::io;
    use std::path::Path;
    use std::process::Command;

    use cbx_model::PlatformError;
    use cbx_platform_shared::spawn_detached_shell_command;

    use super::{build_kdialog_confirm_args, build_xdg_open_path_arg, build_zenity_confirm_args};
    use crate::ffi::dbus::try_file_manager_show_item;

    pub(super) fn show_confirm_via_desktop_tools(
        title: &str,
        message: &str,
        confirm_label: &str,
    ) -> io::Result<bool> {
        let mut zenity = Command::new("zenity");
        zenity.args(build_zenity_confirm_args(title, message, confirm_label));
        match zenity.status() {
            Ok(status) => return Ok(status.success()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::debug!(error = %err, "zenity confirm dialog failed; trying kdialog");
            }
        }

        let mut kdialog = Command::new("kdialog");
        kdialog.args(build_kdialog_confirm_args(title, message, confirm_label));
        match kdialog.status() {
            Ok(status) => return Ok(status.success()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::debug!(error = %err, "kdialog confirm dialog failed; degrading gracefully");
            }
        }

        tracing::warn!(
            title,
            "neither zenity nor kdialog is available for native Linux confirm dialog; returning false"
        );
        Ok(false)
    }

    fn open_directory_with_xdg(dir: &Path) -> Result<(), PlatformError> {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(build_xdg_open_path_arg(dir));
        spawn_detached_shell_command(&mut cmd)
            .map_err(|err| PlatformError::Unsupported(format!("open directory failed: {err}")))?;
        Ok(())
    }

    pub(super) fn reveal_path_on_linux(validated_path: &str) -> Result<(), PlatformError> {
        let target = Path::new(validated_path);
        if cbx_model::is_network_unc_path(validated_path)
            || validated_path.starts_with("/net/")
            || validated_path.contains("/gvfs/")
        {
            if try_file_manager_show_item(target) {
                return Ok(());
            }
            return open_directory_with_xdg(target.parent().unwrap_or(target));
        }
        if !target.exists() {
            if let Some(parent) = target.parent().filter(|p| p.exists()) {
                return open_directory_with_xdg(parent);
            }
            return Err(PlatformError::Unsupported(
                "target file or directory does not exist".to_owned(),
            ));
        }

        if target.is_dir() {
            return open_directory_with_xdg(target);
        }

        if try_file_manager_show_item(target) {
            return Ok(());
        }

        open_directory_with_xdg(target.parent().unwrap_or(target))
    }

    pub(super) fn open_url_on_linux(validated_url: &str) -> Result<(), PlatformError> {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(validated_url);
        spawn_detached_shell_command(&mut cmd)
            .map_err(|err| PlatformError::Unsupported(format!("open browser failed: {err}")))?;
        Ok(())
    }

    #[derive(Clone, Copy)]
    enum LinuxCliAudioPlayer {
        PipeWire,
        PulseAudio,
        Alsa,
    }

    impl LinuxCliAudioPlayer {
        const fn binary_and_args(self) -> (&'static str, &'static [&'static str]) {
            match self {
                Self::PipeWire => ("pw-play", &["-"]),
                Self::PulseAudio => ("paplay", &[]),
                Self::Alsa => ("aplay", &["-q", "-"]),
            }
        }
    }

    fn detect_linux_cli_audio_player() -> Option<LinuxCliAudioPlayer> {
        let path_var = std::env::var_os("PATH")?;
        for candidate in [
            LinuxCliAudioPlayer::PipeWire,
            LinuxCliAudioPlayer::PulseAudio,
            LinuxCliAudioPlayer::Alsa,
        ] {
            let (bin, _) = candidate.binary_and_args();
            if std::env::split_paths(&path_var).any(|dir| dir.join(bin).is_file()) {
                return Some(candidate);
            }
        }
        None
    }

    pub(super) fn play_sound_cue_on_linux(cue: cbx_model::SoundCue) {
        use std::io::Write;
        use std::process::Stdio;
        use std::sync::{OnceLock, mpsc};
        use std::time::{Duration, Instant};

        const AUDIO_CUE_KILL_TIMEOUT: Duration = Duration::from_millis(800);

        static AUDIO_QUEUE: OnceLock<Option<mpsc::SyncSender<cbx_model::SoundCue>>> =
            OnceLock::new();
        let Some(tx) = AUDIO_QUEUE.get_or_init(|| {
            let player = detect_linux_cli_audio_player()?;
            let (bin, args) = player.binary_and_args();
            let (tx, rx) = mpsc::sync_channel::<cbx_model::SoundCue>(1);
            std::thread::Builder::new()
                .name("cbx-audio-cue".to_owned())
                .spawn(move || {
                    while let Ok(next_cue) = rx.recv() {
                        let wav_bytes = cbx_platform_shared::sound_cue_wav_bytes(next_cue);
                        let Ok(mut child) = Command::new(bin)
                            .args(args)
                            .stdin(Stdio::piped())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .spawn()
                        else {
                            continue;
                        };
                        if let Some(mut stdin) = child.stdin.take() {
                            let _ = stdin.write_all(wav_bytes);
                        }
                        let deadline = Instant::now() + AUDIO_CUE_KILL_TIMEOUT;
                        loop {
                            match child.try_wait() {
                                Ok(Some(_)) => break,
                                Ok(None) => {
                                    if Instant::now() >= deadline {
                                        let _ = child.kill();
                                        let _ = child.wait();
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(15));
                                }
                                Err(_) => {
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    break;
                                }
                            }
                        }
                    }
                })
                .ok()?;
            Some(tx)
        }) else {
            return;
        };
        if !cbx_platform_shared::try_acquire_global_audio_cue_slot() {
            return;
        }
        let _ = tx.try_send(cue);
    }
}

impl SystemBackend for LinuxSystemBackend {
    fn detect_capabilities(&self) -> PlatformCapabilities {
        let has_wayland_display =
            std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        let has_x11_display_env = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        let xdg_session_type = std::env::var("XDG_SESSION_TYPE").ok();
        let is_wayland = is_linux_wayland_env(has_wayland_display, xdg_session_type.as_deref());
        let use_wayland_backends =
            should_use_linux_wayland_backends(has_wayland_display, has_x11_display_env, is_wayland);

        #[cfg(target_os = "linux")]
        let (has_x11_bridge, has_xtest, secret_ready, portal_shortcuts, portal_remote_desktop) = {
            let (has_bridge, xtest) = crate::ffi::x11::probe_x11_and_xtest(!use_wayland_backends);
            let secret = crate::ffi::dbus::probe_secret_service_unlocked();
            let (shortcuts, remote_desktop) = if use_wayland_backends {
                (
                    crate::ffi::dbus::probe_portal_global_shortcuts(),
                    crate::ffi::dbus::probe_portal_remote_desktop(),
                )
            } else {
                (false, false)
            };
            (has_bridge, xtest, secret, shortcuts, remote_desktop)
        };
        #[cfg(not(target_os = "linux"))]
        let (has_x11_bridge, has_xtest, secret_ready, portal_shortcuts, portal_remote_desktop) = {
            let _ = use_wayland_backends;
            (has_x11_display_env, false, false, false, false)
        };

        classify_linux_capabilities_with_portals(
            is_wayland,
            has_wayland_display,
            has_x11_bridge,
            has_xtest,
            secret_ready,
            portal_shortcuts,
            portal_remote_desktop,
        )
    }

    fn local_utc_offset_seconds(&self) -> i32 {
        query_unix_utc_offset_seconds()
    }

    fn trim_process_working_set(&self) {
        #[cfg(target_os = "linux")]
        crate::ffi::libc_ext::trim_glibc_working_set();
    }

    fn trim_allocator_caches(&self) {
        #[cfg(target_os = "linux")]
        crate::ffi::libc_ext::trim_allocator_only();
    }

    fn atomic_swap_directories(&self, a: &Path, b: &Path) -> io::Result<()> {
        if !a.exists() || !b.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "both directories must exist before atomic swap",
            ));
        }
        if !a.is_dir() || !b.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "atomic_swap_directories requires both paths to be directories",
            ));
        }
        if a == b {
            return Ok(());
        }

        #[cfg(target_os = "linux")]
        if crate::ffi::libc_ext::try_renameat2_exchange(a, b)? {
            return Ok(());
        }

        swap_directories_with_rollback(a, b)
    }

    fn show_native_confirm_dialog(
        &self,
        title: &str,
        message: &str,
        confirm_label: &str,
    ) -> io::Result<bool> {
        #[cfg(target_os = "linux")]
        {
            linux_imp::show_confirm_via_desktop_tools(title, message, confirm_label)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (title, message, confirm_label);
            Ok(false)
        }
    }

    fn open_external_url(&self, url: &str) -> Result<(), PlatformError> {
        let valid = validate_external_http_url(url)?;
        #[cfg(target_os = "linux")]
        {
            linux_imp::open_url_on_linux(valid)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = valid;
            Err(PlatformError::Unsupported(
                "Linux xdg-open browser launcher is unavailable on non-Linux target".to_owned(),
            ))
        }
    }

    fn reveal_file_in_os(&self, raw_path: &str) -> Result<(), PlatformError> {
        let valid = validate_reveal_path(raw_path)?;
        #[cfg(target_os = "linux")]
        {
            linux_imp::reveal_path_on_linux(valid)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = valid;
            Err(PlatformError::Unsupported(
                "Linux file manager reveal is unavailable on non-Linux target".to_owned(),
            ))
        }
    }

    fn play_sound_cue(&self, cue: SoundCue) {
        #[cfg(target_os = "linux")]
        {
            linux_imp::play_sound_cue_on_linux(cue);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = cue;
        }
    }

    fn native_ocr_provider(&self) -> Arc<dyn OcrProvider> {
        Arc::new(LinuxTesseractOcrProvider::new())
    }

    fn ui_worker_launch_env_overrides(&self) -> Vec<(String, String)> {
        #[cfg(target_os = "linux")]
        {
            crate::ffi::gpu_affinity::detect_linux_ui_worker_gpu_env_overrides()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Vec::new()
        }
    }

    fn default_text_editor_command(&self, file_path: &Path) -> (String, Vec<String>) {
        cbx_platform_shared::resolve_linux_default_editor_command(file_path, |k| {
            std::env::var(k).ok()
        })
    }
}

#[cfg(test)]
mod tests {
    use cbx_model::{
        CapabilityBlockReason, CapabilityDegradeReason, CapabilityState, DisplaySession,
    };

    use super::*;

    #[test]
    fn capability_classifier_covers_x11_xwayland_pure_wayland_and_fail_closed_secrets() {
        let x11_ready = classify_linux_capabilities(false, false, true, true, true);
        assert_eq!(x11_ready.session, DisplaySession::LinuxX11);
        assert!(x11_ready.auto_paste);
        assert!(x11_ready.global_hotkey_supported);
        assert!(x11_ready.native_drag_out);
        assert_eq!(x11_ready.secret_store_policy, SecretStorePolicy::OsKeyring);

        let x11_no_xtest_or_keyring = classify_linux_capabilities(false, false, true, false, false);
        assert_eq!(x11_no_xtest_or_keyring.session, DisplaySession::LinuxX11);
        assert!(!x11_no_xtest_or_keyring.auto_paste);
        assert_eq!(
            x11_no_xtest_or_keyring.secret_store_policy,
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration
        );

        let xwayland = classify_linux_capabilities(true, true, true, true, true);
        assert_eq!(xwayland.session, DisplaySession::LinuxWaylandWithXWayland);
        assert_eq!(
            xwayland.clipboard_watch_mode,
            ClipboardWatchMode::WaylandDataControlEventStream
        );
        assert!(!xwayland.auto_paste);
        assert!(!xwayland.native_drag_out);
        assert_eq!(
            xwayland.native_drag_state(),
            CapabilityState::Unsupported {
                reason: CapabilityBlockReason::WaylandDragProtocolUnavailable,
            }
        );

        let pure_wayland = classify_linux_capabilities(true, true, false, false, false);
        assert_eq!(pure_wayland.session, DisplaySession::LinuxWaylandPure);
        assert!(!pure_wayland.native_drag_out);
        assert!(!pure_wayland.absolute_screen_coords);
        assert_eq!(
            pure_wayland.secret_store_policy,
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration
        );
        assert_eq!(
            pure_wayland.global_hotkey_state(),
            CapabilityState::Unsupported {
                reason: CapabilityBlockReason::WaylandGlobalHotkeyRestricted,
            }
        );
        assert!(pure_wayland.requires_wayland_toggle_binding());

        let wayland_with_portal =
            classify_linux_capabilities_with_portal(true, true, false, false, true, true);
        assert!(wayland_with_portal.portal_global_shortcuts);
        assert_eq!(
            wayland_with_portal.global_hotkey_state(),
            CapabilityState::Degraded {
                reason: CapabilityDegradeReason::RequiresPortalPermission,
            }
        );
        assert!(!wayland_with_portal.requires_wayland_toggle_binding());

        let wayland_with_eis =
            classify_linux_capabilities_with_portals(true, true, false, false, true, true, true);
        assert!(wayland_with_eis.auto_paste);
        assert!(wayland_with_eis.auto_paste_requires_portal);
        assert_eq!(
            wayland_with_eis.auto_paste_state(),
            CapabilityState::Degraded {
                reason: CapabilityDegradeReason::RequiresPortalPermission,
            }
        );
        assert!(!is_portal_remote_desktop_supported(None));
        assert!(!is_portal_remote_desktop_supported(Some(1)));
        assert!(is_portal_remote_desktop_supported(Some(2)));
    }

    #[test]
    fn dbus_session_and_secret_service_unlock_probes_are_fail_closed() {
        let valid_bus = Path::new("/run/user/1000/bus");
        assert!(has_dbus_session_bus_with(
            Some("unix:path=/run/user/1000/bus,guid=1234"),
            None,
            |p| p == valid_bus
        ));
        assert!(!has_dbus_session_bus_with(
            Some("unix:path=/run/user/1000/missing"),
            Some("/run/user/1000"),
            |p| p == valid_bus
        ));
        assert!(has_dbus_session_bus_with(
            Some("unix:abstract=/tmp/dbus-abc"),
            None,
            |_| false
        ));
        assert!(has_dbus_session_bus_with(
            Some("unix:runtime=yes"),
            Some("/run/user/1000"),
            |p| p == valid_bus
        ));

        assert!(is_secret_collection_unlocked(Some(false)));
        assert!(!is_secret_collection_unlocked(Some(true)));
        assert!(!is_secret_collection_unlocked(None));

        assert!(is_portal_global_shortcuts_supported(Some(1)));
        assert!(is_portal_global_shortcuts_supported(Some(2)));
        assert!(!is_portal_global_shortcuts_supported(Some(0)));
        assert!(!is_portal_global_shortcuts_supported(None));

        assert!(parse_secret_collection_unlocked_reply(
            true,
            "method return time=1.0 sender=:1.12 -> dest=:1.99 reply_serial=2\n   variant       boolean false\n"
        ));
        assert!(!parse_secret_collection_unlocked_reply(
            true,
            "   variant       boolean true\n"
        ));
        assert!(!parse_secret_collection_unlocked_reply(
            false,
            "   variant       boolean false\n"
        ));
        assert!(!parse_secret_collection_unlocked_reply(true, ""));
        assert!(parse_portal_global_shortcuts_version_reply(
            true,
            "   variant       uint32 1\n"
        ));
        assert!(!parse_portal_global_shortcuts_version_reply(
            true,
            "   variant       uint32 0\n"
        ));
        assert!(!parse_portal_global_shortcuts_version_reply(
            false,
            "   variant       uint32 2\n"
        ));
    }

    #[test]
    fn url_reveal_validation_and_dbus_file_uri_encoding_reject_unsafe_inputs() {
        let backend = LinuxSystemBackend::new();
        assert!(backend.open_external_url("javascript:alert(1)").is_err());
        assert!(backend.open_external_url("file:///etc/passwd").is_err());
        assert!(backend.reveal_file_in_os("   ").is_err());
        assert!(!backend.native_ocr_provider().is_available());

        assert_eq!(
            encode_dbus_file_uri(Path::new("/home/alice/My Photos/a,b 1.png")),
            Some("file:///home/alice/My%20Photos/a%2Cb%201.png".to_owned())
        );
        assert_eq!(
            encode_dbus_file_uri(Path::new(r"/tmp/a\b")),
            Some("file:///tmp/a%5Cb".to_owned())
        );
    }

    #[test]
    fn property_linux_capability_classifier_matches_backend_routing_invariant() {
        for mask in 0u8..128 {
            let is_wayland = (mask & 1) != 0;
            let has_wayland_display = (mask & 2) != 0;
            let has_x11_bridge = (mask & 4) != 0;
            let has_xtest = (mask & 8) != 0;
            let secret_ready = (mask & 16) != 0;
            let portal_shortcuts = (mask & 32) != 0;
            let portal_remote_desktop = (mask & 64) != 0;

            let expected_wayland =
                should_use_linux_wayland_backends(has_wayland_display, has_x11_bridge, is_wayland);
            let caps = classify_linux_capabilities_with_portals(
                is_wayland,
                has_wayland_display,
                has_x11_bridge,
                has_xtest,
                secret_ready,
                portal_shortcuts,
                portal_remote_desktop,
            );

            assert_eq!(
                caps.session.is_wayland(),
                expected_wayland,
                "capability session diverged from backend routing for mask={mask:#09b}"
            );
            if expected_wayland {
                assert_eq!(
                    caps.confidential_marker_probe,
                    caps.clipboard_watch_mode.is_available(),
                    "Wayland confidential probe must match data-control watch availability"
                );
                assert_eq!(caps.portal_global_shortcuts, portal_shortcuts);
                assert_eq!(caps.auto_paste, portal_remote_desktop);
                assert!(
                    !caps.native_drag_out,
                    "native Wayland backend routing uses LinuxWaylandDragBackend (Unsupported) and must not advertise native_drag_out"
                );
                assert_eq!(
                    caps.native_drag_state(),
                    CapabilityState::Unsupported {
                        reason: CapabilityBlockReason::WaylandDragProtocolUnavailable,
                    }
                );
            } else {
                assert_eq!(caps.session, DisplaySession::LinuxX11);
                assert_eq!(caps.auto_paste, has_x11_bridge && has_xtest);
                assert_eq!(caps.global_hotkey_supported, has_x11_bridge);
                assert_eq!(caps.foreground_window_capture, has_x11_bridge);
                assert_eq!(caps.confidential_marker_probe, has_x11_bridge);
                assert_eq!(caps.native_drag_out, has_x11_bridge);
            }
        }
    }

    #[test]
    fn counterexample_xwayland_forced_launch_aligns_capabilities_with_x11_backends() {
        // Explicit XWayland-forced launch: `XDG_SESSION_TYPE=wayland`, `WAYLAND_DISPLAY=""`,
        // `DISPLAY=":0"`. `PlatformBundle` wires X11 backends, so capabilities must match X11
        // instead of reporting socketless Wayland with `ClipboardWatchMode::Unavailable`.
        let forced_xwayland =
            classify_linux_capabilities_with_portals(true, false, true, true, true, false, false);
        assert_eq!(forced_xwayland.session, DisplaySession::LinuxX11);
        assert_eq!(
            forced_xwayland.clipboard_watch_mode,
            ClipboardWatchMode::EventDriven
        );
        assert!(forced_xwayland.auto_paste);
        assert!(forced_xwayland.global_hotkey_supported);
        assert!(forced_xwayland.foreground_window_capture);
        assert!(forced_xwayland.native_drag_out);
        assert!(forced_xwayland.confidential_marker_probe);
    }

    #[test]
    fn counterexample_zenity_disables_pango_markup_and_xdg_open_guards_leading_dash() {
        let args = build_zenity_confirm_args(
            "ClipboardX & Storage",
            "Migrate <data> from /tmp/a&b?",
            "Continue",
        );
        assert!(args.iter().any(|arg| arg == "--question"));
        assert!(
            args.iter().any(|arg| arg == "--no-markup"),
            "zenity must pass --no-markup so literal <, >, and & are not parsed as Pango XML"
        );
        assert!(
            args.iter()
                .any(|arg| arg == "--text=Migrate <data> from /tmp/a&b?")
        );

        assert_eq!(
            build_xdg_open_path_arg(Path::new("-logs")),
            OsString::from("./-logs")
        );
        assert_eq!(build_xdg_open_path_arg(Path::new("")), OsString::from("."));
        assert_eq!(
            build_xdg_open_path_arg(Path::new("/var/log/-clipboardx")),
            OsString::from("/var/log/-clipboardx")
        );
    }

    #[test]
    fn counterexample_kdialog_binds_option_values_inline_against_leading_hyphens() {
        let args = build_kdialog_confirm_args("-ClipboardX", "--reset all data?", "-Continue");
        assert_eq!(
            args,
            vec![
                "--title=-ClipboardX".to_owned(),
                "--yes-label=-Continue".to_owned(),
                "--yesno=--reset all data?".to_owned(),
            ]
        );
        assert!(
            args.iter()
                .all(|arg| arg.contains('=') && !arg.ends_with("--title")),
            "kdialog must bind every text payload with `--opt=val` instead of bare positional args"
        );
    }

    #[test]
    fn property_zenity_and_xdg_open_args_preserve_literal_payloads_safely() {
        const TEXTS: &[&str] = &[
            "plain text",
            "A & B < C > D",
            "<span color=\"red\">literal</span>",
            "-leading-dash-title",
            "--version",
            "中文路径 /home/用户/a&b",
        ];
        for text in TEXTS {
            let args = build_zenity_confirm_args(text, text, text);
            assert_eq!(args[0], "--question");
            assert_eq!(args[1], "--no-markup");
            assert_eq!(args[2], format!("--title={text}"));
            assert_eq!(args[3], format!("--text={text}"));
            assert_eq!(args[4], format!("--ok-label={text}"));

            let kdialog_args = build_kdialog_confirm_args(text, text, text);
            assert_eq!(kdialog_args.len(), 3);
            assert_eq!(kdialog_args[0], format!("--title={text}"));
            assert_eq!(kdialog_args[1], format!("--yes-label={text}"));
            assert_eq!(kdialog_args[2], format!("--yesno={text}"));

            let path_arg = build_xdg_open_path_arg(Path::new(text));
            assert!(
                !path_arg.to_string_lossy().starts_with('-'),
                "xdg-open arg retained leading dash for {text:?}"
            );
        }
    }

    #[test]
    fn property_tesseract_language_hint_mapping_and_unavailable_degradation() {
        assert_eq!(map_lang_hint_to_tesseract_langs(None), None);
        assert_eq!(map_lang_hint_to_tesseract_langs(Some("")), None);
        assert_eq!(map_lang_hint_to_tesseract_langs(Some("auto")), None);
        assert_eq!(
            map_lang_hint_to_tesseract_langs(Some("zh,en")),
            Some("chi_sim+eng")
        );
        assert_eq!(
            map_lang_hint_to_tesseract_langs(Some("zh-Hans")),
            Some("chi_sim")
        );
        assert_eq!(map_lang_hint_to_tesseract_langs(Some("en-US")), Some("eng"));

        assert_eq!(find_tesseract_in_path_var(None), None);
        let provider = LinuxTesseractOcrProvider::new();
        assert_eq!(provider.id(), "native.linux.tesseract");
        assert_eq!(provider.display_name(), "Linux Tesseract OCR");
        assert!(provider.recognize_png(&[], None).is_err());
    }
}
