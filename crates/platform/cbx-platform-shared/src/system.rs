//! Pure-safe platform contract for capability detection, fail-closed credential policy probes,
//! timezone offsets, working-set trimming, atomic directory swaps, native dialogs, external URLs,
//! file reveals, and OS built-in native OCR providers.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cbx_model::{OcrError, OcrOutput, OcrProvider, PlatformCapabilities, PlatformError, SoundCue};

/// Fallback no-op native OCR provider on platforms without built-in OS OCR APIs (e.g. Linux).
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableNativeOcrProvider;

impl OcrProvider for UnavailableNativeOcrProvider {
    fn id(&self) -> &str {
        "native.unavailable"
    }

    fn display_name(&self) -> &str {
        "Native OS OCR Unavailable (Install Plugin)"
    }

    fn is_available(&self) -> bool {
        false
    }

    fn recognize_png(&self, _: &[u8], _: Option<&str>) -> Result<OcrOutput, OcrError> {
        Err(OcrError::Unavailable(
            "no built-in OS OCR on this platform; install an OCR plugin in Settings".to_owned(),
        ))
    }
}

/// System-level capability detection, OS dialogs, shell actions, native OCR, and atomic swaps.
pub trait SystemBackend: Send + Sync {
    /// Probes the live desktop capability matrix for the active OS session.
    fn detect_capabilities(&self) -> PlatformCapabilities;

    /// Returns `true` when OS-level Secure Event Input is currently enabled.
    fn is_secure_event_input_enabled(&self) -> bool {
        false
    }

    /// Returns the local timezone offset relative to UTC in seconds (e.g. `+28800` for `UTC+08:00`).
    fn local_utc_offset_seconds(&self) -> i32;

    /// Hints the OS to trim idle working-set memory pages while ClipboardX is hidden or in standby.
    fn trim_process_working_set(&self);

    /// Releases unused allocator arenas during active background work (e.g. image capture, OCR, or
    /// maintenance) without forcing aggressive standby working-set page-out while a UI window may
    /// still be interactive.
    fn trim_allocator_caches(&self) {
        self.trim_process_working_set();
    }

    /// Atomically exchanges two directories on the same filesystem/volume.
    fn atomic_swap_directories(&self, a: &Path, b: &Path) -> io::Result<()> {
        swap_directories_with_rollback(a, b)
    }

    /// Displays a blocking OS-native confirmation alert and returns `true` if confirmed.
    fn show_native_confirm_dialog(
        &self,
        title: &str,
        message: &str,
        confirm_label: &str,
    ) -> io::Result<bool>;

    /// Opens an `http://` or `https://` URL in the user's default system browser.
    fn open_external_url(&self, url: &str) -> Result<(), PlatformError>;

    /// Reveals or selects a local file/directory in the OS native file manager.
    fn reveal_file_in_os(&self, raw_path: &str) -> Result<(), PlatformError>;

    /// Returns the platform's built-in native OCR provider (WinRT / macOS Vision / unavailable).
    fn native_ocr_provider(&self) -> Arc<dyn OcrProvider> {
        Arc::new(UnavailableNativeOcrProvider)
    }

    /// Applies OS-specific flags to a short-lived background helper child command (e.g. suppressing
    /// transient console windows on Windows).
    fn configure_background_child_command(&self, _cmd: &mut Command) {}

    /// Plays a non-blocking, short feedback sound cue when enabled by user preferences.
    fn play_sound_cue(&self, _cue: SoundCue) {}

    /// Returns optional platform-specific environment overrides applied strictly to ephemeral UI
    /// worker subprocesses (for example, Linux hybrid-GPU Vulkan ICD/device affinity shielding so
    /// suspended discrete GPUs are not woken by Vulkan loader enumeration).
    fn ui_worker_launch_env_overrides(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Resolves the OS default blocking text-editor executable and arguments for `file_path`
    /// when the user has not configured a custom external editor command.
    fn default_text_editor_command(&self, file_path: &Path) -> (String, Vec<String>) {
        (
            "xdg-open".to_owned(),
            vec![file_path.to_string_lossy().into_owned()],
        )
    }
}

/// Splits a user-configured editor command string into executable and argument tokens,
/// supporting single-quoted and double-quoted paths with spaces while preserving Windows
/// path backslashes (`\`).
pub fn parse_editor_command_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }

        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' && chars.peek() == Some(&'"') {
                let _ = chars.next();
                current.push('"');
            } else {
                current.push(ch);
            }
            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            other => {
                current.push(other);
                in_token = true;
            }
        }
    }

    if in_token {
        tokens.push(current);
    }

    tokens
}

