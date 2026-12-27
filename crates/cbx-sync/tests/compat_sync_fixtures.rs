//! Deterministic compatibility fixtures for `repo_meta.json`, `webdav_sync_cache.json`, and
//! `webdav_sync_status.json`: schema deserialization/backward defaults, malformed/wrong-version/
//! missing-key fail-closed behavior, offline cache/status merging, and deterministic property
//! roundtrip tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_domain::BlobStorePort;
use cbx_domain::{SyncRunReport, WebDavSyncStatusRecord, WebDavSyncTrigger};
use cbx_storage::{BlobStore, CachedDerivedSyncKey, HistoryStore};
use cbx_sync::{
    CachedNodeBatchDescriptor, CachedNodeFingerprint, E2eeMasterKey, E2eeSyncCoordinator,
    InMemorySyncTransport, PersistedSyncCache, SyncError, SyncRuntimeCache, SyncTransport,
    compute_sync_scope_hash, load_persisted_sync_cache, load_webdav_sync_status,
    persist_webdav_sync_outcome, save_persisted_sync_cache, save_webdav_sync_status,
    seal_e2ee_payload,
};
use proptest::prelude::*;
use proptest::test_runner::{RngSeed, TestCaseError};
use zeroize::Zeroizing;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FIXTURE_ROOT: &str = "tests/fixtures/compat";
const ENDPOINT: &str = "https://dav.example.com/dav";
const REMOTE_DIR: &str = "ClipboardX-Sync";
const SCOPE_HASH: &str = "d2af11f6571f9a9e9704ad664294c75171bb5a5b4e8540c17ba00985bf60aa1b";
const REPO_SALT_HEX: &str = "00112233445566778899aabbccddeeff";
const SYNC_PASS: &[u8] = b"compat-sync-passphrase";

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> std::io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "cbx_compat_sync_{label}_{}_{nanos}",
            std::process::id()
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

fn fixture_path(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(FIXTURE_ROOT)
        .join(rel)
}

fn read_fixture_bytes(rel: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    Ok(fs::read(fixture_path(rel))?)
}

fn open_empty_store(dir: &Path) -> Result<HistoryStore, Box<dyn std::error::Error>> {
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.join("blobs"))?);
    Ok(HistoryStore::open(&dir.join("history.db"), blobs)?)
}

fn seed_key_check(transport: &InMemorySyncTransport, salt_hex: &str) -> TestResult {
    let salt_bytes = hex::decode(salt_hex)?;
    let salt: [u8; 16] = salt_bytes
        .try_into()
        .map_err(|_| std::io::Error::other("fixture salt must decode to 16 bytes"))?;
    let key = E2eeMasterKey::derive_legacy(SYNC_PASS, &salt)?;
    let payload = br#"{"magic":"clipboardx-e2ee-key-check-v1"}"#;
    let sealed = seal_e2ee_payload(&key, b"meta:key_check", payload)?;
    transport.put_bytes("key_check.cxs", &sealed)?;
    Ok(())
}

#[test]
fn valid_repo_meta_fixture_bootstraps_existing_encrypted_repository() -> TestResult {
    let dir = TempDirGuard::new("repo_meta_valid")?;
    let store = open_empty_store(dir.path())?;
    let transport = InMemorySyncTransport::new();
    let meta_bytes = read_fixture_bytes("repo_meta.json")?;
    transport.put_bytes("repo_meta.json", &meta_bytes)?;
    seed_key_check(&transport, REPO_SALT_HEX)?;

    let report = E2eeSyncCoordinator::sync_once(&store, &transport, SYNC_PASS, 1_700_000_000_000)?;
    assert_eq!(report, SyncRunReport::default());
    assert_eq!(
        transport.raw_file("repo_meta.json")?,
        Some(meta_bytes),
        "existing repository repo_meta.json must not be overwritten"
    );
    assert!(transport.raw_file("manifest.cxs")?.is_some());
    Ok(())
}

