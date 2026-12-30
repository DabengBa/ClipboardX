//! Pluggable synchronization transport contract ([`SyncTransport`]), deterministic in-memory
//! multi-device simulation transport ([`InMemorySyncTransport`]), and blocking HTTP/HTTPS
//! WebDAV client ([`WebDavTransport`]) built on `ureq 3.5`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use time::{OffsetDateTime, format_description::well_known::Rfc2822};
use ureq::Agent;
use zeroize::Zeroizing;

use crate::error::SyncError;
use crate::webdav_body::{
    MAX_WEBDAV_MANIFEST_BYTES, MAX_WEBDAV_OBJECT_BYTES, check_body_size, read_bounded_body,
};
use crate::webdav_redirect::{
    MAX_WEBDAV_GET_REDIRECTS, WebDavOrigin, build_webdav_agent, build_webdav_redirect_agent,
    is_private_or_loopback_endpoint, is_redirect_status, resolve_webdav_agent_policy,
    validate_redirect_hop,
};
pub use crate::webdav_xml::{extract_webdav_propfind_entries, extract_webdav_propfind_filenames};

#[path = "webdav_registry.rs"]
mod registry;
pub(crate) use registry::strong_etag;
pub use registry::{RegistryCondition, RegistryWrite};

const PROPFIND_NODE_META_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:getetag/><d:getlastmodified/><d:getcontentlength/></d:prop></d:propfind>"#;
const DEFAULT_RATE_LIMIT_RETRY_SECS: u64 = 60;
const MIN_RATE_LIMIT_RETRY_SECS: u64 = 1;
const MAX_RATE_LIMIT_RETRY_SECS: u64 = 3_600;

/// Metadata extracted for a single direct child file in a WebDAV `PROPFIND Depth: 1` response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteFileMeta {
    pub name: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_length: Option<u64>,
}

/// Result of a conditional `GET` carrying an optional `If-None-Match` ETag validator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConditionalGetResult {
    /// Server returned `304 Not Modified`; local cached state is still up to date.
    NotModified,
    /// Server returned `404 Not Found`.
    NotFound,
    /// Server returned `200 OK` with payload bytes and optional freshness headers.
    Found {
        bytes: Vec<u8>,
        etag: Option<String>,
        last_modified: Option<String>,
        content_length: Option<u64>,
    },
}

/// Parses an HTTP `Retry-After` response header into a bounded backoff duration in seconds.
pub fn parse_retry_after_secs(raw: Option<&str>) -> u64 {
    parse_retry_after_at(raw, OffsetDateTime::now_utc())
}

fn parse_retry_after_at(raw: Option<&str>, now: OffsetDateTime) -> u64 {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return DEFAULT_RATE_LIMIT_RETRY_SECS;
    };
    let secs = if text.bytes().all(|byte| byte.is_ascii_digit()) {
        text.parse::<u64>().unwrap_or(u64::MAX)
    } else if let Some(deadline) = parse_http_date(text, now) {
        u64::try_from((deadline - now).whole_seconds()).unwrap_or(0)
    } else {
        return DEFAULT_RATE_LIMIT_RETRY_SECS;
    };
    secs.clamp(MIN_RATE_LIMIT_RETRY_SECS, MAX_RATE_LIMIT_RETRY_SECS)
}

fn parse_http_date(text: &str, now: OffsetDateTime) -> Option<OffsetDateTime> {
    if text.ends_with(" GMT")
        && let Ok(date) = OffsetDateTime::parse(text, &Rfc2822)
    {
        return Some(date);
    }
    // Obsolete dates use either a two-digit year or an asctime layout.
    let fields: Vec<_> = text.split_ascii_whitespace().take(6).collect();
    let normalized = match fields.as_slice() {
        [weekday, date, time, "GMT"] if weekday.ends_with(',') => {
            let mut parts = date.split('-');
            let (day, month, year) = (parts.next()?, parts.next()?, parts.next()?);
            if year.len() != 2 || parts.next().is_some() {
                return None;
            }
            let mut year = now.year().div_euclid(100) * 100 + year.parse::<i32>().ok()?;
            if year > now.year() + 50 {
                year -= 100;
            }
            format!("{day} {month} {year:04} {time} GMT")
        }
        [_, month, day, time, year] => format!("{day} {month} {year} {time} GMT"),
        _ => return None,
    };
    OffsetDateTime::parse(&normalized, &Rfc2822).ok()
}

pub(crate) fn webdav_status_error(op: &str, status: u16, retry_after: Option<&str>) -> SyncError {
    match status {
        401 | 403 => SyncError::Unauthorized(format!("{op} HTTP {status}")),
        423 | 429 | 503 => SyncError::RateLimited {
            retry_after_secs: parse_retry_after_secs(retry_after),
            message: format!("{op} HTTP {status}"),
        },
        500..=599 if retry_after.is_some() => SyncError::RateLimited {
            retry_after_secs: parse_retry_after_secs(retry_after),
            message: format!("{op} HTTP {status}"),
        },
        _ => SyncError::Transport(format!("{op} unexpected HTTP {status}")),
    }
}

/// Abstract remote byte-object transport supporting E2EE incremental synchronization.
pub trait SyncTransport: Send + Sync {
    /// Local watermark and cache identity for this remote repository.
    fn watermark_scope(&self) -> &str;

    /// Ensures a relative collection directory exists on the remote endpoint.
    fn ensure_dir(&self, rel_dir: &str) -> Result<(), SyncError>;

    /// Checks whether an object exists at `rel_path` without downloading its body (`HTTP HEAD`
    /// when supported by the transport).
    fn exists(&self, rel_path: &str) -> Result<bool, SyncError> {
        Ok(self.get_optional(rel_path)?.is_some())
    }

