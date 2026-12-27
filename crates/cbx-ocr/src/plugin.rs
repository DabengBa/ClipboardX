//! External OCR plugin manifest validation and warm JSON-RPC worker pool management.

use cbx_domain::{OcrPluginManifest, OcrPluginProtocol};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::OcrCancellation;
use cbx_domain::{OcrError, OcrOutput, OcrProvider};
use serde_json::json;

const DEFAULT_IDLE_RECLAIM: Duration = Duration::from_secs(60);
const DEFAULT_RAPIDOCR_READY_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_RPC_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_RAPIDOCR_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const WORKER_STDOUT_CHANNEL_BOUND: usize = 64;
const MAX_WORKER_STDOUT_LINE_BYTES: usize = 4 * 1024 * 1024;
const CANCELLATION_POLL: Duration = Duration::from_millis(20);

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static TEMP_PNG_SEQ: AtomicU64 = AtomicU64::new(1);

/// Optional callback invoked to configure a spawned background child command before execution.
pub type ChildCommandConfigurator = Arc<dyn Fn(&mut Command) + Send + Sync>;

/// Alias for [`ChildCommandConfigurator`] used by cross-crate child process hooks.
pub type ChildCommandHook = ChildCommandConfigurator;

/// Validates that `manifest.executable` is a strict relative path confined inside `install_dir`,
/// blocking empty paths, absolute paths, drive prefixes, `.` / `..` traversal, control characters,
/// and symbolic link escapes.
pub fn validate_plugin_executable(
    install_dir: &Path,
    executable: &str,
) -> Result<PathBuf, OcrError> {
    let trimmed = executable.trim();
    if trimmed.is_empty() || trimmed != executable || executable.contains('\0') {
        return Err(OcrError::plugin_invalid(
            "plugin executable path must be a non-empty relative path".to_owned(),
        ));
    }

    let bytes = executable.as_bytes();
    let has_drive_prefix = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if Path::new(executable).is_absolute()
        || executable.starts_with('/')
        || executable.starts_with('\\')
        || has_drive_prefix
        || executable.contains(':')
    {
        return Err(OcrError::plugin_invalid(format!(
            "plugin executable must not be absolute or include a drive prefix: {executable}"
        )));
    }

    let mut normalized = PathBuf::new();
    let mut segment_count = 0usize;
    for segment in executable.split(['/', '\\']) {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(OcrError::plugin_invalid(format!(
                "plugin executable contains forbidden path segment: {executable}"
            )));
        }
        normalized.push(segment);
        segment_count += 1;
    }

    if segment_count == 0 {
        return Err(OcrError::plugin_invalid(
            "plugin executable path must not be empty".to_owned(),
        ));
    }

    let mut component_count = 0usize;
    for component in normalized.components() {
        match component {
            Component::Normal(_) => component_count += 1,
            _ => {
                return Err(OcrError::plugin_invalid(format!(
                    "plugin executable contains non-normal path component: {executable}"
                )));
            }
        }
    }

    if component_count == 0 {
        return Err(OcrError::plugin_invalid(
            "plugin executable path contains no normal components".to_owned(),
        ));
    }

    let resolved = install_dir.join(&normalized);
    if !resolved.starts_with(install_dir) {
        return Err(OcrError::plugin_invalid(format!(
            "plugin executable escapes install directory: {executable}"
        )));
    }

    if install_dir.exists()
        && resolved.exists()
        && let (Ok(canon_dir), Ok(canon_exe)) =
            (fs::canonicalize(install_dir), fs::canonicalize(&resolved))
        && !canon_exe.starts_with(&canon_dir)
    {
        return Err(OcrError::plugin_invalid(format!(
            "plugin executable symlink escapes install directory: {executable}"
        )));
    }

    Ok(resolved)
}

pub(crate) fn apply_default_background_flags(
    cmd: &mut Command,
    configurator: Option<&ChildCommandConfigurator>,
) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if let Some(hook) = configurator {
        hook(cmd);
    }
}

enum WorkerLineEvent {
    Line(String),
    Eof,
    IoError(String),
}

struct WarmWorker {
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    stdout_rx: Receiver<WorkerLineEvent>,
    last_used: Instant,
    next_id: u64,
    reaped: bool,
}

