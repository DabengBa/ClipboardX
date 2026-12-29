//! On-demand, zero-standby-port LAN QR pairing and mobile quick-drop HTTP endpoint
//! ([`LanDropServer`]):
//! - Binds an ephemeral TCP port (`TcpListener::bind((bind_ip, 0))`) strictly while an active
//!   pairing session is open and releases the OS socket immediately upon `stop()`, `Drop`, or TTL expiry
//! - Detects the local outbound LAN IPv4 address via pure-safe non-transmitting UDP routing lookup
//! - Generates a one-time 128-bit CSPRNG hex token + offline ISO/IEC 18004 QR matrix and PNG bytes
//! - Enforces constant-time token verification (`403 Forbidden` on any mismatch) and a strict
//!   `<= 16 MiB` request body ceiling before decoding text or transcoding uploaded images to PNG

mod http;
mod network;

use cbx_domain::{LanDropConfig, LanSharedClip};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rand::Rng;

use crate::error::SyncError;
use crate::qr::{QrMatrix, encode_qr_code};

use http::{STREAM_IO_TIMEOUT, handle_http_connection, write_http_response};
pub use network::{constant_time_token_eq, detect_lan_ipv4, is_lan_peer_allowed};

/// Hard ceiling (`16 MiB`) on a single mobile text or image upload body to prevent OOM abuse.
pub const MAX_LAN_DROP_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Hard pixel dimension ceiling (`8192x8192`) guarding against PNG/JPEG decompression bombs.
pub const MAX_LAN_DROP_IMAGE_DIM: u32 = 8_192;

/// Hard decoded bitmap memory allocation ceiling (`128 MiB`) inside the image decoder.
pub const MAX_LAN_DROP_IMAGE_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum simultaneous in-flight LAN HTTP connections before fast-failing with `503`.
const MAX_LAN_DROP_CONCURRENT_CONNS: usize = 4;

const STREAM_POLL_READ_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_LAN_CONN_TOTAL_DURATION: Duration = Duration::from_secs(10);
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Host ingestion failure returned by the [`LanDropServer`] receive callback so HTTP responses
/// accurately report `413` / `422` / `500` instead of `200 OK` when the desktop drops or fails to
/// persist a delivered item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LanDropIngestError {
    /// Item exceeded the desktop host's configured single-item size ceiling (`413`).
    PayloadTooLarge(String),
    /// Item was rejected by desktop host policy or filtering rules (`422`).
    Rejected(String),
    /// Desktop storage or internal ingestion failed (`500`).
    StorageFailed(String),
}

impl LanDropIngestError {
    /// Maps this ingestion failure to its wire HTTP status code and reason phrase.
    pub const fn http_status(&self) -> (u16, &'static str) {
        match self {
            Self::PayloadTooLarge(_) => (413, "Payload Too Large"),
            Self::Rejected(_) => (422, "Unprocessable Entity"),
            Self::StorageFailed(_) => (500, "Internal Server Error"),
        }
    }

    /// Returns the human-readable failure reason returned to the paired mobile client.
    pub fn message(&self) -> &str {
        match self {
            Self::PayloadTooLarge(msg) | Self::Rejected(msg) | Self::StorageFailed(msg) => msg,
        }
    }
}

impl std::fmt::Display for LanDropIngestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for LanDropIngestError {}

/// Callback invoked synchronously for every verified LAN quick-drop item before sending the HTTP
/// status response to the paired mobile client.
pub type LanDropReceiveCallback =
    Arc<dyn Fn(LanReceivedItem) -> Result<(), LanDropIngestError> + Send + Sync>;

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

impl LanReceivedItem {
    /// Returns the raw payload byte length of this received item.
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Text { plain } => plain.len(),
            Self::Image { png_bytes, .. } => png_bytes.len(),
        }
    }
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
    shutdown: LanDropShutdown,
}

impl LanDropServer {
    /// Binds an on-demand TCP listener, generates a fresh 128-bit random pairing token and QR code,
    /// and spawns the bounded-TTL background HTTP handler thread.
    pub fn start<F>(config: LanDropConfig, event_callback: F) -> Result<Self, SyncError>
    where
        F: Fn(LanReceivedItem) -> Result<(), LanDropIngestError> + Send + Sync + 'static,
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

