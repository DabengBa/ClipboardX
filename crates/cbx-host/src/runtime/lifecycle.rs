//! Coordinates bounded service cancellation in the operating-system shutdown callback.

use std::sync::Arc;

use cbx_engine::CoreEngineActor;
use cbx_ocr::OcrPluginManager;
use cbx_platform::PlatformBundle;
use cbx_platform_shared::{ShutdownFlushHook, ShutdownHookGuard};

use crate::host::background_workers::LazyOcrWorker;
use crate::host::confidential_scrubber::ConfidentialClipboardScrubber;

use super::config_persister::ConfigPersister;
use super::lan_drop::LanDropRegistry;
use super::maintenance_worker::MaintenanceWorkerHandle;
use super::sync_worker::AutoSyncWorkerHandle;
use super::update_worker::{self, UpdateWork};

pub(super) struct ShutdownServices {
    pub platform: Arc<PlatformBundle>,
    pub config: ConfigPersister,
    pub engine: CoreEngineActor,
    pub lan_drop: LanDropRegistry,
    pub clipboard: ConfidentialClipboardScrubber,
    pub sync: Option<AutoSyncWorkerHandle>,
    pub maintenance: Option<MaintenanceWorkerHandle>,
    pub update_status: Arc<UpdateWork>,
    pub ocr_plugins: OcrPluginManager,
    pub ocr_worker: LazyOcrWorker,
}

impl ShutdownServices {
    pub(super) fn register(self) -> ShutdownHookGuard {
        let platform = Arc::clone(&self.platform);
        let flush: ShutdownFlushHook = Arc::new(move || {
            self.lan_drop.close();
            self.engine.close_webdav_sync();
            self.clipboard.begin_shutdown();
            update_worker::close_update_work(&self.update_status);
            self.ocr_plugins.cancel();
            if let Some(worker) = &self.sync {
                worker.close();
            }
            if let Some(worker) = &self.maintenance {
                worker.close();
            }
            self.engine.cancel_background_work();
            if let Err(err) = self.clipboard.shutdown(&self.platform) {
                tracing::warn!(error = %err, "confidential clipboard cleanup failed during OS shutdown");
            }
            if !self.ocr_worker.shutdown() {
                tracing::warn!("OCR worker shutdown was not confirmed during OS shutdown");
            }
            if let Err(err) = self.config.flush_now() {
                tracing::warn!(error = %err, "shutdown config flush failed");
            }
            self.engine.checkpoint_wal_truncate();
        });
        platform.desktop.register_shutdown_flush(flush)
    }
}
