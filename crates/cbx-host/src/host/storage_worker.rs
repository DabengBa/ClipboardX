//! Single production storage opening boundary for the host.
//!
//! This module is the **only** host file permitted to instantiate [`OsSecretStore`],
//! [`BlobStore`], [`HistoryStore`], or [`VaultStore`]. All database handles are transferred
//! immediately into a single-writer background [`CoreEngineActor`], keeping UI views completely
//! isolated from SQLite connections and lock contention.

use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cbx_config::AppPaths;
use cbx_config::fs_atomic::{
    KNOWN_DATA_DIR_ATOMIC_BASENAMES, SweepStatus, TempSweepReport, sweep_owned_temp_files_in_dir,
};
use cbx_domain::{AppConfig, ClipboardXError, PlatformCapabilities, SecretStorePolicy};
use cbx_engine::{
    CoreEngine, CoreEngineActor, DEFAULT_HOT_INDEX_SOFT_CAP, EngineWakeup, VaultService,
};
use cbx_storage::{
    BlobStore, CasAuditBudget, CasAuditCancelHandle, CasAuditStepOutcome, CasRecoveryReport,
    HistoryStore, OsSecretStore, SegmentedCasAuditJob, SegmentedCasAuditReport, VaultStore,
    verify_startup_storage_roots,
};

use crate::logging::redact_home_paths;

const STORAGE_INIT_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(8);

/// Thread-safe handle for persisting and loading encrypted WebDAV and E2EE sync credentials
/// without exposing the underlying secret store constructor outside this storage boundary module.
#[derive(Clone, Debug)]
pub struct SyncCredentialsStore(pub Arc<OsSecretStore>);

impl SyncCredentialsStore {
    /// Returns the number of live strong references sharing the underlying secret store handle.
    pub fn ref_count(&self) -> usize {
        Arc::strong_count(&self.0)
    }
}

/// Scoped watchdog that logs a home-path-redacted `WARN` diagnostic if storage or keyring
/// initialization stalls longer than `timeout`, and exits immediately with zero resident thread
/// overhead as soon as initialization completes.
struct StorageInitWatchdog {
    done_tx: Option<SyncSender<()>>,
}

impl StorageInitWatchdog {
    fn spawn(
        timeout: Duration,
        redacted_data_dir: String,
        secret_policy: SecretStorePolicy,
        on_timeout: impl FnOnce(&str, SecretStorePolicy, u64) + Send + 'static,
    ) -> Self {
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
        if let Err(err) = thread::Builder::new()
            .name("clipboardx-storage-init-watchdog".to_owned())
            .spawn(move || {
                if matches!(
                    done_rx.recv_timeout(timeout),
                    Err(RecvTimeoutError::Timeout)
                ) {
                    let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
                    on_timeout(&redacted_data_dir, secret_policy, timeout_ms);
                }
            })
        {
            tracing::warn!(error = %err, "failed to spawn storage init watchdog thread");
        }
        Self {
            done_tx: Some(done_tx),
        }
    }
}

impl Drop for StorageInitWatchdog {
    fn drop(&mut self) {
        drop(self.done_tx.take());
    }
}

/// Combined structured report from the startup orphan-artifact recovery pass.
#[derive(Debug)]
pub struct StartupArtifactRecoveryReport {
    pub temp_sweep: TempSweepReport,
    pub cas_recovery: Result<CasRecoveryReport, cbx_domain::StorageError>,
}

