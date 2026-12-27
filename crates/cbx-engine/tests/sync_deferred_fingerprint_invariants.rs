//! Deferred remote peer fingerprint confirmation invariants:
//! - peer fingerprints observed during Stage 2 network fetch are kept as unconfirmed candidates
//!   and never persisted or reused to skip fetches until Stage 3 local SQLite commit and peer
//!   watermark persistence confirm every batch for that peer;
//! - network failure on peer B (manifest, batch, or blob) leaves peer A's unapplied updates
//!   re-fetchable across both same-process retries and cold restarts even when A's ETag is
//!   unchanged;
//! - confirmed peers retain normal ETag/304 cache skipping while partially failed peers re-pull
//!   and converge without duplicating already-applied prefixes.

mod common;
#[path = "common/services.rs"]
mod services;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cbx_domain::{AppConfig, CapturedClipboardEvent, ClipboardPayload, SyncDirection};
use cbx_engine::{CoreEngine, CoreEngineActor, WebDavSyncOptions};
use common::TempDirGuard;
use rusqlite::Connection;
use services::open_services;
use zeroize::Zeroizing;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type DavFileMap = Arc<Mutex<BTreeMap<String, (Vec<u8>, u64)>>>;

fn make_text_event(text: &str, ts_ms: i64) -> CapturedClipboardEvent {
    CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: text.to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some("SyncFingerprintTest".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: ts_ms,
    }
}

fn make_large_blob_text_event(tag: &str, ts_ms: i64) -> CapturedClipboardEvent {
    // Exceeds inline format threshold so the synced event references a remote CAS blob.
    let body = format!("{tag}:").repeat(16_384);
    make_text_event(&body, ts_ms)
}

#[derive(Default)]
struct FaultRule {
    fail_path_contains: Option<String>,
    remaining_failures: usize,
    requests_log: Vec<(String, String, u16)>,
}

struct ControllableWebDav {
    endpoint_url: String,
    fault: Arc<Mutex<FaultRule>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ControllableWebDav {
    fn spawn() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let files: DavFileMap = Arc::new(Mutex::new(BTreeMap::new()));
        let fault = Arc::new(Mutex::new(FaultRule::default()));
        let fault_bg = Arc::clone(&fault);

        let handle = thread::spawn(move || {
            let mut next_etag = 1u64;
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = handle_dav_request(&mut stream, &files, &fault_bg, &mut next_etag);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            endpoint_url: format!("http://127.0.0.1:{}/dav", addr.port()),
            fault,
            stop,
            handle: Some(handle),
        })
    }

    fn arm_failure(&self, path_substr: &str, count: usize) {
        if let Ok(mut f) = self.fault.lock() {
            f.fail_path_contains = Some(path_substr.to_owned());
            f.remaining_failures = count;
        }
    }

    fn take_requests(&self) -> Vec<(String, String, u16)> {
        self.fault
            .lock()
            .map(|mut f| std::mem::take(&mut f.requests_log))
            .unwrap_or_default()
    }
}

