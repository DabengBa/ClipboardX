//! Invariants proving that budget-truncated synchronization preserves per-peer group-clock
//! replay progress, never prematurely clears `sync_group_clock_replay_pending`, survives real
//! child-process kills across every persistence boundary, stays isolated across repository epoch
//! resets and peer failures, and surfaces accurate completion status across all sync entry points.

mod common;
#[path = "common/services.rs"]
mod services;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use cbx_domain::{
    AppConfig, CapturedClipboardEvent, ClipboardPayload, Group, SyncCompletionStatus,
    SyncDirection, WebDavSyncTrigger,
};
use cbx_engine::{
    CoreEngine, CoreEngineActor, E2eeSyncCoordinator, InMemorySyncTransport, SyncError,
    SyncTransport,
};
use cbx_storage::{BlobStore, HistoryStore};
use cbx_sync::{
    ConditionalGetResult, RemoteFileMeta, SyncNetworkPhaseResult, SyncRuntimeCache,
    persist_webdav_sync_outcome,
};
use common::TempDirGuard;
use rusqlite::Connection;
use services::open_services;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const TEST_PASSPHRASE: &[u8] = b"replay-truncation-passphrase-2026";
const GROUP_CLOCK_REPLAY_PENDING_KEY: &str = "sync_v2:fixture:sync_group_clock_replay_pending";
const GROUP_CLOCK_REPLAY_PEER_PREFIX: &str = "sync_v2:fixture:sync_group_clock_replay_seq:";
const REMOTE_PEER_WATERMARK_PREFIX: &str = "sync_v2:fixture:sync_remote_seq:";

fn scoped_watermark(scope: &str, key: &str) -> String {
    format!("sync_v2:{scope}:{key}")
}

fn text_event(text: &str, ts_ms: i64) -> CapturedClipboardEvent {
    CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: text.to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some("ReplayTruncTest".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: ts_ms,
    }
}

fn open_history_store(dir: &Path) -> Result<HistoryStore, Box<dyn std::error::Error>> {
    let blobs = Arc::new(BlobStore::new(dir.join("blobs"))?);
    Ok(HistoryStore::open(&dir.join("history.db"), blobs)?)
}

fn sorted_group_names(store: &HistoryStore) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut names: Vec<String> = store
        .taxonomy()
        .list_groups()?
        .into_iter()
        .map(|g: Group| g.name)
        .collect();
    names.sort();
    Ok(names)
}

fn read_group_clocks(
    db_path: &Path,
) -> Result<BTreeMap<String, (String, i64)>, Box<dyn std::error::Error>> {
    let conn = Connection::open(db_path)?;
    let mut stmt = conn.prepare(
        "SELECT group_name, last_hlc, is_deleted FROM sync_group_clocks ORDER BY group_name ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            (r.get::<_, String>(1)?, r.get::<_, i64>(2)?),
        ))
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (k, v) = row?;
        out.insert(k, v);
    }
    Ok(out)
}

fn seed_legacy_group_members(db_path: &Path) -> TestResult {
    let db = Connection::open(db_path)?;
    for (group, uuid) in [
        ("AlphaInit", "018f0000-0000-7000-8000-000000000801"),
        ("BetaGroup", "018f0000-0000-7000-8000-000000000802"),
    ] {
        db.execute(
            "INSERT INTO groups (name, created_at) VALUES (?1, 1)",
            [group],
        )?;
        db.execute(
            "INSERT INTO clip_items (
                content_hash, kind, preview_text, search_text, sync_uuid, group_id, created_at, updated_at
             ) VALUES (?1, 'text', ?1, ?1, ?2, (SELECT id FROM groups WHERE name = ?3), 1, 1)",
            rusqlite::params![format!("member-{group}"), uuid, group],
        )?;
    }
    Ok(())
}

fn read_group_members(db_path: &Path) -> Result<Vec<(String, Option<String>)>, rusqlite::Error> {
    let db = Connection::open(db_path)?;
    let mut stmt = db.prepare(
        "SELECT c.sync_uuid, g.name FROM clip_items c LEFT JOIN groups g ON g.id = c.group_id
         WHERE c.lifecycle_state = 'active' ORDER BY c.sync_uuid",
    )?;
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}

struct PeerHistory {
    peer_a_id: String,
    peer_b_id: String,
    wm_a: i64,
    wm_b: i64,
    repo_epoch: i64,
}

fn seed_two_peer_group_history(
    transport: &dyn SyncTransport,
) -> Result<PeerHistory, Box<dyn std::error::Error>> {
    let dir_a = TempDirGuard::new("replay_trunc_peer_a")?;
    let dir_b = TempDirGuard::new("replay_trunc_peer_b")?;
    let dir_probe = TempDirGuard::new("replay_trunc_probe")?;

    let store_a = open_history_store(dir_a.path())?;
    let store_b = open_history_store(dir_b.path())?;

    // Peer A publishes 3 distinct batches (create -> rename -> independent group).
    let g_alpha = store_a
        .taxonomy()
        .create_group("AlphaInit", 1_700_000_001_000)?;
    E2eeSyncCoordinator::sync_once(&store_a, transport, TEST_PASSPHRASE, 1_700_000_001_000)?;
    store_a.taxonomy().rename_group(g_alpha, "AlphaRenamed")?;
    E2eeSyncCoordinator::sync_once(&store_a, transport, TEST_PASSPHRASE, 1_700_000_002_000)?;
    let _g_extra = store_a
        .taxonomy()
        .create_group("AlphaExtra", 1_700_000_003_000)?;
    E2eeSyncCoordinator::sync_once(&store_a, transport, TEST_PASSPHRASE, 1_700_000_003_000)?;

    // Peer B pulls A, then publishes delete + recreate + independent group across 2 batches.
    E2eeSyncCoordinator::sync_once(&store_b, transport, TEST_PASSPHRASE, 1_700_000_004_000)?;
    if let Some(g) = store_b
        .taxonomy()
        .list_groups()?
        .into_iter()
        .find(|g| g.name == "AlphaRenamed")
    {
        store_b.taxonomy().delete_group(g.id)?;
    }
    E2eeSyncCoordinator::sync_once(&store_b, transport, TEST_PASSPHRASE, 1_700_000_005_000)?;
    let _g_recreated = store_b
        .taxonomy()
        .create_group("AlphaRenamed", 1_700_000_006_000)?;
    E2eeSyncCoordinator::sync_once(&store_b, transport, TEST_PASSPHRASE, 1_700_000_006_000)?;
    let _g_beta = store_b
        .taxonomy()
        .create_group("BetaGroup", 1_700_000_006_001)?;
    E2eeSyncCoordinator::sync_once(&store_b, transport, TEST_PASSPHRASE, 1_700_000_006_001)?;

    let peer_a_id = store_a.sync_oplog().local_sync_node_id()?;
    let peer_b_id = store_b.sync_oplog().local_sync_node_id()?;

    let store_probe = open_history_store(dir_probe.path())?;
    E2eeSyncCoordinator::sync_once(&store_probe, transport, TEST_PASSPHRASE, 1_700_000_007_000)?;
    let scope = transport.watermark_scope();
    let wm_a = store_probe
        .sync_oplog()
        .get_sync_watermark(&scoped_watermark(
            scope,
            &format!("sync_remote_seq:{peer_a_id}"),
        ))?;
    let wm_b = store_probe
        .sync_oplog()
        .get_sync_watermark(&scoped_watermark(
            scope,
            &format!("sync_remote_seq:{peer_b_id}"),
        ))?;
    let repo_epoch = store_probe
        .sync_oplog()
        .get_sync_watermark(&scoped_watermark(scope, "sync_repo_epoch:current"))?;

    assert!(wm_a > 0 && wm_b > 0 && repo_epoch > 0);

    Ok(PeerHistory {
        peer_a_id,
        peer_b_id,
        wm_a,
        wm_b,
        repo_epoch,
    })
}