#[test]
fn counterexample_repo_meta_fixtures_fail_closed_with_invalid_config() -> TestResult {
    let cases = [
        (
            "repo_meta_malformed.json",
            "malformed remote repo_meta.json",
        ),
        (
            "repo_meta_missing_salt.json",
            "malformed remote repo_meta.json",
        ),
        (
            "repo_meta_v2_future.json",
            "unsupported remote sync repository version 2",
        ),
        (
            "repo_meta_bad_salt_hex.json",
            "invalid repo_salt_hex in repo_meta.json",
        ),
        (
            "repo_meta_short_salt.json",
            "repo_salt_hex must decode to 16 bytes",
        ),
    ];
    for (fixture, expected_substr) in cases {
        let dir = TempDirGuard::new("repo_meta_bad")?;
        let store = open_empty_store(dir.path())?;
        let transport = InMemorySyncTransport::new();
        transport.put_bytes("repo_meta.json", &read_fixture_bytes(fixture)?)?;
        let err = E2eeSyncCoordinator::sync_once(&store, &transport, SYNC_PASS, 1_700_000_000_000)
            .err()
            .ok_or_else(|| format!("{fixture} must fail closed"))?;
        match err {
            SyncError::InvalidConfig(msg) => assert!(
                msg.contains(expected_substr),
                "fixture {fixture}: expected `{expected_substr}` in `{msg}`"
            ),
            other => {
                return Err(
                    format!("fixture {fixture}: expected InvalidConfig, got {other:?}").into(),
                );
            }
        }
    }
    Ok(())
}

#[test]
fn cache_fixture_deserializes_backward_fields_and_merges_offline_key_session() -> TestResult {
    let dir = TempDirGuard::new("cache_valid")?;
    fs::copy(
        fixture_path("webdav_sync_cache.json"),
        dir.path().join("webdav_sync_cache.json"),
    )?;
    let scope = SCOPE_HASH.to_owned();
    let account_scope = compute_sync_scope_hash(ENDPOINT, "alice", REMOTE_DIR);
    assert_ne!(account_scope, scope);
    assert!(!load_persisted_sync_cache(dir.path(), &account_scope).key_check_verified);

    let cache = load_persisted_sync_cache(dir.path(), &scope);
    assert_eq!(cache.schema_version, 1);
    assert_eq!(cache.scope_hash, SCOPE_HASH);
    assert!(cache.dirs_ensured);
    assert_eq!(cache.repo_salt_hex.as_deref(), Some(REPO_SALT_HEX));
    assert_eq!(cache.repo_epoch, 12_345);
    assert!(cache.key_check_verified);
    assert_eq!(
        cache.local_node_id.as_deref(),
        Some("0190f5c0-1111-7000-8000-000000000001")
    );
    assert_eq!(cache.local_device_name.as_deref(), Some("Office-PC"));
    assert_eq!(cache.local_latest_seq, 42);
    assert!(cache.local_manifest_loaded);
    assert_eq!(cache.local_batches.len(), 2);
    assert_eq!(
        cache.local_batches[1],
        CachedNodeBatchDescriptor {
            prev_seq: 20,
            max_seq: 42,
            rel_path: "batches/office/20-42.cxs".to_owned(),
        }
    );
    assert_eq!(cache.known_nodes.len(), 2);
    assert!(cache.known_nodes.contains("peer-home"));
    assert!(cache.root_manifest_synced);
    assert_eq!(
        cache.node_fingerprints.get("peer-home"),
        Some(&CachedNodeFingerprint {
            etag: Some("\"v3\"".to_owned()),
            last_modified: Some("Sun, 20 Dec 2026 12:00:00 GMT".to_owned()),
            content_length: Some(512),
        })
    );
    assert_eq!(
        cache.node_fingerprints.get("peer-laptop"),
        Some(&CachedNodeFingerprint {
            etag: None,
            last_modified: Some("Sun, 20 Dec 2026 13:00:00 GMT".to_owned()),
            content_length: Some(640),
        })
    );

    // Offline merge: rehydrate runtime cache with a matching sealed derived key.
    let seeded = CachedDerivedSyncKey {
        passphrase_sha256_hex: E2eeMasterKey::passphrase_fingerprint_hex(SYNC_PASS),
        repo_salt_hex: REPO_SALT_HEX.to_owned(),
        aead_key: Zeroizing::new([0x42; 32]),
    };
    let runtime = SyncRuntimeCache::from_persisted(cache, &scope, Some(&seeded));
    assert_eq!(runtime.persisted.repo_epoch, 12_345);
    let (_, salt, epoch) = runtime
        .matching_verified_key(SYNC_PASS)
        .ok_or("offline derived key session must match fixture passphrase")?;
    assert_eq!(salt, REPO_SALT_HEX);
    assert_eq!(epoch, 12_345);
    assert!(runtime.matching_verified_key(b"wrong-passphrase").is_none());
    assert!(runtime.export_derived_key().is_some());

    // A mismatched passphrase fingerprint is rejected offline.
    let mismatched = CachedDerivedSyncKey {
        passphrase_sha256_hex: E2eeMasterKey::passphrase_fingerprint_hex(b"other-passphrase"),
        ..seeded
    };
    let runtime_mismatch =
        SyncRuntimeCache::from_persisted(runtime.persisted.clone(), &scope, Some(&mismatched));
    assert!(runtime_mismatch.matching_verified_key(SYNC_PASS).is_none());
    Ok(())
}