    /// Fetches an object by relative path, returning `Ok(None)` when the object does not exist (`404`).
    fn get_optional(&self, rel_path: &str) -> Result<Option<Vec<u8>>, SyncError>;

    /// Fetches an object with a caller-specified budget. Wire transports enforce it while reading.
    fn get_optional_bounded(
        &self,
        rel_path: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, SyncError> {
        let body = self.get_optional(rel_path)?;
        if let Some(ref bytes) = body {
            check_body_size(bytes.len() as u64, max_bytes)?;
        }
        Ok(body)
    }

    /// Fetches `rel_path` conditionally with an optional `If-None-Match` ETag header so unchanged
    /// peer manifests terminate immediately on `304 Not Modified`.
    fn get_conditional(
        &self,
        rel_path: &str,
        if_none_match: Option<&str>,
    ) -> Result<ConditionalGetResult, SyncError> {
        let _ = if_none_match;
        match self.get_optional(rel_path)? {
            Some(bytes) => Ok(ConditionalGetResult::Found {
                content_length: Some(bytes.len() as u64),
                bytes,
                etag: None,
                last_modified: None,
            }),
            None => Ok(ConditionalGetResult::NotFound),
        }
    }

    /// Fetches a conditional object with a caller-specified response-body budget.
    fn get_conditional_bounded(
        &self,
        rel_path: &str,
        if_none_match: Option<&str>,
        max_bytes: usize,
    ) -> Result<ConditionalGetResult, SyncError> {
        let result = self.get_conditional(rel_path, if_none_match)?;
        if let ConditionalGetResult::Found { bytes, .. } = &result {
            check_body_size(bytes.len() as u64, max_bytes)?;
        }
        Ok(result)
    }

    /// Atomically uploads or overwrites an object at `rel_path`.
    fn put_bytes(&self, rel_path: &str, bytes: &[u8]) -> Result<(), SyncError>;

    /// Uploads `rel_path` directly without issuing pre-flight `MKCOL` checks.
    ///
    /// Returns `Ok(true)` when stored, or `Ok(false)` when the server rejects the write with
    /// `404`/`409` because a parent collection does not exist yet (prompting caller `ensure_dir`).
    fn put_bytes_direct(&self, rel_path: &str, bytes: &[u8]) -> Result<bool, SyncError> {
        self.put_bytes(rel_path, bytes)?;
        Ok(true)
    }

    /// Atomically creates `rel_path` only if it does not already exist (`If-None-Match: *`).
    ///
    /// Returns `Ok(true)` if created, or `Ok(false)` when the remote server reports a precondition
    /// conflict (`412 Precondition Failed`) because another device initialized the object first.
    fn put_bytes_if_absent(&self, rel_path: &str, bytes: &[u8]) -> Result<bool, SyncError> {
        self.put_bytes(rel_path, bytes)?;
        Ok(true)
    }

    /// Publishes a registry document only with an enforced precondition.
    fn put_registry(
        &self,
        _rel_path: &str,
        _bytes: &[u8],
        _condition: RegistryCondition<'_>,
    ) -> Result<RegistryWrite, SyncError> {
        Ok(RegistryWrite::Unsupported)
    }

    /// Confirms that directory enumeration is available. A supported empty collection is Some.
    fn list_complete_directory(
        &self,
        _rel_dir: &str,
    ) -> Result<Option<Vec<RemoteFileMeta>>, SyncError> {
        Ok(None)
    }

    /// Obtains affirmative proof of the requested collection alongside its entries.
    fn list_registry_directory(
        &self,
        rel_dir: &str,
    ) -> Result<Option<Vec<RemoteFileMeta>>, SyncError> {
        self.list_complete_directory(rel_dir)
    }

    /// Optionally lists direct child filenames inside `rel_dir` (e.g. via WebDAV `PROPFIND Depth: 1`)
    /// as a secondary discovery channel alongside the encrypted `manifest.cxs` node registry.
    fn list_dir_files(&self, rel_dir: &str) -> Result<Vec<String>, SyncError> {
        let _ = rel_dir;
        Ok(Vec::new())
    }

    /// Lists direct child files together with optional server-supplied change fingerprints
    /// (`ETag`, `Last-Modified`, `Content-Length`) in a single `PROPFIND Depth: 1` round-trip.
    fn list_dir_entries(&self, rel_dir: &str) -> Result<Vec<RemoteFileMeta>, SyncError> {
        Ok(self
            .list_dir_files(rel_dir)?
            .into_iter()
            .map(|name| RemoteFileMeta {
                name,
                etag: None,
                last_modified: None,
                content_length: None,
            })
            .collect())
    }
}

/// Validates and normalizes a relative transport path, rejecting `..` traversal segments.
pub(crate) fn normalize_rel_path(raw: &str, allow_empty: bool) -> Result<String, SyncError> {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty() {
        if allow_empty {
            return Ok(String::new());
        }
        return Err(SyncError::InvalidConfig(
            "relative transport path cannot be empty".to_owned(),
        ));
    }
    if trimmed.contains('\\') || trimmed.chars().any(char::is_control) {
        return Err(SyncError::InvalidConfig(format!(
            "invalid characters in relative transport path {raw:?}"
        )));
    }
    let mut clean_segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(SyncError::InvalidConfig(format!(
                "path traversal segment forbidden in {raw:?}"
            )));
        }
        clean_segments.push(seg);
    }
    if clean_segments.is_empty() && !allow_empty {
        return Err(SyncError::InvalidConfig(
            "relative transport path resolved to empty".to_owned(),
        ));
    }
    Ok(clean_segments.join("/"))
}