fn editor_requires_auto_wait_flag(program: &str, existing_args: &[String]) -> bool {
    let has_wait = existing_args
        .iter()
        .any(|arg| arg == "--wait" || arg == "-w");
    if has_wait {
        return false;
    }
    let exe_name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    matches!(
        exe_name.as_str(),
        "code"
            | "code.exe"
            | "code.cmd"
            | "code-insiders"
            | "code-insiders.exe"
            | "zed"
            | "zed.exe"
            | "subl"
            | "subl.exe"
    )
}

/// Returns `true` when `program` is a detached desktop launcher (such as `xdg-open`) that exits
/// immediately after handing the file off to an external GUI application rather than blocking
/// until the user finishes editing.
pub fn is_async_launcher_editor(program: &str) -> bool {
    let exe_name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    matches!(exe_name.as_str(), "xdg-open" | "gio")
}

/// Writes `bytes` to `path` with owner-only permissions (`0o700` parent directory and `0o600`
/// file mode on Unix) so sensitive temporary editor scratch files are not world-readable.
pub fn write_private_scratch_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    file.write_all(bytes)?;
    file.flush()
}

fn resolve_unquoted_spaced_executable(
    raw_cmd: &str,
    path_exists: impl Fn(&str) -> bool,
) -> Option<(String, String)> {
    let trimmed = raw_cmd.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('"')
        || trimmed.starts_with('\'')
        || !(trimmed.contains('/') || trimmed.contains('\\'))
    {
        return None;
    }
    // Try longest whitespace-delimited prefix first (starting with the entire string) so unquoted
    // paths containing spaces such as `C:\Program Files\Sublime Text\subl.exe -w` resolve intact.
    if path_exists(trimmed) {
        return Some((trimmed.to_owned(), String::new()));
    }
    for (idx, ch) in trimmed.char_indices().rev() {
        if !ch.is_whitespace() {
            continue;
        }
        let prefix = trimmed[..idx].trim_end();
        if prefix.is_empty() || !(prefix.contains('/') || prefix.contains('\\')) {
            break;
        }
        if path_exists(prefix) {
            return Some((prefix.to_owned(), trimmed[idx..].trim_start().to_owned()));
        }
    }
    None
}

/// Builds a blocking `(program, args)` invocation from a user- or env-configured editor command,
/// auto-injecting `--wait` for known detached GUI editors (`code`, `zed`, `subl`) when omitted,
/// preserving unquoted executable paths containing spaces when they exist on disk, and
/// substituting `{file}` placeholders (or appending `file_str`).
pub fn build_configured_editor_invocation(
    raw_cmd: &str,
    file_str: &str,
) -> Result<(String, Vec<String>), String> {
    build_configured_editor_invocation_with_probe(raw_cmd, file_str, |candidate| {
        Path::new(candidate).is_file()
    })
}

pub(crate) fn build_configured_editor_invocation_with_probe(
    raw_cmd: &str,
    file_str: &str,
    path_exists: impl Fn(&str) -> bool,
) -> Result<(String, Vec<String>), String> {
    let (program_owned, raw_args) =
        if let Some((exe, rest)) = resolve_unquoted_spaced_executable(raw_cmd, path_exists) {
            (exe, parse_editor_command_tokens(&rest))
        } else {
            let tokens = parse_editor_command_tokens(raw_cmd);
            let Some((program_raw, tail)) = tokens.split_first() else {
                return Err("external editor command contains no executable token".to_owned());
            };
            (program_raw.trim().to_owned(), tail.to_vec())
        };
    let program = program_owned.trim();
    if program.is_empty() {
        return Err("external editor executable name is empty".to_owned());
    }

    let mut final_args = Vec::with_capacity(raw_args.len() + 2);
    if editor_requires_auto_wait_flag(program, &raw_args) {
        final_args.push("--wait".to_owned());
    }

    let mut replaced_placeholder = false;
    for arg in raw_args {
        if arg.contains("{file}") {
            final_args.push(arg.replace("{file}", file_str));
            replaced_placeholder = true;
        } else {
            final_args.push(arg);
        }
    }

    if !replaced_placeholder {
        final_args.push(file_str.to_owned());
    }

    Ok((program.to_owned(), final_args))
}

