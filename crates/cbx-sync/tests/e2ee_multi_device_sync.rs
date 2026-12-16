//! Comprehensive multi-device E2EE synchronization integration suite covering:
//! - Windows Device A <-> macOS Device B roundtrips over both [`InMemorySyncTransport`] and a
//!   real loopback `127.0.0.1:0` HTTP WebDAV server ([`WebDavTransport`])
//! - RichText (`plain` + `html` + `rtf`), PNG image CAS blobs, `#tags`, groups, and aliases
//! - Strict 100% zero-plaintext verification across all remote storage bytes
//! - Physical stripping and isolation of OS-specific `NativeRaw` streams, hotkeys, and window coordinates
//! - Concurrent dual-device edits converging deterministically via `HLC` Last-Write-Wins
//! - Tombstone anti-resurrection invariants and idempotent zero-echo repeat sync runs

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cbx_model::{
    AppConfig, BlobStorePort, CANONICAL_MIME_IMAGE_PNG, CANONICAL_MIME_TEXT_HTML,
    CANONICAL_MIME_TEXT_PLAIN, CANONICAL_MIME_TEXT_RTF, ClipKind, ClipboardPayload, FilterTab,
    OsKind, SmartSubtype,
};
use cbx_storage::{BlobStore, HistoryStore, NewClipRecord, NewFormatRecord, sha256_hex};
use cbx_sync::{
    E2EE_ENVELOPE_MAGIC, E2eeSyncCoordinator, InMemorySyncTransport, SyncError, SyncRunReport,
    SyncTransport, WebDavTransport,
};
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use serde_json::json;
use zeroize::Zeroizing;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "cbx_sync_it_{label}_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn open_device_store(dir: &TempDirGuard) -> Result<HistoryStore, Box<dyn std::error::Error>> {
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    Ok(HistoryStore::open(&dir.path().join("history.db"), blobs)?)
}

