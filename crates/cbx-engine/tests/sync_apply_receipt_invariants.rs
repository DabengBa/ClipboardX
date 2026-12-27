//! Unified remote synchronization batch-receipt invariants verifying:
//! - all sync entrypoints route pulled batches through `CoreEngine::execute_sync_apply_batch`
//!   while keeping Stage-2 network I/O completely off the single-writer engine thread;
//! - mixed Applied / SkippedIdempotent / Failed / NotExecuted outcomes, first-item failure,
//!   last-item failure, and post-commit projection rebuild failures remain cleanly separated;
//! - peer watermarks advance strictly along contiguous confirmed prefixes and never cross a gap;
//! - dropped receipts and post-apply watermark confirmation failures reconcile idempotently upon
//!   replay or cold restart without duplicating business mutations.

mod common;
#[path = "common/services.rs"]
mod services;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cbx_domain::{
    AppConfig, CapturedClipboardEvent, ClipKind, ClipboardPayload, CommandId, HlcTimestamp,
    SmartSubtype, SyncDirection, SyncEventApplyStatus, SyncOpKind, WriteOutcome,
};
use cbx_engine::{CoreEngine, CoreEngineActor, WebDavSyncOptions};
use cbx_storage::{SyncBatchEvent, SyncClipEnvelope, SyncFormatPayload};
use cbx_sync::{InMemorySyncTransport, PulledPeerBatch, SyncCommitPlan};
use common::TempDirGuard;
use rusqlite::Connection;
use services::open_services;
use zeroize::Zeroizing;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type DavFileStore = Arc<Mutex<BTreeMap<String, (Vec<u8>, u64)>>>;

fn make_text_event(text: &str, ts_ms: i64) -> CapturedClipboardEvent {
    CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: text.to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some("SyncTest".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: ts_ms,
    }
}

fn make_upsert_event(uuid: &str, text: &str, wall_ms: i64, logical: u16) -> SyncBatchEvent {
    let hash = cbx_storage::sha256_hex(text.as_bytes());
    SyncBatchEvent {
        sync_uuid: uuid.to_owned(),
        op_kind: SyncOpKind::Upsert,
        hlc_clock: HlcTimestamp {
            wall_ms: wall_ms as u64,
            logical,
            node_id: 0x0000_0042,
        }
        .encode_sortable(),
        created_at_ms: wall_ms,
        clip: Some(SyncClipEnvelope {
            kind: ClipKind::Text,
            content_hash: hash,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: text.to_owned(),
            search_text: text.to_owned(),
            pinyin_index: String::new(),
            ocr_text: String::new(),
            alias: String::new(),
            derived_text: None,
            group_name: None,
            tags: Vec::new(),
            is_favorite: false,
            pin_order: None,
            meta_json: "{}".to_owned(),
            created_at: wall_ms,
            updated_at: wall_ms,
            formats: vec![SyncFormatPayload {
                format_name: cbx_domain::CANONICAL_MIME_TEXT_PLAIN.to_owned(),
                inline_data: Some(text.as_bytes().to_vec()),
                blob_hash: None,
                byte_size: text.len() as u64,
            }],
        }),
        group_op: None,
    }
}

fn make_invalid_event(wall_ms: i64, logical: u16) -> SyncBatchEvent {
    SyncBatchEvent {
        sync_uuid: String::new(),
        op_kind: SyncOpKind::Upsert,
        hlc_clock: HlcTimestamp {
            wall_ms: wall_ms as u64,
            logical,
            node_id: 0x0000_0042,
        }
        .encode_sortable(),
        created_at_ms: wall_ms,
        clip: None,
        group_op: None,
    }
}