impl Drop for ControllableWebDav {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_dav_request(
    stream: &mut TcpStream,
    files: &DavFileMap,
    fault: &Arc<Mutex<FaultRule>>,
    next_etag: &mut u64,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = head.lines();
    let req_line = lines.next().unwrap_or_default();
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_owned();
    let path = parts.next().unwrap_or("/").to_owned();
    let mut content_len = 0usize;
    let mut if_none_match: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            if kl == "content-length" {
                content_len = v.trim().parse().unwrap_or(0);
            } else if kl == "if-none-match" {
                if_none_match = Some(v.trim().to_owned());
            }
        }
    }
    while raw.len() < header_end + content_len {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let body = &raw[header_end..raw.len().min(header_end + content_len)];

    let should_fail = if let Ok(mut f) = fault.lock() {
        if f.remaining_failures > 0
            && f.fail_path_contains
                .as_deref()
                .is_some_and(|sub| path.contains(sub))
            && method == "GET"
        {
            f.remaining_failures -= 1;
            true
        } else {
            false
        }
    } else {
        false
    };

    if should_fail {
        if let Ok(mut f) = fault.lock() {
            f.requests_log.push((method, path, 503));
        }
        write!(
            stream,
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )?;
        return Ok(());
    }

    let status_code = match method.as_str() {
        "MKCOL" => {
            write!(
                stream,
                "HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
            201
        }
        "PUT" => {
            *next_etag += 1;
            let tag = *next_etag;
            if let Ok(mut map) = files.lock() {
                map.insert(path.clone(), (body.to_vec(), tag));
            }
            write!(
                stream,
                "HTTP/1.1 201 Created\r\nETag: \"v{tag}\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
            201
        }
        "GET" => {
            let entry = files.lock().ok().and_then(|m| m.get(&path).cloned());
            match entry {
                Some((data, tag)) => {
                    let etag_val = format!("\"v{tag}\"");
                    if if_none_match.as_deref() == Some(etag_val.as_str()) {
                        write!(
                            stream,
                            "HTTP/1.1 304 Not Modified\r\nETag: {etag_val}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )?;
                        304
                    } else {
                        write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nETag: {etag_val}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        )?;
                        stream.write_all(&data)?;
                        200
                    }
                }
                None => {
                    write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )?;
                    404
                }
            }
        }
        "PROPFIND" => {
            let prefix = if path.ends_with('/') {
                path.clone()
            } else {
                format!("{path}/")
            };
            let mut xml = String::from(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><d:multistatus xmlns:d=\"DAV:\">",
            );
            xml.push_str(&format!(
                "<d:response><d:href>{prefix}</d:href><d:propstat><d:prop/><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
            ));
            if let Ok(map) = files.lock() {
                for (k, (data, tag)) in map.iter() {
                    if let Some(rest) = k.strip_prefix(&prefix)
                        && !rest.is_empty()
                        && !rest.contains('/')
                    {
                        xml.push_str(&format!(
                            "<d:response><d:href>{k}</d:href><d:propstat><d:prop><d:getetag>\"v{tag}\"</d:getetag><d:getcontentlength>{}</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
                            data.len()
                        ));
                    }
                }
            }
            xml.push_str("</d:multistatus>");
            write!(
                stream,
                "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                xml.len()
            )?;
            stream.write_all(xml.as_bytes())?;
            207
        }
        "HEAD" => {
            let entry = files.lock().ok().and_then(|m| m.get(&path).cloned());
            match entry {
                Some((data, tag)) => {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nETag: \"v{tag}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len()
                    )?;
                    200
                }
                None => {
                    write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )?;
                    404
                }
            }
        }
        "DELETE" => {
            if let Ok(mut map) = files.lock() {
                map.remove(&path);
            }
            write!(
                stream,
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
            204
        }
        _ => {
            write!(
                stream,
                "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
            405
        }
    };
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
    if let Ok(mut f) = fault.lock() {
        f.requests_log.push((method, path, status_code));
    }
    Ok(())
}

fn spawn_sync_node(
    tag: &str,
) -> Result<(TempDirGuard, CoreEngineActor, String), Box<dyn std::error::Error>> {
    let dir = TempDirGuard::new(tag)?;
    let (store, vault) = open_services(dir.path())?;
    let node_id = store.sync_oplog().local_sync_node_id()?;
    let engine = CoreEngine::new(store, vault, AppConfig::default())?;
    let actor = CoreEngineActor::spawn(engine)?;
    Ok((dir, actor, node_id))
}

fn reopen_sync_actor(dir: &std::path::Path) -> Result<CoreEngineActor, Box<dyn std::error::Error>> {
    let (store, vault) = open_services(dir)?;
    let engine = CoreEngine::new(store, vault, AppConfig::default())?;
    Ok(CoreEngineActor::spawn(engine)?)
}

fn run_webdav_sync(
    actor: &CoreEngineActor,
    dir: &std::path::Path,
    endpoint_url: &str,
    passphrase: &[u8],
) -> Result<cbx_engine::WebDavSyncExecutionResult, cbx_sync::SyncError> {
    actor.sync_webdav_with_options(WebDavSyncOptions {
        data_dir: dir,
        endpoint_url: endpoint_url.to_owned(),
        username: "u".to_owned(),
        password: Zeroizing::new("p".to_owned()),
        remote_dir: "/cbx".to_owned(),
        e2ee_passphrase: Zeroizing::new(passphrase.to_vec()),
        direction: cbx_engine::WebDavSyncDirection::Explicit(SyncDirection::Bidirectional),
        seeded_derived_key: None,
    })
}

fn sorted_active_previews(
    dir: &std::path::Path,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let conn = Connection::open(dir.join("history.db"))?;
    let mut stmt = conn.prepare(
        "SELECT preview_text FROM clip_items WHERE lifecycle_state = 'active' ORDER BY preview_text ASC",
    )?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

#[test]
fn peer_b_network_failure_after_peer_a_download_never_skips_peer_a_on_same_process_retry()
-> TestResult {
    let dav = ControllableWebDav::spawn()?;
    let pass = b"sync-e2ee-passphrase-a";

    let (dir_a, actor_a, id_a) = spawn_sync_node("fp_a_peer1")?;
    let (dir_b, actor_b, id_b) = spawn_sync_node("fp_a_peer2")?;
    let (dir_c, actor_c, _id_c) = spawn_sync_node("fp_a_local")?;

    let (dir_first, actor_first, id_first, dir_second, actor_second, id_second) = if id_a < id_b {
        (dir_a, actor_a, id_a, dir_b, actor_b, id_b)
    } else {
        (dir_b, actor_b, id_b, dir_a, actor_a, id_a)
    };

    // Warm up confirmed fingerprints across all three nodes.
    let _ = actor_first.ingest_event(make_text_event("warmup-first", 1_750_000_001_000))?;
    let _ = actor_second.ingest_event(make_text_event("warmup-second", 1_750_000_002_000))?;
    let _ = run_webdav_sync(&actor_first, dir_first.path(), &dav.endpoint_url, pass)?;
    let _ = run_webdav_sync(&actor_second, dir_second.path(), &dav.endpoint_url, pass)?;
    let _ = run_webdav_sync(&actor_c, dir_c.path(), &dav.endpoint_url, pass)?;
    assert_eq!(actor_c.current_snapshot().total_clip_count, 2);

    // Both peers publish new updates.
    let _ = actor_first.ingest_event(make_text_event("peer-first-new-item", 1_750_000_010_000))?;
    let _ =
        actor_second.ingest_event(make_text_event("peer-second-new-item", 1_750_000_011_000))?;
    let _ = run_webdav_sync(&actor_first, dir_first.path(), &dav.endpoint_url, pass)?;
    let _ = run_webdav_sync(&actor_second, dir_second.path(), &dav.endpoint_url, pass)?;

    // Fail peer_second manifest after peer_first manifest+batch complete.
    dav.take_requests();
    dav.arm_failure(&format!("nodes/{id_second}.cxs"), 1);
    assert!(run_webdav_sync(&actor_c, dir_c.path(), &dav.endpoint_url, pass).is_err());
    let reqs_failed = dav.take_requests();
    assert!(
        reqs_failed.iter().any(|(m, p, st)| {
            m == "GET" && p.contains(&format!("nodes/{id_first}.cxs")) && *st == 200
        }),
        "peer_first must have been downloaded before peer_second failed"
    );
    assert_eq!(actor_c.current_snapshot().total_clip_count, 2);

    // Retry in the same process with peer_first's ETag unchanged: both peers must be applied once.
    let retry = run_webdav_sync(&actor_c, dir_c.path(), &dav.endpoint_url, pass)?;
    let reqs_retry = dav.take_requests();
    assert_eq!(retry.report.pulled_events, 2);
    assert!(
        reqs_retry.iter().any(|(m, p, st)| {
            m == "GET" && p.contains(&format!("nodes/{id_first}.cxs")) && *st == 200
        }),
        "peer_first must be re-fetched (not skipped by local cache or 304) on retry"
    );
    assert_eq!(actor_c.current_snapshot().total_clip_count, 4);

    // Steady-state third sync with no changes must now skip both peers cleanly via confirmed cache.
    let steady = run_webdav_sync(&actor_c, dir_c.path(), &dav.endpoint_url, pass)?;
    let reqs_steady = dav.take_requests();
    assert_eq!(steady.report.pulled_events, 0);
    assert!(
        !reqs_steady.iter().any(|(m, p, st)| {
            m == "GET"
                && (p.contains(&format!("nodes/{id_first}.cxs"))
                    || p.contains(&format!("nodes/{id_second}.cxs")))
                && *st == 200
        }),
        "confirmed unchanged peers should skip full manifest GETs: {reqs_steady:?}"
    );

    actor_first.shutdown();
    actor_second.shutdown();
    actor_c.shutdown();
    Ok(())
}

#[test]
fn persisted_error_cache_across_cold_restart_and_manifest_batch_blob_failures_never_drops_peer_a()
-> TestResult {
    let dav = ControllableWebDav::spawn()?;
    let pass = b"sync-e2ee-passphrase-b";

    let (dir_a, actor_a, id_a) = spawn_sync_node("fp_b_peer1")?;
    let (dir_b, actor_b, id_b) = spawn_sync_node("fp_b_peer2")?;
    let (dir_c, actor_c, _id_c) = spawn_sync_node("fp_b_local")?;
    let (dir_ref, actor_ref, _id_ref) = spawn_sync_node("fp_b_reference")?;

    let (dir_first, actor_first, _id_first, dir_second, actor_second, id_second) = if id_a < id_b {
        (dir_a, actor_a, id_a, dir_b, actor_b, id_b)
    } else {
        (dir_b, actor_b, id_b, dir_a, actor_a, id_a)
    };

    // Baseline sync so confirmed cache exists on disk.
    let _ = actor_first.ingest_event(make_text_event("b-warm-1", 1_750_100_001_000))?;
    let _ = actor_second.ingest_event(make_text_event("b-warm-2", 1_750_100_002_000))?;
    let _ = run_webdav_sync(&actor_first, dir_first.path(), &dav.endpoint_url, pass)?;
    let _ = run_webdav_sync(&actor_second, dir_second.path(), &dav.endpoint_url, pass)?;
    let _ = run_webdav_sync(&actor_c, dir_c.path(), &dav.endpoint_url, pass)?;
    let _ = run_webdav_sync(&actor_ref, dir_ref.path(), &dav.endpoint_url, pass)?;

    let mut actor_c_live = actor_c;
    // Inject 3 distinct network failure phases on peer_second (manifest, batch, blob), restarting
    // local actor C cold after every failed sync to verify disk-persisted cache never hides peer A.
    let scenarios = [
        ("manifest", format!("nodes/{id_second}.cxs"), false),
        ("batch", format!("batches/{id_second}-"), false),
        ("blob", "blobs/".to_owned(), true),
    ];
    for (idx, (label, fail_pattern, use_blob)) in scenarios.iter().enumerate() {
        let ts = 1_750_100_010_000 + (idx as i64) * 10_000;
        let _ = actor_first.ingest_event(make_text_event(&format!("peer-a-after-{label}"), ts))?;
        if *use_blob {
            let _ = actor_second.ingest_event(make_large_blob_text_event(
                &format!("peer-b-blob-{label}"),
                ts + 1000,
            ))?;
        } else {
            let _ = actor_second
                .ingest_event(make_text_event(&format!("peer-b-after-{label}"), ts + 1000))?;
        }
        let _ = run_webdav_sync(&actor_first, dir_first.path(), &dav.endpoint_url, pass)?;
        let _ = run_webdav_sync(&actor_second, dir_second.path(), &dav.endpoint_url, pass)?;

        dav.arm_failure(fail_pattern, 1);
        assert!(
            run_webdav_sync(&actor_c_live, dir_c.path(), &dav.endpoint_url, pass).is_err(),
            "phase {label} must fail on injected {fail_pattern}"
        );
        // Cold restart actor C so it loads persisted webdav_sync_cache.json from disk.
        actor_c_live.shutdown();
        actor_c_live = reopen_sync_actor(dir_c.path())?;

        // Retry with peer A completely untouched: both peer A and peer B updates must converge.
        let recovered = run_webdav_sync(&actor_c_live, dir_c.path(), &dav.endpoint_url, pass)?;
        assert_eq!(
            recovered.report.pulled_events, 2,
            "cold restart after {label} failure must pull both peer A and peer B"
        );
        let _ = run_webdav_sync(&actor_ref, dir_ref.path(), &dav.endpoint_url, pass)?;
        assert_eq!(
            sorted_active_previews(dir_c.path())?,
            sorted_active_previews(dir_ref.path())?,
            "recovered DB must match clean reference DB item-for-item after {label} failure"
        );
    }

    actor_first.shutdown();
    actor_second.shutdown();
    actor_c_live.shutdown();
    actor_ref.shutdown();
    Ok(())
}

#[test]
fn confirmed_peer_skips_while_watermark_failed_peer_retries_idempotently_then_confirms()
-> TestResult {
    let dav = ControllableWebDav::spawn()?;
    let pass = b"sync-e2ee-passphrase-c";

    let (dir_a, actor_a, id_a) = spawn_sync_node("fp_c_peer1")?;
    let (dir_b, actor_b, id_b) = spawn_sync_node("fp_c_peer2")?;
    let (dir_c, actor_c, _id_c) = spawn_sync_node("fp_c_local")?;

    let (dir_first, actor_first, id_first, dir_second, actor_second, id_second) = if id_a < id_b {
        (dir_a, actor_a, id_a, dir_b, actor_b, id_b)
    } else {
        (dir_b, actor_b, id_b, dir_a, actor_a, id_a)
    };

    let _ = actor_first.ingest_event(make_text_event("c-peer1-item", 1_750_200_001_000))?;
    let _ = actor_second.ingest_event(make_text_event("c-peer2-item", 1_750_200_002_000))?;
    let _ = run_webdav_sync(&actor_first, dir_first.path(), &dav.endpoint_url, pass)?;
    let _ = run_webdav_sync(&actor_second, dir_second.path(), &dav.endpoint_url, pass)?;

    let scope = cbx_sync::WebDavTransport::identity_for(&dav.endpoint_url, "u", "/cbx")?;

    // Install a SQLite trigger that blocks ONLY peer_second's watermark confirmation while
    // allowing peer_first's batch and watermark to commit and confirm normally.
    {
        let conn = Connection::open(dir_c.path().join("history.db"))?;
        conn.execute_batch(&format!(
            "CREATE TRIGGER block_peer2_wm BEFORE INSERT ON schema_meta
             WHEN NEW.key = 'sync_v2:{scope}:sync_remote_seq:{id_second}'
             BEGIN
                 SELECT RAISE(ABORT, 'injected peer2 watermark write failure');
             END;"
        ))?;
    }

    let first_attempt = run_webdav_sync(&actor_c, dir_c.path(), &dav.endpoint_url, pass);
    assert!(
        first_attempt.is_err(),
        "sync must report error when peer_second watermark fails"
    );
    // Both items applied locally (peer_first confirmed, peer_second watermark failed).
    assert_eq!(actor_c.current_snapshot().total_clip_count, 2);

    // Drop trigger and retry #1: peer_first is already confirmed (skipped), peer_second is
    // re-fetched, applied idempotently (0 duplicate inserts), and now confirms its watermark.
    {
        let conn = Connection::open(dir_c.path().join("history.db"))?;
        conn.execute_batch("DROP TRIGGER block_peer2_wm;")?;
    }
    dav.take_requests();
    let retry1 = run_webdav_sync(&actor_c, dir_c.path(), &dav.endpoint_url, pass)?;
    let reqs_retry1 = dav.take_requests();
    assert_eq!(
        retry1.report.pulled_events, 0,
        "idempotent replay of peer_second must produce zero duplicate business inserts"
    );
    assert!(
        !reqs_retry1.iter().any(|(m, p, st)| m == "GET"
            && p.contains(&format!("nodes/{id_first}.cxs"))
            && *st == 200),
        "already confirmed peer_first must be skipped on retry #1: {reqs_retry1:?}"
    );
    assert!(
        reqs_retry1.iter().any(|(m, p, st)| m == "GET"
            && p.contains(&format!("nodes/{id_second}.cxs"))
            && *st == 200),
        "unconfirmed peer_second must be re-fetched on retry #1: {reqs_retry1:?}"
    );
    assert_eq!(actor_c.current_snapshot().total_clip_count, 2);

    // Retry #2: both peers are now confirmed, so unchanged manifests are skipped cleanly.
    let retry2 = run_webdav_sync(&actor_c, dir_c.path(), &dav.endpoint_url, pass)?;
    let reqs_retry2 = dav.take_requests();
    assert_eq!(retry2.report.pulled_events, 0);
    assert!(
        !reqs_retry2.iter().any(|(m, p, st)| {
            m == "GET"
                && (p.contains(&format!("nodes/{id_first}.cxs"))
                    || p.contains(&format!("nodes/{id_second}.cxs")))
                && *st == 200
        }),
        "all confirmed unchanged peers must be skipped on retry #2: {reqs_retry2:?}"
    );

    actor_first.shutdown();
    actor_second.shutdown();
    actor_c.shutdown();
    Ok(())
}