/// RFC 4918-compliant local loopback HTTP WebDAV server supporting Basic Auth, `MKCOL`
/// (returning `201 Created` on first creation and `405 Method Not Allowed` on existing collections),
/// `PUT`, `GET`, and `PROPFIND Depth: 1` (`207 Multi-Status`).
struct LoopbackWebDavServer {
    endpoint_url: String,
    expected_basic_auth: String,
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl LoopbackWebDavServer {
    fn start(username: &str, password: &str) -> std::io::Result<Self> {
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
            stop_flag,
            worker: Some(worker),
        })
    }

    fn all_files(&self) -> Result<BTreeMap<String, Vec<u8>>, String> {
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
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.trim().eq_ignore_ascii_case("authorization") {
                auth_val = v.trim().to_owned();
            } else if k.trim().eq_ignore_ascii_case("if-none-match") && v.trim() == "*" {
                if_none_match = true;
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
            fmap.insert(clean_path, body);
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
        "GET" => {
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
        "PROPFIND" => {
            let Ok(fmap) = files.lock() else {
                return;
            };
            let prefix = format!("{clean_path}/");
            let mut xml = String::from(
                r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:">"#,
            );
            xml.push_str(&format!(
                "<d:response><d:href>/{clean_path}/</d:href></d:response>"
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

fn generate_test_png(width: u32, height: u32) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut img = RgbaImage::new(width, height);
    for y in 0..height {
        for x in 0..width {
            img.put_pixel(
                x,
                y,
                Rgba([
                    ((x * 19 + y * 7) & 0xFF) as u8,
                    ((x * 5 + y * 23) & 0xFF) as u8,
                    ((x ^ y) & 0xFF) as u8,
                    255,
                ]),
            );
        }
    }
    let mut cursor = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(img).write_to(&mut cursor, ImageFormat::Png)?;
    Ok(cursor.into_inner())
}

fn verify_full_dual_device_scenario(
    transport_a: &dyn SyncTransport,
    transport_b: &dyn SyncTransport,
    inspect_remote_files: impl FnOnce() -> Result<BTreeMap<String, Vec<u8>>, Box<dyn std::error::Error>>,
) -> TestResult {
    let dir_win_a = TempDirGuard::new("win_device_a")?;
    let dir_mac_b = TempDirGuard::new("mac_device_b")?;
    let store_a = open_device_store(&dir_win_a)?;
    let store_b = open_device_store(&dir_mac_b)?;

    // Device A (Windows) and Device B (macOS) maintain distinct local AppConfig hotkeys & window coords.
    let mut cfg_win_a = AppConfig::default_for_os(OsKind::Windows);
    cfg_win_a.remembered_window_origin = Some((180, 420));
    let mut cfg_mac_b = AppConfig::default_for_os(OsKind::MacOs);
    cfg_mac_b.remembered_window_origin = Some((1240, 88));
    assert_eq!(cfg_win_a.toggle_hotkey, "Alt+V");
    assert_eq!(cfg_mac_b.toggle_hotkey, "Cmd+Shift+V");

    let e2ee_pass = b"zero-trust-multi-device-passphrase-2026";

    // 1. Device A creates a RichText clip with HTML + RTF + Windows NativeRaw format + #tags + group.
    let rich_plain = "SECRET_SYNC_RICHTEXT_MARKER_9981";
    let rich_html = "<div class=\"rich\"><b>SECRET_SYNC_RICHTEXT_MARKER_9981</b></div>";
    let rich_rtf = r"{\rtf1\ansi\b SECRET_SYNC_RICHTEXT_MARKER_9981\b0}";
    let rich_inline_json =
        json!({ "plain": rich_plain, "html": rich_html, "rtf": rich_rtf }).to_string();

    let rich_rec = NewClipRecord {
        content_hash: sha256_hex(rich_inline_json.as_bytes()),
        kind: ClipKind::RichText,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: rich_plain.to_owned(),
        search_text: rich_plain.to_owned(),
        pinyin_index: String::new(),
        payload_inline: Some(rich_inline_json),
        blob_ref: None,
        thumb_ref: None,
        meta_json: json!({
            "chars": rich_plain.len(),
            "has_html": true,
            "has_rtf": true,
            "window_origin": cfg_win_a.remembered_window_origin,
            "toggle_hotkey": cfg_win_a.toggle_hotkey,
        })
        .to_string(),
        source_app_name: Some("Spreadsheet".to_owned()),
        source_app_id: None,
        byte_size: rich_plain.len() as u64,
        timestamp_ms: 10_000,
        formats: vec![
            NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_PLAIN,
                rich_plain.as_bytes().to_vec(),
            ),
            NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_HTML,
                rich_html.as_bytes().to_vec(),
            ),
            NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_RTF,
                rich_rtf.as_bytes().to_vec(),
            ),
            NewFormatRecord::native_inline(
                OsKind::Windows,
                "WINDOWS_PRIVATE_BIFF12_STREAM",
                b"WIN_NATIVE_RAW_BYTES_DO_NOT_SYNC".to_vec(),
            ),
        ],
    };
    let id_rich_a = store_a.upsert_item(&rich_rec)?;
    let grp_a = store_a.create_group("CrossDeviceProject", 10_010)?;
    store_a.assign_group(id_rich_a, Some(grp_a))?;
    store_a.set_item_tags(
        id_rich_a,
        &["#confidential".to_owned(), "#richtext".to_owned()],
        10_020,
    )?;
    store_a.update_alias(id_rich_a, "Q4 Architecture Notes")?;

    // 2. Device A creates a 28x20 PNG Image clip stored in CAS BlobStore + #screenshot tag.
    let png_bytes = generate_test_png(28, 20)?;
    let (img_blob_hash, stored_img_size, _) = store_a.blobs().put_optimized_image(&png_bytes)?;
    let thumb_hash = store_a.blobs().put_image_thumbnail(&png_bytes)?;
    let img_rec = NewClipRecord {
        content_hash: sha256_hex(&png_bytes),
        kind: ClipKind::Image,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: "Image 28x20".to_owned(),
        search_text: "image 28x20".to_owned(),
        pinyin_index: String::new(),
        payload_inline: None,
        blob_ref: Some(img_blob_hash.clone()),
        thumb_ref: Some(thumb_hash),
        meta_json: json!({ "width": 28, "height": 20, "format": "PNG" }).to_string(),
        source_app_name: Some("SnippingTool".to_owned()),
        source_app_id: None,
        byte_size: stored_img_size,
        timestamp_ms: 11_000,
        formats: vec![NewFormatRecord::canonical_blob(
            CANONICAL_MIME_IMAGE_PNG,
            img_blob_hash,
            stored_img_size,
        )],
    };
    let id_img_a = store_a.upsert_item(&img_rec)?;
    store_a.set_item_tags(id_img_a, &["#screenshot".to_owned()], 11_050)?;

    // 3. Push from Device A (2 clips + 1 causal group-create event).
    let push_report = E2eeSyncCoordinator::sync_once(&store_a, transport_a, e2ee_pass, 12_000)?;
    assert_eq!(push_report.pushed_events, 3);
    assert_eq!(push_report.pushed_blobs, 1);
    assert_eq!(push_report.pulled_events, 0);

    // 4. Audit 100% of raw bytes stored on the remote server: ZERO plaintext substrings!
    let remote_files = inspect_remote_files()?;
    assert!(remote_files.len() >= 5);
    let forbidden_plaintexts: &[&[u8]] = &[
        b"SECRET_SYNC_RICHTEXT_MARKER_9981",
        b"<div class=\"rich\">",
        b"CrossDeviceProject",
        b"Q4 Architecture Notes",
        b"confidential",
        b"screenshot",
        b"WINDOWS_PRIVATE_BIFF12_STREAM",
        b"WIN_NATIVE_RAW_BYTES_DO_NOT_SYNC",
        b"Alt+V",
        b"\x89PNG\r\n\x1A\n",
    ];
    for (rel_path, raw_bytes) in &remote_files {
        if !rel_path.ends_with("repo_meta.json") {
            assert!(
                raw_bytes.starts_with(E2EE_ENVELOPE_MAGIC),
                "remote object {rel_path} must be sealed with CBXSYNC1 envelope"
            );
        }
        for needle in forbidden_plaintexts {
            assert!(
                !raw_bytes.windows(needle.len()).any(|w| w == *needle),
                "remote object {rel_path} leaked plaintext bytes {:?}",
                String::from_utf8_lossy(needle)
            );
        }
    }

    // Wrong passphrase on Device B MUST fail key_check.cxs before writing anything.
    let wrong_pass_res =
        E2eeSyncCoordinator::sync_once(&store_b, transport_b, b"wrong-passphrase-attempt", 12_500);
    assert!(matches!(
        wrong_pass_res,
        Err(SyncError::InvalidPassphrase(_))
    ));
    assert_eq!(store_b.total_count()?, 0);

    // 5. Pull on macOS Device B with authentic passphrase.
    let pull_report = E2eeSyncCoordinator::sync_once(&store_b, transport_b, e2ee_pass, 13_000)?;
    assert_eq!(pull_report.pulled_events, 3);
    assert_eq!(pull_report.pulled_blobs, 1);
    assert_eq!(pull_report.pushed_events, 0);

    // Device B must emit ZERO echo oplogs when applying remote events!
    assert!(store_b.list_sync_oplog_since(0, 50)?.is_empty());

    // Repeat sync on both devices is 100% idempotent (`0` pushed, `0` pulled).
    assert_eq!(
        E2eeSyncCoordinator::sync_once(&store_b, transport_b, e2ee_pass, 13_100)?,
        SyncRunReport::default()
    );
    assert_eq!(
        E2eeSyncCoordinator::sync_once(&store_a, transport_a, e2ee_pass, 13_200)?,
        SyncRunReport::default()
    );

    // 6. Verify RichText, PNG Image pixels, tags, group, and zero Windows NativeRaw/hotkey leak on Device B.
    let summaries_b = store_b.query_summary_rows_only(FilterTab::All, None, false, 10)?;
    assert_eq!(summaries_b.len(), 2);

    let img_sum_b = summaries_b
        .iter()
        .find(|s| s.kind == ClipKind::Image)
        .ok_or("missing synced image on B")?;
    assert_eq!(img_sum_b.tags, vec!["screenshot".to_owned()]);
    assert!(img_sum_b.thumb_ref.is_some(), "thumbnail must hydrate on B");
    let img_batch_b = store_b.load_write_batch(img_sum_b.id, false, Some(OsKind::MacOs))?;
    match img_batch_b.primary {
        ClipboardPayload::Image {
            png_bytes: synced_png,
            width,
            height,
        } => {
            assert_eq!((width, height), (28, 20));
            assert_eq!(synced_png, png_bytes);
        }
        other => return Err(format!("expected synced Image payload, got {other:?}").into()),
    }

    let rich_sum_b = summaries_b
        .iter()
        .find(|s| s.kind == ClipKind::RichText)
        .ok_or("missing synced rich text on B")?;
    assert_eq!(rich_sum_b.alias, "Q4 Architecture Notes");
    assert_eq!(
        rich_sum_b.tags,
        vec!["confidential".to_owned(), "richtext".to_owned()]
    );
    assert!(
        !rich_sum_b.has_native_formats,
        "Windows NativeRaw format must never leak to macOS Device B"
    );
    assert!(!rich_sum_b.meta_json.contains("window_origin"));
    assert!(!rich_sum_b.meta_json.contains("toggle_hotkey"));
    assert_eq!(cfg_mac_b.toggle_hotkey, "Cmd+Shift+V");
    assert_eq!(cfg_mac_b.remembered_window_origin, Some((1240, 88)));

    let rich_batch_b = store_b.load_write_batch(rich_sum_b.id, false, Some(OsKind::Windows))?;
    assert!(rich_batch_b.native_formats.is_empty());
    match rich_batch_b.primary {
        ClipboardPayload::RichText { plain, html, rtf } => {
            assert_eq!(plain, rich_plain);
            assert_eq!(html.as_deref(), Some(rich_html));
            assert_eq!(rtf.as_deref(), Some(rich_rtf));
        }
        other => return Err(format!("expected synced RichText payload, got {other:?}").into()),
    }

    // 7. Concurrent edits on the same `sync_uuid`: Device B's higher HLC timestamp MUST win deterministically.
    store_a.set_derived_text(id_rich_a, Some("older derived from A"), 20_000)?;
    store_a.set_item_tags(id_rich_a, &["#from_a".to_owned()], 20_010)?;

    // Advance Device B's HLC clock to a strictly newer wall timestamp (`30_000`) and edit concurrently.
    store_b.set_derived_text(rich_sum_b.id, Some("newer winning derived from B"), 30_000)?;
    store_b.set_item_tags(
        rich_sum_b.id,
        &["#winner_b".to_owned(), "#converged".to_owned()],
        30_050,
    )?;

    // A pushes first, then B syncs (pushes newer + pulls older which loses LWW), then A syncs (pulls B's winner).
    let _ = E2eeSyncCoordinator::sync_once(&store_a, transport_a, e2ee_pass, 20_100)?;
    let _ = E2eeSyncCoordinator::sync_once(&store_b, transport_b, e2ee_pass, 30_100)?;
    let _ = E2eeSyncCoordinator::sync_once(&store_a, transport_a, e2ee_pass, 30_200)?;

    let item_a_after = store_a.get_item(id_rich_a)?;
    let item_b_after = store_b.get_item(rich_sum_b.id)?;
    assert_eq!(
        item_a_after.summary.derived_text.as_deref(),
        Some("newer winning derived from B")
    );
    assert_eq!(
        item_b_after.summary.derived_text.as_deref(),
        Some("newer winning derived from B")
    );
    assert_eq!(
        item_a_after.summary.tags,
        vec!["converged".to_owned(), "winner_b".to_owned()]
    );
    assert_eq!(item_a_after.summary.tags, item_b_after.summary.tags);

    // 8. Tombstone anti-resurrection: Device B deletes the image; stale offline edits on A cannot resurrect it.
    store_a.set_item_tags(id_img_a, &["#stale_offline_edit".to_owned()], 35_000)?;
    // Force a later HLC timestamp for Device B's deletion via advancing local HLC at `50_000`.
    let _ = store_b.hlc_clock().tick_local(50_000);
    store_b.delete_item(img_sum_b.id)?;

    // B pushes the tombstone (`HLC >= 50_000`), A syncs (pushes stale `35_000` edit + pulls `50_000` tombstone),
    // B syncs (pulls A's stale `35_000` edit and rejects resurrection!).
    let _ = E2eeSyncCoordinator::sync_once(&store_b, transport_b, e2ee_pass, 50_100)?;
    let _ = E2eeSyncCoordinator::sync_once(&store_a, transport_a, e2ee_pass, 50_200)?;
    let b_after_stale = E2eeSyncCoordinator::sync_once(&store_b, transport_b, e2ee_pass, 50_300)?;
    assert_eq!(
        b_after_stale.pulled_events, 0,
        "tombstone must never resurrect from an older HLC event"
    );

    assert_eq!(store_a.total_count()?, 1);
    assert_eq!(store_b.total_count()?, 1);
    assert!(store_a.get_item(id_img_a).is_err());
    assert!(store_b.get_item(img_sum_b.id).is_err());

    Ok(())
}

#[test]
fn in_memory_multi_device_e2ee_sync_preserves_rich_media_lww_tombstones_and_os_isolation()
-> TestResult {
    let mem_transport = InMemorySyncTransport::new();
    let inspector = mem_transport.clone();
    verify_full_dual_device_scenario(&mem_transport, &mem_transport, move || {
        Ok(inspector.all_files()?)
    })
}

#[test]
fn real_loopback_http_webdav_multi_device_e2ee_sync_and_auth_verification() -> TestResult {
    let server = LoopbackWebDavServer::start("cbx_user", "s3cr3t-dav-token")?;

    // Bad Basic Auth credentials MUST fail with `SyncError::Unauthorized`.
    let bad_client = WebDavTransport::new(
        &server.endpoint_url,
        "cbx_user",
        Zeroizing::new("wrong-password".to_owned()),
        "ClipboardX-E2EE",
    )?;
    let bad_res = bad_client.test_connection();
    assert!(
        matches!(bad_res, Err(SyncError::Unauthorized(_))),
        "expected Unauthorized, got {bad_res:?}"
    );

    let client_a = WebDavTransport::new(
        &server.endpoint_url,
        "cbx_user",
        Zeroizing::new("s3cr3t-dav-token".to_owned()),
        "ClipboardX-E2EE",
    )?;
    let client_b = WebDavTransport::new(
        &server.endpoint_url,
        "cbx_user",
        Zeroizing::new("s3cr3t-dav-token".to_owned()),
        "ClipboardX-E2EE",
    )?;
    client_a.test_connection()?;

    verify_full_dual_device_scenario(&client_a, &client_b, || {
        server
            .all_files()
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })
    })
}