/// Runs the production startup crash-recovery pass across `paths.data_dir` and `paths.blobs_dir`,
/// reclaiming only verified owned atomic temporary files and unreferenced CAS artifacts older than
/// `min_age`.
pub fn run_startup_artifact_recovery(
    paths: &AppPaths,
    history_store: &HistoryStore,
    min_age: Duration,
) -> StartupArtifactRecoveryReport {
    let temp_sweep =
        sweep_owned_temp_files_in_dir(&paths.data_dir, KNOWN_DATA_DIR_ATOMIC_BASENAMES, min_age);
    if temp_sweep.status != SweepStatus::Complete {
        tracing::warn!(
            status = ?temp_sweep.status,
            skipped_redirected = temp_sweep.skipped_redirected_entries,
            skipped_clock_skew = temp_sweep.skipped_clock_skew_files,
            metadata_errors = temp_sweep.metadata_errors,
            remove_errors = temp_sweep.remove_errors,
            "startup data-dir temp sweep finished with partial or failed status"
        );
    }

    let cas_recovery = history_store
        .retention()
        .recover_cas_artifacts(&paths.blobs_dir, min_age);
    match &cas_recovery {
        Ok(report) => {
            if !report.dangling_refs.is_empty() {
                tracing::warn!(
                    dangling_count = report.dangling_refs.len(),
                    referenced_blobs = report.referenced_blobs,
                    "startup CAS audit detected missing referenced blobs"
                );
            }
            if report.status != SweepStatus::Complete {
                tracing::warn!(
                    status = ?report.status,
                    skipped_redirected = report.skipped_redirected_entries,
                    skipped_clock_skew = report.skipped_clock_skew_entries,
                    skipped_unprotected_orphan_scan = report.skipped_unprotected_orphan_scan,
                    io_errors = report.io_errors,
                    "startup CAS recovery finished with partial or failed status"
                );
            }
            if temp_sweep.removed_files > 0
                || report.removed_temp_files > 0
                || report.removed_stale_pending_markers > 0
                || report.removed_orphan_blobs > 0
            {
                tracing::info!(
                    stale_data_tmps = temp_sweep.removed_files,
                    removed_temp_files = report.removed_temp_files,
                    removed_stale_pending_markers = report.removed_stale_pending_markers,
                    removed_orphan_blobs = report.removed_orphan_blobs,
                    "startup crash recovery reclaimed orphaned artifacts"
                );
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "startup CAS recovery scan failed");
        }
    }

    StartupArtifactRecoveryReport {
        temp_sweep,
        cas_recovery,
    }
}

/// Opens storage repositories under the sole storage boundary and spawns a [`CoreEngineActor`]
/// using default queue limits.
pub fn spawn_engine_actor(
    paths: &AppPaths,
    config: AppConfig,
    caps: &PlatformCapabilities,
    isolated_local_secret: bool,
    wakeup: Option<EngineWakeup>,
    before_opening_data: impl FnOnce() -> Result<(), ClipboardXError>,
) -> Result<(CoreEngineActor, SyncCredentialsStore), ClipboardXError> {
    spawn_engine_actor_with_limits(
        paths,
        config,
        caps,
        isolated_local_secret,
        wakeup,
        cbx_engine::EngineQueueLimits::default(),
        before_opening_data,
    )
}

/// Managed handle to the cancellable background startup CAS audit worker.
///
/// Cancels and joins the worker deterministically on [`Self::cancel_and_join`] or [`Drop`],
/// guaranteeing zero lingering audit threads or shard locks on shutdown or data-root switch.
pub struct StartupAuditWorkerHandle {
    cancel: CasAuditCancelHandle,
    thread: Mutex<Option<JoinHandle<SegmentedCasAuditReport>>>,
    final_report: Arc<Mutex<Option<SegmentedCasAuditReport>>>,
}

