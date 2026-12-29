//! Property-based and concurrent actor tests verifying:
//! 1. [`HotIndex`] SoA column bijection and 100% retention of top-pinned, favorited,
//!    and grouped items under arbitrary insertion, deduplication, and soft-cap overflow sequences.
//! 2. Zero-miss SQLite FTS5 cold-storage fallback when [`HotIndex`] overflows (`soft_cap = 10`,
//!    30 items inserted) across both [`CoreEngine`] and [`CoreEngineActor`].
//! 3. Concurrent [`CoreEngineActor`] command serialization, monotonic [`RenderSnapshot`] revisions,
//!    strictly password-free `vault_rows` projections, and on-demand [`VaultSecretDetail`] loading.

mod common;
#[path = "common/services.rs"]
mod services;
use common::TempDirGuard;
use services::open_services;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;

use cbx_domain::{
    AppConfig, CapturedClipboardEvent, ClipItemId, ClipKind, ClipSummary, ClipboardPayload,
    ClipboardXError, FilterTab, GroupId, PinMoveDirection, SmartSubtype, StorageError,
    VaultEntryDraft,
};
use cbx_domain::{UndoCaptureBudget, ViewFilterState};
use cbx_engine::{CoreEngine, CoreEngineActor, HotIndex};
use cbx_storage::SearchCandidate;
use proptest::collection::vec as prop_vec;
use proptest::prelude::any;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Debug, Clone)]
struct ModelEntry {
    id: ClipItemId,
    kind: ClipKind,
    subtype: SmartSubtype,
    is_favorite: bool,
    pin_order: Option<i64>,
    group_id: Option<GroupId>,
    updated_at_ms: i64,
}

impl ModelEntry {
    fn is_protected(&self) -> bool {
        self.pin_order.is_some() || self.is_favorite || self.group_id.is_some()
    }

    fn to_candidate(&self) -> SearchCandidate {
        let text = format!("item-{}", self.id.0);
        SearchCandidate {
            summary: ClipSummary {
                id: self.id,
                content_hash: format!("hash_{}", self.id.0),
                kind: self.kind,
                subtype: self.subtype,
                detected_lang: None,
                preview_text: text.clone(),
                alias: String::new(),
                ocr_text: String::new(),
                thumb_ref: None,
                source_app_name: Some("PropApp".to_owned()),
                is_favorite: self.is_favorite,
                pin_order: self.pin_order,
                group_id: self.group_id,
                use_count: 1,
                byte_size: text.len() as u64,
                meta_json: "{}".to_owned(),
                created_at_ms: self.updated_at_ms,
                updated_at_ms: self.updated_at_ms,
                sync_uuid: String::new(),
                derived_text: None,
                has_native_formats: false,
                tags: Vec::new(),
                match_snippet: None,
            },
            search_text: text,
            pinyin_index: String::new(),
            paste_count: 0,
            last_pasted_at_ms: None,
            paste_apps_json: "{}".to_owned(),
        }
    }
}

fn kind_from_byte(b: u8) -> ClipKind {
    match b % 4 {
        0 => ClipKind::Text,
        1 => ClipKind::RichText,
        2 => ClipKind::Image,
        _ => ClipKind::Files,
    }
}

fn subtype_from_byte(b: u8) -> SmartSubtype {
    match b % 5 {
        0 => SmartSubtype::Plain,
        1 => SmartSubtype::Code,
        2 => SmartSubtype::Json,
        3 => SmartSubtype::Color,
        _ => SmartSubtype::Url,
    }
}