#[derive(Default)]
struct InMemoryRepo {
    dirs: BTreeSet<String>,
    files: BTreeMap<String, Vec<u8>>,
    etags: BTreeMap<String, String>,
    next_etag_seq: u64,
    emit_fingerprints: bool,
}

/// Thread-safe in-memory [`SyncTransport`] for deterministic multi-device E2EE sync verification.
#[derive(Clone)]
pub struct InMemorySyncTransport {
    scope: String,
    inner: Arc<Mutex<InMemoryRepo>>,
    mkcol_calls: Arc<AtomicUsize>,
    propfind_calls: Arc<AtomicUsize>,
    get_calls: Arc<AtomicUsize>,
    exists_calls: Arc<AtomicUsize>,
    put_calls: Arc<AtomicUsize>,
}

impl Default for InMemorySyncTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemorySyncTransport {
    pub fn new() -> Self {
        Self::for_scope("fixture")
    }

    /// Builds a separate repository with an explicit test identity.
    pub fn for_scope(scope: &str) -> Self {
        Self {
            scope: scope.to_owned(),
            inner: Arc::new(Mutex::new(InMemoryRepo {
                emit_fingerprints: true,
                ..InMemoryRepo::default()
            })),
            mkcol_calls: Arc::new(AtomicUsize::new(0)),
            propfind_calls: Arc::new(AtomicUsize::new(0)),
            get_calls: Arc::new(AtomicUsize::new(0)),
            exists_calls: Arc::new(AtomicUsize::new(0)),
            put_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Configures whether `list_dir_entries` emits ETag/Content-Length fingerprints (simulating
    /// minimal WebDAV servers that omit metadata when set to `false`).
    pub fn set_emit_fingerprints(&self, emit: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.emit_fingerprints = emit;
        }
    }

    /// Number of `MKCOL` (`ensure_dir`) calls executed against this transport.
    pub fn mkcol_call_count(&self) -> usize {
        self.mkcol_calls.load(Ordering::Acquire)
    }

    /// Number of `PROPFIND` (`list_dir_*`) calls executed against this transport.
    pub fn propfind_call_count(&self) -> usize {
        self.propfind_calls.load(Ordering::Acquire)
    }

    /// Number of full `get_optional` / `get_conditional` object fetches executed against this transport.
    pub fn get_call_count(&self) -> usize {
        self.get_calls.load(Ordering::Acquire)
    }

    /// Number of zero-body `exists` checks executed against this transport.
    pub fn exists_call_count(&self) -> usize {
        self.exists_calls.load(Ordering::Acquire)
    }

    /// Number of `put_bytes` / `put_bytes_direct` / `put_bytes_if_absent` write calls executed.
    pub fn put_call_count(&self) -> usize {
        self.put_calls.load(Ordering::Acquire)
    }

    /// Total number of transport operations (`MKCOL + PROPFIND + GET + HEAD + PUT`).
    pub fn total_http_call_count(&self) -> usize {
        self.mkcol_call_count()
            + self.propfind_call_count()
            + self.get_call_count()
            + self.exists_call_count()
            + self.put_call_count()
    }

    /// Resets call counters for phase-specific bandwidth assertions in tests.
    pub fn reset_call_counts(&self) {
        self.mkcol_calls.store(0, Ordering::Release);
        self.propfind_calls.store(0, Ordering::Release);
        self.get_calls.store(0, Ordering::Release);
        self.exists_calls.store(0, Ordering::Release);
        self.put_calls.store(0, Ordering::Release);
    }

    /// Wipes all stored directories and files to simulate remote repository reset/deletion.
    pub fn clear_all(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.dirs.clear();
            guard.files.clear();
            guard.etags.clear();
        }
    }

    /// Returns a snapshot of all stored relative paths and raw bytes for zero-plaintext auditing.
    pub fn all_files(&self) -> Result<BTreeMap<String, Vec<u8>>, SyncError> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".to_owned()))?;
        Ok(guard.files.clone())
    }

    /// Reads raw stored bytes at `rel_path` without decryption.
    pub fn raw_file(&self, rel_path: &str) -> Result<Option<Vec<u8>>, SyncError> {
        let norm = normalize_rel_path(rel_path, false)?;
        let guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".to_owned()))?;
        Ok(guard.files.get(&norm).cloned())
    }

    /// Deletes a single stored object, simulating external remote loss of one file.
    /// Returns `true` when the object existed and was removed.
    pub fn remove_file(&self, rel_path: &str) -> Result<bool, SyncError> {
        let norm = normalize_rel_path(rel_path, false)?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".to_owned()))?;
        guard.etags.remove(&norm);
        Ok(guard.files.remove(&norm).is_some())
    }
}

impl SyncTransport for InMemorySyncTransport {
    fn watermark_scope(&self) -> &str {
        &self.scope
    }

    fn ensure_dir(&self, rel_dir: &str) -> Result<(), SyncError> {
        self.mkcol_calls.fetch_add(1, Ordering::AcqRel);
        let norm = normalize_rel_path(rel_dir, true)?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".to_owned()))?;
        guard.dirs.insert(norm);
        Ok(())
    }

    fn exists(&self, rel_path: &str) -> Result<bool, SyncError> {
        self.exists_calls.fetch_add(1, Ordering::AcqRel);
        let norm = normalize_rel_path(rel_path, false)?;
        let guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".to_owned()))?;
        Ok(guard.files.contains_key(&norm))
    }

    fn get_optional(&self, rel_path: &str) -> Result<Option<Vec<u8>>, SyncError> {
        self.get_optional_bounded(rel_path, usize::MAX)
    }