impl Drop for WarmWorker {
    fn drop(&mut self) {
        if !self.reaped {
            crate::process::terminate_owned_child(&mut self.child);
        }
    }
}

fn is_executable_file_busy(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::ExecutableFileBusy || err.raw_os_error() == Some(26)
}

/// Retries `Command::spawn` across transient Linux `ETXTBSY` (`os error 26`) races that can occur
/// when another thread forks right after an executable script or extracted plugin was written.
pub(crate) fn spawn_with_etxtbsy_retry(cmd: &mut Command) -> Result<Child, OcrError> {
    const RETRY_DELAYS_MS: [u64; 5] = [10, 20, 40, 80, 120];
    let mut attempt = 0usize;
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if is_executable_file_busy(&err) && attempt < RETRY_DELAYS_MS.len() => {
                thread::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt]));
                attempt += 1;
            }
            Err(err) => {
                return Err(OcrError::unavailable(format!(
                    "spawn OCR plugin failed: {err}"
                )));
            }
        }
    }
}

/// Reads a single newline-terminated UTF-8 line with a hard byte ceiling so a misbehaving
/// child process emitting unbounded data without `\n` cannot exhaust host memory.
fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }

        if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
            let take_len = newline_pos + 1;
            if buf.len().saturating_add(take_len) > max_bytes {
                reader.consume(take_len);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("OCR worker stdout line exceeded maximum limit ({max_bytes} bytes)"),
                ));
            }
            buf.extend_from_slice(&available[..take_len]);
            reader.consume(take_len);
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }

        let chunk_len = available.len();
        if buf.len().saturating_add(chunk_len) > max_bytes {
            reader.consume(chunk_len);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("OCR worker stdout line exceeded maximum limit ({max_bytes} bytes)"),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(chunk_len);
    }
}

fn spawn_stdout_reader(stdout: ChildStdout) -> Result<Receiver<WorkerLineEvent>, OcrError> {
    let (tx, rx) = mpsc::sync_channel::<WorkerLineEvent>(WORKER_STDOUT_CHANNEL_BOUND);
    thread::Builder::new()
        .name("cbx-ocr-stdout".to_owned())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_bounded_line(&mut reader, MAX_WORKER_STDOUT_LINE_BYTES) {
                    Ok(None) => {
                        let _ = tx.send(WorkerLineEvent::Eof);
                        break;
                    }
                    Ok(Some(line)) => {
                        if tx.send(WorkerLineEvent::Line(line)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(WorkerLineEvent::IoError(err.to_string()));
                        break;
                    }
                }
            }
        })
        .map_err(|err| OcrError::unavailable(format!("spawn OCR stdout reader failed: {err}")))?;
    Ok(rx)
}

fn recv_line_before(
    rx: &Receiver<WorkerLineEvent>,
    deadline: Instant,
    cancel: &OcrCancellation,
) -> Result<WorkerLineEvent, OcrError> {
    Ok(receive_before(rx, deadline, cancel)?.unwrap_or(WorkerLineEvent::Eof))
}