#[test]
fn proptest_hot_index_preserves_protected_items_and_soa_bijection_under_overflow() -> TestResult {
    const SOFT_CAP: usize = 16;

    let mut config = Config::with_cases(64);
    config.failure_persistence = None;
    let mut runner = TestRunner::new(config);

    // Each step tuple: (op_code, target_seed, kind_seed, group_seed).
    // 60..96 steps ensures total inserted records exceed SOFT_CAP = 16 by 3x..5x.
    let strategy = prop_vec((any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()), 60..96);

    runner
        .run(&strategy, |steps| {
            let mut hot = HotIndex::new(SOFT_CAP);
            let mut model: BTreeMap<ClipItemId, ModelEntry> = BTreeMap::new();
            let mut pinned_order_list: Vec<ClipItemId> = Vec::new();
            let mut next_id: i64 = 1;
            let mut clock_ms: i64 = 1_000;

            for (op_raw, target_seed, kind_seed, group_seed) in steps {
                clock_ms += 10;
                let op = if model.is_empty() { 0 } else { op_raw % 10 };

                match op {
                    // 0..=4: Insert a brand-new record (high frequency so 60+ operations overflow soft_cap=16).
                    0..=4 => {
                        let id = ClipItemId(next_id);
                        next_id += 1;
                        let entry = ModelEntry {
                            id,
                            kind: kind_from_byte(kind_seed),
                            subtype: subtype_from_byte(group_seed),
                            is_favorite: false,
                            pin_order: None,
                            group_id: None,
                            updated_at_ms: clock_ms,
                        };
                        hot.upsert(entry.to_candidate());
                        model.insert(id, entry);
                    }
                    // 5: Duplicate copy of an existing record bumps updated_at_ms and re-inserts into HotIndex.
                    5 => {
                        let keys: Vec<ClipItemId> = model.keys().copied().collect();
                        let id = keys[usize::from(target_seed) % keys.len()];
                        if let Some(entry) = model.get_mut(&id) {
                            entry.updated_at_ms = clock_ms;
                            hot.upsert(entry.to_candidate());
                        }
                    }
                    // 6: Toggle favorite (`is_pinned`) on an existing record.
                    6 => {
                        let keys: Vec<ClipItemId> = model.keys().copied().collect();
                        let id = keys[usize::from(target_seed) % keys.len()];
                        if let Some(entry) = model.get_mut(&id) {
                            entry.is_favorite = !entry.is_favorite;
                            if !hot.update_favorite(id, entry.is_favorite) && entry.is_favorite {
                                hot.upsert(entry.to_candidate());
                            }
                        }
                    }
                    // 7: Toggle independent top-pin (`pin_order`) and compact 1..=N.
                    7 => {
                        let keys: Vec<ClipItemId> = model.keys().copied().collect();
                        let id = keys[usize::from(target_seed) % keys.len()];
                        if let Some(pos) = pinned_order_list.iter().position(|&p| p == id) {
                            pinned_order_list.remove(pos);
                            if let Some(entry) = model.get_mut(&id) {
                                entry.pin_order = None;
                            }
                        } else {
                            pinned_order_list.push(id);
                        }
                        for (idx, &pid) in pinned_order_list.iter().enumerate() {
                            if let Some(entry) = model.get_mut(&pid) {
                                entry.pin_order = Some((idx + 1) as i64);
                            }
                        }
                        let missing = hot.sync_pin_orders(&pinned_order_list);
                        for pid in missing {
                            if let Some(entry) = model.get(&pid) {
                                hot.upsert(entry.to_candidate());
                            }
                        }
                    }
                    // 8: Assign or clear custom group (`None` or `GroupId(1..=3)`).
                    8 => {
                        let keys: Vec<ClipItemId> = model.keys().copied().collect();
                        let id = keys[usize::from(target_seed) % keys.len()];
                        let gid = match group_seed % 4 {
                            0 => None,
                            g => Some(GroupId(i64::from(g))),
                        };
                        if let Some(entry) = model.get_mut(&id) {
                            entry.group_id = gid;
                            if !hot.update_group(id, gid) && gid.is_some() {
                                hot.upsert(entry.to_candidate());
                            }
                        }
                    }
                    // 9: Delete an existing record or clear unpinned when `group_seed` hits a rare value.
                    _ => {
                        if group_seed % 16 == 0 {
                            hot.clear_unprotected();
                            model.retain(|_, entry| entry.is_protected());
                        } else {
                            let keys: Vec<ClipItemId> = model.keys().copied().collect();
                            let id = keys[usize::from(target_seed) % keys.len()];
                            model.remove(&id);
                            let _ = hot.remove(id);
                            if let Some(pos) = pinned_order_list.iter().position(|&p| p == id) {
                                pinned_order_list.remove(pos);
                                for (idx, &pid) in pinned_order_list.iter().enumerate() {
                                    if let Some(entry) = model.get_mut(&pid) {
                                        entry.pin_order = Some((idx + 1) as i64);
                                    }
                                }
                                let missing = hot.sync_pin_orders(&pinned_order_list);
                                for pid in missing {
                                    if let Some(entry) = model.get(&pid) {
                                        hot.upsert(entry.to_candidate());
                                    }
                                }
                            }
                        }
                    }
                }

                hot.set_total_db_count(model.len() as u64);

                // Invariant A: SoA column lengths, field values, and id_to_slot bijection are exact.
                hot.validate_invariants()
                    .map_err(TestCaseError::fail)?;

                // Invariant B: Every protected record (top-pinned, favorited, or grouped) MUST
                // reside in HotIndex regardless of soft_cap overflow.
                let mut protected_count = 0usize;
                for entry in model.values() {
                    if entry.is_protected() {
                        protected_count += 1;
                        let Some(summary) = hot.get_summary(entry.id) else {
                            return Err(TestCaseError::fail(format!(
                                "protected entry {:?} (pinned={}, fav={}, group={:?}) was evicted from HotIndex!",
                                entry.id,
                                entry.pin_order.is_some(),
                                entry.is_favorite,
                                entry.group_id
                            )));
                        };
                        if summary.is_favorite != entry.is_favorite
                            || summary.pin_order != entry.pin_order
                            || summary.group_id != entry.group_id
                        {
                            return Err(TestCaseError::fail(format!(
                                "protected metadata mismatch in HotIndex for {:?}",
                                entry.id
                            )));
                        }
                    }
                }

                // Invariant C: Resident count never exceeds max(SOFT_CAP, protected_count).
                let max_expected = SOFT_CAP.max(protected_count);
                if hot.len() > max_expected {
                    return Err(TestCaseError::fail(format!(
                        "HotIndex len {} exceeded max(SOFT_CAP={SOFT_CAP}, protected={protected_count})",
                        hot.len()
                    )));
                }
            }

            Ok(())
        })
        .map_err(|err| std::io::Error::other(err.to_string()))?;

    Ok(())
}