fn stamp_legacy_pending_replay(
    store: &HistoryStore,
    scope: &str,
    repo_epoch: i64,
    peer_a_id: &str,
    wm_a: i64,
    peer_b_id: &str,
    wm_b: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    store.sync_oplog().set_sync_watermark(
        &scoped_watermark(scope, "sync_repo_epoch:current"),
        repo_epoch,
    )?;
    store.sync_oplog().set_sync_watermark(
        &scoped_watermark(scope, &format!("sync_remote_seq:{peer_a_id}")),
        wm_a,
    )?;
    store.sync_oplog().set_sync_watermark(
        &scoped_watermark(scope, &format!("sync_remote_seq:{peer_b_id}")),
        wm_b,
    )?;
    store.sync_oplog().set_sync_watermark(
        &scoped_watermark(scope, "sync_group_clock_replay_pending"),
        1,
    )?;
    Ok(())
}

/// Verifies tight-budget truncated group-clock replay makes observable per-round cursor progress,
/// keeps normal high peer watermarks intact, preserves `sync_group_clock_replay_pending=1` until
/// the final batch confirms, and converges to exact parity with a wide-budget control database.
#[test]
fn truncated_group_clock_replay_preserves_progress_and_converges_to_wide_budget_control()
-> TestResult {
    let transport = InMemorySyncTransport::new();
    let PeerHistory {
        peer_a_id,
        peer_b_id,
        wm_a,
        wm_b,
        repo_epoch,
    } = seed_two_peer_group_history(&transport)?;

    let dir_wide = TempDirGuard::new("replay_trunc_wide_ctrl")?;
    let dir_tight = TempDirGuard::new("replay_trunc_tight")?;
    let store_wide = open_history_store(dir_wide.path())?;
    let store_tight = open_history_store(dir_tight.path())?;
    seed_legacy_group_members(&dir_wide.path().join("history.db"))?;
    seed_legacy_group_members(&dir_tight.path().join("history.db"))?;

    stamp_legacy_pending_replay(
        &store_wide,
        transport.watermark_scope(),
        repo_epoch,
        &peer_a_id,
        wm_a,
        &peer_b_id,
        wm_b,
    )?;
    stamp_legacy_pending_replay(
        &store_tight,
        transport.watermark_scope(),
        repo_epoch,
        &peer_a_id,
        wm_a,
        &peer_b_id,
        wm_b,
    )?;

    let wide_report = E2eeSyncCoordinator::sync_once(
        &store_wide,
        &transport,
        TEST_PASSPHRASE,
        1_700_000_008_000,
    )?;
    assert!(wide_report.is_complete());
    assert_eq!(
        store_wide
            .sync_oplog()
            .get_sync_watermark(GROUP_CLOCK_REPLAY_PENDING_KEY)?,
        0
    );
    let expected_groups = sorted_group_names(&store_wide)?;
    let expected_clocks = read_group_clocks(&dir_wide.path().join("history.db"))?;
    let expected_members = read_group_members(&dir_wide.path().join("history.db"))?;
    assert_eq!(expected_members.len(), 2);
    assert_eq!(expected_members[1].1.as_deref(), Some("BetaGroup"));

    // Budget sized to admit exactly one replay batch (~800-1150 B) while truncating batch 2+.
    let tight_budget = 1_200usize;
    let mut cache = SyncRuntimeCache::from_persisted(Default::default(), "tight-scope", None);
    let mut truncated_rounds = 0usize;
    let mut total_rounds = 0usize;
    let mut prev_replay_sum = 0i64;

    for round in 1..=12 {
        total_rounds = round;
        let snapshot = E2eeSyncCoordinator::prepare_local_snapshot_for_direction(
            &store_tight,
            "fixture",
            None,
            false,
            SyncDirection::Bidirectional,
        )?;
        let stage = E2eeSyncCoordinator::execute_network_stage_cached_with_budget(
            &snapshot,
            &transport,
            TEST_PASSPHRASE,
            1_700_000_010_000 + (round as i64) * 1000,
            SyncDirection::Bidirectional,
            &mut cache,
            tight_budget,
        )?;
        let SyncNetworkPhaseResult::ReadyToCommit(plan) = stage else {
            panic!("unexpected NeedsFullRescan in replay round {round}");
        };
        assert_eq!(
            plan.pulled_batches.len(),
            1,
            "tight budget must admit one batch per pass (round {round})"
        );
        let was_truncated = plan.truncated_by_budget;
        let candidate_fps = plan.candidate_peer_fingerprints.clone();
        let report = E2eeSyncCoordinator::commit_remote_stage(
            &store_tight,
            plan,
            1_700_000_010_000 + (round as i64) * 1000,
        )?;
        cache.persisted.apply_confirmed_peer_fingerprints(
            repo_epoch,
            candidate_fps,
            &std::collections::BTreeSet::new(),
        );

        // Normal high peer watermarks must remain untouched throughout replay.
        assert_eq!(
            store_tight
                .sync_oplog()
                .get_sync_watermark(&format!("{REMOTE_PEER_WATERMARK_PREFIX}{peer_a_id}"))?,
            wm_a
        );
        assert_eq!(
            store_tight
                .sync_oplog()
                .get_sync_watermark(&format!("{REMOTE_PEER_WATERMARK_PREFIX}{peer_b_id}"))?,
            wm_b
        );

        let pending = store_tight
            .sync_oplog()
            .get_sync_watermark(GROUP_CLOCK_REPLAY_PENDING_KEY)?;
        eprintln!(
            "replay round={round} pending={pending} status={}",
            report.status.as_str()
        );
        if was_truncated {
            truncated_rounds += 1;
            assert_eq!(pending, 1, "round {round} truncated: pending must stay 1");
            assert_eq!(report.status, SyncCompletionStatus::PartialProgress);
            assert!(report.has_more_pending);
            assert!(report.replay_remaining);
            assert!(!report.is_complete());

            let replay_cursors = store_tight
                .sync_oplog()
                .list_sync_watermarks_with_prefix(GROUP_CLOCK_REPLAY_PEER_PREFIX)?;
            let replay_sum: i64 = replay_cursors.values().copied().sum();
            eprintln!(
                "replay round={round} cursor_sum={replay_sum} normal_a={wm_a} normal_b={wm_b}"
            );
            assert!(
                replay_sum > prev_replay_sum,
                "round {round} must advance per-peer replay cursor ({prev_replay_sum} -> {replay_sum})"
            );
            prev_replay_sum = replay_sum;
        } else {
            assert_eq!(pending, 0, "final non-truncated round must clear pending");
            assert_eq!(report.status, SyncCompletionStatus::Complete);
            assert!(!report.has_more_pending);
            assert!(!report.replay_remaining);
            assert!(report.is_complete());
            let leftover = store_tight
                .sync_oplog()
                .list_sync_watermarks_with_prefix(GROUP_CLOCK_REPLAY_PEER_PREFIX)?;
            assert!(
                leftover.is_empty(),
                "completed replay must clean temporary replay cursors"
            );
            break;
        }
    }

    assert!(
        truncated_rounds >= 3,
        "expected multi-round truncation across 5 batches (got {truncated_rounds})"
    );
    assert!(
        total_rounds <= 6,
        "replay must converge in bounded rounds (took {total_rounds})"
    );
    assert_eq!(sorted_group_names(&store_tight)?, expected_groups);
    assert_eq!(
        read_group_clocks(&dir_tight.path().join("history.db"))?,
        expected_clocks
    );
    let actual_members = read_group_members(&dir_tight.path().join("history.db"))?;
    assert_eq!(actual_members, expected_members);
    eprintln!("recovered group members={actual_members:?}");

    // Follow-up sync is idempotent and reports Complete with zero pulled events.
    let noop_report = E2eeSyncCoordinator::sync_once(
        &store_tight,
        &transport,
        TEST_PASSPHRASE,
        1_700_000_099_000,
    )?;
    assert!(noop_report.is_complete());
    assert_eq!(noop_report.pulled_events, 0);
    Ok(())
}

