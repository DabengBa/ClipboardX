//! Atomic repository epoch and watermark transition invariants during sync resets:
//! - SQL failures during a repository epoch switch roll back the entire `schema_meta` watermark
//!   group atomically with zero mixed state;
//! - real child-process kills at every persistence boundary before and after transaction commit
//!   (including before external sync cache save) recover cleanly across repeated passes without
//!   mixed watermarks or stale cache masking;
//! - post-reset synchronization pulls lower sequence numbers from original peer node IDs, preserves
//!   pending local pushes, handles empty reset repositories, and keeps non-reset incremental
//!   watermarks monotonic.

mod common;
#[path = "common/services.rs"]
mod services;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cbx_domain::{
    AppConfig, BlobStorePort, CapturedClipboardEvent, ClipboardPayload, SyncDirection,
};
use cbx_engine::{CoreEngine, CoreEngineActor, WebDavSyncOptions};
use cbx_storage::{BlobStore, HistoryStore};
#[cfg(feature = "fault-injection")]
use cbx_sync::load_persisted_sync_cache;
use cbx_sync::{E2eeSyncCoordinator, SyncCommitPlan};
use common::TempDirGuard;
use rusqlite::Connection;
use services::open_services;
use zeroize::Zeroizing;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type DavFileMap = Arc<Mutex<BTreeMap<String, (Vec<u8>, u64)>>>;

const REPO_EPOCH_KEY: &str = "sync_v2:fixture:sync_repo_epoch:current";
const LOCAL_PUSHED_KEY: &str = "sync_v2:fixture:sync_local_pushed_seq";
const PEER_A_KEY: &str = "sync_v2:fixture:sync_remote_seq:aaaaaaaaaaaaaaaa";
const PEER_B_KEY: &str = "sync_v2:fixture:sync_remote_seq:bbbbbbbbbbbbbbbb";
const TEST_PASSPHRASE: &[u8] = b"atomic-epoch-transition-passphrase-2026";
const REMOTE_DIR: &str = "/cbx-sync";

#[cfg(feature = "fault-injection")]
const CHILD_DIR_ENV: &str = "CBX_SYNC_RESET_CRASH_DIR";
#[cfg(feature = "fault-injection")]
const CHILD_URL_ENV: &str = "CBX_SYNC_RESET_CRASH_URL";

fn make_text_event(text: &str, ts_ms: i64) -> CapturedClipboardEvent {
    CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: text.to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some("EpochAtomicTest".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: ts_ms,
    }
}

struct LoopbackWebDav {
    endpoint_url: String,
    files: DavFileMap,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LoopbackWebDav {
    fn spawn() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let files: DavFileMap = Arc::new(Mutex::new(BTreeMap::new()));
        let files_bg = Arc::clone(&files);

        let handle = thread::spawn(move || {
            let mut next_etag = 1u64;
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = handle_dav_request(&mut stream, &files_bg, &mut next_etag);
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
            files,
            stop,
            handle: Some(handle),
        })
    }

    fn wipe_repo(&self) {
        if let Ok(mut guard) = self.files.lock() {
            guard.clear();
        }
    }
}

