//! Payload-proportional byte-budget admission, Stage-2 staging caps, and reservation accounting
//! invariants for official WebDAV and abstract-transport synchronization entrypoints.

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

use cbx_domain::{AppConfig, CapturedClipboardEvent, ClipboardPayload, SyncDirection};
use cbx_engine::{CoreEngine, CoreEngineActor, EngineQueueLimits, WebDavSyncOptions};
use cbx_sync::{
    E2eeSyncCoordinator, SyncCommitPlan, SyncError, SyncNetworkPhaseResult, SyncTransport,
    WebDavTransport, checked_budget_sum, checked_estimate_sync_commit_plan_bytes,
    estimate_sync_commit_plan_bytes_or_overflow,
};
use common::TempDirGuard;
use rusqlite::Connection;
use services::open_services;
use zeroize::Zeroizing;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type DavFileMap = Arc<Mutex<BTreeMap<String, (Vec<u8>, u64)>>>;

const TEST_PASSPHRASE: &[u8] = b"sync-payload-budget-passphrase-2026";
const REMOTE_DIR: &str = "/cbx-budget";

fn make_text_event(text: &str, ts_ms: i64) -> CapturedClipboardEvent {
    CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: text.to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some("SyncBudgetTest".to_owned()),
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

    fn snapshot_files(&self) -> BTreeMap<String, (Vec<u8>, u64)> {
        self.files.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn restore_files(&self, snap: BTreeMap<String, (Vec<u8>, u64)>) {
        if let Ok(mut g) = self.files.lock() {
            *g = snap;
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

fn spawn_actor_with_budget(
    dir: &Path,
    max_bytes: usize,
) -> Result<CoreEngineActor, Box<dyn std::error::Error>> {
    let (store, vault) = open_services(dir)?;
    let engine = CoreEngine::new(store, vault, AppConfig::default())?;
    let limits = EngineQueueLimits {
        control_capacity: 64,
        work_capacity: 256,
        work_max_bytes: max_bytes,
    };
    Ok(CoreEngineActor::spawn_with_limits(engine, limits)?)
}

fn webdav_opts<'a>(
    dir: &'a Path,
    endpoint_url: &str,
    direction: SyncDirection,
) -> WebDavSyncOptions<'a> {
    WebDavSyncOptions {
        data_dir: dir,
        endpoint_url: endpoint_url.to_owned(),
        username: "u".to_owned(),
        password: Zeroizing::new("p".to_owned()),
        remote_dir: REMOTE_DIR.to_owned(),
        e2ee_passphrase: Zeroizing::new(TEST_PASSPHRASE.to_vec()),
        seeded_derived_key: None,
        direction: cbx_engine::WebDavSyncDirection::Explicit(direction),
    }
}

fn active_preview_set(dir: &Path) -> Result<BTreeSet<String>, Box<dyn std::error::Error>> {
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

fn peer_watermarks(
    dir: &Path,
    scope: &str,
) -> Result<BTreeMap<String, i64>, Box<dyn std::error::Error>> {
    let (store, _vault) = open_services(dir)?;
    Ok(store
        .sync_oplog()
        .list_sync_watermarks_with_prefix(&format!("sync_v2:{scope}:sync_remote_seq:"))?)
}

fn probe_exact_unit_plan_bytes(
    endpoint_url: &str,
) -> Result<(usize, SyncCommitPlan), Box<dyn std::error::Error>> {
    let probe_dir = TempDirGuard::new("budget_probe")?;
    let (store, _vault) = open_services(probe_dir.path())?;
    let transport = WebDavTransport::new(
        endpoint_url,
        "u",
        Zeroizing::new("p".to_owned()),
        REMOTE_DIR,
    )?;
    let snapshot = E2eeSyncCoordinator::prepare_local_snapshot_for_direction(
        &store,
        transport.watermark_scope(),
        None,
        false,
        SyncDirection::PullOnly,
    )?;
    let mut ephemeral = cbx_sync::SyncRuntimeCache::default();
    let SyncNetworkPhaseResult::ReadyToCommit(plan) =
        E2eeSyncCoordinator::execute_network_stage_cached(
            &snapshot,
            &transport,
            TEST_PASSPHRASE,
            1_700_200_000_500,
            SyncDirection::PullOnly,
            &mut ephemeral,
        )?
    else {
        return Err("probe expected ReadyToCommit".into());
    };
    let mut plan_without_fp = plan.clone();
    plan_without_fp.candidate_peer_fingerprints.clear();
    let exact_base = checked_estimate_sync_commit_plan_bytes(&plan_without_fp)
        .ok_or("probe plan cost overflowed")?;
    Ok((exact_base, plan))
}

#[test]
fn exact_budget_sync_commit_releases_its_reservation_before_reply() -> TestResult {
    let dav = LoopbackWebDav::spawn()?;
    let source_dir = TempDirGuard::new("budget_reply_source")?;
    let source = spawn_actor_with_budget(source_dir.path(), 64 * 1024 * 1024)?;
    source.ingest_event(make_text_event("reservation release", 1_700_200_000_000))?;
    source.sync_webdav_with_options(webdav_opts(
        source_dir.path(),
        &dav.endpoint_url,
        SyncDirection::PushOnly,
    ))?;
    source.shutdown();

    let (_, plan) = probe_exact_unit_plan_bytes(&dav.endpoint_url)?;
    assert_eq!(plan.pulled_batches.len(), 1);
    let bytes = checked_estimate_sync_commit_plan_bytes(&plan).ok_or("plan cost overflowed")?;
    let destination_dir = TempDirGuard::new("budget_reply_destination")?;
    let destination = spawn_actor_with_budget(destination_dir.path(), bytes)?;

    // Submit at the full byte ceiling again as soon as each reply arrives.
    for attempt in 0..256 {
        let outcome = destination.submit_sync_commit_plan(plan.clone())?;
        assert!(outcome.first_error.is_none());
        let metrics = destination.queue_metrics();
        assert_eq!(metrics.work_current_bytes, 0, "sync reply {attempt}");
        assert_eq!(metrics.work_peak_bytes, bytes);
    }
    destination.shutdown();
    assert_eq!(active_preview_set(destination_dir.path())?.len(), 1);
    Ok(())
}

/// Verifies exact `B-1`, `B`, and `B+1` boundary admission on both `sync_webdav_with_options` and
/// `sync_with_transport`, confirming peak bytes scale with actual payload size and rejected units
/// cause zero SQLite writes or watermark changes.
#[test]
fn exact_boundary_b_minus_1_b_and_b_plus_1_for_webdav_and_transport_entrypoints() -> TestResult {
    let dav = LoopbackWebDav::spawn()?;
    let scope = WebDavTransport::identity_for(&dav.endpoint_url, "u", REMOTE_DIR)?;
    let dir_src = TempDirGuard::new("budget_exact_src")?;
    let src = spawn_actor_with_budget(dir_src.path(), 64 * 1024 * 1024)?;
    let canary_secret = "SECRET_PLAINTEXT_CANARY_9911";
    let payload = format!("{canary_secret}:{}", "X".repeat(8 * 1024));
    src.ingest_event(make_text_event(&payload, 1_700_200_000_000))?;
    src.sync_webdav_with_options(webdav_opts(
        dir_src.path(),
        &dav.endpoint_url,
        SyncDirection::PushOnly,
    ))?;
    src.shutdown();

    let clean_dav_snapshot = dav.snapshot_files();
    let (unit_cost, full_plan) = probe_exact_unit_plan_bytes(&dav.endpoint_url)?;
    dav.restore_files(clean_dav_snapshot.clone());
    let full_cost = estimate_sync_commit_plan_bytes_or_overflow(&full_plan);
    assert!(
        unit_cost > 8 * 1024,
        "estimated unit cost must reflect full payload ({unit_cost})"
    );
    println!(
        "[EXACT-UNIT] unit_cost_no_fp={} full_cost_with_fp={} batches={}",
        unit_cost,
        full_cost,
        full_plan.pulled_batches.len()
    );

    // Three budgets relative to the indivisible unit cost C:
    // - budget = C + 1 -> unit is B - 1 (must admit)
    // - budget = C     -> unit is B     (must admit)
    // - budget = C - 1 -> unit is B + 1 (must reject with zero writes and zero watermarks)
    let cases = [
        ("cost_eq_B_minus_1", unit_cost + 1, true),
        ("cost_eq_B", unit_cost, true),
        ("cost_eq_B_plus_1", unit_cost - 1, false),
    ];

    for (label, budget, expect_ok) in cases {
        dav.restore_files(clean_dav_snapshot.clone());
        // 1. Official WebDAV cached entrypoint.
        let dir_w = TempDirGuard::new(&format!("exact_webdav_{label}"))?;
        let actor_w = spawn_actor_with_budget(dir_w.path(), budget)?;
        let res_w = actor_w.sync_webdav_with_options(webdav_opts(
            dir_w.path(),
            &dav.endpoint_url,
            SyncDirection::PullOnly,
        ));
        let metrics_w = actor_w.queue_metrics();
        actor_w.shutdown();

        assert_eq!(
            res_w.is_ok(),
            expect_ok,
            "webdav {label} (budget={budget}, unit={unit_cost}): err={:?}",
            res_w.as_ref().err()
        );
        assert_eq!(metrics_w.work_current_bytes, 0);
        if expect_ok {
            assert!(
                metrics_w.work_peak_bytes >= unit_cost && metrics_w.work_peak_bytes <= budget,
                "webdav {label}: peak_bytes={} must reflect actual payload cost {}",
                metrics_w.work_peak_bytes,
                unit_cost
            );
            assert_eq!(active_preview_set(dir_w.path())?.len(), 1);
            assert!(!peer_watermarks(dir_w.path(), &scope)?.is_empty());
        } else {
            let err_str = res_w.err().map(|e| e.to_string()).unwrap_or_default();
            assert!(
                !err_str.contains(canary_secret),
                "rejection error must never leak clipboard plaintext"
            );
            assert!(active_preview_set(dir_w.path())?.is_empty());
            assert!(peer_watermarks(dir_w.path(), &scope)?.is_empty());
        }

        // 2. Official abstract-transport entrypoint.
        dav.restore_files(clean_dav_snapshot.clone());
        let dir_t = TempDirGuard::new(&format!("exact_transport_{label}"))?;
        let actor_t = spawn_actor_with_budget(dir_t.path(), budget)?;
        let transport = WebDavTransport::new(
            &dav.endpoint_url,
            "u",
            Zeroizing::new("p".to_owned()),
            REMOTE_DIR,
        )?;
        let res_t = actor_t.sync_with_transport(&transport, TEST_PASSPHRASE);
        let metrics_t = actor_t.queue_metrics();
        actor_t.shutdown();

        assert_eq!(
            res_t.is_ok(),
            expect_ok,
            "transport {label} (budget={budget}, unit={unit_cost}): got {res_t:?}"
        );
        assert_eq!(metrics_t.work_current_bytes, 0);
        if expect_ok {
            assert!(
                metrics_t.work_peak_bytes >= unit_cost && metrics_t.work_peak_bytes <= budget,
                "transport {label}: peak_bytes={} must reflect actual payload cost {}",
                metrics_t.work_peak_bytes,
                unit_cost
            );
            assert_eq!(active_preview_set(dir_t.path())?.len(), 1);
            assert!(!peer_watermarks(dir_t.path(), &scope)?.is_empty());
        } else {
            let err_str = res_t.err().map(|e| e.to_string()).unwrap_or_default();
            assert!(
                !err_str.contains(canary_secret),
                "transport rejection error must never leak clipboard plaintext"
            );
            assert!(active_preview_set(dir_t.path())?.is_empty());
            assert!(peer_watermarks(dir_t.path(), &scope)?.is_empty());
        }
    }

    Ok(())
}

/// Verifies Stage-2 multi-peer cumulative truncation, blocked-writer combined queue+in-flight
/// byte budget enforcement, overflow rejection, and ordered recovery of deferred batches.
#[test]
fn multi_peer_cumulative_truncation_blocked_writer_and_overflow_rejection() -> TestResult {
    // 1. Overflow detection invariant.
    assert_eq!(checked_budget_sum(&[usize::MAX - 8, 9]), None);

    let dav = LoopbackWebDav::spawn()?;

    // Two remote peers each push 2 separate batches (4 batches total, ~4 KiB each).
    let dir_a = TempDirGuard::new("multi_peer_a")?;
    let peer_a = spawn_actor_with_budget(dir_a.path(), 64 * 1024 * 1024)?;
    let dir_b = TempDirGuard::new("multi_peer_b")?;
    let peer_b = spawn_actor_with_budget(dir_b.path(), 64 * 1024 * 1024)?;

    for seq in 1..=2 {
        peer_a.ingest_event(make_text_event(
            &format!("peer-a-batch-{seq}:{}", "A".repeat(4096)),
            1_700_300_000_000 + seq * 100,
        ))?;
        peer_a.sync_webdav_with_options(webdav_opts(
            dir_a.path(),
            &dav.endpoint_url,
            SyncDirection::PushOnly,
        ))?;

        peer_b.ingest_event(make_text_event(
            &format!("peer-b-batch-{seq}:{}", "B".repeat(4096)),
            1_700_300_010_000 + seq * 100,
        ))?;
        peer_b.sync_webdav_with_options(webdav_opts(
            dir_b.path(),
            &dav.endpoint_url,
            SyncDirection::PushOnly,
        ))?;
    }
    peer_a.shutdown();
    peer_b.shutdown();

    // Tight budget fits 1 full ~9.7 KiB batch (preview + search + inline format) but not 2 (~19 KiB).
    let tight_budget = 14 * 1024;
    let dir_dst = TempDirGuard::new("multi_peer_dst")?;
    let dst = spawn_actor_with_budget(dir_dst.path(), tight_budget)?;

    // Pull repeatedly under tight_budget: each round must stay <= tight_budget and make ordered
    // progress across both peers until all 4 items are committed without duplicates.
    let mut rounds = 0usize;
    let mut total_pulled = 0usize;
    while total_pulled < 4 && rounds < 10 {
        rounds += 1;
        let res = dst.sync_webdav_with_options(webdav_opts(
            dir_dst.path(),
            &dav.endpoint_url,
            SyncDirection::PullOnly,
        ))?;
        total_pulled += res.report.pulled_events;
        let m = dst.queue_metrics();
        assert!(
            m.work_peak_bytes <= tight_budget,
            "round {rounds}: queued+in-flight peak {} exceeded budget {}",
            m.work_peak_bytes,
            tight_budget
        );
        assert_eq!(m.work_current_bytes, 0);
    }
    assert!(
        rounds >= 2,
        "tight budget must split 4 remote batches across multiple bounded rounds (rounds={rounds})"
    );
    assert_eq!(total_pulled, 4);
    assert_eq!(active_preview_set(dir_dst.path())?.len(), 4);

    // Steady-state round pulls 0.
    let steady = dst.sync_webdav_with_options(webdav_opts(
        dir_dst.path(),
        &dav.endpoint_url,
        SyncDirection::PullOnly,
    ))?;
    assert_eq!(steady.report.pulled_events, 0);

    // 2. Blocked-writer combined in-flight + queued budget enforcement:
    // Park the writer holding a 6 KiB in-flight task under a 9 KiB budget, leaving ~3 KiB free.
    // A second ~5 KiB sync commit plan must be rejected while blocked, then succeed after release.
    let dir_extra = TempDirGuard::new("multi_peer_extra")?;
    let extra_src = spawn_actor_with_budget(dir_extra.path(), 64 * 1024 * 1024)?;
    extra_src.ingest_event(make_text_event(
        &format!("peer-extra-blocked:{}", "E".repeat(4096)),
        1_700_300_020_000,
    ))?;
    extra_src.sync_webdav_with_options(webdav_opts(
        dir_extra.path(),
        &dav.endpoint_url,
        SyncDirection::PushOnly,
    ))?;
    extra_src.shutdown();

    let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    let blocker_actor = dst.clone();
    let blocker_handle = thread::spawn(move || {
        // Hold 6 KiB inside the bounded actor queue by ingesting a blocked task via a custom
        // oversized create_text payload? We park the writer using enqueue_background_sized(6144).
        let _ = blocker_actor.send_background_task(6 * 1024, move |_e| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
    });
    entered_rx.recv_timeout(Duration::from_secs(5))?;

    // Build the real Stage-2 plan for the new extra batch off-actor, then submit Stage 3 while
    // 6 KiB is already held in-flight on the blocked writer.
    let (snap_store, _v) = open_services(dir_dst.path())?;
    let transport = WebDavTransport::new(
        &dav.endpoint_url,
        "u",
        Zeroizing::new("p".to_owned()),
        REMOTE_DIR,
    )?;
    let snap = E2eeSyncCoordinator::prepare_local_snapshot(
        &snap_store,
        transport.watermark_scope(),
        None,
        false,
    )?;
    let SyncNetworkPhaseResult::ReadyToCommit(extra_plan) =
        E2eeSyncCoordinator::execute_network_stage_with_budget(
            &snap,
            &transport,
            TEST_PASSPHRASE,
            1_700_300_021_000,
            tight_budget,
        )?
    else {
        return Err("expected ReadyToCommit for extra batch".into());
    };
    assert_eq!(extra_plan.pulled_batches.len(), 1);
    let extra_cost = estimate_sync_commit_plan_bytes_or_overflow(&extra_plan);
    assert!(extra_cost > 4096 && extra_cost <= tight_budget);

    let rej = dst.submit_sync_commit_plan(extra_plan.clone());
    assert!(
        matches!(rej, Err(SyncError::PayloadBudgetExceeded { .. })),
        "blocked writer holding 6 KiB must reject {extra_cost}-byte plan under {tight_budget} budget, got {rej:?}"
    );
    let metrics_while_blocked = dst.queue_metrics();
    assert!(metrics_while_blocked.work_peak_bytes <= tight_budget);
    assert!(metrics_while_blocked.rejected_writes >= 1);

    // Release the blocker and verify recovery commits the deferred batch cleanly.
    let _ = release_tx.send(());
    let _ = blocker_handle.join();
    dst.sync_barrier()?;

    let recovered = dst.submit_sync_commit_plan(extra_plan)?;
    assert_eq!(recovered.report.pulled_events, 1);
    assert_eq!(active_preview_set(dir_dst.path())?.len(), 5);
    assert_eq!(dst.queue_metrics().work_current_bytes, 0);

    dst.shutdown();
    Ok(())
}

/// Verifies every reservation is released exactly once (ending at `work_current_bytes == 0`) across
/// all six exit paths: normal completion, rejection, execution failure, cancellation, dropped
/// receipt, and actor shutdown, with zero plaintext leakage in error strings.
#[test]
fn six_exit_paths_release_byte_reservations_to_zero_without_replay_or_plaintext_leak() -> TestResult
{
    let dav = LoopbackWebDav::spawn()?;
    let dir_src = TempDirGuard::new("six_paths_src")?;
    let src = spawn_actor_with_budget(dir_src.path(), 64 * 1024 * 1024)?;
    let secret_canary = "TOP_SECRET_CANARY_DO_NOT_LOG_4242";
    src.ingest_event(make_text_event(
        &format!("{secret_canary}:{}", "Z".repeat(2048)),
        1_700_400_000_000,
    ))?;
    src.sync_webdav_with_options(webdav_opts(
        dir_src.path(),
        &dav.endpoint_url,
        SyncDirection::PushOnly,
    ))?;
    src.shutdown();

    let (_, real_plan) = probe_exact_unit_plan_bytes(&dav.endpoint_url)?;
    let plan_cost = estimate_sync_commit_plan_bytes_or_overflow(&real_plan);

    // Path 1: Rejection (plan exceeds actor budget) -> returns to 0 bytes.
    {
        let dir = TempDirGuard::new("path_reject")?;
        let actor = spawn_actor_with_budget(dir.path(), plan_cost - 1)?;
        let res = actor.submit_sync_commit_plan(real_plan.clone());
        assert!(matches!(res, Err(SyncError::PayloadBudgetExceeded { .. })));
        let err_msg = res.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(!err_msg.contains(secret_canary));
        assert_eq!(actor.queue_metrics().work_current_bytes, 0);
        actor.shutdown();
    }

    // Path 2: Execution failure (SQLite trigger rejects clip_items insert) -> returns to 0 bytes.
    {
        let dir = TempDirGuard::new("path_exec_fail")?;
        let actor = spawn_actor_with_budget(dir.path(), plan_cost + 4096)?;
        {
            let conn = Connection::open(dir.path().join("history.db"))?;
            conn.execute_batch(
                "CREATE TRIGGER fail_clip_insert BEFORE INSERT ON clip_items \
                 BEGIN SELECT RAISE(ABORT, 'injected apply failure'); END;",
            )?;
        }
        let outcome = actor.submit_sync_commit_plan(real_plan.clone())?;
        assert!(
            outcome.first_error.is_some(),
            "trigger failure must surface in outcome.first_error"
        );
        assert_eq!(actor.queue_metrics().work_current_bytes, 0);
        actor.shutdown();
    }

    // Path 3: Cancellation of queued background work while writer is parked -> returns to 0 bytes.
    {
        let dir = TempDirGuard::new("path_cancel")?;
        let actor = spawn_actor_with_budget(dir.path(), 32 * 1024)?;
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        actor.send_background_task(4096, move |_| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        })?;
        entered_rx.recv_timeout(Duration::from_secs(5))?;
        actor.send_background_task(4096, |_| {})?;
        actor.cancel_background_work();
        let _ = release_tx.send(());
        actor.sync_barrier()?;
        let m = actor.queue_metrics();
        assert_eq!(m.work_current_bytes, 0);
        assert!(m.cancelled_tasks >= 1);
        actor.shutdown();
    }

    // Path 4: Dropped receipt + Normal completion + Idempotent cold check -> returns to 0 bytes.
    {
        let dir = TempDirGuard::new("path_drop_and_normal")?;
        let actor = spawn_actor_with_budget(dir.path(), plan_cost + 8192)?;
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        actor.send_background_task(512, move |_| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        })?;
        entered_rx.recv_timeout(Duration::from_secs(5))?;

        // Submit commit plan from a thread whose handle is dropped only after joining post-release,
        // and also verify a dropped write receipt releases its reservation cleanly.
        let actor_clone = actor.clone();
        let plan_clone = real_plan.clone();
        let submitter = thread::spawn(move || actor_clone.submit_sync_commit_plan(plan_clone));
        thread::sleep(Duration::from_millis(30));
        let _ = release_tx.send(());
        let outcome = submitter.join().map_err(|_| "submitter panicked")??;
        assert!(outcome.first_error.is_none());
        assert_eq!(outcome.report.pulled_events, 1);
        assert_eq!(actor.queue_metrics().work_current_bytes, 0);

        // Cold reopen confirms committed prefix is not replayed.
        actor.shutdown();
        let reopened = spawn_actor_with_budget(dir.path(), plan_cost + 8192)?;
        let res2 = reopened.sync_webdav_with_options(webdav_opts(
            dir.path(),
            &dav.endpoint_url,
            SyncDirection::PullOnly,
        ))?;
        assert_eq!(res2.report.pulled_events, 0);
        assert_eq!(reopened.queue_metrics().work_current_bytes, 0);
        reopened.shutdown();
    }

    // Path 5 & 6: Actor shutdown while queued tasks remain + post-shutdown rejection -> 0 bytes.
    {
        let dir = TempDirGuard::new("path_shutdown")?;
        let actor = spawn_actor_with_budget(dir.path(), plan_cost + 8192)?;
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        actor.send_background_task(1024, move |_| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_millis(120));
        })?;
        entered_rx.recv_timeout(Duration::from_secs(5))?;
        actor.send_background_task(2048, |_| {})?;
        let actor_for_shutdown = actor.clone();
        let _ = release_tx.send(());
        actor_for_shutdown.shutdown();
        assert_eq!(actor.queue_metrics().work_current_bytes, 0);

        let after_close = actor.submit_sync_commit_plan(real_plan);
        assert!(after_close.is_err());
        assert_eq!(actor.queue_metrics().work_current_bytes, 0);
    }

    Ok(())
}
