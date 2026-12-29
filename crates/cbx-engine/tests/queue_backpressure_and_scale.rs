//! Backpressure, priority control preemption, cancellation, ordered shutdown, and 10k/100k
//! mixed-corpus bounded-memory integration tests for [`CoreEngineActor`] and [`HotIndex`].

mod common;
#[path = "common/services.rs"]
mod services;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use cbx_domain::{
    AppConfig, CapturedClipboardEvent, ClipItemId, ClipKind, ClipSummary, ClipboardPayload,
    FIRST_SCREEN_MAX_BYTES, FIRST_SCREEN_MAX_ITEMS, FilterTab, QueryGeneration, QueryOutcome,
    QueryRejectReason, QueryRequest, SmartSubtype, ViewFilterState, ViewInstanceId,
};
use cbx_engine::hot_index::{DEFAULT_HOT_INDEX_MAX_BYTES, DEFAULT_HOT_INDEX_SOFT_CAP, HotIndex};
use cbx_engine::{CoreEngine, CoreEngineActor, EngineCommand, EngineQueueLimits};
use common::TempDirGuard;
use services::open_services;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn make_text_event(text: &str, app: &str, ts_ms: i64) -> CapturedClipboardEvent {
    CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: text.to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some(app.to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: ts_ms,
    }
}

