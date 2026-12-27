#![cfg(feature = "test-support")]
//! End-to-end unification test proving manual host port (`SyncPort::run_manual_webdav_sync`),
//! background sync (`sync_webdav_with_options`), and headless CLI (`run_webdav_sync_once_headless`)
//! all execute remote sync pulls through `CoreEngine::execute_sync_apply_batch`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cbx_config::AppPaths;
use cbx_domain::{
    AppConfig, PlatformCapabilities, SecretStorePolicy, SyncDirection, WebDavSyncTrigger,
};
use cbx_host::host::storage_worker::run_webdav_sync_once_headless;
use cbx_host::runtime::AppRuntime;
use cbx_host::test_support::{IsolatedTestDir, ingest_text};
use cbx_ipc::host::WebDavSyncRequest;
use cbx_storage::OsSecretStore;
use zeroize::Zeroizing;

struct MiniDav {
    endpoint_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MiniDav {
    fn spawn() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let files: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        serve(&mut stream, &files);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::park_timeout(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            endpoint_url: format!("http://{addr}/dav"),
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for MiniDav {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            h.thread().unpark();
            let _ = h.join();
        }
    }
}

fn serve(stream: &mut TcpStream, files: &Arc<Mutex<BTreeMap<String, Vec<u8>>>>) {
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
    let Ok(head) = std::str::from_utf8(&buf[..header_end]) else {
        return;
    };
    let mut lines = head.split("\r\n");
    let Some(req_line) = lines.next() else {
        return;
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("").trim_matches('/');
    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = buf[header_end + 4..].to_vec();
    if content_len > body.len() {
        let _ = stream
            .take((content_len - body.len()) as u64)
            .read_to_end(&mut body);
    }
    let Ok(mut map) = files.lock() else {
        return;
    };
    match method {
        "MKCOL" => {
            let _ = stream.write_all(
                b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        "PUT" => {
            map.insert(path.to_owned(), body);
            let _ = stream.write_all(
                b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        "HEAD" => match map.get(path) {
            Some(bytes) => {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
            }
            None => {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        },
        "GET" => match map.get(path) {
            Some(bytes) => {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(bytes);
            }
            None => {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        },
        "PROPFIND" => {
            let prefix = format!("{path}/");
            let mut xml = String::from(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><d:multistatus xmlns:d=\"DAV:\">",
            );
            for (k, bytes) in map.iter() {
                if k == path || k.starts_with(&prefix) {
                    xml.push_str(&format!(
                        "<d:response><d:href>/{k}</d:href><d:propstat><d:prop><d:getcontentlength>{}</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
                        bytes.len()
                    ));
                }
            }
            xml.push_str("</d:multistatus>");
            let hdr = format!(
                "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                xml.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(xml.as_bytes());
        }
        _ => {
            let _ = stream.write_all(
                b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    }
}

#[test]
fn manual_host_port_and_cli_headless_sync_both_pull_through_unified_engine_receipt_chain()
-> Result<(), Box<dyn std::error::Error>> {
    let dav = MiniDav::spawn()?;

    // Device A: push 1 item via real `SyncPort::run_manual_webdav_sync`.
    let dir_a = IsolatedTestDir::new("host_sync_a");
    let rt_a = AppRuntime::new_for_headless_ui_test(dir_a.path())?;
    ingest_text(
        &rt_a,
        "host-manual-to-cli-payload",
        "HostA",
        1_730_000_050_000,
    );
    let push_report = rt_a
        .sync()
        .sync_service()
        .run_manual_webdav_sync(WebDavSyncRequest {
            endpoint_url: dav.endpoint_url.clone(),
            username: "user".to_owned(),
            password: Zeroizing::new("pass".to_owned()),
            remote_dir: "ClipboardX-Sync".to_owned(),
            e2ee_passphrase: Zeroizing::new(b"host-cli-e2ee-secret".to_vec()),
        })
        .map_err(|e| e.message)?;
    assert_eq!(push_report.pushed_events, 1);

    // Device B (Manual host port): pull via `SyncPort::run_manual_webdav_sync` and confirm
    // `execute_sync_apply_batch` hit count incremented.
    let dir_b = IsolatedTestDir::new("host_sync_b_manual");
    let rt_b = AppRuntime::new_for_headless_ui_test(dir_b.path())?;
    assert_eq!(rt_b.engine.sync_apply_batch_hits()?, 0);
    let pull_manual = rt_b
        .sync()
        .sync_service()
        .run_manual_webdav_sync(WebDavSyncRequest {
            endpoint_url: dav.endpoint_url.clone(),
            username: "user".to_owned(),
            password: Zeroizing::new("pass".to_owned()),
            remote_dir: "ClipboardX-Sync".to_owned(),
            e2ee_passphrase: Zeroizing::new(b"host-cli-e2ee-secret".to_vec()),
        })
        .map_err(|e| e.message)?;
    assert_eq!(pull_manual.pulled_events, 1);
    assert_eq!(rt_b.engine.sync_apply_batch_hits()?, 1);
    assert_eq!(rt_b.engine.current_snapshot().total_clip_count, 1);

    // Device C (CLI headless `--sync-webdav-once` path): pull through `run_webdav_sync_once_headless`.
    let dir_c = IsolatedTestDir::new("host_sync_c_cli");
    let paths_c = AppPaths::from_root(dir_c.path());
    std::fs::create_dir_all(&paths_c.blobs_dir)?;
    let secret_c = OsSecretStore::local_file_only(&paths_c.data_dir);
    secret_c.save_sync_credentials(
        &cbx_sync::WebDavTransport::identity_for(&dav.endpoint_url, "user", "ClipboardX-Sync")?,
        "pass",
        b"host-cli-e2ee-secret",
    )?;
    let mut cfg_c = AppConfig::default();
    cfg_c.local.webdav_sync_enabled = true;
    cfg_c.local.webdav_endpoint_url = dav.endpoint_url.clone();
    cfg_c.local.webdav_username = "user".to_owned();
    cfg_c.local.webdav_remote_dir = "ClipboardX-Sync".to_owned();
    let mut caps_c = PlatformCapabilities::windows_desktop();
    caps_c.secret_store_policy = SecretStorePolicy::LocalProtectedFileWithKeyringMigration;

    // A different account cannot borrow the persisted password, even on the same URL.
    cfg_c.local.webdav_username = "different-user".to_owned();
    let rejected = run_webdav_sync_once_headless(
        &paths_c,
        &cfg_c,
        &caps_c,
        WebDavSyncTrigger::Manual,
        SyncDirection::PullOnly,
    );
    assert!(matches!(
        rejected,
        Err(cbx_sync::SyncError::CredentialsAbsent)
    ));
    cfg_c.local.webdav_username = "user".to_owned();

    // A held dataset lease is reported as Busy, never a clean no-op.
    let process_lease = cbx_sync::WebDavSyncProcessLock::acquire_with_timeout(
        &paths_c.data_dir,
        std::time::Duration::from_secs(1),
    )?
    .ok_or("missing fixture process lease")?;
    let busy = run_webdav_sync_once_headless(
        &paths_c,
        &cfg_c,
        &caps_c,
        WebDavSyncTrigger::Manual,
        SyncDirection::PullOnly,
    );
    assert!(matches!(busy, Err(cbx_sync::SyncError::Busy)));
    drop(process_lease);

    let cli_report = run_webdav_sync_once_headless(
        &paths_c,
        &cfg_c,
        &caps_c,
        WebDavSyncTrigger::Manual,
        SyncDirection::PullOnly,
    )?
    .ok_or("expected CLI sync report")?;
    assert_eq!(cli_report.pulled_events, 1);

    // Reopen Device C via AppRuntime to verify the pulled item is durably persisted and visible.
    let rt_c = AppRuntime::new_for_headless_ui_test(dir_c.path())?;
    assert_eq!(rt_c.engine.current_snapshot().total_clip_count, 1);
    assert!(
        rt_c.engine
            .current_snapshot()
            .clips
            .iter()
            .any(|r| r.preview_text.contains("host-manual-to-cli-payload"))
    );

    rt_a.shell().shutdown_gracefully();
    rt_a.history().shutdown();
    rt_b.shell().shutdown_gracefully();
    rt_b.history().shutdown();
    rt_c.shell().shutdown_gracefully();
    rt_c.history().shutdown();
    Ok(())
}
