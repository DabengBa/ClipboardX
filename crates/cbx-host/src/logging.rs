//! Zero-dependency daily-rotating, duplicate-coalescing, disk-budget-bounded file logger
//! and privacy-sanitized crash panic hook.
//!
//! Enforces strict per-day file caps (`MAX_LOG_BYTES_PER_DAY`) across process restarts,
//! a hard directory-wide byte cap (`MAX_TOTAL_LOG_BYTES`) covering daily logs, legacy
//! undated logs, and crash logs, plus UTC day rotation with automatic budget reset.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use cbx_config::AppPaths;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;

/// Hard per-day size ceiling for an individual daily log file (`8 MiB`), enforced across restarts.
pub const MAX_LOG_BYTES_PER_DAY: u64 = 8 * 1024 * 1024;
/// Hard aggregate byte ceiling across the entire `logs/` directory (`32 MiB`).
pub const MAX_TOTAL_LOG_BYTES: u64 = 32 * 1024 * 1024;
/// Hard size ceiling for `clipboardx-crash.log` (`1 MiB`).
pub const MAX_CRASH_LOG_BYTES: u64 = 1024 * 1024;
/// Maximum number of retained daily log files.
pub const MAX_RETAINED_DAILY_LOGS: usize = 7;
/// Sliding burst rate-limit window duration in milliseconds (`10s`).
pub const LOG_BURST_WINDOW_MS: u64 = 10_000;
/// Maximum distinct log events emitted per [`LOG_BURST_WINDOW_MS`] window before throttling.
pub const LOG_MAX_EVENTS_PER_BURST_WINDOW: u64 = 512;

const LOG_FILENAME_PREFIX: &str = "clipboardx.log";
const UI_WORKER_LOG_FILENAME_PREFIX: &str = "clipboardx-ui.log";
const CRASH_LOG_FILENAME: &str = "clipboardx-crash.log";

const LOG_TRUNCATED_NOTICE: &[u8] =
    b"\n[ClipboardX] daily log size limit reached; further entries suppressed until next UTC day\n";
const LOG_OVERSIZED_RESET_NOTICE: &[u8] =
    b"[ClipboardX] previous oversized log file was reset to enforce disk budget\n";
const CRASH_LOG_RESET_NOTICE: &[u8] =
    b"[ClipboardX] previous oversized crash log was truncated to enforce disk budget\n";

/// Configurable byte and retention ceilings enforced by [`DiskBoundedRollingLog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogDiskBudget {
    pub max_bytes_per_day: u64,
    pub max_total_bytes: u64,
    pub max_retained_days: usize,
    pub max_crash_log_bytes: u64,
}

impl Default for LogDiskBudget {
    fn default() -> Self {
        Self {
            max_bytes_per_day: MAX_LOG_BYTES_PER_DAY,
            max_total_bytes: MAX_TOTAL_LOG_BYTES,
            max_retained_days: MAX_RETAINED_DAILY_LOGS,
            max_crash_log_bytes: MAX_CRASH_LOG_BYTES,
        }
    }
}

impl LogDiskBudget {
    const fn effective_day_cap(self) -> u64 {
        if self.max_bytes_per_day <= self.max_total_bytes {
            self.max_bytes_per_day
        } else {
            self.max_total_bytes
        }
    }
}

/// Line-buffered `Write` adapter that strips OS user home directory prefixes (`/home/<user>`,
/// `/Users/<user>`, `<Drive>:\Users\<user>`) into `<HOME>` before forwarding to the inner sink.
pub struct RedactingLogWriter<W: Write> {
    pub inner: W,
    pending: Vec<u8>,
}

const MAX_REDACT_LINE_BUFFER_BYTES: usize = 16 * 1024;

impl<W: Write> RedactingLogWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            pending: Vec::new(),
        }
    }

    fn flush_chunk(&mut self, end_inclusive: usize) -> std::io::Result<()> {
        if end_inclusive == 0 || end_inclusive > self.pending.len() {
            return Ok(());
        }
        let raw = String::from_utf8_lossy(&self.pending[..end_inclusive]);
        let sanitized = redact_home_paths(&raw);
        self.inner.write_all(sanitized.as_bytes())?;
        self.pending.drain(..end_inclusive);
        Ok(())
    }
}

