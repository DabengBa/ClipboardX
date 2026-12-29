#![forbid(unsafe_code)]

//! Pure-safe cross-device collaboration and client-side end-to-end encrypted synchronization:
//! - Pure-Rust offline ISO/IEC 18004 QR Code matrix generator ([`qr`])
//! - On-demand zero-standby-port LAN QR pairing & quick-drop HTTP endpoint ([`lan_drop::LanDropServer`])
//! - Client-side `Argon2id` + `HKDF-SHA256` + `XChaCha20-Poly1305` AEAD envelope encryption ([`e2ee`])
//! - Incremental `sync_oplog` WebDAV push/pull coordinator with `UUIDv7` + `HLC` causality merge ([`engine`], [`webdav`])

mod batch_decode;
pub mod cache;
pub mod e2ee;
pub mod engine;
pub mod error;
pub mod lan_drop;
mod lan_drop_page;
pub mod plan_budget;
pub mod qr;
pub mod status;
pub mod webdav;
mod webdav_body;
mod webdav_redirect;
mod webdav_xml;

pub use cache::{
    CachedKeySession, CachedNodeBatchDescriptor, CachedNodeFingerprint, PersistedSyncCache,
    SyncRuntimeCache, WEBDAV_SYNC_CACHE_FILENAME, WEBDAV_SYNC_LOCK_FILENAME, WebDavSyncProcessLock,
    clear_persisted_sync_cache, compute_sync_scope_hash, load_persisted_sync_cache,
    save_persisted_sync_cache, webdav_sync_cache_path, webdav_sync_lock_path,
};
pub use cbx_domain::{AutoSyncTriggerKind, AutoWebDavSyncScheduler};
pub use e2ee::{
    E2EE_ENVELOPE_MAGIC, E2EE_REPO_SALT_LEN, E2eeMasterKey, generate_repo_salt, open_e2ee_payload,
    seal_e2ee_payload,
};
pub use engine::{
    E2eeSyncCoordinator, LocalSyncSnapshot, PeerBatchCommitSummary, PulledPeerBatch,
    StagedPushBatch, SyncCommitPlan, SyncNetworkPhaseResult, SyncPlanCommitOutcome,
};
pub use error::SyncError;
pub use lan_drop::{
    LanDropIngestError, LanDropReceiveCallback, LanDropServer, LanDropShutdown, LanReceivedItem,
    MAX_LAN_DROP_BODY_BYTES, constant_time_token_eq, detect_lan_ipv4,
};
pub use plan_budget::{
    DEFAULT_SYNC_STAGE_MAX_BYTES, checked_budget_sum, checked_estimate_fingerprint_entry_bytes,
    checked_estimate_pulled_batch_bytes, checked_estimate_sync_commit_plan_bytes,
    checked_estimate_sync_event_bytes, checked_estimate_sync_events_bytes,
    estimate_sync_commit_plan_bytes_or_overflow,
};
pub use qr::{
    DEFAULT_QR_QUIET_ZONE, QrEcLevel, QrMatrix, encode_bch_format_bits, encode_bch_version_bits,
    encode_qr_code, encode_qr_code_with_level,
};
pub use status::{
    PersistSyncStatusOutcome, WEBDAV_SYNC_STATUS_FILENAME, extract_rate_limit_secs,
    load_webdav_sync_status, persist_webdav_sync_attempt, persist_webdav_sync_outcome,
    sanitize_sync_error_summary, save_webdav_sync_status, sync_record_from_failure,
    sync_record_from_failure_with_rate_limit, sync_record_from_success, webdav_sync_status_path,
};
pub use webdav::{
    ConditionalGetResult, InMemorySyncTransport, RegistryCondition, RegistryWrite, RemoteFileMeta,
    SyncTransport, WebDavTransport, extract_webdav_propfind_entries,
    extract_webdav_propfind_filenames, parse_retry_after_secs,
};