#[test]
fn counterexample_full_work_queue_never_blocks_control_preempts_cancel_and_drains_accepted_writes()
-> TestResult {
    let dir = TempDirGuard::new("q04_backpressure_control")?;
    let (store, vault) = open_services(dir.path())?;
    let engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
    let limits = EngineQueueLimits {
        control_capacity: 16,
        work_capacity: 8,
        work_max_bytes: 256 * 1024,
    };
    let actor = CoreEngineActor::spawn_with_limits(engine, limits)?;

    // Unlock vault so we can verify priority `lock_vault` preempts a saturated work queue.
    actor.init_vault_with_passphrase(b"correct-horse-battery", false)?;
    assert!(actor.current_snapshot().vault_unlocked);

    // Pause the single-writer engine thread behind a controlled barrier.
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let entered_w = Arc::clone(&entered);
    let release_w = Arc::clone(&release);
    actor.send(EngineCommand::Task(Box::new(move |_| {
        entered_w.wait();
        release_w.wait();
    })))?;
    entered.wait();

    // Fill the bounded work queue (`work_capacity = 8`):
    // - 4 accepted InteractiveWrites (each must finish with an explicit terminal reply on shutdown)
    // - 4 queued BackgroundWork tasks (must be skipped once CancelBackground / Shutdown fires)
    let mut write_handles = Vec::new();
    for i in 0..4 {
        let actor_c = actor.clone();
        let (enqueued_tx, enqueued_rx) = crossbeam_channel::bounded::<()>(1);
        write_handles.push(thread::spawn(move || {
            let _ = enqueued_tx.send(());
            actor_c.ingest_event(make_text_event(
                &format!("accepted-write-{i}"),
                "Editor",
                1_700_000_000_000 + i,
            ))
        }));
        enqueued_rx.recv_timeout(Duration::from_secs(2))?;
    }
    // Wait briefly until all 4 interactive writes are parked inside the bounded work channel.
    let wait_start = Instant::now();
    while actor.queue_metrics().work_current_depth < 4
        && wait_start.elapsed() < Duration::from_secs(2)
    {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(actor.queue_metrics().work_current_depth, 4);

    let bg_executed = Arc::new(AtomicUsize::new(0));
    for _ in 0..4 {
        let counter = Arc::clone(&bg_executed);
        actor.send_background_task(1024, move |_| {
            counter.fetch_add(1, Ordering::AcqRel);
        })?;
    }
    assert_eq!(actor.queue_metrics().work_current_depth, 8);

    // Queue is now full (`8 / 8`): verify non-blocking rejections for query, write, and background.
    let q_start = Instant::now();
    let q_outcome = actor.execute_query(QueryRequest {
        view_id: ViewInstanceId(1),
        query_gen: QueryGeneration(1),
        filter: ViewFilterState {
            active_tab: FilterTab::All,
            active_group_id: None,
            search_query: "blocked".to_owned(),
            active_app: None,
            limit: 50,
        },
        expected_dataset_epoch: None,
        expected_privacy_epoch: None,
        expected_vault_epoch: None,
    });
    assert!(
        q_start.elapsed() < Duration::from_millis(100),
        "full queue query must reject immediately without blocking"
    );
    assert_eq!(
        q_outcome,
        QueryOutcome::RejectedNotEnqueued {
            reason: QueryRejectReason::QueueFull,
        }
    );

    let w_rejected = actor.ingest_event(make_text_event("overflow-write", "Editor", 1_700_000_100));
    assert!(
        w_rejected.is_err(),
        "overflow write must return explicit Err"
    );

    let bg_rejected = actor.send_background_task(512, |_| {});
    assert!(
        bg_rejected.is_err(),
        "overflow background task must return explicit Err"
    );

    // While the work queue is 100% saturated, control actions (lock_vault, hide, cancel) must
    // complete non-blockingly and immediately revoke vault visibility.
    let ctrl_start = Instant::now();
    actor.lock_vault()?;
    actor.set_ui_visible(false);
    actor.cancel_background_work();
    let ctrl_elapsed = ctrl_start.elapsed();
    assert!(
        ctrl_elapsed < Duration::from_millis(100),
        "control actions blocked for {ctrl_elapsed:?} on saturated work queue"
    );
    assert!(
        !actor.current_snapshot().vault_unlocked,
        "priority lock_vault must immediately revoke vault_unlocked on the read handle"
    );

    // Release the writer barrier and immediately trigger ordered shutdown.
    let shutdown_start = Instant::now();
    let release_thread = thread::spawn(move || {
        release.wait();
    });
    actor.shutdown();
    let shutdown_elapsed = shutdown_start.elapsed();
    let _ = release_thread.join();

    // Every already-accepted interactive write must have received a clean `Ok(Some(id))` reply
    // and persisted into SQLite before the actor thread exited.
    let mut accepted_ids = Vec::new();
    for handle in write_handles {
        let res = handle.join().map_err(|_| "write thread panicked")??;
        let id = res.ok_or("expected accepted write to persist a ClipItemId")?;
        accepted_ids.push(id);
    }
    assert_eq!(accepted_ids.len(), 4);
    assert_eq!(store.clips().total_count()?, 4);

    // Cancelled low-priority background tasks must have been skipped (0 executed).
    assert_eq!(
        bg_executed.load(Ordering::Acquire),
        0,
        "cancelled background work must not run after cancel/shutdown"
    );

    let metrics = actor.queue_metrics();
    assert!(metrics.work_peak_depth <= limits.work_capacity);
    assert!(metrics.work_peak_bytes <= limits.work_max_bytes);
    assert!(metrics.rejected_queries >= 1);
    assert!(metrics.rejected_writes >= 1);
    assert!(metrics.rejected_background >= 1);
    assert!(metrics.cancelled_tasks >= 4);
    assert!(metrics.completed_writes >= 4);
    eprintln!(
        "Q04 backpressure metrics: peak_depth={}/{}, peak_bytes={}/{}, rejected=(q:{},w:{},bg:{}), cancelled={}, completed_writes={}, ctrl={ctrl_elapsed:?}, shutdown={shutdown_elapsed:?}",
        metrics.work_peak_depth,
        metrics.work_capacity,
        metrics.work_peak_bytes,
        metrics.work_max_bytes,
        metrics.rejected_queries,
        metrics.rejected_writes,
        metrics.rejected_background,
        metrics.cancelled_tasks,
        metrics.completed_writes,
    );
    Ok(())
}

#[test]
fn counterexample_byte_budget_rejects_oversized_enqueue_without_blocking() -> TestResult {
    let dir = TempDirGuard::new("q04_byte_budget")?;
    let (store, vault) = open_services(dir.path())?;
    let engine = CoreEngine::new(store, vault, AppConfig::default())?;
    let limits = EngineQueueLimits {
        control_capacity: 8,
        work_capacity: 64,
        work_max_bytes: 16 * 1024,
    };
    let actor = CoreEngineActor::spawn_with_limits(engine, limits)?;
    let ran = Arc::new(AtomicBool::new(false));
    let ran_c = Arc::clone(&ran);

    // Enqueueing a 32 KiB task against a 16 KiB queue byte budget must reject immediately.
    let res = actor.send_background_task(32 * 1024, move |_| {
        ran_c.store(true, Ordering::Release);
    });
    assert!(res.is_err());
    assert!(!ran.load(Ordering::Acquire));
    assert_eq!(actor.queue_metrics().rejected_background, 1);
    assert!(actor.queue_metrics().work_peak_bytes <= limits.work_max_bytes);
    actor.shutdown();
    Ok(())
}

#[test]
fn scale_hot_index_10k_issue77_and_100k_mixed_corpus_stays_strictly_bounded() {
    let make_row = |i: usize| -> cbx_storage::SearchCandidate {
        let (kind, subtype, text, pinyin) = match i % 4 {
            0 => (
                ClipKind::Text,
                SmartSubtype::Plain,
                format!("中文剪贴板条目 #{i} 项目需求讨论与验收记录"),
                format!("zhongwenjiantieban #{i} xiangmuxuqiutaolun"),
            ),
            1 => (
                ClipKind::Text,
                SmartSubtype::Url,
                format!(
                    "https://example.org/docs/v3/item-{i}?ref=benchmark&page={}",
                    i % 50
                ),
                String::new(),
            ),
            2 => (
                ClipKind::Text,
                SmartSubtype::Code,
                format!("fn compute_metric_{i}(x: u64) -> u64 {{ x.saturating_add({i}) }}"),
                String::new(),
            ),
            _ => (
                ClipKind::Image,
                SmartSubtype::Plain,
                format!("Screenshot 1920x1080 #{i} PNG"),
                String::new(),
            ),
        };
        let summary = ClipSummary {
            id: ClipItemId((i + 1) as i64),
            content_hash: format!("hash-{i:08x}"),
            kind,
            subtype,
            detected_lang: None,
            preview_text: text.clone(),
            alias: String::new(),
            ocr_text: String::new(),
            thumb_ref: (kind == ClipKind::Image).then(|| format!("thumb-{i:08x}")),
            source_app_name: Some(
                if i.is_multiple_of(2) {
                    "Code"
                } else {
                    "Browser"
                }
                .to_owned(),
            ),
            is_favorite: i.is_multiple_of(500),
            pin_order: (i < 5).then_some(i as i64 + 1),
            group_id: None,
            use_count: (i % 10) as u32,
            byte_size: text.len() as u64,
            meta_json: "{}".to_owned(),
            created_at_ms: 1_700_000_000_000 + i as i64,
            updated_at_ms: 1_700_000_000_000 + i as i64,
            sync_uuid: format!("uuid-{i:08x}"),
            derived_text: None,
            has_native_formats: false,
            tags: Vec::new(),
            match_snippet: None,
        };
        cbx_storage::SearchCandidate {
            summary,
            search_text: text,
            pinyin_index: pinyin,
            paste_count: (i % 10) as u32,
            last_pasted_at_ms: None,
            paste_apps_json: "{}".to_owned(),
        }
    };

    let mut index = HotIndex::from_candidates_with_byte_budget(
        Vec::new(),
        0,
        DEFAULT_HOT_INDEX_SOFT_CAP,
        DEFAULT_HOT_INDEX_MAX_BYTES,
    );

    // 1. Issue #77 standalone scale checkpoint (10,000 mixed items).
    let t_10k = Instant::now();
    for i in 0..10_000 {
        index.upsert(make_row(i));
    }
    index.set_total_db_count(10_000);
    let elapsed_10k = t_10k.elapsed();
    let len_10k = index.len();
    let bytes_10k = index.resident_bytes();
    assert!(len_10k <= DEFAULT_HOT_INDEX_SOFT_CAP + 64);
    assert!(bytes_10k <= DEFAULT_HOT_INDEX_MAX_BYTES);

    // 2. Full v3 Q4 scale checkpoint (100,000 mixed items total).
    let t_100k = Instant::now();
    for i in 10_000..100_000 {
        index.upsert(make_row(i));
    }
    index.set_total_db_count(100_000);
    let elapsed_100k = t_100k.elapsed();
    let len_100k = index.len();
    let bytes_100k = index.resident_bytes();
    assert!(
        len_100k <= DEFAULT_HOT_INDEX_SOFT_CAP + 256,
        "100k mixed corpus hot index grew unbounded: len={len_100k}"
    );
    assert!(
        bytes_100k <= DEFAULT_HOT_INDEX_MAX_BYTES,
        "100k mixed corpus exceeded 32 MiB resident byte budget: bytes={bytes_100k}"
    );

    // Verify bounded first-screen projection stays <= 40 items & <= 128 KiB at 100k total count.
    let top_rows = index.query(
        FilterTab::All,
        None,
        "",
        false,
        cbx_engine::search::SearchContext {
            active_app: None,
            now_ms: 1_700_001_000_000,
        },
        FIRST_SCREEN_MAX_ITEMS,
    );
    let proj = cbx_domain::FirstScreenProjection::build_bounded(
        cbx_domain::DatasetEpoch(1),
        cbx_domain::VaultEpoch(1),
        cbx_domain::PrivacyEpoch(1),
        cbx_domain::DataRevision(100_000),
        cbx_domain::ProjectionRevision(100_000),
        top_rows
            .iter()
            .map(|r| cbx_domain::project_summary_for_first_screen(r, None)),
        index.total_db_count(),
        Arc::from([]),
        Arc::from([]),
        cbx_domain::PendingEvictionStats::default(),
        false,
        false,
        false,
    );
    assert!(proj.clips.len() <= FIRST_SCREEN_MAX_ITEMS);
    assert!(proj.projected_bytes <= FIRST_SCREEN_MAX_BYTES);
    assert_eq!(proj.total_clip_count, 100_000);

    eprintln!(
        "Q04 scale check: issue77_10k=(len:{len_10k}, bytes:{bytes_10k}, elapsed:{elapsed_10k:?}) | full_100k=(len:{len_100k}, bytes:{bytes_100k}, elapsed:{elapsed_100k:?}) | first_screen=(rows:{}, bytes:{})",
        proj.clips.len(),
        proj.projected_bytes
    );
}

#[test]
fn saturated_control_queue_cannot_extend_the_checkpoint_deadline() -> TestResult {
    let dir = TempDirGuard::new("checkpoint_deadline")?;
    let (store, vault) = open_services(dir.path())?;
    let engine = CoreEngine::new(store, vault, AppConfig::default())?;
    let actor = CoreEngineActor::spawn_with_limits(
        engine,
        EngineQueueLimits {
            control_capacity: 4,
            ..Default::default()
        },
    )?;
    let (started, ready) = crossbeam_channel::bounded(1);
    let (release, blocked) = crossbeam_channel::bounded(1);
    actor.send(EngineCommand::Task(Box::new(move |_| {
        let _ = started.send(());
        let _ = blocked.recv_timeout(Duration::from_secs(8));
    })))?;
    ready.recv_timeout(Duration::from_secs(2))?;
    for _ in 0..4 {
        actor.cancel_background_work();
    }
    let request = actor.clone();
    let (done, receipt) = crossbeam_channel::bounded(1);
    let caller = thread::spawn(move || {
        request.checkpoint_wal_truncate();
        let _ = done.send(());
    });
    let result = receipt.recv_timeout(Duration::from_millis(2500));
    release.send(())?;
    caller.join().map_err(|_| "checkpoint thread panicked")?;
    actor.shutdown();
    assert!(result.is_ok(), "checkpoint blocked on full control channel");
    Ok(())
}
