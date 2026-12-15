//! Zero-privacy-leakage runtime environment diagnostic report (`clipboardx --diagnose`).
//!
//! Inspects live OS capabilities, tray/autostart integration probes, native OCR availability,
//! serial-free monitor work-area geometry, 16-byte database file headers (never opening SQLite
//! connections or reading user records), sanitized environment booleans, and the 30 most recent
//! home-path-redacted `WARN`/`ERROR` log entries.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use cbx_engine::{AppPaths, DataDirSource};
use cbx_model::{
    CapabilityState, ClipboardAccessPermission, ClipboardWatchMode, DisplaySession,
    PlatformCapabilities, ScreenRect, SecretStorePolicy,
};
use cbx_platform::PlatformBundle;
use serde::Serialize;

use crate::logging::redact_home_paths;

const SQLITE3_PLAINTEXT_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const MAX_RECENT_DIAGNOSTIC_LOG_LINES: usize = 30;
const MAX_LOG_TAIL_READ_BYTES: u64 = 256 * 1024;
const MAX_DIAGNOSTIC_LOG_LINE_CHARS: usize = 512;
const MAX_ENV_LABEL_CHARS: usize = 64;

/// Read-only 16-byte header classification of a local database file without opening SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DatabaseFileDiagnostic {
    pub exists: bool,
    pub byte_size: u64,
    pub header_format: &'static str,
}

/// Seven structured platform capability projections included in [`DiagnosticReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagnosticCapabilities {
    pub auto_paste: CapabilityState,
    pub clipboard_watch: CapabilityState,
    pub global_hotkey: CapabilityState,
    pub native_drag: CapabilityState,
    pub foreground_caret: CapabilityState,
    pub capture_protection: CapabilityState,
    pub secret_store: CapabilityState,
}

impl DiagnosticCapabilities {
    pub const fn from_platform(caps: &PlatformCapabilities) -> Self {
        Self {
            auto_paste: caps.auto_paste_state(),
            clipboard_watch: caps.clipboard_watch_state(),
            global_hotkey: caps.global_hotkey_state(),
            native_drag: caps.native_drag_state(),
            foreground_caret: caps.foreground_caret_state(),
            capture_protection: caps.capture_protection_state(),
            secret_store: caps.secret_store_state(),
        }
    }
}

/// Live probe result for the OS built-in native OCR provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NativeOcrDiagnostic {
    pub provider_id: String,
    pub display_name: String,
    pub available: bool,
}

/// Serial-number-free monitor work-area geometry entry in physical screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MonitorGeometryDiagnostic {
    pub index: usize,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub width: i32,
    pub height: i32,
}

impl MonitorGeometryDiagnostic {
    pub const fn from_rect(index: usize, rect: ScreenRect) -> Self {
        let (left, top, right, bottom) = rect;
        Self {
            index,
            left,
            top,
            right,
            bottom,
            width: right.saturating_sub(left),
            height: bottom.saturating_sub(top),
        }
    }
}

/// Privacy-safe summary of desktop session and container environment variables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnvironmentSummaryDiagnostic {
    pub xdg_session_type: Option<String>,
    pub xdg_current_desktop: Option<String>,
    pub has_wayland_display: bool,
    pub has_x11_display: bool,
    pub has_dbus_session_bus: bool,
    pub in_appimage: bool,
    pub in_flatpak: bool,
}

impl EnvironmentSummaryDiagnostic {
    pub fn from_process() -> Self {
        Self::from_lookup(
            |key| std::env::var_os(key),
            Path::new("/.flatpak-info").is_file(),
        )
    }

    pub fn from_lookup(
        get_env: impl Fn(&str) -> Option<OsString>,
        flatpak_info_exists: bool,
    ) -> Self {
        let non_empty = |key: &str| get_env(key).is_some_and(|v| !v.is_empty());
        let clean_label = |key: &str| -> Option<String> {
            let raw = get_env(key)?;
            let text = raw.to_string_lossy();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            let redacted = redact_home_paths(trimmed);
            let bounded: String = redacted
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_ENV_LABEL_CHARS)
                .collect();
            (!bounded.is_empty()).then_some(bounded)
        };