impl<W: Write> Write for RedactingLogWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.pending.extend_from_slice(buf);
        while let Some(nl_pos) = self.pending.iter().position(|&b| b == b'\n') {
            self.flush_chunk(nl_pos + 1)?;
        }
        if self.pending.len() >= MAX_REDACT_LINE_BUFFER_BYTES {
            let len = self.pending.len();
            self.flush_chunk(len)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.pending.is_empty() {
            let len = self.pending.len();
            self.flush_chunk(len)?;
        }
        self.inner.flush()
    }
}

fn is_unix_home_prefix_boundary(prev: Option<char>, before: &str) -> bool {
    match prev {
        None => true,
        Some('/') => before.ends_with("://"),
        Some(c) => {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '=' | '(' | '[' | '{' | ',' | ';' | '<' | '|'
                )
        }
    }
}

fn is_windows_drive_prefix_boundary(prev: Option<char>) -> bool {
    match prev {
        None => true,
        Some(c) => !c.is_ascii_alphanumeric() && c != '_' && c != '-',
    }
}

fn is_user_segment_terminator(ch: char) -> bool {
    ch == '/'
        || ch == '\\'
        || ch.is_whitespace()
        || matches!(
            ch,
            '"' | '\'' | ')' | ']' | '}' | ',' | ';' | '>' | '|' | ':'
        )
}

fn match_home_prefix_len(raw: &str, idx: usize) -> Option<usize> {
    let rest = raw.get(idx..)?;
    let before = raw.get(..idx).unwrap_or("");
    let prev = before.chars().next_back();

    for unix_prefix in ["/home/", "/Users/"] {
        if rest.starts_with(unix_prefix) && is_unix_home_prefix_boundary(prev, before) {
            let after_prefix = rest.get(unix_prefix.len()..)?;
            let user_len = after_prefix
                .char_indices()
                .find(|&(_, c)| is_user_segment_terminator(c))
                .map_or(after_prefix.len(), |(pos, _)| pos);
            let user = after_prefix.get(..user_len)?;
            if !user.is_empty() && user != "." && user != ".." {
                return Some(unix_prefix.len() + user_len);
            }
        }
    }

    let mut chars = rest.chars();
    let drive = chars.next()?;
    if drive.is_ascii_alphabetic()
        && chars.next() == Some(':')
        && is_windows_drive_prefix_boundary(prev)
    {
        let after_colon = rest.get(2..)?;
        let sep1_len = if after_colon.starts_with("\\\\") {
            2
        } else if after_colon.starts_with('\\') || after_colon.starts_with('/') {
            1
        } else {
            0
        };
        if sep1_len > 0 {
            let after_sep1 = after_colon.get(sep1_len..)?;
            if after_sep1
                .get(..5)
                .is_some_and(|seg| seg.eq_ignore_ascii_case("users"))
            {
                let after_users = after_sep1.get(5..)?;
                let sep2_len = if after_users.starts_with("\\\\") {
                    2
                } else if after_users.starts_with('\\') || after_users.starts_with('/') {
                    1
                } else {
                    0
                };
                if sep2_len > 0 {
                    let after_prefix = after_users.get(sep2_len..)?;
                    let user_len = after_prefix
                        .char_indices()
                        .find(|&(_, c)| is_user_segment_terminator(c))
                        .map_or(after_prefix.len(), |(pos, _)| pos);
                    let user = after_prefix.get(..user_len)?;
                    if !user.is_empty() && user != "." && user != ".." {
                        return Some(2 + sep1_len + 5 + sep2_len + user_len);
                    }
                }
            }
        }
    }

    None
}