impl Drop for LoopbackWebDav {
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
    let header_str = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_str.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/").to_owned();
    let mut content_length = 0usize;
    let mut if_none_match: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("if-none-match") {
                if_none_match = Some(v.trim().to_owned());
            }
        }
    }
    let mut body = raw[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    body.truncate(content_length);

    let normalized = path.trim_end_matches('/').to_owned();
    let mut map = files
        .lock()
        .map_err(|_| std::io::Error::other("poisoned"))?;

    match method {
        "MKCOL" => write_response(stream, "201 Created", "", &[])?,
        "PUT" => {
            *next_etag += 1;
            let etag = *next_etag;
            map.insert(normalized, (body, etag));
            write_response(
                stream,
                "201 Created",
                &format!("ETag: \"v{etag}\"\r\n"),
                &[],
            )?;
        }
        "GET" => {
            if let Some((data, etag)) = map.get(&normalized) {
                let etag_val = format!("\"v{etag}\"");
                if if_none_match.as_deref() == Some(etag_val.as_str()) {
                    write_response(
                        stream,
                        "304 Not Modified",
                        &format!("ETag: {etag_val}\r\n"),
                        &[],
                    )?;
                } else {
                    write_response(
                        stream,
                        "200 OK",
                        &format!("ETag: {etag_val}\r\nContent-Type: application/octet-stream\r\n"),
                        data,
                    )?;
                }
            } else {
                write_response(stream, "404 Not Found", "", b"not found")?;
            }
        }
        "HEAD" => {
            if let Some((data, etag)) = map.get(&normalized) {
                let etag_val = format!("\"v{etag}\"");
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nETag: {etag_val}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                stream.write_all(hdr.as_bytes())?;
                stream.flush()?;
                let _ = stream.shutdown(std::net::Shutdown::Write);
            } else {
                write_response(stream, "404 Not Found", "", &[])?;
            }
        }
        "DELETE" => {
            if map.remove(&normalized).is_some() {
                write_response(stream, "204 No Content", "", &[])?;
            } else {
                write_response(stream, "404 Not Found", "", &[])?;
            }
        }
        "PROPFIND" => {
            let prefix = format!("{normalized}/");
            let mut xml = String::from(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">",
            );
            xml.push_str(&format!(
                "<D:response><D:href>{normalized}/</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
            ));
            for (k, (data, etag)) in map.iter() {
                if let Some(rest) = k.strip_prefix(&prefix)
                    && !rest.contains('/')
                {
                    xml.push_str(&format!(
                        "<D:response><D:href>{k}</D:href><D:propstat><D:prop><D:getetag>\"v{etag}\"</D:getetag><D:getcontentlength>{}</D:getcontentlength></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                        data.len()
                    ));
                }
            }
            xml.push_str("</D:multistatus>");
            write_response(
                stream,
                "207 Multi-Status",
                "Content-Type: application/xml; charset=utf-8\r\n",
                xml.as_bytes(),
            )?;
        }
        _ => write_response(stream, "405 Method Not Allowed", "", &[])?,
    }
    Ok(())
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    extra_headers: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

fn spawn_actor(dir: &Path) -> Result<CoreEngineActor, Box<dyn std::error::Error>> {
    let (store, vault) = open_services(dir)?;
    let engine = CoreEngine::new(store, vault, AppConfig::default())?;
    Ok(CoreEngineActor::spawn(engine)?)
}

fn sync_actor(
    actor: &CoreEngineActor,
    dir: &Path,
    endpoint_url: &str,
    direction: SyncDirection,
) -> Result<cbx_engine::WebDavSyncExecutionResult, Box<dyn std::error::Error>> {
    let opts = WebDavSyncOptions {
        data_dir: dir,
        endpoint_url: endpoint_url.to_owned(),
        username: "tester".to_owned(),
        password: Zeroizing::new("secret".to_owned()),
        remote_dir: REMOTE_DIR.to_owned(),
        e2ee_passphrase: Zeroizing::new(TEST_PASSPHRASE.to_vec()),
        seeded_derived_key: None,
        direction: cbx_engine::WebDavSyncDirection::Explicit(direction),
    };
    Ok(actor.sync_webdav_with_options(opts)?)
}

fn collect_plain_texts(dir: &Path) -> Result<BTreeSet<String>, Box<dyn std::error::Error>> {
    let conn = Connection::open(dir.join("history.db"))?;
    let mut stmt =
        conn.prepare("SELECT preview_text FROM clip_items WHERE lifecycle_state = 'active'")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut set = BTreeSet::new();
    for row in rows {
        set.insert(row?);
    }
    Ok(set)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WatermarkSnapshot {
    repo_epoch: i64,
    peer_watermarks: BTreeMap<String, i64>,
    local_pushed: i64,
}

fn read_watermark_snapshot(
    dir: &Path,
    scope: &str,
) -> Result<WatermarkSnapshot, Box<dyn std::error::Error>> {
    let db_path = dir.join("history.db");
    let blobs_dir = dir.join("blobs");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(blobs_dir)?);
    let store = HistoryStore::open(&db_path, blobs)?;
    let repo_epoch = store
        .sync_oplog()
        .get_sync_watermark(&format!("sync_v2:{scope}:sync_repo_epoch:current"))?;
    let peer_watermarks = store
        .sync_oplog()
        .list_sync_watermarks_with_prefix(&format!("sync_v2:{scope}:sync_remote_seq:"))?;
    let local_pushed = store
        .sync_oplog()
        .get_sync_watermark(&format!("sync_v2:{scope}:sync_local_pushed_seq"))?;
    Ok(WatermarkSnapshot {
        repo_epoch,
        peer_watermarks,
        local_pushed,
    })
}

fn seed_old_watermarks(dir: &Path) -> Result<WatermarkSnapshot, Box<dyn std::error::Error>> {
    let db_path = dir.join("history.db");
    let blobs_dir = dir.join("blobs");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(blobs_dir)?);
    let store = HistoryStore::open(&db_path, blobs)?;
    store
        .sync_oplog()
        .set_sync_watermark(REPO_EPOCH_KEY, 111_001)?;
    store.sync_oplog().set_sync_watermark(PEER_A_KEY, 42)?;
    store.sync_oplog().set_sync_watermark(PEER_B_KEY, 88)?;
    store
        .sync_oplog()
        .set_sync_watermark(LOCAL_PUSHED_KEY, 19)?;
    drop(store);
    read_watermark_snapshot(dir, "fixture")
}

