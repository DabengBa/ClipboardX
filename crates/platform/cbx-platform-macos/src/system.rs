//! macOS system capabilities, fail-closed code-signing `TeamIdentifier` credential policy probe,
//! Carbon Secure Event Input detection, Darwin `renamex_np(RENAME_SWAP)` atomic directory swap
//! with rollback fallback, native confirm dialogs, Finder/browser shell integration, and
//! built-in macOS Vision OCR (`SystemBackend`).

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use cbx_model::{
    ClipboardAccessPermission, OcrError, OcrOutput, OcrProvider, PlatformCapabilities,
    PlatformError, SecretStorePolicy, SoundCue,
};
#[cfg(target_os = "macos")]
use cbx_platform_shared::spawn_detached_shell_command;
use cbx_platform_shared::{
    SystemBackend, normalize_unix_shell_path_arg, query_unix_utc_offset_seconds,
    swap_directories_with_rollback, validate_external_http_url, validate_reveal_path,
};

#[cfg(target_os = "macos")]
use crate::ffi::{appkit, ax_cg, memory, vision_sec};

/// Darwin `<dlfcn.h>` `RTLD_DEFAULT` sentinel address (`(void *)-2`), distinct from Linux `NULL`.
pub const DARWIN_RTLD_DEFAULT_ADDR: isize = -2;

/// Scope selecting which macOS memory reclamation pass to plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MacosMemoryTrimScope {
    /// Background worker or light standby allocator reclamation.
    AllocatorCaches,
    /// Full standby or post-window-teardown process footprint reclamation.
    WorkingSet,
}

/// Pure plan describing the dual-allocator macOS reclamation actions executed by
/// [`MacosSystemBackend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacosMemoryTrimPlan {
    pub rtld_default_addr: isize,
    pub invoke_mimalloc_collect_force: bool,
    pub invoke_malloc_zone_pressure_relief_all_zones: bool,
    pub pressure_relief_goal_bytes: usize,
}

/// Builds the macOS memory reclamation plan for `scope`.
///
/// Both scopes force-collect `mimalloc` v3 (issuing Darwin `MADV_FREE_REUSABLE` for immediate
/// XNU `phys_footprint` accounting) and call `malloc_zone_pressure_relief(NULL, 0)` across all
/// Apple `libsystem_malloc` zones used by AppKit, CoreGraphics, CoreText, ImageIO, Metal, and
/// SQLite.
pub const fn plan_macos_memory_trim(scope: MacosMemoryTrimScope) -> MacosMemoryTrimPlan {
    match scope {
        MacosMemoryTrimScope::AllocatorCaches | MacosMemoryTrimScope::WorkingSet => {
            MacosMemoryTrimPlan {
                rtld_default_addr: DARWIN_RTLD_DEFAULT_ADDR,
                invoke_mimalloc_collect_force: true,
                invoke_malloc_zone_pressure_relief_all_zones: true,
                pressure_relief_goal_bytes: 0,
            }
        }
    }
}

/// Apple AppKit `NSPasteboardAccessBehaviorDefault` (`0`).
pub const NS_PASTEBOARD_ACCESS_BEHAVIOR_DEFAULT: isize = 0;
/// Apple AppKit `NSPasteboardAccessBehaviorAsk` (`1`).
pub const NS_PASTEBOARD_ACCESS_BEHAVIOR_ASK: isize = 1;
/// Apple AppKit `NSPasteboardAccessBehaviorAlwaysAllow` (`2`).
pub const NS_PASTEBOARD_ACCESS_BEHAVIOR_ALWAYS_ALLOW: isize = 2;
/// Apple AppKit `NSPasteboardAccessBehaviorAlwaysDeny` (`3`).
pub const NS_PASTEBOARD_ACCESS_BEHAVIOR_ALWAYS_DENY: isize = 3;

/// Darwin `renamex_np` flag (`RENAME_SWAP`) performing an atomic kernel-level directory swap.
pub const DARWIN_RENAME_SWAP: u32 = 0x0000_0002;

const DARWIN_EXDEV: i32 = 18;
const DARWIN_EINVAL: i32 = 22;
const DARWIN_ENOTSUP: i32 = 45;
const DARWIN_ENOSYS: i32 = 78;

const SWIFT_OCR_TIMEOUT: Duration = Duration::from_secs(20);
const SWIFT_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

