//! On-demand, zero-standby-port LAN QR pairing and mobile quick-drop HTTP endpoint
//! ([`LanDropServer`]):
//! - Binds an ephemeral TCP port (`TcpListener::bind((bind_ip, 0))`) strictly while an active
//!   pairing session is open and releases the OS socket immediately upon `stop()`, `Drop`, or TTL expiry
//! - Detects the local outbound LAN IPv4 address via pure-safe non-transmitting UDP routing lookup
//! - Generates a one-time 128-bit CSPRNG hex token + offline ISO/IEC 18004 QR matrix and PNG bytes
//! - Enforces constant-time token verification (`403 Forbidden` on any mismatch) and a strict
//!   `<= 16 MiB` request body ceiling before decoding text or transcoding uploaded images to PNG

use std::io::{Cursor, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::SyncError;
use crate::qr::{QrMatrix, encode_qr_code};

/// Hard ceiling (`16 MiB`) on a single mobile text or image upload body to prevent OOM abuse.
pub const MAX_LAN_DROP_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Hard pixel dimension ceiling (`8192x8192`) guarding against PNG/JPEG decompression bombs.
pub const MAX_LAN_DROP_IMAGE_DIM: u32 = 8_192;

/// Hard decoded bitmap memory allocation ceiling (`128 MiB`) inside the image decoder.
pub const MAX_LAN_DROP_IMAGE_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum simultaneous in-flight LAN HTTP connections before fast-failing with `503`.
const MAX_LAN_DROP_CONCURRENT_CONNS: usize = 4;

/// Default pairing session Time-To-Live (`300 seconds`) before automatic socket shutdown.
pub const DEFAULT_LAN_DROP_TTL_SECS: u64 = 300;

const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const STREAM_IO_TIMEOUT: Duration = Duration::from_secs(3);
const STREAM_POLL_READ_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_LAN_CONN_TOTAL_DURATION: Duration = Duration::from_secs(10);
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Configuration parameters for starting an on-demand [`LanDropServer`] session.
#[derive(Debug, Clone)]
pub struct LanDropConfig {
    /// Interface IP address to bind (`"0.0.0.0"` in production; `"127.0.0.1"` in loopback tests).
    pub bind_ip: String,
    /// Optional explicit TCP port (`0` requests an OS-assigned ephemeral port).
    pub port: u16,
    /// Optional host override advertised inside the QR pairing URL.
    pub advertise_host: Option<String>,
    /// Session lifetime after which the server automatically closes its listening port.
    pub ttl: Duration,
    /// Pixel scale per QR module when rasterizing [`LanDropServer::qr_png_bytes`].
    pub qr_module_px: u32,
}

impl Default for LanDropConfig {
    fn default() -> Self {
        Self {
            bind_ip: "0.0.0.0".to_owned(),
            port: 0,
            advertise_host: None,
            ttl: Duration::from_secs(DEFAULT_LAN_DROP_TTL_SECS),
            qr_module_px: 8,
        }
    }
}

/// Verified item delivered from a paired mobile browser to the desktop host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LanReceivedItem {
    Text {
        plain: String,
    },
    Image {
        png_bytes: Vec<u8>,
        width: u32,
        height: u32,
    },
}

/// Optional desktop clipboard item snapshot shared for one-tap viewing/copying on the paired phone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LanSharedClip {
    Text {
        plain: String,
    },
    Image {
        png_bytes: Vec<u8>,
        width: u32,
        height: u32,
    },
}

/// Ranks candidate local IPv4 addresses, preferring real RFC 1918 LAN interfaces over virtual
/// Docker bridge (`172.17.0.0/16`), link-local (`169.254.0.0/16`), or CGNAT (`100.64.0.0/10`)
/// tunnels, and falling back to `127.0.0.1` when no usable non-loopback address exists.
pub(crate) fn select_preferred_lan_ipv4(candidates: &[Ipv4Addr]) -> Ipv4Addr {
    fn score(ip: Ipv4Addr) -> Option<u8> {
        if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_broadcast() {
            return None;
        }
        let oct = ip.octets();
        if oct[0] == 192 && oct[1] == 168 {
            return Some(100);
        }
        if oct[0] == 10 {
            return Some(90);
        }
        if oct[0] == 172 && (16..=31).contains(&oct[1]) {
            if oct[1] == 17 {
                // Common default Docker bridge interface; prefer genuine physical LAN subnets first.
                return Some(40);
            }
            return Some(80);
        }
        if oct[0] == 100 && (64..=127).contains(&oct[1]) {
            return Some(30);
        }
        if ip.is_link_local() {
            return Some(20);
        }
        Some(10)
    }

    candidates
        .iter()
        .copied()
        .filter_map(|ip| score(ip).map(|rank| (rank, ip)))
        .max_by_key(|(rank, _)| *rank)
        .map_or(Ipv4Addr::LOCALHOST, |(_, ip)| ip)
}

/// Detects the primary outbound LAN IPv4 address without sending any network packets on the wire,
/// falling back to `"127.0.0.1"` when offline or isolated.
pub fn detect_lan_ipv4() -> String {
    // Pure unicast routing probes avoid `EACCES` on Linux/BSD sockets without `SO_BROADCAST`.
    const PROBE_TARGETS: &[&str] = &[
        "192.168.0.1:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
        "192.0.2.1:80",
        "198.51.100.1:80",
        "203.0.113.1:80",
    ];
    let mut candidates = Vec::new();
    for target in PROBE_TARGETS {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
            && sock.connect(target).is_ok()
            && let Ok(local) = sock.local_addr()
            && let IpAddr::V4(v4) = local.ip()
        {
            candidates.push(v4);
        }
    }
    select_preferred_lan_ipv4(&candidates).to_string()
}