#[test]
fn cache_legacy_minimal_fixture_defaults_missing_fields_and_roundtrips_through_disk() -> TestResult
{
    let dir = TempDirGuard::new("cache_minimal")?;
    fs::copy(
        fixture_path("webdav_sync_cache_legacy_minimal.json"),
        dir.path().join("webdav_sync_cache.json"),
    )?;
    let scope = SCOPE_HASH.to_owned();
    let cache = load_persisted_sync_cache(dir.path(), &scope);
    assert_eq!(cache.schema_version, 1);
    assert_eq!(cache.scope_hash, SCOPE_HASH);
    assert!(!cache.dirs_ensured);
    assert!(cache.repo_salt_hex.is_none());
    assert_eq!(cache.repo_epoch, 0);
    assert!(!cache.key_check_verified);
    assert!(cache.local_node_id.is_none());
    assert_eq!(cache.local_latest_seq, 0);
    assert!(cache.local_batches.is_empty());
    assert!(cache.known_nodes.is_empty());
    assert!(cache.node_fingerprints.is_empty());

    // Save + load preserves the empty cache exactly.
    save_persisted_sync_cache(dir.path(), &cache)?;
    let reloaded = load_persisted_sync_cache(dir.path(), &scope);
    assert_eq!(reloaded, cache);

    // Same fixture loaded under a different scope/endpoint resets cleanly.
    let other_scope = compute_sync_scope_hash(ENDPOINT, "alice", "Other-Dir");
    let other = load_persisted_sync_cache(dir.path(), &other_scope);
    assert_eq!(other.scope_hash, other_scope);
    assert_eq!(other, PersistedSyncCache::new_for_scope(&other_scope));
    Ok(())
}

#[test]
fn cache_counterexamples_reset_cleanly_to_fresh_scope_cache() -> TestResult {
    let scope = SCOPE_HASH.to_owned();
    for fixture in [
        "counterexamples/webdav_sync_cache_wrong_version.json",
        "counterexamples/webdav_sync_cache_missing_scope.json",
        "counterexamples/webdav_sync_cache_malformed.json",
        "counterexamples/webdav_sync_cache_wrong_type.json",
    ] {
        let dir = TempDirGuard::new("cache_bad")?;
        fs::copy(
            fixture_path(fixture),
            dir.path().join("webdav_sync_cache.json"),
        )?;
        let loaded = load_persisted_sync_cache(dir.path(), &scope);
        assert_eq!(
            loaded,
            PersistedSyncCache::new_for_scope(&scope),
            "fixture {fixture} must reset to fresh scope-bound cache"
        );
        assert!(!loaded.dirs_ensured);
        assert!(!loaded.key_check_verified);
        assert_eq!(loaded.local_latest_seq, 0);
    }
    Ok(())
}