/// Replaces user home directory prefixes (`/home/<user>`, `/Users/<user>`, `C:\Users\<user>`,
/// `D:/Users/<user>`, and escaped `C:\\Users\\<user>`) with `<HOME>` while preserving subpaths.
pub fn redact_home_paths(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;

    while cursor < raw.len() {
        if let Some(matched_len) = match_home_prefix_len(raw, cursor) {
            out.push_str("<HOME>");
            cursor = cursor.saturating_add(matched_len);
            continue;
        }
        let Some(ch) = raw.get(cursor..).and_then(|s| s.chars().next()) else {
            break;
        };
        out.push(ch);
        cursor = cursor.saturating_add(ch.len_utf8());
    }

    for env_key in ["HOME", "USERPROFILE"] {
        if let Ok(home_val) = std::env::var(env_key) {
            let trimmed = home_val.trim().trim_end_matches(['/', '\\']).to_owned();
            if trimmed.len() > 3 && out.contains(&trimmed) {
                out = out.replace(&trimmed, "<HOME>");
            }
        }
    }

    out
}

type MillisClock = fn() -> u64;

fn monotonic_millis() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed().as_millis();
    u64::try_from(elapsed).unwrap_or(u64::MAX)
}

/// Deduplicating and burst-rate-limited writer that folds consecutive identical log lines
/// (normalized past the leading RFC3339 timestamp token) and caps distinct events per
/// time window so alternating or dynamic-field log loops cannot saturate disk or CPU.
pub struct DeduplicatingLogWriter<W: Write> {
    pub inner: W,
    last_signature: Vec<u8>,
    suppressed_repeats: u64,
    burst_window_ms: u64,
    max_events_per_window: u64,
    clock_ms: MillisClock,
    window_start_ms: u64,
    window_emitted: u64,
    rate_limited_events: u64,
}

impl<W: Write> DeduplicatingLogWriter<W> {
    pub fn new(inner: W) -> Self {
        Self::with_rate_limit(
            inner,
            LOG_BURST_WINDOW_MS,
            LOG_MAX_EVENTS_PER_BURST_WINDOW,
            monotonic_millis,
        )
    }

    pub fn with_rate_limit(
        inner: W,
        burst_window_ms: u64,
        max_events_per_window: u64,
        clock_ms: MillisClock,
    ) -> Self {
        let now_ms = clock_ms();
        Self {
            inner,
            last_signature: Vec::new(),
            suppressed_repeats: 0,
            burst_window_ms: burst_window_ms.max(1),
            max_events_per_window: max_events_per_window.max(1),
            clock_ms,
            window_start_ms: now_ms,
            window_emitted: 0,
            rate_limited_events: 0,
        }
    }

    fn flush_repeat_notice(&mut self) -> std::io::Result<()> {
        if self.suppressed_repeats > 0 {
            let count = self.suppressed_repeats;
            self.suppressed_repeats = 0;
            let notice = format!("[ClipboardX] previous log entry repeated {count} more time(s)\n");
            self.inner.write_all(notice.as_bytes())?;
        }
        Ok(())
    }

    fn flush_rate_limit_notice(&mut self) -> std::io::Result<()> {
        if self.rate_limited_events > 0 {
            let count = self.rate_limited_events;
            self.rate_limited_events = 0;
            let notice =
                format!("[ClipboardX] log burst rate limit reached; suppressed {count} event(s)\n");
            self.inner.write_all(notice.as_bytes())?;
        }
        Ok(())
    }

    fn advance_window_if_elapsed(&mut self) -> std::io::Result<()> {
        let now_ms = (self.clock_ms)();
        if now_ms.saturating_sub(self.window_start_ms) >= self.burst_window_ms {
            self.flush_repeat_notice()?;
            self.flush_rate_limit_notice()?;
            self.window_start_ms = now_ms;
            self.window_emitted = 0;
        }
        Ok(())
    }
}