/// Constant-time byte comparison preventing timing side-channel probing of the 128-bit session token.
pub fn constant_time_token_eq(candidate: &[u8], expected: &[u8]) -> bool {
    let mut diff = candidate.len() ^ expected.len();
    let max_len = candidate.len().max(expected.len());
    for i in 0..max_len {
        let a = candidate.get(i).copied().unwrap_or(0);
        let b = expected.get(i).copied().unwrap_or(0xFF);
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

/// Ephemeral LAN quick-drop HTTP server holding zero ports when idle and deterministically
/// releasing its bound TCP listener upon [`Self::stop`], [`Drop`], or TTL expiration.
pub struct LanDropServer {
    local_addr: SocketAddr,
    token: String,
    pairing_url: String,
    qr_matrix: QrMatrix,
    qr_png_bytes: Vec<u8>,
    expires_at: Instant,
    stop_flag: Arc<AtomicBool>,
    running_flag: Arc<AtomicBool>,
    shared_clip: Arc<Mutex<Option<LanSharedClip>>>,
    worker_handle: Option<JoinHandle<()>>,
}

impl LanDropServer {
    /// Binds an on-demand TCP listener, generates a fresh 128-bit random pairing token and QR code,
    /// and spawns the bounded-TTL background HTTP handler thread.
    pub fn start<F>(config: LanDropConfig, event_callback: F) -> Result<Self, SyncError>
    where
        F: Fn(LanReceivedItem) + Send + Sync + 'static,
    {
        let bind_host = if config.bind_ip.trim().is_empty() {
            "0.0.0.0"
        } else {
            config.bind_ip.trim()
        };
        let listener = TcpListener::bind((bind_host, config.port))
            .map_err(|err| SyncError::LanDrop(format!("bind LAN listener failed: {err}")))?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| SyncError::LanDrop(format!("read listener local_addr: {err}")))?;
        listener
            .set_nonblocking(true)
            .map_err(|err| SyncError::LanDrop(format!("configure nonblocking listener: {err}")))?;

        let advertised_host = match config
            .advertise_host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(explicit) => explicit.to_owned(),
            None if bind_host != "0.0.0.0" && bind_host != "::" => bind_host.to_owned(),
            None => detect_lan_ipv4(),
        };

        let mut token_bytes = [0u8; 16];
        rand::rng().fill_bytes(&mut token_bytes);
        let token = hex::encode(token_bytes);

        let host_for_url = if advertised_host.contains(':') && !advertised_host.starts_with('[') {
            format!("[{advertised_host}]")
        } else {
            advertised_host
        };
        let pairing_url = format!("http://{}:{}/d/{}", host_for_url, local_addr.port(), token);
        let qr_matrix = encode_qr_code(pairing_url.as_bytes())?;
        let qr_png_bytes = qr_matrix.to_rgba_png_bytes(config.qr_module_px)?;

        let expires_at = Instant::now() + config.ttl;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let running_flag = Arc::new(AtomicBool::new(true));
        let shared_clip: Arc<Mutex<Option<LanSharedClip>>> = Arc::new(Mutex::new(None));

        let thread_stop = Arc::clone(&stop_flag);
        let thread_running = Arc::clone(&running_flag);
        let thread_shared = Arc::clone(&shared_clip);
        let thread_token = token.clone();
        let callback: Arc<dyn Fn(LanReceivedItem) + Send + Sync> = Arc::new(event_callback);

        let worker = thread::Builder::new()
            .name("cbx-lan-drop".to_owned())
            .spawn(move || {
                run_accept_loop(
                    listener,
                    thread_token,
                    expires_at,
                    thread_stop,
                    thread_running,
                    thread_shared,
                    callback,
                );
            })
            .map_err(|err| SyncError::LanDrop(format!("spawn LAN drop thread failed: {err}")))?;

        Ok(Self {
            local_addr,
            token,
            pairing_url,
            qr_matrix,
            qr_png_bytes,
            expires_at,
            stop_flag,
            running_flag,
            shared_clip,
            worker_handle: Some(worker),
        })
    }

    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub const fn port(&self) -> u16 {
        self.local_addr.port()
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn pairing_url(&self) -> &str {
        &self.pairing_url
    }

    pub const fn qr_matrix(&self) -> &QrMatrix {
        &self.qr_matrix
    }

    pub fn qr_png_bytes(&self) -> &[u8] {
        &self.qr_png_bytes
    }

    pub const fn expires_at(&self) -> Instant {
        self.expires_at
    }

    pub fn is_running(&self) -> bool {
        self.running_flag.load(Ordering::Acquire) && Instant::now() < self.expires_at
    }

    /// Updates the desktop clipboard item snapshot exposed at `GET /d/<token>/current`.
    pub fn set_shared_clip(&self, clip: Option<LanSharedClip>) {
        if let Ok(mut guard) = self.shared_clip.lock() {
            *guard = clip;
        }
    }

    /// Returns a cloneable handle to the shared desktop clip slot.
    pub fn shared_clip_handle(&self) -> Arc<Mutex<Option<LanSharedClip>>> {
        Arc::clone(&self.shared_clip)
    }

    /// Immediately terminates the accept loop and joins the worker thread so the OS TCP port is
    /// guaranteed closed and unbound before this call returns.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.worker_handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
        self.running_flag.store(false, Ordering::Release);
    }
}

