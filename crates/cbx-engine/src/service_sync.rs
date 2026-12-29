//! Engine and actor bridge methods for client-side E2EE WebDAV synchronization and on-demand
//! LAN quick-drop ingestion (`source_app_name = Some("LAN Quick Drop")`).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cbx_domain::{
    CapturedClipboardEvent, ClipItemId, ClipboardPayload, ClipboardXError, CommandId, StorageError,
    SyncApplyReceipt, SyncDirection, SyncRunReport, WriteOutcome,
};
use cbx_storage::{CachedDerivedSyncKey, sha256_hex};
use cbx_sync::{
    E2eeSyncCoordinator, LanDropIngestError, LanReceivedItem, SyncCommitPlan, SyncError,
    SyncNetworkPhaseResult, SyncPlanCommitOutcome, SyncRuntimeCache, SyncTransport,
    WebDavSyncProcessLock, WebDavTransport, estimate_sync_commit_plan_bytes_or_overflow,
    load_persisted_sync_cache, save_persisted_sync_cache,
};
use zeroize::Zeroizing;

use crate::actor::CoreEngineActor;
use crate::engine::CoreEngine;

/// Source application label assigned to mobile text and image items ingested via LAN Quick Drop.
pub const LAN_QUICK_DROP_SOURCE_APP: &str = "LAN Quick Drop";

const SYNC_LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);

/// Reusable in-memory WebDAV client and derived-key cache owned by [`CoreEngineActor`] so steady-
/// state single-process sync reuses TLS connection pools, system CA roots, and `E2eeMasterKey`.
#[derive(Default)]
pub(crate) struct EngineSyncSessionState {
    transport_sig: Option<(String, String, String, String)>,
    transport: Option<Arc<WebDavTransport>>,
    cache: Option<SyncRuntimeCache>,
    shutdown: Arc<AtomicBool>,
}

impl EngineSyncSessionState {
    pub(crate) fn clear(&mut self) {
        self.transport_sig = None;
        self.transport = None;
        self.cache = None;
    }

    fn ensure_open(&self) -> Result<(), SyncError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(SyncError::Transport(
                "WebDAV synchronization is shutting down".to_owned(),
            ));
        }
        Ok(())
    }

    fn get_or_build_transport(
        &mut self,
        endpoint_url: &str,
        username: &str,
        password: Zeroizing<String>,
        remote_dir: &str,
    ) -> Result<Arc<WebDavTransport>, SyncError> {
        let sig = (
            endpoint_url.trim().trim_end_matches('/').to_owned(),
            username.trim().to_owned(),
            sha256_hex(password.as_bytes()),
            remote_dir.trim().trim_matches('/').to_owned(),
        );
        if self.transport_sig.as_ref() == Some(&sig)
            && let Some(existing) = self.transport.as_ref()
        {
            return Ok(Arc::clone(existing));
        }
        let fresh = Arc::new(
            WebDavTransport::new(endpoint_url, username, password, remote_dir)?
                .with_shutdown_flag(Arc::clone(&self.shutdown)),
        );
        self.transport_sig = Some(sig);
        self.transport = Some(Arc::clone(&fresh));
        Ok(fresh)
    }
}

/// Parameters for an optimized cached WebDAV synchronization run.
pub struct WebDavSyncOptions<'a> {
    pub endpoint_url: String,
    pub username: String,
    pub password: Zeroizing<String>,
    pub remote_dir: String,
    pub e2ee_passphrase: Zeroizing<Vec<u8>>,
    pub direction: WebDavSyncDirection,
    pub data_dir: &'a Path,
    pub seeded_derived_key: Option<CachedDerivedSyncKey>,
}

/// Direction chosen by the caller or inferred from durable upload progress.
#[derive(Clone, Copy)]
pub enum WebDavSyncDirection {
    Explicit(SyncDirection),
    Scheduled { mutation: bool },
}