static TEMP_VISION_SEQ: AtomicU64 = AtomicU64::new(1);
static SWIFT_TOOLCHAIN_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

const VISION_SWIFT_SCRIPT: &str = r#"
import Foundation
import Vision
import AppKit

guard CommandLine.arguments.count > 1 else { exit(2) }
let path = CommandLine.arguments[1]
let langArg = CommandLine.arguments.count > 2 ? CommandLine.arguments[2] : ""
guard let img = NSImage(contentsOfFile: path),
      let tiff = img.tiffRepresentation,
      let rep = NSBitmapImageRep(data: tiff),
      let cgImg = rep.cgImage else { exit(3) }

let request = VNRecognizeTextRequest()
request.recognitionLevel = .accurate
request.usesLanguageCorrection = true
if langArg == "auto" {
    if #available(macOS 13.0, *) {
        request.automaticallyDetectsLanguage = true
    } else {
        request.recognitionLanguages = ["zh-Hans", "zh-Hant", "en-US"]
    }
} else if !langArg.isEmpty {
    let langs = langArg.split(separator: ",").map { String($0) }.filter { !$0.isEmpty }
    if !langs.isEmpty {
        request.recognitionLanguages = langs
    }
} else {
    request.recognitionLanguages = ["zh-Hans", "zh-Hant", "en-US"]
}

let handler = VNImageRequestHandler(cgImage: cgImg, options: [:])
try handler.perform([request])
let lines = (request.results ?? []).compactMap { $0.topCandidates(1).first?.string }
print(lines.joined(separator: "\n"))
"#;

/// Maps a canonical ClipboardX OCR language hint to the Apple Vision Swift script language argument.
pub fn build_macos_vision_lang_arg(lang_hint: Option<&str>) -> &'static str {
    let Some(hint) = lang_hint.map(str::trim).filter(|s| !s.is_empty()) else {
        return "auto";
    };
    let lower = hint.to_ascii_lowercase();
    if lower == "auto" {
        return "auto";
    }
    let has_zh = lower.contains("zh");
    let has_en = lower.contains("en");
    match (has_zh, has_en) {
        (true, true) => "zh-Hans,zh-Hant,en-US",
        (true, false) => "zh-Hans,zh-Hant",
        (false, true) => "en-US",
        (false, false) => "auto",
    }
}

/// Classifies the macOS secret-store policy from the binary's `TeamIdentifier` (fail-closed).
///
/// Only official Developer ID signed builds with a non-empty `TeamIdentifier` receive
/// [`SecretStorePolicy::OsKeyring`]. Ad-hoc or unsigned builds fall back to
/// [`SecretStorePolicy::LocalProtectedFileWithKeyringMigration`] so `cdhash` changes across
/// releases never trigger repeated macOS Keychain authorization dialogs.
pub fn classify_macos_secret_store_policy(team_identifier: Option<&str>) -> SecretStorePolicy {
    match team_identifier.map(str::trim) {
        Some(id) if !id.is_empty() => SecretStorePolicy::OsKeyring,
        _ => SecretStorePolicy::LocalProtectedFileWithKeyringMigration,
    }
}

/// Maps an optional macOS 15.4+ / Tahoe `NSPasteboardAccessBehavior` raw integer into
/// [`ClipboardAccessPermission`].
///
/// Only explicit `Ask` (`1`) maps to [`ClipboardAccessPermission::PromptOnBackgroundRead`] and
/// `AlwaysDeny` (`3`) maps to [`ClipboardAccessPermission::Denied`]; `Default` (`0`),
/// `AlwaysAllow` (`2`), and pre-15.4 runtimes lacking the selector (`None`) map to
/// [`ClipboardAccessPermission::Granted`] to avoid false degradation warnings.
pub const fn classify_macos_pasteboard_access_behavior(
    raw: Option<isize>,
) -> ClipboardAccessPermission {
    match raw {
        Some(NS_PASTEBOARD_ACCESS_BEHAVIOR_ASK) => {
            ClipboardAccessPermission::PromptOnBackgroundRead
        }
        Some(NS_PASTEBOARD_ACCESS_BEHAVIOR_ALWAYS_DENY) => ClipboardAccessPermission::Denied,
        None
        | Some(NS_PASTEBOARD_ACCESS_BEHAVIOR_DEFAULT)
        | Some(NS_PASTEBOARD_ACCESS_BEHAVIOR_ALWAYS_ALLOW)
        | Some(_) => ClipboardAccessPermission::Granted,
    }
}