fn receive_before<T>(
    rx: &Receiver<T>,
    deadline: Instant,
    cancel: &OcrCancellation,
) -> Result<Option<T>, OcrError> {
    loop {
        cancel.check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(OcrError::inference("OCR worker timed out".to_owned()));
        }
        match rx.recv_timeout(remaining.min(CANCELLATION_POLL)) {
            Ok(event) => return Ok(Some(event)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
}

/// Removes stale `clipboardx_ocr_*.png` scratch files older than `max_age` from `dir` (and the
/// legacy process temp directory when `include_system_temp` is `true`).
pub fn cleanup_stale_ocr_temp_pngs_in(dir: &Path, max_age: Duration) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("clipboardx_ocr_") || !name.ends_with(".png") {
            continue;
        }
        let is_stale = fs::symlink_metadata(&path)
            .ok()
            .filter(|m| m.is_file())
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= max_age);
        if is_stale && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Removes stale `clipboardx_ocr_*.png` scratch files left behind by crashed processes in the
/// system temp directory.
pub fn cleanup_stale_ocr_temp_pngs(max_age: Duration) -> usize {
    cleanup_stale_ocr_temp_pngs_in(&std::env::temp_dir(), max_age)
}

struct TempPngGuard {
    path: PathBuf,
}

impl TempPngGuard {
    #[cfg(test)]
    fn write_bytes(bytes: &[u8]) -> Result<Self, OcrError> {
        Self::write_bytes_in_dir(&std::env::temp_dir(), bytes)
    }

    fn write_bytes_in_dir(base_dir: &Path, bytes: &[u8]) -> Result<Self, OcrError> {
        static CLEANED_SYSTEM_TEMP: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        CLEANED_SYSTEM_TEMP.get_or_init(|| {
            let _ = cleanup_stale_ocr_temp_pngs(Duration::from_secs(600));
        });

        let target_dir = if base_dir == std::env::temp_dir() {
            base_dir.to_path_buf()
        } else {
            let private_dir = base_dir.join(".ocr_tmp");
            if fs::create_dir_all(&private_dir).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o700));
                }
                let _ = cleanup_stale_ocr_temp_pngs_in(&private_dir, Duration::from_secs(600));
                private_dir
            } else {
                std::env::temp_dir()
            }
        };

        let seq = TEMP_PNG_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = target_dir.join(format!("clipboardx_ocr_{}_{seq}.png", std::process::id()));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&path)
            .map_err(|err| OcrError::inference(format!("create temp OCR image failed: {err}")))?;
        if let Err(err) = file.write_all(bytes) {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(OcrError::inference(format!(
                "write temp OCR image failed: {err}"
            )));
        }
        Ok(Self { path })
    }
}

impl Drop for TempPngGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// External OCR engine communicating over newline-delimited JSON-RPC via stdio
/// with a warm worker pool and automatic 60-second idle reclamation.
pub struct JsonRpcOcrProvider {
    manifest: OcrPluginManifest,
    working_dir: PathBuf,
    worker: Mutex<Option<WarmWorker>>,
    ready_timeout: Duration,
    rpc_timeout: Duration,
    rapidocr_timeout: Duration,
    command_configurator: Option<ChildCommandConfigurator>,
    expected_executable_sha256: Option<String>,
    cancellation: OcrCancellation,
}

impl fmt::Debug for JsonRpcOcrProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JsonRpcOcrProvider")
            .field("manifest", &self.manifest)
            .field("working_dir", &self.working_dir)
            .field(
                "has_command_configurator",
                &self.command_configurator.is_some(),
            )
            .finish()
    }
}

impl JsonRpcOcrProvider {
    pub fn new(manifest: OcrPluginManifest, install_dir: PathBuf) -> Self {
        Self {
            manifest,
            working_dir: install_dir,
            worker: Mutex::new(None),
            ready_timeout: DEFAULT_RAPIDOCR_READY_TIMEOUT,
            rpc_timeout: DEFAULT_RPC_REQUEST_TIMEOUT,
            rapidocr_timeout: DEFAULT_RAPIDOCR_REQUEST_TIMEOUT,
            command_configurator: None,
            expected_executable_sha256: None,
            cancellation: OcrCancellation::default(),
        }
    }

    pub(crate) fn with_cancellation(mut self, cancellation: OcrCancellation) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Binds an expected SHA-256 hex digest verified immediately before spawning each worker.
    pub(crate) fn with_expected_executable_sha256(mut self, sha256_hex: String) -> Self {
        self.expected_executable_sha256 = Some(sha256_hex);
        self
    }

    /// Attaches an optional child process command configurator invoked before spawning workers.
    pub fn with_command_configurator(mut self, configurator: ChildCommandConfigurator) -> Self {
        self.command_configurator = Some(configurator);
        self
    }

    pub(crate) fn with_optional_command_configurator(
        mut self,
        configurator: Option<ChildCommandConfigurator>,
    ) -> Self {
        self.command_configurator = configurator;
        self
    }

    #[cfg(test)]
    fn with_timeouts(mut self, ready_timeout: Duration, request_timeout: Duration) -> Self {
        self.ready_timeout = ready_timeout;
        self.rpc_timeout = request_timeout;
        self.rapidocr_timeout = request_timeout;
        self
    }

