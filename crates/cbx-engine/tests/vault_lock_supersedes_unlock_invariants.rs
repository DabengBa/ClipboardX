//! Controlled concurrency invariants proving that a vault lock request or dataset switch
//! unconditionally invalidates any earlier queued, in-flight, or late-completing unlock or
//! initialization request, while permitting subsequent explicit unlocks.

mod common;
#[path = "common/services.rs"]
mod services;

use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::time::{Duration, Instant};

use cbx_domain::{AppConfig, VaultCategory, VaultEntryDraft, VaultUnlockPolicy};
use cbx_engine::{
    CoreEngine, CoreEngineActor, EngineCommand, EngineQueueLimits, VaultAuthOutcome, VaultAuthStage,
};
use common::TempDirGuard;
use services::open_services;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn sample_draft(title: &str) -> VaultEntryDraft {
    VaultEntryDraft {
        title: title.to_owned(),
        username: "alice".to_owned(),
        password: "super-secret-value".to_owned(),
        login_url: "https://example.invalid".to_owned(),
        category: VaultCategory::Work,
        totp_secret: String::new(),
        note: String::new(),
        auto_submit: false,
    }
}

fn spawn_actor_with_vault(
    tag: &str,
    limits: EngineQueueLimits,
    policy: VaultUnlockPolicy,
) -> Result<(TempDirGuard, CoreEngineActor), Box<dyn std::error::Error>> {
    let dir = TempDirGuard::new(tag)?;
    let (store, vault) = open_services(dir.path())?;
    let mut cfg = AppConfig::default();
    cfg.local.vault_unlock_policy = policy;
    let engine = CoreEngine::new(store, vault, cfg)?;
    let actor = CoreEngineActor::spawn_with_limits(engine, limits)?;
    Ok((dir, actor))
}

fn install_writer_latch(
    actor: &CoreEngineActor,
) -> Result<mpsc::Sender<()>, Box<dyn std::error::Error>> {
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    actor.send(EngineCommand::Task(Box::new(move |_| {
        let _ = entered_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(10));
    })))?;
    entered_rx.recv_timeout(Duration::from_secs(5))?;
    Ok(release_tx)
}

#[test]
fn queued_request_with_old_vault_epoch_cannot_lock_newer_successful_session() -> TestResult {
    let (_dir, actor) = spawn_actor_with_vault(
        "stale_request_preserves_new_vault_session",
        EngineQueueLimits::default(),
        VaultUnlockPolicy::PromptWithTimeout,
    )?;
    actor.init_vault_with_passphrase(b"secret-pass", false)?;
    let entry_id = actor.create_vault_entry(sample_draft("Synthetic vault item"))?;
    actor.lock_vault()?;
    actor.sync_barrier()?;

    let release = install_writer_latch(&actor)?;
    let first_ticket =
        actor.capture_vault_auth_ticket(cbx_domain::VaultAuthOrigin::ExplicitPassphrase);
    let second_ticket =
        actor.capture_vault_auth_ticket(cbx_domain::VaultAuthOrigin::ExplicitPassphrase);
    let first = actor.submit_unlock_vault_with_passphrase_with_ticket(
        first_ticket,
        b"secret-pass",
        false,
    )?;
    let second = actor.submit_unlock_vault_with_passphrase_with_ticket(
        second_ticket,
        b"secret-pass",
        false,
    )?;
    assert_eq!(actor.queue_metrics().work_current_depth, 2);
    release.send(())?;

    let first = first.recv_timeout(Duration::from_secs(5))??;
    let second = second.recv_timeout(Duration::from_secs(5))??;
    let VaultAuthOutcome::Unlocked { vault_epoch, .. } = first else {
        panic!("first queued request did not unlock the vault: {first:?}");
    };
    assert_eq!(
        second,
        VaultAuthOutcome::SupersededByLock {
            persisted_init: false
        }
    );
    let live = actor.current_snapshot();
    assert_eq!(live.vault_epoch, vault_epoch);
    assert!(
        live.vault_unlocked,
        "older queued request closed a newer session"
    );
    assert!(actor.load_vault_secret(entry_id).is_ok());
    actor.shutdown();
    Ok(())
}