/// Transport wrapper that selectively fails fetches for a target peer node ID on demand.
struct PeerFaultTransport {
    inner: InMemorySyncTransport,
    fail_peer_id: Mutex<Option<String>>,
}

impl SyncTransport for PeerFaultTransport {
    fn list_complete_directory(
        &self,
        rel_dir: &str,
    ) -> Result<Option<Vec<cbx_sync::RemoteFileMeta>>, SyncError> {
        self.inner.list_complete_directory(rel_dir)
    }

    fn put_registry(
        &self,
        path: &str,
        bytes: &[u8],
        condition: cbx_sync::RegistryCondition<'_>,
    ) -> Result<cbx_sync::RegistryWrite, SyncError> {
        self.inner.put_registry(path, bytes, condition)
    }

    fn watermark_scope(&self) -> &str {
        self.inner.watermark_scope()
    }

    fn ensure_dir(&self, rel_dir: &str) -> Result<(), SyncError> {
        self.inner.ensure_dir(rel_dir)
    }
    fn get_optional(&self, rel_path: &str) -> Result<Option<Vec<u8>>, SyncError> {
        if let Ok(g) = self.fail_peer_id.lock()
            && let Some(ref peer) = *g
            && rel_path.contains(peer.as_str())
        {
            return Err(SyncError::Transport(format!(
                "injected peer network failure for {peer}"
            )));
        }
        self.inner.get_optional(rel_path)
    }
    fn get_conditional(
        &self,
        rel_path: &str,
        if_none_match: Option<&str>,
    ) -> Result<ConditionalGetResult, SyncError> {
        if let Ok(g) = self.fail_peer_id.lock()
            && let Some(ref peer) = *g
            && rel_path.contains(peer.as_str())
        {
            return Err(SyncError::Transport(format!(
                "injected peer manifest failure for {peer}"
            )));
        }
        self.inner.get_conditional(rel_path, if_none_match)
    }
    fn put_bytes(&self, rel_path: &str, bytes: &[u8]) -> Result<(), SyncError> {
        self.inner.put_bytes(rel_path, bytes)
    }
    fn list_dir_files(&self, rel_dir: &str) -> Result<Vec<String>, SyncError> {
        self.inner.list_dir_files(rel_dir)
    }
    fn list_dir_entries(&self, rel_dir: &str) -> Result<Vec<RemoteFileMeta>, SyncError> {
        self.inner.list_dir_entries(rel_dir)
    }
}