#[test]
fn status_fixtures_parse_defaults_and_counterexamples_fail_closed() -> TestResult {
    let dir = TempDirGuard::new("status_valid")?;
    fs::copy(
        fixture_path("webdav_sync_status.json"),
        dir.path().join("webdav_sync_status.json"),
    )?;
    let status = load_webdav_sync_status(dir.path()).ok_or("status fixture must parse")?;
    assert_eq!(status.last_attempt_at_ms, 1_700_000_100_000);
    assert_eq!(status.last_success_at_ms, Some(1_700_000_050_000));
    assert_eq!(status.pushed_events, 3);
    assert_eq!(status.pulled_events, 2);
    assert_eq!(status.pushed_blobs, 1);
    assert_eq!(status.pulled_blobs, 4);
    assert_eq!(
        status.last_error.as_deref(),
        Some("HTTP 429 Too Many Requests")
    );
    assert_eq!(status.rate_limited_until_ms, Some(1_700_000_160_000));
    assert_eq!(status.trigger, WebDavSyncTrigger::AutoPeriodic);

    let minimal_dir = TempDirGuard::new("status_minimal")?;
    fs::copy(
        fixture_path("webdav_sync_status_legacy_minimal.json"),
        minimal_dir.path().join("webdav_sync_status.json"),
    )?;
    let minimal = load_webdav_sync_status(minimal_dir.path()).ok_or("minimal status must parse")?;
    assert_eq!(minimal.last_attempt_at_ms, 1_700_000_000_000);
    assert_eq!(minimal.last_success_at_ms, None);
    assert_eq!(minimal.last_error, None);
    assert_eq!(minimal.rate_limited_until_ms, None);
    assert_eq!(minimal.trigger, WebDavSyncTrigger::Manual);
    assert_eq!(minimal.pushed_events, 0);

    for fixture in [
        "counterexamples/webdav_sync_status_malformed.json",
        "counterexamples/webdav_sync_status_missing_key.json",
        "counterexamples/webdav_sync_status_wrong_type.json",
        "counterexamples/webdav_sync_status_unknown_trigger.json",
    ] {
        let dir = TempDirGuard::new("status_bad")?;
        fs::copy(
            fixture_path(fixture),
            dir.path().join("webdav_sync_status.json"),
        )?;
        assert!(
            load_webdav_sync_status(dir.path()).is_none(),
            "fixture {fixture} must fail closed"
        );
    }
    Ok(())
}

#[test]
fn status_failure_merge_preserves_fixture_last_success_and_records_rate_limit() -> TestResult {
    let dir = TempDirGuard::new("status_merge")?;
    fs::copy(
        fixture_path("webdav_sync_status.json"),
        dir.path().join("webdav_sync_status.json"),
    )?;
    let err = SyncError::RateLimited {
        retry_after_secs: 30,
        message: "HTTP 429 Too Many Requests".to_owned(),
    };
    let now_ms = 1_700_000_200_000;
    let outcome = persist_webdav_sync_outcome(
        dir.path(),
        None,
        now_ms,
        WebDavSyncTrigger::AutoMutation,
        Err(&err),
    );
    assert!(outcome.persist_error.is_none());
    assert_eq!(outcome.rate_limit_secs, Some(30));
    assert_eq!(outcome.record.last_attempt_at_ms, now_ms);
    assert_eq!(
        outcome.record.last_success_at_ms,
        Some(1_700_000_050_000),
        "previous fixture success timestamp must survive a later failure"
    );
    assert_eq!(outcome.record.rate_limited_until_ms, Some(now_ms + 30_000));
    assert_eq!(outcome.record.trigger, WebDavSyncTrigger::AutoMutation);
    assert_eq!(outcome.record.pushed_events, 0);
    let persisted = load_webdav_sync_status(dir.path()).ok_or("persisted status must reload")?;
    assert_eq!(persisted, outcome.record);

    // Success record then overwrites error/rate-limit state atomically.
    let success = cbx_sync::sync_record_from_success(
        now_ms + 40_000,
        WebDavSyncTrigger::Manual,
        SyncRunReport {
            pushed_events: 1,
            pulled_events: 2,
            pushed_blobs: 0,
            pulled_blobs: 1,
            ..SyncRunReport::default()
        },
    );
    save_webdav_sync_status(dir.path(), &success)?;
    let reloaded = load_webdav_sync_status(dir.path()).ok_or("success status must reload")?;
    assert_eq!(reloaded, success);
    assert_eq!(reloaded.last_error, None);
    assert_eq!(reloaded.rate_limited_until_ms, None);
    Ok(())
}

fn arb_fingerprint() -> impl Strategy<Value = CachedNodeFingerprint> {
    (
        prop::option::of("\"v[0-9]{1,3}\""),
        prop::option::of("[A-Za-z]{3}, [0-9]{2} [A-Za-z]{3} [0-9]{4} [0-9:]{8} GMT"),
        prop::option::of(0u64..1_000_000),
    )
        .prop_map(
            |(etag, last_modified, content_length)| CachedNodeFingerprint {
                etag,
                last_modified,
                content_length,
            },
        )
}

