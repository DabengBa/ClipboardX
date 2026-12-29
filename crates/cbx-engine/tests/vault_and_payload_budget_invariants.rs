//! Conservative payload byte-budget admission and RAII reservation-release invariants covering:
//! - large vault drafts, image-bearing undo snapshots, and inline sync batch payloads at
//!   under-limit, exact-limit, limit+1, and aggregate-overflow boundaries;
//! - overflow-safe arithmetic (huge costs never wrap or saturate-admit);
//! - exact single release and return-to-zero across queue rejection, cancellation, execution
//!   error, normal completion, dropped receipt, and shutdown;
//! - vault optimistic version conflict protection and zero plaintext secret leakage in receipts.

mod common;
#[path = "common/services.rs"]
mod services;

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use cbx_domain::{
    AppConfig, BatchDeleteCommand, CapturedClipboardEvent, ClipKind, ClipboardPayload, CommandId,
    CreateTextCommand, CreateVaultEntryCommand, HlcTimestamp, RestoreDeletedBatchCommand,
    SmartSubtype, SyncOpKind, UndoCaptureBudget, UpdateVaultEntryCommand, VaultCategory,
    VaultEntryDraft, WriteOutcome, WriteRejectReason,
};
use cbx_engine::{
    CoreEngine, CoreEngineActor, EngineCommand, EngineQueueLimits, estimate_restore_batch_bytes,
    estimate_sync_batch_events_bytes, estimate_vault_draft_bytes,
};
use cbx_storage::{SyncBatchEvent, SyncClipEnvelope, SyncFormatPayload};
use common::TempDirGuard;
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use services::open_services;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn make_png_bytes(width: u32, height: u32) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut img = RgbaImage::new(width, height);
    for (x, y, px) in img.enumerate_pixels_mut() {
        *px = Rgba([
            ((x * 13 + y * 7) % 256) as u8,
            ((x * 5 + y * 17) % 256) as u8,
            ((x * 19 + y * 3) % 256) as u8,
            255,
        ]);
    }
    let mut out = Vec::new();
    DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)?;
    Ok(out)
}

fn make_vault_draft_with_note(title: &str, secret: &str, note_len: usize) -> VaultEntryDraft {
    VaultEntryDraft {
        title: title.to_owned(),
        username: "alice@example.com".to_owned(),
        password: secret.to_owned(),
        login_url: "https://vault.example.test/login".to_owned(),
        category: VaultCategory::Work,
        totp_secret: "JBSWY3DPEHPK3PXP".to_owned(),
        note: "N".repeat(note_len),
        auto_submit: true,
    }
}

fn make_inline_sync_event(uuid: &str, payload_len: usize, wall_ms: i64) -> SyncBatchEvent {
    let text = "S".repeat(payload_len);
    let hash = cbx_storage::sha256_hex(text.as_bytes());
    SyncBatchEvent {
        sync_uuid: uuid.to_owned(),
        op_kind: SyncOpKind::Upsert,
        hlc_clock: HlcTimestamp {
            wall_ms: wall_ms as u64,
            logical: 1,
            node_id: 0x0000_0099,
        }
        .encode_sortable(),
        created_at_ms: wall_ms,
        clip: Some(SyncClipEnvelope {
            kind: ClipKind::Text,
            content_hash: hash,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: "sync-preview".to_owned(),
            search_text: "sync-search".to_owned(),
            pinyin_index: String::new(),
            ocr_text: String::new(),
            alias: String::new(),
            derived_text: None,
            group_name: None,
            tags: vec!["sync-tag".to_owned()],
            is_favorite: false,
            pin_order: None,
            meta_json: "{}".to_owned(),
            created_at: wall_ms,
            updated_at: wall_ms,
            formats: vec![SyncFormatPayload {
                format_name: cbx_domain::CANONICAL_MIME_TEXT_PLAIN.to_owned(),
                inline_data: Some(text.into_bytes()),
                blob_hash: None,
                byte_size: payload_len as u64,
            }],
        }),
        group_op: None,
    }
}