impl StartupAuditWorkerHandle {
    fn spawn(
        history_store: HistoryStore,
        blobs_dir: std::path::PathBuf,
        blobs_canon: std::path::PathBuf,
        min_age: Duration,
        budget: CasAuditBudget,
    ) -> Self {
        let cancel = CasAuditCancelHandle::new(blobs_canon.clone());
        let cancel_bg = cancel.clone();
        let final_report = Arc::new(Mutex::new(None));
        let report_bg = Arc::clone(&final_report);

        let handle = match thread::Builder::new()
            .name("clipboardx-cas-audit".to_owned())
            .spawn(move || {
                let mut job = SegmentedCasAuditJob::with_defaults(
                    history_store,
                    blobs_dir,
                    blobs_canon,
                    min_age,
                    budget,
                    cancel_bg.clone(),
                );
                let terminal = loop {
                    match job.step_slice() {
                        CasAuditStepOutcome::Continue { .. } => {
                            if cancel_bg.is_cancelled() {
                                continue;
                            }
                            if !budget.inter_slice_yield.is_zero() {
                                thread::sleep(budget.inter_slice_yield);
                            }
                        }
                        CasAuditStepOutcome::Completed(rep)
                        | CasAuditStepOutcome::Cancelled(rep)
                        | CasAuditStepOutcome::Failed(rep) => break rep,
                    }
                };
                if terminal.cas_report.removed_temp_files > 0
                    || terminal.cas_report.removed_stale_pending_markers > 0
                    || terminal.cas_report.removed_orphan_blobs > 0
                {
                    tracing::info!(
                        slices = terminal.slices_executed,
                        removed_tmps = terminal.cas_report.removed_temp_files,
                        removed_pending = terminal.cas_report.removed_stale_pending_markers,
                        removed_orphans = terminal.cas_report.removed_orphan_blobs,
                        "background segmented CAS audit reclaimed orphaned artifacts"
                    );
                }
                if let Ok(mut slot) = report_bg.lock() {
                    *slot = Some(terminal.clone());
                }
                terminal
            }) {
            Ok(h) => Some(h),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed to spawn background segmented CAS audit thread"
                );
                None
            }
        };

        Self {
            cancel,
            thread: Mutex::new(handle),
            final_report,
        }
    }

    /// Signals cancellation and joins the background audit thread cleanly.
    pub fn cancel_and_join(&self) -> Option<SegmentedCasAuditReport> {
        self.cancel.cancel();
        if let Ok(mut guard) = self.thread.lock()
            && let Some(h) = guard.take()
            && let Ok(rep) = h.join()
        {
            return Some(rep);
        }
        self.last_report()
    }

    /// Waits for the background audit thread to finish naturally without cancelling it.
    pub fn wait_for_completion(&self) -> Option<SegmentedCasAuditReport> {
        if let Ok(mut guard) = self.thread.lock()
            && let Some(h) = guard.take()
            && let Ok(rep) = h.join()
        {
            return Some(rep);
        }
        self.last_report()
    }

    /// Returns the most recent completed or cancelled audit report, if finished.
    pub fn last_report(&self) -> Option<SegmentedCasAuditReport> {
        self.final_report.lock().ok().and_then(|g| g.clone())
    }
}

impl Drop for StartupAuditWorkerHandle {
    fn drop(&mut self) {
        let _ = self.cancel_and_join();
    }
}

/// Tuning parameters for spawning the single-writer engine actor with background segmented CAS audit.
#[derive(Debug, Clone, Copy)]
pub struct EngineAuditBootstrapTuning {
    pub isolated_local_secret: bool,
    pub queue_limits: cbx_engine::EngineQueueLimits,
    pub audit_budget: CasAuditBudget,
}

/// Opens storage repositories under the sole storage boundary and spawns a [`CoreEngineActor`]
/// with explicit queue limits plus a managed cancellable background segmented CAS audit handle.
pub fn spawn_engine_actor_with_audit(
    paths: &AppPaths,
    config: AppConfig,
    caps: &PlatformCapabilities,
    wakeup: Option<EngineWakeup>,
    tuning: EngineAuditBootstrapTuning,
    before_opening_data: impl FnOnce() -> Result<(), ClipboardXError>,
) -> Result<
    (
        CoreEngineActor,
        SyncCredentialsStore,
        StartupAuditWorkerHandle,
    ),
    ClipboardXError,
> {
    spawn_engine_actor_with_audit_inner(
        paths,
        config,
        caps,
        wakeup,
        tuning,
        None,
        before_opening_data,
    )
}

/// Test-only entrypoint allowing an injected in-memory [`cbx_domain::SecretStore`] for vault
/// operations without ever touching the host OS keyring.
#[cfg(any(test, feature = "test-support"))]
pub fn spawn_engine_actor_with_audit_and_vault_secret(
    paths: &AppPaths,
    config: AppConfig,
    caps: &PlatformCapabilities,
    wakeup: Option<EngineWakeup>,
    tuning: EngineAuditBootstrapTuning,
    vault_secret_override: Option<Arc<dyn cbx_domain::SecretStore>>,
    before_opening_data: impl FnOnce() -> Result<(), ClipboardXError>,
) -> Result<
    (
        CoreEngineActor,
        SyncCredentialsStore,
        StartupAuditWorkerHandle,
    ),
    ClipboardXError,
