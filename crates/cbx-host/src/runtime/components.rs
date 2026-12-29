//! Cohesive runtime state components grouped out of the flat [`crate::runtime::AppRuntime`] field
//! list. Each component owns one responsibility so the runtime acts as a composition root and
//! narrow ports can expose just the capabilities a view needs.

use std::sync::atomic::AtomicU64;

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use cbx_config::DataDirSource;
use cbx_ipc::host::PasteHandoff;

use super::{PendingToastSlot, UiEvent, UiWakeupSlot};

/// Filesystem layout owned by a running [`crate::runtime::AppRuntime`]: active data root,
/// bootstrap root, provenance, database/CAS locations and staging directories.
#[derive(Debug, Clone)]
pub struct RuntimePaths {
    pub data_dir: PathBuf,
    pub bootstrap_dir: PathBuf,
    pub data_dir_source: DataDirSource,
    pub history_db_path: PathBuf,
    pub vault_db_path: PathBuf,
    pub blobs_dir: PathBuf,
    pub thumbs_dir: PathBuf,
    pub updates_dir: PathBuf,
}

impl RuntimePaths {
    /// Builds the runtime filesystem layout from resolved application paths.
    pub fn from_app_paths(paths: &cbx_config::AppPaths) -> Self {
        Self {
            data_dir: paths.data_dir.clone(),
            bootstrap_dir: paths.bootstrap_dir.clone(),
            data_dir_source: paths.source,
            history_db_path: paths.history_db_path.clone(),
            vault_db_path: paths.vault_db_path.clone(),
            blobs_dir: paths.blobs_dir.clone(),
            thumbs_dir: paths.data_dir.join("thumbs"),
            updates_dir: paths.updates_dir.clone(),
        }
    }
}

/// UI event bridge owned by [`crate::runtime::AppRuntime`]: the bounded UI event channel, the
/// pending toast slot, the wakeup callback slot and the deferred auto-paste request.
pub struct RuntimeUiBridge {
    pub ui_rx: Mutex<Receiver<UiEvent>>,
    pub ui_tx: Sender<UiEvent>,
    pub ui_wakeup: UiWakeupSlot,
    pub pending_toast: PendingToastSlot,
    pub(crate) auto_paste: Arc<AutoPasteState>,
    /// Input session the shell currently runs; a queued paste checks it before injecting.
    pub input_session: Arc<AtomicU64>,
}

#[derive(Debug, Default)]
pub(crate) struct AutoPasteState {
    pub transfer: Mutex<()>,
    pub current: Mutex<AutoPasteRequest>,
}

#[derive(Debug, Default)]
pub(crate) struct AutoPasteRequest {
    pub clipboard_sequence: Option<u64>,
    pub pending: Option<PendingAutoPaste>,
    pub watermark: u64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingAutoPaste {
    pub handoff: PasteHandoff,
    pub label: &'static str,
}