fn set_forced_node_id(dir: &Path, node_id: &str) -> TestResult {
    let db_path = dir.join("history.db");
    let blobs_dir = dir.join("blobs");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(blobs_dir)?);
    let store = HistoryStore::open(&db_path, blobs)?;
    drop(store);
    let conn = Connection::open(&db_path)?;
    conn.execute(
        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('sync_node_id', ?1)",
        rusqlite::params![node_id],
    )?;
    Ok(())
}

/// Verifies that SQL failures after epoch write, after first peer watermark reset, and after local
/// pushed watermark write atomically roll back the entire `schema_meta` watermark group.
#[test]
fn sql_fault_during_repo_reset_rolls_back_entire_watermark_group() -> TestResult {
    let cases = [
        (
            "after_epoch_write",
            format!(
                "CREATE TRIGGER fail_after_epoch BEFORE INSERT ON schema_meta \
                 WHEN NEW.key = '{PEER_A_KEY}' AND NEW.value = '0' \
                 BEGIN SELECT RAISE(ABORT, 'injected fault after repo_epoch write'); END;"
            ),
        ),
        (
            "after_first_peer_zero",
            format!(
                "CREATE TRIGGER fail_after_first_peer BEFORE INSERT ON schema_meta \
                 WHEN NEW.key = '{PEER_B_KEY}' AND NEW.value = '0' \
                 BEGIN SELECT RAISE(ABORT, 'injected fault after first peer reset'); END;"
            ),
        ),
        (
            "after_local_pushed_write",
            format!(
                "CREATE TRIGGER fail_after_local_pushed AFTER INSERT ON schema_meta \
                 WHEN NEW.key = '{LOCAL_PUSHED_KEY}' AND NEW.value = '3' \
                 BEGIN SELECT RAISE(ABORT, 'injected fault after local pushed write'); END;"
            ),
        ),
    ];

    for (label, trigger_sql) in cases {
        let dir = TempDirGuard::new(&format!("sql_fault_{label}"))?;
        let before = seed_old_watermarks(dir.path())?;

        {
            let conn = Connection::open(dir.path().join("history.db"))?;
            conn.execute_batch(&trigger_sql)?;
        }

        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
        let plan = SyncCommitPlan {
            watermark_scope: "fixture".to_owned(),
            push_remaining: false,
            manifest_watermark_seq: None,
            repo_epoch: 222_002,
            repo_reset: true,
            replayed_group_clocks: false,
            pushed_watermark_seq: Some(3),
            pulled_batches: Vec::new(),
            replay_skipped_peers: BTreeMap::new(),
            candidate_peer_fingerprints: BTreeMap::new(),
            pushed_events: 1,
            pushed_blobs: 0,
            pulled_blobs: 0,
            truncated_by_budget: false,
        };

        let res = E2eeSyncCoordinator::commit_remote_stage(&store, plan, 1_700_000_000_000);
        drop(store);

        assert!(
            res.is_err(),
            "case {label}: injected SQL failure must prevent commit from reporting success"
        );

        let after = read_watermark_snapshot(dir.path(), "fixture")?;
        assert_eq!(
            after, before,
            "case {label}: failed repo_reset must atomically roll back all watermarks; before={before:?}, after={after:?}"
        );
    }

    Ok(())
}