fn arb_cache() -> impl Strategy<Value = PersistedSyncCache> {
    let head = (
        "[0-9a-f]{64}",
        any::<bool>(),
        prop::option::of("[0-9a-f]{32}"),
        any::<i64>(),
        any::<bool>(),
        prop::option::of("[A-Za-z0-9-]{1,16}"),
    );
    let batches = prop::collection::vec(("[a-z0-9/._-]{1,32}", 0i64..10_000, 0i64..20_000), 0..4)
        .prop_map(|items| {
            items
                .into_iter()
                .map(|(rel_path, prev_seq, span)| CachedNodeBatchDescriptor {
                    prev_seq,
                    max_seq: prev_seq.saturating_add(span),
                    rel_path,
                })
                .collect::<Vec<_>>()
        });
    let tail = (
        prop::option::of("[A-Za-z0-9 ]{1,16}"),
        any::<i64>(),
        any::<bool>(),
        batches,
        prop::collection::btree_set("[a-z0-9-]{1,12}", 0..4),
        any::<bool>(),
        prop::collection::btree_map("[a-z0-9-]{1,12}", arb_fingerprint(), 0..4),
    );
    (head, tail).prop_map(|(head, tail)| {
        let (
            scope_hash,
            dirs_ensured,
            repo_salt_hex,
            repo_epoch,
            key_check_verified,
            local_node_id,
        ) = head;
        let (
            local_device_name,
            local_latest_seq,
            local_manifest_loaded,
            local_batches,
            known_nodes,
            root_manifest_synced,
            node_fingerprints,
        ) = tail;
        PersistedSyncCache {
            schema_version: 1,
            scope_hash,
            dirs_ensured,
            repo_salt_hex,
            repo_epoch,
            key_check_verified,
            local_node_id,
            local_device_name,
            local_latest_seq,
            local_manifest_loaded,
            local_batches,
            known_nodes,
            root_manifest_synced,
            node_fingerprints,
        }
    })
}

fn arb_trigger() -> impl Strategy<Value = WebDavSyncTrigger> {
    prop::sample::select(vec![
        WebDavSyncTrigger::Manual,
        WebDavSyncTrigger::AutoPeriodic,
        WebDavSyncTrigger::AutoMutation,
        WebDavSyncTrigger::PanelSummon,
    ])
}

fn arb_status() -> impl Strategy<Value = WebDavSyncStatusRecord> {
    (
        any::<i64>(),
        prop::option::of(any::<i64>()),
        0usize..10_000,
        0usize..10_000,
        0usize..10_000,
        0usize..10_000,
        prop::option::of("[ -~]{0,80}"),
        prop::option::of(any::<i64>()),
        arb_trigger(),
    )
        .prop_map(
            |(
                last_attempt_at_ms,
                last_success_at_ms,
                pushed_events,
                pulled_events,
                pushed_blobs,
                pulled_blobs,
                last_error,
                rate_limited_until_ms,
                trigger,
            )| WebDavSyncStatusRecord {
                last_attempt_at_ms,
                last_success_at_ms,
                pushed_events,
                pulled_events,
                pushed_blobs,
                pulled_blobs,
                last_error,
                rate_limited_until_ms,
                trigger,
                completion_status: cbx_domain::SyncCompletionStatus::Complete,
                has_more_pending: false,
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(0xC0FFEE_u64),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn property_cache_and_status_json_roundtrip(
        cache in arb_cache(),
        status in arb_status(),
    ) {
        let cache_json = match serde_json::to_string(&cache) {
            Ok(json) => json,
            Err(err) => return Err(TestCaseError::fail(format!("serialize cache: {err}"))),
        };
        let cache_back: PersistedSyncCache = match serde_json::from_str(&cache_json) {
            Ok(value) => value,
            Err(err) => return Err(TestCaseError::fail(format!("deserialize cache: {err}"))),
        };
        prop_assert_eq!(cache_back, cache.clone());
        let cache_pretty = match serde_json::to_string_pretty(&cache) {
            Ok(json) => json,
            Err(err) => return Err(TestCaseError::fail(format!("pretty cache: {err}"))),
        };
        prop_assert!(cache_pretty.contains("\"schema_version\": 1"));

        let status_json = match serde_json::to_string(&status) {
            Ok(json) => json,
            Err(err) => return Err(TestCaseError::fail(format!("serialize status: {err}"))),
        };
        let status_back: WebDavSyncStatusRecord = match serde_json::from_str(&status_json) {
            Ok(value) => value,
            Err(err) => return Err(TestCaseError::fail(format!("deserialize status: {err}"))),
        };
        prop_assert_eq!(status_back, status);
    }
}
