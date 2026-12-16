//! Pluggable synchronization transport contract ([`SyncTransport`]), deterministic in-memory
//! multi-device simulation transport ([`InMemorySyncTransport`]), and blocking HTTP/HTTPS
//! WebDAV client ([`WebDavTransport`]) built on `ureq 3.5`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ureq::Agent;
use ureq::Proxy;
use ureq::tls::{RootCerts, TlsConfig};
use zeroize::Zeroizing;

use crate::error::SyncError;

const MAX_WEBDAV_OBJECT_BYTES: u64 = 64 * 1024 * 1024;
const WEBDAV_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const WEBDAV_GLOBAL_TIMEOUT: Duration = Duration::from_secs(30);
const WEBDAV_USER_AGENT: &str = "ClipboardX-Sync/1.0";

const PROPFIND_MINIMAL_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#;

/// Abstract remote byte-object transport supporting E2EE incremental synchronization.
pub trait SyncTransport: Send + Sync {
    /// Ensures a relative collection directory exists on the remote endpoint.
    fn ensure_dir(&self, rel_dir: &str) -> Result<(), SyncError>;

    /// Checks whether an object exists at `rel_path` without downloading its body (`HTTP HEAD`
    /// when supported by the transport).
    fn exists(&self, rel_path: &str) -> Result<bool, SyncError> {
        Ok(self.get_optional(rel_path)?.is_some())
    }

    /// Fetches an object by relative path, returning `Ok(None)` when the object does not exist (`404`).
    fn get_optional(&self, rel_path: &str) -> Result<Option<Vec<u8>>, SyncError>;

    /// Atomically uploads or overwrites an object at `rel_path`.
    fn put_bytes(&self, rel_path: &str, bytes: &[u8]) -> Result<(), SyncError>;

    /// Atomically creates `rel_path` only if it does not already exist (`If-None-Match: *`).
    ///
    /// Returns `Ok(true)` if created, or `Ok(false)` when the remote server reports a precondition
    /// conflict (`412 Precondition Failed`) because another device initialized the object first.
    fn put_bytes_if_absent(&self, rel_path: &str, bytes: &[u8]) -> Result<bool, SyncError> {
        self.put_bytes(rel_path, bytes)?;
        Ok(true)
    }

    /// Optionally lists direct child filenames inside `rel_dir` (e.g. via WebDAV `PROPFIND Depth: 1`)
    /// as a secondary discovery channel alongside the encrypted `manifest.cxs` node registry.
    fn list_dir_files(&self, rel_dir: &str) -> Result<Vec<String>, SyncError> {
        let _ = rel_dir;
        Ok(Vec::new())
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
}

/// Thread-safe in-memory [`SyncTransport`] for deterministic multi-device E2EE sync verification.
#[derive(Clone, Default)]
pub struct InMemorySyncTransport {
    inner: Arc<Mutex<InMemoryRepo>>,
    get_calls: Arc<AtomicUsize>,
    exists_calls: Arc<AtomicUsize>,
    put_calls: Arc<AtomicUsize>,
}

impl InMemorySyncTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of full `get_optional` object fetches executed against this transport.
    pub fn get_call_count(&self) -> usize {
        self.get_calls.load(Ordering::Acquire)
    }

    /// Number of zero-body `exists` checks executed against this transport.
    pub fn exists_call_count(&self) -> usize {
        self.exists_calls.load(Ordering::Acquire)
    }

    /// Number of `put_bytes` / `put_bytes_if_absent` write calls executed against this transport.
    pub fn put_call_count(&self) -> usize {
        self.put_calls.load(Ordering::Acquire)
    }

    /// Resets call counters for phase-specific bandwidth assertions in tests.
    pub fn reset_call_counts(&self) {
        self.get_calls.store(0, Ordering::Release);
        self.exists_calls.store(0, Ordering::Release);
        self.put_calls.store(0, Ordering::Release);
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
}

impl SyncTransport for InMemorySyncTransport {
    fn ensure_dir(&self, rel_dir: &str) -> Result<(), SyncError> {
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
        self.get_calls.fetch_add(1, Ordering::AcqRel);
        let norm = normalize_rel_path(rel_path, false)?;
        let guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".to_owned()))?;
        Ok(guard.files.get(&norm).cloned())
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
        guard.files.insert(norm, bytes.to_vec());
        Ok(())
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
        guard.files.insert(norm, bytes.to_vec());
        Ok(true)
    }