    fn get_optional_bounded(
        &self,
        rel_path: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, SyncError> {
        self.get_calls.fetch_add(1, Ordering::AcqRel);
        let norm = normalize_rel_path(rel_path, false)?;
        let guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".to_owned()))?;
        let body = guard.files.get(&norm);
        if let Some(bytes) = body {
            check_body_size(bytes.len() as u64, max_bytes)?;
        }
        Ok(body.cloned())
    }

    fn get_conditional(
        &self,
        rel_path: &str,
        if_none_match: Option<&str>,
    ) -> Result<ConditionalGetResult, SyncError> {
        self.get_conditional_bounded(rel_path, if_none_match, usize::MAX)
    }

    fn get_conditional_bounded(
        &self,
        rel_path: &str,
        if_none_match: Option<&str>,
        max_bytes: usize,
    ) -> Result<ConditionalGetResult, SyncError> {
        self.get_calls.fetch_add(1, Ordering::AcqRel);
        let norm = normalize_rel_path(rel_path, false)?;
        let guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".to_owned()))?;
        let Some(bytes) = guard.files.get(&norm) else {
            return Ok(ConditionalGetResult::NotFound);
        };
        let etag = if guard.emit_fingerprints || norm == "manifest.cxs" {
            guard.etags.get(&norm).cloned()
        } else {
            None
        };
        if let (Some(want), Some(cur)) = (if_none_match, etag.as_deref())
            && want == cur
        {
            return Ok(ConditionalGetResult::NotModified);
        }
        check_body_size(bytes.len() as u64, max_bytes)?;
        Ok(ConditionalGetResult::Found {
            content_length: guard.emit_fingerprints.then_some(bytes.len() as u64),
            bytes: bytes.clone(),
            etag,
            last_modified: None,
        })
    }

    fn put_bytes(&self, rel_path: &str, bytes: &[u8]) -> Result<(), SyncError> {
        self.put_calls.fetch_add(1, Ordering::AcqRel);
        let norm = normalize_rel_path(rel_path, false)?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".to_owned()))?;
        if let Some((parent, _)) = norm.rsplit_once('/') {
            guard.dirs.insert(parent.to_owned());
        }
        guard.next_etag_seq = guard.next_etag_seq.wrapping_add(1);
        let etag = format!("\"mem-{}\"", guard.next_etag_seq);
        guard.files.insert(norm.clone(), bytes.to_vec());
        guard.etags.insert(norm, etag);
        Ok(())
    }

    fn put_bytes_direct(&self, rel_path: &str, bytes: &[u8]) -> Result<bool, SyncError> {
        self.put_calls.fetch_add(1, Ordering::AcqRel);
        let norm = normalize_rel_path(rel_path, false)?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".to_owned()))?;
        let parent = norm.rsplit_once('/').map_or("", |(p, _)| p);
        if !parent.is_empty() && !guard.dirs.contains(parent) {
            return Ok(false);
        }
        guard.next_etag_seq = guard.next_etag_seq.wrapping_add(1);
        let etag = format!("\"mem-{}\"", guard.next_etag_seq);
        guard.files.insert(norm.clone(), bytes.to_vec());
        guard.etags.insert(norm, etag);
        Ok(true)
    }

    fn put_bytes_if_absent(&self, rel_path: &str, bytes: &[u8]) -> Result<bool, SyncError> {
        self.put_calls.fetch_add(1, Ordering::AcqRel);
        let norm = normalize_rel_path(rel_path, false)?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".to_owned()))?;
        if guard.files.contains_key(&norm) {
            return Ok(false);
        }
        if let Some((parent, _)) = norm.rsplit_once('/') {
            guard.dirs.insert(parent.to_owned());
        }
        guard.next_etag_seq = guard.next_etag_seq.wrapping_add(1);
        let etag = format!("\"mem-{}\"", guard.next_etag_seq);
        guard.files.insert(norm.clone(), bytes.to_vec());
        guard.etags.insert(norm, etag);
        Ok(true)
    }

    fn put_registry(
        &self,
        rel_path: &str,
        bytes: &[u8],
        condition: RegistryCondition<'_>,
    ) -> Result<RegistryWrite, SyncError> {
        self.put_calls.fetch_add(1, Ordering::AcqRel);
        let norm = normalize_rel_path(rel_path, false)?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".into()))?;
        let current = guard.etags.get(&norm).map(String::as_str);
        let matches = match condition {
            RegistryCondition::Absent => current.is_none(),
            RegistryCondition::Matches(value) => current == Some(value),
        };
        if !matches {
            return Ok(RegistryWrite::Conflict);
        }
        guard.next_etag_seq = guard.next_etag_seq.wrapping_add(1);
        let etag = format!("\"mem-{}\"", guard.next_etag_seq);
        guard.files.insert(norm.clone(), bytes.to_vec());
        guard.etags.insert(norm, etag);
        Ok(RegistryWrite::Stored)
    }

    fn list_complete_directory(
        &self,
        rel_dir: &str,
    ) -> Result<Option<Vec<RemoteFileMeta>>, SyncError> {
        self.list_dir_entries(rel_dir).map(Some)
    }

    fn list_dir_files(&self, rel_dir: &str) -> Result<Vec<String>, SyncError> {
        Ok(self
            .list_dir_entries(rel_dir)?
            .into_iter()
            .map(|e| e.name)
            .collect())
    }

    fn list_dir_entries(&self, rel_dir: &str) -> Result<Vec<RemoteFileMeta>, SyncError> {
        self.propfind_calls.fetch_add(1, Ordering::AcqRel);
        let norm_dir = normalize_rel_path(rel_dir, true)?;
        let guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".to_owned()))?;
        let mut entries = Vec::new();
        for (key, body) in &guard.files {
            let child = if norm_dir.is_empty() {
                (!key.contains('/')).then_some(key.as_str())
            } else {
                key.strip_prefix(&norm_dir)
                    .and_then(|rest| rest.strip_prefix('/'))
                    .filter(|c| !c.is_empty() && !c.contains('/'))
            };
            if let Some(name) = child {
                let (etag, content_length) = if guard.emit_fingerprints {
                    (guard.etags.get(key).cloned(), Some(body.len() as u64))
                } else {
                    (None, None)
                };
                entries.push(RemoteFileMeta {
                    name: name.to_owned(),
                    etag,
                    last_modified: None,
                    content_length,
                });
            }
        }
        Ok(entries)
    }
}

/// Blocking HTTP/HTTPS WebDAV transport compatible with Nextcloud, Jianguoyun, Alist, OpenList,
/// and self-hosted Nginx/Apache WebDAV servers.
pub struct WebDavTransport {
    base_endpoint: String,
    initial_origin: WebDavOrigin,
    initial_https_only: bool,
    remote_root: String,
    watermark_scope: String,
    auth_header: Zeroizing<String>,
    registry_preconditions: Mutex<Option<bool>>,
    shutdown: Option<Arc<AtomicBool>>,
    agent: Agent,
    redirect_agent: Agent,
}

impl WebDavTransport {
    /// Derives the same credential and watermark identity used by the network transport.
    pub fn identity_for(
        endpoint: &str,
        username: &str,
        collection: &str,
    ) -> Result<String, SyncError> {
        let root = normalize_rel_path(collection, true)?;
        Ok(crate::cache::compute_sync_scope_hash(
            endpoint,
            username.trim(),
            &root,
        ))
    }