> {
    spawn_engine_actor_with_audit_inner(
        paths,
        config,
        caps,
        wakeup,
        tuning,
        vault_secret_override,
        before_opening_data,
    )
}

fn spawn_engine_actor_with_audit_inner(
    paths: &AppPaths,
    config: AppConfig,
    caps: &PlatformCapabilities,
    wakeup: Option<EngineWakeup>,
    tuning: EngineAuditBootstrapTuning,
    vault_secret_override: Option<Arc<dyn cbx_domain::SecretStore>>,
    before_opening_data: impl FnOnce() -> Result<(), ClipboardXError>,
) -> Result<
    (
        CoreEngineActor,
        SyncCredentialsStore,
        StartupAuditWorkerHandle,
    ),
    ClipboardXError,
> {
    let isolated_local_secret = tuning.isolated_local_secret;
    let queue_limits = tuning.queue_limits;
    let audit_budget = tuning.audit_budget;
    let redacted_dir = redact_home_paths(&paths.data_dir.display().to_string());
    let _watchdog = StorageInitWatchdog::spawn(
        STORAGE_INIT_WATCHDOG_TIMEOUT,
        redacted_dir,
        caps.secret_store_policy,
        |dir, policy, timeout_ms| {
            tracing::warn!(
                data_dir = dir,
                secret_store_policy = ?policy,
                elapsed_ms = timeout_ms,
                "storage initialization exceeded watchdog threshold; OS keyring or filesystem lock may be blocking"
            );
        },
    );

    let repositories = open_repositories(
        paths,
        &config,
        caps.secret_store_policy,
        isolated_local_secret,
        caps.secret_store_state().is_supported(),
        vault_secret_override,
        before_opening_data,
    )?;
    let audit_store = repositories.history_store.clone();
    let audit_blobs_dir = paths.blobs_dir.clone();
    let OpenedRepositories {
        history_store,
        vault,
        sync_credentials,
        blobs_canon,
    } = repositories;
    let engine = build_index(history_store, vault, config, wakeup)?;
    let actor = CoreEngineActor::spawn_with_limits(engine, queue_limits)?;
    let audit_handle = StartupAuditWorkerHandle::spawn(
        audit_store,
        audit_blobs_dir,
        blobs_canon,
        Duration::from_secs(600),
        audit_budget,
    );
    Ok((actor, sync_credentials, audit_handle))
}

struct OpenedRepositories {
    history_store: HistoryStore,
    vault: VaultService,
    sync_credentials: SyncCredentialsStore,
    blobs_canon: std::path::PathBuf,
}

fn open_repositories(
    paths: &AppPaths,
    config: &AppConfig,
    policy: SecretStorePolicy,
    isolated_local_secret: bool,
    trusted_unlock: bool,
    vault_secret_override: Option<Arc<dyn cbx_domain::SecretStore>>,
    before_opening_data: impl FnOnce() -> Result<(), ClipboardXError>,
) -> Result<OpenedRepositories, ClipboardXError> {
    let secret_store = Arc::new(if isolated_local_secret {
        OsSecretStore::local_file_only(paths.data_dir.as_path())
    } else {
        OsSecretStore::with_policy(policy, paths.data_dir.as_path())
    });

    before_opening_data()?;

    // Mandatory fast synchronous root ownership check: reject redirected/unreadable storage roots
    // before opening SQLite or reporting engine readiness.
    let (_data_canon, blobs_canon) =
        verify_startup_storage_roots(&paths.data_dir, &paths.blobs_dir)?;

    let blobs = Arc::new(BlobStore::new(paths.blobs_dir.clone())?);
    let history_store = HistoryStore::open(&paths.history_db_path, blobs)?;

    // Fast top-level temp sweep (only known config/state atomic basenames; never traverses CAS shards).
    let temp_sweep = sweep_owned_temp_files_in_dir(
        &paths.data_dir,
        KNOWN_DATA_DIR_ATOMIC_BASENAMES,
        Duration::from_secs(600),
    );
    if temp_sweep.status != SweepStatus::Complete {
        tracing::warn!(
            status = ?temp_sweep.status,
            skipped_redirected = temp_sweep.skipped_redirected_entries,
            skipped_clock_skew = temp_sweep.skipped_clock_skew_files,
            "startup data-dir temp sweep finished with partial or failed status"
        );
    }

    let sync_credentials = SyncCredentialsStore(Arc::clone(&secret_store));
    let vault_store = VaultStore::new(paths.vault_db_path.clone());
    let vault_secret: Arc<dyn cbx_domain::SecretStore> =
        vault_secret_override.unwrap_or(secret_store as Arc<dyn cbx_domain::SecretStore>);
    let vault = VaultService::new(vault_store, vault_secret);

    if !isolated_local_secret
        && trusted_unlock
        && vault.exists()
        && let Err(err) = vault.try_unlock_trusted(config.local.vault_unlock_policy)
    {
        tracing::warn!(error = %err, "trusted vault unlock skipped during bootstrap");
    }
    Ok(OpenedRepositories {
        history_store,
        vault,
        sync_credentials,
        blobs_canon,
    })
}