impl Drop for LanDropServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Returns `true` strictly for loopback, RFC 1918 private IPv4, link-local, RFC 6598 CGNAT,
/// and IPv6 loopback / ULA / link-local peers so public internet hosts are always rejected.
pub fn is_lan_peer_allowed(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (oct[0] == 100 && (64..=127).contains(&oct[1]))
        }
        IpAddr::V6(v6) => {
            if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                return is_lan_peer_allowed(IpAddr::V4(mapped_v4));
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback() || (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

/// Decodes an uploaded image payload under strict pixel-dimension and allocation ceilings,
/// catching any decoder panic so malformed or adversarial files cannot kill the LAN worker.
pub(crate) fn decode_bounded_lan_image(raw_bytes: &[u8]) -> Result<DynamicImage, ()> {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let mut reader = ImageReader::new(Cursor::new(raw_bytes))
            .with_guessed_format()
            .map_err(|_| ())?;
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_LAN_DROP_IMAGE_DIM);
        limits.max_image_height = Some(MAX_LAN_DROP_IMAGE_DIM);
        limits.max_alloc = Some(MAX_LAN_DROP_IMAGE_DECODE_ALLOC_BYTES);
        reader.limits(limits);
        reader.decode().map_err(|_| ())
    }));
    outcome.unwrap_or(Err(()))
}

struct ActiveConnGuard(Arc<AtomicUsize>);

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_conn_slot(active: &Arc<AtomicUsize>) -> Option<ActiveConnGuard> {
    let mut cur = active.load(Ordering::Acquire);
    while cur < MAX_LAN_DROP_CONCURRENT_CONNS {
        match active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(ActiveConnGuard(Arc::clone(active))),
            Err(observed) => cur = observed,
        }
    }
    None
}

fn run_accept_loop(
    listener: TcpListener,
    expected_token: String,
    expires_at: Instant,
    stop_flag: Arc<AtomicBool>,
    running_flag: Arc<AtomicBool>,
    shared_clip: Arc<Mutex<Option<LanSharedClip>>>,
    callback: Arc<dyn Fn(LanReceivedItem) + Send + Sync>,
) {
    let active_conns = Arc::new(AtomicUsize::new(0));
    while !stop_flag.load(Ordering::Acquire) && Instant::now() < expires_at {
        match listener.accept() {
            Ok((mut stream, peer)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(STREAM_IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(STREAM_IO_TIMEOUT));

                if !is_lan_peer_allowed(peer.ip()) {
                    let _ = write_http_response(
                        &mut stream,
                        403,
                        "Forbidden",
                        "text/plain; charset=utf-8",
                        b"LAN peers only",
                    );
                    continue;
                }
                let Some(slot_guard) = try_acquire_conn_slot(&active_conns) else {
                    let _ = write_http_response(
                        &mut stream,
                        503,
                        "Service Unavailable",
                        "text/plain; charset=utf-8",
                        b"Too many concurrent LAN drop connections",
                    );
                    continue;
                };

                let tok = expected_token.clone();
                let shared = Arc::clone(&shared_clip);
                let cb = Arc::clone(&callback);
                let conn_stop = Arc::clone(&stop_flag);
                let _ = stream.set_read_timeout(Some(STREAM_POLL_READ_TIMEOUT));
                let spawn_res = thread::Builder::new()
                    .name("cbx-lan-conn".to_owned())
                    .spawn(move || {
                        let _guard = slot_guard;
                        let deadline = Instant::now() + MAX_LAN_CONN_TOTAL_DURATION;
                        let _ = catch_unwind(AssertUnwindSafe(|| {
                            handle_http_connection(
                                &mut stream,
                                &tok,
                                &shared,
                                &cb,
                                deadline,
                                &conn_stop,
                            );
                        }));
                    });
                if spawn_res.is_err() {
                    // Thread spawn failure drops `slot_guard` automatically; ignore connection.
                }
            }
            Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= expires_at || stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let remaining = expires_at.saturating_duration_since(now);
                thread::park_timeout(remaining.min(ACCEPT_POLL_INTERVAL));
            }
            Err(_) => {
                thread::park_timeout(ACCEPT_POLL_INTERVAL);
            }
        }
    }
    drop(listener);
    running_flag.store(false, Ordering::Release);
}

struct ParsedHttpHead {
    method: String,
    path: String,
    query: String,
    content_length: Option<usize>,
    content_type: String,
    accept: String,
    prefetched_body: Vec<u8>,
}

fn read_chunk_with_deadlines(
    stream: &mut TcpStream,
    buf: &mut [u8],
    conn_deadline: Instant,
    stop_flag: &AtomicBool,
) -> Result<usize, (u16, &'static str)> {
    let idle_deadline = Instant::now() + STREAM_IO_TIMEOUT;
    loop {
        if stop_flag.load(Ordering::Acquire) {
            return Err((503, "Service Unavailable"));
        }
        let now = Instant::now();
        if now >= conn_deadline || now >= idle_deadline {
            return Err((408, "Request Timeout"));
        }
        match stream.read(buf) {
            Ok(n) => return Ok(n),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => return Err((400, "Bad Request")),
        }
    }
}