    /// Constructs a [`WebDavTransport`] authenticated with HTTP Basic Auth.
    pub fn new(
        endpoint_url: impl Into<String>,
        username: impl Into<String>,
        password: Zeroizing<String>,
        remote_dir: impl Into<String>,
    ) -> Result<Self, SyncError> {
        let raw_url = endpoint_url.into();
        let trimmed_url = raw_url.trim().trim_end_matches('/');
        let lower_url = trimmed_url.to_ascii_lowercase();
        if !lower_url.starts_with("http://") && !lower_url.starts_with("https://") {
            return Err(SyncError::InvalidConfig(
                "WebDAV endpoint URL must start with https:// or http://".to_owned(),
            ));
        }
        if lower_url.starts_with("http://") && !is_private_or_loopback_endpoint(&lower_url) {
            return Err(SyncError::InvalidConfig(
                "plaintext http:// WebDAV is restricted to loopback or private LAN addresses; use https:// for public endpoints".to_owned(),
            ));
        }

        let remote_root = normalize_rel_path(&remote_dir.into(), true)?;
        let user = username.into().trim().to_owned();
        let watermark_scope =
            crate::cache::compute_sync_scope_hash(trimmed_url, &user, &remote_root);
        let credentials = Zeroizing::new(format!("{user}:{}", password.as_str()));
        let encoded_creds =
            Zeroizing::new(cbx_domain::encode_base64_standard(credentials.as_bytes()));
        let auth_header = Zeroizing::new(format!("Basic {}", encoded_creds.as_str()));

        // Loopback endpoints connect directly; all other endpoints strictly honor configured proxy
        // policy without silent direct-connection fallback that could leak Basic credentials.
        // Automatic redirects stay disabled on the primary agent so non-GET methods never follow
        // redirects; `GET` downloads follow only explicitly validated hops, stripping credentials
        // and enforcing HTTPS + public-IP SSRF checks on cross-origin targets.
        let initial_origin = WebDavOrigin::parse(trimmed_url)?;
        let policy = resolve_webdav_agent_policy(&lower_url);
        let agent = build_webdav_agent(policy);
        let redirect_agent = build_webdav_redirect_agent();

        Ok(Self {
            base_endpoint: trimmed_url.to_owned(),
            initial_origin,
            initial_https_only: policy.https_only,
            remote_root,
            watermark_scope,
            auth_header,
            registry_preconditions: Mutex::new(None),
            shutdown: None,
            agent,
            redirect_agent,
        })
    }

    /// Shares the host's admission flag so a shutting-down host starts no further requests.
    pub fn with_shutdown_flag(mut self, shutdown: Arc<AtomicBool>) -> Self {
        self.shutdown = Some(shutdown);
        self
    }

    #[cfg(test)]
    pub(crate) fn set_redirect_agent_for_test(&mut self, agent: Agent) {
        self.redirect_agent = agent;
    }

    /// Verifies WebDAV reachability, authentication credentials, and collection creation permission.
    pub fn test_connection(&self) -> Result<(), SyncError> {
        self.ensure_dir("")?;
        let _ = self.exists("repo_meta.json")?;
        // A real write probe (not just MKCOL/HEAD) catches read-only credentials that return
        // 405/501 on MKCOL but 401/403 on the first upload.
        // Exercise the exact same bounded GET read path as sync (including controlled GET
        // redirects for object-storage/CDN WebDAV providers) and verify payload round-trip.
        let probe_name = format!(".clipboardx-write-probe-{:032x}", rand::random::<u128>());
        let payload = b"clipboardx-write-probe";
        self.put_bytes(&probe_name, payload)?;
        let read_back = self.get_optional_bounded(&probe_name, payload.len());
        let segments = self.combined_rel_segments(&probe_name)?;
        let url = self.build_url(&segments, false);
        let cleanup = self.execute_webdav_request("DELETE", "DELETE", &url, &[], &[]);
        if read_back?.as_deref() != Some(payload.as_slice()) {
            return Err(SyncError::Transport("GET probe content mismatch".into()));
        }
        let response = cleanup?;
        match response.status().as_u16() {
            200 | 202 | 204 | 404 => Ok(()),
            status => Err(Self::map_webdav_error_status(
                "DELETE",
                status,
                response.headers(),
            )),
        }
    }