#[test]
fn counterexample_push_dedup_checks_remote_blob_via_exists_without_downloading() -> TestResult {
    let transport = InMemorySyncTransport::new();
    let dir_a = TempDirGuard::new("head_dedup_a")?;
    let dir_b = TempDirGuard::new("head_dedup_b")?;
    let store_a = open_device_store(&dir_a)?;
    let store_b = open_device_store(&dir_b)?;
    let pass = b"head-dedup-passphrase";

    let png_bytes = generate_test_png(32, 32)?;
    let (blob_hash, blob_size, _) = store_a.blobs().put_optimized_image(&png_bytes)?;
    let thumb_hash = store_a.blobs().put_image_thumbnail(&png_bytes)?;
    let make_img_rec = |ts: i64, alias_tag: &str| NewClipRecord {
        content_hash: sha256_hex(alias_tag.as_bytes()),
        kind: ClipKind::Image,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: "Image 32x32".to_owned(),
        search_text: "image 32x32".to_owned(),
        pinyin_index: String::new(),
        payload_inline: None,
        blob_ref: Some(blob_hash.clone()),
        thumb_ref: Some(thumb_hash.clone()),
        meta_json: json!({ "width": 32, "height": 32, "format": "PNG" }).to_string(),
        source_app_name: None,
        source_app_id: None,
        byte_size: blob_size,
        timestamp_ms: ts,
        formats: vec![NewFormatRecord::canonical_blob(
            CANONICAL_MIME_IMAGE_PNG,
            blob_hash.clone(),
            blob_size,
        )],
    };

    store_a.upsert_item(&make_img_rec(1_000, "img-a"))?;
    let r1 = E2eeSyncCoordinator::sync_once(&store_a, &transport, pass, 1_100)?;
    assert_eq!(r1.pushed_blobs, 1);

    // Device B inserts the identical CAS blob locally and pushes: existence check MUST use
    // zero-body `exists` and skip re-uploading or downloading the existing blob.
    let _ = store_b.blobs().put_optimized_image(&png_bytes)?;
    store_b.upsert_item(&make_img_rec(2_000, "img-b"))?;
    transport.reset_call_counts();
    let r2 = E2eeSyncCoordinator::sync_once(&store_b, &transport, pass, 2_100)?;
    assert_eq!(r2.pushed_blobs, 0);
    assert!(
        transport.exists_call_count() >= 1,
        "blob existence check must use lightweight `exists`"
    );
    Ok(())
}