/// Verifies post-reset synchronization behavior across original peer node IDs with lower sequences,
/// pending local pushes, empty reset repositories, and non-reset incremental progression.
#[test]
fn post_reset_lower_seq_peer_pending_push_empty_repo_and_incremental_branch() -> TestResult {
    let dav = LoopbackWebDav::spawn()?;

    let dir_peer_a = TempDirGuard::new("reset_peer_a")?;
    let dir_peer_b = TempDirGuard::new("reset_peer_b")?;
    let dir_local = TempDirGuard::new("reset_local")?;

    let peer_a_id = "1111111111111111";
    let peer_b_id = "2222222222222222";
    set_forced_node_id(dir_peer_a.path(), peer_a_id)?;
    set_forced_node_id(dir_peer_b.path(), peer_b_id)?;

    // Step 1: Populate the initial repository so local holds high watermarks for peer A and peer B.
    let actor_a = spawn_actor(dir_peer_a.path())?;
    for i in 1..=4 {
        actor_a.ingest_event(make_text_event(
            &format!("old-repo-peer-a-{i}"),
            1_700_000_000_000 + i * 100,
        ))?;
    }
    sync_actor(
        &actor_a,
        dir_peer_a.path(),
        &dav.endpoint_url,
        SyncDirection::PushOnly,
    )?;
    actor_a.shutdown();

    let actor_b = spawn_actor(dir_peer_b.path())?;
    for i in 1..=3 {
        actor_b.ingest_event(make_text_event(
            &format!("old-repo-peer-b-{i}"),
            1_700_000_001_000 + i * 100,
        ))?;
    }
    sync_actor(
        &actor_b,
        dir_peer_b.path(),
        &dav.endpoint_url,
        SyncDirection::PushOnly,
    )?;
    actor_b.shutdown();

    let actor_local = spawn_actor(dir_local.path())?;
    actor_local.ingest_event(make_text_event("local-initial-item", 1_700_000_002_000))?;
    sync_actor(
        &actor_local,
        dir_local.path(),
        &dav.endpoint_url,
        SyncDirection::Bidirectional,
    )?;
    let wm_old = read_watermark_snapshot(
        dir_local.path(),
        &cbx_sync::WebDavTransport::identity_for(&dav.endpoint_url, "tester", REMOTE_DIR)?,
    )?;
    assert_ne!(wm_old.repo_epoch, 0);
    assert!(*wm_old.peer_watermarks.get(peer_a_id).unwrap_or(&0) >= 4);
    assert!(*wm_old.peer_watermarks.get(peer_b_id).unwrap_or(&0) >= 3);
    assert!(wm_old.local_pushed >= 1);

    // Local records a new item that has NOT been pushed yet before the remote repository resets.
    actor_local.ingest_event(make_text_event(
        "local-pending-before-reset",
        1_700_000_003_000,
    ))?;

    // Step 2: Wipe remote repository and publish a lower-sequence event under the SAME peer_a_id.
    dav.wipe_repo();
    let dir_peer_a_new = TempDirGuard::new("reset_peer_a_new")?;
    set_forced_node_id(dir_peer_a_new.path(), peer_a_id)?;
    let actor_a_new = spawn_actor(dir_peer_a_new.path())?;
    actor_a_new.ingest_event(make_text_event(
        "new-repo-peer-a-low-seq-1",
        1_700_000_004_000,
    ))?;
    sync_actor(
        &actor_a_new,
        dir_peer_a_new.path(),
        &dav.endpoint_url,
        SyncDirection::PushOnly,
    )?;

    // Local syncs against the reset repository: must pull peer A's seq=1 item and push local items.
    let reset_res = sync_actor(
        &actor_local,
        dir_local.path(),
        &dav.endpoint_url,
        SyncDirection::Bidirectional,
    )?;
    assert!(
        reset_res.report.pulled_events >= 1,
        "must pull lower-seq event from original peer_a_id after repo reset"
    );
    assert!(
        reset_res.report.pushed_events >= 2,
        "must push both prior and pending local items to the reset repository"
    );

    let local_texts = collect_plain_texts(dir_local.path())?;
    assert!(local_texts.contains("new-repo-peer-a-low-seq-1"));
    assert!(local_texts.contains("local-pending-before-reset"));
    assert!(local_texts.contains("local-initial-item"));

    let wm_after_reset = read_watermark_snapshot(
        dir_local.path(),
        &cbx_sync::WebDavTransport::identity_for(&dav.endpoint_url, "tester", REMOTE_DIR)?,
    )?;
    assert_ne!(wm_after_reset.repo_epoch, wm_old.repo_epoch);
    assert_eq!(wm_after_reset.peer_watermarks.get(peer_a_id), Some(&1));
    assert_eq!(wm_after_reset.peer_watermarks.get(peer_b_id), Some(&0));
    assert!(wm_after_reset.local_pushed > wm_old.local_pushed);

    // Clean reference observer verifies the new repository holds both peers' events cleanly.
    let dir_observer = TempDirGuard::new("reset_observer")?;
    let actor_obs = spawn_actor(dir_observer.path())?;
    sync_actor(
        &actor_obs,
        dir_observer.path(),
        &dav.endpoint_url,
        SyncDirection::PullOnly,
    )?;
    let obs_texts = collect_plain_texts(dir_observer.path())?;
    assert!(obs_texts.contains("new-repo-peer-a-low-seq-1"));
    assert!(obs_texts.contains("local-pending-before-reset"));
    assert!(obs_texts.contains("local-initial-item"));
    actor_obs.shutdown();

    // Step 3: Non-reset incremental branch must preserve peer B and advance peer A & local monotonically.
    actor_a_new.ingest_event(make_text_event(
        "new-repo-peer-a-incremental-2",
        1_700_000_005_000,
    ))?;
    sync_actor(
        &actor_a_new,
        dir_peer_a_new.path(),
        &dav.endpoint_url,
        SyncDirection::PushOnly,
    )?;
    actor_a_new.shutdown();

    actor_local.ingest_event(make_text_event(
        "local-incremental-after-reset",
        1_700_000_006_000,
    ))?;
    let inc_res = sync_actor(
        &actor_local,
        dir_local.path(),
        &dav.endpoint_url,
        SyncDirection::Bidirectional,
    )?;
    assert_eq!(inc_res.report.pulled_events, 1);
    assert_eq!(inc_res.report.pushed_events, 1);

    let wm_after_inc = read_watermark_snapshot(
        dir_local.path(),
        &cbx_sync::WebDavTransport::identity_for(&dav.endpoint_url, "tester", REMOTE_DIR)?,
    )?;
    assert_eq!(wm_after_inc.repo_epoch, wm_after_reset.repo_epoch);
    assert_eq!(wm_after_inc.peer_watermarks.get(peer_a_id), Some(&2));
    assert_eq!(wm_after_inc.peer_watermarks.get(peer_b_id), Some(&0));
    assert!(wm_after_inc.local_pushed > wm_after_reset.local_pushed);

    // Steady-state rerun produces zero duplicate writes and no watermark regression.
    let steady = sync_actor(
        &actor_local,
        dir_local.path(),
        &dav.endpoint_url,
        SyncDirection::Bidirectional,
    )?;
    assert_eq!(steady.report.pulled_events, 0);
    assert_eq!(steady.report.pushed_events, 0);
    assert_eq!(
        read_watermark_snapshot(
            dir_local.path(),
            &cbx_sync::WebDavTransport::identity_for(&dav.endpoint_url, "tester", REMOTE_DIR)?
        )?,
        wm_after_inc
    );

    // Step 4: Reset to a completely empty remote repository.
    dav.wipe_repo();
    let empty_reset = sync_actor(
        &actor_local,
        dir_local.path(),
        &dav.endpoint_url,
        SyncDirection::Bidirectional,
    )?;
    assert_eq!(empty_reset.report.pulled_events, 0);
    assert!(empty_reset.report.pushed_events >= 1);
    let wm_after_empty = read_watermark_snapshot(
        dir_local.path(),
        &cbx_sync::WebDavTransport::identity_for(&dav.endpoint_url, "tester", REMOTE_DIR)?,
    )?;
    assert_ne!(wm_after_empty.repo_epoch, wm_after_inc.repo_epoch);
    assert_eq!(wm_after_empty.peer_watermarks.get(peer_a_id), Some(&0));
    assert_eq!(wm_after_empty.peer_watermarks.get(peer_b_id), Some(&0));
    assert!(wm_after_empty.local_pushed >= wm_after_inc.local_pushed);

    actor_local.shutdown();
    Ok(())
}