struct LoopbackWebDav {
    endpoint_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LoopbackWebDav {
    fn spawn(delay: Duration, request_started: Option<Arc<AtomicBool>>) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let files: DavFileStore = Arc::new(Mutex::new(BTreeMap::new()));

        let handle = thread::spawn(move || {
            let mut version = 1u64;
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        if let Some(ref flag) = request_started {
                            flag.store(true, Ordering::Release);
                        }
                        if !delay.is_zero() {
                            thread::sleep(delay);
                        }
                        serve_conn(&mut stream, &files, &mut version);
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

impl Drop for LoopbackWebDav {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            h.thread().unpark();
            let _ = h.join();
        }
    }
}

fn serve_conn(stream: &mut TcpStream, files: &DavFileStore, version: &mut u64) {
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
    let mut if_none_match = None::<String>;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.trim().eq_ignore_ascii_case("if-none-match") {
                if_none_match = Some(v.trim().to_owned());
            }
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
            if if_none_match.as_deref() == Some("*") && map.contains_key(path) {
                let _ = stream.write_all(
                    b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else {
                *version += 1;
                let etag = format!("\"v{version}\"");
                map.insert(path.to_owned(), (body, *version));
                let resp = format!(
                    "HTTP/1.1 201 Created\r\nETag: {etag}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
        "HEAD" => match map.get(path) {
            Some((bytes, v)) => {
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nETag: \"v{v}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            None => {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        },
        "GET" => match map.get(path) {
            Some((bytes, v)) => {
                let etag = format!("\"v{v}\"");
                if if_none_match.as_deref() == Some(etag.as_str()) {
                    let resp = format!(
                        "HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.write_all(bytes);
                }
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
            for (k, (bytes, v)) in map.iter() {
                if k == path || k.starts_with(&prefix) {
                    xml.push_str(&format!(
                        "<d:response><d:href>/{k}</d:href><d:propstat><d:prop><d:getetag>\"v{v}\"</d:getetag><d:getcontentlength>{}</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
                        bytes.len()
                    ));
                }
            }
            xml.push_str("</d:multistatus>");
            let resp = format!(
                "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                xml.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.write_all(xml.as_bytes());
        }
        "DELETE" => {
            map.remove(path);
            let _ = stream.write_all(
                b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        _ => {
            let _ = stream.write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    }
}

/// Manual bidirectional and background pull-only sync both route every pulled peer batch through
/// `CoreEngine::execute_sync_apply_batch` while keeping slow Stage-2 WebDAV I/O off the engine
/// writer thread.
#[test]
fn manual_and_background_sync_hit_authoritative_apply_batch_without_blocking_writer() -> TestResult
{
    let dir_a = TempDirGuard::new("sync_entry_a")?;
    let dir_b = TempDirGuard::new("sync_entry_b")?;
    let started = Arc::new(AtomicBool::new(false));
    let server = LoopbackWebDav::spawn(Duration::from_millis(25), Some(Arc::clone(&started)))?;

    let (store_a, vault_a) = open_services(dir_a.path())?;
    let engine_a = CoreEngine::new(store_a, vault_a, AppConfig::default())?;
    let actor_a = CoreEngineActor::spawn(engine_a)?;
    let _ = actor_a.ingest_event(make_text_event("from-peer-a-manual", 1_730_000_001_000))?;
    let _ = actor_a.sync_webdav_with_options(WebDavSyncOptions {
        endpoint_url: server.endpoint_url.clone(),
        username: "u".to_owned(),
        password: Zeroizing::new("p".to_owned()),
        remote_dir: "ClipboardX-Sync".to_owned(),
        e2ee_passphrase: Zeroizing::new(b"sync-passphrase-123".to_vec()),
        direction: cbx_engine::WebDavSyncDirection::Explicit(SyncDirection::PushOnly),
        data_dir: dir_a.path(),
        seeded_derived_key: None,
    })?;

    let (store_b, vault_b) = open_services(dir_b.path())?;
    let engine_b = CoreEngine::new(store_b.clone(), vault_b, AppConfig::default())?;
    let actor_b = CoreEngineActor::spawn(engine_b)?;
    assert_eq!(actor_b.sync_apply_batch_hits()?, 0);

    // 1. Background PullOnly sync under slow WebDAV network must NOT stall concurrent writer RPC.
    started.store(false, Ordering::Release);
    let actor_bg = actor_b.clone();
    let ep_bg = server.endpoint_url.clone();
    let path_b = dir_b.path().to_path_buf();
    let sync_thread = thread::spawn(move || {
        actor_bg.sync_webdav_with_options(WebDavSyncOptions {
            endpoint_url: ep_bg,
            username: "u".to_owned(),
            password: Zeroizing::new("p".to_owned()),
            remote_dir: "ClipboardX-Sync".to_owned(),
            e2ee_passphrase: Zeroizing::new(b"sync-passphrase-123".to_vec()),
            direction: cbx_engine::WebDavSyncDirection::Explicit(SyncDirection::PullOnly),
            data_dir: &path_b,
            seeded_derived_key: None,
        })
    });

    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while !started.load(Ordering::Acquire) && Instant::now() < wait_deadline {
        thread::sleep(Duration::from_millis(2));
    }
    let rpc_t0 = Instant::now();
    let _ = actor_b.ingest_event(make_text_event(
        "local-while-sync-in-flight",
        1_730_000_002_000,
    ))?;
    let rpc_elapsed = rpc_t0.elapsed();
    assert!(
        rpc_elapsed < Duration::from_millis(120),
        "single-writer engine stalled during Stage-2 WebDAV network I/O: {rpc_elapsed:?}"
    );

    let bg_res = sync_thread
        .join()
        .map_err(|_| "background sync thread panicked")??;
    assert_eq!(bg_res.report.pulled_events, 1);
    assert_eq!(actor_b.sync_apply_batch_hits()?, 1);

    // 2. Peer A publishes a second item; Peer B pulls via manual Bidirectional entry.
    let _ = actor_a.ingest_event(make_text_event("from-peer-a-second", 1_730_000_003_000))?;
    let _ = actor_a.sync_webdav_with_options(WebDavSyncOptions {
        endpoint_url: server.endpoint_url.clone(),
        username: "u".to_owned(),
        password: Zeroizing::new("p".to_owned()),
        remote_dir: "ClipboardX-Sync".to_owned(),
        e2ee_passphrase: Zeroizing::new(b"sync-passphrase-123".to_vec()),
        direction: cbx_engine::WebDavSyncDirection::Explicit(SyncDirection::PushOnly),
        data_dir: dir_a.path(),
        seeded_derived_key: None,
    })?;
    let manual_res = actor_b.sync_webdav_with_options(WebDavSyncOptions {
        endpoint_url: server.endpoint_url.clone(),
        username: "u".to_owned(),
        password: Zeroizing::new("p".to_owned()),
        remote_dir: "ClipboardX-Sync".to_owned(),
        e2ee_passphrase: Zeroizing::new(b"sync-passphrase-123".to_vec()),
        direction: cbx_engine::WebDavSyncDirection::Explicit(SyncDirection::Bidirectional),
        data_dir: dir_b.path(),
        seeded_derived_key: None,
    })?;
    assert_eq!(manual_res.report.pulled_events, 1);
    assert_eq!(actor_b.sync_apply_batch_hits()?, 2);
    assert_eq!(store_b.clips().total_count()?, 3);

    actor_a.shutdown();
    actor_b.shutdown();
    Ok(())
}

/// Mixed Applied / SkippedIdempotent / Failed / NotExecuted batch, first-item failure, last-item
/// failure, post-commit projection rebuild failure, and strict watermark non-advancement across
/// gaps.
#[test]
fn sync_apply_batch_separates_partial_business_failure_projection_lag_and_guards_watermarks()
-> TestResult {
    let dir = TempDirGuard::new("sync_partial_and_watermark")?;
    let db_path = dir.path().join("history.db");
    let (store, vault) = open_services(dir.path())?;
    let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
    let _ = engine.set_ui_visible(true);
    let ds = engine.snapshot_handle().load_full().dataset_epoch;

    // Seed one pre-existing synced event so re-applying it is confirmed SkippedIdempotent.
    let ev_existing = make_upsert_event(
        "018f0000-0000-7000-8000-000000000101",
        "already-here",
        1_730_000_010_000,
        1,
    );
    let seed_out = engine.execute_sync_apply_batch(
        CommandId::next(),
        Some(ds),
        std::slice::from_ref(&ev_existing),
    );
    assert!(seed_out.is_committed());

    // 1. First-item failure -> NotCommitted (0 applied, 0 skipped, 1 failed, 1 not_executed).
    let ev_bad_first = make_invalid_event(1_730_000_011_000, 1);
    let ev_trailing = make_upsert_event(
        "018f0000-0000-7000-8000-000000000102",
        "never-run",
        1_730_000_011_000,
        2,
    );
    let first_fail = engine.execute_sync_apply_batch(
        CommandId::next(),
        Some(ds),
        &[ev_bad_first, ev_trailing.clone()],
    );
    assert!(matches!(first_fail, WriteOutcome::NotCommitted { .. }));
    assert_eq!(store.clips().total_count()?, 1);

    // 2. Mixed 4-event batch: [0] Applied, [1] SkippedIdempotent, [2] Failed, [3] NotExecuted.
    //    Must return Committed (NOT CommittedProjectionPending) with exact partitioned receipt.
    let ev_new_0 = make_upsert_event(
        "018f0000-0000-7000-8000-000000000201",
        "prefix-applied",
        1_730_000_012_000,
        1,
    );
    let ev_bad_2 = make_invalid_event(1_730_000_012_000, 3);
    let ev_skip_3 = make_upsert_event(
        "018f0000-0000-7000-8000-000000000204",
        "suffix-not-executed",
        1_730_000_012_000,
        4,
    );
    let mixed_out = engine.execute_sync_apply_batch(
        CommandId::next(),
        Some(ds),
        &[
            ev_new_0.clone(),
            ev_existing.clone(),
            ev_bad_2.clone(),
            ev_skip_3.clone(),
        ],
    );
    assert!(
        matches!(mixed_out, WriteOutcome::Committed { .. }),
        "business partial failure with clean projection refresh must NOT masquerade as CommittedProjectionPending: {mixed_out:?}"
    );
    let rec = mixed_out.value().ok_or("expected SyncApplyReceipt")?;
    assert_eq!(rec.total_accounted(), 4);
    assert_eq!(rec.applied_ops, 1);
    assert_eq!(rec.skipped_ops, 1);
    assert_eq!(rec.failed_ops, 1);
    assert_eq!(rec.not_executed_ops, 1);
    assert_eq!(rec.contiguous_confirmed_len, 2);
    assert!(rec.has_failures());
    assert!(!rec.all_confirmed());
    assert_eq!(rec.items[0].status, SyncEventApplyStatus::Applied);
    assert_eq!(rec.items[1].status, SyncEventApplyStatus::SkippedIdempotent);
    assert!(matches!(
        rec.items[2].status,
        SyncEventApplyStatus::Failed { .. }
    ));
    assert_eq!(rec.items[3].status, SyncEventApplyStatus::NotExecuted);
    assert_eq!(store.clips().total_count()?, 2);

    // 3. Last-item failure: prefix confirmed, last item Failed, 0 NotExecuted.
    let ev_last_ok = make_upsert_event(
        "018f0000-0000-7000-8000-000000000301",
        "before-last-fail",
        1_730_000_013_000,
        1,
    );
    let last_fail = engine.execute_sync_apply_batch(
        CommandId::next(),
        Some(ds),
        &[ev_last_ok, make_invalid_event(1_730_000_013_000, 2)],
    );
    let last_rec = last_fail.value().ok_or("expected receipt")?;
    assert_eq!(last_rec.applied_ops, 1);
    assert_eq!(last_rec.failed_ops, 1);
    assert_eq!(last_rec.not_executed_ops, 0);
    assert_eq!(last_rec.contiguous_confirmed_len, 1);

    // 4. Watermark gating across 3 sequential peer batches:
    //    batch seq=10 succeeds -> peer watermark advances to 10;
    //    batch seq=20 fails midway -> peer watermark stays pinned at 10 (never 20);
    //    batch seq=30 is not executed for that peer -> peer watermark stays pinned at 10.
    let plan = SyncCommitPlan {
        watermark_scope: "fixture".to_owned(),
        push_remaining: false,
        manifest_watermark_seq: None,
        repo_epoch: 1,
        repo_reset: false,
        replayed_group_clocks: false,
        pushed_watermark_seq: None,
        replay_skipped_peers: BTreeMap::new(),
        candidate_peer_fingerprints: BTreeMap::new(),
        pulled_batches: vec![
            PulledPeerBatch {
                peer_node_id: "peer-gap".to_owned(),
                max_seq: 10,
                is_group_clock_replay: false,
                events: vec![make_upsert_event(
                    "018f0000-0000-7000-8000-000000000401",
                    "batch-10-ok",
                    1_730_000_014_000,
                    1,
                )],
            },
            PulledPeerBatch {
                peer_node_id: "peer-gap".to_owned(),
                max_seq: 20,
                is_group_clock_replay: false,
                events: vec![
                    make_upsert_event(
                        "018f0000-0000-7000-8000-000000000402",
                        "batch-20-prefix-ok",
                        1_730_000_014_000,
                        2,
                    ),
                    make_invalid_event(1_730_000_014_000, 3),
                    make_upsert_event(
                        "018f0000-0000-7000-8000-000000000403",
                        "batch-20-suffix-unrun",
                        1_730_000_014_000,
                        4,
                    ),
                ],
            },
            PulledPeerBatch {
                peer_node_id: "peer-gap".to_owned(),
                max_seq: 30,
                is_group_clock_replay: false,
                events: vec![make_upsert_event(
                    "018f0000-0000-7000-8000-000000000404",
                    "batch-30-blocked-by-gap",
                    1_730_000_014_000,
                    5,
                )],
            },
        ],
        pushed_events: 0,
        pushed_blobs: 0,
        pulled_blobs: 0,
        truncated_by_budget: false,
    };
    let commit_out = engine.commit_sync_plan(plan)?;
    assert!(!commit_out.is_complete());
    assert!(commit_out.failed_peers.contains("peer-gap"));
    assert_eq!(commit_out.report.pulled_events, 2); // batch-10-ok + batch-20-prefix-ok
    assert_eq!(
        store
            .sync_oplog()
            .get_sync_watermark("sync_v2:fixture:sync_remote_seq:peer-gap")?,
        10,
        "peer watermark MUST NOT cross the batch-20 failure gap"
    );
    // Committed prefix from batch 20 is visible in read projections.
    assert!(
        engine
            .current_snapshot()
            .clips
            .iter()
            .any(|r| r.preview_text.contains("batch-20-prefix-ok"))
    );

    // 5. Post-commit projection rebuild failure returns CommittedProjectionPending with all_confirmed=true.
    let ev_proj = make_upsert_event(
        "018f0000-0000-7000-8000-000000000501",
        "proj-lag-only",
        1_730_000_015_000,
        1,
    );
    let raw = Connection::open(&db_path)?;
    raw.execute_batch("ALTER TABLE tags RENAME TO tags_hidden;")?;
    let proj_out = engine.execute_sync_apply_batch(
        CommandId::next(),
        Some(ds),
        std::slice::from_ref(&ev_proj),
    );
    assert!(proj_out.needs_projection_rebuild());
    let proj_rec = proj_out.value().ok_or("expected receipt")?;
    assert!(proj_rec.all_confirmed());
    assert_eq!(proj_rec.applied_ops, 1);

    raw.execute_batch("ALTER TABLE tags_hidden RENAME TO tags;")?;
    let _ = engine.rebuild_projections_from_authority()?;
    assert!(!engine.projection_health().pending_rebuild);
    Ok(())
}

/// Dropped receipt replay and local watermark confirmation failure followed by cold restart
/// reconcile idempotently with zero duplicate business writes and converge identically to a
/// fault-free control database.
#[test]
fn dropped_receipt_and_watermark_persist_failure_converge_idempotently_after_restart() -> TestResult
{
    let dir_a = TempDirGuard::new("sync_c_peer_a")?;
    let dir_b = TempDirGuard::new("sync_c_peer_b")?;
    let dir_ctrl = TempDirGuard::new("sync_c_control")?;
    let server = LoopbackWebDav::spawn(Duration::ZERO, None)?;

    // Peer A pushes 2 clips.
    let (store_a, vault_a) = open_services(dir_a.path())?;
    let mut engine_a = CoreEngine::new(store_a, vault_a, AppConfig::default())?;
    let _ = engine_a.ingest_event(make_text_event("convergence-item-1", 1_730_000_020_000))?;
    let _ = engine_a.ingest_event(make_text_event("convergence-item-2", 1_730_000_021_000))?;
    let actor_a = CoreEngineActor::spawn(engine_a)?;
    let _ = actor_a.sync_webdav_with_options(WebDavSyncOptions {
        endpoint_url: server.endpoint_url.clone(),
        username: "u".to_owned(),
        password: Zeroizing::new("p".to_owned()),
        remote_dir: "ClipboardX-Sync".to_owned(),
        e2ee_passphrase: Zeroizing::new(b"sync-passphrase-c".to_vec()),
        direction: cbx_engine::WebDavSyncDirection::Explicit(SyncDirection::PushOnly),
        data_dir: dir_a.path(),
        seeded_derived_key: None,
    })?;
    actor_a.shutdown();

    // Fault-free control Peer C pulls cleanly.
    let (store_ctrl, vault_ctrl) = open_services(dir_ctrl.path())?;
    let actor_ctrl = CoreEngineActor::spawn(CoreEngine::new(
        store_ctrl.clone(),
        vault_ctrl,
        AppConfig::default(),
    )?)?;
    let ctrl_res = actor_ctrl.sync_webdav_with_options(WebDavSyncOptions {
        endpoint_url: server.endpoint_url.clone(),
        username: "u".to_owned(),
        password: Zeroizing::new("p".to_owned()),
        remote_dir: "ClipboardX-Sync".to_owned(),
        e2ee_passphrase: Zeroizing::new(b"sync-passphrase-c".to_vec()),
        direction: cbx_engine::WebDavSyncDirection::Explicit(SyncDirection::PullOnly),
        data_dir: dir_ctrl.path(),
        seeded_derived_key: None,
    })?;
    assert_eq!(ctrl_res.report.pulled_events, 2);
    assert_eq!(store_ctrl.clips().total_count()?, 2);
    actor_ctrl.shutdown();

    // Faulty Peer B: inject trigger blocking ONLY `sync_remote_seq:*` watermark write after items
    // have already been applied cleanly by `execute_sync_apply_batch`.
    let scope =
        cbx_sync::WebDavTransport::identity_for(&server.endpoint_url, "u", "ClipboardX-Sync")?;
    let peer_prefix = format!("sync_v2:{scope}:sync_remote_seq:");
    let db_b = dir_b.path().join("history.db");
    {
        let (store_b, vault_b) = open_services(dir_b.path())?;
        let raw = Connection::open(&db_b)?;
        raw.execute_batch(&format!(
            "CREATE TRIGGER fail_remote_watermark
             BEFORE INSERT ON schema_meta
             WHEN NEW.key LIKE '{peer_prefix}%'
             BEGIN
                 SELECT RAISE(ABORT, 'injected_watermark_persist_failure');
             END;",
        ))?;
        let actor_b = CoreEngineActor::spawn(CoreEngine::new(
            store_b.clone(),
            vault_b,
            AppConfig::default(),
        )?)?;
        let err = actor_b
            .sync_webdav_with_options(WebDavSyncOptions {
                endpoint_url: server.endpoint_url.clone(),
                username: "u".to_owned(),
                password: Zeroizing::new("p".to_owned()),
                remote_dir: "ClipboardX-Sync".to_owned(),
                e2ee_passphrase: Zeroizing::new(b"sync-passphrase-c".to_vec()),
                direction: cbx_engine::WebDavSyncDirection::Explicit(SyncDirection::PullOnly),
                data_dir: dir_b.path(),
                seeded_derived_key: None,
            })
            .err()
            .ok_or("expected watermark persistence failure")?;
        assert!(err.to_string().contains("watermark confirmation failed"));
        // Business items were applied, watermark did NOT advance.
        assert_eq!(store_b.clips().total_count()?, 2);
        assert!(
            store_b
                .sync_oplog()
                .list_sync_watermarks_with_prefix(&peer_prefix)?
                .is_empty()
        );
        actor_b.shutdown();
    }

    // Remove watermark fault, cold-restart Peer B, and pull again:
    // because failed peer fingerprint was invalidated, Peer B re-fetches, idempotently skips all
    // already-applied events (0 duplicate writes), advances watermark, and matches control.
    {
        let raw = Connection::open(&db_b)?;
        raw.execute_batch("DROP TRIGGER fail_remote_watermark;")?;
    }
    let (store_b2, vault_b2) = open_services(dir_b.path())?;
    let oplog_before_replay = store_b2.sync_oplog().list_sync_oplog_since(0, 100)?.len();
    let actor_b2 = CoreEngineActor::spawn(CoreEngine::new(
        store_b2.clone(),
        vault_b2,
        AppConfig::default(),
    )?)?;
    let replay_res = actor_b2.sync_webdav_with_options(WebDavSyncOptions {
        endpoint_url: server.endpoint_url.clone(),
        username: "u".to_owned(),
        password: Zeroizing::new("p".to_owned()),
        remote_dir: "ClipboardX-Sync".to_owned(),
        e2ee_passphrase: Zeroizing::new(b"sync-passphrase-c".to_vec()),
        direction: cbx_engine::WebDavSyncDirection::Explicit(SyncDirection::PullOnly),
        data_dir: dir_b.path(),
        seeded_derived_key: None,
    })?;
    assert_eq!(replay_res.report.pulled_events, 0);
    assert_eq!(actor_b2.sync_apply_batch_hits()?, 1);
    assert_eq!(
        store_b2.clips().total_count()?,
        store_ctrl.clips().total_count()?
    );
    assert_eq!(
        store_b2.sync_oplog().list_sync_oplog_since(0, 100)?.len(),
        oplog_before_replay
    );
    assert!(
        !store_b2
            .sync_oplog()
            .list_sync_watermarks_with_prefix(&peer_prefix)?
            .is_empty(),
        "watermark must advance cleanly once confirmation succeeds"
    );

    // Also verify dropped-receipt replay with same CommandId and fresh CommandId via InMemorySyncTransport.
    let transport = InMemorySyncTransport::default();
    let _ = actor_b2.sync_with_transport(&transport, b"inmem-key")?;
    let ds = actor_b2.current_snapshot().dataset_epoch;
    let ev_dup = make_upsert_event(
        "018f0000-0000-7000-8000-000000000901",
        "dropped-receipt-target",
        1_730_000_030_000,
        1,
    );
    let cid = CommandId::next();
    let out1 = actor_b2.execute_sync_apply_batch(cid, Some(ds), vec![ev_dup.clone()]);
    assert_eq!(out1.value().map(|r| r.applied_ops), Some(1));
    // Same CommandId deduplicates in receipt cache.
    let out2 = actor_b2.execute_sync_apply_batch(cid, Some(ds), vec![ev_dup.clone()]);
    assert_eq!(out2, out1);
    // Fresh CommandId (worst-case dropped receipt) reconciles against SQLite as SkippedIdempotent.
    let out3 = actor_b2.execute_sync_apply_batch(CommandId::next(), Some(ds), vec![ev_dup]);
    let rec3 = out3.value().ok_or("expected receipt")?;
    assert_eq!(rec3.applied_ops, 0);
    assert_eq!(rec3.skipped_ops, 1);
    assert_eq!(store_b2.clips().total_count()?, 3);

    actor_b2.shutdown();
    Ok(())
}