#[test]
fn counterexample_concurrent_repo_bootstrap_converges_on_first_writer_salt() -> TestResult {
    struct RacingBootstrapTransport {
        inner: InMemorySyncTransport,
        raced_once: std::sync::atomic::AtomicBool,
        winner_meta: Vec<u8>,
        winner_key_check: Vec<u8>,
    }

    impl SyncTransport for RacingBootstrapTransport {
        fn ensure_dir(&self, rel_dir: &str) -> Result<(), SyncError> {
            self.inner.ensure_dir(rel_dir)
        }

        fn exists(&self, rel_path: &str) -> Result<bool, SyncError> {
            self.inner.exists(rel_path)
        }

        fn get_optional(&self, rel_path: &str) -> Result<Option<Vec<u8>>, SyncError> {
            // Simulate Device B seeing an empty repo right before Device A finishes writing.
            if rel_path == "repo_meta.json"
                && !self
                    .raced_once
                    .swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                return Ok(None);
            }
            self.inner.get_optional(rel_path)
        }

        fn put_bytes(&self, rel_path: &str, bytes: &[u8]) -> Result<(), SyncError> {
            self.inner.put_bytes(rel_path, bytes)
        }

        fn put_bytes_if_absent(&self, rel_path: &str, bytes: &[u8]) -> Result<bool, SyncError> {
            if rel_path == "repo_meta.json" {
                // Device A wins the race right before Device B's conditional PUT lands.
                self.inner.put_bytes("repo_meta.json", &self.winner_meta)?;
                self.inner
                    .put_bytes("key_check.cxs", &self.winner_key_check)?;
                return self.inner.put_bytes_if_absent(rel_path, bytes);
            }
            self.inner.put_bytes_if_absent(rel_path, bytes)
        }

        fn list_dir_files(&self, rel_dir: &str) -> Result<Vec<String>, SyncError> {
            self.inner.list_dir_files(rel_dir)
        }
    }

    let pass = b"concurrent-init-passphrase";
    let dir_a = TempDirGuard::new("race_a")?;
    let dir_b = TempDirGuard::new("race_b")?;
    let store_a = open_device_store(&dir_a)?;
    let store_b = open_device_store(&dir_b)?;

    // Let Device A initialize a reference repo to capture its authoritative salt & verifier.
    let seed_transport = InMemorySyncTransport::new();
    let _ = E2eeSyncCoordinator::sync_once(&store_a, &seed_transport, pass, 1_000)?;
    let winner_meta = seed_transport
        .raw_file("repo_meta.json")?
        .ok_or("missing winner repo_meta.json")?;
    let winner_key_check = seed_transport
        .raw_file("key_check.cxs")?
        .ok_or("missing winner key_check.cxs")?;

    let racing = RacingBootstrapTransport {
        inner: InMemorySyncTransport::new(),
        raced_once: std::sync::atomic::AtomicBool::new(false),
        winner_meta: winner_meta.clone(),
        winner_key_check,
    };

    // Device B loses the conditional PUT race (412), re-reads winner's salt, and converges cleanly!
    let _ = E2eeSyncCoordinator::sync_once(&store_b, &racing, pass, 2_000)?;
    assert_eq!(
        racing.inner.raw_file("repo_meta.json")?,
        Some(winner_meta),
        "loser must preserve first writer's repo_meta.json salt verbatim"
    );
    Ok(())
}