#[test]
fn queued_passphrase_and_trusted_unlocks_fail_closed_under_normal_and_dual_full_queues()
-> TestResult {
    for (dual_full, trusted_mode) in [(false, false), (true, false), (true, true)] {
        let policy = if trusted_mode {
            VaultUnlockPolicy::TrustedDeviceNoPrompt
        } else {
            VaultUnlockPolicy::default()
        };
        let limits = if dual_full {
            EngineQueueLimits {
                control_capacity: 4,
                work_capacity: 4,
                work_max_bytes: 2 * 1024 * 1024,
            }
        } else {
            EngineQueueLimits {
                control_capacity: 4,
                work_capacity: 8,
                work_max_bytes: 4 * 1024 * 1024,
            }
        };
        let (_dir, actor) = spawn_actor_with_vault("lock_supersedes_queued", limits, policy)?;
        actor.init_vault_with_passphrase(b"secret-pass", trusted_mode)?;
        let entry_id = actor.create_vault_entry(sample_draft("BankPortal"))?;
        actor.lock_vault()?;
        actor.sync_barrier()?;
        assert!(!actor.current_snapshot().vault_unlocked);

        // 1. Pause the single-writer engine thread behind an explicit latch.
        let release_latch = install_writer_latch(&actor)?;

        // 2. Submit unlock while paused and verify it is accepted in the work queue.
        let depth_before = actor.queue_metrics().work_current_depth;
        let rx = if trusted_mode {
            actor.submit_try_unlock_vault_trusted(
                cbx_domain::VaultTrustedUnlockOrigin::ExplicitUser,
            )?
        } else {
            actor.submit_unlock_vault_with_passphrase(b"secret-pass", false)?
        };
        assert!(
            actor.queue_metrics().work_current_depth > depth_before,
            "unlock request must be enqueued behind blocked writer"
        );

        // If exercising dual-full saturation, fill remaining work and control capacities before lock.
        if dual_full {
            let mut fillers = 0usize;
            while actor.send(EngineCommand::Task(Box::new(|_| {}))).is_ok() && fillers < 16 {
                fillers += 1;
            }
            for step in 0..10 {
                actor.set_ui_visible(step % 2 == 0);
            }
        }

        // 3. Issue priority lock: read authorization must be revoked immediately without blocking.
        let epoch_before = actor.snapshot_handle().gate().current_epochs().vault;
        let lock_receipt = actor.lock_vault_with_receipt();
        assert!(lock_receipt.is_accepted());
        assert!(
            actor.snapshot_handle().gate().current_epochs().vault > epoch_before,
            "lock must bump VaultEpoch immediately upon acceptance"
        );

        // 4. Release the writer latch and verify the superseded unlock cannot reopen the vault.
        let _ = release_latch.send(());
        let outcome = rx.recv_timeout(Duration::from_secs(5))??;
        assert_eq!(
            outcome,
            VaultAuthOutcome::SupersededByLock {
                persisted_init: false,
            },
            "stale queued unlock (dual_full={dual_full}, trusted={trusted_mode}) must be superseded"
        );
        actor.sync_barrier()?;
        assert!(!actor.current_snapshot().vault_unlocked);
        assert!(actor.load_vault_secret(entry_id).is_err());

        actor.shutdown();
    }
    Ok(())
}