/// Verifies truncated replay combined with peer B network failure, peer B replay-watermark write
/// failure, and a subsequent repository epoch reset with lower sequence numbers from the same
/// peer node IDs.
#[test]
fn truncated_replay_handles_peer_failure_watermark_failure_and_repo_epoch_reset_cleanly()
-> TestResult {
    let fault_transport = PeerFaultTransport {
        inner: InMemorySyncTransport::new(),
        fail_peer_id: Mutex::new(None),
    };
    let PeerHistory {
        peer_a_id,
        peer_b_id,
        wm_a,
        wm_b,
        repo_epoch,
    } = seed_two_peer_group_history(&fault_transport)?;

    let dir_target = TempDirGuard::new("replay_faults_target")?;
    let store = open_history_store(dir_target.path())?;
    stamp_legacy_pending_replay(
        &store,
        fault_transport.watermark_scope(),
        repo_epoch,
        &peer_a_id,
        wm_a,
        &peer_b_id,
        wm_b,
    )?;
    let mut cache = SyncRuntimeCache::from_persisted(Default::default(), "fault-scope", None);

    // 1. Run one tight-budget pass (advances peer A replay cursor, leaves pending=1).
    let snap1 = E2eeSyncCoordinator::prepare_local_snapshot_for_direction(
        &store,
        "fixture",
        None,
        false,
        SyncDirection::Bidirectional,
    )?;
    let SyncNetworkPhaseResult::ReadyToCommit(plan1) =
        E2eeSyncCoordinator::execute_network_stage_cached_with_budget(
            &snap1,
            &fault_transport,
            TEST_PASSPHRASE,
            1_700_000_020_000,
            SyncDirection::Bidirectional,
            &mut cache,
            1_200,
        )?
    else {
        panic!("expected ReadyToCommit");
    };
    assert!(plan1.truncated_by_budget);
    let rep1 = E2eeSyncCoordinator::commit_remote_stage(&store, plan1, 1_700_000_020_000)?;
    assert_eq!(rep1.status, SyncCompletionStatus::PartialProgress);
    assert_eq!(
        store
            .sync_oplog()
            .get_sync_watermark(GROUP_CLOCK_REPLAY_PENDING_KEY)?,
        1
    );

    // 2. Inject peer B network failure during wide-budget retry: network stage fails cleanly and
    //    preserves already-committed peer A replay cursor + pending=1.
    if let Ok(mut g) = fault_transport.fail_peer_id.lock() {
        *g = Some(peer_b_id.clone());
    }
    let snap2 = E2eeSyncCoordinator::prepare_local_snapshot_for_direction(
        &store,
        "fixture",
        None,
        false,
        SyncDirection::Bidirectional,
    )?;
    let net_err = E2eeSyncCoordinator::execute_network_stage_cached_with_budget(
        &snap2,
        &fault_transport,
        TEST_PASSPHRASE,
        1_700_000_021_000,
        SyncDirection::Bidirectional,
        &mut cache,
        64 * 1024,
    );
    assert!(net_err.is_err(), "peer B failure must fail network stage");
    assert_eq!(
        store
            .sync_oplog()
            .get_sync_watermark(GROUP_CLOCK_REPLAY_PENDING_KEY)?,
        1
    );
    if let Ok(mut g) = fault_transport.fail_peer_id.lock() {
        *g = None;
    }

    // 3. Inject SQLite trigger rejecting peer B replay-watermark write: commit must report error,
    //    keep pending=1, and recover cleanly once trigger is removed.
    let replay_b_key = format!("{GROUP_CLOCK_REPLAY_PEER_PREFIX}{peer_b_id}");
    {
        let conn = Connection::open(dir_target.path().join("history.db"))?;
        conn.execute_batch(&format!(
            "CREATE TRIGGER fail_replay_b BEFORE INSERT ON schema_meta
             WHEN NEW.key = '{replay_b_key}'
             BEGIN SELECT RAISE(ABORT, 'injected replay watermark write failure'); END;"
        ))?;
    }
    let snap3 = E2eeSyncCoordinator::prepare_local_snapshot_for_direction(
        &store,
        "fixture",
        None,
        false,
        SyncDirection::Bidirectional,
    )?;
    let SyncNetworkPhaseResult::ReadyToCommit(plan3) =
        E2eeSyncCoordinator::execute_network_stage_cached_with_budget(
            &snap3,
            &fault_transport,
            TEST_PASSPHRASE,
            1_700_000_022_000,
            SyncDirection::Bidirectional,
            &mut cache,
            64 * 1024,
        )?
    else {
        panic!("expected ReadyToCommit");
    };
    let wm_err = E2eeSyncCoordinator::commit_remote_stage(&store, plan3, 1_700_000_022_000);
    assert!(wm_err.is_err(), "watermark write failure must error out");
    assert_eq!(
        store
            .sync_oplog()
            .get_sync_watermark(GROUP_CLOCK_REPLAY_PENDING_KEY)?,
        1,
        "pending flag must remain 1 after peer B watermark write failure"
    );

    // Drop fault trigger and verify clean convergence.
    {
        let conn = Connection::open(dir_target.path().join("history.db"))?;
        conn.execute_batch("DROP TRIGGER fail_replay_b;")?;
    }
    let converged = E2eeSyncCoordinator::sync_once(
        &store,
        &fault_transport,
        TEST_PASSPHRASE,
        1_700_000_023_000,
    )?;
    assert!(converged.is_complete());
    assert_eq!(
        store
            .sync_oplog()
            .get_sync_watermark(GROUP_CLOCK_REPLAY_PENDING_KEY)?,
        0
    );

    // 4. Now re-arm a stale pending replay cursor on the old repo, wipe the remote repository to
    //    mint a brand-new repo epoch, and publish a lower sequence number from original peer A:
    //    verify old replay progress is atomically cleared and does not pollute the new repo.
    store
        .sync_oplog()
        .set_sync_watermark(GROUP_CLOCK_REPLAY_PENDING_KEY, 1)?;
    store
        .sync_oplog()
        .set_sync_watermark(&format!("{GROUP_CLOCK_REPLAY_PEER_PREFIX}{peer_a_id}"), 999)?;

    let fresh_transport = InMemorySyncTransport::new();
    let dir_new = TempDirGuard::new("replay_new_epoch_same_node")?;
    let store_a = open_history_store(dir_new.path())?;
    Connection::open(dir_new.path().join("history.db"))?.execute(
        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('sync_node_id', ?1)",
        [&peer_a_id],
    )?;
    assert_eq!(store_a.sync_oplog().local_sync_node_id()?, peer_a_id);
    let _ = store_a
        .taxonomy()
        .create_group("NewEpochGroup", 1_700_000_030_000)?;
    E2eeSyncCoordinator::sync_once(
        &store_a,
        &fresh_transport,
        TEST_PASSPHRASE,
        1_700_000_030_000,
    )?;

    let reset_report = E2eeSyncCoordinator::sync_once(
        &store,
        &fresh_transport,
        TEST_PASSPHRASE,
        1_700_000_031_000,
    )?;
    assert!(reset_report.is_complete());
    let new_wm = store
        .sync_oplog()
        .get_sync_watermark(&format!("{REMOTE_PEER_WATERMARK_PREFIX}{peer_a_id}"))?;
    assert!(new_wm > 0 && new_wm < wm_a);
    assert_eq!(
        store
            .sync_oplog()
            .get_sync_watermark(GROUP_CLOCK_REPLAY_PENDING_KEY)?,
        0
    );
    assert!(
        store
            .sync_oplog()
            .list_sync_watermarks_with_prefix(GROUP_CLOCK_REPLAY_PEER_PREFIX)?
            .is_empty(),
        "repo epoch reset must atomically clear old replay cursors"
    );
    assert!(
        sorted_group_names(&store)?.contains(&"NewEpochGroup".to_owned()),
        "target must pull new-epoch items from the original peer node ID"
    );
    Ok(())
}