impl<W: Write> Write for DeduplicatingLogWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let sig = strip_leading_timestamp(buf);
        if !sig.is_empty() && sig == self.last_signature.as_slice() {
            if self.window_emitted >= self.max_events_per_window && self.rate_limited_events > 0 {
                self.rate_limited_events = self.rate_limited_events.saturating_add(1);
            } else {
                self.suppressed_repeats = self.suppressed_repeats.saturating_add(1);
            }
            return Ok(buf.len());
        }

        self.advance_window_if_elapsed()?;

        if self.window_emitted >= self.max_events_per_window {
            let pending_repeats = std::mem::take(&mut self.suppressed_repeats);
            self.rate_limited_events = self
                .rate_limited_events
                .saturating_add(pending_repeats)
                .saturating_add(1);
            self.last_signature.clear();
            self.last_signature.extend_from_slice(sig);
            return Ok(buf.len());
        }

        self.flush_repeat_notice()?;
        self.last_signature.clear();
        self.last_signature.extend_from_slice(sig);
        self.window_emitted = self.window_emitted.saturating_add(1);
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_repeat_notice()?;
        self.flush_rate_limit_notice()?;
        self.inner.flush()
    }
}

fn strip_leading_timestamp(line: &[u8]) -> &[u8] {
    // Skip leading ISO timestamp token (`2026-12-08T...Z `) when comparing consecutive events.
    let trimmed = line.trim_ascii_start();
    if trimmed.len() > 20
        && trimmed[4] == b'-'
        && trimmed[7] == b'-'
        && (trimmed[10] == b'T' || trimmed[10] == b' ')
        && let Some(space_idx) = trimmed.iter().position(|&b| b == b' ')
    {
        return trimmed[space_idx + 1..].trim_ascii();
    }
    trimmed.trim_ascii()
}

type DayProvider = fn() -> (i64, String);

/// Single-authority daily-rolling log sink enforcing per-day file caps across restarts,
/// directory-wide byte ceilings, and UTC midnight rotation with automatic budget reset.
pub struct DiskBoundedRollingLog {
    logs_dir: PathBuf,
    filename_prefix: &'static str,
    owns_directory_budget: bool,
    budget: LogDiskBudget,
    day_provider: DayProvider,
    current_day: i64,
    file: File,
    written_bytes: u64,
    day_truncated: bool,
}

impl DiskBoundedRollingLog {
    #[cfg(test)]
    fn open(logs_dir: &Path, budget: LogDiskBudget, day_provider: DayProvider) -> Option<Self> {
        Self::open_with_options(logs_dir, LOG_FILENAME_PREFIX, true, budget, day_provider)
    }

    fn open_with_options(
        logs_dir: &Path,
        filename_prefix: &'static str,
        owns_directory_budget: bool,
        budget: LogDiskBudget,
        day_provider: DayProvider,
    ) -> Option<Self> {
        fs::create_dir_all(logs_dir).ok()?;
        let (day, date_tag) = day_provider();
        let (file, written_bytes, day_truncated) = open_bounded_day_file_with_options(
            logs_dir,
            filename_prefix,
            &date_tag,
            owns_directory_budget,
            budget,
        )?;
        Some(Self {
            logs_dir: logs_dir.to_path_buf(),
            filename_prefix,
            owns_directory_budget,
            budget,
            day_provider,
            current_day: day,
            file,
            written_bytes,
            day_truncated,
        })
    }

    fn rotate_if_needed(&mut self) {
        let (day, date_tag) = (self.day_provider)();
        if day == self.current_day {
            return;
        }
        let _ = self.file.flush();
        if let Some((next_file, next_written, next_truncated)) = open_bounded_day_file_with_options(
            &self.logs_dir,
            self.filename_prefix,
            &date_tag,
            self.owns_directory_budget,
            self.budget,
        ) {
            self.file = next_file;
            self.current_day = day;
            self.written_bytes = next_written;
            self.day_truncated = next_truncated;
        }
    }
}

impl Write for DiskBoundedRollingLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.rotate_if_needed();
        if self.day_truncated {
            return Ok(buf.len());
        }
        let day_cap = self.budget.effective_day_cap();
        let incoming = buf.len() as u64;
        if self.written_bytes.saturating_add(incoming) > day_cap {
            self.day_truncated = true;
            let _ = self.file.write_all(LOG_TRUNCATED_NOTICE);
            let _ = self.file.flush();
            self.written_bytes = self
                .written_bytes
                .saturating_add(LOG_TRUNCATED_NOTICE.len() as u64);
            return Ok(buf.len());
        }
        let n = self.file.write(buf)?;
        self.written_bytes = self.written_bytes.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