/// Resolves Linux's default text editor command by checking `VISUAL`, then `EDITOR`, and
/// finally falling back to `xdg-open`.
pub fn resolve_linux_default_editor_command(
    file_path: &Path,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> (String, Vec<String>) {
    let file_str = file_path.to_string_lossy().into_owned();
    for var_name in ["VISUAL", "EDITOR"] {
        if let Some(env_cmd) = env_lookup(var_name)
            && !env_cmd.trim().is_empty()
            && let Ok(inv) = build_configured_editor_invocation(&env_cmd, &file_str)
        {
            return inv;
        }
    }
    ("xdg-open".to_owned(), vec![file_str])
}

/// Validates that `url` is a safe `http://` or `https://` URL without control characters.
pub fn validate_external_http_url(url: &str) -> Result<&str, PlatformError> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
        || !(trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
            || trimmed
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("http://")))
    {
        return Err(PlatformError::Unsupported(format!(
            "refusing to open non-HTTP(S) URL: {trimmed}"
        )));
    }
    Ok(trimmed)
}

/// Validates that `raw_path` is a non-empty local path string without control characters.
pub fn validate_reveal_path(raw_path: &str) -> Result<&str, PlatformError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(PlatformError::Unsupported(
            "cannot reveal empty or control-character path".to_owned(),
        ));
    }
    Ok(trimmed)
}

/// Normalizes a filesystem path argument for Unix desktop launchers (`open`, `xdg-open`) so a
/// relative filename starting with `-` is prefixed with `./` and cannot be parsed as a CLI flag.
pub fn normalize_unix_shell_path_arg(path: &Path) -> OsString {
    if path.as_os_str().is_empty() {
        return OsString::from(".");
    }
    if path.to_string_lossy().starts_with('-') {
        let mut prefixed = OsString::from("./");
        prefixed.push(path.as_os_str());
        prefixed
    } else {
        path.as_os_str().to_os_string()
    }
}

#[cfg(unix)]
fn enqueue_detached_unix_child_reaper(child: std::process::Child) {
    use std::process::Child;
    use std::sync::OnceLock;
    use std::sync::mpsc::{self, RecvTimeoutError, Sender};
    use std::thread;

    const REAP_POLL_INTERVAL: Duration = Duration::from_millis(200);

    static REAPER_TX: OnceLock<Option<Sender<Child>>> = OnceLock::new();
    let tx = REAPER_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Child>();
        thread::Builder::new()
            .name("cbx-shell-reaper".to_owned())
            .spawn(move || {
                let mut active: Vec<Child> = Vec::new();
                loop {
                    if active.is_empty() {
                        match rx.recv() {
                            Ok(child) => active.push(child),
                            Err(_) => break,
                        }
                    } else {
                        match rx.recv_timeout(REAP_POLL_INTERVAL) {
                            Ok(child) => active.push(child),
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => {
                                for child in &mut active {
                                    let _ = child.try_wait();
                                }
                                break;
                            }
                        }
                    }
                    while let Ok(more) = rx.try_recv() {
                        active.push(more);
                    }
                    active.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
                }
            })
            .ok()
            .map(|_| tx)
    });

    let child = if let Some(sender) = tx {
        match sender.send(child) {
            Ok(()) => return,
            Err(err) => err.0,
        }
    } else {
        child
    };

    let _ = thread::Builder::new()
        .name("cbx-shell-reap-fallback".to_owned())
        .spawn(move || {
            let mut c = child;
            let _ = c.wait();
        });
}

