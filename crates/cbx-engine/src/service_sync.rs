//! Engine and actor bridge methods for client-side E2EE WebDAV synchronization and on-demand
//! LAN quick-drop ingestion (`source_app_name = Some("LAN Quick Drop")`).

use std::time::{SystemTime, UNIX_EPOCH};

use cbx_model::{CapturedClipboardEvent, ClipItemId, ClipboardPayload, ClipboardXError};
use cbx_sync::{
    E2eeSyncCoordinator, LanReceivedItem, SyncRunReport, SyncTransport, WebDavTransport,
};
use zeroize::Zeroizing;

use crate::actor::CoreEngineActor;
use crate::engine::CoreEngine;

/// Source application label assigned to mobile text and image items ingested via LAN Quick Drop.
pub const LAN_QUICK_DROP_SOURCE_APP: &str = "LAN Quick Drop";

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl CoreEngine {
    /// Verifies WebDAV reachability, Basic Auth credentials, and remote directory write access.
    pub fn test_webdav_connection(
        &self,
        endpoint_url: &str,
        username: &str,
        password: Zeroizing<String>,
        remote_dir: &str,
    ) -> Result<(), ClipboardXError> {
        let transport = WebDavTransport::new(endpoint_url, username, password, remote_dir)?;
        transport.test_connection()?;
        Ok(())
    }

    /// Executes one bidirectional E2EE synchronization cycle against an abstract [`SyncTransport`],
    /// automatically rehydrating [`crate::HotIndex`] and publishing a fresh [`crate::RenderSnapshot`]
    /// whenever `pulled_events > 0`.
    pub fn sync_with_transport(
        &mut self,
        transport: &dyn SyncTransport,
        e2ee_passphrase: &[u8],
    ) -> Result<SyncRunReport, ClipboardXError> {
        let device_name = self.config().sync_device_name.trim();
        let report = E2eeSyncCoordinator::sync_once_with_device_name(
            self.service().store(),
            transport,
            e2ee_passphrase,
            now_unix_ms(),
            (!device_name.is_empty()).then_some(device_name),
        )?;
        if report.pulled_events > 0 {
            self.reload_from_storage()?;
        }
        Ok(report)
    }

    /// Executes one bidirectional E2EE synchronization cycle over WebDAV, automatically
    /// rehydrating [`crate::HotIndex`] and waking UI subscribers when new remote events arrive.
    pub fn sync_webdav_now(
        &mut self,
        endpoint_url: &str,
        username: &str,
        password: Zeroizing<String>,
        remote_dir: &str,
        e2ee_passphrase: &[u8],
    ) -> Result<SyncRunReport, ClipboardXError> {
        let transport = WebDavTransport::new(endpoint_url, username, password, remote_dir)?;
        self.sync_with_transport(&transport, e2ee_passphrase)
    }

    /// Ingests a mobile text or PNG image delivered by [`cbx_sync::LanDropServer`] under
    /// `source_app_name = Some("LAN Quick Drop")` and publishes an updated [`crate::RenderSnapshot`].
    pub fn ingest_lan_drop_item(
        &mut self,
        item: LanReceivedItem,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        let payload = match item {
            LanReceivedItem::Text { plain } => ClipboardPayload::Text { plain },
            LanReceivedItem::Image {
                png_bytes,
                width,
                height,
            } => ClipboardPayload::Image {
                png_bytes,
                width,
                height,
            },
        };
        let event = CapturedClipboardEvent {
            payload,
            native_formats: Vec::new(),
            source_app_name: Some(LAN_QUICK_DROP_SOURCE_APP.to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: now_unix_ms(),
        };
        self.ingest_event(event)
    }
}

impl CoreEngineActor {
    /// Verifies WebDAV reachability, Basic Auth credentials, and remote directory permissions on
    /// the background engine worker thread.
    pub fn test_webdav_connection(
        &self,
        endpoint_url: String,
        username: String,
        password: Zeroizing<String>,
        remote_dir: String,
    ) -> Result<(), ClipboardXError> {
        self.exec(move |e| {
            e.test_webdav_connection(&endpoint_url, &username, password, &remote_dir)
        })
    }

    /// Runs `E2eeSyncCoordinator::sync_once` on the engine actor thread, rehydrating `HotIndex`
    /// and publishing a fresh `RenderSnapshot` whenever `pulled_events > 0`.
    pub fn sync_webdav_now(
        &self,
        endpoint_url: String,
        username: String,
        password: Zeroizing<String>,
        remote_dir: String,
        e2ee_passphrase: Zeroizing<Vec<u8>>,
    ) -> Result<SyncRunReport, ClipboardXError> {
        self.exec(move |e| {
            e.sync_webdav_now(
                &endpoint_url,
                &username,
                password,
                &remote_dir,
                &e2ee_passphrase,
            )
        })
    }

    /// Ingests a mobile text or PNG image delivered via LAN Quick Drop (`source_app_name = Some("LAN Quick Drop")`)
    /// and publishes an updated `RenderSnapshot`.
    pub fn ingest_lan_drop_item(
        &self,
        item: LanReceivedItem,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        self.exec(move |e| e.ingest_lan_drop_item(item))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::{Cursor, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use cbx_model::{AppConfig, OsKind, SecretStore, StorageError};
    use cbx_storage::{BlobStore, HistoryStore, VaultStore};
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};

    use super::*;
    use crate::{ClipboardService, VaultService};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct DummySecretStore;

    impl SecretStore for DummySecretStore {
        fn get_or_create_master_key(&self) -> Result<Zeroizing<Vec<u8>>, StorageError> {
            Ok(Zeroizing::new(vec![0x77; 32]))
        }
        fn save_vault_trusted_dek(&self, _: &[u8]) -> Result<(), StorageError> {
            Ok(())
        }
        fn load_vault_trusted_dek(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError> {
            Ok(None)
        }
        fn clear_vault_trusted_dek(&self) -> Result<(), StorageError> {
            Ok(())
        }
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> std::io::Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "cbx_eng_sync_{label}_{}_{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            fs::create_dir_all(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct MiniWebDavServer {
        endpoint_url: String,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl MiniWebDavServer {
        fn spawn() -> std::io::Result<Self> {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?;
            listener.set_nonblocking(true)?;
            let stop = Arc::new(AtomicBool::new(false));
            let stop_clone = Arc::clone(&stop);
            let files: Arc<Mutex<BTreeMap<String, Vec<u8>>>> =
                Arc::new(Mutex::new(BTreeMap::new()));

            let handle = thread::spawn(move || {
                while !stop_clone.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            serve_dav_conn(&mut stream, &files);
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::park_timeout(Duration::from_millis(15));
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

    impl Drop for MiniWebDavServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                h.thread().unpark();
                let _ = h.join();
            }
        }
    }

    fn serve_dav_conn(stream: &mut TcpStream, files: &Arc<Mutex<BTreeMap<String, Vec<u8>>>>) {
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
        let path = parts.next().unwrap_or("").trim_matches('/');

        let mut content_len = 0usize;
        let mut authed = false;
        let mut if_none_match_star = false;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                } else if k.trim().eq_ignore_ascii_case("authorization")
                    && v.trim().starts_with("Basic ")
                {
                    authed = true;
                } else if k.trim().eq_ignore_ascii_case("if-none-match") && v.trim() == "*" {
                    if_none_match_star = true;
                }
            }
        }

        let mut body = buf[header_end + 4..].to_vec();
        if content_len > body.len() {
            let rem = content_len - body.len();
            let _ = stream.take(rem as u64).read_to_end(&mut body);
        }

        if !authed {
            let _ = stream.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        }

        let Ok(mut store) = files.lock() else {
            return;
        };

        match method {
            "MKCOL" => {
                let _ = stream.write_all(
                    b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
            "PUT" => {
                if if_none_match_star && store.contains_key(path) {
                    let _ = stream.write_all(
                        b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    store.insert(path.to_owned(), body);
                    let _ = stream.write_all(
                        b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
            "HEAD" => match store.get(path) {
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
            "GET" => match store.get(path) {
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
                    r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:">"#,
                );
                for key in store.keys() {
                    if let Some(child) = key.strip_prefix(&prefix)
                        && !child.is_empty()
                        && !child.contains('/')
                    {
                        xml.push_str(&format!("<D:response><D:href>/{key}</D:href></D:response>"));
                    }
                }
                xml.push_str("</D:multistatus>");
                let hdr = format!(
                    "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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

    fn spawn_test_actor(
        dir: &TempDirGuard,
        os: OsKind,
        wakeup_counter: Arc<AtomicU64>,
    ) -> Result<CoreEngineActor, Box<dyn std::error::Error>> {
        let blobs = BlobStore::new(dir.0.join("blobs"))?;
        let store = HistoryStore::open(&dir.0.join("history.db"), Arc::new(blobs))?;
        let service = ClipboardService::new(store);
        let vault = VaultService::new(
            VaultStore::new(dir.0.join("vault.db")),
            Arc::new(DummySecretStore),
        );
        let wakeup = Arc::new(move |rev: u64| {
            wakeup_counter.store(rev, Ordering::Release);
        });
        let engine = CoreEngine::with_options(
            service,
            vault,
            AppConfig::default_for_os(os),
            64,
            Some(wakeup),
        )?;
        Ok(CoreEngineActor::spawn(engine)?)
    }

    #[test]
    fn actor_lan_drop_ingest_and_webdav_e2ee_sync_rehydrate_hot_index_and_wake_ui() -> TestResult {
        let dav = MiniWebDavServer::spawn()?;
        let dir_a = TempDirGuard::new("actor_a")?;
        let dir_b = TempDirGuard::new("actor_b")?;
        let wake_a = Arc::new(AtomicU64::new(0));
        let wake_b = Arc::new(AtomicU64::new(0));

        let actor_a = spawn_test_actor(&dir_a, OsKind::Windows, Arc::clone(&wake_a))?;
        let actor_b = spawn_test_actor(&dir_b, OsKind::MacOs, Arc::clone(&wake_b))?;

        actor_a.test_webdav_connection(
            dav.endpoint_url.clone(),
            "tester".to_owned(),
            Zeroizing::new("secret".to_owned()),
            "ClipboardX-ActorTest".to_owned(),
        )?;

        // Ingest LAN Quick Drop regular text, an ephemeral OTP (must stay local-only), and a PNG
        // image on Actor A.
        let id_txt = actor_a
            .ingest_lan_drop_item(LanReceivedItem::Text {
                plain: "mobile LAN drop project handoff notes".to_owned(),
            })?
            .ok_or("expected text item id")?;

        let _id_otp = actor_a
            .ingest_lan_drop_item(LanReceivedItem::Text {
                plain: "mobile LAN drop verification code 739104".to_owned(),
            })?
            .ok_or("expected otp item id")?;

        let mut img = RgbaImage::new(8, 8);
        img.put_pixel(2, 2, Rgba([10, 200, 120, 255]));
        let mut png_buf = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img).write_to(&mut png_buf, ImageFormat::Png)?;
        let _id_img = actor_a
            .ingest_lan_drop_item(LanReceivedItem::Image {
                png_bytes: png_buf.into_inner(),
                width: 8,
                height: 8,
            })?
            .ok_or("expected image item id")?;

        actor_a.add_item_tag(id_txt, "#mobile")?;
        let snap_a = actor_a.current_snapshot();
        assert_eq!(snap_a.total_clip_count, 3);
        assert_eq!(
            snap_a.clips[0].source_app_name.as_deref(),
            Some(LAN_QUICK_DROP_SOURCE_APP)
        );

        let rev_b_before = actor_b.current_snapshot().revision;
        let report_a = actor_a.sync_webdav_now(
            dav.endpoint_url.clone(),
            "tester".to_owned(),
            Zeroizing::new("secret".to_owned()),
            "ClipboardX-ActorTest".to_owned(),
            Zeroizing::new(b"shared-e2ee-master-pass".to_vec()),
        )?;
        // Ephemeral OTP stays local-only; only the regular note and PNG image are uploaded.
        assert_eq!(report_a.pushed_events, 2);
        assert_eq!(report_a.pushed_blobs, 1);

        let report_b = actor_b.sync_webdav_now(
            dav.endpoint_url.clone(),
            "tester".to_owned(),
            Zeroizing::new("secret".to_owned()),
            "ClipboardX-ActorTest".to_owned(),
            Zeroizing::new(b"shared-e2ee-master-pass".to_vec()),
        )?;
        assert_eq!(report_b.pulled_events, 2);
        assert_eq!(report_b.pulled_blobs, 1);

        let snap_b = actor_b.current_snapshot();
        assert!(snap_b.revision > rev_b_before);
        assert_eq!(wake_b.load(Ordering::Acquire), snap_b.revision);
        assert_eq!(snap_b.total_clip_count, 2);
        assert_eq!(snap_b.all_tags.len(), 1);
        assert_eq!(snap_b.all_tags[0].name, "mobile");

        actor_a.shutdown();
        actor_b.shutdown();
        Ok(())
    }
}