/// Returns `true` when a `renamex_np(RENAME_SWAP)` failure errno indicates that the underlying
/// volume or filesystem does not support single-syscall swap and should fall back to
/// [`swap_directories_with_rollback`].
pub const fn should_fallback_from_renamex_np(raw_errno: Option<i32>) -> bool {
    matches!(
        raw_errno,
        Some(DARWIN_EXDEV | DARWIN_EINVAL | DARWIN_ENOTSUP | DARWIN_ENOSYS)
    )
}

#[cfg(target_os = "macos")]
fn detect_macos_secret_store_policy() -> SecretStorePolicy {
    static POLICY: OnceLock<SecretStorePolicy> = OnceLock::new();
    *POLICY.get_or_init(|| {
        let team_id = vision_sec::query_process_team_identifier();
        let policy = classify_macos_secret_store_policy(team_id.as_deref());
        tracing::debug!(
            has_team_identifier = team_id.is_some(),
            ?policy,
            "resolved macOS secret store policy from code signing identity"
        );
        policy
    })
}

/// Builds `/usr/bin/open` arguments for revealing a file (`-R`) or opening a directory in Finder,
/// prefixing relative leading-`-` paths with `./` so `/usr/bin/open` never parses them as options.
pub fn build_macos_open_path_args(path: &Path, reveal_in_finder: bool) -> Vec<OsString> {
    let safe_path = normalize_unix_shell_path_arg(path);
    if reveal_in_finder {
        vec![OsString::from("-R"), safe_path]
    } else {
        vec![safe_path]
    }
}

#[cfg(target_os = "macos")]
fn open_directory_in_finder(dir: &Path) -> Result<(), PlatformError> {
    let mut cmd = Command::new("/usr/bin/open");
    cmd.args(build_macos_open_path_args(dir, false));
    spawn_detached_shell_command(&mut cmd)
        .map_err(|err| PlatformError::Unsupported(format!("open directory failed: {err}")))?;
    Ok(())
}

/// Native macOS OCR provider invoking the system Vision framework via verified Xcode or
/// Command Line Tools `swift`.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacosNativeOcrProvider;

impl MacosNativeOcrProvider {
    pub const fn new() -> Self {
        Self
    }
}

fn parse_existing_toolchain_path(stdout: &[u8], expect_dir: bool) -> Option<PathBuf> {
    let raw = String::from_utf8_lossy(stdout);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    let valid = if expect_dir {
        path.is_dir()
    } else {
        path.is_file()
    };
    valid.then_some(path)
}

fn probe_swift_toolchain_path() -> Option<PathBuf> {
    let dev_dir_out = Command::new("/usr/bin/xcode-select")
        .arg("-p")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !dev_dir_out.status.success() {
        return None;
    }
    parse_existing_toolchain_path(&dev_dir_out.stdout, true)?;

    let swift_out = Command::new("/usr/bin/xcrun")
        .args(["--find", "swift"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !swift_out.status.success() {
        return None;
    }
    parse_existing_toolchain_path(&swift_out.stdout, false)
}

fn resolved_swift_path() -> Option<&'static Path> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    SWIFT_TOOLCHAIN_PATH
        .get_or_init(probe_swift_toolchain_path)
        .as_deref()
}

struct TempVisionPngGuard {
    path: PathBuf,
}

impl TempVisionPngGuard {
    fn write_bytes(bytes: &[u8]) -> Result<Self, OcrError> {
        let seq = TEMP_VISION_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "clipboardx_vision_{}_{seq}.png",
            std::process::id()
        ));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&path)
            .map_err(|err| OcrError::Inference(format!("create temp PNG failed: {err}")))?;
        if let Err(err) = file.write_all(bytes) {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(OcrError::Inference(format!("write temp PNG failed: {err}")));
        }
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempVisionPngGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn spawn_pipe_collector<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut reader) = pipe {
            let _ = reader.read_to_end(&mut buf);
        }
        buf
    })
}