/// Outcome returned by [`CoreEngineActor::sync_webdav_with_options`].
#[derive(Clone)]
pub struct WebDavSyncExecutionResult {
    pub report: SyncRunReport,
    pub pending_upload: bool,
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl CoreEngine {
    /// Verifies WebDAV reachability, Basic Auth credentials, and remote directory write access.
    pub fn test_webdav_connection(
        &self,
        endpoint_url: &str,
        username: &str,
        password: Zeroizing<String>,
        remote_dir: &str,
    ) -> Result<(), ClipboardXError> {
        let transport = WebDavTransport::new(endpoint_url, username, password, remote_dir)?;
        transport.test_connection()?;
        Ok(())
    }

    /// Commits a Stage-2 [`SyncCommitPlan`] through the single-writer
    /// [`CoreEngine::execute_sync_apply_batch`] receipt boundary so every pulled peer batch is
    /// partitioned, projection-reconciled, and watermark-gated against gaps.
    pub fn commit_sync_plan(
        &mut self,
        plan: SyncCommitPlan,
    ) -> Result<SyncPlanCommitOutcome, SyncError> {
        let store = self.store().clone();
        let ds = self.revocation_gate().current_epochs().dataset;
        E2eeSyncCoordinator::commit_remote_stage_with_applier(&store, plan, |batch| {
            if batch.events.is_empty() {
                return Ok(SyncApplyReceipt::default());
            }
            let outcome = self.execute_sync_apply_batch(CommandId::next(), Some(ds), &batch.events);
            match outcome {
                WriteOutcome::Committed { value, .. }
                | WriteOutcome::CommittedProjectionPending { value, .. } => Ok(value),
                WriteOutcome::NotCommitted { reason, .. }
                | WriteOutcome::UnknownOutcome { reason, .. } => {
                    Err(SyncError::Storage(StorageError::database(reason)))
                }
                WriteOutcome::Rejected { reason, .. } => Err(SyncError::Storage(
                    StorageError::database(format!("sync batch rejected: {reason:?}")),
                )),
            }
        })
    }

    /// Executes one bidirectional E2EE synchronization cycle against an abstract [`SyncTransport`],
    /// routing every pulled batch through [`CoreEngine::execute_sync_apply_batch`].
    pub fn sync_with_transport(
        &mut self,
        transport: &dyn SyncTransport,
        e2ee_passphrase: &[u8],
    ) -> Result<SyncRunReport, ClipboardXError> {
        let now_ms = now_unix_ms();
        let device_name = self.config().local.sync_device_name.trim().to_owned();
        let device_opt = (!device_name.is_empty()).then_some(device_name.as_str());
        let snapshot = E2eeSyncCoordinator::prepare_local_snapshot(
            self.store(),
            transport.watermark_scope(),
            device_opt,
            false,
        )?;
        let plan = match E2eeSyncCoordinator::execute_network_stage(
            &snapshot,
            transport,
            e2ee_passphrase,
            now_ms,
        )? {
            SyncNetworkPhaseResult::ReadyToCommit(plan) => plan,
            SyncNetworkPhaseResult::NeedsFullRescan => {
                let reset_snapshot = E2eeSyncCoordinator::prepare_local_snapshot_through(
                    self.store(),
                    transport.watermark_scope(),
                    device_opt,
                    true,
                    SyncDirection::Bidirectional,
                    snapshot.frozen_push_seq,
                )?;
                match E2eeSyncCoordinator::execute_network_stage(
                    &reset_snapshot,
                    transport,
                    e2ee_passphrase,
                    now_ms,
                )? {
                    SyncNetworkPhaseResult::ReadyToCommit(plan) => plan,
                    SyncNetworkPhaseResult::NeedsFullRescan => {
                        return Err(SyncError::ReconciliationRequired.into());
                    }
                }
            }
        };
        let outcome = self.commit_sync_plan(plan)?;
        if let Some(err) = outcome.first_error {
            return Err(SyncError::Storage(StorageError::database(err)).into());
        }
        Ok(outcome.report)
    }

    /// Ingests a mobile text or PNG image delivered by [`cbx_sync::LanDropServer`] under
    /// `source_app_name = Some("LAN Quick Drop")` and publishes an updated [`cbx_domain::RenderSnapshot`].
    ///
    /// Returns a strongly typed [`LanDropIngestError`] whenever the item is empty, exceeds the
    /// configured single-item byte cap, is skipped by desktop capture policies, or fails storage
    /// persistence so the LAN HTTP server never reports `200 OK` for unsaved items.
    pub fn ingest_lan_drop_item(
        &mut self,
        item: LanReceivedItem,
    ) -> Result<ClipItemId, LanDropIngestError> {
        let item_bytes = item.byte_len() as u64;
        let max_item_bytes = self.config().portable.retention.max_item_bytes;
        let is_empty = match &item {
            LanReceivedItem::Text { plain } => plain.trim().is_empty(),
            LanReceivedItem::Image { png_bytes, .. } => png_bytes.is_empty(),
        };
        if is_empty {
            return Err(LanDropIngestError::Rejected(
                "empty item cannot be saved".to_owned(),
            ));
        }
        if max_item_bytes > 0 && item_bytes > max_item_bytes {
            return Err(LanDropIngestError::PayloadTooLarge(format!(
                "item size ({item_bytes} bytes) exceeds desktop single-item limit ({max_item_bytes} bytes)"
            )));
        }

        let payload = match item {
            LanReceivedItem::Text { plain } => ClipboardPayload::Text { plain },
            LanReceivedItem::Image {
                png_bytes,
                width,
                height,
            } => ClipboardPayload::Image {
                png_bytes,
                width,
                height,
            },
        };
        let event = CapturedClipboardEvent {
            payload,
            native_formats: Vec::new(),
            source_app_name: Some(LAN_QUICK_DROP_SOURCE_APP.to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: now_unix_ms(),
        };
        match self.ingest_event(event) {
            Ok(Some(id)) => Ok(id),
            Ok(None) => Err(LanDropIngestError::Rejected(
                "item was skipped by desktop clipboard filters".to_owned(),
            )),
            Err(err) => Err(LanDropIngestError::StorageFailed(format!(
                "desktop failed to save item: {err}"
            ))),
        }
    }
}

impl CoreEngineActor {
    /// Verifies WebDAV reachability, Basic Auth credentials, and remote directory permissions
    /// directly on the caller's thread without ever occupying the single-writer engine thread.
    pub fn test_webdav_connection(
        &self,
        endpoint_url: String,
        username: String,
        password: Zeroizing<String>,
        remote_dir: String,
    ) -> Result<(), ClipboardXError> {
        let transport = WebDavTransport::new(&endpoint_url, &username, password, &remote_dir)?;
        transport.test_connection()?;
        Ok(())
    }

    /// Submits a prepared Stage-2 [`SyncCommitPlan`] onto the bounded single-writer queue charged
    /// against its full overflow-checked payload byte cost rather than a fixed stub weight.
    pub fn submit_sync_commit_plan(
        &self,
        plan: SyncCommitPlan,
    ) -> Result<SyncPlanCommitOutcome, SyncError> {
        let plan_bytes = estimate_sync_commit_plan_bytes_or_overflow(&plan);
        let max_bytes = self.queue_limits().work_max_bytes;
        if plan_bytes == usize::MAX || plan_bytes > max_bytes {
            self.accounting
                .record_rejection(crate::actor_queue::EngineTaskClass::InteractiveWrite);
            return Err(SyncError::PayloadBudgetExceeded {
                estimated_bytes: plan_bytes,
                max_bytes,
            });
        }
        match self.exec_sized(plan_bytes, move |e| Ok(e.commit_sync_plan(plan))) {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(err)) => Err(err),
            Err(err) => {
                let msg = err.to_string();
                if msg.contains("byte budget exceeded") {
                    Err(SyncError::PayloadBudgetExceeded {
                        estimated_bytes: plan_bytes,
                        max_bytes,
                    })
                } else {
                    Err(SyncError::Transport(msg))
                }
            }
        }
    }

    /// Executes a non-blocking three-stage E2EE synchronization cycle against an abstract
    /// [`SyncTransport`]:
    /// 1. Stage 1 (brief `self.exec`): snapshots local incremental oplog batches & watermarks.
    /// 2. Stage 2 (caller background thread, zero engine lock): runs Argon2id key derivation,
    ///    encryption/decryption, and all network I/O under a dedicated sync re-entrancy guard and
    ///    the actor's configured byte budget.
    /// 3. Stage 3 (`submit_sync_commit_plan`): commits decrypted remote batches charged at their
    ///    actual payload byte cost, advances only snapshotted push watermarks, and republishes
    ///    `RenderSnapshot`.
    pub fn sync_with_transport(
        &self,
        transport: &dyn SyncTransport,
        e2ee_passphrase: &[u8],
    ) -> Result<SyncRunReport, ClipboardXError> {
        let _sync_guard = self.lock_sync_pipeline();
        let now_ms = now_unix_ms();
        let max_stage_bytes = self.queue_limits().work_max_bytes;
        let scope = transport.watermark_scope().to_owned();

        let snapshot_scope = scope.clone();
        let snapshot = self.exec(move |e| {
            let device_name = e.config().local.sync_device_name.trim().to_owned();
            let device_opt = (!device_name.is_empty()).then_some(device_name.as_str());
            Ok(E2eeSyncCoordinator::prepare_local_snapshot(
                e.store(),
                &snapshot_scope,
                device_opt,
                false,
            )?)
        })?;

        let plan = match E2eeSyncCoordinator::execute_network_stage_with_budget(
            &snapshot,
            transport,
            e2ee_passphrase,
            now_ms,
            max_stage_bytes,
        )? {
            SyncNetworkPhaseResult::ReadyToCommit(plan) => plan,
            SyncNetworkPhaseResult::NeedsFullRescan => {
                let frozen_push_seq = snapshot.frozen_push_seq;
                let reset_snapshot = self.exec(move |e| {
                    let device_name = e.config().local.sync_device_name.trim().to_owned();
                    let device_opt = (!device_name.is_empty()).then_some(device_name.as_str());
                    Ok(E2eeSyncCoordinator::prepare_local_snapshot_through(
                        e.store(),
                        &scope,
                        device_opt,
                        true,
                        SyncDirection::Bidirectional,
                        frozen_push_seq,
                    )?)
                })?;
                match E2eeSyncCoordinator::execute_network_stage_with_budget(
                    &reset_snapshot,
                    transport,
                    e2ee_passphrase,
                    now_ms,
                    max_stage_bytes,
                )? {
                    SyncNetworkPhaseResult::ReadyToCommit(plan) => plan,
                    SyncNetworkPhaseResult::NeedsFullRescan => {
                        return Err(SyncError::ReconciliationRequired.into());
                    }
                }
            }
        };

        let outcome = self.submit_sync_commit_plan(plan)?;
        if let Some(err) = outcome.first_error {
            return Err(SyncError::Storage(StorageError::database(err)).into());
        }
        Ok(outcome.report)
    }

    /// Runs bidirectional E2EE WebDAV synchronization using the non-blocking three-stage pipeline
    /// so UI engine requests (config updates, window hide/show, clipboard ingestion) never stall
    /// while network I/O or Argon2id derivation is in flight.
    #[cfg(test)]
    fn sync_webdav_now(
        &self,
        endpoint_url: String,
        username: String,
        password: Zeroizing<String>,
        remote_dir: String,
        e2ee_passphrase: Zeroizing<Vec<u8>>,
    ) -> Result<SyncRunReport, ClipboardXError> {
        let transport = WebDavTransport::new(&endpoint_url, &username, password, &remote_dir)?;
        self.sync_with_transport(&transport, &e2ee_passphrase)
    }

    /// Stops admission of further WebDAV work and cancels subsequent transport requests.
    pub fn close_webdav_sync(&self) {
        self.lock_sync_session()
            .shutdown
            .store(true, Ordering::Release);
    }

    /// Waits for the current WebDAV cycle to release its process lock while the engine is live.
    pub fn wait_for_webdav_sync(&self) {
        let _sync_guard = self.lock_sync_pipeline();
    }

    /// Runs a cached, direction-aware, cross-process locked E2EE WebDAV synchronization cycle
    /// reusing long-lived `WebDavTransport` connection pools and verified `E2eeMasterKey` sessions.
    pub fn sync_webdav_with_options(
        &self,
        opts: WebDavSyncOptions<'_>,
    ) -> Result<WebDavSyncExecutionResult, SyncError> {
        self.lock_sync_session().ensure_open()?;
        let _sync_guard = self.lock_sync_pipeline();
        self.lock_sync_session().ensure_open()?;
        let Some(_process_lock) =
            WebDavSyncProcessLock::acquire_with_timeout(opts.data_dir, SYNC_LOCK_ACQUIRE_TIMEOUT)?
        else {
            return Err(SyncError::Busy);
        };

        let dataset = self
            .exec(|engine| Ok(engine.store().sync_oplog().local_sync_node_id()?))
            .map_err(|error| SyncError::Transport(error.to_string()))?;
        let (transport, mut runtime_cache) = {
            let mut session = self.lock_sync_session();
            session.ensure_open()?;
            let transport = session.get_or_build_transport(
                &opts.endpoint_url,
                &opts.username,
                opts.password,
                &opts.remote_dir,
            )?;
            let scope_hash = format!("{dataset}:{}", transport.watermark_scope());
            let cache = match session.cache.take() {
                Some(mut existing) if existing.persisted.scope_hash == scope_hash => {
                    if existing.key_session.is_none()
                        && let Some(seed) = opts.seeded_derived_key.as_ref()
                    {
                        existing.seed_derived_key(seed);
                    }
                    existing.derived_key_updated = false;
                    existing
                }
                _ => {
                    let persisted = load_persisted_sync_cache(opts.data_dir, &scope_hash);
                    SyncRuntimeCache::from_persisted(
                        persisted,
                        &scope_hash,
                        opts.seeded_derived_key.as_ref(),
                    )
                }
            };
            (transport, cache)
        };

        let now_ms = now_unix_ms();
        let request = opts.direction;
        let scope = transport.watermark_scope().to_owned();
        let snapshot_scope = scope.clone();
        let completed_scope = scope.clone();
        let max_stage_bytes = self.queue_limits().work_max_bytes;
        let (snapshot, direction) = self
            .exec(move |e| {
                let device_name = e.config().local.sync_device_name.trim().to_owned();
                let device_opt = (!device_name.is_empty()).then_some(device_name.as_str());
                let pending = E2eeSyncCoordinator::has_pending_upload(e.store(), &snapshot_scope)?;
                let direction = match request {
                    WebDavSyncDirection::Explicit(direction) => direction,
                    WebDavSyncDirection::Scheduled { mutation: true } => SyncDirection::PushOnly,
                    WebDavSyncDirection::Scheduled { mutation: false } if pending => {
                        SyncDirection::Bidirectional
                    }
                    WebDavSyncDirection::Scheduled { mutation: false } => SyncDirection::PullOnly,
                };
                if matches!(request, WebDavSyncDirection::Scheduled { mutation: true }) && !pending
                {
                    return Ok((None, direction));
                }
                let snapshot = E2eeSyncCoordinator::prepare_local_snapshot_for_direction(
                    e.store(),
                    &snapshot_scope,
                    device_opt,
                    false,
                    direction,
                )?;
                Ok((Some(snapshot), direction))
            })
            .map_err(|err| SyncError::Transport(err.to_string()))?;

        let Some(snapshot) = snapshot else {
            // Non-oplog UI refreshes can wake the worker; they never cause network traffic.
            self.lock_sync_session().cache = Some(runtime_cache);
            return Ok(WebDavSyncExecutionResult {
                report: SyncRunReport::default(),
                pending_upload: false,
            });
        };
        let stage_res = E2eeSyncCoordinator::execute_network_stage_cached_with_budget(
            &snapshot,
            transport.as_ref(),
            &opts.e2ee_passphrase,
            now_ms,
            direction,
            &mut runtime_cache,
            max_stage_bytes,
        );

        self.lock_sync_session().ensure_open()?;
        let plan = match stage_res {
            Ok(SyncNetworkPhaseResult::ReadyToCommit(plan)) => plan,
            Ok(SyncNetworkPhaseResult::NeedsFullRescan) => {
                let frozen_push_seq = snapshot.frozen_push_seq;
                let reset_snapshot = self
                    .exec(move |e| {
                        let device_name = e.config().local.sync_device_name.trim().to_owned();
                        let device_opt = (!device_name.is_empty()).then_some(device_name.as_str());
                        Ok(E2eeSyncCoordinator::prepare_local_snapshot_through(
                            e.store(),
                            &scope,
                            device_opt,
                            true,
                            direction,
                            frozen_push_seq,
                        )?)
                    })
                    .map_err(|err| SyncError::Transport(err.to_string()))?;
                match E2eeSyncCoordinator::execute_network_stage_cached_with_budget(
                    &reset_snapshot,
                    transport.as_ref(),
                    &opts.e2ee_passphrase,
                    now_ms,
                    direction,
                    &mut runtime_cache,
                    max_stage_bytes,
                )? {
                    SyncNetworkPhaseResult::ReadyToCommit(plan) => plan,
                    SyncNetworkPhaseResult::NeedsFullRescan => {
                        return Err(SyncError::ReconciliationRequired);
                    }
                }
            }
            Err(err) => {
                // Persist invalidated cache if verification failed, and return error cleanly.
                let _ = save_persisted_sync_cache(opts.data_dir, &runtime_cache.persisted);
                self.lock_sync_session().cache = Some(runtime_cache);
                return Err(err);
            }
        };

        self.lock_sync_session().ensure_open()?;
        let committed_repo_epoch = plan.repo_epoch;
        let was_repo_reset = plan.repo_reset;
        let needs_sqlite_commit = plan.repo_reset
            || plan.pushed_watermark_seq.is_some()
            || plan.manifest_watermark_seq.is_some()
            || !plan.pulled_batches.is_empty()
            || !plan.replay_skipped_peers.is_empty()
            || plan.replayed_group_clocks
            || plan.push_remaining
            || snapshot.stored_repo_epoch != plan.repo_epoch;

        let commit_outcome = if needs_sqlite_commit {
            match self.submit_sync_commit_plan(plan) {
                Ok(outcome) => outcome,
                Err(err) => {
                    runtime_cache.persisted.node_fingerprints.clear();
                    if let Err(cache_err) =
                        save_persisted_sync_cache(opts.data_dir, &runtime_cache.persisted)
                    {
                        tracing::warn!(
                            error = %cache_err,
                            "failed to persist invalidated WebDAV sync cache"
                        );
                    }
                    self.lock_sync_session().cache = Some(runtime_cache);
                    return Err(err);
                }
            }
        } else {
            let status = if plan.truncated_by_budget {
                cbx_domain::SyncCompletionStatus::DeferredByBudget
            } else {
                cbx_domain::SyncCompletionStatus::Complete
            };
            SyncPlanCommitOutcome {
                report: SyncRunReport {
                    pushed_events: plan.pushed_events,
                    pulled_events: 0,
                    pushed_blobs: plan.pushed_blobs,
                    pulled_blobs: plan.pulled_blobs,
                    status,
                    has_more_pending: plan.truncated_by_budget,
                    replay_remaining: false,
                },
                batch_summaries: Vec::new(),
                failed_peers: std::collections::BTreeSet::new(),
                first_error: None,
                candidate_peer_fingerprints: plan.candidate_peer_fingerprints,
            }
        };

        cbx_config::fault_point::notify_and_park_if_armed(
            "sync_commit_after_watermark_before_cache_save",
            &format!("epoch={committed_repo_epoch}"),
        );

        if was_repo_reset {
            cbx_config::fault_point::notify_and_park_if_armed(
                "sync_reset_after_commit_before_cache_save",
                &format!("epoch={committed_repo_epoch}"),
            );
        }

        // Promote Stage-2 candidate fingerprints into confirmed cache only for peers whose
        // batches and watermarks committed cleanly; evict any failed peers for retry.
        runtime_cache.persisted.apply_confirmed_peer_fingerprints(
            committed_repo_epoch,
            commit_outcome.candidate_peer_fingerprints,
            &commit_outcome.failed_peers,
        );
        if let Err(cache_err) = save_persisted_sync_cache(opts.data_dir, &runtime_cache.persisted) {
            tracing::warn!(
                error = %cache_err,
                "failed to persist confirmed WebDAV sync cache"
            );
        }
        self.lock_sync_session().cache = Some(runtime_cache);

        if let Some(err) = commit_outcome.first_error {
            return Err(SyncError::Storage(StorageError::database(err)));
        }

        let pending_upload = self
            .exec(move |engine| {
                Ok(E2eeSyncCoordinator::has_pending_upload(
                    engine.store(),
                    &completed_scope,
                )?)
            })
            .map_err(|error| SyncError::Transport(error.to_string()))?;
        let mut report = commit_outcome.report;
        if pending_upload && direction != SyncDirection::PullOnly && report.is_complete() {
            report.status = cbx_domain::SyncCompletionStatus::PartialProgress;
            report.has_more_pending = true;
        }
        Ok(WebDavSyncExecutionResult {
            report,
            pending_upload,
        })
    }

    /// Returns how many times remote synchronization batches passed through the authoritative
    /// [`CoreEngine::execute_sync_apply_batch`] boundary on this actor.
    pub fn sync_apply_batch_hits(&self) -> Result<u64, ClipboardXError> {
        self.exec(|e| Ok(e.sync_apply_batch_hits()))
    }

    /// Ingests a mobile text or PNG image delivered via LAN Quick Drop (`source_app_name = Some("LAN Quick Drop")`)
    /// and publishes an updated `RenderSnapshot`.
    pub fn ingest_lan_drop_item(
        &self,
        item: LanReceivedItem,
    ) -> Result<ClipItemId, LanDropIngestError> {
        match self.exec(move |e| Ok(e.ingest_lan_drop_item(item))) {
            Ok(res) => res,
            Err(err) => Err(LanDropIngestError::StorageFailed(format!(
                "desktop engine actor unavailable: {err}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::{Cursor, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use cbx_domain::{AppConfig, OsKind, SecretStore, StorageError};
    use cbx_storage::{BlobStore, HistoryStore, VaultStore};
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};

    use super::*;
    use crate::VaultService;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct DummySecretStore;

    impl SecretStore for DummySecretStore {
        fn get_or_create_master_key(&self) -> Result<Zeroizing<Vec<u8>>, StorageError> {
            Ok(Zeroizing::new(vec![0x77; 32]))
        }
        fn save_vault_trusted_dek(&self, _: &[u8]) -> Result<(), StorageError> {
            Ok(())
        }
        fn load_vault_trusted_dek(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError> {
            Ok(None)
        }
        fn clear_vault_trusted_dek(&self) -> Result<(), StorageError> {
            Ok(())
        }
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> std::io::Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "cbx_eng_sync_{label}_{}_{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            fs::create_dir_all(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct MiniWebDavServer {
        endpoint_url: String,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl MiniWebDavServer {
        fn spawn() -> std::io::Result<Self> {
            Self::spawn_with_delay(Duration::ZERO, None)
        }

        fn spawn_with_delay(
            per_request_delay: Duration,
            request_started: Option<Arc<AtomicBool>>,
        ) -> std::io::Result<Self> {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?;
            listener.set_nonblocking(true)?;
            let stop = Arc::new(AtomicBool::new(false));
            let stop_clone = Arc::clone(&stop);
            let files: Arc<Mutex<BTreeMap<String, Vec<u8>>>> =
                Arc::new(Mutex::new(BTreeMap::new()));

            let handle = thread::spawn(move || {
                while !stop_clone.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            if let Some(ref flag) = request_started {
                                flag.store(true, Ordering::Release);
                            }
                            if !per_request_delay.is_zero() {
                                thread::sleep(per_request_delay);
                            }
                            serve_dav_conn(&mut stream, &files);
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::park_timeout(Duration::from_millis(15));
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

    impl Drop for MiniWebDavServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                h.thread().unpark();
                let _ = h.join();
            }
        }
    }

    fn serve_dav_conn(stream: &mut TcpStream, files: &Arc<Mutex<BTreeMap<String, Vec<u8>>>>) {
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

        let Ok(head_str) = std::str::from_utf8(&buf[..header_end]) else {
            return;
        };
        let mut lines = head_str.split("\r\n");
        let Some(req_line) = lines.next() else {
            return;
        };
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("").trim_matches('/');

        let mut content_len = 0usize;
        let mut authed = false;
        let mut if_none_match_star = false;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                } else if k.trim().eq_ignore_ascii_case("authorization")
                    && v.trim().starts_with("Basic ")
                {
                    authed = true;
                } else if k.trim().eq_ignore_ascii_case("if-none-match") && v.trim() == "*" {
                    if_none_match_star = true;
                }
            }
        }

        let mut body = buf[header_end + 4..].to_vec();
        if content_len > body.len() {
            let rem = content_len - body.len();
            let _ = stream.take(rem as u64).read_to_end(&mut body);
        }

        if !authed {
            let _ = stream.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        }

        let Ok(mut store) = files.lock() else {
            return;
        };

        match method {
            "MKCOL" => {
                let _ = stream.write_all(
                    b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
            "PUT" => {
                if if_none_match_star && store.contains_key(path) {
                    let _ = stream.write_all(
                        b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    store.insert(path.to_owned(), body);
                    let _ = stream.write_all(
                        b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
            "DELETE" => {
                let status = if store.remove(path).is_some() {
                    "204 No Content"
                } else {
                    "404 Not Found"
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
            "HEAD" => match store.get(path) {
                Some(bytes) => {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                }
                None => {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            },
            "GET" => match store.get(path) {
                Some(bytes) => {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(bytes);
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
                    r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:">"#,
                );
                for key in store.keys() {
                    if let Some(child) = key.strip_prefix(&prefix)
                        && !child.is_empty()
                        && !child.contains('/')
                    {
                        xml.push_str(&format!("<D:response><D:href>/{key}</D:href></D:response>"));
                    }
                }
                xml.push_str("</D:multistatus>");
                let hdr = format!(
                    "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    xml.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(xml.as_bytes());
            }
            _ => {
                let _ = stream.write_all(
                    b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
    }

    fn spawn_test_actor(
        dir: &TempDirGuard,
        os: OsKind,
        wakeup_counter: Arc<AtomicU64>,
    ) -> Result<CoreEngineActor, Box<dyn std::error::Error>> {
        let blobs = BlobStore::new(dir.0.join("blobs"))?;
        let store = HistoryStore::open(&dir.0.join("history.db"), Arc::new(blobs))?;
        let service = store;
        let vault = VaultService::new(
            VaultStore::new(dir.0.join("vault.db")),
            Arc::new(DummySecretStore),
        );
        let wakeup = Arc::new(move |rev: u64| {
            wakeup_counter.store(rev, Ordering::Release);
        });
        let engine = CoreEngine::with_options(
            service,
            vault,
            AppConfig::default_for_os(os),
            64,
            Some(wakeup),
        )?;
        Ok(CoreEngineActor::spawn(engine)?)
    }

    #[test]
    fn actor_lan_drop_ingest_and_webdav_e2ee_sync_rehydrate_hot_index_and_wake_ui() -> TestResult {
        let dav = MiniWebDavServer::spawn()?;
        let dir_a = TempDirGuard::new("actor_a")?;
        let dir_b = TempDirGuard::new("actor_b")?;
        let wake_a = Arc::new(AtomicU64::new(0));
        let wake_b = Arc::new(AtomicU64::new(0));

        let actor_a = spawn_test_actor(&dir_a, OsKind::Windows, Arc::clone(&wake_a))?;
        let actor_b = spawn_test_actor(&dir_b, OsKind::MacOs, Arc::clone(&wake_b))?;

        actor_a.test_webdav_connection(
            dav.endpoint_url.clone(),
            "tester".to_owned(),
            Zeroizing::new("secret".to_owned()),
            "ClipboardX-ActorTest".to_owned(),
        )?;

        // Ingest LAN Quick Drop regular text, an ephemeral OTP (must stay local-only), and a PNG
        // image on Actor A.
        let id_txt = actor_a.ingest_lan_drop_item(LanReceivedItem::Text {
            plain: "mobile LAN drop project handoff notes".to_owned(),
        })?;

        let _id_otp = actor_a.ingest_lan_drop_item(LanReceivedItem::Text {
            plain: "mobile LAN drop verification code 739104".to_owned(),
        })?;

        let mut img = RgbaImage::new(8, 8);
        img.put_pixel(2, 2, Rgba([10, 200, 120, 255]));
        let mut png_buf = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img).write_to(&mut png_buf, ImageFormat::Png)?;
        let _id_img = actor_a.ingest_lan_drop_item(LanReceivedItem::Image {
            png_bytes: png_buf.into_inner(),
            width: 8,
            height: 8,
        })?;

        actor_a.add_item_tag(id_txt, "#mobile")?;
        let snap_a = actor_a.current_snapshot();
        assert_eq!(snap_a.total_clip_count, 3);
        assert_eq!(
            snap_a.clips[0].source_app_name.as_deref(),
            Some(LAN_QUICK_DROP_SOURCE_APP)
        );

        let rev_b_before = actor_b.current_snapshot().revision;
        let report_a = actor_a.sync_webdav_now(
            dav.endpoint_url.clone(),
            "tester".to_owned(),
            Zeroizing::new("secret".to_owned()),
            "ClipboardX-ActorTest".to_owned(),
            Zeroizing::new(b"shared-e2ee-master-pass".to_vec()),
        )?;
        // Ephemeral OTP stays local-only; only the regular note and PNG image are uploaded.
        assert_eq!(report_a.pushed_events, 2);
        assert_eq!(report_a.pushed_blobs, 1);

        let report_b = actor_b.sync_webdav_now(
            dav.endpoint_url.clone(),
            "tester".to_owned(),
            Zeroizing::new("secret".to_owned()),
            "ClipboardX-ActorTest".to_owned(),
            Zeroizing::new(b"shared-e2ee-master-pass".to_vec()),
        )?;
        assert_eq!(report_b.pulled_events, 2);
        assert_eq!(report_b.pulled_blobs, 1);

        let snap_b = actor_b.current_snapshot();
        assert!(snap_b.revision > rev_b_before);
        assert_eq!(wake_b.load(Ordering::Acquire), snap_b.revision);
        assert_eq!(snap_b.total_clip_count, 2);
        assert_eq!(snap_b.all_tags.len(), 1);
        assert_eq!(snap_b.all_tags[0].name, "mobile");

        actor_a.shutdown();
        actor_b.shutdown();
        Ok(())
    }

    #[test]
    fn counterexample_slow_webdav_test_and_sync_never_block_core_engine_actor() -> TestResult {
        use std::time::Instant;

        let req_started = Arc::new(AtomicBool::new(false));
        let slow_dav = MiniWebDavServer::spawn_with_delay(
            Duration::from_millis(350),
            Some(Arc::clone(&req_started)),
        )?;
        let dir_a = TempDirGuard::new("slow_a")?;
        let dir_b = TempDirGuard::new("slow_b")?;
        let actor_a = spawn_test_actor(&dir_a, OsKind::Windows, Arc::new(AtomicU64::new(0)))?;
        let actor_b = spawn_test_actor(&dir_b, OsKind::Linux, Arc::new(AtomicU64::new(0)))?;

        // 1. `test_webdav_connection` against a slow server must never block `CoreEngineActor`.
        let endpoint = slow_dav.endpoint_url.clone();
        let actor_for_test = actor_a.clone();
        let test_handle = thread::spawn(move || {
            actor_for_test.test_webdav_connection(
                endpoint,
                "tester".to_owned(),
                Zeroizing::new("secret".to_owned()),
                "ClipboardX-SlowTest".to_owned(),
            )
        });

        let wait_start = Instant::now();
        while !req_started.load(Ordering::Acquire) && wait_start.elapsed() < Duration::from_secs(2)
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            req_started.load(Ordering::Acquire),
            "slow WebDAV test request did not reach server"
        );

        let cfg_probe_start = Instant::now();
        actor_a.update_config(AppConfig::default_for_os(OsKind::Windows))?;
        actor_a.set_ui_visible(false);
        actor_a.sync_barrier()?;
        let cfg_probe_elapsed = cfg_probe_start.elapsed();
        assert!(
            cfg_probe_elapsed < Duration::from_millis(150),
            "CoreEngineActor stalled during test_webdav_connection: {cfg_probe_elapsed:?}"
        );
        assert!(test_handle.join().is_ok_and(|res| res.is_ok()));

        // 2. Seed one local clip, start slow `sync_webdav_now`, and concurrently run engine RPCs
        //    + ingest a brand-new clip while Stage 2 network I/O is blocked on the slow server.
        actor_a.ingest_lan_drop_item(LanReceivedItem::Text {
            plain: "pre-sync clip alpha".to_owned(),
        })?;
        req_started.store(false, Ordering::Release);

        let endpoint_sync = slow_dav.endpoint_url.clone();
        let actor_for_sync = actor_a.clone();
        let sync_handle = thread::spawn(move || {
            actor_for_sync.sync_webdav_now(
                endpoint_sync,
                "tester".to_owned(),
                Zeroizing::new("secret".to_owned()),
                "ClipboardX-SlowTest".to_owned(),
                Zeroizing::new(b"slow-e2ee-passphrase".to_vec()),
            )
        });

        let sync_wait = Instant::now();
        while !req_started.load(Ordering::Acquire) && sync_wait.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            req_started.load(Ordering::Acquire),
            "slow WebDAV sync request did not reach server"
        );

        let mid_sync_start = Instant::now();
        actor_a.update_config(AppConfig::default_for_os(OsKind::Windows))?;
        actor_a.set_ui_visible(true);
        let mid_clip_id = actor_a.ingest_lan_drop_item(LanReceivedItem::Text {
            plain: "mid-sync clip beta created while network blocked".to_owned(),
        })?;
        assert!(mid_clip_id.0 > 0);
        actor_a.sync_barrier()?;
        let mid_sync_elapsed = mid_sync_start.elapsed();
        assert!(
            mid_sync_elapsed < Duration::from_millis(150),
            "CoreEngineActor stalled during sync_webdav_now network phase: {mid_sync_elapsed:?}"
        );

        let first_report = sync_handle.join().map_err(|_| "sync thread panicked")??;
        assert_eq!(
            first_report.pushed_events, 1,
            "first sync must push only the snapshotted pre-sync clip"
        );

        // 3. Stage 3 must preserve the mid-sync clip's oplog cursor so the next sync pushes it
        //    cleanly to Device B without losing data.
        let second_report = actor_a.sync_webdav_now(
            slow_dav.endpoint_url.clone(),
            "tester".to_owned(),
            Zeroizing::new("secret".to_owned()),
            "ClipboardX-SlowTest".to_owned(),
            Zeroizing::new(b"slow-e2ee-passphrase".to_vec()),
        )?;
        assert_eq!(
            second_report.pushed_events, 1,
            "mid-sync clip created during Stage 2 must remain unpushed and flush on next sync"
        );

        let b_report = actor_b.sync_webdav_now(
            slow_dav.endpoint_url.clone(),
            "tester".to_owned(),
            Zeroizing::new("secret".to_owned()),
            "ClipboardX-SlowTest".to_owned(),
            Zeroizing::new(b"slow-e2ee-passphrase".to_vec()),
        )?;
        assert_eq!(b_report.pulled_events, 2);
        assert_eq!(actor_b.current_snapshot().total_clip_count, 2);

        actor_a.shutdown();
        actor_b.shutdown();
        Ok(())
    }

    #[test]
    fn counterexample_lan_drop_oversized_text_returns_413_and_does_not_persist()
    -> Result<(), Box<dyn std::error::Error>> {
        use cbx_domain::LanDropConfig;
        use cbx_sync::LanDropServer;

        let dir = TempDirGuard::new("lan-drop-cap")?;
        let wakeup = Arc::new(AtomicU64::new(0));
        let actor = spawn_test_actor(&dir, OsKind::Windows, wakeup)?;
        let mut cfg = AppConfig::default_for_os(OsKind::Windows);
        cfg.portable.retention.max_item_bytes = 1024;
        actor.update_config(cfg)?;

        let actor_for_cb = actor.clone();
        let mut server = LanDropServer::start(
            LanDropConfig {
                bind_ip: "127.0.0.1".to_owned(),
                port: 0,
                advertise_host: Some("127.0.0.1".to_owned()),
                ttl: Duration::from_secs(30),
                qr_module_px: 4,
            },
            move |item| actor_for_cb.ingest_lan_drop_item(item).map(|_| ()),
        )?;

        let addr = server.local_addr();
        let token = server.token().to_owned();
        let post_text = |payload: &str| -> Result<String, Box<dyn std::error::Error>> {
            let mut stream = TcpStream::connect(addr)?;
            stream.set_read_timeout(Some(Duration::from_secs(3)))?;
            let req = format!(
                "POST /d/{token}/text HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            stream.write_all(req.as_bytes())?;
            let mut resp = String::new();
            stream.read_to_string(&mut resp)?;
            Ok(resp)
        };

        // 1. Oversized text exceeding desktop single-item cap must receive 413, not 200 OK.
        let oversized = "x".repeat(2048);
        let resp_oversized = post_text(&oversized)?;
        assert!(
            resp_oversized.starts_with("HTTP/1.1 413 "),
            "expected HTTP 413 for oversized LAN drop text, got: {resp_oversized}"
        );
        assert_eq!(actor.current_snapshot().total_clip_count, 0);

        // 2. Normal text within cap succeeds with 200 OK and persists into SQLite.
        let resp_small = post_text("hello from mobile")?;
        assert!(
            resp_small.starts_with("HTTP/1.1 200 "),
            "expected HTTP 200 for valid LAN drop text, got: {resp_small}"
        );
        assert_eq!(actor.current_snapshot().total_clip_count, 1);

        server.stop();
        actor.shutdown();
        Ok(())
    }
}