fn read_http_head(
    stream: &mut TcpStream,
    conn_deadline: Instant,
    stop_flag: &AtomicBool,
) -> Result<ParsedHttpHead, (u16, &'static str)> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = find_header_terminator(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            return Err((431, "Request Header Fields Too Large"));
        }
        let n = read_chunk_with_deadlines(stream, &mut chunk, conn_deadline, stop_flag)?;
        if n == 0 {
            return Err((400, "Bad Request"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head_str = std::str::from_utf8(&buf[..header_end]).map_err(|_| (400, "Bad Request"))?;
    let prefetched_body = buf[header_end + 4..].to_vec();

    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().ok_or((400, "Bad Request"))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or((400, "Bad Request"))?
        .to_ascii_uppercase();
    let raw_target = parts.next().ok_or((400, "Bad Request"))?;

    let (path_part, query_part) = raw_target
        .split_once('?')
        .map_or((raw_target, ""), |(p, q)| (p, q));

    let mut content_length = None;
    let mut content_type = String::new();
    let mut accept = String::new();

    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, val)) = line.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let v = val.trim();
            if key == "content-length" {
                let parsed = v.parse::<usize>().map_err(|_| (413, "Payload Too Large"))?;
                if parsed > MAX_LAN_DROP_BODY_BYTES {
                    return Err((413, "Payload Too Large"));
                }
                content_length = Some(parsed);
            } else if key == "content-type" {
                content_type = v.to_ascii_lowercase();
            } else if key == "accept" {
                accept = v.to_ascii_lowercase();
            }
        }
    }

    Ok(ParsedHttpHead {
        method,
        path: path_part.to_owned(),
        query: query_part.to_owned(),
        content_length,
        content_type,
        accept,
        prefetched_body,
    })
}