    fn combined_rel_segments(&self, rel: &str) -> Result<Vec<String>, SyncError> {
        let clean_rel = normalize_rel_path(rel, true)?;
        let mut segments = Vec::new();
        for part in self.remote_root.split('/').chain(clean_rel.split('/')) {
            if !part.is_empty() {
                segments.push(part.to_owned());
            }
        }
        Ok(segments)
    }

    fn build_url(&self, segments: &[String], trailing_slash: bool) -> String {
        let mut url = self.base_endpoint.clone();
        for seg in segments {
            url.push('/');
            url.push_str(&percent_encode_path_segment(seg));
        }
        if trailing_slash && !url.ends_with('/') {
            url.push('/');
        }
        url
    }

    fn map_webdav_error_status(
        op: &str,
        status: u16,
        headers: &ureq::http::HeaderMap,
    ) -> SyncError {
        let retry_after = headers.get("Retry-After").and_then(|v| v.to_str().ok());
        webdav_status_error(op, status, retry_after)
    }

    fn execute_webdav_request(
        &self,
        op: &str,
        method: &str,
        url: &str,
        extra_headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<ureq::http::Response<ureq::Body>, SyncError> {
        if self
            .shutdown
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            return Err(SyncError::Transport(
                "WebDAV synchronization is shutting down".to_owned(),
            ));
        }
        let mut builder = ureq::http::Request::builder()
            .method(method)
            .uri(url)
            .header("Authorization", self.auth_header.as_str());
        for &(name, value) in extra_headers {
            builder = builder.header(name, value);
        }
        let req = builder
            .body(body)
            .map_err(|_| SyncError::Transport(format!("cannot build WebDAV {op} request")))?;
        self.agent.run(req).map_err(|error| match error {
            _ if method == "PUT" => SyncError::RemoteWriteUnknown,
            ureq::Error::Timeout(_) => SyncError::RemoteTimeout,
            _ => SyncError::Transport(format!("WebDAV {op} request failed")),
        })
    }

    fn execute_get_hop(
        &self,
        url: &str,
        send_auth: bool,
        validator: Option<&str>,
        started: std::time::Instant,
    ) -> Result<ureq::http::Response<ureq::Body>, SyncError> {
        if self
            .shutdown
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            return Err(SyncError::Transport(
                "WebDAV synchronization is shutting down".to_owned(),
            ));
        }
        let mut builder = ureq::http::Request::builder().method("GET").uri(url);
        let agent = if send_auth {
            builder = builder.header("Authorization", self.auth_header.as_str());
            if let Some(tag) = validator {
                builder = builder.header("If-None-Match", tag);
            }
            &self.agent
        } else {
            &self.redirect_agent
        };
        let req = builder
            .body(&[][..])
            .map_err(|_| SyncError::Transport("cannot build WebDAV GET request".into()))?;
        if !send_auth
            && agent
                .config()
                .proxy()
                .is_some_and(|proxy| !proxy.is_no_proxy(req.uri()) && !proxy.resolve_target())
        {
            return Err(SyncError::Transport(
                "WebDAV download requires local DNS validation for cross-origin redirects".into(),
            ));
        }
        let remaining = crate::webdav_redirect::remaining_download_time(started.elapsed())?;
        let req = agent
            .configure_request(req)
            .timeout_global(Some(remaining))
            .build();
        agent.run(req).map_err(|error| match error {
            ureq::Error::Timeout(_) => SyncError::RemoteTimeout,
            ureq::Error::Io(io_err) if io_err.kind() == std::io::ErrorKind::PermissionDenied => {
                SyncError::Transport("WebDAV GET redirect target blocked by SSRF policy".to_owned())
            }
            _ => SyncError::Transport("WebDAV GET redirect request failed".to_owned()),
        })
    }

    fn execute_put(
        &self,
        op: &str,
        rel_path: &str,
        url: &str,
        headers: &[(&str, &str)],
        bytes: &[u8],
    ) -> Result<Option<ureq::http::Response<ureq::Body>>, SyncError> {
        match self.execute_webdav_request(op, "PUT", url, headers, bytes) {
            Ok(response)
                if !matches!(response.status().as_u16(), 202 | 207 | 500 | 502 | 504)
                    || response.headers().contains_key("Retry-After") =>
            {
                Ok(Some(response))
            }
            Ok(_) | Err(SyncError::RemoteWriteUnknown) => {
                // Exact read-back confirms the previously submitted sealed bytes.
                let readback_limit = bytes.len().min(MAX_WEBDAV_OBJECT_BYTES);
                match self.get_optional_bounded(rel_path, readback_limit) {
                    Ok(Some(stored)) if stored == bytes => Ok(None),
                    Err(error @ (SyncError::Unauthorized(_) | SyncError::RateLimited { .. })) => {
                        Err(error)
                    }
                    _ => Err(SyncError::RemoteWriteUnknown),
                }
            }
            Err(error) => Err(error),
        }
    }