        let expires_at = Instant::now()
            .checked_add(config.ttl)
            .ok_or_else(|| SyncError::LanDrop("invalid LAN session lifetime".to_owned()))?;
        let state = Arc::new(SessionState::new(listener));
        let thread_state = Arc::clone(&state);
        let thread_token = token.clone();
        let callback: LanDropReceiveCallback = Arc::new(event_callback);
        let worker = thread::Builder::new()
            .name("cbx-lan-drop".to_owned())
            .spawn(move || run_accept_loop(thread_state, thread_token, expires_at, callback))
            .map_err(|err| SyncError::LanDrop(format!("spawn LAN drop thread failed: {err}")))?;

        Ok(Self {
            local_addr,
            token,
            pairing_url,
            qr_matrix,
            qr_png_bytes,
            expires_at,
            shutdown: LanDropShutdown {
                state,
                worker: Arc::new(Mutex::new(Some(worker))),
            },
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
        !self.shutdown.state.stopped.load(Ordering::Acquire) && Instant::now() < self.expires_at
    }

    /// Updates the desktop clipboard item exposed by the active session.
    pub fn set_shared_clip(&self, clip: Option<LanSharedClip>) {
        if let Ok(mut guard) = self.shutdown.state.shared_clip.lock()
            && self.is_running()
        {
            *guard = clip;
        }
    }

    pub fn shutdown_handle(&self) -> LanDropShutdown {
        self.shutdown.clone()
    }

    /// Closes the listener and all accepted sockets before returning.
    pub fn stop(&mut self) {
        self.shutdown.close();
    }
}

impl Drop for LanDropServer {
    fn drop(&mut self) {
        self.stop();
    }
}

struct SessionNetwork {
    listener: Option<TcpListener>,
    clients: [Option<TcpStream>; MAX_LAN_DROP_CONCURRENT_CONNS],
}

struct SessionState {
    stopped: AtomicBool,
    finished: AtomicBool,
    network: Mutex<SessionNetwork>,
    shared_clip: Mutex<Option<LanSharedClip>>,
}

impl SessionState {
    fn new(listener: TcpListener) -> Self {
        Self {
            stopped: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            network: Mutex::new(SessionNetwork {
                listener: Some(listener),
                clients: std::array::from_fn(|_| None),
            }),
            shared_clip: Mutex::new(None),
        }
    }

    fn close(&self) {
        self.stopped.store(true, Ordering::Release);
        let mut network = self
            .network
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        network.listener.take();
        for client in &mut network.clients {
            if let Some(stream) = client.take() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        drop(network);
        if let Ok(mut clip) = self.shared_clip.lock() {
            clip.take();
        }
    }
}

/// Cross-thread shutdown handle retained by the host while the view owns session metadata.
#[derive(Clone)]
pub struct LanDropShutdown {
    state: Arc<SessionState>,
    worker: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl LanDropShutdown {
    pub fn close(&self) {
        self.state.close();
        if let Ok(worker) = self.worker.lock()
            && let Some(worker) = worker.as_ref()
        {
            worker.thread().unpark();
        }
    }

    pub fn is_closed(&self) -> bool {
        self.state
            .network
            .lock()
            .is_ok_and(|state| state.listener.is_none())
    }

    pub fn is_finished(&self) -> bool {
        self.state.finished.load(Ordering::Acquire)
    }

    /// Joins the accept loop and its admitted callbacks. Call only off the UI's modal-close path.
    pub fn drain(&self) {
        self.close();
        let worker = self.worker.lock().ok().and_then(|mut worker| worker.take());
        if let Some(worker) = worker
            && worker.join().is_err()
        {
            tracing::warn!("LAN drop listener worker panicked");
        }
    }
}

fn run_accept_loop(
    state: Arc<SessionState>,
    expected_token: String,
    expires_at: Instant,
    callback: LanDropReceiveCallback,
) {
    let mut workers: [Option<JoinHandle<()>>; MAX_LAN_DROP_CONCURRENT_CONNS] =
        std::array::from_fn(|_| None);
    while !state.stopped.load(Ordering::Acquire) && Instant::now() < expires_at {
        for (idx, worker) in workers.iter_mut().enumerate() {
            if worker.as_ref().is_some_and(JoinHandle::is_finished) {
                if let Ok(mut network) = state.network.lock() {
                    network.clients[idx].take();
                }
                if let Some(worker) = worker.take()
                    && worker.join().is_err()
                {
                    tracing::warn!("LAN drop connection worker panicked");
                }
            }
        }
        let Ok(mut network) = state.network.lock() else {
            break;
        };
        if state.stopped.load(Ordering::Acquire) || Instant::now() >= expires_at {
            break;
        }
        let Some(listener) = network.listener.as_ref() else {
            break;
        };
        if let Ok((stream, peer)) = listener.accept() {
            if let Some(idx) = workers.iter().position(Option::is_none) {
                match stream.try_clone() {
                    Ok(control_socket) => {
                        network.clients[idx] = Some(control_socket);
                        drop(network);
                        match spawn_connection(
                            stream,
                            peer,
                            Arc::clone(&state),
                            expected_token.clone(),
                            expires_at,
                            Arc::clone(&callback),
                        ) {
                            Ok(worker) => workers[idx] = Some(worker),
                            Err(err) => {
                                if let Ok(mut network) = state.network.lock() {
                                    network.clients[idx].take();
                                }
                                tracing::warn!(error = %err, "LAN drop connection worker unavailable");
                            }
                        }
                        continue;
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "LAN drop connection control unavailable")
                    }
                }
            } else {
                // An overloaded peer cannot delay shutdown or occupy an additional worker.
                let mut stream = stream;
                if stream.set_nonblocking(true).is_ok() {
                    let _ = write_http_response(
                        &mut stream,
                        503,
                        "Service Unavailable",
                        "text/plain; charset=utf-8",
                        b"Too many concurrent LAN drop connections",
                    );
                }
                drop(stream);
                drop(network);
                continue;
            }
        }
        drop(network);
        thread::park_timeout(
            expires_at
                .saturating_duration_since(Instant::now())
                .min(ACCEPT_POLL_INTERVAL),
        );
    }

