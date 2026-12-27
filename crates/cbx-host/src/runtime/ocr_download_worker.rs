//! Asynchronous one-click RapidOCR plugin download, verification, and activation worker.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;
use cbx_domain::AppConfig;
use cbx_domain::InstalledOcrPlugin;
use cbx_engine::CoreEngineActor;
use cbx_ocr::{OcrPluginManager, OcrRuntimeRegistry};

use super::maintenance_worker::{MaintenanceSignal, MaintenanceWorkerHandle};
use crate::host::background_workers::LazyOcrWorker;

use super::config_persister::ConfigPersister;
use super::worker_supervisor::{spawn_named_worker, spawn_tracked_task_with};
use cbx_ipc::host::OcrDownloadStatus;

use super::{UiEvent, UiWakeupSlot, trigger_ui_wakeup};

pub(super) struct RapidOcrDownloadDeps {
    pub(super) manager: OcrPluginManager,
    pub(super) ocr_registry: Arc<OcrRuntimeRegistry>,
    pub(super) ocr_worker: LazyOcrWorker,
    pub(super) status_arc: Arc<Mutex<OcrDownloadStatus>>,
    pub(super) config_arc: Arc<ArcSwap<AppConfig>>,
    pub(super) config_write_lock: Arc<Mutex<()>>,
    pub(super) engine: CoreEngineActor,
    pub(super) config_persister: ConfigPersister,
    pub(super) maintenance_worker: Option<MaintenanceWorkerHandle>,
    pub(super) ui_tx: Sender<UiEvent>,
    pub(super) ui_wakeup: UiWakeupSlot,
}

pub(super) fn spawn_rapidocr_download(deps: RapidOcrDownloadDeps) {
    spawn_rapidocr_download_with(deps, |task| {
        spawn_named_worker("clipboardx-rapidocr-download", task)
    });
}

fn spawn_rapidocr_download_with<F>(deps: RapidOcrDownloadDeps, spawn_worker: F)
where
    F: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
{
    let RapidOcrDownloadDeps {
        manager,
        ocr_registry,
        ocr_worker,
        status_arc,
        config_arc,
        config_write_lock,
        engine,
        config_persister,
        maintenance_worker,
        ui_tx,
        ui_wakeup,
    } = deps;
    let status_on_err = Arc::clone(&status_arc);
    let ui_tx_on_err = ui_tx.clone();
    let ui_wakeup_on_err = Arc::clone(&ui_wakeup);
    let _ = spawn_tracked_task_with(
        "clipboardx-rapidocr-download",
        move || {
            ocr_registry.invalidate();
            ocr_worker.release_warm_worker();
            let result =
                download_rapidocr_manifest_and_install(&manager, &status_arc, &ui_tx, &ui_wakeup);
            if manager.is_cancelled() {
                if let Ok(mut status) = status_arc.lock() {
                    *status = OcrDownloadStatus::Idle;
                }
                return;
            }
            match result {
                Ok(installed) => {
                    let plugin_id = installed.manifest.id;
                    {
                        let _guard = config_write_lock.lock();
                        let mut next = (**config_arc.load()).clone();
                        next.local.active_ocr_plugin = Some(plugin_id.clone());
                        config_arc.store(Arc::new(next));
                    }
                    let updated = Arc::clone(&config_arc);
                    if let Err(err) = engine.refresh_config(move || (**updated.load()).clone()) {
                        tracing::warn!(error = %err, "failed to enqueue OCR configuration update");
                    }
                    ocr_registry.refresh(Some(&plugin_id));
                    config_persister.schedule_save(None);
                    if let Some(ref worker) = maintenance_worker {
                        let _ = worker.send(MaintenanceSignal::ConfigChanged);
                    }
                    if let Ok(mut s) = status_arc.lock() {
                        *s = OcrDownloadStatus::Idle;
                    }
                    let _ = ui_tx.send(UiEvent::ConfigUpdated);
                    trigger_ui_wakeup(&ui_wakeup);
                }
                Err(err) => {
                    let current_plugin = config_arc.load().local.active_ocr_plugin.clone();
                    ocr_registry.refresh(current_plugin.as_deref());
                    if let Ok(mut s) = status_arc.lock() {
                        *s = OcrDownloadStatus::Error(err);
                    }
                    let _ = ui_tx.send(UiEvent::UpdateStateChanged);
                    trigger_ui_wakeup(&ui_wakeup);
                }
            }
        },
        spawn_worker,
        move |err| {
            if let Ok(mut s) = status_on_err.lock() {
                *s =
                    OcrDownloadStatus::Error(format!("failed to start OCR download worker: {err}"));
            }
            let _ = ui_tx_on_err.send(UiEvent::UpdateStateChanged);
            trigger_ui_wakeup(&ui_wakeup_on_err);
        },
    );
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
    use crate::runtime::AppRuntime;
    use crate::test_support::{IsolatedTestDir, acquire_headless_ui_test_lock};

    #[test]
    fn counterexample_rapidocr_download_spawn_failure_exits_downloading_state() {
        let _guard = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("ocr_dl_spawn_fail");
        let Ok(rt) = AppRuntime::new_for_headless_ui_test(dir.path()) else {
            return;
        };

        if let Ok(mut s) = rt.ocr_download_status.lock() {
            *s = OcrDownloadStatus::Downloading {
                stage: "connecting".to_owned(),
                downloaded_bytes: 0,
                total_bytes: None,
            };
        }
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        spawn_rapidocr_download_with(
            RapidOcrDownloadDeps {
                manager: rt.ocr_plugins.clone(),
                ocr_registry: Arc::clone(&rt.ocr_registry),
                ocr_worker: rt.ocr_worker.clone(),
                status_arc: Arc::clone(&rt.ocr_download_status),
                config_arc: Arc::clone(&rt.config),
                config_write_lock: Arc::clone(&rt.config_write_lock),
                engine: rt.engine.clone(),
                config_persister: rt.config_persister.clone(),
                maintenance_worker: rt.maintenance_worker.clone(),
                ui_tx,
                ui_wakeup: Arc::clone(&rt.ui.ui_wakeup),
            },
            |_task| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "EAGAIN",
                ))
            },
        );

        let status = rt.ocr_download_status();
        assert!(
            matches!(status, OcrDownloadStatus::Error(ref msg) if msg.contains("EAGAIN")),
            "spawn failure must transition Downloading -> Error, got: {status:?}"
        );
        assert!(
            matches!(ui_rx.try_recv(), Ok(UiEvent::UpdateStateChanged)),
            "spawn failure must notify UI to refresh error state"
        );

        rt.shutdown_gracefully();
        rt.engine.shutdown();
    }
}