/// Spawns a fire-and-forget desktop shell command (`explorer.exe`, `/usr/bin/open`, `xdg-open`)
/// with detached null stdio handles and automatic background `waitpid` reaping on Unix so resident
/// tray processes never leak `<defunct>` zombie children.
pub fn spawn_detached_shell_command(cmd: &mut Command) -> io::Result<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = cmd.spawn()?;
    #[cfg(unix)]
    enqueue_detached_unix_child_reaper(child);
    #[cfg(not(unix))]
    drop(child);
    Ok(())
}

/// Parses a Unix `date +%z` timezone offset string (e.g. `"+0800"`, `"-0530"`) into signed
/// seconds, returning `None` for malformed, out-of-range, or non-ASCII inputs without ever
/// slicing inside a multi-byte UTF-8 character.
pub fn parse_utc_offset_z_checked(raw: &str) -> Option<i32> {
    let bytes = raw.trim().as_bytes();
    if bytes.len() < 5 {
        return None;
    }
    let sign = match bytes[0] {
        b'-' => -1_i32,
        b'+' => 1_i32,
        _ => return None,
    };
    let d1 = bytes[1].checked_sub(b'0').filter(|&d| d <= 9)?;
    let d2 = bytes[2].checked_sub(b'0').filter(|&d| d <= 9)?;
    let d3 = bytes[3].checked_sub(b'0').filter(|&d| d <= 9)?;
    let d4 = bytes[4].checked_sub(b'0').filter(|&d| d <= 9)?;
    let hours = i32::from(d1) * 10 + i32::from(d2);
    let mins = i32::from(d3) * 10 + i32::from(d4);
    if hours > 23 || mins > 59 {
        return None;
    }
    Some(sign * (hours * 3600 + mins * 60))
}

/// Parses a Unix `date +%z` timezone offset string (e.g. `"+0800"`, `"-0530"`) into seconds,
/// falling back to `0` (UTC) for malformed inputs.
pub fn parse_utc_offset_z(raw: &str) -> i32 {
    parse_utc_offset_z_checked(raw).unwrap_or(0)
}

/// Refresh interval for cached Unix UTC offsets so DST transitions and travel timezone changes
/// take effect promptly without spawning `date` on every timestamp format.
pub const UNIX_UTC_OFFSET_CACHE_TTL: Duration = Duration::from_secs(60);

/// Pure TTL-bounded UTC offset cache keeping timestamp formatting fast while picking up OS
/// timezone and Daylight Saving Time transitions without clobbering a known-good offset on
/// transient probe failures.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UtcOffsetCache {
    cached: Option<(Instant, i32)>,
}

impl UtcOffsetCache {
    pub const fn new() -> Self {
        Self { cached: None }
    }

    pub fn get_or_refresh<F>(&mut self, now: Instant, ttl: Duration, query: F) -> i32
    where
        F: FnOnce() -> i32,
    {
        self.get_or_refresh_checked(now, ttl, || Some(query()))
    }

    /// Returns the cached offset when younger than `ttl`, otherwise queries a fresh offset.
    /// When `query` fails (`None`), preserves the last known-good offset (or `0` on cold start)
    /// without advancing the cache timestamp so the next call can retry cleanly.
    pub fn get_or_refresh_checked<F>(&mut self, now: Instant, ttl: Duration, query: F) -> i32
    where
        F: FnOnce() -> Option<i32>,
    {
        if let Some((captured_at, offset)) = self.cached
            && now
                .checked_duration_since(captured_at)
                .is_some_and(|age| age < ttl)
        {
            return offset;
        }
        if let Some(fresh) = query() {
            self.cached = Some((now, fresh));
            fresh
        } else {
            self.cached.map_or(0, |(_, last_good)| last_good)
        }
    }
}

fn query_unix_utc_offset_live() -> Option<i32> {
    let out = Command::new("date").arg("+%z").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    parse_utc_offset_z_checked(&raw)
}