fn reset_oversized_log_file_if_needed(path: &Path, max_tolerated_bytes: u64) {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.is_file()
        && meta.len() > max_tolerated_bytes
        && let Ok(mut reset_file) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
    {
        let _ = reset_file.write_all(LOG_OVERSIZED_RESET_NOTICE);
        let _ = reset_file.flush();
    }
}

fn open_bounded_day_file_with_options(
    logs_dir: &Path,
    filename_prefix: &'static str,
    date_tag: &str,
    owns_directory_budget: bool,
    budget: LogDiskBudget,
) -> Option<(File, u64, bool)> {
    let active_name = format!("{filename_prefix}.{date_tag}");
    let active_path = logs_dir.join(&active_name);
    let day_cap = budget.effective_day_cap();
    let max_tolerated_existing = day_cap.saturating_add(LOG_TRUNCATED_NOTICE.len() as u64);

    // Reset this role's own active daily log if it blew past its cap (e.g. from a legacy
    // unbounded release). Ephemeral workers use their own prefix and never touch daemon logs.
    reset_oversized_log_file_if_needed(&active_path, max_tolerated_existing);

    if owns_directory_budget {
        let ui_today = format!("{UI_WORKER_LOG_FILENAME_PREFIX}.{date_tag}");
        let ui_today_path = logs_dir.join(&ui_today);
        if ui_today_path != active_path {
            reset_oversized_log_file_if_needed(&ui_today_path, max_tolerated_existing);
        }
        let protected = [active_name.as_str(), ui_today.as_str()];
        let _ = enforce_logs_dir_budget_multi(logs_dir, &protected, budget);
    }

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&active_path)
        .ok()?;
    let existing_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let already_capped = existing_len >= day_cap;
    Some((file, existing_len, already_capped))
}

fn is_managed_log_filename(name: &str) -> bool {
    name == LOG_FILENAME_PREFIX
        || name == UI_WORKER_LOG_FILENAME_PREFIX
        || name.starts_with("clipboardx.log.")
        || name.starts_with("clipboardx-ui.log.")
        || name == CRASH_LOG_FILENAME
        || name.ends_with(".log")
}

fn is_daily_log_filename(name: &str) -> bool {
    name.starts_with("clipboardx.log.") || name.starts_with("clipboardx-ui.log.")
}

struct LogFileEntry {
    name: String,
    path: PathBuf,
    size: u64,
    is_daily: bool,
    is_crash: bool,
}

/// Enforces all disk-space invariants under `logs_dir`:
/// 1. Truncates `clipboardx-crash.log` if it exceeds `budget.max_crash_log_bytes`.
/// 2. Deletes any inactive historical log file that individually exceeds `budget.max_bytes_per_day`
///    (reclaiming legacy multi-gigabyte logs even when total file count is below `max_retained_days`).
/// 3. Keeps at most `budget.max_retained_days` daily log files (reserving 1 slot for `active_name`).
/// 4. Deletes oldest inactive logs until `inactive_bytes + reserved_active_bytes <= budget.max_total_bytes`.
///
/// Returns the total bytes reclaimed.
pub fn enforce_logs_dir_budget(
    logs_dir: &Path,
    active_name: Option<&str>,
    budget: LogDiskBudget,
) -> u64 {
    match active_name {
        Some(name) => enforce_logs_dir_budget_multi(logs_dir, &[name], budget),
        None => enforce_logs_dir_budget_multi(logs_dir, &[], budget),
    }
}

