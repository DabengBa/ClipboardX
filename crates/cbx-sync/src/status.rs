//! Privacy-safe cross-process persistence for the latest E2EE WebDAV synchronization outcome.
//!
//! Stores only sanitized summary counters, timestamps, trigger source, and truncated error
//! reasons inside `<data_dir>/webdav_sync_status.json` (never credentials, URLs with secrets,
//! or clipboard content) so both the app and `--sync-webdav-once` runs
//! can surface accurate background sync health in Settings.

use cbx_domain::{SyncCompletionStatus, SyncRunReport, WebDavSyncStatusRecord, WebDavSyncTrigger};
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::SyncError;

/// Filename persisted inside `data_dir` holding the latest sanitized WebDAV sync summary.
pub const WEBDAV_SYNC_STATUS_FILENAME: &str = "webdav_sync_status.json";

const MAX_SANITIZED_ERROR_CHARS: usize = 240;

/// Builds a sync status record for a completed or partial-progress run without misreporting
/// budget-truncated or replay-incomplete cycles as fully completed.
pub fn sync_record_from_success(
    now_ms: i64,
    trigger: WebDavSyncTrigger,
    report: SyncRunReport,
) -> WebDavSyncStatusRecord {
    sync_record_from_report(None, now_ms, trigger, report)
}

/// Builds a sync status record for a completed or partial-progress run while preserving the
/// previous `last_success_at_ms` whenever remaining batches or replays are still pending.
pub fn sync_record_from_report(
    previous: Option<&WebDavSyncStatusRecord>,
    now_ms: i64,
    trigger: WebDavSyncTrigger,
    report: SyncRunReport,
) -> WebDavSyncStatusRecord {
    let last_success_at_ms = if report.is_complete() {
        Some(now_ms)
    } else {
        previous.and_then(|p| p.last_success_at_ms)
    };
    WebDavSyncStatusRecord {
        last_attempt_at_ms: now_ms,
        last_success_at_ms,
        pushed_events: report.pushed_events,
        pulled_events: report.pulled_events,
        pushed_blobs: report.pushed_blobs,
        pulled_blobs: report.pulled_blobs,
        last_error: None,
        rate_limited_until_ms: None,
        trigger,
        completion_status: report.status,
        has_more_pending: report.has_more_pending || report.replay_remaining,
    }
}

/// Builds a failed sync record while retaining the previous `last_success_at_ms` timestamp.
pub fn sync_record_from_failure(
    previous: Option<&WebDavSyncStatusRecord>,
    now_ms: i64,
    trigger: WebDavSyncTrigger,
    raw_error: &str,
) -> WebDavSyncStatusRecord {
    sync_record_from_failure_with_rate_limit(previous, now_ms, trigger, raw_error, None)
}

/// Builds a failed sync record with an optional server-requested `Retry-After` cooldown deadline.
pub fn sync_record_from_failure_with_rate_limit(
    previous: Option<&WebDavSyncStatusRecord>,
    now_ms: i64,
    trigger: WebDavSyncTrigger,
    raw_error: &str,
    retry_after_secs: Option<u64>,
) -> WebDavSyncStatusRecord {
    let rate_limited_until_ms = retry_after_secs.map(|secs| {
        let delta = i64::try_from(secs.saturating_mul(1_000)).unwrap_or(i64::MAX);
        now_ms.saturating_add(delta)
    });
    WebDavSyncStatusRecord {
        last_attempt_at_ms: now_ms,
        last_success_at_ms: previous.and_then(|p| p.last_success_at_ms),
        pushed_events: 0,
        pulled_events: 0,
        pushed_blobs: 0,
        pulled_blobs: 0,
        last_error: Some(sanitize_sync_error_summary(raw_error)),
        rate_limited_until_ms,
        trigger,
        completion_status: SyncCompletionStatus::Failed,
        has_more_pending: previous.is_some_and(|p| p.has_more_pending),
    }
}

/// Strips control characters, redacts basic-auth URL credentials if present, and bounds length.
pub fn sanitize_sync_error_summary(raw: &str) -> String {
    let single_line: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let redacted = redact_url_userinfo(&single_line);
    let collapsed: String = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for ch in collapsed.chars().take(MAX_SANITIZED_ERROR_CHARS) {
        out.push(ch);
    }
    if collapsed.chars().count() > MAX_SANITIZED_ERROR_CHARS {
        out.push('…');
    }
    if out.is_empty() {
        "WebDAV sync failed".to_owned()
    } else {
        out
    }
}