/// Queries the local UTC offset in seconds via Unix `date +%z` with a short TTL cache so DST
/// and timezone changes propagate automatically.
pub fn query_unix_utc_offset_seconds() -> i32 {
    static OFFSET_CACHE: Mutex<UtcOffsetCache> = Mutex::new(UtcOffsetCache::new());
    let now = Instant::now();
    match OFFSET_CACHE.lock() {
        Ok(mut cache) => {
            cache.get_or_refresh_checked(now, UNIX_UTC_OFFSET_CACHE_TTL, query_unix_utc_offset_live)
        }
        Err(mut poisoned) => poisoned.get_mut().get_or_refresh_checked(
            now,
            UNIX_UTC_OFFSET_CACHE_TTL,
            query_unix_utc_offset_live,
        ),
    }
}

fn unique_swap_pivot_path(anchor: &Path) -> io::Result<PathBuf> {
    static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);

    let parent = anchor.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot swap root directory without parent",
        )
    })?;
    let stem = anchor
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("dir");
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    for _ in 0..16 {
        let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{stem}.clipboardx-swap-{pid}-{nanos}-{seq}"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique temporary directory swap pivot",
    ))
}

/// Rollback-guarded three-way directory exchange on the same filesystem volume.
pub fn swap_directories_with_rollback(a: &Path, b: &Path) -> io::Result<()> {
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
            "atomic directory swap requires both paths to be directories",
        ));
    }
    let pivot = unique_swap_pivot_path(a)?;

    std::fs::rename(a, &pivot)?;
    if let Err(err) = std::fs::rename(b, a) {
        let _ = std::fs::rename(&pivot, a);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&pivot, b) {
        let _ = std::fs::rename(a, b);
        let _ = std::fs::rename(&pivot, a);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_utc_parsing_and_directory_swap_work_cleanly() {
        assert!(validate_external_http_url("https://github.com/GXSZone/ClipboardX").is_ok());
        assert!(validate_external_http_url("javascript:alert(1)").is_err());
        assert!(validate_external_http_url("file:///etc/passwd").is_err());
        assert!(validate_reveal_path("   ").is_err());
        assert_eq!(parse_utc_offset_z("+0800\n"), 28_800);
        assert_eq!(parse_utc_offset_z("-0530"), -19_800);

        let unavailable = UnavailableNativeOcrProvider;
        assert!(!unavailable.is_available());
        assert!(unavailable.recognize_png(b"png", None).is_err());

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "cbx-plat-system-swap-{}-{nanos}",
            std::process::id()
        ));
        let a = root.join("a");
        let b = root.join("b");
        assert!(std::fs::create_dir_all(&a).is_ok());
        assert!(std::fs::create_dir_all(&b).is_ok());
        assert!(std::fs::write(a.join("f"), b"A").is_ok());
        assert!(std::fs::write(b.join("f"), b"B").is_ok());
        assert!(swap_directories_with_rollback(&a, &b).is_ok());
        assert_eq!(std::fs::read(a.join("f")).ok().as_deref(), Some(&b"B"[..]));
        assert_eq!(std::fs::read(b.join("f")).ok().as_deref(), Some(&b"A"[..]));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn counterexample_directory_swap_rejects_regular_files_and_supports_back_to_back_swaps() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "cbx-plat-system-swap-ce-{}-{nanos}",
            std::process::id()
        ));
        let dir_a = root.join("a");
        let dir_b = root.join("b");
        let file_c = root.join("regular.txt");
        assert!(std::fs::create_dir_all(&dir_a).is_ok());
        assert!(std::fs::create_dir_all(&dir_b).is_ok());
        assert!(std::fs::write(&file_c, b"not-a-dir").is_ok());

        let file_err = swap_directories_with_rollback(&dir_a, &file_c);
        assert_eq!(
            file_err.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
        let missing_err = swap_directories_with_rollback(&dir_a, &root.join("missing"));
        assert_eq!(
            missing_err.err().map(|e| e.kind()),
            Some(io::ErrorKind::NotFound)
        );

        // Rapid consecutive swaps must allocate distinct pivot paths and remain lossless.
        assert!(std::fs::write(dir_a.join("k"), b"1").is_ok());
        assert!(std::fs::write(dir_b.join("k"), b"2").is_ok());
        for _ in 0..8 {
            assert!(swap_directories_with_rollback(&dir_a, &dir_b).is_ok());
        }
        assert_eq!(
            std::fs::read(dir_a.join("k")).ok().as_deref(),
            Some(&b"1"[..])
        );
        assert_eq!(
            std::fs::read(dir_b.join("k")).ok().as_deref(),
            Some(&b"2"[..])
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn counterexample_utc_offset_cache_refreshes_across_dst_or_timezone_change() {
        let mut cache = UtcOffsetCache::new();
        let t0 = Instant::now();
        let mut calls = 0usize;

        let winter = cache.get_or_refresh(t0, UNIX_UTC_OFFSET_CACHE_TTL, || {
            calls += 1;
            -18_000
        });
        assert_eq!(winter, -18_000);
        assert_eq!(calls, 1);

        // Within TTL, cached value is reused without re-querying.
        let cached = cache.get_or_refresh(
            t0 + Duration::from_secs(30),
            UNIX_UTC_OFFSET_CACHE_TTL,
            || {
                calls += 1;
                -14_400
            },
        );
        assert_eq!(cached, -18_000);
        assert_eq!(calls, 1);

        // Once TTL elapses, DST spring-forward offset (`-04:00`) is picked up immediately.
        let dst = cache.get_or_refresh(
            t0 + UNIX_UTC_OFFSET_CACHE_TTL,
            UNIX_UTC_OFFSET_CACHE_TTL,
            || {
                calls += 1;
                -14_400
            },
        );
        assert_eq!(dst, -14_400);
        assert_eq!(calls, 2);
    }

    #[test]
    fn property_utc_offset_cache_reuses_strictly_within_ttl_and_refreshes_at_boundary() {
        let base = Instant::now();
        let ttl = Duration::from_secs(60);
        for elapsed_secs in [0_u64, 1, 29, 59, 60, 61, 120] {
            let mut cache = UtcOffsetCache::new();
            let _ = cache.get_or_refresh(base, ttl, || 28_800);
            let mut refreshed = false;
            let val = cache.get_or_refresh(base + Duration::from_secs(elapsed_secs), ttl, || {
                refreshed = true;
                32_400
            });
            let expect_refresh = elapsed_secs >= 60;
            assert_eq!(refreshed, expect_refresh);
            assert_eq!(val, if expect_refresh { 32_400 } else { 28_800 });
        }
    }

    #[test]
    fn counterexample_utc_offset_parser_handles_non_ascii_and_cache_preserves_last_good() {
        // Multi-byte UTF-8 right after `+` previously panicked when slicing `&trimmed[1..3]`.
        assert_eq!(parse_utc_offset_z_checked("+中文"), None);
        assert_eq!(parse_utc_offset_z("+中文"), 0);
        assert_eq!(parse_utc_offset_z_checked("-😀00"), None);
        assert_eq!(parse_utc_offset_z_checked("+2500"), None);
        assert_eq!(parse_utc_offset_z_checked("+0860"), None);
        assert_eq!(parse_utc_offset_z_checked("+0800\n"), Some(28_800));
        assert_eq!(parse_utc_offset_z_checked("-0530"), Some(-19_800));

        // Transient `date` failure after TTL expiry must preserve the last known-good offset
        // instead of clobbering the cache with UTC (0) for the next 60s.
        let mut cache = UtcOffsetCache::new();
        let t0 = Instant::now();
        assert_eq!(
            cache.get_or_refresh_checked(t0, UNIX_UTC_OFFSET_CACHE_TTL, || Some(28_800)),
            28_800
        );
        assert_eq!(
            cache.get_or_refresh_checked(
                t0 + UNIX_UTC_OFFSET_CACHE_TTL,
                UNIX_UTC_OFFSET_CACHE_TTL,
                || None,
            ),
            28_800
        );
        // Next call immediately retries and picks up the new DST/timezone offset.
        assert_eq!(
            cache.get_or_refresh_checked(
                t0 + UNIX_UTC_OFFSET_CACHE_TTL + Duration::from_secs(1),
                UNIX_UTC_OFFSET_CACHE_TTL,
                || Some(32_400),
            ),
            32_400
        );
    }

    #[test]
    fn property_parse_utc_offset_z_checked_roundtrips_all_valid_hhmm_and_rejects_invalid() {
        for sign_char in ['+', '-'] {
            let sign = if sign_char == '-' { -1 } else { 1 };
            for h in 0..=23 {
                for m in [0, 15, 30, 45, 59] {
                    let s = format!("{sign_char}{h:02}{m:02}");
                    assert_eq!(
                        parse_utc_offset_z_checked(&s),
                        Some(sign * (h * 3600 + m * 60))
                    );
                }
            }
        }
        for bad in [
            "", "+", "+08", "+080", "0800", "+2400", "-0060", "+中文", "-éé",
        ] {
            assert_eq!(parse_utc_offset_z_checked(bad), None);
            assert_eq!(parse_utc_offset_z(bad), 0);
        }
    }

    #[test]
    fn counterexample_unix_shell_path_arg_prevents_leading_dash_flag_injection() {
        assert_eq!(
            normalize_unix_shell_path_arg(Path::new("-report.png")),
            OsString::from("./-report.png")
        );
        assert_eq!(
            normalize_unix_shell_path_arg(Path::new("-R")),
            OsString::from("./-R")
        );
        assert_eq!(
            normalize_unix_shell_path_arg(Path::new("")),
            OsString::from(".")
        );
        assert_eq!(
            normalize_unix_shell_path_arg(Path::new("/tmp/-report.png")),
            OsString::from("/tmp/-report.png")
        );
        assert_eq!(
            normalize_unix_shell_path_arg(Path::new("sub/-file.txt")),
            OsString::from("sub/-file.txt")
        );
    }

    #[test]
    fn property_unix_shell_path_arg_never_starts_with_dash_for_any_input() {
        const CASES: &[&str] = &[
            "",
            "-",
            "--",
            "-f",
            "-a",
            "--help",
            "-my file.png",
            "./-already",
            "/abs/path",
            "/abs/-dash",
            "plain.txt",
            "dir/sub/file.png",
            "中文/-文件.txt",
            "-中文.png",
        ];
        for raw in CASES {
            let normalized = normalize_unix_shell_path_arg(Path::new(raw));
            let text = normalized.to_string_lossy();
            assert!(!text.is_empty(), "empty output for input {raw:?}");
            assert!(
                !text.starts_with('-'),
                "leading dash escaped normalization for {raw:?} -> {text:?}"
            );
            if raw.starts_with('-') {
                assert_eq!(text, format!("./{raw}"));
            } else if raw.is_empty() {
                assert_eq!(text, ".");
            } else {
                assert_eq!(text, *raw);
            }
        }
    }

    #[test]
    fn counterexample_unquoted_spaced_editor_path_and_async_launcher_detection() {
        let exe = r"C:\Program Files\Sublime Text\subl.exe";
        let inv = build_configured_editor_invocation_with_probe(
            r"C:\Program Files\Sublime Text\subl.exe --new-window",
            r"C:\tmp\clip.rs",
            |cand| cand == exe,
        );
        assert_eq!(
            inv,
            Ok((
                exe.to_owned(),
                vec![
                    "--wait".to_owned(),
                    "--new-window".to_owned(),
                    r"C:\tmp\clip.rs".to_owned(),
                ]
            ))
        );

        let bare_exe = r"C:\Program Files\Notepad++\notepad++.exe";
        let inv2 =
            build_configured_editor_invocation_with_probe(bare_exe, r"C:\tmp\clip.txt", |cand| {
                cand == bare_exe
            });
        assert_eq!(
            inv2,
            Ok((bare_exe.to_owned(), vec![r"C:\tmp\clip.txt".to_owned()]))
        );

        assert!(is_async_launcher_editor("xdg-open"));
        assert!(is_async_launcher_editor("/usr/bin/xdg-open"));
        assert!(!is_async_launcher_editor("code"));
        assert!(!is_async_launcher_editor("notepad.exe"));
    }
}
