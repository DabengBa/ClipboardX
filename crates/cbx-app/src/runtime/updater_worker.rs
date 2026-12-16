//! On-demand background workers for manual zero-telemetry software update checks,
//! release archive verification, and RapidOCR plugin downloads.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use cbx_engine::CoreEngineActor;
use cbx_model::{AppConfig, SingleInstanceWakeup, UpdateChannel, UpdateClient, UpdateReleaseInfo};
use cbx_ocr::{InstalledOcrPlugin, OcrPluginManager};
use cbx_platform::{
    PlatformBundle, clear_stale_single_instance_wakeup, poll_single_instance_wakeup,
};
use cbx_updater::{GitHubUpdateClient, current_platform_key, download_and_verify_release};
use serde::{Deserialize, Serialize};

use super::background_workers::prune_transient_disk_caches;
use super::confidential_scrubber::ConfidentialClipboardScrubber;
use super::config_persister::ConfigPersister;
use super::storage_worker::SyncCredentialsStore;
use super::{
    ModalDialogGuard, OcrDownloadStatus, UiEvent, UiWakeupSlot, UpdateStatus, trigger_ui_wakeup,
};
use crate::daemon::worker_bridge::WorkerIpcClient;

const PENDING_UPDATE_CACHE_FILE: &str = "pending_update.json";
const PENDING_UPDATE_MAX_AGE_SECS: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedPendingUpdate {
    checked_at_epoch_secs: u64,
    info: UpdateReleaseInfo,
}