fn enforce_logs_dir_budget_multi(
    logs_dir: &Path,
    protected_active_names: &[&str],
    budget: LogDiskBudget,
) -> u64 {
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return 0;
    };

    let day_cap = budget.effective_day_cap();
    let max_tolerated_daily = day_cap.saturating_add(LOG_TRUNCATED_NOTICE.len() as u64);
    let mut reclaimed = 0u64;
    let mut inactive: Vec<LogFileEntry> = Vec::new();
    let mut active_existing_bytes = 0u64;

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_managed_log_filename(&name) {
            continue;
        }
        let size = meta.len();

        if protected_active_names.contains(&name.as_str()) {
            active_existing_bytes = active_existing_bytes.saturating_add(size);
            continue;
        }

        if name == CRASH_LOG_FILENAME {
            if size > budget.max_crash_log_bytes {
                if let Ok(mut f) = OpenOptions::new().write(true).truncate(true).open(&path) {
                    let _ = f.write_all(CRASH_LOG_RESET_NOTICE);
                    let _ = f.flush();
                }
                let next_size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                reclaimed = reclaimed.saturating_add(size.saturating_sub(next_size));
                inactive.push(LogFileEntry {
                    name,
                    path,
                    size: next_size,
                    is_daily: false,
                    is_crash: true,
                });
            } else {
                inactive.push(LogFileEntry {
                    name,
                    path,
                    size,
                    is_daily: false,
                    is_crash: true,
                });
            }
            continue;
        }

        // Immediately evict any legacy or runaway historical file exceeding the per-day ceiling.
        if size > max_tolerated_daily {
            if fs::remove_file(&path).is_ok() {
                reclaimed = reclaimed.saturating_add(size);
            }
            continue;
        }

        inactive.push(LogFileEntry {
            is_daily: is_daily_log_filename(&name),
            is_crash: false,
            name,
            path,
            size,
        });
    }

    // Sort oldest-first: non-daily legacy logs first, then daily logs ascending by YYYY-MM-DD,
    // keeping crash log last so crash diagnostics survive unless total budget requires trimming.
    inactive.sort_by(|a, b| {
        let rank = |e: &LogFileEntry| -> u8 {
            if e.is_crash {
                2
            } else if e.is_daily {
                1
            } else {
                0
            }
        };
        fn date_suffix(name: &str) -> &str {
            name.rsplit('.').next().unwrap_or("")
        }
        rank(a)
            .cmp(&rank(b))
            .then_with(|| date_suffix(&a.name).cmp(date_suffix(&b.name)))
            .then_with(|| a.name.cmp(&b.name))
    });

    // Enforce maximum daily log file count (reserving active slots for today).
    let active_slot_count = protected_active_names.len().min(1);
    let max_inactive_daily = budget.max_retained_days.saturating_sub(active_slot_count);
    let current_inactive_daily = inactive.iter().filter(|e| e.is_daily).count();
    let mut daily_to_drop = current_inactive_daily.saturating_sub(max_inactive_daily);
    if daily_to_drop > 0 {
        inactive.retain(|entry| {
            if entry.is_daily && daily_to_drop > 0 {
                daily_to_drop -= 1;
                if fs::remove_file(&entry.path).is_ok() {
                    reclaimed = reclaimed.saturating_add(entry.size);
                    return false;
                }
            }
            true
        });
    }

    // Enforce aggregate directory byte ceiling. When opening/rotating an active daily file,
    // reserve the full per-day allowance so subsequent writes today can never breach `max_total_bytes`.
    let reserved_active = if !protected_active_names.is_empty() {
        let planned_today = day_cap
            .saturating_mul(protected_active_names.len() as u64)
            .min(budget.max_total_bytes);
        planned_today
            .max(active_existing_bytes)
            .min(budget.max_total_bytes)
    } else {
        0
    };
    let mut total_bytes: u64 = reserved_active.saturating_add(
        inactive
            .iter()
            .map(|e| e.size)
            .fold(0u64, u64::saturating_add),
    );

    for entry in inactive {
        if total_bytes <= budget.max_total_bytes {
            break;
        }
        if fs::remove_file(&entry.path).is_ok() {
            reclaimed = reclaimed.saturating_add(entry.size);
            total_bytes = total_bytes.saturating_sub(entry.size);
        }
    }

    reclaimed
}

