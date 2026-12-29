use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const FAULT_DISABLED: u8 = 0;
const DROP_NODE_PUT_REPLY: u8 = 1;
const FAIL_READBACK: u8 = 2;
const FAULT_OBSERVED: u8 = 3;

/// RFC 4918-compliant local loopback HTTP WebDAV server supporting Basic Auth, `MKCOL`
/// (returning `201 Created` on first creation and `405 Method Not Allowed` on existing collections),
/// `PUT`, `GET`, and `PROPFIND Depth: 1` (`207 Multi-Status`).
pub(super) struct LoopbackWebDavServer {
    pub(super) endpoint_url: String,
    expected_basic_auth: String,
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    state: Arc<AtomicU8>,
    ignored_probe_if_match: Arc<AtomicBool>,
    refuse_probe_cleanup: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl LoopbackWebDavServer {
    pub(super) fn start(username: &str, password: &str) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let expected_basic_auth = format!(
            "Basic {}",
            encode_test_base64(format!("{username}:{password}").as_bytes())
        );
        let files: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let dirs: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(BTreeSet::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let thread_files = Arc::clone(&files);
        let thread_dirs = Arc::clone(&dirs);
        let thread_stop = Arc::clone(&stop_flag);
        let thread_auth = expected_basic_auth.clone();

        let state = Arc::new(AtomicU8::new(FAULT_DISABLED));
        let fault_state = Arc::clone(&state);
        let ignored_probe_if_match = Arc::new(AtomicBool::new(false));
        let saw_ignored_probe = Arc::clone(&ignored_probe_if_match);
        let refuse_probe_cleanup = Arc::new(AtomicBool::new(false));
        let refuse_cleanup = Arc::clone(&refuse_probe_cleanup);
        let worker = thread::spawn(move || {
            while !thread_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
                        handle_webdav_request(
                            &mut stream,
                            &thread_auth,
                            &thread_dirs,
                            &thread_files,
                            &fault_state,
                            &saw_ignored_probe,
                            &refuse_cleanup,
                        );
                    }
                    Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::park_timeout(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            endpoint_url: format!("http://{addr}/webdav"),
            expected_basic_auth,
            files,
            state,
            ignored_probe_if_match,
            refuse_probe_cleanup,
            stop_flag,
            worker: Some(worker),
        })
    }

    pub(super) fn deny_registry_probe_cleanup(&self) {
        self.refuse_probe_cleanup.store(true, Ordering::Release);
    }

    pub(super) fn ignored_a_conditional_update_probe(&self) -> bool {
        self.ignored_probe_if_match.load(Ordering::Acquire)
    }

    pub(super) fn lose_next_node_put_receipt(&self) {
        self.state.store(DROP_NODE_PUT_REPLY, Ordering::Release);
    }

    pub(super) fn loss_was_observed(&self) -> bool {
        self.state.load(Ordering::Acquire) == FAULT_OBSERVED
    }

    pub(super) fn all_files(&self) -> Result<BTreeMap<String, Vec<u8>>, String> {
        let _ = &self.expected_basic_auth;
        self.files
            .lock()
            .map(|g| g.clone())
            .map_err(|_| "mock webdav mutex poisoned".to_owned())
    }
}

impl Drop for LoopbackWebDavServer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.worker.take() {
            h.thread().unpark();
            let _ = h.join();
        }
    }
}