#[cfg(feature = "fault-injection")]
mod crash_boundary_suite {
    use std::fs;
    use std::process::Command;
    use std::time::Instant;

    use cbx_config::fault_point::{ENV_FAULT_READY_FILE, ENV_FAULT_RUN_ID, ENV_FAULT_STAGE};

    use super::*;

    struct BoundaryHit {
        run_id: String,
        stage: String,
        pid: u32,
        detail: String,
    }

    fn parse_ready_marker(raw: &str) -> Result<BoundaryHit, Box<dyn std::error::Error>> {
        let mut lines = raw.lines();
        if lines.next() != Some("READY") {
            return Err(format!("invalid ready marker header: {raw:?}").into());
        }
        let mut run_id = String::new();
        let mut stage = String::new();
        let mut pid = 0u32;
        let mut detail = String::new();
        for line in lines {
            if let Some(v) = line.strip_prefix("run_id=") {
                run_id = v.to_owned();
            } else if let Some(v) = line.strip_prefix("stage=") {
                stage = v.to_owned();
            } else if let Some(v) = line.strip_prefix("pid=") {
                pid = v.parse::<u32>()?;
            } else if let Some(v) = line.strip_prefix("detail=") {
                detail = v.to_owned();
            }
        }
        Ok(BoundaryHit {
            run_id,
            stage,
            pid,
            detail,
        })
    }