    fn fetch_directory(
        &self,
        rel_dir: &str,
    ) -> Result<Option<(Vec<RemoteFileMeta>, bool)>, SyncError> {
        let segments = self.combined_rel_segments(rel_dir)?;
        let dir_url = self.build_url(&segments, true);
        let resp = self.execute_webdav_request(
            "PROPFIND",
            "PROPFIND",
            &dir_url,
            &[
                ("Depth", "1"),
                ("Content-Type", "application/xml; charset=utf-8"),
            ],
            PROPFIND_NODE_META_XML.as_bytes(),
        )?;
        match resp.status().as_u16() {
            200 | 207 => {
                let declared_length = response_content_length(resp.headers());
                let retry_after = resp
                    .headers()
                    .get("Retry-After")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                let xml_bytes = read_bounded_body(
                    resp.into_body().into_reader(),
                    declared_length,
                    MAX_WEBDAV_MANIFEST_BYTES,
                )?;
                let xml = std::str::from_utf8(&xml_bytes).map_err(|_| {
                    SyncError::Transport("invalid UTF-8 in WebDAV directory response".into())
                })?;
                crate::webdav_xml::parse_listing(xml, &dir_url, retry_after.as_deref()).map(Some)
            }
            // Missing collections and servers without PROPFIND use root-manifest discovery.
            404 | 405 | 501 => Ok(None),
            status => Err(Self::map_webdav_error_status(
                "PROPFIND",
                status,
                resp.headers(),
            )),
        }
    }

    fn run_mkcol_url(&self, url: &str) -> Result<(), SyncError> {
        let resp = self.execute_webdav_request("MKCOL", "MKCOL", url, &[], &[])?;
        match resp.status().as_u16() {
            200 | 201 | 204 | 405 => Ok(()),
            status => Err(Self::map_webdav_error_status(
                "MKCOL",
                status,
                resp.headers(),
            )),
        }
    }
}

impl SyncTransport for WebDavTransport {
    fn watermark_scope(&self) -> &str {
        &self.watermark_scope
    }

    fn ensure_dir(&self, rel_dir: &str) -> Result<(), SyncError> {
        let segments = self.combined_rel_segments(rel_dir)?;
        if segments.is_empty() {
            return Ok(());
        }

        // Always issue MKCOL: a long-lived transport must recover when the remote collection is
        // externally cleared; a process-lifetime cache would skip required directory creation.
        let mut prefix = Vec::with_capacity(segments.len());
        for seg in segments {
            prefix.push(seg);
            let dir_url = self.build_url(&prefix, true);
            self.run_mkcol_url(&dir_url)?;
        }
        Ok(())
    }

    fn exists(&self, rel_path: &str) -> Result<bool, SyncError> {
        let norm = normalize_rel_path(rel_path, false)?;
        let segments = self.combined_rel_segments(&norm)?;
        let url = self.build_url(&segments, false);
        let resp = self.execute_webdav_request("HEAD", "HEAD", &url, &[], &[])?;
        match resp.status().as_u16() {
            200..=299 => Ok(true),
            404 => Ok(false),
            405 | 501 => Ok(self.get_optional(&norm)?.is_some()),
            status => Err(Self::map_webdav_error_status(
                "HEAD",
                status,
                resp.headers(),
            )),
        }
    }

    fn get_optional(&self, rel_path: &str) -> Result<Option<Vec<u8>>, SyncError> {
        self.get_optional_bounded(rel_path, MAX_WEBDAV_OBJECT_BYTES)
    }

    fn get_optional_bounded(
        &self,
        rel_path: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, SyncError> {
        match self.get_conditional_bounded(rel_path, None, max_bytes)? {
            ConditionalGetResult::Found { bytes, .. } => Ok(Some(bytes)),
            ConditionalGetResult::NotFound | ConditionalGetResult::NotModified => Ok(None),
        }
    }

    fn get_conditional(
        &self,
        rel_path: &str,
        if_none_match: Option<&str>,
    ) -> Result<ConditionalGetResult, SyncError> {
        self.get_conditional_bounded(rel_path, if_none_match, MAX_WEBDAV_OBJECT_BYTES)
    }

    fn get_conditional_bounded(
        &self,
        rel_path: &str,
        if_none_match: Option<&str>,
        max_bytes: usize,
    ) -> Result<ConditionalGetResult, SyncError> {
        let norm = normalize_rel_path(rel_path, false)?;
        let segments = self.combined_rel_segments(&norm)?;
        let mut current_url = self.build_url(&segments, false);
        let validator = if_none_match.map(str::trim).filter(|s| !s.is_empty());
        let started = std::time::Instant::now();
        // Authorization cannot be restored after a cross-origin hop. A validator belongs
        // only to its original resource, including on redirects within the same origin.
        let mut send_auth = true;
        for hop in 0..=MAX_WEBDAV_GET_REDIRECTS {
            let resp = self.execute_get_hop(
                &current_url,
                send_auth,
                validator.filter(|_| hop == 0),
                started,
            )?;
            let status = resp.status().as_u16();
            match status {
                200 => {
                    let etag = resp
                        .headers()
                        .get("ETag")
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty());
                    let last_modified = resp
                        .headers()
                        .get("Last-Modified")
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty());

                    let declared_length = response_content_length(resp.headers());
                    let bytes = read_bounded_body(
                        resp.into_body().into_reader(),
                        declared_length,
                        max_bytes.min(MAX_WEBDAV_OBJECT_BYTES),
                    )?;
                    let content_length = Some(bytes.len() as u64);
                    return Ok(ConditionalGetResult::Found {
                        bytes,
                        etag: etag.filter(|_| hop == 0),
                        last_modified: last_modified.filter(|_| hop == 0),
                        content_length,
                    });
                }
                304 if hop == 0 && validator.is_some() => {
                    return Ok(ConditionalGetResult::NotModified);
                }
                404 if hop == 0 => return Ok(ConditionalGetResult::NotFound),
                // A signed download can expire independently of the WebDAV account.
                // Only a request carrying the account credentials can suspend auto-sync.
                401 | 403 if !send_auth => {
                    return Err(SyncError::Transport(format!(
                        "WebDAV redirected GET denied HTTP {status}"
                    )));
                }
                code if is_redirect_status(code) => {
                    if hop >= MAX_WEBDAV_GET_REDIRECTS {
                        return Err(SyncError::Transport(
                            "WebDAV GET exceeded maximum redirect hops".to_owned(),
                        ));
                    }
                    let location = resp
                        .headers()
                        .get("Location")
                        .and_then(|v| v.to_str().ok())
                        .ok_or_else(|| {
                            SyncError::Transport(format!(
                                "GET redirect HTTP {code} missing Location header"
                            ))
                        })?;
                    let step = match validate_redirect_hop(
                        &self.initial_origin,
                        &current_url,
                        location,
                        self.initial_https_only,
                    ) {
                        Ok(step) => step,
                        Err(err) => {
                            tracing::warn!(
                                status = code,
                                hop = hop + 1,
                                "WebDAV GET redirect rejected by security policy"
                            );
                            return Err(err);
                        }
                    };
                    drop(resp);
                    send_auth &= step.same_origin;
                    current_url = step.next_url;
                }
                other => return Err(Self::map_webdav_error_status("GET", other, resp.headers())),
            }
        }