fn run_command_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<Output, OcrError> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| OcrError::Unavailable(format!("spawn swift Vision OCR failed: {err}")))?;

    let stdout_handle = spawn_pipe_collector(child.stdout.take());
    let stderr_handle = spawn_pipe_collector(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(OcrError::Inference("macOS Vision OCR timed out".to_owned()));
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(remaining.min(SWIFT_WAIT_POLL_INTERVAL));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(OcrError::Inference(format!(
                    "wait for swift Vision OCR failed: {err}"
                )));
            }
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

impl OcrProvider for MacosNativeOcrProvider {
    fn id(&self) -> &str {
        "native.macos.vision"
    }

    fn display_name(&self) -> &str {
        "macOS Vision OCR"
    }

    fn is_available(&self) -> bool {
        resolved_swift_path().is_some()
    }

    fn recognize_png(
        &self,
        png_bytes: &[u8],
        lang_hint: Option<&str>,
    ) -> Result<OcrOutput, OcrError> {
        if png_bytes.is_empty() {
            return Err(OcrError::Inference("empty image buffer".to_owned()));
        }
        let Some(swift_path) = resolved_swift_path() else {
            return Err(OcrError::Unavailable(
                "macOS Command Line Tools swift toolchain is not installed".to_owned(),
            ));
        };

        let temp_png = TempVisionPngGuard::write_bytes(png_bytes)?;
        let mut cmd = Command::new(swift_path);
        cmd.args(["-e", VISION_SWIFT_SCRIPT])
            .arg(temp_png.path())
            .arg(build_macos_vision_lang_arg(lang_hint));

        let output = run_command_with_timeout(&mut cmd, SWIFT_OCR_TIMEOUT)?;
        if !output.status.success() {
            let err_msg = String::from_utf8_lossy(&output.stderr);
            return Err(OcrError::Inference(format!(
                "Vision OCR exited with error: {}",
                err_msg.trim()
            )));
        }

        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok(OcrOutput {
            full_text: text,
            provider_id: self.id().to_owned(),
        })
    }
}

/// macOS system capability, security, shell, and native Vision OCR backend ([`SystemBackend`]).
#[derive(Debug, Default, Clone, Copy)]
pub struct MacosSystemBackend;

impl MacosSystemBackend {
    pub const fn new() -> Self {
        Self
    }
}

impl SystemBackend for MacosSystemBackend {
    fn detect_capabilities(&self) -> PlatformCapabilities {
        #[cfg(target_os = "macos")]
        {
            let access_perm = classify_macos_pasteboard_access_behavior(
                appkit::query_general_pasteboard_access_behavior(),
            );
            PlatformCapabilities::macos_cocoa(ax_cg::is_accessibility_trusted())
                .with_secret_store_policy(detect_macos_secret_store_policy())
                .with_clipboard_access_permission(access_perm)
        }
        #[cfg(not(target_os = "macos"))]
        {
            tracing::debug!("probing macOS capabilities stub on non-macOS host");
            PlatformCapabilities::macos_cocoa(false)
        }
    }

    fn is_secure_event_input_enabled(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            vision_sec::is_secure_event_input_active()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn local_utc_offset_seconds(&self) -> i32 {
        query_unix_utc_offset_seconds()
    }

    fn trim_process_working_set(&self) {
        #[cfg(target_os = "macos")]
        {
            let _ = plan_macos_memory_trim(MacosMemoryTrimScope::WorkingSet);
            memory::trim_process_working_set();
        }
    }

    fn trim_allocator_caches(&self) {
        #[cfg(target_os = "macos")]
        {
            let _ = plan_macos_memory_trim(MacosMemoryTrimScope::AllocatorCaches);
            memory::trim_allocator_caches();
        }
    }

    fn atomic_swap_directories(&self, a: &Path, b: &Path) -> io::Result<()> {
        if a == b {
            return Ok(());
        }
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
        #[cfg(target_os = "macos")]
        {
            match vision_sec::try_darwin_renamex_swap(a, b, DARWIN_RENAME_SWAP) {
                Ok(()) => Ok(()),
                Err(err) if should_fallback_from_renamex_np(err.raw_os_error()) => {
                    tracing::debug!(
                        errno = ?err.raw_os_error(),
                        "renamex_np(RENAME_SWAP) unsupported on volume; falling back to three-way rollback swap"
                    );
                    swap_directories_with_rollback(a, b)
                }
                Err(err) => Err(err),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            swap_directories_with_rollback(a, b)
        }
    }

    fn show_native_confirm_dialog(
        &self,
        title: &str,
        message: &str,
        confirm_label: &str,
    ) -> io::Result<bool> {
        #[cfg(target_os = "macos")]
        {
            vision_sec::show_confirm_dialog(title, message, confirm_label)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (title, message, confirm_label);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "macOS confirm dialog requires macOS",
            ))
        }
    }