    /// Reaps the warm worker subprocess if it has been idle longer than `max_idle`.
    pub fn reclaim_if_idle(&self, max_idle: Duration) {
        if let Ok(mut guard) = self.worker.lock()
            && let Some(w) = guard.as_ref()
            && w.last_used.elapsed() >= max_idle
        {
            tracing::debug!(plugin_id = %self.manifest.id, "reclaiming idle OCR plugin worker");
            *guard = None;
        }
    }

    fn spawn_worker(&self) -> Result<WarmWorker, OcrError> {
        self.cancellation.check()?;
        let executable_path =
            validate_plugin_executable(&self.working_dir, &self.manifest.executable)?;
        if !executable_path.exists() {
            return Err(OcrError::unavailable(format!(
                "OCR plugin binary not found: {}",
                executable_path.display()
            )));
        }
        if let Some(expected_sha) = self.expected_executable_sha256.as_deref() {
            crate::catalog::verify_file_sha256(&executable_path, expected_sha)?;
        }

        let mut cmd = Command::new(&executable_path);
        cmd.args(&self.manifest.args)
            .current_dir(&self.working_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        apply_default_background_flags(&mut cmd, self.command_configurator.as_ref());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        let mut child = spawn_with_etxtbsy_retry(&mut cmd)?;

        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            crate::process::terminate_owned_child(&mut child);
            return Err(OcrError::unavailable(
                "plugin stdio pipes missing".to_owned(),
            ));
        };

        let stdout_rx = match spawn_stdout_reader(stdout) {
            Ok(rx) => rx,
            Err(err) => {
                crate::process::terminate_owned_child(&mut child);
                return Err(err);
            }
        };

        let worker = WarmWorker {
            child,
            stdin: Some(BufWriter::new(stdin)),
            stdout_rx,
            last_used: Instant::now(),
            next_id: 1,
            reaped: false,
        };

        if self.manifest.protocol == OcrPluginProtocol::RapidOcrJson {
            wait_for_rapidocr_ready(&worker.stdout_rx, self.ready_timeout, &self.cancellation)?;
        }

        Ok(worker)
    }
}

impl OcrProvider for JsonRpcOcrProvider {
    fn id(&self) -> &str {
        &self.manifest.id
    }

    fn display_name(&self) -> &str {
        &self.manifest.name
    }

    fn is_available(&self) -> bool {
        validate_plugin_executable(&self.working_dir, &self.manifest.executable)
            .is_ok_and(|path| path.exists())
    }

    fn recognize_png(
        &self,
        png_bytes: &[u8],
        lang_hint: Option<&str>,
    ) -> Result<OcrOutput, OcrError> {
        if png_bytes.is_empty() {
            return Err(OcrError::inference("empty image buffer".to_owned()));
        }

        let langs: Vec<&str> = match lang_hint {
            Some(hint) => {
                let parsed: Vec<&str> = hint
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                if !parsed.is_empty() {
                    parsed
                } else if !self.manifest.languages.is_empty() {
                    self.manifest.languages.iter().map(String::as_str).collect()
                } else {
                    vec!["zh", "en"]
                }
            }
            None if !self.manifest.languages.is_empty() => {
                self.manifest.languages.iter().map(String::as_str).collect()
            }
            None => vec!["zh", "en"],
        };

        let mut guard = self
            .worker
            .lock()
            .map_err(|_| OcrError::inference("OCR worker lock poisoned".to_owned()))?;
        if let Err(err) = self.cancellation.check() {
            *guard = None;
            return Err(err);
        }

        // Reclaim stale or exited workers before issuing the next request.
        if let Some(existing) = guard.as_mut() {
            let exited = existing.child.try_wait().ok().flatten().is_some();
            existing.reaped |= exited;
            if exited || existing.last_used.elapsed() >= DEFAULT_IDLE_RECLAIM {
                *guard = None;
            }
        }

        if guard.is_none() {
            *guard = Some(self.spawn_worker()?);
        }

        let rpc_res = {
            let Some(worker) = guard.as_mut() else {
                return Err(OcrError::unavailable(
                    "failed to allocate OCR worker".to_owned(),
                ));
            };
            match self.manifest.protocol {
                OcrPluginProtocol::JsonRpc => {
                    TempPngGuard::write_bytes_in_dir(&self.working_dir, png_bytes).and_then(
                        |temp_png| {
                            send_rpc_request(
                                worker,
                                &self.manifest.id,
                                &temp_png.path,
                                &langs,
                                self.rpc_timeout,
                                &self.cancellation,
                            )
                        },
                    )
                }
                OcrPluginProtocol::RapidOcrJson => send_rapidocr_json_request(
                    worker,
                    &self.manifest.id,
                    png_bytes,
                    self.rapidocr_timeout,
                    &self.cancellation,
                ),
            }
        };

        if rpc_res.is_err() {
            tracing::warn!(plugin_id = %self.manifest.id, "evicting failed OCR plugin worker");
            // Drop potentially wedged worker so `Drop` terminates and reaps it cleanly.
            *guard = None;
        }
        rpc_res
    }
}