/// Prunes inactive historical logs and oversized crash logs under `logs_dir` using the default
/// [`LogDiskBudget`] without disturbing today's actively opened daily log handle.
pub fn prune_inactive_logs_to_budget(logs_dir: &Path) -> u64 {
    let (_, date_tag) = current_utc_day_and_tag();
    let primary_today = format!("{LOG_FILENAME_PREFIX}.{date_tag}");
    let ui_today = format!("{UI_WORKER_LOG_FILENAME_PREFIX}.{date_tag}");
    enforce_logs_dir_budget_multi(
        logs_dir,
        &[primary_today.as_str(), ui_today.as_str()],
        LogDiskBudget::default(),
    )
}

fn current_utc_day_and_tag() -> (i64, String) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let (y, m, d) = civil_date_from_days(days);
    (days, format!("{y:04}-{m:02}-{d:02}"))
}

fn civil_date_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

type SharedSink = Arc<Mutex<RedactingLogWriter<DeduplicatingLogWriter<DiskBoundedRollingLog>>>>;

#[derive(Clone)]
struct SharedMakeWriter(SharedSink);

/// Per-event buffered writer that assembles all `tracing_subscriber::fmt` write fragments
/// for a single log record locally and commits them under one mutex acquisition on flush/drop,
/// preventing multi-threaded line interleaving that could split home paths past redaction.
struct BufferedAtomicSinkGuard {
    sink: SharedSink,
    buf: Vec<u8>,
}

impl BufferedAtomicSinkGuard {
    fn commit_buffered(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let res = match self.sink.lock() {
            Ok(mut guard) => guard.write_all(&self.buf),
            Err(_) => Ok(()),
        };
        self.buf.clear();
        res
    }
}

impl Write for BufferedAtomicSinkGuard {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(buf);
        if self.buf.len() >= MAX_REDACT_LINE_BUFFER_BYTES {
            self.commit_buffered()?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.commit_buffered()?;
        match self.sink.lock() {
            Ok(mut guard) => guard.flush(),
            Err(_) => Ok(()),
        }
    }
}

impl Drop for BufferedAtomicSinkGuard {
    fn drop(&mut self) {
        let _ = self.commit_buffered();
    }
}

impl<'a> MakeWriter<'a> for SharedMakeWriter {
    type Writer = BufferedAtomicSinkGuard;

    fn make_writer(&'a self) -> Self::Writer {
        BufferedAtomicSinkGuard {
            sink: Arc::clone(&self.0),
            buf: Vec::with_capacity(256),
        }
    }
}

/// RAII flush guard flushing buffered repeat counts when `main` exits.
pub struct LogFlushGuard(SharedSink);

impl Drop for LogFlushGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.0.lock() {
            let _ = guard.flush();
        }
    }
}

/// Builds a daily-rolling, home-path-redacted, deduplicating, disk-budget-bounded log sink under `logs_dir`.
pub fn build_rolling_log_sink(logs_dir: &Path) -> Option<LogFlushGuard> {
    let rolling = DiskBoundedRollingLog::open_with_options(
        logs_dir,
        LOG_FILENAME_PREFIX,
        true,
        LogDiskBudget {
            max_bytes_per_day: MAX_LOG_BYTES_PER_DAY,
            max_total_bytes: MAX_TOTAL_LOG_BYTES,
            max_retained_days: MAX_RETAINED_DAILY_LOGS,
            max_crash_log_bytes: MAX_CRASH_LOG_BYTES,
        },
        current_utc_day_and_tag,
    )?;
    let dedup = DeduplicatingLogWriter::new(rolling);
    let redacting = RedactingLogWriter::new(dedup);
    Some(LogFlushGuard(Arc::new(Mutex::new(redacting))))
}

/// Initializes process-wide `tracing` file logging and installs the privacy-sanitized panic hook
/// using the default resolved [`AppPaths`].
pub fn init_logging() -> Option<LogFlushGuard> {
    let paths = AppPaths::resolve_default().ok()?;
    init_logging_at(&paths.logs_dir)
}