    fn open_external_url(&self, url: &str) -> Result<(), PlatformError> {
        let safe_url = validate_external_http_url(url)?;
        #[cfg(target_os = "macos")]
        {
            let mut cmd = Command::new("/usr/bin/open");
            cmd.arg(safe_url);
            spawn_detached_shell_command(&mut cmd)
                .map_err(|err| PlatformError::Unsupported(format!("open browser failed: {err}")))?;
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = safe_url;
            Err(PlatformError::Unsupported(
                "macOS open_external_url requires macOS".to_owned(),
            ))
        }
    }

    fn reveal_file_in_os(&self, raw_path: &str) -> Result<(), PlatformError> {
        let trimmed = validate_reveal_path(raw_path)?;
        #[cfg(target_os = "macos")]
        {
            if cbx_model::is_network_unc_path(trimmed) || trimmed.starts_with("/Volumes/") {
                let mut cmd = Command::new("/usr/bin/open");
                cmd.args(build_macos_open_path_args(Path::new(trimmed), true));
                spawn_detached_shell_command(&mut cmd).map_err(|err| {
                    PlatformError::Unsupported(format!("reveal volume file failed: {err}"))
                })?;
                return Ok(());
            }
            let target = Path::new(trimmed);
            if !target.exists() {
                if let Some(parent) = target.parent().filter(|p| p.exists()) {
                    return open_directory_in_finder(parent);
                }
                return Err(PlatformError::Unsupported(
                    "target file or directory does not exist".to_owned(),
                ));
            }
            if target.is_dir() {
                return open_directory_in_finder(target);
            }
            let mut cmd = Command::new("/usr/bin/open");
            cmd.args(build_macos_open_path_args(target, true));
            spawn_detached_shell_command(&mut cmd)
                .map_err(|err| PlatformError::Unsupported(format!("reveal file failed: {err}")))?;
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = trimmed;
            Err(PlatformError::Unsupported(
                "macOS reveal_file_in_os requires macOS".to_owned(),
            ))
        }
    }

    fn native_ocr_provider(&self) -> Arc<dyn OcrProvider> {
        Arc::new(MacosNativeOcrProvider::new())
    }