fn write_worker_line_with_timeout(
    worker: &mut WarmWorker,
    line: &[u8],
    timeout: Duration,
    cancel: &OcrCancellation,
) -> Result<(), OcrError> {
    cancel.check()?;
    let Some(mut stdin) = worker.stdin.take() else {
        return Err(OcrError::inference(
            "OCR worker stdin unavailable after a previous write timeout".to_owned(),
        ));
    };
    let data = line.to_vec();
    let (tx, rx) = mpsc::sync_channel(1);
    let spawn = thread::Builder::new()
        .name("cbx-ocr-stdin-write".to_owned())
        .spawn(move || {
            let result = stdin.write_all(&data).and_then(|()| stdin.flush());
            let _ = tx.send((stdin, result));
        });
    if spawn.is_err() {
        return Err(OcrError::inference(
            "spawn OCR worker stdin writer failed".to_owned(),
        ));
    }
    match receive_before(&rx, Instant::now() + timeout, cancel)? {
        Some((stdin, Ok(()))) => {
            worker.stdin = Some(stdin);
            Ok(())
        }
        Some((_, Err(err))) => Err(OcrError::inference(format!(
            "write OCR request failed: {err}"
        ))),
        None => Err(OcrError::inference(
            "OCR worker stdin writer disconnected".to_owned(),
        )),
    }
}

fn send_rpc_request(
    worker: &mut WarmWorker,
    plugin_id: &str,
    image_path: &Path,
    langs: &[&str],
    timeout: Duration,
    cancel: &OcrCancellation,
) -> Result<OcrOutput, OcrError> {
    let req_id = worker.next_id;
    worker.next_id = req_id.saturating_add(1);

    let payload = json!({
        "id": req_id,
        "method": "ocr.recognize",
        "params": {
            "image_path": image_path.to_string_lossy(),
            "languages": langs,
        }
    });

    let mut line = serde_json::to_string(&payload)
        .map_err(|err| OcrError::inference(format!("serialize RPC request: {err}")))?;
    line.push('\n');

    write_worker_line_with_timeout(worker, line.as_bytes(), timeout, cancel)?;

    let deadline = Instant::now() + timeout;
    let resp_line = match recv_line_before(&worker.stdout_rx, deadline, cancel)? {
        WorkerLineEvent::Line(text) => text,
        WorkerLineEvent::Eof => {
            return Err(OcrError::inference("OCR worker returned EOF".to_owned()));
        }
        WorkerLineEvent::IoError(err) => {
            return Err(OcrError::inference(format!(
                "read RPC response failed: {err}"
            )));
        }
    };

    if resp_line.trim().is_empty() {
        return Err(OcrError::inference("OCR worker returned EOF".to_owned()));
    }

    let resp: serde_json::Value = serde_json::from_str(resp_line.trim())
        .map_err(|err| OcrError::inference(format!("invalid RPC JSON response: {err}")))?;

    if resp["id"].as_u64() != Some(req_id) {
        return Err(OcrError::inference("RPC response id mismatch".to_owned()));
    }

    if let Some(err_obj) = resp.get("error").filter(|v| !v.is_null()) {
        let msg = err_obj["message"]
            .as_str()
            .unwrap_or("unknown plugin error")
            .to_owned();
        return Err(OcrError::inference(msg));
    }

    worker.last_used = Instant::now();
    let text = resp["result"]["text"]
        .as_str()
        .ok_or_else(|| OcrError::inference("missing result.text field in OCR response".to_owned()))?
        .trim()
        .to_owned();

    Ok(OcrOutput {
        full_text: text,
        provider_id: plugin_id.to_owned(),
    })
}