fn current_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Persists or clears the one-shot headless update check cache under `data_dir`.
pub(crate) fn save_or_clear_pending_update(data_dir: &Path, info: Option<&UpdateReleaseInfo>) {
    let path = data_dir.join(PENDING_UPDATE_CACHE_FILE);
    let Some(release) = info else {
        let _ = std::fs::remove_file(&path);
        return;
    };
    let payload = CachedPendingUpdate {
        checked_at_epoch_secs: current_epoch_secs(),
        info: release.clone(),
    };
    if let Ok(raw) = serde_json::to_vec(&payload) {
        let tmp = data_dir.join(format!("{PENDING_UPDATE_CACHE_FILE}.tmp"));
        if std::fs::write(&tmp, raw).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Loads a fresh (<24h) unignored update discovered by a headless background check, if any.
pub(crate) fn load_fresh_pending_update(
    data_dir: &Path,
    current_version: &str,
    ignored_version: Option<&str>,
) -> Option<UpdateReleaseInfo> {
    let path = data_dir.join(PENDING_UPDATE_CACHE_FILE);
    let bytes = std::fs::read(&path).ok()?;
    let cached: CachedPendingUpdate = serde_json::from_slice(&bytes).ok()?;
    let now = current_epoch_secs();
    if now.saturating_sub(cached.checked_at_epoch_secs) > PENDING_UPDATE_MAX_AGE_SECS {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    let clean_found = cached.info.version.trim().trim_start_matches(['v', 'V']);
    let clean_current = current_version.trim().trim_start_matches(['v', 'V']);
    if clean_found.eq_ignore_ascii_case(clean_current) {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    if ignored_version.is_some_and(|ign| {
        ign.trim()
            .trim_start_matches(['v', 'V'])
            .eq_ignore_ascii_case(clean_found)
    }) {
        return None;
    }
    Some(cached.info)
}

const UPDATE_CHECK_STARTUP_DELAY: Duration = Duration::from_secs(15);
const UPDATE_CHECK_RETRY_DELAY: Duration = Duration::from_secs(180);
const UPDATE_CHECK_PERIODIC_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

fn next_periodic_update_delay(is_first_attempt: bool, failed: bool) -> Duration {
    if is_first_attempt && failed {
        UPDATE_CHECK_RETRY_DELAY
    } else {
        UPDATE_CHECK_PERIODIC_INTERVAL
    }
}

pub(super) fn spawn_periodic_update_check(
    platform: Arc<PlatformBundle>,
    config: Arc<ArcSwap<AppConfig>>,
    status_arc: Arc<Mutex<UpdateStatus>>,
    ui_tx: Sender<UiEvent>,
    ui_wakeup: UiWakeupSlot,
) {
    thread::Builder::new()
        .name("clipboardx-periodic-update".to_owned())
        .spawn(move || {
            let mut next_sleep = UPDATE_CHECK_STARTUP_DELAY;
            let mut is_first_attempt = true;

            loop {
                thread::sleep(next_sleep);

                let cfg = config.load();
                let (enabled, channel, ignored_version) = (
                    cfg.background_auto_update,
                    cfg.update_channel,
                    cfg.ignored_update_version.clone(),
                );

                let already_actionable = status_arc.lock().is_ok_and(|s| {
                    matches!(
                        *s,
                        UpdateStatus::Checking
                            | UpdateStatus::Available(_)
                            | UpdateStatus::Downloading(_)
                            | UpdateStatus::ReadyToRestart { .. }
                    )
                });

                if !enabled || already_actionable {
                    is_first_attempt = false;
                    next_sleep = UPDATE_CHECK_PERIODIC_INTERVAL;
                    continue;
                }

                let client = GitHubUpdateClient::new(env!("CARGO_PKG_VERSION"));
                let failed = match client.check_latest(channel) {
                    Ok(Some(info)) => {
                        let clean_found = info.version.trim().trim_start_matches(['v', 'V']);
                        let is_ignored = ignored_version.as_deref().is_some_and(|ign| {
                            ign.trim()
                                .trim_start_matches(['v', 'V'])
                                .eq_ignore_ascii_case(clean_found)
                        });
                        if !is_ignored {
                            if let Ok(mut s) = status_arc.lock() {
                                *s = UpdateStatus::Available(info);
                            }
                            let _ = ui_tx.send(UiEvent::UpdateStateChanged);
                            trigger_ui_wakeup(&ui_wakeup);
                        }
                        false
                    }
                    Ok(None) => false,
                    Err(err) => {
                        tracing::debug!(error = %err, "background update check skipped");
                        true
                    }
                };

                platform.system.trim_allocator_caches();
                next_sleep = next_periodic_update_delay(is_first_attempt, failed);
                is_first_attempt = false;
            }
        })
        .ok();
}

const AUTO_SYNC_WORKER_POLL_STEP: Duration = Duration::from_secs(10);

pub(super) struct PeriodicWebDavSyncDeps {
    pub(super) platform: Arc<PlatformBundle>,
    pub(super) engine: CoreEngineActor,
    pub(super) config: Arc<ArcSwap<AppConfig>>,
    pub(super) sync_credentials: SyncCredentialsStore,
    pub(super) sync_in_flight_depth: Arc<AtomicUsize>,
    pub(super) ui_tx: Sender<UiEvent>,
    pub(super) ui_wakeup: UiWakeupSlot,
}

/// Runs low-power periodic and mutation-debounced background E2EE WebDAV synchronization in
/// single-process desktop mode whenever `webdav_sync_enabled` is enabled and credentials exist.
pub(super) fn spawn_periodic_webdav_sync(deps: PeriodicWebDavSyncDeps) {
    let PeriodicWebDavSyncDeps {
        platform,
        engine,
        config,
        sync_credentials,
        sync_in_flight_depth,
        ui_tx,
        ui_wakeup,
    } = deps;
    thread::Builder::new()
        .name("clipboardx-auto-sync".to_owned())
        .spawn(move || {
            let mut scheduler = crate::daemon::state::AutoWebDavSyncScheduler::new(Instant::now());
            let mut was_enabled = config.load().webdav_sync_enabled;
            let mut last_seen_revision = engine.snapshot_handle().load().revision;

            loop {
                thread::sleep(AUTO_SYNC_WORKER_POLL_STEP);
                let now = Instant::now();
                let cfg = config.load();
                let endpoint = cfg.webdav_endpoint_url.trim().to_owned();
                let enabled = cfg.webdav_sync_enabled;
                if enabled && !was_enabled {
                    scheduler.arm_soon(now);
                }
                was_enabled = enabled;

                let cur_revision = engine.snapshot_handle().load().revision;
                if cur_revision != last_seen_revision {
                    last_seen_revision = cur_revision;
                    if enabled && !endpoint.is_empty() {
                        scheduler.note_local_mutation(now);
                    }
                }

                if !scheduler.should_trigger(now, enabled, !endpoint.is_empty()) {
                    continue;
                }
                if sync_in_flight_depth.load(Ordering::Acquire) > 0 {
                    continue;
                }

                let Ok(Some((webdav_password, e2ee_passphrase))) = sync_credentials.load() else {
                    scheduler.mark_started();
                    scheduler.mark_finished(Instant::now(), false);
                    continue;
                };
                if e2ee_passphrase.is_empty() {
                    scheduler.mark_started();
                    scheduler.mark_finished(Instant::now(), false);
                    continue;
                }

                let _busy_guard = ModalDialogGuard::acquire(Arc::clone(&sync_in_flight_depth));
                scheduler.mark_started();
                let remote_dir = if cfg.webdav_remote_dir.trim().is_empty() {
                    "ClipboardX-Sync".to_owned()
                } else {
                    cfg.webdav_remote_dir.trim().to_owned()
                };
                let succeeded = match engine.sync_webdav_now(
                    endpoint,
                    cfg.webdav_username.trim().to_owned(),
                    webdav_password,
                    remote_dir,
                    e2ee_passphrase,
                ) {
                    Ok(report) => {
                        if report.pulled_events > 0 {
                            last_seen_revision = engine.snapshot_handle().load().revision;
                            let _ = ui_tx.send(UiEvent::HistoryUpdated);
                            trigger_ui_wakeup(&ui_wakeup);
                        }
                        true
                    }
                    Err(err) => {
                        tracing::debug!(error = %err, "background WebDAV auto-sync attempt skipped");
                        false
                    }
                };
                drop(_busy_guard);
                platform.system.trim_allocator_caches();
                scheduler.mark_finished(Instant::now(), succeeded);
            }
        })
        .ok();
}

pub(super) struct BackgroundMaintenanceDeps {
    pub(super) platform: Arc<PlatformBundle>,
    pub(super) engine: CoreEngineActor,
    pub(super) config: Arc<ArcSwap<AppConfig>>,
    pub(super) confidential_scrubber: ConfidentialClipboardScrubber,
    pub(super) data_dir: PathBuf,
    pub(super) has_native_wakeup_listener: bool,
    pub(super) writes_since_prune: Arc<AtomicUsize>,
    pub(super) ui_tx: Sender<UiEvent>,
    pub(super) ui_wakeup: UiWakeupSlot,
}

pub(super) fn spawn_background_maintenance(deps: BackgroundMaintenanceDeps) {
    let BackgroundMaintenanceDeps {
        platform,
        engine,
        config,
        confidential_scrubber,
        data_dir,
        has_native_wakeup_listener,
        writes_since_prune,
        ui_tx,
        ui_wakeup,
    } = deps;
    clear_stale_single_instance_wakeup(&data_dir);
    thread::Builder::new()
        .name("clipboardx-maintenance".to_owned())
        .spawn(move || {
            let mut ticks: u64 = 0;
            let mut retention_tracker =
                crate::daemon::state::RetentionPruneTracker::new(Instant::now());
            loop {
                thread::sleep(Duration::from_millis(280));
                ticks = ticks.wrapping_add(1);
                let _ = confidential_scrubber.poll_and_scrub_due(&platform);
                if crate::daemon::state::should_poll_wakeup_signal_file(has_native_wakeup_listener)
                    && let Some(signal) = poll_single_instance_wakeup(&data_dir)
                {
                    let ev = match signal {
                        SingleInstanceWakeup::Toggle => UiEvent::TogglePanelFromCli,
                        SingleInstanceWakeup::Wake => UiEvent::ActivateExistingInstance,
                    };
                    let _ = ui_tx.send(ev);
                    trigger_ui_wakeup(&ui_wakeup);
                }
                if ticks.is_multiple_of(7)
                    && engine.snapshot_handle().load().vault_unlocked
                    && let Ok(true) = engine.expire_vault_if_timed_out()
                {
                    let _ = ui_tx.send(UiEvent::HistoryUpdated);
                    trigger_ui_wakeup(&ui_wakeup);
                }
                if ticks.is_multiple_of(18) {
                    let otp_ttl = config.load().auto_expire_otp_seconds;
                    if otp_ttl > 0
                        && let Ok(burned) = engine.purge_expired_otp()
                        && burned > 0
                    {
                        let _ = ui_tx.send(UiEvent::HistoryUpdated);
                        trigger_ui_wakeup(&ui_wakeup);
                    }
                }
                let newly_written = writes_since_prune.swap(0, Ordering::AcqRel);
                if newly_written > 0 {
                    retention_tracker.record_writes(newly_written);
                }
                let now = Instant::now();
                let max_items_enabled = config.load().retention.max_items > 0;
                if let Some(reason) = retention_tracker.due_reason(now, max_items_enabled) {
                    let pruned = engine.prune_retention().unwrap_or(0);
                    retention_tracker.mark_completed(now, reason);
                    if pruned > 0 {
                        let _ = ui_tx.send(UiEvent::HistoryUpdated);
                        trigger_ui_wakeup(&ui_wakeup);
                    }
                    if reason == crate::daemon::state::RetentionPruneReason::PeriodicMaintenance {
                        let _ = prune_transient_disk_caches(&data_dir, &data_dir.join("updates"));
                        engine.checkpoint_wal_passive();
                        platform.system.trim_allocator_caches();
                    }
                }
            }
        })
        .ok();
}

pub(super) struct RapidOcrDownloadDeps {
    pub(super) manager: OcrPluginManager,
    pub(super) status_arc: Arc<Mutex<OcrDownloadStatus>>,
    pub(super) config_arc: Arc<ArcSwap<AppConfig>>,
    pub(super) config_write_lock: Arc<Mutex<()>>,
    pub(super) engine: CoreEngineActor,
    pub(super) config_persister: ConfigPersister,
    pub(super) worker_ipc: Option<Arc<WorkerIpcClient>>,
    pub(super) ui_tx: Sender<UiEvent>,
    pub(super) ui_wakeup: UiWakeupSlot,
}

pub(super) fn spawn_rapidocr_download(deps: RapidOcrDownloadDeps) {
    let RapidOcrDownloadDeps {
        manager,
        status_arc,
        config_arc,
        config_write_lock,
        engine,
        config_persister,
        worker_ipc,
        ui_tx,
        ui_wakeup,
    } = deps;
    thread::Builder::new()
        .name("clipboardx-rapidocr-download".to_owned())
        .spawn(move || {
            let result =
                download_rapidocr_manifest_and_install(&manager, &status_arc, &ui_tx, &ui_wakeup);
            match result {
                Ok(installed) => {
                    let plugin_id = installed.manifest.id;
                    let updated = {
                        let _guard = config_write_lock.lock();
                        let mut next = (**config_arc.load()).clone();
                        next.active_ocr_plugin = Some(plugin_id);
                        config_arc.store(Arc::new(next.clone()));
                        next
                    };
                    let _ = engine.update_config(updated);
                    config_persister.schedule_save(None);
                    if let Some(ipc) = worker_ipc.as_ref() {
                        config_persister.flush_now();
                        ipc.reload_config();
                    }
                    if let Ok(mut s) = status_arc.lock() {
                        *s = OcrDownloadStatus::Idle;
                    }
                    let _ = ui_tx.send(UiEvent::ConfigUpdated);
                    trigger_ui_wakeup(&ui_wakeup);
                }
                Err(err) => {
                    if let Ok(mut s) = status_arc.lock() {
                        *s = OcrDownloadStatus::Error(err);
                    }
                    let _ = ui_tx.send(UiEvent::UpdateStateChanged);
                    trigger_ui_wakeup(&ui_wakeup);
                }
            }
        })
        .ok();
}

pub(super) fn spawn_manual_update_check(
    channel: UpdateChannel,
    status_arc: Arc<Mutex<UpdateStatus>>,
    ui_tx: Sender<UiEvent>,
    ui_wakeup: UiWakeupSlot,
) {
    thread::Builder::new()
        .name("clipboardx-update-check".to_owned())
        .spawn(move || {
            let client = GitHubUpdateClient::new(env!("CARGO_PKG_VERSION"));
            let next = match client.check_latest(channel) {
                Ok(Some(info)) => UpdateStatus::Available(info),
                Ok(None) => UpdateStatus::UpToDate,
                Err(err) => UpdateStatus::Error(err.to_string()),
            };
            if let Ok(mut s) = status_arc.lock() {
                *s = next;
            }
            let _ = ui_tx.send(UiEvent::UpdateStateChanged);
            trigger_ui_wakeup(&ui_wakeup);
        })
        .ok();
}

pub(super) fn spawn_update_download(
    info: UpdateReleaseInfo,
    staging_dir: PathBuf,
    status_arc: Arc<Mutex<UpdateStatus>>,
    ui_tx: Sender<UiEvent>,
    ui_wakeup: UiWakeupSlot,
) {
    thread::Builder::new()
        .name("clipboardx-update-download".to_owned())
        .spawn(move || {
            let client = GitHubUpdateClient::new(env!("CARGO_PKG_VERSION"));
            let staged = std::env::current_exe()
                .map_err(|err| cbx_model::UpdaterError::Install(err.to_string()))
                .and_then(|current_exe| {
                    download_and_verify_release(
                        &info,
                        &staging_dir,
                        client.public_key_hex(),
                        current_platform_key(),
                        &current_exe,
                    )
                });
            let next = match staged {
                Ok(staged) => UpdateStatus::ReadyToRestart { info, staged },
                Err(err) => UpdateStatus::Error(err.to_string()),
            };
            if let Ok(mut s) = status_arc.lock() {
                *s = next;
            }
            let _ = ui_tx.send(UiEvent::UpdateStateChanged);
            trigger_ui_wakeup(&ui_wakeup);
        })
        .ok();
}

fn download_rapidocr_manifest_and_install(
    manager: &OcrPluginManager,
    status_arc: &Arc<Mutex<OcrDownloadStatus>>,
    ui_tx: &Sender<UiEvent>,
    ui_wakeup: &UiWakeupSlot,
) -> Result<InstalledOcrPlugin, String> {
    let mut last_emit = std::time::Instant::now()
        .checked_sub(Duration::from_millis(200))
        .unwrap_or_else(std::time::Instant::now);
    let mut last_stage = "";

    manager
        .install_official_rapidocr_with_progress(|downloaded, total, stage| {
            let now = std::time::Instant::now();
            if stage != last_stage || now.duration_since(last_emit) >= Duration::from_millis(80) {
                last_stage = stage;
                last_emit = now;
                if let Ok(mut s) = status_arc.lock() {
                    *s = OcrDownloadStatus::Downloading {
                        stage: stage.to_owned(),
                        downloaded_bytes: downloaded,
                        total_bytes: total,
                    };
                }
                let _ = ui_tx.send(UiEvent::UpdateStateChanged);
                trigger_ui_wakeup(ui_wakeup);
            }
        })
        .map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periodic_update_check_delay_policy_retries_startup_failure_then_runs_every_six_hours() {
        assert_eq!(UPDATE_CHECK_STARTUP_DELAY, Duration::from_secs(15));
        assert_eq!(
            next_periodic_update_delay(true, true),
            Duration::from_secs(180)
        );
        assert_eq!(
            next_periodic_update_delay(true, false),
            Duration::from_secs(6 * 60 * 60)
        );
        assert_eq!(
            next_periodic_update_delay(false, true),
            Duration::from_secs(6 * 60 * 60)
        );
        assert_eq!(
            next_periodic_update_delay(false, false),
            Duration::from_secs(6 * 60 * 60)
        );
    }

    #[test]
    fn update_status_helpers_reflect_actionable_release_states() {
        assert_eq!(UpdateStatus::Idle.release_info(), None);
        assert!(!UpdateStatus::Idle.has_actionable_update());
        assert!(!UpdateStatus::Checking.has_actionable_update());
        assert!(!UpdateStatus::UpToDate.has_actionable_update());
        assert!(!UpdateStatus::Error("net".into()).has_actionable_update());

        let sample = UpdateReleaseInfo {
            version: "0.8.0".into(),
            published_at: "2026-12-08".into(),
            release_url: "https://example.com/releases/v0.8.0".into(),
            notes: "notes".into(),
            download_url: "https://example.com/a.zip".into(),
            sha256_hex: "00".repeat(32),
            signature_hex: "11".repeat(64),
        };
        let avail = UpdateStatus::Available(sample);
        assert!(avail.has_actionable_update());
        assert_eq!(
            avail.release_info().map(|i| i.version.as_str()),
            Some("0.8.0")
        );
    }
}