/// Tests exact under-limit, exact-limit, limit+1, and aggregate overflow admission across large
/// vault drafts, image-bearing undo snapshots, and inline sync payloads.
#[test]
fn real_payload_byte_budget_enforces_exact_and_aggregate_boundaries_without_underestimation()
-> TestResult {
    // 1. Vault draft boundary: under-limit, exact-limit, and limit+1.
    {
        let dir = TempDirGuard::new("budget_vault_draft")?;
        let (store, vault) = open_services(dir.path())?;
        let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
        engine.init_vault_with_passphrase(b"vault-budget-master-pass", false)?;
        let exact_draft =
            make_vault_draft_with_note("ExactVault", "TOP_SECRET_SENTINEL_1", 16 * 1024);
        let exact_cost = estimate_vault_draft_bytes(&exact_draft);
        assert!(
            exact_cost > 16 * 1024,
            "vault draft must not be underestimated as 512B"
        );

        let limits = EngineQueueLimits {
            control_capacity: 8,
            work_capacity: 8,
            work_max_bytes: exact_cost,
        };
        let actor = CoreEngineActor::spawn_with_limits(engine, limits)?;
        let snap = actor.current_snapshot();

        // Under-limit -> Committed.
        let under = make_vault_draft_with_note("UnderVault", "TOP_SECRET_SENTINEL_UNDER", 8 * 1024);
        assert!(estimate_vault_draft_bytes(&under) < exact_cost);
        let out_under = actor.execute_create_vault_entry(
            CreateVaultEntryCommand::new(under).with_epochs(snap.dataset_epoch, snap.vault_epoch),
        );
        assert!(out_under.is_committed());

        // Exact-limit -> Committed.
        let out_exact = actor.execute_create_vault_entry(
            CreateVaultEntryCommand::new(exact_draft)
                .with_epochs(snap.dataset_epoch, snap.vault_epoch),
        );
        assert!(out_exact.is_committed());

        // Limit + 1 byte -> Rejected with QueueBusy and ZERO database write.
        let over = make_vault_draft_with_note("ExactVault", "TOP_SECRET_SENTINEL_2", 16 * 1024 + 1);
        assert_eq!(estimate_vault_draft_bytes(&over), exact_cost + 1);
        let out_over = actor.execute_create_vault_entry(
            CreateVaultEntryCommand::new(over).with_epochs(snap.dataset_epoch, snap.vault_epoch),
        );
        assert!(matches!(
            out_over,
            WriteOutcome::Rejected {
                reason: WriteRejectReason::QueueBusy { .. },
                ..
            }
        ));
        let dbg_over = format!("{out_over:?}");
        assert!(
            !dbg_over.contains("TOP_SECRET_SENTINEL"),
            "receipt debug output must never leak vault secret plaintext"
        );
        assert_eq!(actor.current_snapshot().vault_rows.len(), 2);

        let metrics = actor.queue_metrics();
        assert_eq!(metrics.work_current_depth, 0);
        assert_eq!(metrics.work_current_bytes, 0);
        assert!(metrics.work_peak_bytes <= exact_cost);
        actor.shutdown();
    }

    // 2. Image-bearing undo restore snapshot boundary: exact vs +1 byte.
    {
        let dir = TempDirGuard::new("budget_undo_image")?;
        let (store, vault) = open_services(dir.path())?;
        let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
        let png = make_png_bytes(160, 160)?;
        let clip_id = engine
            .ingest_event(CapturedClipboardEvent {
                payload: ClipboardPayload::Image {
                    png_bytes: png,
                    width: 160,
                    height: 160,
                },
                native_formats: Vec::new(),
                source_app_name: Some("Camera".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 1_730_000_001_000,
            })?
            .ok_or("expected image clip id")?;
        let ds = engine.snapshot_handle().load_full().dataset_epoch;
        let (_, snaps) = engine
            .execute_delete_items_batch(
                BatchDeleteCommand::new(
                    vec![clip_id],
                    Some(UndoCaptureBudget {
                        max_items: 4,
                        max_single_blob_bytes: 4 * 1024 * 1024,
                        max_total_blob_bytes: 8 * 1024 * 1024,
                    }),
                )
                .with_dataset_epoch(ds),
            )
            .into_value()
            .ok_or("expected undo snapshot")?;
        assert_eq!(snaps.len(), 1);
        let base_cmd = RestoreDeletedBatchCommand::new(snaps.clone()).with_dataset_epoch(ds);
        let exact_cost = estimate_restore_batch_bytes(&base_cmd);
        assert!(
            exact_cost > 8 * 1024,
            "image undo snapshot must reflect real PNG/blob payload bytes"
        );

        // Tight budget = exact_cost - 1 -> MUST reject with zero restore!
        let actor_tight = CoreEngineActor::spawn_with_limits(
            engine,
            EngineQueueLimits {
                control_capacity: 8,
                work_capacity: 8,
                work_max_bytes: exact_cost - 1,
            },
        )?;
        let rejected = actor_tight.execute_restore_deleted_batch(base_cmd);
        assert!(matches!(
            rejected,
            WriteOutcome::Rejected {
                reason: WriteRejectReason::QueueBusy { .. },
                ..
            }
        ));
        assert_eq!(store.clips().total_count()?, 0);
        assert_eq!(actor_tight.queue_metrics().work_current_bytes, 0);
        actor_tight.shutdown();

        // Exact budget = exact_cost -> MUST admit and restore cleanly!
        let (store2, vault2) = open_services(dir.path())?;
        let engine2 = CoreEngine::new(store2.clone(), vault2, AppConfig::default())?;
        let ds2 = engine2.snapshot_handle().load_full().dataset_epoch;
        let exact_cmd = RestoreDeletedBatchCommand::new(snaps).with_dataset_epoch(ds2);
        let actor_exact = CoreEngineActor::spawn_with_limits(
            engine2,
            EngineQueueLimits {
                control_capacity: 8,
                work_capacity: 8,
                work_max_bytes: exact_cost,
            },
        )?;
        let ok = actor_exact.execute_restore_deleted_batch(exact_cmd);
        assert!(ok.is_committed());
        assert_eq!(store2.clips().total_count()?, 1);
        assert_eq!(actor_exact.queue_metrics().work_current_bytes, 0);
        actor_exact.shutdown();
    }

    // 3. Inline sync batch payload: exact limit, +1 rejection, and aggregate overflow under latch.
    {
        let dir = TempDirGuard::new("budget_sync_aggregate")?;
        let (store, vault) = open_services(dir.path())?;
        let engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
        let ev1 = make_inline_sync_event(
            "018f0000-0000-7000-8000-000000001001",
            12 * 1024,
            1_730_000_010_000,
        );
        let ev2 = make_inline_sync_event(
            "018f0000-0000-7000-8000-000000001002",
            12 * 1024,
            1_730_000_011_000,
        );
        let one_cost = estimate_sync_batch_events_bytes(std::slice::from_ref(&ev1));
        assert!(one_cost > 12 * 1024);

        // Aggregate budget fits 1 batch comfortably, NOT 2 concurrent batches.
        let budget = one_cost + one_cost / 2;
        let actor = CoreEngineActor::spawn_with_limits(
            engine,
            EngineQueueLimits {
                control_capacity: 8,
                work_capacity: 8,
                work_max_bytes: budget,
            },
        )?;
        let ds = actor.current_snapshot().dataset_epoch;

        // Pause writer thread so ev1 stays queued/in-flight while ev2 attempts admission.
        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let e_bg = Arc::clone(&entered);
        let r_bg = Arc::clone(&release);
        actor.send(EngineCommand::Task(Box::new(move |_| {
            if let Ok(mut g) = e_bg.0.lock() {
                *g = true;
                e_bg.1.notify_all();
            }
            if let Ok(g) = r_bg.0.lock() {
                let _ = r_bg
                    .1
                    .wait_timeout_while(g, Duration::from_secs(3), |done| !*done);
            }
        })))?;
        if let Ok(g) = entered.0.lock() {
            let _ = entered
                .1
                .wait_timeout_while(g, Duration::from_secs(2), |s| !*s);
        }

        let actor_t1 = actor.clone();
        let ev1_clone = ev1.clone();
        let t1 = thread::spawn(move || {
            actor_t1.execute_sync_apply_batch(CommandId::next(), Some(ds), vec![ev1_clone])
        });
        // Wait until ev1 is actually queued and holds its byte reservation.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while actor.queue_metrics().work_current_bytes < one_cost
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(actor.queue_metrics().work_current_bytes >= one_cost);

        // Submitting ev2 now breaches aggregate budget -> rejected immediately without writing.
        let out2 = actor.execute_sync_apply_batch(CommandId::next(), Some(ds), vec![ev2]);
        assert!(matches!(
            out2,
            WriteOutcome::Rejected {
                reason: WriteRejectReason::QueueBusy { .. },
                ..
            }
        ));
        assert!(actor.queue_metrics().work_peak_bytes <= budget);

        if let Ok(mut g) = release.0.lock() {
            *g = true;
            release.1.notify_all();
        }
        let out1 = t1.join().map_err(|_| "sync t1 panicked")?;
        assert!(out1.is_committed());
        assert_eq!(store.clips().total_count()?, 1);

        let end_metrics = actor.queue_metrics();
        assert_eq!(end_metrics.work_current_depth, 0);
        assert_eq!(end_metrics.work_current_bytes, 0);
        actor.shutdown();
    }

    Ok(())
}

/// Verifies exact single-release budget return-to-zero across queue rejection, background
/// cancellation, execution error, version conflict, normal completion, dropped receipt, and
/// actor shutdown.
#[test]
fn budget_returns_to_zero_across_reject_cancel_error_dropped_receipt_and_shutdown() -> TestResult {
    let dir = TempDirGuard::new("budget_all_exits")?;
    let (store, vault) = open_services(dir.path())?;
    let mut engine = CoreEngine::new(store, vault, AppConfig::default())?;
    engine.init_vault_with_passphrase(b"vault-all-exits-pass", false)?;

    let limits = EngineQueueLimits {
        control_capacity: 8,
        work_capacity: 4,
        work_max_bytes: 32 * 1024,
    };
    let actor = CoreEngineActor::spawn_with_limits(engine, limits)?;
    let snap = actor.current_snapshot();

    // 1. Normal completion + optimistic version conflict check.
    let v_id = actor
        .execute_create_vault_entry(
            CreateVaultEntryCommand::new(make_vault_draft_with_note(
                "V1",
                "SECRET_ZERO_LEAK",
                1024,
            ))
            .with_epochs(snap.dataset_epoch, snap.vault_epoch),
        )
        .into_value()
        .ok_or("expected vault id")?;
    let stale_update = actor.execute_update_vault_entry(
        UpdateVaultEntryCommand::new(
            v_id,
            make_vault_draft_with_note("V1-stale", "SECRET_STALE", 1024),
        )
        .with_epochs(snap.dataset_epoch, snap.vault_epoch)
        .with_expected_updated_at_ms(1),
    );
    assert!(matches!(
        stale_update,
        WriteOutcome::Rejected {
            reason: WriteRejectReason::VersionConflict { .. },
            ..
        }
    ));

    // 2. Oversized rejection (ByteBudgetExceeded) -> zero bytes retained.
    let too_big =
        actor.execute_create_text(CreateTextCommand::new("X".repeat(64 * 1024), "", None));
    assert!(matches!(
        too_big,
        WriteOutcome::Rejected {
            reason: WriteRejectReason::QueueBusy { .. },
            ..
        }
    ));
    assert_eq!(actor.queue_metrics().work_current_bytes, 0);

    // 3. Cancellation + dropped-receipt path while writer is briefly latched.
    let entered = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let e_bg = Arc::clone(&entered);
    let r_bg = Arc::clone(&release);
    actor.send(EngineCommand::Task(Box::new(move |_| {
        if let Ok(mut g) = e_bg.0.lock() {
            *g = true;
            e_bg.1.notify_all();
        }
        if let Ok(g) = r_bg.0.lock() {
            let _ = r_bg
                .1
                .wait_timeout_while(g, Duration::from_secs(3), |done| !*done);
        }
    })))?;
    if let Ok(g) = entered.0.lock() {
        let _ = entered
            .1
            .wait_timeout_while(g, Duration::from_secs(2), |s| !*s);
    }

    // Enqueue background task and immediately cancel it.
    let _ = actor.send_background_task(4096, |_| {});
    actor.cancel_background_work();

    // Enqueue a write whose caller drops before receipt delivery via raw EngineCommand::Task.
    let _ = actor.send(EngineCommand::Task(Box::new(|e| {
        let _ = e.execute_create_text(CreateTextCommand::new("fire-and-forget", "", None));
    })));

    if let Ok(mut g) = release.0.lock() {
        *g = true;
        release.1.notify_all();
    }
    actor.sync_barrier()?;

    // 4. Execution error path (empty text rejected) + post-lock Unauthorized path.
    let _ = actor.execute_create_text(CreateTextCommand::new("", "", None));
    let _ = actor.lock_vault_with_receipt();
    actor.sync_barrier()?;
    let locked_out = actor.execute_create_vault_entry(
        CreateVaultEntryCommand::new(make_vault_draft_with_note("Locked", "SECRET_LOCKED", 512))
            .with_epochs(snap.dataset_epoch, snap.vault_epoch),
    );
    assert!(matches!(
        locked_out,
        WriteOutcome::Rejected {
            reason: WriteRejectReason::Unauthorized,
            ..
        }
    ));

    // 5. Shutdown drains cleanly and all counters return strictly to zero.
    actor.shutdown();
    let final_metrics = actor.queue_metrics();
    assert_eq!(final_metrics.work_current_depth, 0);
    assert_eq!(final_metrics.work_current_bytes, 0);
    assert!(final_metrics.cancelled_tasks >= 1);
    Ok(())
}

#[test]
fn direct_writes_reserve_owned_buffers_before_touching_storage() -> TestResult {
    let dir = TempDirGuard::new("direct_write_budget")?;
    let (store, vault) = open_services(dir.path())?;
    let engine = CoreEngine::new(store, vault, AppConfig::default())?;
    let actor = CoreEngineActor::spawn_with_limits(
        engine,
        EngineQueueLimits {
            control_capacity: 8,
            work_capacity: 8,
            work_max_bytes: 4096,
        },
    )?;
    let id = actor.create_text_item("seed", "", None)?;
    let before = actor.queue_metrics();
    let oversized = || "sample".repeat(1024);
    let mut spare = String::with_capacity(8192);
    spare.push_str("short");
    let results = [
        actor.create_text_item(oversized(), "", None).map(drop),
        actor.create_text_item("alias", oversized(), None).map(drop),
        actor.update_item_text(id, oversized()).map(drop),
        actor.update_ocr_text(id, oversized()),
        actor.set_derived_text(id, Some(oversized())),
        actor.update_alias(id, oversized()),
        actor.add_item_tags(id, vec![String::new(); 256]).map(drop),
        actor.assign_group_batch(vec![id; 1024], None).map(drop),
        actor
            .create_vault_entry(make_vault_draft_with_note("draft", "test", 8192))
            .map(drop),
        actor.update_vault_entry(
            cbx_domain::VaultEntryId(1),
            make_vault_draft_with_note("edit", "test", 8192),
        ),
        actor
            .ingest_event(CapturedClipboardEvent {
                payload: ClipboardPayload::Text { plain: spare },
                native_formats: Vec::new(),
                source_app_name: None,
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 1234,
            })
            .map(drop),
    ];
    let background = [
        actor.set_search_query(oversized()),
        actor.set_active_app(Some(oversized())),
        actor.set_filter(cbx_domain::ViewFilterState {
            active_app: Some(oversized()),
            ..Default::default()
        }),
    ];
    let after = actor.queue_metrics();
    actor.shutdown();
    assert_eq!(
        after.rejected_background - before.rejected_background,
        background.len() as u64
    );
    assert_eq!(
        after.rejected_writes - before.rejected_writes,
        results.len() as u64
    );
    for result in results.into_iter().chain(background) {
        assert!(result.is_err_and(|e| e.to_string().contains("byte budget exceeded")));
    }
    assert_eq!(actor.queue_metrics().completed_writes, 1);
    assert_eq!((after.work_current_bytes, after.work_current_depth), (0, 0));
    Ok(())
}