/// Verifies empty-history replay convergence, indivisible oversized batch error without busy
/// loops, and status-record persistence fidelity across direct and engine/host paths.
#[test]
fn entry_point_semantics_cover_empty_replay_oversized_batch_and_partial_status_persistence()
-> TestResult {
    // 1. Empty-history replay (`pending=1` with zero group ops on remote) clears pending cleanly
    //    in one pass without hanging.
    let transport = InMemorySyncTransport::new();
    let dir_src = TempDirGuard::new("replay_empty_src")?;
    let dir_dst = TempDirGuard::new("replay_empty_dst")?;
    let (store_src, vault_src) = open_services(dir_src.path())?;
    let engine_src = CoreEngine::new(store_src, vault_src, AppConfig::default())?;
    let actor_src = CoreEngineActor::spawn(engine_src)?;
    let _ = actor_src.ingest_event(text_event("plain-text-without-groups", 1_700_000_040_000))?;
    actor_src.sync_barrier()?;
    actor_src.shutdown();

    let store_src = open_history_store(dir_src.path())?;
    E2eeSyncCoordinator::sync_once(&store_src, &transport, TEST_PASSPHRASE, 1_700_000_040_500)?;
    let store_dst = open_history_store(dir_dst.path())?;
    E2eeSyncCoordinator::sync_once(&store_dst, &transport, TEST_PASSPHRASE, 1_700_000_041_000)?;
    store_dst
        .sync_oplog()
        .set_sync_watermark(GROUP_CLOCK_REPLAY_PENDING_KEY, 1)?;

    let empty_replay =
        E2eeSyncCoordinator::sync_once(&store_dst, &transport, TEST_PASSPHRASE, 1_700_000_042_000)?;
    assert!(empty_replay.is_complete());
    assert_eq!(empty_replay.pulled_events, 0);
    assert_eq!(
        store_dst
            .sync_oplog()
            .get_sync_watermark(GROUP_CLOCK_REPLAY_PENDING_KEY)?,
        0,
        "empty-history replay must clear pending=1 without hanging"
    );

    // 2. Indivisible first batch exceeding stage budget returns explicit PayloadBudgetExceeded
    //    (not a false Ok(Complete) and never loops).
    let dir_over = TempDirGuard::new("replay_oversized_batch")?;
    let store_over = open_history_store(dir_over.path())?;
    let snap_over = E2eeSyncCoordinator::prepare_local_snapshot_for_direction(
        &store_over,
        "fixture",
        None,
        false,
        SyncDirection::Bidirectional,
    )?;
    let mut cache_over = SyncRuntimeCache::from_persisted(Default::default(), "over-scope", None);
    let err = E2eeSyncCoordinator::execute_network_stage_cached_with_budget(
        &snap_over,
        &transport,
        TEST_PASSPHRASE,
        1_700_000_043_000,
        SyncDirection::Bidirectional,
        &mut cache_over,
        64, // Smaller than SyncCommitPlan + single event
    );
    assert!(
        matches!(err, Err(SyncError::PayloadBudgetExceeded { .. })),
        "indivisible oversized first batch must return explicit PayloadBudgetExceeded"
    );

    // 3. Status persistence preserves previous `last_success_at_ms` on PartialProgress rather than
    //    overwriting it as fully complete, and marks `has_more_pending = true`.
    let dir_status = TempDirGuard::new("replay_status_persist")?;
    let full_ok = persist_webdav_sync_outcome(
        dir_status.path(),
        None,
        1_700_000_050_000,
        WebDavSyncTrigger::Manual,
        Ok(cbx_domain::SyncRunReport {
            pushed_events: 1,
            pulled_events: 1,
            pushed_blobs: 0,
            pulled_blobs: 0,
            status: SyncCompletionStatus::Complete,
            has_more_pending: false,
            replay_remaining: false,
        }),
    );
    assert_eq!(full_ok.record.last_success_at_ms, Some(1_700_000_050_000));
    assert!(!full_ok.record.has_more_pending);

    let partial = persist_webdav_sync_outcome(
        dir_status.path(),
        Some(&full_ok.record),
        1_700_000_060_000,
        WebDavSyncTrigger::AutoPeriodic,
        Ok(cbx_domain::SyncRunReport {
            pushed_events: 0,
            pulled_events: 1,
            pushed_blobs: 0,
            pulled_blobs: 0,
            status: SyncCompletionStatus::PartialProgress,
            has_more_pending: true,
            replay_remaining: true,
        }),
    );
    assert_eq!(
        partial.record.last_success_at_ms,
        Some(1_700_000_050_000),
        "partial sync must NOT advance last_success_at_ms as if fully complete"
    );
    assert_eq!(
        partial.record.completion_status,
        SyncCompletionStatus::PartialProgress
    );
    assert!(partial.record.has_more_pending);
    assert!(partial.record.last_error.is_none());

    Ok(())
}

// --- Loopback WebDAV server & real parent-kills-child crash recovery across 4 boundaries ---

#[cfg(feature = "fault-injection")]
mod crash_recovery {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;
    use std::{io, process::Stdio};

    use cbx_engine::{EngineQueueLimits, WebDavSyncOptions};
    use zeroize::Zeroizing;

    type DavFileMap = Arc<Mutex<BTreeMap<String, (Vec<u8>, u64)>>>;
    const REMOTE_DIR: &str = "/cbx-sync";
    const CHILD_DIR_ENV: &str = "CBX_REPLAY_CRASH_DIR";
    const CHILD_URL_ENV: &str = "CBX_REPLAY_CRASH_URL";
    const CHILD_BUDGET_ENV: &str = "CBX_REPLAY_CRASH_BUDGET";