    fn list_dir_files(&self, rel_dir: &str) -> Result<Vec<String>, SyncError> {
        let norm_dir = normalize_rel_path(rel_dir, true)?;
        let guard = self
            .inner
            .lock()
            .map_err(|_| SyncError::Transport("in-memory transport mutex poisoned".to_owned()))?;
        let mut names = Vec::new();
        for key in guard.files.keys() {
            if norm_dir.is_empty() {
                if !key.contains('/') {
                    names.push(key.clone());
                }
            } else if let Some(rest) = key.strip_prefix(&norm_dir)
                && let Some(child) = rest.strip_prefix('/')
                && !child.is_empty()
                && !child.contains('/')
            {
                names.push(child.to_owned());
            }
        }
        Ok(names)
    }
}

/// Blocking HTTP/HTTPS WebDAV transport compatible with Nextcloud, Jianguoyun, Alist, OpenList,
/// and self-hosted Nginx/Apache WebDAV servers.
pub struct WebDavTransport {
    base_endpoint: String,
    remote_root: String,
    auth_header: Zeroizing<String>,
    agent: Agent,
    ensured_dirs: Mutex<BTreeSet<String>>,
}

impl WebDavTransport {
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
        let user = username.into();
        let credentials = Zeroizing::new(format!("{user}:{}", password.as_str()));
        let encoded_creds = Zeroizing::new(encode_base64_standard(credentials.as_bytes()));
        let auth_header = Zeroizing::new(format!("Basic {}", encoded_creds.as_str()));

        // Loopback endpoints connect directly; all other endpoints strictly honor configured proxy
        // policy without silent direct-connection fallback that could leak Basic credentials.
        // Redirects are disabled globally and HTTPS endpoints enforce `https_only(true)` so a
        // server cannot downgrade `https://` to plaintext `http://` or pivot into SSRF targets.
        let policy = resolve_webdav_agent_policy(&lower_url);
        let agent = build_webdav_agent(policy);

        Ok(Self {
            base_endpoint: trimmed_url.to_owned(),
            remote_root,
            auth_header,
            agent,
            ensured_dirs: Mutex::new(BTreeSet::new()),
        })
    }

    /// Verifies WebDAV reachability, authentication credentials, and collection creation permission.
    pub fn test_connection(&self) -> Result<(), SyncError> {
        self.ensure_dir("")?;
        let _ = self.exists("repo_meta.json")?;
        Ok(())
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

    fn run_mkcol_url(&self, url: &str) -> Result<(), SyncError> {
        let req = ureq::http::Request::builder()
            .method("MKCOL")
            .uri(url)
            .header("Authorization", self.auth_header.as_str())
            .body(())
            .map_err(|err| SyncError::Transport(format!("build WebDAV MKCOL failed: {err}")))?;
        let resp = self
            .agent
            .run(req)
            .map_err(|err| SyncError::Transport(format!("WebDAV MKCOL failed: {err}")))?;
        let status = resp.status().as_u16();

        match status {
            200..=299 | 405 => Ok(()),
            401 | 403 => Err(SyncError::Unauthorized(format!("MKCOL HTTP {status}"))),
            other => Err(SyncError::Transport(format!(
                "MKCOL unexpected HTTP {other}"
            ))),
        }
    }
}

impl SyncTransport for WebDavTransport {
    fn ensure_dir(&self, rel_dir: &str) -> Result<(), SyncError> {
        let segments = self.combined_rel_segments(rel_dir)?;
        if segments.is_empty() {
            return Ok(());
        }

        let mut prefix = Vec::with_capacity(segments.len());
        for seg in segments {
            prefix.push(seg);
            let cache_key = prefix.join("/");
            let already_ensured = self
                .ensured_dirs
                .lock()
                .map(|g| g.contains(&cache_key))
                .unwrap_or(false);
            if already_ensured {
                continue;
            }
            let dir_url = self.build_url(&prefix, true);
            self.run_mkcol_url(&dir_url)?;
            if let Ok(mut guard) = self.ensured_dirs.lock() {
                guard.insert(cache_key);
            }
        }
        Ok(())
    }