    fn play_sound_cue(&self, cue: SoundCue) {
        #[cfg(target_os = "macos")]
        {
            appkit::play_sound_cue_appkit(cue);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = cue;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fail_closed_team_identifier_policy_disables_keychain_on_adhoc_builds() {
        assert_eq!(
            classify_macos_secret_store_policy(Some("ABCDE12345")),
            SecretStorePolicy::OsKeyring
        );
        assert_eq!(
            classify_macos_secret_store_policy(Some("  TEAM99  ")),
            SecretStorePolicy::OsKeyring
        );
        assert_eq!(
            classify_macos_secret_store_policy(Some("")),
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration
        );
        assert_eq!(
            classify_macos_secret_store_policy(Some("   ")),
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration
        );
        assert_eq!(
            classify_macos_secret_store_policy(None),
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration
        );

        let adhoc_caps = PlatformCapabilities::macos_cocoa(true)
            .with_secret_store_policy(classify_macos_secret_store_policy(None));
        assert!(!adhoc_caps.supports_trusted_vault_keyring());

        let signed_caps = PlatformCapabilities::macos_cocoa(true)
            .with_secret_store_policy(classify_macos_secret_store_policy(Some("TEAM42")));
        assert!(signed_caps.supports_trusted_vault_keyring());
    }

    #[test]
    fn pasteboard_access_behavior_classifier_maps_all_apple_enum_variants_and_none() {
        use cbx_model::{CapabilityBlockReason, CapabilityDegradeReason, CapabilityState};

        assert_eq!(
            classify_macos_pasteboard_access_behavior(None),
            ClipboardAccessPermission::Granted
        );
        assert_eq!(
            classify_macos_pasteboard_access_behavior(Some(NS_PASTEBOARD_ACCESS_BEHAVIOR_DEFAULT)),
            ClipboardAccessPermission::Granted
        );
        assert_eq!(
            classify_macos_pasteboard_access_behavior(Some(NS_PASTEBOARD_ACCESS_BEHAVIOR_ASK)),
            ClipboardAccessPermission::PromptOnBackgroundRead
        );
        assert_eq!(
            classify_macos_pasteboard_access_behavior(Some(
                NS_PASTEBOARD_ACCESS_BEHAVIOR_ALWAYS_ALLOW
            )),
            ClipboardAccessPermission::Granted
        );
        assert_eq!(
            classify_macos_pasteboard_access_behavior(Some(
                NS_PASTEBOARD_ACCESS_BEHAVIOR_ALWAYS_DENY
            )),
            ClipboardAccessPermission::Denied
        );
        assert_eq!(
            classify_macos_pasteboard_access_behavior(Some(99)),
            ClipboardAccessPermission::Granted
        );

        let default_caps = PlatformCapabilities::macos_cocoa(true)
            .with_clipboard_access_permission(classify_macos_pasteboard_access_behavior(Some(0)));
        assert_eq!(
            default_caps.clipboard_watch_state(),
            CapabilityState::Supported
        );

        let ask_caps = PlatformCapabilities::macos_cocoa(true)
            .with_clipboard_access_permission(classify_macos_pasteboard_access_behavior(Some(1)));
        assert_eq!(
            ask_caps.clipboard_watch_state(),
            CapabilityState::Degraded {
                reason: CapabilityDegradeReason::RequiresClipboardAccessPermission,
            }
        );

        let deny_caps = PlatformCapabilities::macos_cocoa(true)
            .with_clipboard_access_permission(classify_macos_pasteboard_access_behavior(Some(3)));
        assert_eq!(
            deny_caps.clipboard_watch_state(),
            CapabilityState::Unsupported {
                reason: CapabilityBlockReason::ClipboardAccessDenied,
            }
        );
    }

    #[test]
    fn renamex_fallback_and_shell_validators_enforce_safety_contracts() {
        assert_eq!(DARWIN_RENAME_SWAP, 0x0000_0002);
        assert!(should_fallback_from_renamex_np(Some(DARWIN_EXDEV)));
        assert!(should_fallback_from_renamex_np(Some(DARWIN_EINVAL)));
        assert!(should_fallback_from_renamex_np(Some(DARWIN_ENOTSUP)));
        assert!(should_fallback_from_renamex_np(Some(DARWIN_ENOSYS)));
        assert!(!should_fallback_from_renamex_np(Some(2)));
        assert!(!should_fallback_from_renamex_np(Some(13)));
        assert!(!should_fallback_from_renamex_np(None));

        let backend = MacosSystemBackend::new();
        assert!(backend.open_external_url("javascript:alert(1)").is_err());
        assert!(backend.open_external_url("file:///etc/passwd").is_err());
        assert!(backend.reveal_file_in_os("   ").is_err());
        assert_eq!(backend.native_ocr_provider().id(), "native.macos.vision");
    }

    #[test]
    fn parse_existing_toolchain_path_validates_kind_and_emptiness() {
        assert_eq!(parse_existing_toolchain_path(b"", true), None);
        assert_eq!(parse_existing_toolchain_path(b"   \n", false), None);
        assert_eq!(
            parse_existing_toolchain_path(b"/nonexistent/clipboardx/path\n", true),
            None
        );

        let temp = std::env::temp_dir();
        let bytes = temp.to_string_lossy().as_bytes().to_vec();
        assert_eq!(parse_existing_toolchain_path(&bytes, true), Some(temp));
    }

    #[test]
    fn temp_vision_png_guard_sets_private_permissions_and_cleans_up() {
        let g1 = TempVisionPngGuard::write_bytes(b"vision-png-1");
        let g2 = TempVisionPngGuard::write_bytes(b"vision-png-2");
        assert!(g1.is_ok());
        assert!(g2.is_ok());
        if let (Ok(g1), Ok(g2)) = (g1, g2) {
            assert_ne!(g1.path(), g2.path());
            let p1 = g1.path().to_path_buf();
            let p2 = g2.path().to_path_buf();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&p1)
                    .ok()
                    .map(|m| m.permissions().mode() & 0o777);
                assert_eq!(mode, Some(0o600));
            }
            drop(g1);
            drop(g2);
            assert!(!p1.exists());
            assert!(!p2.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_command_with_timeout_kills_stalled_subprocess() {
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("30");
        let started = Instant::now();
        let res = run_command_with_timeout(&mut cmd, Duration::from_millis(200));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(matches!(
            res,
            Err(OcrError::Inference(ref msg)) if msg == "macOS Vision OCR timed out"
        ));
    }

    #[test]
    fn counterexample_macos_open_args_escape_leading_dash_relative_paths() {
        assert_eq!(
            build_macos_open_path_args(Path::new("-foo.png"), true),
            vec![OsString::from("-R"), OsString::from("./-foo.png")]
        );
        assert_eq!(
            build_macos_open_path_args(Path::new("-dir"), false),
            vec![OsString::from("./-dir")]
        );
        assert_eq!(
            build_macos_open_path_args(Path::new("/Users/alice/My File.png"), true),
            vec![
                OsString::from("-R"),
                OsString::from("/Users/alice/My File.png")
            ]
        );
    }

    #[test]
    fn property_macos_open_path_arg_never_passes_raw_leading_dash_filename() {
        for reveal in [false, true] {
            for raw in [
                "-f",
                "-a",
                "--args",
                "-screenshot 1.png",
                "/Users/demo/-dash.png",
                "folder/file.txt",
                "",
            ] {
                let args = build_macos_open_path_args(Path::new(raw), reveal);
                let expected_len = if reveal { 2 } else { 1 };
                assert_eq!(args.len(), expected_len);
                let path_arg = args.last().map(|s| s.to_string_lossy()).unwrap_or_default();
                assert!(
                    !path_arg.starts_with('-'),
                    "leading dash path leaked to /usr/bin/open for raw={raw:?}, reveal={reveal}"
                );
            }
        }
    }

    #[test]
    fn counterexample_macos_memory_trim_uses_darwin_rtld_default_minus_two_and_both_allocators() {
        assert_eq!(DARWIN_RTLD_DEFAULT_ADDR, -2);
        assert_ne!(
            DARWIN_RTLD_DEFAULT_ADDR, 0,
            "Linux RTLD_DEFAULT (NULL/0) is invalid on Darwin and breaks dlsym lookups"
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            crate::ffi::memory::DARWIN_RTLD_DEFAULT_ADDR,
            DARWIN_RTLD_DEFAULT_ADDR
        );

        let working_set = plan_macos_memory_trim(MacosMemoryTrimScope::WorkingSet);
        assert_eq!(working_set.rtld_default_addr, -2);
        assert!(working_set.invoke_mimalloc_collect_force);
        assert!(working_set.invoke_malloc_zone_pressure_relief_all_zones);
        assert_eq!(working_set.pressure_relief_goal_bytes, 0);

        // Live invocation must remain safe and idempotent on all platforms.
        let backend = MacosSystemBackend::new();
        backend.trim_allocator_caches();
        backend.trim_process_working_set();
    }

    #[test]
    fn property_macos_memory_trim_plan_always_reclaims_both_mimalloc_and_apple_malloc_zones() {
        for scope in [
            MacosMemoryTrimScope::AllocatorCaches,
            MacosMemoryTrimScope::WorkingSet,
        ] {
            let plan = plan_macos_memory_trim(scope);
            assert_eq!(plan.rtld_default_addr, DARWIN_RTLD_DEFAULT_ADDR);
            assert!(plan.invoke_mimalloc_collect_force);
            assert!(plan.invoke_malloc_zone_pressure_relief_all_zones);
            assert_eq!(plan.pressure_relief_goal_bytes, 0);
        }
    }

    #[test]
    fn property_macos_vision_language_arg_maps_all_strategies() {
        assert_eq!(build_macos_vision_lang_arg(None), "auto");
        assert_eq!(build_macos_vision_lang_arg(Some("")), "auto");
        assert_eq!(build_macos_vision_lang_arg(Some("auto")), "auto");
        assert_eq!(
            build_macos_vision_lang_arg(Some("zh,en")),
            "zh-Hans,zh-Hant,en-US"
        );
        assert_eq!(
            build_macos_vision_lang_arg(Some("zh-Hans")),
            "zh-Hans,zh-Hant"
        );
        assert_eq!(build_macos_vision_lang_arg(Some("en-US")), "en-US");
    }
}