        Self {
            xdg_session_type: clean_label("XDG_SESSION_TYPE"),
            xdg_current_desktop: clean_label("XDG_CURRENT_DESKTOP"),
            has_wayland_display: non_empty("WAYLAND_DISPLAY"),
            has_x11_display: non_empty("DISPLAY"),
            has_dbus_session_bus: non_empty("DBUS_SESSION_BUS_ADDRESS"),
            in_appimage: non_empty("APPIMAGE"),
            in_flatpak: non_empty("FLATPAK_ID") || flatpak_info_exists,
        }
    }
}

/// Complete privacy-preserving environment diagnostic snapshot suitable for GitHub Bug Reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagnosticReport {
    pub version: &'static str,
    pub os: &'static str,
    pub arch: &'static str,
    pub session: DisplaySession,
    pub clipboard_watch_mode: ClipboardWatchMode,
    pub clipboard_access_permission: ClipboardAccessPermission,
    pub secret_store_policy: SecretStorePolicy,
    pub capabilities: DiagnosticCapabilities,
    pub has_tray_session_bus: bool,
    pub launch_at_startup_approved: Option<bool>,
    pub native_ocr: NativeOcrDiagnostic,
    pub monitors: Vec<MonitorGeometryDiagnostic>,
    pub history_db: DatabaseFileDiagnostic,
    pub vault_db: DatabaseFileDiagnostic,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_dir_source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_hotkey_issue: Option<String>,
    pub env: EnvironmentSummaryDiagnostic,
    pub recent_warn_error_logs: Vec<String>,
}

const fn data_dir_source_label(source: DataDirSource) -> &'static str {
    match source {
        DataDirSource::CliArg => "CliArg",
        DataDirSource::EnvVar => "EnvVar",
        DataDirSource::Portable => "Portable",
        DataDirSource::CustomPointer => "CustomPointer",
        DataDirSource::OsDefault => "OsDefault",
    }
}

fn sanitize_diagnostic_issue(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let redacted = redact_home_paths(trimmed);
    let bounded: String = redacted
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_DIAGNOSTIC_LOG_LINE_CHARS)
        .collect();
    (!bounded.is_empty()).then_some(bounded)
}

/// Inspects at most the first 16 bytes of a database file on disk without opening SQLite.
pub fn inspect_database_file(path: &Path) -> DatabaseFileDiagnostic {
    let Ok(meta) = fs::metadata(path) else {
        return DatabaseFileDiagnostic {
            exists: false,
            byte_size: 0,
            header_format: "NotCreated",
        };
    };
    if !meta.is_file() {
        return DatabaseFileDiagnostic {
            exists: false,
            byte_size: 0,
            header_format: "NotCreated",
        };
    }
    let byte_size = meta.len();
    if byte_size == 0 {
        return DatabaseFileDiagnostic {
            exists: true,
            byte_size: 0,
            header_format: "Empty",
        };
    }

    let mut header = [0u8; 16];
    let mut read_len = 0usize;
    if let Ok(file) = File::open(path) {
        let mut head_reader = file.take(16);
        let mut buf = Vec::with_capacity(16);
        if head_reader.read_to_end(&mut buf).is_ok() {
            read_len = buf.len().min(16);
            header[..read_len].copy_from_slice(&buf[..read_len]);
        }
    }

    let header_format = if read_len == 16 && &header == SQLITE3_PLAINTEXT_MAGIC {
        "PlaintextSqlite3"
    } else {
        "EncryptedOrCustomHeader"
    };

    DatabaseFileDiagnostic {
        exists: true,
        byte_size,
        header_format,
    }
}

fn is_warn_or_error_log_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed.contains(" WARN ")
        || trimmed.contains(" ERROR ")
        || trimmed.starts_with("WARN ")
        || trimmed.starts_with("ERROR ")
        || (trimmed.starts_with("ts=") && trimmed.contains("reason="))
}