    fn exists(&self, rel_path: &str) -> Result<bool, SyncError> {
        let norm = normalize_rel_path(rel_path, false)?;
        let segments = self.combined_rel_segments(&norm)?;
        let url = self.build_url(&segments, false);

        let resp = self
            .agent
            .head(&url)
            .header("Authorization", self.auth_header.as_str())
            .call()
            .map_err(|err| SyncError::Transport(format!("WebDAV HEAD failed: {err}")))?;

        match resp.status().as_u16() {
            200..=299 => Ok(true),
            404 => Ok(false),
            405 | 501 => Ok(self.get_optional(&norm)?.is_some()),
            401 | 403 => Err(SyncError::Unauthorized(format!(
                "HEAD HTTP {}",
                resp.status().as_u16()
            ))),
            other => Err(SyncError::Transport(format!(
                "HEAD unexpected HTTP {other}"
            ))),
        }
    }

    fn get_optional(&self, rel_path: &str) -> Result<Option<Vec<u8>>, SyncError> {
        let norm = normalize_rel_path(rel_path, false)?;
        let segments = self.combined_rel_segments(&norm)?;
        let url = self.build_url(&segments, false);

        let resp = self
            .agent
            .get(&url)
            .header("Authorization", self.auth_header.as_str())
            .call()
            .map_err(|err| SyncError::Transport(format!("WebDAV GET failed: {err}")))?;

        let status = resp.status().as_u16();
        match status {
            200..=299 => {
                let bytes = resp
                    .into_body()
                    .with_config()
                    .limit(MAX_WEBDAV_OBJECT_BYTES)
                    .read_to_vec()
                    .map_err(|err| {
                        SyncError::Transport(format!("read WebDAV GET body failed: {err}"))
                    })?;
                Ok(Some(bytes))
            }
            404 => Ok(None),
            401 | 403 => Err(SyncError::Unauthorized(format!("GET HTTP {status}"))),
            other => Err(SyncError::Transport(format!("GET unexpected HTTP {other}"))),
        }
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

        let resp = self
            .agent
            .put(&url)
            .header("Authorization", self.auth_header.as_str())
            .header("Content-Type", "application/octet-stream")
            .send(bytes)
            .map_err(|err| SyncError::Transport(format!("WebDAV PUT failed: {err}")))?;

        let status = resp.status().as_u16();
        match status {
            200..=299 => Ok(()),
            401 | 403 => Err(SyncError::Unauthorized(format!("PUT HTTP {status}"))),
            other => Err(SyncError::Transport(format!("PUT unexpected HTTP {other}"))),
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

        let resp = self
            .agent
            .put(&url)
            .header("Authorization", self.auth_header.as_str())
            .header("Content-Type", "application/octet-stream")
            .header("If-None-Match", "*")
            .send(bytes)
            .map_err(|err| SyncError::Transport(format!("WebDAV conditional PUT failed: {err}")))?;

        let status = resp.status().as_u16();
        match status {
            200..=299 => Ok(true),
            412 => Ok(false),
            401 | 403 => Err(SyncError::Unauthorized(format!(
                "conditional PUT HTTP {status}"
            ))),
            other => Err(SyncError::Transport(format!(
                "conditional PUT unexpected HTTP {other}"
            ))),
        }
    }

    fn list_dir_files(&self, rel_dir: &str) -> Result<Vec<String>, SyncError> {
        let segments = self.combined_rel_segments(rel_dir)?;
        let dir_url = self.build_url(&segments, true);
        let dir_leaf = segments.last().map(String::as_str).unwrap_or("");

        let req = ureq::http::Request::builder()
            .method("PROPFIND")
            .uri(&dir_url)
            .header("Authorization", self.auth_header.as_str())
            .header("Depth", "1")
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(PROPFIND_MINIMAL_XML.as_bytes())
            .map_err(|err| SyncError::Transport(format!("build WebDAV PROPFIND failed: {err}")))?;
        let Ok(resp) = self.agent.run(req) else {
            return Ok(Vec::new());
        };
        let status = resp.status().as_u16();

        match status {
            200 | 207 => {
                let xml_bytes = resp
                    .into_body()
                    .with_config()
                    .limit(4 * 1024 * 1024)
                    .read_to_vec()
                    .unwrap_or_default();
                let xml = String::from_utf8_lossy(&xml_bytes);
                Ok(extract_webdav_propfind_filenames(&xml, dir_leaf))
            }
            401 | 403 => Err(SyncError::Unauthorized(format!("PROPFIND HTTP {status}"))),
            _ => Ok(Vec::new()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WebDavAgentPolicy {
    use_env_proxy: bool,
    https_only: bool,
    max_redirects: u32,
}

fn resolve_webdav_agent_policy(lower_url: &str) -> WebDavAgentPolicy {
    WebDavAgentPolicy {
        use_env_proxy: !is_loopback_endpoint(lower_url),
        https_only: lower_url.starts_with("https://"),
        max_redirects: 0,
    }
}

fn build_webdav_agent(policy: WebDavAgentPolicy) -> Agent {
    let tls_config = TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    let proxy = if policy.use_env_proxy {
        Proxy::try_from_env()
    } else {
        None
    };

    Agent::config_builder()
        .https_only(policy.https_only)
        .max_redirects(policy.max_redirects)
        .http_status_as_error(false)
        .allow_non_standard_methods(true)
        .timeout_connect(Some(WEBDAV_CONNECT_TIMEOUT))
        .timeout_global(Some(WEBDAV_GLOBAL_TIMEOUT))
        .user_agent(WEBDAV_USER_AGENT)
        .tls_config(tls_config)
        .proxy(proxy)
        .build()
        .into()
}

fn extract_endpoint_host(lower_url: &str) -> &str {
    let after_scheme = lower_url
        .strip_prefix("http://")
        .or_else(|| lower_url.strip_prefix("https://"))
        .unwrap_or(lower_url);
    let authority = after_scheme.split('/').next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, right)| right);
    if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    }
}

fn is_loopback_endpoint(lower_url: &str) -> bool {
    let host = extract_endpoint_host(lower_url);
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

fn is_private_or_loopback_endpoint(lower_url: &str) -> bool {
    let host = extract_endpoint_host(lower_url);
    if host.is_empty() {
        return false;
    }
    if matches!(host, "localhost")
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".lan")
        || host.ends_with(".internal")
        || (!host.contains('.') && !host.contains(':'))
    {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => {
                let oct = v4.octets();
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || (oct[0] == 100 && (64..=127).contains(&oct[1]))
            }
            std::net::IpAddr::V6(v6) => {
                let seg0 = v6.segments()[0];
                v6.is_loopback() || (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
            }
        };
    }
    false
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

fn percent_decode_str(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                decode_hex_nibble(bytes[idx + 1]),
                decode_hex_nibble(bytes[idx + 2]),
            )
        {
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Pure-safe Base64 encoder using `as_chunks::<3>()` for HTTP Basic Auth headers.
pub(crate) fn encode_base64_standard(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (triples, rem) = input.as_chunks::<3>();
    for &[b0, b1, b2] in triples {
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(ALPHABET[((n >> 18) & 0x3F) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 0x3F) as usize] as char);
        out.push(ALPHABET[((n >> 6) & 0x3F) as usize] as char);
        out.push(ALPHABET[(n & 0x3F) as usize] as char);
    }
    match *rem {
        [b0] => {
            let n = u32::from(b0) << 16;
            out.push(ALPHABET[((n >> 18) & 0x3F) as usize] as char);
            out.push(ALPHABET[((n >> 12) & 0x3F) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [b0, b1] => {
            let n = (u32::from(b0) << 16) | (u32::from(b1) << 8);
            out.push(ALPHABET[((n >> 18) & 0x3F) as usize] as char);
            out.push(ALPHABET[((n >> 12) & 0x3F) as usize] as char);
            out.push(ALPHABET[((n >> 6) & 0x3F) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

/// Extracts direct child filenames from any WebDAV `207 Multi-Status` XML response (`<d:href>`,
/// `<D:href>`, `<ns0:href>`, or `<href>`) without requiring a full XML DOM dependency.
pub fn extract_webdav_propfind_filenames(xml: &str, current_dir_leaf: &str) -> Vec<String> {
    let mut files = BTreeSet::new();
    let lower = xml.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut cursor = 0usize;

    while let Some(rel_lt) = lower[cursor..].find('<') {
        let tag_start = cursor + rel_lt;
        let Some(rel_gt) = lower[tag_start..].find('>') else {
            break;
        };
        let tag_end = tag_start + rel_gt;
        let tag_inner = lower[tag_start + 1..tag_end].trim();
        cursor = tag_end + 1;

        if tag_inner.starts_with('/') || tag_inner.ends_with('/') {
            continue;
        }
        let tag_name = tag_inner.split_whitespace().next().unwrap_or("");
        let local_name = tag_name.rsplit_once(':').map_or(tag_name, |(_, n)| n);
        if local_name != "href" {
            continue;
        }

        // Find matching closing `</...href...>` tag.
        let mut close_search = cursor;
        let mut value_end = None;
        while let Some(close_rel) = lower[close_search..].find("</") {
            let c_start = close_search + close_rel;
            let Some(c_gt_rel) = lower[c_start..].find('>') else {
                break;
            };
            let c_end = c_start + c_gt_rel;
            let c_name = lower[c_start + 2..c_end].trim();
            let c_local = c_name.rsplit_once(':').map_or(c_name, |(_, n)| n);
            if c_local == "href" {
                value_end = Some((c_start, c_end + 1));
                break;
            }
            close_search = c_end + 1;
            if close_search >= bytes.len() {
                break;
            }
        }

        let Some((val_end_idx, after_close)) = value_end else {
            break;
        };
        let raw_href = xml[cursor..val_end_idx].trim();
        cursor = after_close;

        // Skip directory hrefs ending with `/` and strip scheme/authority if absolute URL.
        if raw_href.is_empty() || raw_href.ends_with('/') {
            continue;
        }
        let path_part = if let Some(scheme_pos) = raw_href.find("://") {
            let after_auth = &raw_href[scheme_pos + 3..];
            after_auth
                .find('/')
                .map_or("", |slash| &after_auth[slash..])
        } else {
            raw_href
        };
        let clean_path = path_part
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .trim_matches('/');
        let leaf = clean_path.rsplit('/').next().unwrap_or("");
        let decoded = percent_decode_str(leaf);
        let decoded_trimmed = decoded.trim();
        if !decoded_trimmed.is_empty()
            && !decoded_trimmed.eq_ignore_ascii_case(current_dir_leaf)
            && !decoded_trimmed.contains('/')
            && !decoded_trimmed.contains('\\')
            && decoded_trimmed != "."
            && decoded_trimmed != ".."
        {
            files.insert(decoded_trimmed.to_owned());
        }
    }

    files.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn propfind_xml_parser_handles_diverse_webdav_namespace_dialects() {
        let sample_xml = r#"
            <?xml version="1.0" encoding="utf-8"?>
            <D:multistatus xmlns:D="DAV:" xmlns:lp1="DAV:">
                <D:response>
                    <D:href>/dav/ClipboardX-Sync/nodes/</D:href>
                </D:response>
                <D:response>
                    <D:href>/dav/ClipboardX-Sync/nodes/0123456789abcdef.cxs</D:href>
                </D:response>
                <d:response xmlns:d="DAV:">
                    <d:href>https://cloud.example.com/remote.php/dav/files/user/ClipboardX-Sync/nodes/fedcba9876543210.cxs</d:href>
                </d:response>
                <response>
                    <href>/ClipboardX-Sync/nodes/subcollection/</href>
                </response>
            </D:multistatus>
        "#;

        let names = extract_webdav_propfind_filenames(sample_xml, "nodes");
        assert_eq!(
            names,
            vec![
                "0123456789abcdef.cxs".to_owned(),
                "fedcba9876543210.cxs".to_owned(),
            ]
        );
    }

    #[test]
    fn base64_and_rel_path_normalization_enforce_rfc4648_and_reject_traversal() {
        assert_eq!(encode_base64_standard(b""), "");
        assert_eq!(encode_base64_standard(b"f"), "Zg==");
        assert_eq!(encode_base64_standard(b"fo"), "Zm8=");
        assert_eq!(encode_base64_standard(b"foo"), "Zm9v");
        assert_eq!(encode_base64_standard(b"user:pass123"), "dXNlcjpwYXNzMTIz");

        assert_eq!(
            normalize_rel_path("/batches/node-1.cxs/", false),
            Ok("batches/node-1.cxs".to_owned())
        );
        assert!(normalize_rel_path("../secret", false).is_err());
        assert!(normalize_rel_path("batches/../../etc/passwd", false).is_err());
    }

    #[test]
    fn counterexample_public_plaintext_http_webdav_rejected_while_lan_and_https_allowed() {
        assert!(
            WebDavTransport::new(
                "http://dav.example.com/dav",
                "user",
                Zeroizing::new("secret".to_owned()),
                "ClipboardX-Sync",
            )
            .is_err()
        );
        assert!(
            WebDavTransport::new(
                "http://8.8.8.8:8080/dav",
                "user",
                Zeroizing::new("secret".to_owned()),
                "ClipboardX-Sync",
            )
            .is_err()
        );
        for allowed in [
            "https://dav.example.com/dav",
            "http://127.0.0.1:5244/dav",
            "http://192.168.1.50:5244/dav",
            "http://10.0.0.12/dav",
            "http://100.88.1.2:5244/dav",
            "http://nas.local:5005/dav",
        ] {
            assert!(
                WebDavTransport::new(
                    allowed,
                    "user",
                    Zeroizing::new("secret".to_owned()),
                    "ClipboardX-Sync",
                )
                .is_ok(),
                "expected allowed endpoint {allowed}"
            );
        }
    }

    #[test]
    fn property_plaintext_http_policy_allows_only_private_or_loopback_hosts() {
        for (url, expected) in [
            ("http://localhost:8080/dav", true),
            ("http://[::1]:8080/dav", true),
            ("http://[fd12:3456::1]:5244/dav", true),
            ("http://172.16.0.1/dav", true),
            ("http://172.31.255.254/dav", true),
            ("http://172.32.0.1/dav", false),
            ("http://1.1.1.1/dav", false),
            ("http://cloud.jianguoyun.com/dav", false),
        ] {
            assert_eq!(is_private_or_loopback_endpoint(url), expected, "url={url}");
        }
    }

    #[test]
    fn property_webdav_agent_policy_disables_redirects_and_locks_https_endpoints() {
        for (url, expect_https_only, expect_proxy) in [
            ("https://dav.example.com/dav", true, true),
            ("https://127.0.0.1:8443/dav", true, false),
            ("http://127.0.0.1:5244/dav", false, false),
            ("http://192.168.1.50:5244/dav", false, true),
        ] {
            let policy = resolve_webdav_agent_policy(url);
            assert_eq!(policy.https_only, expect_https_only, "url={url}");
            assert_eq!(policy.use_env_proxy, expect_proxy, "url={url}");
            assert_eq!(policy.max_redirects, 0, "url={url}");
        }
    }

    #[test]
    fn counterexample_webdav_refuses_302_redirect_and_never_follows_to_ssrf_target()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicBool;

        let trap_listener = TcpListener::bind("127.0.0.1:0")?;
        let trap_port = trap_listener.local_addr()?.port();
        trap_listener.set_nonblocking(true)?;
        let trap_hit = Arc::new(AtomicBool::new(false));
        let trap_hit_bg = Arc::clone(&trap_hit);
        let trap_stop = Arc::new(AtomicBool::new(false));
        let trap_stop_bg = Arc::clone(&trap_stop);
        let trap_thread = std::thread::spawn(move || {
            while !trap_stop_bg.load(Ordering::Acquire) {
                if let Ok((mut s, _)) = trap_listener.accept() {
                    trap_hit_bg.store(true, Ordering::Release);
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        let redirect_listener = TcpListener::bind("127.0.0.1:0")?;
        let redirect_port = redirect_listener.local_addr()?.port();
        let redirect_thread = std::thread::spawn(move || {
            // Serve 3 requests: MKCOL, GET, HEAD.
            for _ in 0..3 {
                if let Ok((mut stream, _)) = redirect_listener.accept() {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{trap_port}/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let transport = WebDavTransport::new(
            format!("http://127.0.0.1:{redirect_port}/dav"),
            "user",
            Zeroizing::new("secret".to_owned()),
            "ClipboardX-Sync",
        )?;

        assert!(
            transport.ensure_dir("batches").is_err(),
            "MKCOL 302 redirect must not be treated as collection creation success"
        );
        assert!(
            transport.get_optional("repo_meta.json").is_err(),
            "GET 302 redirect must fail instead of following Location"
        );
        assert!(
            transport.exists("repo_meta.json").is_err(),
            "HEAD 302 redirect must fail instead of following Location"
        );

        let _ = redirect_thread.join();
        trap_stop.store(true, Ordering::Release);
        let _ = trap_thread.join();
        assert!(
            !trap_hit.load(Ordering::Acquire),
            "WebDAV transport must never follow HTTP 302 redirects to another target"
        );
        Ok(())
    }
}