fn encode_test_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let (chunks, rem) = input.as_chunks::<3>();
    for &[a, b, c] in chunks {
        let n = (u32::from(a) << 16) | (u32::from(b) << 8) | u32::from(c);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
    }
    match *rem {
        [a] => {
            let n = u32::from(a) << 16;
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push_str("==");
        }
        [a, b] => {
            let n = (u32::from(a) << 16) | (u32::from(b) << 8);
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

fn handle_webdav_request(
    stream: &mut TcpStream,
    expected_auth: &str,
    dirs: &Arc<Mutex<BTreeSet<String>>>,
    files: &Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    fault_state: &AtomicU8,
    ignored_probe_if_match: &AtomicBool,
    refuse_probe_cleanup: &AtomicBool,
) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let Ok(n) = stream.read(&mut tmp) else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let Ok(head_str) = std::str::from_utf8(&buf[..header_end]) else {
        return;
    };
    let mut lines = head_str.split("\r\n");
    let Some(req_line) = lines.next() else {
        return;
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_uri = parts.next().unwrap_or("");
    let clean_path = raw_uri
        .split('?')
        .next()
        .unwrap_or("")
        .trim_matches('/')
        .to_owned();

    let mut content_len = 0usize;
    let mut auth_val = String::new();
    let mut if_none_match = false;
    let mut if_match = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.trim().eq_ignore_ascii_case("authorization") {
                auth_val = v.trim().to_owned();
            } else if k.trim().eq_ignore_ascii_case("if-none-match") && v.trim() == "*" {
                if_none_match = true;
            } else if k.trim().eq_ignore_ascii_case("if-match") {
                if_match = true;
            }
        }
    }

    let mut body = buf[header_end + 4..].to_vec();
    if content_len > body.len() {
        let rem = content_len - body.len();
        let _ = stream.take(rem as u64).read_to_end(&mut body);
    }

    if auth_val != expected_auth {
        let _ = stream.write_all(
            b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"dav\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    }

    match method {
        "MKCOL" => {
            let Ok(mut dset) = dirs.lock() else {
                return;
            };
            if dset.insert(clean_path) {
                let _ = stream.write_all(
                    b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else {
                // RFC 4918: MKCOL on an already-existing collection returns 405 Method Not Allowed.
                let _ = stream.write_all(
                    b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
        "PUT" => {
            let Ok(mut fmap) = files.lock() else {
                return;
            };
            if if_none_match && fmap.contains_key(&clean_path) {
                let _ = stream.write_all(
                    b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            }
            if if_match && clean_path.contains("/.clipboardx-precondition-") {
                if refuse_probe_cleanup.load(Ordering::Acquire) {
                    let _ = stream.write_all(
                        b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return;
                }
                ignored_probe_if_match.store(true, Ordering::Release);
            }
            let lose_response = clean_path.contains("/nodes/")
                && fault_state
                    .compare_exchange(
                        DROP_NODE_PUT_REPLY,
                        FAIL_READBACK,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok();
            fmap.insert(clean_path, body);
            if lose_response {
                return;
            }
            let _ = stream.write_all(
                b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        "HEAD" => {
            let Ok(fmap) = files.lock() else {
                return;
            };
            if let Some(bytes) = fmap.get(&clean_path) {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
        "GET" if clean_path.contains("/redirect-reads/") => {
            let _ = stream.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/storage/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        "GET" => {
            if clean_path.contains("/nodes/")
                && fault_state
                    .compare_exchange(
                        FAIL_READBACK,
                        FAULT_OBSERVED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
            {
                let _ = stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                return;
            }
            let Ok(fmap) = files.lock() else {
                return;
            };
            if let Some(bytes) = fmap.get(&clean_path) {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(bytes);
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
        "DELETE" => {
            if clean_path.contains("/.clipboardx-precondition-")
                && refuse_probe_cleanup.load(Ordering::Acquire)
            {
                let _ = stream.write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            }
            let Ok(mut fmap) = files.lock() else {
                return;
            };
            if fmap.remove(&clean_path).is_some() {
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
        "PROPFIND" => {
            let Ok(fmap) = files.lock() else {
                return;
            };
            let prefix = format!("{clean_path}/");
            let mut xml = String::from(
                r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:">"#,
            );
            xml.push_str(&format!(
                "<d:response><d:href>/{clean_path}/</d:href><d:propstat><d:prop>                 <d:resourcetype><d:collection/></d:resourcetype></d:prop>                 <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
            ));
            for key in fmap.keys() {
                if let Some(child) = key.strip_prefix(&prefix)
                    && !child.is_empty()
                    && !child.contains('/')
                {
                    xml.push_str(&format!("<d:response><d:href>/{key}</d:href></d:response>"));
                }
            }
            xml.push_str("</d:multistatus>");
            let hdr = format!(
                "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                xml.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(xml.as_bytes());
        }
        _ => {
            let _ = stream.write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    }
}