fn redact_url_userinfo(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(scheme_pos) = rest.find("://") {
        let after_scheme = scheme_pos + 3;
        result.push_str(&rest[..after_scheme]);
        let tail = &rest[after_scheme..];
        let authority_end = tail
            .find(|ch: char| ch == '/' || ch == '?' || ch == '#' || ch.is_whitespace())
            .unwrap_or(tail.len());
        let authority = &tail[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            result.push_str("[redacted]@");
            result.push_str(&authority[at_pos + 1..]);
        } else {
            result.push_str(authority);
        }
        rest = &tail[authority_end..];
    }
    result.push_str(rest);
    result
}

/// Resolves `<data_dir>/webdav_sync_status.json`.
pub fn webdav_sync_status_path(data_dir: &Path) -> PathBuf {
    data_dir.join(WEBDAV_SYNC_STATUS_FILENAME)
}

/// Loads the latest persisted [`WebDavSyncStatusRecord`] from `data_dir`, returning `None`
/// if absent or malformed.
pub fn load_webdav_sync_status(data_dir: &Path) -> Option<WebDavSyncStatusRecord> {
    let raw = fs::read_to_string(webdav_sync_status_path(data_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Extracts the server-specified `Retry-After` cooldown seconds from a [`SyncError::RateLimited`].
pub const fn extract_rate_limit_secs(err: &SyncError) -> Option<u64> {
    match err {
        SyncError::RateLimited {
            retry_after_secs, ..
        } => Some(*retry_after_secs),
        _ => None,
    }
}

/// Result of recording and persisting a WebDAV sync outcome to `<data_dir>/webdav_sync_status.json`.
#[derive(Debug, Clone)]
pub struct PersistSyncStatusOutcome {
    pub record: WebDavSyncStatusRecord,
    pub rate_limit_secs: Option<u64>,
    /// Populated when persisting the updated status file to disk failed so callers can log or
    /// alert instead of silently leaving stale status files on disk.
    pub persist_error: Option<String>,
}

/// Builds and atomically persists a sanitized [`WebDavSyncStatusRecord`] for either a succeeded
/// or failed WebDAV sync attempt.
///
/// When saving a failure record fails, removes any stale prior status file if possible so a
/// subsequent UI process never misreads an outdated previous success as the latest sync outcome.
pub fn persist_webdav_sync_outcome(
    data_dir: &Path,
    previous: Option<&WebDavSyncStatusRecord>,
    now_ms: i64,
    trigger: WebDavSyncTrigger,
    result: Result<SyncRunReport, &SyncError>,
) -> PersistSyncStatusOutcome {
    let failure = result.as_ref().err().map(|err| {
        (
            err.to_string(),
            extract_rate_limit_secs(err),
            err.completion_status(),
        )
    });
    persist_webdav_sync_attempt(
        data_dir,
        previous,
        now_ms,
        trigger,
        result.ok(),
        failure
            .as_ref()
            .map(|(message, rl, status)| (message.as_str(), *rl, *status)),
    )
}

/// Same as [`persist_webdav_sync_outcome`] for a run whose failure was already reduced to its
/// message and optional `Retry-After` seconds, e.g. after crossing to the UI thread.
pub fn persist_webdav_sync_attempt(
    data_dir: &Path,
    previous: Option<&WebDavSyncStatusRecord>,
    now_ms: i64,
    trigger: WebDavSyncTrigger,
    report: Option<SyncRunReport>,
    failure: Option<(&str, Option<u64>, SyncCompletionStatus)>,
) -> PersistSyncStatusOutcome {
    let is_failure = failure.is_some();
    let (record, rate_limit_secs) = match failure {
        None => {
            let report = report.unwrap_or_default();
            let loaded_prev = if !report.is_complete() && previous.is_none() {
                load_webdav_sync_status(data_dir)
            } else {
                None
            };
            let prev_ref = previous.or(loaded_prev.as_ref());
            (
                sync_record_from_report(prev_ref, now_ms, trigger, report),
                None,
            )
        }
        Some((message, rl, status)) => {
            let loaded_prev = if previous.is_none() {
                load_webdav_sync_status(data_dir)
            } else {
                None
            };
            let prev_ref = previous.or(loaded_prev.as_ref());
            let mut record =
                sync_record_from_failure_with_rate_limit(prev_ref, now_ms, trigger, message, rl);
            record.completion_status = status;
            record.has_more_pending |= matches!(
                status,
                SyncCompletionStatus::ReconciliationRequired | SyncCompletionStatus::Busy
            );
            (record, rl)
        }
    };
    let persist_error = match save_webdav_sync_status(data_dir, &record) {
        Ok(()) => None,
        Err(err) => {
            if is_failure {
                // Best-effort clear stale success file so future UI launches do not display an
                // obsolete success status after a failed sync whose status write also failed.
                let _ = fs::remove_file(webdav_sync_status_path(data_dir));
            }
            Some(err.to_string())
        }
    };
    PersistSyncStatusOutcome {
        record,
        rate_limit_secs,
        persist_error,
    }
}

/// Atomically persists `record` to `<data_dir>/webdav_sync_status.json` using crash-safe temp
/// file sync and retryable replace semantics across Windows/macOS/Linux.
pub fn save_webdav_sync_status(
    data_dir: &Path,
    record: &WebDavSyncStatusRecord,
) -> std::io::Result<()> {
    fs::create_dir_all(data_dir)?;
    let target = webdav_sync_status_path(data_dir);
    let bytes = serde_json::to_vec_pretty(record)
        .map_err(|err| std::io::Error::other(format!("serialize sync status: {err}")))?;
    cbx_config::write_bytes_atomic(&target, &bytes)
        .map_err(|err| std::io::Error::other(err.to_string()))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn counterexample_error_sanitizer_redacts_embedded_credentials_and_controls() {
        let raw = "PUT https://alice:supersecret@dav.example.com/dav/file failed\n401 Unauthorized";
        let sanitized = sanitize_sync_error_summary(raw);
        assert!(!sanitized.contains("supersecret"));
        assert!(!sanitized.contains("alice:"));
        assert!(sanitized.contains("https://[redacted]@dav.example.com/dav/file"));
        assert!(!sanitized.contains('\n'));
    }

    #[test]
    fn counterexample_failure_preserves_last_success_timestamp_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_sync_status_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let ok = sync_record_from_success(
            1_700_000_000_000,
            WebDavSyncTrigger::Manual,
            SyncRunReport {
                pushed_events: 3,
                pulled_events: 2,
                pushed_blobs: 1,
                pulled_blobs: 0,
                ..SyncRunReport::default()
            },
        );
        save_webdav_sync_status(&dir, &ok).unwrap();
        let loaded = load_webdav_sync_status(&dir).unwrap();
        assert_eq!(loaded, ok);

        let fail = sync_record_from_failure(
            Some(&loaded),
            1_700_000_060_000,
            WebDavSyncTrigger::AutoPeriodic,
            "HTTP 429 Too Many Requests",
        );
        save_webdav_sync_status(&dir, &fail).unwrap();
        let loaded_fail = load_webdav_sync_status(&dir).unwrap();
        assert_eq!(loaded_fail.last_success_at_ms, Some(1_700_000_000_000));
        assert_eq!(
            loaded_fail.last_error.as_deref(),
            Some("HTTP 429 Too Many Requests")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn counterexample_persist_outcome_reports_disk_write_failure() {
        let file_blocker = std::env::temp_dir().join(format!(
            "cbx_sync_status_blocker_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        assert!(fs::write(&file_blocker, b"not-a-dir").is_ok());

        let err = SyncError::Transport("simulated webdav timeout".to_owned());
        let outcome = persist_webdav_sync_outcome(
            &file_blocker,
            None,
            1_700_000_000_123,
            WebDavSyncTrigger::Manual,
            Err(&err),
        );
        assert!(
            outcome.persist_error.is_some(),
            "status persistence error must be surfaced instead of discarded"
        );
        assert!(outcome.record.last_error.is_some());

        let _ = fs::remove_file(&file_blocker);
    }

    proptest! {
        #[test]
        fn property_error_sanitizer_is_always_non_empty_single_line_and_bounded(raw in ".*") {
            let clean = sanitize_sync_error_summary(&raw);
            prop_assert!(!clean.is_empty());
            prop_assert!(clean.chars().count() <= MAX_SANITIZED_ERROR_CHARS + 1);
            prop_assert!(clean.chars().all(|c| !c.is_control()));
        }
    }
}