#[test]
fn cold_storage_fts5_fallback_recalls_evicted_entries_with_zero_misses() -> TestResult {
    let dir = TempDirGuard::new("cold_fallback")?;
    let (service, vault) = open_services(dir.path())?;
    let config = AppConfig::default();

    // Configure soft_cap = 10 and insert 30 distinct records so the oldest 20 spill into cold SQLite.
    let mut engine = CoreEngine::with_options(service, vault, config, 10, None)?;
    engine.set_filter(ViewFilterState {
        active_tab: FilterTab::All,
        active_group_id: None,
        search_query: String::new(),
        active_app: None,
        limit: 5,
    })?;

    let mut inserted_ids = Vec::with_capacity(30);
    for idx in 0..30usize {
        let app_name = if idx == 0 {
            "LegacyMainframeTerm"
        } else {
            "ModernEditor"
        };
        let text = if idx == 0 {
            "ANCIENT_COLD_SENTINEL_OMEGA_00unique payload body".to_owned()
        } else {
            format!("ordinary clipboard entry number {idx:02}")
        };
        let id = engine
            .ingest_event(CapturedClipboardEvent {
                payload: ClipboardPayload::Text { plain: text },
                native_formats: Vec::new(),
                source_app_name: Some(app_name.to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 10_000 + (idx as i64) * 100,
            })?
            .ok_or("expected ingested clip id")?;
        inserted_ids.push(id);
    }

    let oldest_id = inserted_ids[0];
    // Verify `oldest_id` was evicted from HotIndex while SQLite holds all 30 items.
    assert_eq!(engine.hot_index().len(), 10);
    assert_eq!(engine.hot_index().total_db_count(), 30);
    assert!(!engine.hot_index().is_complete_mirror());
    assert!(!engine.hot_index().contains(oldest_id));
    engine.hot_index().validate_invariants()?;

    // Direct CoreEngine hybrid search recalls the evicted cold entry via SQLite FTS5.
    let direct_cold_hits = engine.query_summaries_hybrid(
        FilterTab::All,
        None,
        "ANCIENT_COLD_SENTINEL_OMEGA_00unique",
        None,
        10,
    )?;
    assert_eq!(direct_cold_hits.len(), 1);
    assert_eq!(direct_cold_hits[0].id, oldest_id);

    // Move CoreEngine into CoreEngineActor and verify end-to-end actor queries and cold loads.
    let actor = CoreEngineActor::spawn(engine)?;

    let snap_hot_window = actor.current_snapshot();
    assert_eq!(snap_hot_window.total_clip_count, 30);
    assert_eq!(snap_hot_window.hot_resident_count, 10);
    assert_eq!(snap_hot_window.clips.len(), 5);
    assert!(!snap_hot_window.clips.iter().any(|c| c.id == oldest_id));

    // When `limit` exceeds hot resident count (e.g. 50 > 10), empty search falls back to SQLite for full 30 items.
    actor.set_filter(ViewFilterState {
        active_tab: FilterTab::All,
        active_group_id: None,
        search_query: String::new(),
        active_app: None,
        limit: 50,
    })?;
    let _ = actor.load_cold_clip(oldest_id)?;
    assert_eq!(actor.current_snapshot().clips.len(), 30);

    // 1. Keyword search triggers seamless SQLite FTS5 cold fallback even with a small limit.
    actor.set_filter(ViewFilterState {
        active_tab: FilterTab::All,
        active_group_id: None,
        search_query: "ANCIENT_COLD_SENTINEL_OMEGA_00unique".to_owned(),
        active_app: None,
        limit: 5,
    })?;
    let cold_detail = actor.load_cold_clip(oldest_id)?;
    assert!(
        cold_detail
            .full_text
            .contains("ANCIENT_COLD_SENTINEL_OMEGA_00unique")
    );

    let snap_keyword = actor.current_snapshot();
    assert_eq!(snap_keyword.clips.len(), 1);
    assert_eq!(snap_keyword.clips[0].id, oldest_id);

    // 2. Regex search also falls back to cold storage and recalls `oldest_id`.
    actor.set_search_query("/ANCIENT_COLD_SENTINEL_[A-Z]+_00/")?;
    let _ = actor.load_cold_clip(oldest_id)?;
    let snap_regex = actor.current_snapshot();
    assert_eq!(snap_regex.clips.len(), 1);
    assert_eq!(snap_regex.clips[0].id, oldest_id);

    // 3. Source-application filter (`app:legacymainframe`) recalls `oldest_id` from cold storage.
    actor.set_search_query("app:legacymainframe")?;
    let _ = actor.load_cold_clip(oldest_id)?;
    let snap_app = actor.current_snapshot();
    assert_eq!(snap_app.clips.len(), 1);
    assert_eq!(snap_app.clips[0].id, oldest_id);

    // 4. On-demand paste payload and undo snapshot work seamlessly for cold-storage items.
    let paste_payload = actor.load_paste_payload(oldest_id, false)?;
    assert_eq!(
        paste_payload,
        ClipboardPayload::Text {
            plain: "ANCIENT_COLD_SENTINEL_OMEGA_00unique payload body".to_owned(),
        }
    );

    let undo_snap = actor
        .capture_undo_snapshot(oldest_id, 1024 * 1024)?
        .ok_or("expected lossless undo snapshot for cold clip")?;
    assert!(
        actor
            .execute_delete_item(cbx_domain::DeleteItemCommand::new(oldest_id))
            .is_committed()
    );
    assert_eq!(actor.current_snapshot().total_clip_count, 29);

    let restored_id = actor
        .restore_deleted_item(undo_snap)?
        .ok_or("expected restored cold clip id")?;
    assert_eq!(actor.current_snapshot().total_clip_count, 30);
    assert!(
        actor
            .load_cold_clip(restored_id)?
            .full_text
            .contains("ANCIENT_COLD_SENTINEL_OMEGA_00unique")
    );

    actor.shutdown();
    Ok(())
}

#[test]
fn actor_concurrent_commands_publish_password_free_snapshots_and_load_vault_secrets_on_demand()
-> TestResult {
    let dir = TempDirGuard::new("actor_vault_isolation")?;
    let (service, vault) = open_services(dir.path())?;
    let config = AppConfig::default();

    let observed_revisions: Arc<std::sync::Mutex<Vec<u64>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let rev_sink = Arc::clone(&observed_revisions);
    let wakeup = Arc::new(move |rev: u64| {
        if let Ok(mut guard) = rev_sink.lock() {
            guard.push(rev);
        }
    });

    let engine = CoreEngine::with_options(service, vault, config, 64, Some(wakeup))?;
    let actor = CoreEngineActor::spawn(engine)?;
    let reader_handle = actor.snapshot_handle();

    actor.init_vault_with_passphrase(b"master-pass-2026", false)?;

    let secret_pw_alpha = "TopSecret!VaultCredential#Alpha_9911";
    let secret_pw_beta = "TopSecret!VaultCredential#Beta_8822";

    let vid_alpha = actor.create_vault_entry(VaultEntryDraft::basic(
        "Corp Prod SSH",
        "admin@corp.example",
        secret_pw_alpha,
        "bastion host",
        true,
    ))?;
    let vid_beta = actor.create_vault_entry(VaultEntryDraft::basic(
        "Registry Token",
        "ci-bot@corp.example",
        secret_pw_beta,
        "container registry",
        false,
    ))?;

    // Spawn concurrent producer threads and lock-free snapshot reader threads.
    let mut workers = Vec::new();
    for tid in 0..4usize {
        let actor_cloned = actor.clone();
        workers.push(thread::spawn(move || -> Result<(), ClipboardXError> {
            for step in 0..10usize {
                let maybe_id = actor_cloned.ingest_event(CapturedClipboardEvent {
                    payload: ClipboardPayload::Text {
                        plain: format!("concurrent-worker-{tid}-step-{step}"),
                    },
                    native_formats: Vec::new(),
                    source_app_name: Some(format!("WorkerApp{tid}")),
                    source_app_id: None,
                    source_window_title: None,
                    captured_at_ms: 50_000 + (tid * 100 + step) as i64,
                })?;
                if step % 3 == 0
                    && let Some(id) = maybe_id
                {
                    let _ = actor_cloned.toggle_favorite(id)?;
                }
                if step % 5 == 0 {
                    actor_cloned.set_active_tab(if tid % 2 == 0 {
                        FilterTab::Accounts
                    } else {
                        FilterTab::All
                    })?;
                }
            }
            Ok(())
        }));
    }

    let reader_for_thread = reader_handle.clone();
    let reader_worker = thread::spawn(move || -> Result<(), String> {
        let mut last_rev = 0u64;
        for _ in 0..64 {
            let snap = reader_for_thread.load_full();
            if snap.revision < last_rev {
                return Err(format!(
                    "snapshot revision regressed: {} < {}",
                    snap.revision, last_rev
                ));
            }
            last_rev = snap.revision;

            let serialized_rows =
                serde_json::to_string(&*snap.vault_rows).map_err(|e| e.to_string())?;
            if serialized_rows.contains(secret_pw_alpha) || serialized_rows.contains(secret_pw_beta)
            {
                return Err("RenderSnapshot.vault_rows leaked plaintext password!".to_owned());
            }
        }
        Ok(())
    });

    for w in workers {
        w.join()
            .map_err(|_| std::io::Error::other("producer thread panicked"))??;
    }
    reader_worker
        .join()
        .map_err(|_| std::io::Error::other("reader thread panicked"))?
        .map_err(std::io::Error::other)?;

    actor.set_filter(ViewFilterState::default())?;
    let snap_unlocked = actor.current_snapshot();
    assert!(snap_unlocked.vault_exists);
    assert!(snap_unlocked.vault_has_passphrase);
    assert!(snap_unlocked.vault_unlocked);
    assert_eq!(snap_unlocked.vault_rows.len(), 2);

    // Double-check serialized `vault_rows` contains usernames/titles and zero password bytes.
    let rows_json = serde_json::to_string(&*snap_unlocked.vault_rows)?;
    assert!(rows_json.contains("Corp Prod SSH"));
    assert!(rows_json.contains("admin@corp.example"));
    assert!(!rows_json.contains(secret_pw_alpha));
    assert!(!rows_json.contains(secret_pw_beta));

    // On-demand `LoadVaultSecret` decrypts and returns `VaultSecretDetail` for each entry.
    let detail_alpha = actor.load_vault_secret(vid_alpha)?;
    assert_eq!(detail_alpha.title, "Corp Prod SSH");
    assert_eq!(detail_alpha.password, secret_pw_alpha);
    assert!(detail_alpha.auto_submit);

    let detail_beta = actor.load_vault_secret(vid_beta)?;
    assert_eq!(detail_beta.password, secret_pw_beta);

    // Locking the vault clears `vault_rows` from the snapshot and blocks secret loading.
    actor.lock_vault()?;
    let locked_check = actor.load_vault_secret(vid_alpha);
    assert!(matches!(
        locked_check,
        Err(ClipboardXError::Storage(StorageError::VaultLocked))
    ));
    let snap_locked = actor.current_snapshot();
    assert!(!snap_locked.vault_unlocked);
    assert!(snap_locked.vault_rows.is_empty());

    // Monotonic wakeup revisions check.
    if let Ok(revs) = observed_revisions.lock() {
        assert!(!revs.is_empty());
        for pair in revs.windows(2) {
            assert!(pair[0] < pair[1], "wakeup revisions must increase strictly");
        }
    }

    actor.shutdown();
    Ok(())
}

#[test]
fn proptest_core_engine_hot_index_stays_100_percent_consistent_with_sqlite_ssot() -> TestResult {
    let mut runner_cfg = Config::with_cases(24);
    runner_cfg.failure_persistence = None;
    let mut runner = TestRunner::new(runner_cfg);

    let strategy = prop_vec((any::<u8>(), any::<u8>(), any::<u8>()), 36..60);

    runner
        .run(&strategy, |steps| {
            let dir =
                TempDirGuard::new("sqlite_ssot").map_err(|e| TestCaseError::fail(e.to_string()))?;
            let (service, vault) =
                open_services(dir.path()).map_err(|e| TestCaseError::fail(e.to_string()))?;
            let mut engine =
                CoreEngine::with_options(service, vault, AppConfig::default(), 8, None)
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;

            let grp_a = engine
                .create_group("GroupA")
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let grp_b = engine
                .create_group("GroupB")
                .map_err(|e| TestCaseError::fail(e.to_string()))?;

            let mut known_ids: Vec<ClipItemId> = Vec::new();
            let mut ts = 1_000i64;

            for (op_raw, target_seed, arg_seed) in steps {
                ts += 25;
                let op = if known_ids.is_empty() { 0 } else { op_raw % 10 };

                match op {
                    0..=3 => {
                        // Ingest from a bounded pool of 20 contents to exercise dedup & tombstone resurrection.
                        let slot = arg_seed % 20;
                        let maybe_id = engine
                            .ingest_event(CapturedClipboardEvent {
                                payload: ClipboardPayload::Text {
                                    plain: format!("ssot-payload-slot-{slot}"),
                                },
                                native_formats: Vec::new(),
                                source_app_name: Some("PropSuite".to_owned()),
                                source_app_id: None,
                                source_window_title: None,
                                captured_at_ms: ts,
                            })
                            .map_err(|e| TestCaseError::fail(e.to_string()))?;
                        if let Some(id) = maybe_id
                            && !known_ids.contains(&id)
                        {
                            known_ids.push(id);
                        }
                    }
                    4 => {
                        let id = known_ids[usize::from(target_seed) % known_ids.len()];
                        let _ = engine.toggle_favorite(id);
                    }
                    5 => {
                        let id = known_ids[usize::from(target_seed) % known_ids.len()];
                        if arg_seed.is_multiple_of(2) {
                            let _ = engine.pin_item(id);
                        } else {
                            let _ = engine.unpin_item(id);
                        }
                    }
                    6 => {
                        let id = known_ids[usize::from(target_seed) % known_ids.len()];
                        let dir_move = match arg_seed % 3 {
                            0 => PinMoveDirection::Up,
                            1 => PinMoveDirection::Down,
                            _ => PinMoveDirection::Top,
                        };
                        let _ = engine.move_pinned_item(id, dir_move);
                    }
                    7 => {
                        let id = known_ids[usize::from(target_seed) % known_ids.len()];
                        let _ = engine.update_alias(id, &format!("alias-{}", arg_seed % 7));
                        let derived = if arg_seed.is_multiple_of(2) {
                            Some(format!("derived-{}", arg_seed % 5))
                        } else {
                            None
                        };
                        let _ = engine.set_derived_text(id, derived.as_deref());
                    }
                    8 => {
                        let id = known_ids[usize::from(target_seed) % known_ids.len()];
                        let gid = match arg_seed % 3 {
                            0 => None,
                            1 => Some(grp_a),
                            _ => Some(grp_b),
                        };
                        let _ = engine.assign_group(id, gid);
                    }
                    _ => {
                        if arg_seed % 8 == 0 {
                            let _ = engine
                                .clear_unprotected()
                                .map_err(|e| TestCaseError::fail(e.to_string()))?;
                            known_ids.retain(|id| engine.store().clips().get_item(*id).is_ok());
                        } else {
                            let idx = usize::from(target_seed) % known_ids.len();
                            let id = known_ids.swap_remove(idx);
                            let was_active = engine.store().clips().get_item(id).is_ok();
                            let outcome =
                                engine.execute_delete_item(cbx_domain::DeleteItemCommand::new(id));
                            if was_active {
                                if !outcome.is_committed() {
                                    return Err(TestCaseError::fail(format!(
                                        "delete_item on active row failed: {outcome:?}"
                                    )));
                                }
                            } else if !matches!(
                                outcome,
                                cbx_domain::WriteOutcome::Rejected {
                                    reason: cbx_domain::WriteRejectReason::NotFound,
                                    ..
                                }
                            ) {
                                return Err(TestCaseError::fail(format!(
                                    "delete_item on already-retracted row must return NotFound, got {outcome:?}"
                                )));
                            }
                        }
                    }
                }

                engine
                    .verify_hot_index_matches_sqlite()
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;
            }

            Ok(())
        })
        .map_err(|err| std::io::Error::other(err.to_string()))?;

    Ok(())
}

#[test]
fn counterexample_engine_batch_delete_624_items_publishes_single_snapshot_and_refills_cold_overflow()
-> TestResult {
    let dir = TempDirGuard::new("batch_624_single_rev")?;
    let (service, vault) = open_services(dir.path())?;
    let mut engine = CoreEngine::with_options(service, vault, AppConfig::default(), 128, None)?;

    let pin_id = engine
        .ingest_event(CapturedClipboardEvent {
            payload: ClipboardPayload::Text {
                plain: "protected-top-pinned".to_owned(),
            },
            native_formats: Vec::new(),
            source_app_name: Some("Notes".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: 1_000,
        })?
        .ok_or("expected pinned item id")?;
    engine.pin_item(pin_id)?;

    let fav_id = engine
        .ingest_event(CapturedClipboardEvent {
            payload: ClipboardPayload::Text {
                plain: "protected-favorited".to_owned(),
            },
            native_formats: Vec::new(),
            source_app_name: Some("Notes".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: 2_000,
        })?
        .ok_or("expected favorited item id")?;
    let _ = engine.toggle_favorite(fav_id)?;

    let mut clear_ids = Vec::with_capacity(624);
    for idx in 0..624usize {
        let id = engine
            .ingest_event(CapturedClipboardEvent {
                payload: ClipboardPayload::Text {
                    plain: format!("ephemeral-batch-entry-{idx}"),
                },
                native_formats: Vec::new(),
                source_app_name: Some("Capture".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 3_000 + idx as i64,
            })?
            .ok_or("expected ephemeral item id")?;
        clear_ids.push(id);
    }

    let rev_before = engine.snapshot_handle().load().revision;
    let budget = UndoCaptureBudget {
        max_items: 64,
        max_single_blob_bytes: 16 * 1024 * 1024,
        max_total_blob_bytes: 32 * 1024 * 1024,
    };
    let (deleted, snapshots) = engine.delete_items_batch(&clear_ids, Some(budget))?;
    let snap_after = engine.snapshot_handle().load();

    assert_eq!(deleted, 624);
    assert!(
        snapshots.is_empty(),
        "batches exceeding max_items must skip in-memory undo snapshot capture"
    );
    assert_eq!(
        snap_after.revision,
        rev_before + 1,
        "batch deleting 624 items must publish strictly one RenderSnapshot revision"
    );
    assert_eq!(snap_after.total_clip_count, 2);
    engine.verify_hot_index_matches_sqlite()?;
    Ok(())
}

#[test]
fn property_undo_capture_budget_enforces_item_and_aggregate_byte_ceilings() -> TestResult {
    let dir = TempDirGuard::new("prop_undo_budget")?;
    let (service, vault) = open_services(dir.path())?;
    let mut engine = CoreEngine::with_options(service, vault, AppConfig::default(), 64, None)?;

    let mut ids = Vec::with_capacity(12);
    for i in 0..12usize {
        let mut payload = vec![b'A' + (i as u8 % 26); 2048];
        payload[0] = i as u8;
        let blob_hash = engine.store().blobs().put_uncompressed_bytes(&payload)?;
        let id = engine
            .store()
            .clips()
            .upsert_item(&cbx_storage::NewClipRecord {
                content_hash: format!("img_budget_hash_{i}"),
                kind: ClipKind::Image,
                subtype: SmartSubtype::Plain,
                detected_lang: None,
                preview_text: format!("Image {i}"),
                search_text: format!("Image {i}"),
                pinyin_index: String::new(),
                thumb_ref: None,
                meta_json: "{}".to_owned(),
                source_app_name: Some("Shot".to_owned()),
                source_app_id: None,
                byte_size: payload.len() as u64,
                timestamp_ms: 10_000 + i as i64,
                formats: vec![cbx_domain::NewFormatRecord::canonical_blob(
                    cbx_domain::CANONICAL_MIME_IMAGE_PNG,
                    blob_hash,
                    payload.len() as u64,
                )],
            })?;
        ids.push(id);
    }
    engine.reload_from_storage()?;

    for max_items in [0usize, 4, 12, 20] {
        for max_total in [0usize, 5_000, 12_000, 64_000] {
            let budget = UndoCaptureBudget {
                max_items,
                max_single_blob_bytes: 4_096,
                max_total_blob_bytes: max_total,
            };
            let captured = cbx_engine::capture_items_for_undo_bounded(engine.store(), &ids, budget);
            if ids.len() > max_items {
                assert!(captured.is_empty());
            } else {
                let expected_complete = ids.len().min(max_total / 2048);
                assert_eq!(
                    captured.len(),
                    expected_complete,
                    "only items whose full CAS blobs fit within max_total={max_total} may be captured"
                );
                for snap in &captured {
                    let required_hashes: usize = snap
                        .formats
                        .iter()
                        .filter(|f| f.blob_hash.is_some())
                        .count();
                    assert_eq!(
                        snap.format_blobs.len(),
                        required_hashes,
                        "captured undo snapshot must never omit referenced blobs"
                    );
                }
                let total_bytes: usize = captured
                    .iter()
                    .map(|s| {
                        s.format_blobs.iter().map(|(_, b)| b.len()).sum::<usize>()
                            + s.thumb_bytes.as_ref().map_or(0, Vec::len)
                    })
                    .sum();
                assert!(
                    total_bytes <= max_total,
                    "captured {total_bytes} bytes exceeding aggregate cap {max_total}"
                );
            }
        }
    }

    let full_budget = UndoCaptureBudget {
        max_items: 16,
        max_single_blob_bytes: 8_192,
        max_total_blob_bytes: 65_536,
    };
    let rev0 = engine.snapshot_handle().load().revision;
    let (del_n, snaps) = engine.delete_items_batch(&ids, Some(full_budget))?;
    assert_eq!(del_n, 12);
    assert_eq!(snaps.len(), 12);
    let rev1 = engine.snapshot_handle().load().revision;
    assert_eq!(rev1, rev0 + 1);

    let restore_report = engine.restore_deleted_items_batch(&snaps)?;
    assert_eq!(restore_report.restored_count, 12);
    assert!(restore_report.first_restored_id.is_some());
    let rev2 = engine.snapshot_handle().load().revision;
    assert_eq!(rev2, rev1 + 1);
    engine.verify_hot_index_matches_sqlite()?;

    Ok(())
}

#[test]
fn partial_mirror_page_matches_sqlite_even_when_old_protected_rows_fill_it() -> TestResult {
    let dir = TempDirGuard::new("protected_gap")?;
    let (service, vault) = open_services(dir.path())?;
    let group = service.taxonomy().create_group("kept", 0)?;
    let mut engine =
        CoreEngine::with_options(service.clone(), vault, AppConfig::default(), 3, None)?;
    let mut ids = Vec::new();
    for i in 0..7 {
        ids.push(engine.create_text_item(&format!("entry {i}"), "", (i == 0).then_some(group))?);
    }
    for step in 0..6 {
        match step {
            1 => engine.reload_from_storage()?,
            2 => engine.assign_group(ids[0], None)?,
            3 => {
                engine.pin_item(ids[1])?;
            }
            4 => {
                engine.unpin_item(ids[1])?;
            }
            5 => {
                assert!(
                    engine
                        .execute_delete_item(cbx_domain::DeleteItemCommand::new(ids[6]))
                        .is_committed()
                );
            }
            _ => {}
        }
        for tab in [FilterTab::All, FilterTab::Text] {
            for limit in 1..=8 {
                let page = engine.query_summaries_hybrid(tab, None, "", None, limit)?;
                let expected = service
                    .clips()
                    .query_summary_rows_only(tab, None, true, limit)?;
                let ids = |rows: &[ClipSummary]| rows.iter().map(|r| r.id).collect::<Vec<_>>();
                assert_eq!(ids(&page), ids(&expected), "limit={limit}, step={step}");
            }
        }
    }
    Ok(())
}

#[test]
fn property_locate_clip_timeline_index_matches_complete_and_partial_mirrors() -> TestResult {
    for (label, soft_cap, hide_favorites_in_all) in [
        ("complete_hide_fav", 200usize, true),
        ("complete_show_fav", 200usize, false),
        ("partial_hide_fav", 8usize, true),
        ("partial_show_fav", 8usize, false),
    ] {
        let dir = TempDirGuard::new(&format!("locate_tl_{label}"))?;
        let (service, vault) = open_services(dir.path())?;
        let mut config = AppConfig::default();
        config.portable.hide_favorites_in_all = hide_favorites_in_all;

        let mut engine = CoreEngine::with_options(service, vault, config, soft_cap, None)?;
        let mut ids = Vec::with_capacity(32);
        for idx in 0..32_i64 {
            let id = engine
                .ingest_event(CapturedClipboardEvent {
                    payload: ClipboardPayload::Text {
                        plain: format!("timeline clip #{idx:02}"),
                    },
                    native_formats: Vec::new(),
                    source_app_name: Some("Editor".to_owned()),
                    source_app_id: None,
                    source_window_title: None,
                    captured_at_ms: 50_000 + (idx / 2) * 100,
                })?
                .ok_or("expected ingested clip id")?;
            ids.push(id);
        }
        engine.pin_item(ids[3])?;
        engine.pin_item(ids[19])?;
        engine.toggle_favorite(ids[7])?;
        engine.toggle_favorite(ids[25])?;

        assert_eq!(engine.hot_index().is_complete_mirror(), soft_cap >= 32);

        for tab in [FilterTab::All, FilterTab::Favorites, FilterTab::Text] {
            let ordered = engine.query_summaries_hybrid(tab, None, "", None, 100)?;
            for (expected_idx, summary) in ordered.iter().enumerate() {
                assert_eq!(
                    engine.locate_clip_timeline_index(summary.id, tab)?,
                    Some(expected_idx),
                    "engine rank mismatch in {label} on {tab:?} for {:?}",
                    summary.id
                );
            }
            for &id in &ids {
                if !ordered.iter().any(|s| s.id == id) {
                    assert_eq!(engine.locate_clip_timeline_index(id, tab)?, None);
                }
            }
        }

        let actor = CoreEngineActor::spawn(engine)?;
        let deepest_ordinary = ids[0];
        let full_all = actor.current_snapshot();
        let expected_pos = actor.locate_clip_timeline_index(deepest_ordinary, FilterTab::All)?;
        assert!(expected_pos.is_some());
        if let Some(pos) = expected_pos {
            actor.set_filter(ViewFilterState {
                active_tab: FilterTab::All,
                active_group_id: None,
                search_query: String::new(),
                active_app: None,
                limit: pos + 5,
            })?;
            actor.sync_barrier()?;
            let refreshed = actor.current_snapshot();
            assert_eq!(
                refreshed.clips.get(pos).map(|c| c.id),
                Some(deepest_ordinary)
            );
            let _ = full_all;
        }
        actor.shutdown();
    }
    Ok(())
}

#[test]
fn counterexample_update_config_tightening_max_items_and_otp_immediately_prunes_history()
-> TestResult {
    let dir = TempDirGuard::new("config_immediate_prune")?;
    let (service, vault) = open_services(dir.path())?;
    let mut cfg = AppConfig::default();
    cfg.portable.retention.max_items = 100;
    cfg.portable.auto_expire_otp_seconds = 0;

    let mut engine = CoreEngine::with_options(service, vault, cfg.clone(), 64, None)?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    // Insert 8 regular clips plus 1 stale OTP captured 10 minutes ago.
    let _ = engine.ingest_event(CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: "Your verification code is 849201".to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some("Mail".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: now_ms.saturating_sub(600_000),
    })?;
    for idx in 0..8usize {
        let _ = engine.ingest_event(CapturedClipboardEvent {
            payload: ClipboardPayload::Text {
                plain: format!("retention clip #{idx}"),
            },
            native_formats: Vec::new(),
            source_app_name: Some("Notes".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: now_ms.saturating_sub(10_000) + idx as i64 * 100,
        })?;
    }
    assert_eq!(engine.snapshot_handle().load().total_clip_count, 9);

    // Enabling OTP auto-expiry immediately purges the 10-minute-old OTP.
    let mut otp_cfg = cfg.clone();
    otp_cfg.portable.auto_expire_otp_seconds = 60;
    engine.update_config(otp_cfg.clone())?;
    assert_eq!(engine.snapshot_handle().load().total_clip_count, 8);

    // Tightening retention.max_items to 3 immediately prunes oldest unpinned clips down to 3.
    let mut tight_cfg = otp_cfg;
    tight_cfg.portable.retention.max_items = 3;
    engine.update_config(tight_cfg)?;
    assert_eq!(engine.snapshot_handle().load().total_clip_count, 3);
    Ok(())
}

#[test]
fn property_config_change_prune_predicates_fire_iff_limit_is_enabled_or_tightened() {
    use cbx_engine::{should_prune_retention_on_config_change, should_purge_otp_on_config_change};

    let values = [0_u32, 30, 60, 180, 500];
    for &prev_items in &values {
        for &next_items in &values {
            let mut prev = AppConfig::default();
            let mut next = AppConfig::default();
            prev.portable.retention.max_items = prev_items;
            prev.portable.retention.max_days = 0;
            next.portable.retention.max_items = next_items;
            next.portable.retention.max_days = 0;
            let expected = next_items > 0 && (prev_items == 0 || next_items < prev_items);
            assert_eq!(
                should_prune_retention_on_config_change(&prev, &next),
                expected
            );
        }
    }
    for &prev_otp in &values {
        for &next_otp in &values {
            let mut prev = AppConfig::default();
            let mut next = AppConfig::default();
            prev.portable.auto_expire_otp_seconds = prev_otp;
            next.portable.auto_expire_otp_seconds = next_otp;
            let expected = next_otp > 0 && (prev_otp == 0 || next_otp < prev_otp);
            assert_eq!(should_purge_otp_on_config_change(&prev, &next), expected);
        }
    }

    // Enabling separate image retention when global policy is unlimited triggers an immediate prune.
    let mut prev_unlimited = AppConfig::default();
    prev_unlimited.portable.retention.max_days = 0;
    prev_unlimited.portable.retention.max_items = 0;
    let mut next_split = prev_unlimited.clone();
    next_split.portable.retention.enable_separate_image_policy();
    assert!(should_prune_retention_on_config_change(
        &prev_unlimited,
        &next_split
    ));

    // Tightening image_max_days or image_max_items triggers prune; loosening does not.
    let mut tighter_img = next_split.clone();
    tighter_img.portable.retention.image_max_days = Some(7);
    assert!(should_prune_retention_on_config_change(
        &next_split,
        &tighter_img
    ));
    let mut looser_img = next_split.clone();
    looser_img.portable.retention.image_max_days = Some(90);
    looser_img.portable.retention.image_max_items = Some(2000);
    assert!(!should_prune_retention_on_config_change(
        &next_split,
        &looser_img
    ));

    // Disabling separate image retention back into a bounded shared item cap triggers prune.
    let mut prev_bounded_split = AppConfig::default();
    prev_bounded_split.portable.retention.max_days = 0;
    prev_bounded_split.portable.retention.max_items = 2000;
    prev_bounded_split
        .portable
        .retention
        .enable_separate_image_policy();
    let mut next_shared = prev_bounded_split.clone();
    next_shared
        .portable
        .retention
        .disable_separate_image_policy();
    assert!(should_prune_retention_on_config_change(
        &prev_bounded_split,
        &next_shared
    ));
}