    #[test]
    fn fault_sync_reset_child_runner() -> TestResult {
        let Ok(dir_str) = std::env::var(CHILD_DIR_ENV) else {
            return Ok(());
        };
        let Ok(url) = std::env::var(CHILD_URL_ENV) else {
            return Ok(());
        };
        let dir = Path::new(&dir_str);
        let actor = spawn_actor(dir)?;
        let _ = sync_actor(&actor, dir, &url, SyncDirection::Bidirectional);
        actor.shutdown();
        Ok(())
    }

    fn spawn_and_kill_at_stage(
        dir: &Path,
        url: &str,
        stage: &str,
        run_id: &str,
    ) -> Result<(BoundaryHit, String), Box<dyn std::error::Error>> {
        let ready_file = dir.join(format!("sync_reset_ready_{run_id}.marker"));
        let exe = std::env::current_exe()?;
        let mut cmd = Command::new(exe);
        cmd.arg("--exact")
            .arg("crash_boundary_suite::fault_sync_reset_child_runner")
            .arg("--nocapture")
            .env(CHILD_DIR_ENV, dir)
            .env(CHILD_URL_ENV, url)
            .env(ENV_FAULT_STAGE, stage)
            .env(ENV_FAULT_READY_FILE, &ready_file)
            .env(ENV_FAULT_RUN_ID, run_id);

        let mut child = cmd.spawn()?;
        let expected_pid = child.id();

        let deadline = Instant::now() + Duration::from_secs(20);
        let hit = loop {
            if ready_file.exists() {
                let raw = fs::read_to_string(&ready_file)?;
                if !raw.is_empty() {
                    break parse_ready_marker(&raw)?;
                }
            }
            if let Some(status) = child.try_wait()? {
                return Err(format!(
                    "child exited before reaching stage {stage} (run_id={run_id}, status={status})"
                )
                .into());
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "timed out waiting for child at stage {stage} (run_id={run_id})"
                )
                .into());
            }
            thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(hit.run_id, run_id);
        assert_eq!(hit.stage, stage);
        assert_eq!(hit.pid, expected_pid);
        assert!(
            child.try_wait()?.is_none(),
            "child must remain parked at stage {stage} until killed by parent"
        );