#[test]
fn in_flight_lock_at_every_stage_including_init_prevents_stale_session_and_reports_durable_init()
-> TestResult {
    // Part 1: lock during BeforeAuthWork, AfterAuthBeforePublish, and AfterPublishBeforeReply on unlock.
    for target_stage in [
        VaultAuthStage::BeforeAuthWork,
        VaultAuthStage::AfterAuthBeforePublish,
        VaultAuthStage::AfterPublishBeforeReply,
    ] {
        let (_dir, actor) = spawn_actor_with_vault(
            "lock_mid_flight_unlock",
            EngineQueueLimits::default(),
            VaultUnlockPolicy::default(),
        )?;
        actor.init_vault_with_passphrase(b"midflight-pass", false)?;
        let entry_id = actor.create_vault_entry(sample_draft("MidFlightAccount"))?;
        actor.lock_vault()?;
        actor.sync_barrier()?;

        let (hit_tx, hit_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let go_rx = Arc::new(Mutex::new(go_rx));
        let hit_tx = Arc::new(Mutex::new(hit_tx));
        actor.set_vault_auth_stage_hook(Some(Arc::new(move |stage| {
            if stage == target_stage {
                if let Ok(tx) = hit_tx.lock() {
                    let _ = tx.send(());
                }
                if let Ok(rx) = go_rx.lock() {
                    let _ = rx.recv_timeout(Duration::from_secs(10));
                }
            }
        })));

        let unlock_rx = actor.submit_unlock_vault_with_passphrase(b"midflight-pass", false)?;
        hit_rx.recv_timeout(Duration::from_secs(5))?;

        // Issue lock while the unlock is parked at the exact stage checkpoint.
        let lock_receipt = actor.lock_vault_with_receipt();
        assert!(lock_receipt.is_accepted());
        let revoked_epoch = actor.snapshot_handle().gate().current_epochs().vault;

        // Release the parked auth stage.
        let _ = go_tx.send(());
        let outcome = unlock_rx.recv_timeout(Duration::from_secs(5))??;
        assert_eq!(
            outcome,
            VaultAuthOutcome::SupersededByLock {
                persisted_init: false,
            },
            "lock at {target_stage:?} must supersede in-flight unlock"
        );
        actor.set_vault_auth_stage_hook(None);
        actor.sync_barrier()?;
        assert!(!actor.current_snapshot().vault_unlocked);
        assert!(actor.snapshot_handle().gate().current_epochs().vault >= revoked_epoch);
        assert!(actor.load_vault_secret(entry_id).is_err());

        actor.shutdown();
    }

    // Part 2: lock right after vault initialization writes to disk but before session publication.
    {
        let (dir, actor) = spawn_actor_with_vault(
            "lock_mid_flight_init",
            EngineQueueLimits::default(),
            VaultUnlockPolicy::default(),
        )?;
        let (hit_tx, hit_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let go_rx = Arc::new(Mutex::new(go_rx));
        let hit_tx = Arc::new(Mutex::new(hit_tx));
        actor.set_vault_auth_stage_hook(Some(Arc::new(move |stage| {
            if stage == VaultAuthStage::AfterAuthBeforePublish {
                if let Ok(tx) = hit_tx.lock() {
                    let _ = tx.send(());
                }
                if let Ok(rx) = go_rx.lock() {
                    let _ = rx.recv_timeout(Duration::from_secs(10));
                }
            }
        })));

        let init_rx = actor.submit_init_vault_with_passphrase(b"init-durable-pass", false)?;
        hit_rx.recv_timeout(Duration::from_secs(5))?;
        assert!(actor.lock_vault_with_receipt().is_accepted());
        let _ = go_tx.send(());

        let outcome = init_rx.recv_timeout(Duration::from_secs(5))??;
        assert_eq!(
            outcome,
            VaultAuthOutcome::SupersededByLock {
                persisted_init: true,
            },
            "init superseded after disk write must honestly report persisted_init=true while staying locked"
        );
        actor.set_vault_auth_stage_hook(None);
        actor.sync_barrier()?;
        assert!(!actor.current_snapshot().vault_unlocked);
        assert!(
            dir.path().join("vault.db").exists(),
            "durable vault initialization file must remain intact on disk"
        );
        actor.shutdown();

        // Cold reopen verifies the persisted vault exists and unlocks cleanly with the new passphrase.
        let (store2, vault2) = open_services(dir.path())?;
        let engine2 = CoreEngine::new(store2, vault2, AppConfig::default())?;
        let actor2 = CoreEngineActor::spawn(engine2)?;
        assert!(!actor2.current_snapshot().vault_unlocked);
        let unlocked = actor2.unlock_vault_with_passphrase_checked(b"init-durable-pass", false)?;
        assert!(matches!(unlocked, VaultAuthOutcome::Unlocked { .. }));
        assert!(actor2.current_snapshot().vault_unlocked);
        actor2.shutdown();
    }

    Ok(())
}

#[test]
fn consecutive_locks_and_dataset_reload_invalidate_old_unlocks_while_new_explicit_unlock_succeeds()
-> TestResult {
    let (_dir, actor) = spawn_actor_with_vault(
        "double_lock_and_reload",
        EngineQueueLimits::default(),
        VaultUnlockPolicy::default(),
    )?;
    actor.init_vault_with_passphrase(b"explicit-pass", false)?;
    let entry_id = actor.create_vault_entry(sample_draft("ExplicitRecovery"))?;
    actor.lock_vault()?;
    actor.sync_barrier()?;

    // 1. Consecutive double lock invalidates queued unlock.
    let release1 = install_writer_latch(&actor)?;
    let stale_rx = actor.submit_unlock_vault_with_passphrase(b"explicit-pass", false)?;
    assert!(actor.lock_vault_with_receipt().is_accepted());
    assert!(actor.lock_vault_with_receipt().is_accepted());
    let _ = release1.send(());
    assert_eq!(
        stale_rx.recv_timeout(Duration::from_secs(5))??,
        VaultAuthOutcome::SupersededByLock {
            persisted_init: false,
        }
    );
    assert!(!actor.current_snapshot().vault_unlocked);

    // 2. Dataset epoch transition (reload_from_storage) invalidates an earlier queued unlock.
    let release2 = install_writer_latch(&actor)?;
    let stale_before_reload = actor.submit_unlock_vault_with_passphrase(b"explicit-pass", false)?;
    actor.snapshot_handle().gate().bump_dataset_epoch();
    let _ = release2.send(());
    assert_eq!(
        stale_before_reload.recv_timeout(Duration::from_secs(5))??,
        VaultAuthOutcome::SupersededByLock {
            persisted_init: false,
        }
    );
    assert!(!actor.current_snapshot().vault_unlocked);

    // 3. Explicit new unlock issued AFTER all locks and epoch bumps succeeds cleanly.
    let started = Arc::new(Barrier::new(2));
    let started_bg = Arc::clone(&started);
    let actor_bg = actor.clone();
    let handle = std::thread::spawn(move || {
        started_bg.wait();
        actor_bg.unlock_vault_with_passphrase_checked(b"explicit-pass", false)
    });
    started.wait();
    let t0 = Instant::now();
    let fresh_outcome = handle.join().map_err(|_| "explicit unlock panicked")??;
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "explicit unlock after lock must not stall"
    );
    assert!(matches!(fresh_outcome, VaultAuthOutcome::Unlocked { .. }));
    assert!(actor.current_snapshot().vault_unlocked);
    let detail = actor.load_vault_secret(entry_id)?;
    assert_eq!(detail.password, "super-secret-value");

    actor.shutdown();
    Ok(())
}

/// Verifies zero post-lock readable window across both `AfterAuthBeforePublish` (candidate
/// snapshot assembled but not yet published) and `AfterPublishBeforeReply` (published but not yet
/// replied), using an independent concurrent reader thread that inspects sanitized snapshots,
/// `authorize_vault_access`, and synthetic marker exposure at every checkpoint.
#[test]
fn independent_readers_observe_zero_post_lock_readable_window_and_attach_passphrase_is_ticket_bound()
-> TestResult {
    const MARKER_TITLE: &str = "SYNTHETIC_MARKER_VAULT_ENTRY";

    // Part 1: Pre-publish and post-publish lock injection with independent concurrent reader.
    for target_stage in [
        VaultAuthStage::AfterAuthBeforePublish,
        VaultAuthStage::AfterPublishBeforeReply,
    ] {
        let (_dir, actor) = spawn_actor_with_vault(
            "zero_window_publish_order",
            EngineQueueLimits::default(),
            VaultUnlockPolicy::default(),
        )?;
        actor.init_vault_with_passphrase(b"zero-window-pass", false)?;
        let entry_id = actor.create_vault_entry(sample_draft(MARKER_TITLE))?;
        actor.lock_vault()?;
        actor.sync_barrier()?;

        let (hit_tx, hit_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let go_rx = Arc::new(Mutex::new(go_rx));
        let hit_tx = Arc::new(Mutex::new(hit_tx));
        actor.set_vault_auth_stage_hook(Some(Arc::new(move |stage| {
            if stage == target_stage {
                if let Ok(tx) = hit_tx.lock() {
                    let _ = tx.send(());
                }
                if let Ok(rx) = go_rx.lock() {
                    let _ = rx.recv_timeout(Duration::from_secs(10));
                }
            }
        })));

        let ticket =
            actor.capture_vault_auth_ticket(cbx_domain::VaultAuthOrigin::ExplicitPassphrase);
        let unlock_rx = actor.submit_unlock_vault_with_passphrase_with_ticket(
            ticket,
            b"zero-window-pass",
            false,
        )?;
        hit_rx.recv_timeout(Duration::from_secs(5))?;

        let snap_handle = actor.snapshot_handle();
        let gate = snap_handle.gate();

        if target_stage == VaultAuthStage::AfterAuthBeforePublish {
            // Before publication, even prior to the lock, candidate snapshot is NOT yet visible.
            let pre_lock_snap = snap_handle.load();
            assert!(!pre_lock_snap.vault_unlocked);
            assert!(pre_lock_snap.vault_rows.is_empty());
        }

        // Inject authoritative lock at the exact checkpoint.
        let lock_receipt = actor.lock_vault_with_receipt();
        assert!(lock_receipt.is_accepted());

        // Immediately after lock_vault_with_receipt returns (lock effective point), an independent
        // reader thread must observe zero unlocked rows and zero synthetic marker exposure both
        // while the engine is still parked AND across release + completion.
        let stop_reader = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let violations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reader_handle = {
            let snap_handle = snap_handle.clone();
            let gate = Arc::clone(gate);
            let stop_reader = Arc::clone(&stop_reader);
            let violations = Arc::clone(&violations);
            std::thread::spawn(move || {
                while !stop_reader.load(std::sync::atomic::Ordering::Acquire) {
                    let snap = snap_handle.load();
                    let live = gate.current_epochs();
                    let marker_present = snap
                        .vault_rows
                        .iter()
                        .any(|r| r.title.contains(MARKER_TITLE));
                    if snap.vault_unlocked || !snap.vault_rows.is_empty() || marker_present {
                        violations.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    if gate.authorize_vault_access(entry_id, live.dataset, snap.vault_epoch)
                        && snap.vault_unlocked
                    {
                        violations.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    std::thread::yield_now();
                }
            })
        };

        // Let the independent reader sample while parked, then release the auth stage.
        std::thread::sleep(Duration::from_millis(20));
        let _ = go_tx.send(());
        let outcome = unlock_rx.recv_timeout(Duration::from_secs(5))??;
        assert_eq!(
            outcome,
            VaultAuthOutcome::SupersededByLock {
                persisted_init: false,
            },
            "lock at {target_stage:?} must supersede and return SupersededByLock"
        );
        actor.set_vault_auth_stage_hook(None);
        actor.sync_barrier()?;

        stop_reader.store(true, std::sync::atomic::Ordering::Release);
        let _ = reader_handle.join();
        assert_eq!(
            violations.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "independent reader observed post-lock readable window at {target_stage:?}"
        );
        assert!(actor.load_vault_secret(entry_id).is_err());
        actor.shutdown();
    }

    // Part 2: Fourth entry path — attaching a passphrase to an already-unlocked vault is bound
    // to the caller's acceptance ticket and rejects stale intents after a lock without opening
    // or mutating the locked session.
    {
        let (dir, actor) = spawn_actor_with_vault(
            "attach_passphrase_ticket_bound",
            EngineQueueLimits::default(),
            VaultUnlockPolicy::default(),
        )?;
        actor.init_vault_with_passphrase(b"initial-pass-01", false)?;
        let stale_attach_ticket =
            actor.capture_vault_auth_ticket(cbx_domain::VaultAuthOrigin::AttachPassphrase);
        assert!(actor.lock_vault_with_receipt().is_accepted());
        actor.sync_barrier()?;

        let attach_out = actor.attach_vault_passphrase_checked_with_ticket(
            stale_attach_ticket,
            b"new-attached-pass-99",
        )?;
        assert_eq!(
            attach_out,
            VaultAuthOutcome::SupersededByLock {
                persisted_init: false,
            },
            "stale AttachPassphrase ticket after lock must be superseded before execution"
        );
        assert!(!actor.current_snapshot().vault_unlocked);
        actor.shutdown();

        // Cold reopen confirms original passphrase remained untouched.
        let (store2, vault2) = open_services(dir.path())?;
        let engine2 = CoreEngine::new(store2, vault2, AppConfig::default())?;
        let actor2 = CoreEngineActor::spawn(engine2)?;
        assert!(
            actor2
                .unlock_vault_with_passphrase_checked(b"initial-pass-01", false)
                .is_ok()
        );
        actor2.shutdown();
    }

    Ok(())
}

#[test]
fn retained_field_copy_or_autofill_cannot_read_same_id_after_reunlock() -> TestResult {
    let (_dir, actor) = spawn_actor_with_vault(
        "v01_expired_action",
        EngineQueueLimits::default(),
        VaultUnlockPolicy::PromptWithTimeout,
    )?;
    actor.init_vault_with_passphrase(b"v01-synthetic-passphrase", false)?;
    let id = actor.create_vault_entry(sample_draft("V01-SYNTHETIC-ACCOUNT"))?;
    let old = actor.current_snapshot();
    let old_epochs = (old.dataset_epoch, old.vault_epoch);

    actor.lock_vault()?;
    assert!(actor.load_vault_secret_for_epoch(id, old_epochs).is_err());
    actor.unlock_vault_with_passphrase(b"v01-synthetic-passphrase", false)?;
    let new = actor.current_snapshot();
    assert!(new.vault_unlocked);
    assert_ne!(new.vault_epoch, old.vault_epoch);
    assert!(actor.load_vault_secret_for_epoch(id, old_epochs).is_err());
    let stale_search = cbx_domain::QueryRequest {
        view_id: cbx_domain::ViewInstanceId(1),
        query_gen: cbx_domain::QueryGeneration(1),
        filter: cbx_domain::ViewFilterState {
            active_tab: cbx_domain::FilterTab::Accounts,
            search_query: "V01-SYNTHETIC-ACCOUNT".to_owned(),
            ..Default::default()
        },
        expected_dataset_epoch: Some(old.dataset_epoch),
        expected_privacy_epoch: Some(old.privacy_epoch),
        expected_vault_epoch: Some(old.vault_epoch),
    };
    assert!(matches!(
        actor.execute_query(stale_search),
        cbx_domain::QueryOutcome::Revoked { vault_epoch, .. } if vault_epoch == new.vault_epoch
    ));
    let secret = actor.load_vault_secret_for_epoch(id, (new.dataset_epoch, new.vault_epoch))?;
    assert_eq!(secret.id, id);
    actor.shutdown();
    Ok(())
}