fn build_index(
    history_store: HistoryStore,
    vault: VaultService,
    config: AppConfig,
    wakeup: Option<EngineWakeup>,
) -> Result<CoreEngine, ClipboardXError> {
    CoreEngine::with_options(
        history_store,
        vault,
        config,
        DEFAULT_HOT_INDEX_SOFT_CAP,
        wakeup,
    )
}

#[cfg(feature = "perf-probe")]
pub fn probe_repositories(
    directory: &crate::perf_probe::PerfProbeDirectory,
    indexed: bool,
) -> Result<impl Sized, ClipboardXError> {
    let paths = directory.claim()?;
    super::shared::ensure_runtime_dirs(&paths)?;
    let config = AppConfig::default();
    let repositories = open_repositories(
        &paths,
        &config,
        SecretStorePolicy::OsKeyring,
        true,
        false,
        None,
        || Ok(()),
    )?;
    if indexed {
        let engine = build_index(repositories.history_store, repositories.vault, config, None)?;
        Ok((None, Some(engine), Some(repositories.sync_credentials)))
    } else {
        Ok((Some(repositories), None, None))
    }
}

/// Opens storage repositories under the sole storage boundary and spawns a [`CoreEngineActor`]
/// with explicit queue capacity and byte-budget limits.
pub fn spawn_engine_actor_with_limits(
    paths: &AppPaths,
    config: AppConfig,
    caps: &PlatformCapabilities,
    isolated_local_secret: bool,
    wakeup: Option<EngineWakeup>,
    queue_limits: cbx_engine::EngineQueueLimits,
    before_opening_data: impl FnOnce() -> Result<(), ClipboardXError>,
) -> Result<(CoreEngineActor, SyncCredentialsStore), ClipboardXError> {
    let (actor, creds, audit_handle) = spawn_engine_actor_with_audit(
        paths,
        config,
        caps,
        wakeup,
        EngineAuditBootstrapTuning {
            isolated_local_secret,
            queue_limits,
            audit_budget: CasAuditBudget::default(),
        },
        before_opening_data,
    )?;
    drop(audit_handle);
    Ok((actor, creds))
}