fn read_bounded_log_tail(path: &Path) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len > MAX_LOG_TAIL_READ_BYTES {
        let offset = len.saturating_sub(MAX_LOG_TAIL_READ_BYTES);
        let _ = file.seek(SeekFrom::Start(offset));
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_LOG_TAIL_READ_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return String::new();
    }
    let raw = String::from_utf8_lossy(&bytes);
    if len > MAX_LOG_TAIL_READ_BYTES
        && let Some((_, after_partial_first_line)) = raw.split_once('\n')
    {
        return after_partial_first_line.to_owned();
    }
    raw.into_owned()
}

/// Collects up to `max_lines` most recent `WARN`/`ERROR` log entries from `logs_dir`,
/// applying [`redact_home_paths`] to every line.
pub fn collect_recent_warn_error_logs(logs_dir: &Path, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return Vec::new();
    };

    let mut daily_files: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            let is_daily =
                name.starts_with("clipboardx.log.") || name.starts_with("clipboardx-ui.log.");
            (path.is_file() && is_daily).then_some(path)
        })
        .collect();
    daily_files.sort_by(|a, b| {
        let key = |p: &Path| {
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let date = name.rsplit('.').next().unwrap_or("");
            (date.to_owned(), name.to_owned())
        };
        key(a).cmp(&key(b))
    });

    let crash_path = logs_dir.join("clipboardx-crash.log");
    if crash_path.is_file() {
        daily_files.push(crash_path);
    }

    let mut collected_newest_first: Vec<String> = Vec::with_capacity(max_lines);
    for file_path in daily_files.iter().rev() {
        let text = read_bounded_log_tail(file_path);
        for line in text.lines().rev() {
            if is_warn_or_error_log_line(line) {
                let redacted = redact_home_paths(line.trim_end());
                let bounded: String = redacted
                    .chars()
                    .take(MAX_DIAGNOSTIC_LOG_LINE_CHARS)
                    .collect();
                collected_newest_first.push(bounded);
                if collected_newest_first.len() >= max_lines {
                    break;
                }
            }
        }
        if collected_newest_first.len() >= max_lines {
            break;
        }
    }

    collected_newest_first.reverse();
    collected_newest_first
}

/// Builds a full zero-privacy-leakage [`DiagnosticReport`] from live platform probes and disk headers.
pub fn collect_diagnostic_report(
    platform: &PlatformBundle,
    paths: Option<&AppPaths>,
) -> DiagnosticReport {
    collect_diagnostic_report_with_runtime_context(platform, paths, None)
}

/// Builds a [`DiagnosticReport`] enriched with live in-process hotkey conflict diagnostics.
pub fn collect_diagnostic_report_with_runtime_context(
    platform: &PlatformBundle,
    paths: Option<&AppPaths>,
    last_hotkey_issue: Option<&str>,
) -> DiagnosticReport {
    let caps = platform.capabilities();
    let native_ocr_provider = platform.system.native_ocr_provider();
    let monitors = platform
        .display
        .all_monitor_work_areas()
        .into_iter()
        .enumerate()
        .map(|(idx, rect)| MonitorGeometryDiagnostic::from_rect(idx, rect))
        .collect();

    let (history_db, vault_db, recent_warn_error_logs) = match paths {
        Some(p) => (
            inspect_database_file(&p.history_db_path),
            inspect_database_file(&p.vault_db_path),
            collect_recent_warn_error_logs(&p.logs_dir, MAX_RECENT_DIAGNOSTIC_LOG_LINES),
        ),
        None => (
            DatabaseFileDiagnostic {
                exists: false,
                byte_size: 0,
                header_format: "NotCreated",
            },
            DatabaseFileDiagnostic {
                exists: false,
                byte_size: 0,
                header_format: "NotCreated",
            },
            Vec::new(),
        ),
    };

    DiagnosticReport {
        version: env!("CARGO_PKG_VERSION"),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        session: caps.session,
        clipboard_watch_mode: caps.clipboard_watch_mode,
        clipboard_access_permission: caps.clipboard_access_permission,
        secret_store_policy: caps.secret_store_policy,
        capabilities: DiagnosticCapabilities::from_platform(&caps),
        has_tray_session_bus: platform.desktop.has_tray_session_bus(),
        launch_at_startup_approved: platform.desktop.is_launch_at_startup_approved(),
        native_ocr: NativeOcrDiagnostic {
            provider_id: native_ocr_provider.id().to_owned(),
            display_name: native_ocr_provider.display_name().to_owned(),
            available: native_ocr_provider.is_available(),
        },
        monitors,
        history_db,
        vault_db,
        data_dir_source: paths.map(|p| data_dir_source_label(p.source)),
        last_hotkey_issue: last_hotkey_issue.and_then(sanitize_diagnostic_issue),
        env: EnvironmentSummaryDiagnostic::from_process(),
        recent_warn_error_logs,
    }
}