fn make_plain_text_record(text: &str, ts_ms: i64) -> NewClipRecord {
    NewClipRecord {
        content_hash: sha256_hex(text.as_bytes()),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: text.to_owned(),
        search_text: text.to_owned(),
        pinyin_index: String::new(),
        payload_inline: Some(text.to_owned()),
        blob_ref: None,
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: Some("Editor".to_owned()),
        source_app_id: None,
        byte_size: text.len() as u64,
        timestamp_ms: ts_ms,
        formats: vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            text.as_bytes().to_vec(),
        )],
    }
}

#[test]
fn counterexample_same_hash_offline_duplicate_merge_tombstones_retired_uuid_for_third_peer()
-> TestResult {
    let dir_a = TempDirGuard::new("dup_a")?;
    let dir_b = TempDirGuard::new("dup_b")?;
    let dir_c = TempDirGuard::new("dup_c")?;
    let store_a = open_device_store(&dir_a)?;
    let store_b = open_device_store(&dir_b)?;
    let store_c = open_device_store(&dir_c)?;
    let transport = InMemorySyncTransport::new();
    let pass = b"same-hash-tombstone-passphrase";

    // Both A and B copy the identical sensitive secret while offline, minting distinct sync_uuids.
    let secret = "sk-live-offline-duplicate-99887766";
    let _id_a = store_a.upsert_item(&make_plain_text_record(secret, 10_000))?;
    let id_b = store_b.upsert_item(&make_plain_text_record(secret, 20_000))?;

    // A pushes uuid_A, B pushes uuid_B, then A pulls uuid_B and adopts it by hash match.
    E2eeSyncCoordinator::sync_once(&store_a, &transport, pass, 21_000)?;
    E2eeSyncCoordinator::sync_once(&store_b, &transport, pass, 22_000)?;
    E2eeSyncCoordinator::sync_once(&store_a, &transport, pass, 23_000)?;

    // B deletes the secret and pushes Tombstone(uuid_B); A syncs and pushes Tombstone(uuid_A).
    store_b.delete_item(id_b)?;
    E2eeSyncCoordinator::sync_once(&store_b, &transport, pass, 30_000)?;
    E2eeSyncCoordinator::sync_once(&store_a, &transport, pass, 31_000)?;
    assert_eq!(store_a.total_count()?, 0);
    assert_eq!(store_b.total_count()?, 0);

    // A brand-new third device C syncing all historical batches must NEVER resurrect the secret
    // through the retired uuid_A!
    E2eeSyncCoordinator::sync_once(&store_c, &transport, pass, 32_000)?;
    assert_eq!(
        store_c.total_count()?,
        0,
        "third device must not resurrect deleted item through retired duplicate sync_uuid"
    );
    Ok(())
}