/// Executes a single headless E2EE WebDAV synchronization cycle (`--sync-webdav-once`) without
/// initializing GPUI, routing all remote batch applications through the authoritative
/// [`CoreEngineActor::sync_webdav_with_options`] -> [`CoreEngine::execute_sync_apply_batch`]
/// pipeline.
pub fn run_webdav_sync_once_headless(
    paths: &AppPaths,
    config: &AppConfig,
    caps: &PlatformCapabilities,
    trigger: cbx_domain::WebDavSyncTrigger,
    direction: cbx_domain::SyncDirection,
) -> Result<Option<cbx_domain::SyncRunReport>, cbx_sync::SyncError> {
    let endpoint = config.local.webdav_endpoint_url.trim();
    if !config.local.webdav_sync_enabled || endpoint.is_empty() {
        return Ok(None);
    }

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let secret_store = Arc::new(OsSecretStore::with_policy(
        caps.secret_store_policy,
        paths.data_dir.as_path(),
    ));
    let remote_dir = if config.local.webdav_remote_dir.trim().is_empty() {
        "ClipboardX-Sync".to_owned()
    } else {
        config.local.webdav_remote_dir.trim().to_owned()
    };
    let scope = cbx_sync::WebDavTransport::identity_for(
        endpoint,
        &config.local.webdav_username,
        &remote_dir,
    )?;
    let Some((webdav_password, e2ee_passphrase, cached_key)) = secret_store
        .load_sync_credentials_for_remote(&scope)
        .map_err(|_| cbx_sync::SyncError::CredentialsUnreadable)?
    else {
        return Err(cbx_sync::SyncError::CredentialsAbsent);
    };
    if e2ee_passphrase.is_empty() {
        return Err(cbx_sync::SyncError::CredentialsAbsent);
    }

    let blobs =
        Arc::new(BlobStore::new(paths.blobs_dir.clone()).map_err(cbx_sync::SyncError::Storage)?);
    let history_store =
        HistoryStore::open(&paths.history_db_path, blobs).map_err(cbx_sync::SyncError::Storage)?;
    let vault_store = VaultStore::new(paths.vault_db_path.clone());
    let vault = VaultService::new(
        vault_store,
        Arc::clone(&secret_store) as Arc<dyn cbx_domain::SecretStore>,
    );
    let engine = CoreEngine::new(history_store, vault, config.clone()).map_err(|err| {
        cbx_sync::SyncError::Storage(cbx_domain::StorageError::database(err.to_string()))
    })?;
    let actor = CoreEngineActor::spawn(engine).map_err(|err| {
        cbx_sync::SyncError::Storage(cbx_domain::StorageError::database(err.to_string()))
    })?;

    let exec_res = actor.sync_webdav_with_options(cbx_engine::WebDavSyncOptions {
        endpoint_url: endpoint.to_owned(),
        username: config.local.webdav_username.trim().to_owned(),
        password: webdav_password,
        remote_dir,
        e2ee_passphrase,
        direction: cbx_engine::WebDavSyncDirection::Explicit(direction),
        data_dir: &paths.data_dir,
        seeded_derived_key: cached_key,
    });
    actor.shutdown();

    let report_res = match exec_res {
        Ok(exec) => Ok(exec.report),
        Err(err) => Err(err),
    };

    let status_outcome = cbx_sync::persist_webdav_sync_outcome(
        &paths.data_dir,
        None,
        now_ms,
        trigger,
        report_res.as_ref().copied(),
    );
    if let Some(ref persist_err) = status_outcome.persist_error {
        tracing::warn!(
            error = %persist_err,
            "failed to persist background WebDAV sync status record"
        );
    }
    report_res.map(Some)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    #[test]
    fn watchdog_stays_silent_when_dropped_early_and_fires_when_stalled() {
        let fired_fast = Arc::new(AtomicBool::new(false));
        let fast_flag = Arc::clone(&fired_fast);
        let guard = StorageInitWatchdog::spawn(
            Duration::from_millis(80),
            "<HOME>/ClipboardX".to_owned(),
            SecretStorePolicy::OsKeyring,
            move |_, _, _| {
                fast_flag.store(true, Ordering::Release);
            },
        );
        drop(guard);
        thread::sleep(Duration::from_millis(110));
        assert!(!fired_fast.load(Ordering::Acquire));

        let (alert_tx, alert_rx) = mpsc::sync_channel::<String>(1);
        let _slow_guard = StorageInitWatchdog::spawn(
            Duration::from_millis(20),
            "<HOME>/ClipboardX".to_owned(),
            SecretStorePolicy::OsKeyring,
            move |dir, _, _| {
                let _ = alert_tx.send(dir.to_owned());
            },
        );
        let alerted_dir = alert_rx.recv_timeout(Duration::from_secs(2)).ok();
        assert_eq!(alerted_dir.as_deref(), Some("<HOME>/ClipboardX"));
    }
}