/// Formats `report` as a fenced Markdown JSON block ready to paste into a GitHub Issue.
pub fn format_diagnostic_markdown(report: &DiagnosticReport) -> String {
    let pretty = serde_json::to_string_pretty(report).unwrap_or_else(|_| "{}".to_owned());
    format!("```json\n{pretty}\n```")
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_diag_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "cbx_diag_test_{tag}_{}_{nanos}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn inspect_database_file_classifies_headers_without_opening_sqlite() {
        let dir = temp_diag_dir("db_headers");

        let missing = inspect_database_file(&dir.join("missing.db"));
        assert!(!missing.exists);
        assert_eq!(missing.byte_size, 0);
        assert_eq!(missing.header_format, "NotCreated");

        let empty_path = dir.join("empty.db");
        assert!(fs::write(&empty_path, b"").is_ok());
        let empty = inspect_database_file(&empty_path);
        assert!(empty.exists);
        assert_eq!(empty.byte_size, 0);
        assert_eq!(empty.header_format, "Empty");

        let plain_path = dir.join("history.db");
        let mut plain_bytes = Vec::from(&b"SQLite format 3\0"[..]);
        plain_bytes.extend_from_slice(&[0u8; 84]);
        assert!(fs::write(&plain_path, &plain_bytes).is_ok());
        let plain = inspect_database_file(&plain_path);
        assert!(plain.exists);
        assert_eq!(plain.byte_size, 100);
        assert_eq!(plain.header_format, "PlaintextSqlite3");

        let enc_path = dir.join("vault.db");
        assert!(fs::write(&enc_path, [0x9F_u8; 64]).is_ok());
        let enc = inspect_database_file(&enc_path);
        assert!(enc.exists);
        assert_eq!(enc.byte_size, 64);
        assert_eq!(enc.header_format, "EncryptedOrCustomHeader");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_recent_warn_error_logs_filters_levels_caps_count_and_redacts_home() {
        let dir = temp_diag_dir("logs");
        let mut day1 = String::new();
        day1.push_str("2026-12-07T10:00:00Z INFO startup ok at /home/alice/.local/share\n");
        for idx in 0..20 {
            day1.push_str(&format!(
                "2026-12-07T10:01:{idx:02}Z WARN retry #{idx} in /home/alice/clipboardx\n"
            ));
        }
        assert!(fs::write(dir.join("clipboardx.log.2026-12-07"), day1).is_ok());

        let mut day2 = String::new();
        day2.push_str("2026-12-08T08:00:00Z DEBUG ignored line\n");
        for idx in 20..35 {
            day2.push_str(&format!(
                "2026-12-08T08:02:{idx:02}Z ERROR failure #{idx} at C:\\Users\\Bob\\AppData\\Local\\ClipboardX\n"
            ));
        }
        assert!(fs::write(dir.join("clipboardx.log.2026-12-08"), day2).is_ok());
        assert!(
            fs::write(
                dir.join("clipboardx-ui.log.2026-12-08"),
                "2026-12-08T08:05:00Z ERROR ui worker notice in /Users/Carol/Library\n",
            )
            .is_ok()
        );

        let lines = collect_recent_warn_error_logs(&dir, 30);
        assert_eq!(lines.len(), 30);
        assert!(lines.iter().any(|l| l.contains("ui worker notice")));
        assert!(lines.iter().any(|l| l.contains("failure #34")));
        for line in &lines {
            assert!(!line.contains("alice"));
            assert!(!line.contains("Bob"));
            assert!(!line.contains("Carol"));
            assert!(line.contains("<HOME>"));
            assert!(!line.contains("INFO"));
            assert!(!line.contains("DEBUG"));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn environment_summary_and_markdown_formatter_emit_valid_privacy_safe_json() {
        let env_summary = EnvironmentSummaryDiagnostic::from_lookup(
            |key| match key {
                "XDG_SESSION_TYPE" => Some(OsString::from("wayland")),
                "XDG_CURRENT_DESKTOP" => Some(OsString::from("KDE")),
                "WAYLAND_DISPLAY" => Some(OsString::from("wayland-0")),
                "DBUS_SESSION_BUS_ADDRESS" => Some(OsString::from("unix:path=/run/user/1000/bus")),
                _ => None,
            },
            true,
        );
        assert_eq!(env_summary.xdg_session_type.as_deref(), Some("wayland"));
        assert_eq!(env_summary.xdg_current_desktop.as_deref(), Some("KDE"));
        assert!(env_summary.has_wayland_display);
        assert!(!env_summary.has_x11_display);
        assert!(env_summary.has_dbus_session_bus);
        assert!(!env_summary.in_appimage);
        assert!(env_summary.in_flatpak);

        let caps = PlatformCapabilities::linux_wayland(
            true,
            ClipboardWatchMode::WaylandDataControlPolling,
        )
        .with_portal_global_shortcuts(true);
        let report = DiagnosticReport {
            version: "0.8.0-alpha.1",
            os: "linux",
            arch: "x86_64",
            session: caps.session,
            clipboard_watch_mode: caps.clipboard_watch_mode,
            clipboard_access_permission: caps.clipboard_access_permission,
            secret_store_policy: caps.secret_store_policy,
            capabilities: DiagnosticCapabilities::from_platform(&caps),
            has_tray_session_bus: true,
            launch_at_startup_approved: None,
            native_ocr: NativeOcrDiagnostic {
                provider_id: "native.unavailable".to_owned(),
                display_name: "Native OS OCR Unavailable".to_owned(),
                available: false,
            },
            monitors: vec![MonitorGeometryDiagnostic::from_rect(0, (0, 0, 2560, 1440))],
            history_db: DatabaseFileDiagnostic {
                exists: true,
                byte_size: 4096,
                header_format: "PlaintextSqlite3",
            },
            vault_db: DatabaseFileDiagnostic {
                exists: true,
                byte_size: 8192,
                header_format: "EncryptedOrCustomHeader",
            },
            data_dir_source: Some("CustomOverride"),
            last_hotkey_issue: sanitize_diagnostic_issue(
                "Cmd+Shift+V: shortcut occupied at /Users/alice/Library",
            ),
            env: env_summary,
            recent_warn_error_logs: vec![
                "2026-12-08T09:00:00Z WARN fallback in <HOME>/.local/share/clipboardx".to_owned(),
            ],
        };

        let md = format_diagnostic_markdown(&report);
        assert!(md.starts_with("```json\n"));
        assert!(md.ends_with("\n```"));
        let json_body = md.trim_start_matches("```json\n").trim_end_matches("\n```");
        let parsed: Option<serde_json::Value> = serde_json::from_str(json_body).ok();
        assert!(parsed.is_some());
        if let Some(val) = parsed {
            assert_eq!(val["version"], "0.8.0-alpha.1");
            assert_eq!(val["history_db"]["header_format"], "PlaintextSqlite3");
            assert_eq!(val["vault_db"]["header_format"], "EncryptedOrCustomHeader");
            assert_eq!(val["data_dir_source"], "CustomOverride");
            assert!(
                val["last_hotkey_issue"]
                    .as_str()
                    .is_some_and(|s| !s.contains("alice") && s.contains("<HOME>"))
            );
            assert_eq!(val["monitors"][0]["width"], 2560);
            assert_eq!(val["monitors"][0]["height"], 1440);
            assert_eq!(
                val["capabilities"]["global_hotkey"]["Degraded"]["reason"],
                "RequiresPortalPermission"
            );
        }
    }
}