    #[derive(Debug, Clone)]
    struct ServerDiagnostic {
        allowed_disconnect: bool,
        expected_disconnect_kind: bool,
        kind: io::ErrorKind,
        raw_os_error: Option<i32>,
        message: String,
    }

    struct LoopbackWebDav {
        endpoint_url: String,
        stop: Arc<AtomicBool>,
        allow_expected_disconnect: Arc<AtomicBool>,
        active_connections: Arc<AtomicUsize>,
        diagnostics: Arc<Mutex<Vec<ServerDiagnostic>>>,
        handle: Option<JoinHandle<()>>,
    }

    impl LoopbackWebDav {
        fn spawn() -> std::io::Result<Self> {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?;
            listener.set_nonblocking(true)?;
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let allow_expected_disconnect = Arc::new(AtomicBool::new(false));
            let allow_expected_disconnect_bg = Arc::clone(&allow_expected_disconnect);
            let active_connections = Arc::new(AtomicUsize::new(0));
            let active_connections_bg = Arc::clone(&active_connections);
            let diagnostics = Arc::new(Mutex::new(Vec::new()));
            let diagnostics_bg = Arc::clone(&diagnostics);
            let files: DavFileMap = Arc::new(Mutex::new(BTreeMap::new()));
            let files_bg = Arc::clone(&files);

            let handle = thread::spawn(move || {
                let mut next_etag = 1u64;
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            active_connections_bg.fetch_add(1, Ordering::AcqRel);
                            if let Err(err) =
                                handle_dav_request(&mut stream, &files_bg, &mut next_etag)
                            {
                                let expected_disconnect = matches!(
                                    err.kind(),
                                    io::ErrorKind::BrokenPipe
                                        | io::ErrorKind::ConnectionAborted
                                        | io::ErrorKind::ConnectionReset
                                        | io::ErrorKind::NotConnected
                                ) || err.raw_os_error() == Some(10053);
                                let allowed_disconnect = expected_disconnect
                                    && allow_expected_disconnect_bg.load(Ordering::Acquire);
                                if let Ok(mut entries) = diagnostics_bg.lock() {
                                    entries.push(ServerDiagnostic {
                                        allowed_disconnect,
                                        expected_disconnect_kind: expected_disconnect,
                                        kind: err.kind(),
                                        raw_os_error: err.raw_os_error(),
                                        message: err.to_string(),
                                    });
                                }
                            }
                            active_connections_bg.fetch_sub(1, Ordering::AcqRel);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(err) => {
                            if let Ok(mut entries) = diagnostics_bg.lock() {
                                entries.push(ServerDiagnostic {
                                    allowed_disconnect: false,
                                    expected_disconnect_kind: false,
                                    kind: err.kind(),
                                    raw_os_error: err.raw_os_error(),
                                    message: format!("accept failed: {err}"),
                                });
                            }
                            break;
                        }
                    }
                }
            });