#[test]
fn counterexample_group_crud_create_rename_delete_converges_without_zombie_groups() -> TestResult {
    let dir_a = TempDirGuard::new("grp_a")?;
    let dir_b = TempDirGuard::new("grp_b")?;
    let store_a = open_device_store(&dir_a)?;
    let store_b = open_device_store(&dir_b)?;
    let transport = InMemorySyncTransport::new();
    let pass = b"group-crud-sync-passphrase";

    // 1. Empty group creation and rename sync cleanly without members.
    let empty_id = store_a.create_group("EmptyDrafts", 1_000)?;
    E2eeSyncCoordinator::sync_once(&store_a, &transport, pass, 1_100)?;
    E2eeSyncCoordinator::sync_once(&store_b, &transport, pass, 1_200)?;
    let names_b1: Vec<String> = store_b.list_groups()?.into_iter().map(|g| g.name).collect();
    assert_eq!(names_b1, vec!["EmptyDrafts".to_owned()]);

    store_a.rename_group(empty_id, "EmptyArchive")?;
    E2eeSyncCoordinator::sync_once(&store_a, &transport, pass, 2_100)?;
    E2eeSyncCoordinator::sync_once(&store_b, &transport, pass, 2_200)?;
    let names_b2: Vec<String> = store_b.list_groups()?.into_iter().map(|g| g.name).collect();
    assert_eq!(
        names_b2,
        vec!["EmptyArchive".to_owned()],
        "renamed empty group must not leave zombie old name on peer"
    );

    // 2. Populated group rename and delete migrate members and remove old names cleanly.
    let work_id = store_a.create_group("Work", 3_000)?;
    let clip_id = store_a.upsert_item(&make_plain_text_record("quarterly roadmap", 3_010))?;
    store_a.assign_group(clip_id, Some(work_id))?;
    E2eeSyncCoordinator::sync_once(&store_a, &transport, pass, 3_100)?;
    E2eeSyncCoordinator::sync_once(&store_b, &transport, pass, 3_200)?;

    store_a.rename_group(work_id, "Clients")?;
    E2eeSyncCoordinator::sync_once(&store_a, &transport, pass, 4_100)?;
    E2eeSyncCoordinator::sync_once(&store_b, &transport, pass, 4_200)?;
    let names_b3: Vec<String> = store_b.list_groups()?.into_iter().map(|g| g.name).collect();
    assert_eq!(
        names_b3,
        vec!["EmptyArchive".to_owned(), "Clients".to_owned()],
        "populated group rename must eliminate old 'Work' zombie group on peer"
    );
    let clients_b = store_b
        .list_groups()?
        .into_iter()
        .find(|g| g.name == "Clients")
        .ok_or("Clients group missing on B")?;
    let grouped_on_b =
        store_b.query_summary_rows_only(FilterTab::All, Some(clients_b.id), false, 10)?;
    assert_eq!(grouped_on_b.len(), 1);

    store_a.delete_group(work_id)?;
    store_a.delete_group(empty_id)?;
    E2eeSyncCoordinator::sync_once(&store_a, &transport, pass, 5_100)?;
    E2eeSyncCoordinator::sync_once(&store_b, &transport, pass, 5_200)?;
    assert!(
        store_b.list_groups()?.is_empty(),
        "deleted groups must be removed from peer groups table"
    );
    assert_eq!(
        store_b.total_count()?,
        1,
        "deleting a group must retain the underlying clip ungrouped on peer"
    );
    Ok(())
}