        Err(SyncError::Transport(
            "WebDAV GET exceeded maximum redirect hops".to_owned(),
        ))
    }

    fn put_bytes(&self, rel_path: &str, bytes: &[u8]) -> Result<(), SyncError> {
        let norm = normalize_rel_path(rel_path, false)?;
        if let Some((parent, _)) = norm.rsplit_once('/') {
            self.ensure_dir(parent)?;
        } else {
            self.ensure_dir("")?;
        }
        let segments = self.combined_rel_segments(&norm)?;
        let url = self.build_url(&segments, false);
        let Some(resp) = self.execute_put(
            "PUT",
            &norm,
            &url,
            &[("Content-Type", "application/octet-stream")],
            bytes,
        )?
        else {
            return Ok(());
        };
        match resp.status().as_u16() {
            200 | 201 | 204 => Ok(()),
            status => Err(Self::map_webdav_error_status("PUT", status, resp.headers())),
        }
    }

    fn put_bytes_direct(&self, rel_path: &str, bytes: &[u8]) -> Result<bool, SyncError> {
        let norm = normalize_rel_path(rel_path, false)?;
        let segments = self.combined_rel_segments(&norm)?;
        let url = self.build_url(&segments, false);
        let Some(resp) = self.execute_put(
            "PUT",
            &norm,
            &url,
            &[("Content-Type", "application/octet-stream")],
            bytes,
        )?
        else {
            return Ok(true);
        };
        match resp.status().as_u16() {
            200 | 201 | 204 => Ok(true),
            404 | 409 => Ok(false),
            status => Err(Self::map_webdav_error_status("PUT", status, resp.headers())),
        }
    }

    fn put_bytes_if_absent(&self, rel_path: &str, bytes: &[u8]) -> Result<bool, SyncError> {
        let norm = normalize_rel_path(rel_path, false)?;
        if let Some((parent, _)) = norm.rsplit_once('/') {
            self.ensure_dir(parent)?;
        } else {
            self.ensure_dir("")?;
        }
        let segments = self.combined_rel_segments(&norm)?;
        let url = self.build_url(&segments, false);
        let Some(resp) = self.execute_put(
            "conditional PUT",
            &norm,
            &url,
            &[
                ("Content-Type", "application/octet-stream"),
                ("If-None-Match", "*"),
            ],
            bytes,
        )?
        else {
            return Ok(true);
        };
        match resp.status().as_u16() {
            200 | 201 | 204 => Ok(true),
            412 => Ok(false),
            status => Err(Self::map_webdav_error_status(
                "conditional PUT",
                status,
                resp.headers(),
            )),
        }
    }

    fn put_registry(
        &self,
        rel_path: &str,
        bytes: &[u8],
        condition: RegistryCondition<'_>,
    ) -> Result<RegistryWrite, SyncError> {
        self.put_registry_object(rel_path, bytes, condition)
    }

    fn list_dir_files(&self, rel_dir: &str) -> Result<Vec<String>, SyncError> {
        Ok(self
            .list_dir_entries(rel_dir)?
            .into_iter()
            .map(|e| e.name)
            .collect())
    }

    fn list_dir_entries(&self, rel_dir: &str) -> Result<Vec<RemoteFileMeta>, SyncError> {
        Ok(self.list_complete_directory(rel_dir)?.unwrap_or_default())
    }

    fn list_complete_directory(
        &self,
        rel_dir: &str,
    ) -> Result<Option<Vec<RemoteFileMeta>>, SyncError> {
        Ok(self.fetch_directory(rel_dir)?.map(|(entries, _)| entries))
    }

    fn list_registry_directory(
        &self,
        rel_dir: &str,
    ) -> Result<Option<Vec<RemoteFileMeta>>, SyncError> {
        Ok(self
            .fetch_directory(rel_dir)?
            .and_then(|(entries, confirmed)| confirmed.then_some(entries)))
    }
}

fn response_content_length(headers: &ureq::http::HeaderMap) -> Option<u64> {
    headers.get("Content-Length")?.to_str().ok()?.parse().ok()
}

fn percent_encode_path_segment(segment: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(segment.len());
    for &b in segment.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
#[path = "webdav_tests.rs"]
mod tests;