/// Default `tracing_subscriber` filter directive keeping third-party crates at `warn`,
/// preserving `info` diagnostics for all ClipboardX crates and binaries, and silencing
/// high-noise graphics and D-Bus teardown internals to `error`.
pub const fn default_log_filter_directive() -> &'static str {
    concat!(
        "warn,",
        "clipboardx=info,",
        "cbx_app=info,cbx_host=info,cbx_domain=info,cbx_engine=info,cbx_storage=info,",
        "cbx_ocr=info,cbx_updater=info,cbx_sync=info,cbx_shell_fsm=info,cbx_ui_primitives=info,",
        "cbx_platform=info,cbx_platform_shared=info,",
        "cbx_platform_win=info,cbx_platform_macos=info,cbx_platform_linux=info,",
        "zbus::message_stream=error,zbus::connection=error,",
        "wgpu_core=error,wgpu_hal=error,naga=error,blade_graphics=error,cosmic_text=error"
    )
}

/// Builds the default [`EnvFilter`] used when `RUST_LOG` is unset.
pub fn build_default_log_filter() -> EnvFilter {
    EnvFilter::new(default_log_filter_directive())
}

/// Initializes process-wide `tracing` file logging and the sanitized panic hook under `logs_dir`.
pub fn init_logging_at(logs_dir: &Path) -> Option<LogFlushGuard> {
    let guard = build_rolling_log_sink(logs_dir)?;
    let writer = SharedMakeWriter(Arc::clone(&guard.0));
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| build_default_log_filter());

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer),
        )
        .try_init();

    install_sanitized_panic_hook(logs_dir.to_path_buf());
    Some(guard)
}

/// Formats a crash record keeping only static string literals and redacting dynamic heap strings
/// so clipboard text, vault titles, or window titles never leak into crash logs.
pub fn format_sanitized_panic_record(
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
        msg.chars()
            .take(160)
            .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
            .collect()
    } else if is_dynamic_string {
        "<redacted dynamic panic payload>".to_owned()
    } else {
        "<non-string panic payload>".to_owned()
    };
    let raw_record =
        format!("ts={epoch_secs} thread={thread_name} location={loc} reason={summary}\n");
    redact_home_paths(&raw_record)
}

/// Installs a panic hook writing sanitized crash records to stderr and `logs/clipboardx-crash.log`.
pub fn install_sanitized_panic_hook(logs_dir: PathBuf) {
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

        let redacted_loc = location
            .map(|(f, l, c)| redact_home_paths(&format!("{f}:{l}:{c}")))
            .unwrap_or_else(|| "unknown:0:0".to_owned());
        tracing::error!(
            thread = thread_name,
            location = %redacted_loc,
            "ClipboardX encountered an unrecoverable panic"
        );

        let crash_path = logs_dir.join("clipboardx-crash.log");
        let _ = fs::create_dir_all(&logs_dir);
        let reset_file = fs::metadata(&crash_path)
            .map(|m| m.len() >= MAX_CRASH_LOG_BYTES)
            .unwrap_or(false);
        let open_res = OpenOptions::new()
            .create(true)
            .write(true)
            .append(!reset_file)
            .truncate(reset_file)
            .open(&crash_path);
        if let Ok(mut file) = open_res {
            let _ = file.write_all(record.as_bytes());
            let _ = file.flush();
        }
        // The default hook prints the original payload. Emit the same safe record to stderr.
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(record.as_bytes());
        if let Ok(mode) = std::env::var("RUST_BACKTRACE")
            && matches!(mode.as_str(), "1" | "full")
        {
            let backtrace = std::backtrace::Backtrace::force_capture();
            let rendered = if mode == "full" {
                format!("{backtrace:#}")
            } else {
                backtrace.to_string()
            };
            let _ = writeln!(stderr, "stack backtrace:\n{}", redact_home_paths(&rendered));
        }
    }));
}

#[cfg(test)]
#[path = "logging_tests.rs"]
mod tests;