        child.kill()?;
        let exit_status = child.wait()?;
        let _ = fs::remove_file(&ready_file);
        Ok((hit, format!("{exit_status}")))
    }

    #[test]
    fn external_kill_at_every_repo_reset_boundary_recovers_without_mixed_state() -> TestResult {
        let stages = [
            ("sync_reset_after_epoch_write", false),
            ("sync_reset_after_first_peer_zero", false),
            ("sync_reset_after_local_pushed_write", false),
            ("sync_reset_before_tx_commit", false),
            ("sync_reset_after_commit_before_cache_save", true),
        ];

        for (stage, expect_committed) in stages {
            let dav = LoopbackWebDav::spawn()?;
            let dir_peer_a = TempDirGuard::new(&format!("b_a_{stage}"))?;
            let dir_peer_b = TempDirGuard::new(&format!("b_b_{stage}"))?;
            let dir_local = TempDirGuard::new(&format!("b_local_{stage}"))?;

            let peer_a_id = "aaaaaaaaaaaaaaaa";
            let peer_b_id = "bbbbbbbbbbbbbbbb";
            set_forced_node_id(dir_peer_a.path(), peer_a_id)?;
            set_forced_node_id(dir_peer_b.path(), peer_b_id)?;

            // Populate old repository and establish high local watermarks + persisted sync cache.
            let actor_a = spawn_actor(dir_peer_a.path())?;
            for i in 1..=3 {
                actor_a.ingest_event(make_text_event(
                    &format!("old-a-{stage}-{i}"),
                    1_700_100_000_000 + i * 100,
                ))?;
            }
            sync_actor(
                &actor_a,
                dir_peer_a.path(),
                &dav.endpoint_url,
                SyncDirection::PushOnly,
            )?;
            actor_a.shutdown();

            let actor_b = spawn_actor(dir_peer_b.path())?;
            for i in 1..=3 {
                actor_b.ingest_event(make_text_event(
                    &format!("old-b-{stage}-{i}"),
                    1_700_100_001_000 + i * 100,
                ))?;
            }
            sync_actor(
                &actor_b,
                dir_peer_b.path(),
                &dav.endpoint_url,
                SyncDirection::PushOnly,
            )?;
            actor_b.shutdown();

            let actor_local = spawn_actor(dir_local.path())?;
            actor_local.ingest_event(make_text_event(
                &format!("local-old-{stage}"),
                1_700_100_002_000,
            ))?;
            sync_actor(
                &actor_local,
                dir_local.path(),
                &dav.endpoint_url,
                SyncDirection::Bidirectional,
            )?;
            actor_local.shutdown();

            let old_wm = read_watermark_snapshot(
                dir_local.path(),
                &cbx_sync::WebDavTransport::identity_for(&dav.endpoint_url, "tester", REMOTE_DIR)?,
            )?;
            assert_ne!(old_wm.repo_epoch, 0);
            assert!(*old_wm.peer_watermarks.get(peer_a_id).unwrap_or(&0) >= 3);
            assert!(*old_wm.peer_watermarks.get(peer_b_id).unwrap_or(&0) >= 3);
            assert!(old_wm.local_pushed >= 1);

            // Switch remote repository to a fresh epoch and publish low-seq event from peer A.
            dav.wipe_repo();
            let dir_peer_a_new = TempDirGuard::new(&format!("b_a_new_{stage}"))?;
            set_forced_node_id(dir_peer_a_new.path(), peer_a_id)?;
            let actor_a_new = spawn_actor(dir_peer_a_new.path())?;
            let new_peer_a_text = format!("new-repo-low-seq-{stage}");
            actor_a_new.ingest_event(make_text_event(&new_peer_a_text, 1_700_100_005_000))?;
            sync_actor(
                &actor_a_new,
                dir_peer_a_new.path(),
                &dav.endpoint_url,
                SyncDirection::PushOnly,
            )?;
            let new_repo_epoch = read_watermark_snapshot(
                dir_peer_a_new.path(),
                &cbx_sync::WebDavTransport::identity_for(&dav.endpoint_url, "tester", REMOTE_DIR)?,
            )?
            .repo_epoch;
            actor_a_new.shutdown();
            assert_ne!(new_repo_epoch, old_wm.repo_epoch);

            // Arm child process at `stage` and kill externally once parked.
            let run_id = format!("run_{stage}_{}", rand::random::<u32>());
            let (hit, exit_str) =
                spawn_and_kill_at_stage(dir_local.path(), &dav.endpoint_url, stage, &run_id)?;

            let after_kill_wm = read_watermark_snapshot(
                dir_local.path(),
                &cbx_sync::WebDavTransport::identity_for(&dav.endpoint_url, "tester", REMOTE_DIR)?,
            )?;
            println!(
                "[CRASH-BOUNDARY] stage={} pid={} detail={} exit={} old_wm={:?} after_kill_wm={:?}",
                hit.stage, hit.pid, hit.detail, exit_str, old_wm, after_kill_wm
            );

            if !expect_committed {
                // Pre-commit crash must leave the full old watermark set intact (zero mixed state).
                assert_eq!(
                    after_kill_wm, old_wm,
                    "pre-commit kill at {stage} must leave full old watermark state"
                );
            } else {
                // Post-commit pre-cache-save crash must leave full new DB state while external
                // cache still carries the old epoch.
                assert_eq!(
                    after_kill_wm.repo_epoch, new_repo_epoch,
                    "post-commit kill at {stage} must preserve committed new repo_epoch"
                );
                assert_eq!(
                    after_kill_wm.peer_watermarks.get(peer_b_id),
                    Some(&0),
                    "post-commit kill at {stage} must have peer B atomically reset to 0"
                );
                assert_eq!(
                    after_kill_wm.peer_watermarks.get(peer_a_id),
                    Some(&1),
                    "post-commit kill at {stage} must have peer A at new repo seq 1"
                );
                let scope = cbx_sync::WebDavTransport::identity_for(
                    &dav.endpoint_url,
                    "tester",
                    REMOTE_DIR,
                )?;
                let local_db = HistoryStore::open(
                    &dir_local.path().join("history.db"),
                    Arc::new(BlobStore::new(dir_local.path().join("blobs"))?),
                )?;
                let dataset = local_db.sync_oplog().local_sync_node_id()?;
                let stale_disk_cache =
                    load_persisted_sync_cache(dir_local.path(), &format!("{dataset}:{scope}"));
                assert_eq!(
                    stale_disk_cache.repo_epoch, old_wm.repo_epoch,
                    "disk cache must still hold old epoch before cache save"
                );
            }

            // Recovery pass 1: cold reopen and sync. For the post-commit pre-cache-save stage,
            // also publish a follow-up seq=2 event from peer A so recovery proves the stale disk
            // cache does not mask subsequent fetches either.
            let mut extra_followup_text: Option<String> = None;
            if expect_committed {
                let actor_f = spawn_actor(dir_peer_a_new.path())?;
                let txt = format!("new-repo-followup-after-stale-cache-{stage}");
                actor_f.ingest_event(make_text_event(&txt, 1_700_100_009_000))?;
                sync_actor(
                    &actor_f,
                    dir_peer_a_new.path(),
                    &dav.endpoint_url,
                    SyncDirection::PushOnly,
                )?;
                actor_f.shutdown();
                extra_followup_text = Some(txt);
            }
            let actor_rec_1 = spawn_actor(dir_local.path())?;
            let rec1 = sync_actor(
                &actor_rec_1,
                dir_local.path(),
                &dav.endpoint_url,
                SyncDirection::Bidirectional,
            )?;
            let texts_1 = collect_plain_texts(dir_local.path())?;
            assert!(
                texts_1.contains(&new_peer_a_text),
                "stage {stage} recovery pass 1 must contain new-repo low-seq item"
            );
            if let Some(ref txt) = extra_followup_text {
                assert!(
                    texts_1.contains(txt),
                    "stage {stage} recovery pass 1 must pull follow-up event despite stale disk cache"
                );
            }
            let wm_rec_1 = read_watermark_snapshot(
                dir_local.path(),
                &cbx_sync::WebDavTransport::identity_for(&dav.endpoint_url, "tester", REMOTE_DIR)?,
            )?;
            assert_eq!(wm_rec_1.repo_epoch, new_repo_epoch);
            let expected_peer_a = if expect_committed { 2 } else { 1 };
            assert_eq!(
                wm_rec_1.peer_watermarks.get(peer_a_id),
                Some(&expected_peer_a)
            );
            assert_eq!(wm_rec_1.peer_watermarks.get(peer_b_id), Some(&0));
            actor_rec_1.shutdown();

            // Recovery pass 2: cold reopen again and verify idempotent convergence.
            let actor_rec_2 = spawn_actor(dir_local.path())?;
            let rec2 = sync_actor(
                &actor_rec_2,
                dir_local.path(),
                &dav.endpoint_url,
                SyncDirection::Bidirectional,
            )?;
            assert_eq!(rec2.report.pulled_events, 0);
            assert_eq!(rec2.report.pushed_events, 0);
            let wm_rec_2 = read_watermark_snapshot(
                dir_local.path(),
                &cbx_sync::WebDavTransport::identity_for(&dav.endpoint_url, "tester", REMOTE_DIR)?,
            )?;
            assert_eq!(wm_rec_2, wm_rec_1);
            println!(
                "[RECOVERY] stage={} pass1_pulled={} pass1_pushed={} pass2_pulled={} pass2_pushed={} final_wm={:?}",
                stage,
                rec1.report.pulled_events,
                rec1.report.pushed_events,
                rec2.report.pulled_events,
                rec2.report.pushed_events,
                wm_rec_2
            );
            actor_rec_2.shutdown();
        }

        Ok(())
    }
}