    state.close();
    for worker in workers.into_iter().flatten() {
        if worker.join().is_err() {
            tracing::warn!("LAN drop connection worker panicked");
        }
    }
    state.finished.store(true, Ordering::Release);
}

fn spawn_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    state: Arc<SessionState>,
    token: String,
    expires_at: Instant,
    callback: LanDropReceiveCallback,
) -> std::io::Result<JoinHandle<()>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(STREAM_POLL_READ_TIMEOUT))?;
    stream.set_write_timeout(Some(STREAM_IO_TIMEOUT))?;
    thread::Builder::new()
        .name("cbx-lan-conn".to_owned())
        .spawn(move || {
            if !state.stopped.load(Ordering::Acquire) && Instant::now() < expires_at {
                if is_lan_peer_allowed(peer.ip()) {
                    let deadline = expires_at.min(Instant::now() + MAX_LAN_CONN_TOTAL_DURATION);
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        handle_http_connection(
                            &mut stream,
                            &token,
                            &state.shared_clip,
                            &callback,
                            deadline,
                            &state.stopped,
                        );
                    }));
                } else {
                    let _ = write_http_response(
                        &mut stream,
                        403,
                        "Forbidden",
                        "text/plain; charset=utf-8",
                        b"LAN peers only",
                    );
                }
            }
            // A reader can observe session expiry before the accept loop wakes.
            // Retire the listener before this client observes EOF. A shorter
            // per-request deadline must never retire a still-valid session.
            if Instant::now() >= expires_at || state.stopped.load(Ordering::Acquire) {
                state.close();
            }
            let _ = stream.shutdown(Shutdown::Both);
        })
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read, Write};
    use std::net::{IpAddr, Ipv4Addr, TcpStream};

    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};

    use super::http::{decode_bounded_lan_image, find_header_terminator};
    use super::network::select_preferred_lan_ipv4;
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

    fn loopback_config(ttl: Duration) -> LanDropConfig {
        LanDropConfig {
            bind_ip: "127.0.0.1".to_owned(),
            ttl,
            ..LanDropConfig::default()
        }
    }

    #[test]
    fn stop_closes_accepted_socket_before_blocked_ingestion_finishes() -> TestResult {
        let (entered, wait_entered) = std::sync::mpsc::channel();
        let (release, wait_release) = std::sync::mpsc::channel();
        let wait_release = Mutex::new(wait_release);
        let mut server =
            LanDropServer::start(loopback_config(Duration::from_secs(30)), move |_| {
                entered
                    .send(())
                    .map_err(|_| LanDropIngestError::Rejected("fixture closed".into()))?;
                wait_release
                    .lock()
                    .map_err(|_| LanDropIngestError::Rejected("fixture unavailable".into()))?
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|_| LanDropIngestError::Rejected("fixture timed out".into()))
            })?;
        let address = server.local_addr();
        let shutdown = server.shutdown_handle();
        let mut client = TcpStream::connect(address)?;
        client.set_read_timeout(Some(Duration::from_millis(500)))?;
        write!(
            client,
            "POST /d/{}/text HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello",
            server.token()
        )?;
        wait_entered.recv_timeout(Duration::from_secs(2))?;

        server.stop();
        server.stop();
        let accepted_is_closed = socket_closed(&mut client);
        let listener_is_closed =
            TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_err();
        let callback_still_blocked = !shutdown.is_finished();
        release.send(())?;
        shutdown.drain();

        assert!(accepted_is_closed);
        assert!(listener_is_closed);
        assert!(
            callback_still_blocked,
            "closing the sockets must not wait for the callback"
        );
        assert!(shutdown.is_finished());
        Ok(())
    }

    #[test]
    fn connection_observing_expiry_closes_session_without_accept_loop_progress() -> TestResult {
        // Hold the accept loop back so the reader necessarily observes expiry first.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let mut client = TcpStream::connect(address)?;
        client.set_read_timeout(Some(Duration::from_secs(2)))?;
        let (stream, peer) = listener.accept()?;
        let state = Arc::new(SessionState::new(listener));
        state.network.lock().expect("network").clients[0] = Some(stream.try_clone()?);
        *state.shared_clip.lock().expect("clip") = Some(LanSharedClip::Text {
            plain: "fixture".into(),
        });
        client.write_all(b"POST /d/test/text HTTP/1.1\r\nContent-Length: 64\r\n\r\npartial")?;
        let worker = spawn_connection(
            stream,
            peer,
            Arc::clone(&state),
            "test".into(),
            Instant::now() + Duration::from_millis(100),
            Arc::new(|_| Ok(())),
        )?;
        worker.join().expect("connection worker");
        assert!(state.stopped.load(Ordering::Acquire));
        let network = state.network.lock().expect("network");
        assert!(network.listener.is_none());
        assert!(network.clients.iter().all(Option::is_none));
        drop(network);
        assert!(state.shared_clip.lock().expect("clip").is_none());
        assert!(TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_err());
        Ok(())
    }

    #[test]
    fn expired_session_closes_partial_upload_and_drops_shared_content() -> TestResult {
        let ingested = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&ingested);
        let mut server =
            LanDropServer::start(loopback_config(Duration::from_secs(1)), move |_| {
                observed.store(true, Ordering::Release);
                Ok(())
            })?;
        let address = server.local_addr();
        let shutdown = server.shutdown_handle();
        server.set_shared_clip(Some(LanSharedClip::Text {
            plain: "synthetic clip".to_owned(),
        }));
        let mut client = TcpStream::connect(address)?;
        client.set_read_timeout(Some(Duration::from_secs(2)))?;
        write!(
            client,
            "POST /d/{}/text HTTP/1.1\r\nContent-Length: 9999\r\n\r\nincomplete",
            server.token()
        )?;
        let mut response = Vec::new();
        let read = client.read_to_end(&mut response);
        assert!(
            read.is_ok()
                || read.is_err_and(|err| matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::ConnectionReset
                ))
        );
        assert!(!response.starts_with(b"HTTP/1.1 200"));
        assert!(shutdown.is_closed());
        assert!(TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_err());
        shutdown.drain();
        assert!(!ingested.load(Ordering::Acquire));
        assert!(
            shutdown
                .state
                .shared_clip
                .lock()
                .expect("shared content")
                .is_none()
        );
        server.stop();
        Ok(())
    }

    fn socket_closed(stream: &mut TcpStream) -> bool {
        match stream.read(&mut [0]) {
            Ok(0) => true,
            Err(err) => matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::ConnectionReset
            ),
            Ok(_) => false,
        }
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
            Ok(())
        })?;

        let addr = server.local_addr();
        let token = server.token().to_owned();
        assert_eq!(token.len(), 32);
        assert!(server.pairing_url().contains(&token));
        assert!(server.qr_png_bytes().starts_with(b"\x89PNG\r\n\x1A\n"));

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

        let portal_req =
            format!("GET /d/{token} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        let portal_resp = send_raw_http(addr, portal_req.as_bytes())?;
        let (portal_code, portal_body) =
            parse_http_status_and_body(&portal_resp).ok_or("parse portal response")?;
        assert_eq!(portal_code, 200);
        assert!(std::str::from_utf8(portal_body)?.contains("ClipboardX Quick Drop"));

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
        assert!(!is_lan_peer_allowed(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_lan_peer_allowed(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_lan_peer_allowed(IpAddr::V6(std::net::Ipv6Addr::new(
            0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111
        ))));

        assert!(is_lan_peer_allowed(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(is_lan_peer_allowed(IpAddr::V4(Ipv4Addr::new(
            192, 168, 1, 42
        ))));
        assert!(is_lan_peer_allowed(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9))));
        assert!(is_lan_peer_allowed(IpAddr::V4(Ipv4Addr::new(
            172, 20, 10, 2
        ))));
        assert!(is_lan_peer_allowed(IpAddr::V4(Ipv4Addr::new(
            100, 64, 0, 5
        ))));
        assert!(is_lan_peer_allowed(IpAddr::V6(
            std::net::Ipv6Addr::LOCALHOST
        )));
        assert!(is_lan_peer_allowed(IpAddr::V6(std::net::Ipv6Addr::new(
            0xfd12, 0x3456, 0, 0, 0, 0, 0, 1
        ))));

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
                Ok(())
            },
        )?;
        let addr = server.local_addr();
        let token = server.token().to_owned();

        let bad_json = "not-json";
        let bad_json_req = format!(
            "POST /d/{token}/text HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bad_json}",
            bad_json.len()
        );
        let resp1 = send_raw_http(addr, bad_json_req.as_bytes())?;
        assert_eq!(parse_http_status_and_body(&resp1).map(|p| p.0), Some(400));

        let missing_field = r#"{"other":"value"}"#;
        let missing_req = format!(
            "POST /d/{token}/text HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{missing_field}",
            missing_field.len()
        );
        let resp2 = send_raw_http(addr, missing_req.as_bytes())?;
        assert_eq!(parse_http_status_and_body(&resp2).map(|p| p.0), Some(400));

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

    #[test]
    fn counterexample_lan_drop_sequential_multi_text_and_multi_image_queue_preserves_order_and_serves_bilingual_portal()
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
                Ok(())
            },
        )?;
        let addr = server.local_addr();
        let token = server.token().to_owned();

        let portal_req =
            format!("GET /d/{token} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        let portal_resp = send_raw_http(addr, portal_req.as_bytes())?;
        let (code, body) = parse_http_status_and_body(&portal_resp).ok_or("parse portal")?;
        assert_eq!(code, 200);
        let html = std::str::from_utf8(body)?;
        assert!(html.contains("ClipboardX 局域网秒传"));
        assert!(html.contains("window.addEventListener(\"paste\""));
        assert!(html.contains("window.addEventListener(\"drop\""));
        assert!(html.contains("accept=\"image/*\" multiple"));
        assert!(html.contains("async function drainQueue()"));

        for text in ["first-note", "第二条中文内容", "third-line"] {
            let req = format!(
                "POST /d/{token}/text HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
            let resp = send_raw_http(addr, req.as_bytes())?;
            assert_eq!(parse_http_status_and_body(&resp).map(|p| p.0), Some(200));
        }

        let bad_req = format!(
            "POST /d/{token}/text HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 3\r\nConnection: close\r\n\r\n   "
        );
        let bad_resp = send_raw_http(addr, bad_req.as_bytes())?;
        assert_eq!(
            parse_http_status_and_body(&bad_resp).map(|p| p.0),
            Some(400)
        );

        let dims = [(8u32, 6u32), (10u32, 12u32), (14u32, 7u32)];
        for (idx, &(w, h)) in dims.iter().enumerate() {
            let mut img = RgbaImage::new(w, h);
            img.put_pixel(0, 0, Rgba([(idx as u8) * 60 + 20, 120, 200, 255]));
            let mut buf = Cursor::new(Vec::new());
            DynamicImage::ImageRgba8(img).write_to(&mut buf, ImageFormat::Png)?;
            let png = buf.into_inner();
            let mut req = format!(
                "POST /d/{token}/image HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                png.len()
            )
            .into_bytes();
            req.extend_from_slice(&png);
            let resp = send_raw_http(addr, &req)?;
            let (img_code, img_body) =
                parse_http_status_and_body(&resp).ok_or("parse image resp")?;
            assert_eq!(img_code, 200);
            let parsed: serde_json::Value = serde_json::from_slice(img_body)?;
            assert_eq!(parsed["ok"], true);
            assert_eq!(parsed["width"], w);
            assert_eq!(parsed["height"], h);
        }

        let items = received.lock().map_err(|_| "poisoned")?.clone();
        assert_eq!(items.len(), 6);
        assert_eq!(
            items[0],
            LanReceivedItem::Text {
                plain: "first-note".to_owned()
            }
        );
        assert_eq!(
            items[1],
            LanReceivedItem::Text {
                plain: "第二条中文内容".to_owned()
            }
        );
        assert_eq!(
            items[2],
            LanReceivedItem::Text {
                plain: "third-line".to_owned()
            }
        );
        for (offset, &(expected_w, expected_h)) in dims.iter().enumerate() {
            match &items[3 + offset] {
                LanReceivedItem::Image {
                    png_bytes,
                    width,
                    height,
                } => {
                    assert_eq!((*width, *height), (expected_w, expected_h));
                    assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1A\n"));
                }
                other => {
                    return Err(
                        format!("expected Image at index {}, got {other:?}", 3 + offset).into(),
                    );
                }
            }
        }

        drop(server);
        assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err());
        Ok(())
    }

    #[test]
    fn counterexample_lan_drop_propagates_desktop_rejections_and_storage_errors_as_non_2xx()
    -> TestResult {
        let server = LanDropServer::start(
            LanDropConfig {
                bind_ip: "127.0.0.1".to_owned(),
                port: 0,
                advertise_host: None,
                ttl: Duration::from_secs(60),
                qr_module_px: 4,
            },
            move |item| match item {
                LanReceivedItem::Text { plain } if plain.starts_with("too-big") => Err(
                    LanDropIngestError::PayloadTooLarge("item exceeds 10 MiB limit".to_owned()),
                ),
                LanReceivedItem::Text { plain } if plain.starts_with("blocked") => Err(
                    LanDropIngestError::Rejected("blocked by ignore filter".to_owned()),
                ),
                LanReceivedItem::Text { .. } => Err(LanDropIngestError::StorageFailed(
                    "sqlite disk full".to_owned(),
                )),
                LanReceivedItem::Image { .. } => Err(LanDropIngestError::PayloadTooLarge(
                    "image exceeds desktop size cap".to_owned(),
                )),
            },
        )?;
        let addr = server.local_addr();
        let token = server.token().to_owned();

        for (payload, expected_code, expected_substr) in [
            ("too-big-payload", 413u16, "10 MiB"),
            ("blocked-secret", 422u16, "ignore filter"),
            ("db-failure", 500u16, "disk full"),
        ] {
            let req = format!(
                "POST /d/{token}/text HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let resp = send_raw_http(addr, req.as_bytes())?;
            let (code, body) = parse_http_status_and_body(&resp).ok_or("parse resp")?;
            assert_eq!(code, expected_code, "payload={payload}");
            let parsed: serde_json::Value = serde_json::from_slice(body)?;
            assert_eq!(parsed["ok"], false);
            assert!(
                parsed["error"]
                    .as_str()
                    .is_some_and(|m| m.contains(expected_substr)),
                "unexpected error body: {parsed}"
            );
        }

        // Verify POST /image also propagates desktop rejection instead of returning 200 OK.
        let mut img = RgbaImage::new(4, 4);
        img.put_pixel(0, 0, Rgba([10, 20, 30, 255]));
        let mut png_buf = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img).write_to(&mut png_buf, ImageFormat::Png)?;
        let png = png_buf.into_inner();
        let mut img_req = format!(
            "POST /d/{token}/image HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            png.len()
        )
        .into_bytes();
        img_req.extend_from_slice(&png);
        let img_resp = send_raw_http(addr, &img_req)?;
        let (img_code, img_body) = parse_http_status_and_body(&img_resp).ok_or("parse img")?;
        assert_eq!(img_code, 413);
        let parsed: serde_json::Value = serde_json::from_slice(img_body)?;
        assert_eq!(parsed["ok"], false);
        Ok(())
    }

    #[test]
    fn property_lan_drop_ingest_errors_always_map_to_non_2xx_statuses_and_valid_messages() {
        let cases = [
            LanDropIngestError::PayloadTooLarge("exceeds \"10 MiB\"".to_owned()),
            LanDropIngestError::Rejected("filtered\nrule".to_owned()),
            LanDropIngestError::StorageFailed("io err".to_owned()),
        ];
        for err in &cases {
            let (code, reason) = err.http_status();
            assert!(code >= 400, "ingest error must never map to 2xx: {code}");
            assert!(!reason.is_empty());
            assert!(!err.message().is_empty());
        }
    }
}