            Ok(Self {
                endpoint_url: format!("http://127.0.0.1:{}/dav", addr.port()),
                stop,
                allow_expected_disconnect,
                active_connections,
                diagnostics,
                handle: Some(handle),
            })
        }

        fn wait_for_idle(&self, timeout: Duration) -> std::io::Result<()> {
            let deadline = std::time::Instant::now() + timeout;
            while self.active_connections.load(Ordering::Acquire) != 0 {
                if std::time::Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "loopback WebDAV still has {} active connection(s)",
                            self.active_connections.load(Ordering::Acquire)
                        ),
                    ));
                }
                thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        }

        fn set_allow_expected_disconnect(&self, allowed: bool) {
            self.allow_expected_disconnect
                .store(allowed, Ordering::Release);
        }

        fn diagnostics(&self) -> Vec<ServerDiagnostic> {
            self.diagnostics
                .lock()
                .map(|entries| entries.clone())
                .unwrap_or_else(|_| {
                    vec![ServerDiagnostic {
                        allowed_disconnect: false,
                        expected_disconnect_kind: false,
                        kind: io::ErrorKind::Other,
                        raw_os_error: None,
                        message: "diagnostics lock poisoned".to_owned(),
                    }]
                })
        }

        fn unexpected_diagnostics(&self) -> Vec<ServerDiagnostic> {
            self.diagnostics()
                .into_iter()
                .filter(|entry| !entry.allowed_disconnect)
                .collect()
        }

        fn diagnostics_summary(&self) -> Vec<String> {
            self.diagnostics()
                .into_iter()
                .map(|entry| {
                    format!(
                        "allowed_disconnect={} expected_disconnect_kind={} kind={:?} raw_os_error={:?} message={}",
                        entry.allowed_disconnect,
                        entry.expected_disconnect_kind,
                        entry.kind,
                        entry.raw_os_error,
                        entry.message
                    )
                })
                .collect()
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
        let header_end;
        loop {
            let n = stream.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            raw.extend_from_slice(&buf[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let header_str = String::from_utf8_lossy(&raw[..header_end]).to_string();
        let mut lines = header_str.lines();
        let req_line = lines.next().unwrap_or("");
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("/");
        let mut content_len = 0usize;
        let mut if_none_match: Option<String> = None;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                } else if k.eq_ignore_ascii_case("if-none-match") {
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
        let norm_path = path.trim_end_matches('/').to_owned();

        match method {
            "MKCOL" => {
                stream.write_all(
                    b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )?;
            }
            "PUT" => {
                *next_etag += 1;
                let etag = *next_etag;
                if let Ok(mut guard) = files.lock() {
                    guard.insert(norm_path, (body.to_vec(), etag));
                }
                let resp = format!(
                    "HTTP/1.1 201 Created\r\nETag: \"e{etag}\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(resp.as_bytes())?;
            }
            "GET" => {
                let entry = files.lock().ok().and_then(|g| g.get(&norm_path).cloned());
                match entry {
                    Some((data, etag)) => {
                        let etag_hdr = format!("\"e{etag}\"");
                        if if_none_match.as_deref() == Some(etag_hdr.as_str()) {
                            let resp = format!(
                                "HTTP/1.1 304 Not Modified\r\nETag: {etag_hdr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            stream.write_all(resp.as_bytes())?;
                        } else {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nETag: {etag_hdr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                data.len()
                            );
                            stream.write_all(resp.as_bytes())?;
                            stream.write_all(&data)?;
                        }
                    }
                    None => {
                        stream.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )?;
                    }
                }
            }
            "DELETE" => {
                if let Ok(mut guard) = files.lock() {
                    guard.remove(&norm_path);
                }
                stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )?;
            }
            "PROPFIND" => {
                let prefix = format!("{norm_path}/");
                let mut xml = String::from(
                    "<?xml version=\"1.0\" encoding=\"utf-8\"?><d:multistatus xmlns:d=\"DAV:\">",
                );
                xml.push_str(&format!(
                "<d:response><d:href>{norm_path}/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
            ));
                if let Ok(guard) = files.lock() {
                    for (k, (data, etag)) in guard.iter() {
                        if let Some(rest) = k.strip_prefix(&prefix)
                            && !rest.contains('/')
                        {
                            xml.push_str(&format!(
                            "<d:response><d:href>{k}</d:href><d:propstat><d:prop><d:getetag>\"e{etag}\"</d:getetag><d:getcontentlength>{}</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
                            data.len()
                        ));
                        }
                    }
                }
                xml.push_str("</d:multistatus>");
                let resp = format!(
                    "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    xml.len(),
                    xml
                );
                stream.write_all(resp.as_bytes())?;
            }
            _ => {
                stream
                    .write_all(
                        b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )?;
            }
        }
        Ok(())
    }

    fn ensure_no_unexpected_server_errors(dav: &LoopbackWebDav, context: &str) -> TestResult {
        let unexpected = dav.unexpected_diagnostics();
        if unexpected.is_empty() {
            return Ok(());
        }
        let unexpected_summary = unexpected
            .into_iter()
            .map(|entry| {
                format!(
                    "allowed_disconnect={} expected_disconnect_kind={} kind={:?} raw_os_error={:?} message={}",
                    entry.allowed_disconnect,
                    entry.expected_disconnect_kind,
                    entry.kind,
                    entry.raw_os_error,
                    entry.message
                )
            })
            .collect::<Vec<_>>();
        Err(format!(
            "unexpected loopback WebDAV diagnostics during {context}: {unexpected_summary:?}; all_diagnostics={:?}",
            dav.diagnostics_summary()
        )
        .into())
    }

    #[test]
    fn real_child_process_crash_recovery_across_replay_commit_boundaries() -> TestResult {
        // Child worker entry point: executes one real WebDAV sync pass under the requested budget.
        if let (Ok(dir_str), Ok(url), Ok(budget_str)) = (
            std::env::var(CHILD_DIR_ENV),
            std::env::var(CHILD_URL_ENV),
            std::env::var(CHILD_BUDGET_ENV),
        ) {
            let budget: usize = budget_str.parse()?;
            let (store, vault) = open_services(Path::new(&dir_str))?;
            let engine = CoreEngine::new(store, vault, AppConfig::default())?;
            let actor = CoreEngineActor::spawn_with_limits(
                engine,
                EngineQueueLimits {
                    control_capacity: 8,
                    work_capacity: 16,
                    work_max_bytes: budget,
                },
            )?;
            let res = actor.sync_webdav_with_options(WebDavSyncOptions {
                endpoint_url: url,
                username: "test".to_owned(),
                password: Zeroizing::new("test".to_owned()),
                remote_dir: REMOTE_DIR.to_owned(),
                e2ee_passphrase: Zeroizing::new(TEST_PASSPHRASE.to_vec()),
                direction: cbx_engine::WebDavSyncDirection::Explicit(SyncDirection::Bidirectional),
                data_dir: Path::new(&dir_str),
                seeded_derived_key: None,
            });
            actor.shutdown();
            let _ = res?;
            return Ok(());
        }

        let dav = LoopbackWebDav::spawn()?;
        let dav_transport = cbx_engine::WebDavTransport::new(
            dav.endpoint_url.clone(),
            "test".to_owned(),
            Zeroizing::new("test".to_owned()),
            REMOTE_DIR,
        )?;
        let PeerHistory {
            peer_a_id,
            peer_b_id,
            wm_a,
            wm_b,
            repo_epoch,
        } = seed_two_peer_group_history(&dav_transport)?;

        let scope = dav_transport.watermark_scope();
        let dir_ctrl = TempDirGuard::new("replay_crash_ctrl")?;
        let store_ctrl = open_history_store(dir_ctrl.path())?;
        stamp_legacy_pending_replay(
            &store_ctrl,
            scope,
            repo_epoch,
            &peer_a_id,
            wm_a,
            &peer_b_id,
            wm_b,
        )?;
        let control = E2eeSyncCoordinator::sync_once(
            &store_ctrl,
            &dav_transport,
            TEST_PASSPHRASE,
            1_700_000_070_000,
        )?;
        dav.wait_for_idle(Duration::from_secs(5))?;
        ensure_no_unexpected_server_errors(&dav, "control synchronization")?;
        assert!(control.is_complete());
        let expected_groups = sorted_group_names(&store_ctrl)?;
        assert!(!expected_groups.is_empty());
        let expected_clocks = read_group_clocks(&dir_ctrl.path().join("history.db"))?;

        let boundaries = [
            ("sync_commit_after_batch_apply_before_watermark", 1_200usize),
            ("sync_commit_after_watermark_before_cache_save", 1_200usize),
            ("sync_commit_before_clear_replay_pending", 64 * 1024usize),
            ("sync_commit_after_clear_replay_pending", 64 * 1024usize),
        ];

        let exe = std::env::current_exe()?;
        for (fault_name, budget) in boundaries {
            let dir_victim = TempDirGuard::new(&format!("replay_crash_{fault_name}"))?;
            {
                let store_v = open_history_store(dir_victim.path())?;
                stamp_legacy_pending_replay(
                    &store_v, scope, repo_epoch, &peer_a_id, wm_a, &peer_b_id, wm_b,
                )?;
            }

            let marker_file = dir_victim.path().join("fault_hit.marker");
            let child_stderr_path = dir_victim.path().join("child.stderr.log");
            let child_stderr_file = std::fs::File::create(&child_stderr_path)?;
            let mut child = std::process::Command::new(&exe)
            .arg("--exact")
            .arg("crash_recovery::real_child_process_crash_recovery_across_replay_commit_boundaries")
            .arg("--nocapture")
            .env(CHILD_DIR_ENV, dir_victim.path())
            .env(CHILD_URL_ENV, &dav.endpoint_url)
            .env(CHILD_BUDGET_ENV, budget.to_string())
            .env(cbx_config::fault_point::ENV_FAULT_STAGE, fault_name)
            .env(cbx_config::fault_point::ENV_FAULT_READY_FILE, &marker_file)
            .stderr(Stdio::from(child_stderr_file))
            .spawn()?;

            // Wait for the child to actually hit the exact fault boundary, then kill it hard.
            let deadline = std::time::Instant::now() + Duration::from_secs(15);
            let mut premature_status = None;
            while !marker_file.exists() && std::time::Instant::now() < deadline {
                if let Some(status) = child.try_wait()? {
                    premature_status = Some(status);
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let reached = marker_file.exists();
            if reached && premature_status.is_none() {
                dav.set_allow_expected_disconnect(true);
                let _ = child.kill();
            }
            let status = child.wait()?;
            let child_exit_at_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or_default();
            let child_stderr = std::fs::read_to_string(&child_stderr_path)
                .unwrap_or_else(|err| format!("<unable to read child stderr: {err}>"));
            if !reached {
                return Err(format!(
                    "child never reached fault boundary {fault_name}, status={status}, premature_status={premature_status:?}, child_stderr={child_stderr:?}, server_diagnostics={:?}",
                    dav.diagnostics_summary()
                )
                .into());
            }
            let marker = std::fs::read_to_string(&marker_file)?;
            eprintln!(
                "fault boundary={fault_name} exit={status} child_exit_at_ms={child_exit_at_ms} marker={}",
                marker.trim()
            );
            if fault_name == "sync_commit_after_batch_apply_before_watermark" {
                assert!(
                    [(&peer_a_id, wm_a), (&peer_b_id, wm_b)]
                        .iter()
                        .any(|(peer, watermark)| {
                            let prefix = format!("detail=peer={peer} seq=");
                            marker
                                .lines()
                                .filter_map(|line| line.strip_prefix(&prefix))
                                .any(|seq| {
                                    seq.parse::<i64>()
                                        .is_ok_and(|seq| (1..=*watermark).contains(&seq))
                                })
                        }),
                    "{fault_name}: expected a batch at or below the preseeded ordinary cursor"
                );
            }
            assert!(
                !status.success(),
                "killed child at {fault_name} must exit abnormally"
            );
            dav.wait_for_idle(Duration::from_secs(5))?;
            dav.set_allow_expected_disconnect(false);
            ensure_no_unexpected_server_errors(&dav, fault_name)?;
            eprintln!(
                "fault boundary={fault_name} server_diagnostics={:?} child_stderr={child_stderr:?}",
                dav.diagnostics_summary()
            );

            // Cold restart recovery pass 1 & pass 2 (plus completion passes under tight budget).
            for cold_pass in 1..=8 {
                let (store_r, vault_r) = open_services(dir_victim.path())?;
                let engine_r = CoreEngine::new(store_r, vault_r, AppConfig::default())?;
                let actor_r = CoreEngineActor::spawn_with_limits(
                    engine_r,
                    EngineQueueLimits {
                        control_capacity: 8,
                        work_capacity: 16,
                        work_max_bytes: budget,
                    },
                )?;
                let exec = actor_r.sync_webdav_with_options(WebDavSyncOptions {
                    endpoint_url: dav.endpoint_url.clone(),
                    username: "test".to_owned(),
                    password: Zeroizing::new("test".to_owned()),
                    remote_dir: REMOTE_DIR.to_owned(),
                    e2ee_passphrase: Zeroizing::new(TEST_PASSPHRASE.to_vec()),
                    direction: cbx_engine::WebDavSyncDirection::Explicit(
                        SyncDirection::Bidirectional,
                    ),
                    data_dir: dir_victim.path(),
                    seeded_derived_key: None,
                })?;
                actor_r.shutdown();
                if exec.report.is_complete() && cold_pass >= 2 {
                    break;
                }
            }

            // Verify idempotency on an additional cold restart and exact parity with wide control.
            let (store_final, vault_final) = open_services(dir_victim.path())?;
            let engine_final = CoreEngine::new(store_final, vault_final, AppConfig::default())?;
            let actor_final = CoreEngineActor::spawn(engine_final)?;
            let final_exec = actor_final.sync_webdav_with_options(WebDavSyncOptions {
                endpoint_url: dav.endpoint_url.clone(),
                username: "test".to_owned(),
                password: Zeroizing::new("test".to_owned()),
                remote_dir: REMOTE_DIR.to_owned(),
                e2ee_passphrase: Zeroizing::new(TEST_PASSPHRASE.to_vec()),
                direction: cbx_engine::WebDavSyncDirection::Explicit(SyncDirection::Bidirectional),
                data_dir: dir_victim.path(),
                seeded_derived_key: None,
            })?;
            actor_final.shutdown();
            assert!(
                final_exec.report.is_complete(),
                "{fault_name}: post-recovery sync must be Complete"
            );
            assert_eq!(
                final_exec.report.pulled_events, 0,
                "{fault_name}: post-recovery sync must be idempotent"
            );

            let verify_store = open_history_store(dir_victim.path())?;
            assert_eq!(
                verify_store
                    .sync_oplog()
                    .get_sync_watermark(&scoped_watermark(
                        scope,
                        "sync_group_clock_replay_pending"
                    ))?,
                0,
                "{fault_name}: pending must be cleared after recovery"
            );
            assert!(
                verify_store
                    .sync_oplog()
                    .list_sync_watermarks_with_prefix(&scoped_watermark(
                        scope,
                        "sync_group_clock_replay_seq:"
                    ))?
                    .is_empty(),
                "{fault_name}: replay cursors must be cleared after recovery"
            );
            for (peer, expected) in [(&peer_a_id, wm_a), (&peer_b_id, wm_b)] {
                assert_eq!(
                    verify_store
                        .sync_oplog()
                        .get_sync_watermark(&scoped_watermark(
                            scope,
                            &format!("sync_remote_seq:{peer}"),
                        ))?,
                    expected,
                    "{fault_name}: replay must preserve the ordinary cursor for {peer}"
                );
            }
            assert_eq!(
                sorted_group_names(&verify_store)?,
                expected_groups,
                "{fault_name}: recovered group list must match wide-budget control"
            );
            assert_eq!(
                read_group_clocks(&dir_victim.path().join("history.db"))?,
                expected_clocks,
                "{fault_name}: recovered group_sync_clocks must match wide-budget control"
            );
            ensure_no_unexpected_server_errors(&dav, &format!("final recovery for {fault_name}"))?;
        }

        Ok(())
    }
}