#[test]
fn property_idle_sync_skips_manifest_rewrites_and_many_batches_compact_losslessly() -> TestResult {
    let dir_a = TempDirGuard::new("compact_a")?;
    let dir_b = TempDirGuard::new("compact_b")?;
    let dir_c = TempDirGuard::new("compact_c")?;
    let store_a = open_device_store(&dir_a)?;
    let store_b = open_device_store(&dir_b)?;
    let store_c = open_device_store(&dir_c)?;
    let transport = InMemorySyncTransport::new();
    let pass = b"manifest-compaction-passphrase";

    // Initial handshake registers both nodes.
    E2eeSyncCoordinator::sync_once_with_device_name(
        &store_a,
        &transport,
        pass,
        1_000,
        Some("Workstation-A"),
    )?;
    E2eeSyncCoordinator::sync_once_with_device_name(
        &store_b,
        &transport,
        pass,
        1_100,
        Some("Laptop-B"),
    )?;
    E2eeSyncCoordinator::sync_once_with_device_name(
        &store_a,
        &transport,
        pass,
        1_200,
        Some("Workstation-A"),
    )?;

    // Steady-state no-op sync must execute ZERO remote PUT writes (no redundant manifest.cxs clobber).
    transport.reset_call_counts();
    let idle_a = E2eeSyncCoordinator::sync_once_with_device_name(
        &store_a,
        &transport,
        pass,
        1_300,
        Some("Workstation-A"),
    )?;
    let idle_b = E2eeSyncCoordinator::sync_once_with_device_name(
        &store_b,
        &transport,
        pass,
        1_400,
        Some("Laptop-B"),
    )?;
    assert_eq!(idle_a, SyncRunReport::default());
    assert_eq!(idle_b, SyncRunReport::default());
    assert_eq!(
        transport.put_call_count(),
        0,
        "steady-state sync with no new mutations must not rewrite manifest.cxs or node manifests"
    );

    // Push 35 separate micro-batches from A to trigger automatic oldest-batch compaction (> 32).
    for i in 0..35usize {
        let ts = 10_000 + (i as i64) * 100;
        let text = format!("compacted-sync-clip-{i:02}");
        store_a.upsert_item(&make_plain_text_record(&text, ts))?;
        E2eeSyncCoordinator::sync_once(&store_a, &transport, pass, ts + 10)?;
    }

    // A brand-new third device C must losslessly receive all 35 clips after compaction.
    let pulled_c = E2eeSyncCoordinator::sync_once(&store_c, &transport, pass, 50_000)?;
    assert_eq!(pulled_c.pulled_events, 35);
    assert_eq!(store_c.total_count()?, 35);
    Ok(())
}