fn find_header_terminator(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn read_bounded_body(
    stream: &mut TcpStream,
    head: &ParsedHttpHead,
    conn_deadline: Instant,
    stop_flag: &AtomicBool,
) -> Result<Vec<u8>, (u16, &'static str)> {
    if head.prefetched_body.len() > MAX_LAN_DROP_BODY_BYTES {
        return Err((413, "Payload Too Large"));
    }

    let mut chunk = [0u8; 8192];
    if let Some(expected_len) = head.content_length {
        if expected_len > MAX_LAN_DROP_BODY_BYTES {
            return Err((413, "Payload Too Large"));
        }
        let mut body = Vec::with_capacity(expected_len.min(64 * 1024));
        let take_from_prefetch = head.prefetched_body.len().min(expected_len);
        body.extend_from_slice(&head.prefetched_body[..take_from_prefetch]);
        while body.len() < expected_len {
            let need = (expected_len - body.len()).min(chunk.len());
            let n =
                read_chunk_with_deadlines(stream, &mut chunk[..need], conn_deadline, stop_flag)?;
            if n == 0 {
                return Err((400, "Bad Request"));
            }
            body.extend_from_slice(&chunk[..n]);
        }
        Ok(body)
    } else {
        let mut body = head.prefetched_body.clone();
        loop {
            if body.len() > MAX_LAN_DROP_BODY_BYTES {
                return Err((413, "Payload Too Large"));
            }
            let budget = (MAX_LAN_DROP_BODY_BYTES + 1).saturating_sub(body.len());
            if budget == 0 {
                return Err((413, "Payload Too Large"));
            }
            let max_read = budget.min(chunk.len());
            let n = read_chunk_with_deadlines(
                stream,
                &mut chunk[..max_read],
                conn_deadline,
                stop_flag,
            )?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        if body.len() > MAX_LAN_DROP_BODY_BYTES {
            return Err((413, "Payload Too Large"));
        }
        Ok(body)
    }
}

fn handle_http_connection(
    stream: &mut TcpStream,
    expected_token: &str,
    shared_clip: &Arc<Mutex<Option<LanSharedClip>>>,
    callback: &Arc<dyn Fn(LanReceivedItem) + Send + Sync>,
    conn_deadline: Instant,
    stop_flag: &AtomicBool,
) {
    let head = match read_http_head(stream, conn_deadline, stop_flag) {
        Ok(h) => h,
        Err((code, msg)) => {
            let _ = write_http_response(
                stream,
                code,
                msg,
                "text/plain; charset=utf-8",
                msg.as_bytes(),
            );
            return;
        }
    };

    // Route structure must strictly begin with `/d/<token>`.
    let Some(after_prefix) = head.path.strip_prefix("/d/") else {
        let _ = write_http_response(
            stream,
            403,
            "Forbidden",
            "text/plain; charset=utf-8",
            b"Forbidden",
        );
        return;
    };
    let (candidate_token, tail_route) = after_prefix
        .split_once('/')
        .map_or((after_prefix, ""), |(tok, rest)| {
            (tok, rest.trim_end_matches('/'))
        });

    if !constant_time_token_eq(candidate_token.as_bytes(), expected_token.as_bytes()) {
        let _ = write_http_response(
            stream,
            403,
            "Forbidden",
            "text/plain; charset=utf-8",
            b"Forbidden",
        );
        return;
    }

    match (head.method.as_str(), tail_route) {
        ("GET", "") => {
            let html = render_mobile_portal_html(expected_token);
            let _ = write_http_response(
                stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
            );
        }
        ("POST", "text") => {
            let body = match read_bounded_body(stream, &head, conn_deadline, stop_flag) {
                Ok(b) => b,
                Err((code, msg)) => {
                    let _ = write_http_response(
                        stream,
                        code,
                        msg,
                        "text/plain; charset=utf-8",
                        msg.as_bytes(),
                    );
                    return;
                }
            };
            let decoded_text = if head.content_type.contains("application/json") {
                match serde_json::from_slice::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|val| val.get("text").and_then(|v| v.as_str()).map(str::to_owned))
                {
                    Some(t) => t,
                    None => {
                        let _ = write_http_response(
                            stream,
                            400,
                            "Bad Request",
                            "application/json",
                            br#"{"ok":false,"error":"invalid JSON text payload"}"#,
                        );
                        return;
                    }
                }
            } else {
                match String::from_utf8(body) {
                    Ok(s) => s,
                    Err(_) => {
                        let _ = write_http_response(
                            stream,
                            400,
                            "Bad Request",
                            "application/json",
                            br#"{"ok":false,"error":"invalid UTF-8 text"}"#,
                        );
                        return;
                    }
                }
            };

            if decoded_text.trim().is_empty() {
                let _ = write_http_response(
                    stream,
                    400,
                    "Bad Request",
                    "application/json",
                    br#"{"ok":false,"error":"text cannot be empty"}"#,
                );
                return;
            }

            callback(LanReceivedItem::Text {
                plain: decoded_text,
            });
            let _ = write_http_response(
                stream,
                200,
                "OK",
                "application/json",
                br#"{"ok":true,"kind":"text"}"#,
            );
        }
        ("POST", "image") => {
            let body = match read_bounded_body(stream, &head, conn_deadline, stop_flag) {
                Ok(b) => b,
                Err((code, msg)) => {
                    let _ = write_http_response(
                        stream,
                        code,
                        msg,
                        "text/plain; charset=utf-8",
                        msg.as_bytes(),
                    );
                    return;
                }
            };
            let raw_img_bytes = match extract_image_bytes(&body) {
                Ok(b) if !b.is_empty() => b,
                _ => {
                    let _ = write_http_response(
                        stream,
                        400,
                        "Bad Request",
                        "application/json",
                        br#"{"ok":false,"error":"invalid image payload"}"#,
                    );
                    return;
                }
            };

            let Ok(decoded) = decode_bounded_lan_image(&raw_img_bytes) else {
                let _ = write_http_response(
                    stream,
                    400,
                    "Bad Request",
                    "application/json",
                    br#"{"ok":false,"error":"unsupported or oversized image payload"}"#,
                );
                return;
            };
            let width = decoded.width();
            let height = decoded.height();
            let Ok(png_bytes) = encode_dynamic_image_to_png(decoded) else {
                let _ = write_http_response(
                    stream,
                    500,
                    "Internal Server Error",
                    "application/json",
                    br#"{"ok":false,"error":"PNG transcode failed"}"#,
                );
                return;
            };

            callback(LanReceivedItem::Image {
                png_bytes,
                width,
                height,
            });
            let resp_json = json!({
                "ok": true,
                "kind": "image",
                "width": width,
                "height": height,
            })
            .to_string();
            let _ =
                write_http_response(stream, 200, "OK", "application/json", resp_json.as_bytes());
        }
        ("GET", "current") | ("GET", "current/image.png") => {
            let snapshot = shared_clip.lock().ok().and_then(|g| g.clone());
            let wants_raw_png = tail_route == "current/image.png"
                || head.query.contains("raw=1")
                || head.accept.contains("image/png");

            match snapshot {
                None => {
                    let _ = write_http_response(
                        stream,
                        200,
                        "OK",
                        "application/json",
                        br#"{"available":false}"#,
                    );
                }
                Some(LanSharedClip::Text { plain }) => {
                    let payload = json!({
                        "available": true,
                        "kind": "text",
                        "text": plain,
                    })
                    .to_string();
                    let _ = write_http_response(
                        stream,
                        200,
                        "OK",
                        "application/json",
                        payload.as_bytes(),
                    );
                }
                Some(LanSharedClip::Image {
                    png_bytes,
                    width,
                    height,
                }) => {
                    if wants_raw_png {
                        let _ = write_http_response(stream, 200, "OK", "image/png", &png_bytes);
                    } else {
                        let payload = json!({
                            "available": true,
                            "kind": "image",
                            "width": width,
                            "height": height,
                            "byte_size": png_bytes.len(),
                            "image_url": format!("/d/{expected_token}/current/image.png"),
                        })
                        .to_string();
                        let _ = write_http_response(
                            stream,
                            200,
                            "OK",
                            "application/json",
                            payload.as_bytes(),
                        );
                    }
                }
            }
        }
        _ => {
            let _ = write_http_response(
                stream,
                404,
                "Not Found",
                "application/json",
                br#"{"ok":false,"error":"not found"}"#,
            );
        }
    }
}

fn encode_dynamic_image_to_png(img: DynamicImage) -> Result<Vec<u8>, SyncError> {
    let mut cursor = Cursor::new(Vec::new());
    img.write_to(&mut cursor, ImageFormat::Png)
        .map_err(|err| SyncError::LanDrop(format!("PNG encode failed: {err}")))?;
    Ok(cursor.into_inner())
}

fn extract_image_bytes(raw: &[u8]) -> Result<Vec<u8>, ()> {
    let trimmed = trim_ascii_whitespace(raw);
    if trimmed.starts_with(b"data:image/")
        && let Ok(as_str) = std::str::from_utf8(trimmed)
        && let Some((_, b64_part)) = as_str.split_once(";base64,")
    {
        return decode_base64_clean(b64_part);
    }
    Ok(raw.to_vec())
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn decode_base64_clean(input: &str) -> Result<Vec<u8>, ()> {
    let filtered: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if filtered.is_empty() || !filtered.len().is_multiple_of(4) {
        return Err(());
    }
    let mut out = Vec::with_capacity((filtered.len() / 4) * 3);
    let (quads, _) = filtered.as_chunks::<4>();
    for &[c0, c1, c2, c3] in quads {
        let v0 = b64_val(c0).ok_or(())?;
        let v1 = b64_val(c1).ok_or(())?;
        out.push((v0 << 2) | (v1 >> 4));
        if c2 != b'=' {
            let v2 = b64_val(c2).ok_or(())?;
            out.push(((v1 & 0x0F) << 4) | (v2 >> 2));
            if c3 != b'=' {
                let v3 = b64_val(c3).ok_or(())?;
                out.push(((v2 & 0x03) << 6) | v3);
            }
        }
    }
    Ok(out)
}

const fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status_code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn render_mobile_portal_html(token: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1">
<title>ClipboardX Quick Drop</title>
<style>
:root{{color-scheme:dark;--bg:#0f1117;--card:#181b24;--muted:#8f96a8;--fg:#eef1f8;--accent:#4f8cff;--ok:#2ecc71;--err:#ff5c5c}}
*{{box-sizing:border-box;margin:0;padding:0}}
body{{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;background:var(--bg);color:var(--fg);padding:18px;max-width:520px;margin:0 auto;line-height:1.45}}
header{{display:flex;align-items:center;justify-content:space-between;margin-bottom:16px}}
h1{{font-size:18px;font-weight:650;letter-spacing:-0.01em}}
.badge{{font-size:11px;padding:3px 9px;border-radius:99px;background:rgba(79,140,255,.16);color:var(--accent);font-weight:600}}
.card{{background:var(--card);border-radius:14px;padding:16px;margin-bottom:14px}}
.card h2{{font-size:13px;color:var(--muted);font-weight:600;margin-bottom:10px;text-transform:uppercase;letter-spacing:.04em}}
textarea{{width:100%;min-height:104px;background:#10131a;color:var(--fg);border:none;border-radius:10px;padding:12px;font-size:15px;resize:vertical;outline:none;margin-bottom:10px}}
button,.file-btn{{display:inline-flex;align-items:center;justify-content:center;width:100%;padding:12px 14px;border:none;border-radius:10px;background:var(--accent);color:#fff;font-size:14px;font-weight:600;cursor:pointer}}
.secondary{{background:#242938;color:var(--fg);margin-top:8px}}
input[type=file]{{display:none}}
#shared-box{{background:#10131a;border-radius:10px;padding:12px;font-size:14px;word-break:break-all;min-height:44px;color:var(--muted)}}
#shared-box img{{max-width:100%;border-radius:8px;display:block;margin-bottom:8px}}
#status{{font-size:13px;text-align:center;min-height:20px;margin-top:6px;color:var(--muted)}}
</style>
</head>
<body>
<header><h1>ClipboardX Quick Drop</h1><span class="badge">LAN Direct</span></header>
<section class="card">
  <h2>1. Send Text or Code to Desktop</h2>
  <textarea id="txt" placeholder="Paste text, URL, or verification code..."></textarea>
  <button id="send-txt">Send Text</button>
</section>
<section class="card">
  <h2>2. Send Photo or Screenshot</h2>
  <label class="file-btn" for="img-in">Choose Photo / Camera</label>
  <input id="img-in" type="file" accept="image/*">
</section>
<section class="card">
  <h2>3. Desktop Shared Clip</h2>
  <div id="shared-box">Tap refresh to view current desktop clip.</div>
  <button class="secondary" id="refresh-cur">View / Copy Desktop Clip</button>
</section>
<div id="status"></div>
<script>
const BASE="/d/{token}";
const st=document.getElementById("status");
function msg(t,ok){{st.textContent=t;st.style.color=ok?"var(--ok)":"var(--err)";}}
document.getElementById("send-txt").onclick=async()=>{{
  const v=document.getElementById("txt").value;
  if(!v.trim()){{msg("Enter text first",false);return;}}
  const r=await fetch(BASE+"/text",{{method:"POST",headers:{{"Content-Type":"text/plain; charset=utf-8"}},body:v}});
  if(r.ok){{document.getElementById("txt").value="";msg("Delivered to desktop clipboard",true);}}
  else{{msg("Send failed ("+r.status+")",false);}}
}};
document.getElementById("img-in").onchange=async(e)=>{{
  const f=e.target.files[0];if(!f)return;
  msg("Uploading image...",true);
  const buf=await f.arrayBuffer();
  const r=await fetch(BASE+"/image",{{method:"POST",headers:{{"Content-Type":f.type||"application/octet-stream"}},body:buf}});
  e.target.value="";
  if(r.ok){{msg("Image delivered to desktop",true);}}else{{msg("Image upload failed ("+r.status+")",false);}}
}};
document.getElementById("refresh-cur").onclick=async()=>{{
  const box=document.getElementById("shared-box");
  const r=await fetch(BASE+"/current");
  if(!r.ok){{msg("Fetch failed",false);return;}}
  const d=await r.json();
  if(!d.available){{box.textContent="No clip shared from desktop yet.";return;}}
  if(d.kind==="text"){{
    box.textContent=d.text;
    if(navigator.clipboard){{try{{await navigator.clipboard.writeText(d.text);msg("Copied desktop text",true);}}catch(_){{}}}}
  }}else if(d.kind==="image"){{
    box.innerHTML="";
    const im=document.createElement("img");im.src=d.image_url+"?t="+Date.now();
    const a=document.createElement("a");a.href=d.image_url;a.download="clipboardx.png";a.style.color="var(--accent)";a.textContent="Download Original PNG ("+d.width+"x"+d.height+")";
    box.appendChild(im);box.appendChild(a);
  }}
}};
</script>
</body>
</html>"#
    )
}

#[cfg(test)]
mod tests {
    use std::net::TcpStream;

    use image::{Rgba, RgbaImage};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn send_raw_http(addr: SocketAddr, request_bytes: &[u8]) -> std::io::Result<Vec<u8>> {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        stream.write_all(request_bytes)?;
        stream.flush()?;
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp)?;
        Ok(resp)
    }

    fn parse_http_status_and_body(raw: &[u8]) -> Option<(u16, &[u8])> {
        let split = find_header_terminator(raw)?;
        let head = std::str::from_utf8(&raw[..split]).ok()?;
        let status_line = head.lines().next()?;
        let code = status_line.split_whitespace().nth(1)?.parse::<u16>().ok()?;
        Some((code, &raw[split + 4..]))
    }

    #[test]
    fn loopback_lan_drop_enforces_token_delivers_text_and_png_shares_clip_and_releases_port_on_drop()
    -> TestResult {
        let received: Arc<Mutex<Vec<LanReceivedItem>>> = Arc::new(Mutex::new(Vec::new()));
        let recv_sink = Arc::clone(&received);

        let cfg = LanDropConfig {
            bind_ip: "127.0.0.1".to_owned(),
            port: 0,
            advertise_host: None,
            ttl: Duration::from_secs(60),
            qr_module_px: 4,
        };
        let server = LanDropServer::start(cfg, move |item| {
            if let Ok(mut guard) = recv_sink.lock() {
                guard.push(item);
            }
        })?;

        let addr = server.local_addr();
        let token = server.token().to_owned();
        assert_eq!(token.len(), 32);
        assert!(server.pairing_url().contains(&token));
        assert!(server.qr_png_bytes().starts_with(b"\x89PNG\r\n\x1A\n"));

        // 1. Missing or wrong token requests MUST return 403 Forbidden.
        let unauth_root = send_raw_http(
            addr,
            b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )?;
        assert_eq!(
            parse_http_status_and_body(&unauth_root).map(|p| p.0),
            Some(403)
        );

        let wrong_tok_req = format!(
            "GET /d/{} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            "0".repeat(32)
        );
        let unauth_wrong = send_raw_http(addr, wrong_tok_req.as_bytes())?;
        assert_eq!(
            parse_http_status_and_body(&unauth_wrong).map(|p| p.0),
            Some(403)
        );

        // 2. Valid token GET renders responsive mobile portal HTML.
        let portal_req =
            format!("GET /d/{token} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        let portal_resp = send_raw_http(addr, portal_req.as_bytes())?;
        let (portal_code, portal_body) =
            parse_http_status_and_body(&portal_resp).ok_or("parse portal response")?;
        assert_eq!(portal_code, 200);
        assert!(std::str::from_utf8(portal_body)?.contains("ClipboardX Quick Drop"));

        // 3. Valid token POST `/text` triggers callback with exact UTF-8 string.
        let text_payload = "OTP 849201 from mobile phone";
        let post_text_req = format!(
            "POST /d/{token}/text HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            text_payload.len(),
            text_payload
        );
        let text_resp = send_raw_http(addr, post_text_req.as_bytes())?;
        assert_eq!(
            parse_http_status_and_body(&text_resp).map(|p| p.0),
            Some(200)
        );

        // 4. Valid token POST `/image` (even JPEG input) transcodes to standard PNG and triggers callback.
        let mut src_img = RgbaImage::new(12, 9);
        src_img.put_pixel(3, 4, Rgba([220, 40, 90, 255]));
        let mut jpeg_buf = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(src_img).write_to(&mut jpeg_buf, ImageFormat::Jpeg)?;
        let jpeg_bytes = jpeg_buf.into_inner();

        let mut post_img_req = format!(
            "POST /d/{token}/image HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            jpeg_bytes.len()
        )
        .into_bytes();
        post_img_req.extend_from_slice(&jpeg_bytes);
        let img_resp = send_raw_http(addr, &post_img_req)?;
        assert_eq!(
            parse_http_status_and_body(&img_resp).map(|p| p.0),
            Some(200)
        );

        // Oversized Content-Length (> 16 MiB) is rejected immediately with 413.
        let oversize_req = format!(
            "POST /d/{token}/image HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\nx",
            MAX_LAN_DROP_BODY_BYTES + 1024
        );
        let oversize_resp = send_raw_http(addr, oversize_req.as_bytes())?;
        assert_eq!(
            parse_http_status_and_body(&oversize_resp).map(|p| p.0),
            Some(413)
        );

        let items = received.lock().map_err(|_| "poisoned")?.clone();
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0],
            LanReceivedItem::Text {
                plain: text_payload.to_owned()
            }
        );
        match &items[1] {
            LanReceivedItem::Image {
                png_bytes,
                width,
                height,
            } => {
                assert_eq!((*width, *height), (12, 9));
                assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1A\n"));
            }
            other => return Err(format!("expected Image callback item, got {other:?}").into()),
        }

        // 5. Desktop shared clip is retrievable via `GET /d/<token>/current`.
        server.set_shared_clip(Some(LanSharedClip::Text {
            plain: "Desktop shared snippet #42".to_owned(),
        }));
        let cur_req = format!(
            "GET /d/{token}/current HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        );
        let cur_resp = send_raw_http(addr, cur_req.as_bytes())?;
        let (cur_code, cur_body) =
            parse_http_status_and_body(&cur_resp).ok_or("parse current response")?;
        assert_eq!(cur_code, 200);
        let cur_json: serde_json::Value = serde_json::from_slice(cur_body)?;
        assert_eq!(cur_json["available"], true);
        assert_eq!(cur_json["text"], "Desktop shared snippet #42");

        // 6. Dropping `LanDropServer` MUST immediately close and release the TCP port.
        drop(server);
        let post_drop_connect = TcpStream::connect_timeout(&addr, Duration::from_millis(500));
        assert!(
            post_drop_connect.is_err(),
            "TCP port {addr} must refuse connections immediately after LanDropServer is dropped"
        );

        Ok(())
    }

    #[test]
    fn counterexample_lan_drop_rejects_public_peer_ips_and_oversized_png_bombs() {
        // Public IPv4/IPv6 peers must never be allowed to connect.
        assert!(!is_lan_peer_allowed(IpAddr::V4(std::net::Ipv4Addr::new(
            8, 8, 8, 8
        ))));
        assert!(!is_lan_peer_allowed(IpAddr::V4(std::net::Ipv4Addr::new(
            1, 1, 1, 1
        ))));
        assert!(!is_lan_peer_allowed(IpAddr::V6(std::net::Ipv6Addr::new(
            0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111
        ))));

        // Loopback, RFC1918, link-local, CGNAT, and IPv6 ULA are allowed.
        assert!(is_lan_peer_allowed(IpAddr::V4(
            std::net::Ipv4Addr::LOCALHOST
        )));
        assert!(is_lan_peer_allowed(IpAddr::V4(std::net::Ipv4Addr::new(
            192, 168, 1, 42
        ))));
        assert!(is_lan_peer_allowed(IpAddr::V4(std::net::Ipv4Addr::new(
            10, 0, 0, 9
        ))));
        assert!(is_lan_peer_allowed(IpAddr::V4(std::net::Ipv4Addr::new(
            172, 20, 10, 2
        ))));
        assert!(is_lan_peer_allowed(IpAddr::V4(std::net::Ipv4Addr::new(
            100, 64, 0, 5
        ))));
        assert!(is_lan_peer_allowed(IpAddr::V6(
            std::net::Ipv6Addr::LOCALHOST
        )));
        assert!(is_lan_peer_allowed(IpAddr::V6(std::net::Ipv6Addr::new(
            0xfd12, 0x3456, 0, 0, 0, 0, 0, 1
        ))));

        // Craft a minimal valid PNG header claiming 20,000 x 20,000 dimensions (decompression bomb)
        // and verify `decode_bounded_lan_image` rejects it immediately without OOM or panic.
        let mut fake_png = Vec::new();
        fake_png.extend_from_slice(b"\x89PNG\r\n\x1A\n");
        fake_png.extend_from_slice(&13u32.to_be_bytes());
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        fake_png.extend_from_slice(&ihdr);
        fake_png.extend_from_slice(&0u32.to_be_bytes());
        assert!(decode_bounded_lan_image(&fake_png).is_err());
    }

    #[test]
    fn counterexample_lan_drop_rejects_malformed_json_and_truncated_stream_without_content_length()
    -> TestResult {
        let received: Arc<Mutex<Vec<LanReceivedItem>>> = Arc::new(Mutex::new(Vec::new()));
        let recv_sink = Arc::clone(&received);

        let server = LanDropServer::start(
            LanDropConfig {
                bind_ip: "127.0.0.1".to_owned(),
                port: 0,
                advertise_host: None,
                ttl: Duration::from_secs(60),
                qr_module_px: 4,
            },
            move |item| {
                if let Ok(mut guard) = recv_sink.lock() {
                    guard.push(item);
                }
            },
        )?;
        let addr = server.local_addr();
        let token = server.token().to_owned();

        // Counterexample 1: Malformed JSON with `application/json` must return 400 and never ingest raw JSON.
        let bad_json = "{broken";
        let bad_json_req = format!(
            "POST /d/{token}/text HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bad_json}",
            bad_json.len()
        );
        let resp1 = send_raw_http(addr, bad_json_req.as_bytes())?;
        assert_eq!(parse_http_status_and_body(&resp1).map(|p| p.0), Some(400));

        // Counterexample 2: Valid JSON missing `"text"` field must also return 400.
        let missing_field = r#"{"other":"value"}"#;
        let missing_req = format!(
            "POST /d/{token}/text HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{missing_field}",
            missing_field.len()
        );
        let resp2 = send_raw_http(addr, missing_req.as_bytes())?;
        assert_eq!(parse_http_status_and_body(&resp2).map(|p| p.0), Some(400));

        // Counterexample 3: Upload without Content-Length that stalls mid-body must fail with 408
        // instead of swallowing the timeout error and ingesting partial text.
        let mut stalled = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
        stalled.set_read_timeout(Some(Duration::from_secs(5)))?;
        let partial_req = format!(
            "POST /d/{token}/text HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain\r\n\r\nhalf-written-secret"
        );
        stalled.write_all(partial_req.as_bytes())?;
        stalled.flush()?;
        let mut resp3 = Vec::new();
        stalled.read_to_end(&mut resp3)?;
        assert_eq!(parse_http_status_and_body(&resp3).map(|p| p.0), Some(408));

        assert!(
            received.lock().map_err(|_| "poisoned")?.is_empty(),
            "none of the malformed or stalled requests may invoke the clipboard callback"
        );
        Ok(())
    }

    #[test]
    fn property_select_preferred_lan_ipv4_prefers_real_rfc1918_over_docker_vpn_and_link_local() {
        assert_eq!(
            select_preferred_lan_ipv4(&[
                Ipv4Addr::new(127, 0, 0, 1),
                Ipv4Addr::new(169, 254, 12, 34),
                Ipv4Addr::new(100, 64, 0, 1),
                Ipv4Addr::new(172, 17, 0, 1),
                Ipv4Addr::new(192, 168, 1, 88),
            ]),
            Ipv4Addr::new(192, 168, 1, 88)
        );
        assert_eq!(
            select_preferred_lan_ipv4(
                &[Ipv4Addr::new(172, 17, 0, 1), Ipv4Addr::new(10, 0, 1, 42),]
            ),
            Ipv4Addr::new(10, 0, 1, 42)
        );
        assert_eq!(
            select_preferred_lan_ipv4(&[Ipv4Addr::UNSPECIFIED, Ipv4Addr::LOCALHOST]),
            Ipv4Addr::LOCALHOST
        );
    }
}