/// Drains startup banner lines from `RapidOCR-json` until the engine signals readiness
/// or the bounded startup timeout expires.
fn wait_for_rapidocr_ready(
    stdout_rx: &Receiver<WorkerLineEvent>,
    timeout: Duration,
    cancel: &OcrCancellation,
) -> Result<(), OcrError> {
    let deadline = Instant::now() + timeout;
    let mut banner_lines = Vec::new();
    for _ in 0..64 {
        let line = match recv_line_before(stdout_rx, deadline, cancel)? {
            WorkerLineEvent::Line(text) => text,
            WorkerLineEvent::Eof => {
                let detail = banner_lines.join(" | ");
                return Err(OcrError::unavailable(format!(
                    "RapidOCR exited before ready: {detail}"
                )));
            }
            WorkerLineEvent::IoError(err) => {
                return Err(OcrError::unavailable(format!(
                    "read RapidOCR init failed: {err}"
                )));
            }
        };
        let trimmed = line.trim();
        if trimmed.contains("OCR init completed") {
            return Ok(());
        }
        if !trimmed.is_empty() && banner_lines.len() < 4 {
            banner_lines.push(trimmed.to_owned());
        }
    }
    Err(OcrError::unavailable(
        "RapidOCR did not emit ready banner within 64 lines".to_owned(),
    ))
}

/// Sends an in-memory `{"image_base64": "..."}` request to `RapidOCR-json` over stdio,
/// avoiding writing sensitive screenshots to temporary directories on disk.
fn send_rapidocr_json_request(
    worker: &mut WarmWorker,
    plugin_id: &str,
    png_bytes: &[u8],
    timeout: Duration,
    cancel: &OcrCancellation,
) -> Result<OcrOutput, OcrError> {
    let b64 = cbx_domain::encode_base64_standard(png_bytes);
    let payload = json!({ "image_base64": b64 });
    let mut line = serde_json::to_string(&payload)
        .map_err(|err| OcrError::inference(format!("serialize RapidOCR request: {err}")))?;
    line.push('\n');

    write_worker_line_with_timeout(worker, line.as_bytes(), timeout, cancel)?;

    let deadline = Instant::now() + timeout;
    let mut resp_line = String::new();
    for _ in 0..16 {
        resp_line = match recv_line_before(&worker.stdout_rx, deadline, cancel)? {
            WorkerLineEvent::Line(text) => text,
            WorkerLineEvent::Eof => {
                return Err(OcrError::inference(
                    "RapidOCR worker returned EOF".to_owned(),
                ));
            }
            WorkerLineEvent::IoError(err) => {
                return Err(OcrError::inference(format!(
                    "read RapidOCR response failed: {err}"
                )));
            }
        };
        if resp_line.trim_start().starts_with('{') {
            break;
        }
    }

    let trimmed = resp_line.trim();
    if trimmed.is_empty() {
        return Err(OcrError::inference(
            "RapidOCR worker returned empty output".to_owned(),
        ));
    }

    let resp: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|err| OcrError::inference(format!("invalid RapidOCR JSON response: {err}")))?;

    worker.last_used = Instant::now();
    let code = resp["code"].as_i64().unwrap_or(-1);
    match code {
        100 => {
            let mut lines = Vec::new();
            if let Some(items) = resp["data"].as_array() {
                for entry in items {
                    if let Some(t) = entry["text"].as_str() {
                        let clean = t.trim();
                        if !clean.is_empty() {
                            lines.push(clean);
                        }
                    }
                }
            }
            Ok(OcrOutput {
                full_text: lines.join("\n"),
                provider_id: plugin_id.to_owned(),
            })
        }
        101 => Ok(OcrOutput {
            full_text: String::new(),
            provider_id: plugin_id.to_owned(),
        }),
        other => {
            let msg = resp["data"]
                .as_str()
                .unwrap_or("RapidOCR recognition error")
                .to_owned();
            Err(OcrError::inference(format!("RapidOCR code {other}: {msg}")))
        }
    }
}

#[cfg(test)]
mod tests;
