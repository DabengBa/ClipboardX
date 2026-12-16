//! Shared desktop application runtime assembling the single-writer [`CoreEngineActor`],
//! wait-free [`RenderSnapshot`] read handle, OS capability bundle, global hotkeys, system tray,
//! OCR plugins, background self-updater, and dual-layer GPU image LRU caches.

pub(crate) mod background_workers;
pub(crate) mod confidential_scrubber;
pub mod config_persister;
pub(crate) mod external_editor;
pub(crate) mod paste_executor;
mod paste_queue_runtime;
mod services;
pub mod storage_worker;
mod updater_worker;

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use cbx_engine::{
    AppPaths, ConfigStore, CoreEngineActor, DEFAULT_HOT_INDEX_SOFT_CAP, DataDirSource,
    EngineCommand, EngineWakeup, RenderSnapshot, SnapshotReadHandle,
};
use cbx_model::{
    AppConfig, ClipItemId, ClipboardXError, ForegroundWindowToken, HotkeyEventKind,
    NativeTrayLabels, PlatformCapabilities, SettingsTab, SingleInstanceWakeup, TrayAction,
    UpdateReleaseInfo,
};
use cbx_ocr::OcrPluginManager;
use cbx_platform::{
    CaptureGate, ClipboardWatchSubscription, HotkeyCaptureSubscription,
    HotkeyRegistrationIssueCallback, HotkeySubscription, HotkeyTriggerStateMachine, PlatformBundle,
    SelfWriteSuppressor, TrayController, TriggerOutcome, cleanup_stale_temp_drag_pngs,
    is_reserved_system_hotkey, parse_hotkey,
};
use cbx_platform_shared::{ShutdownFlushHook, ShutdownHookGuard};
use cbx_shell_fsm::SequentialPasteQueue;
use cbx_updater::{StagedUpdate, prune_stale_updates_dir};

pub(crate) use crate::daemon::shared::{
    UiWakeupSlot, dir_size, ensure_runtime_dirs, trigger_ui_wakeup,
};
pub use crate::daemon::shared::{request_relaunch_on_exit, take_relaunch_on_exit};
use crate::daemon::worker_bridge::{WorkerIpcClient, WorkerPushEvent};
use crate::image_registry::{
    BoundedImageLruCache, CachedGpuImage, MAX_FULL_IMAGE_BYTES, MAX_FULL_IMAGE_CACHE,
    MAX_SHARED_IMAGE_BYTES, MAX_SHARED_IMAGE_CACHE,
};

pub(crate) use self::background_workers::prune_transient_disk_caches;
use self::background_workers::{
    ClipboardWatcherDeps, LazyOcrWorker, OcrWorkerDeps, WorkerOwnedHotkeySubscription,
    prune_paste_staging_dir, start_background_clipboard_watcher,
};
use self::confidential_scrubber::ConfidentialClipboardScrubber;
use self::config_persister::{
    ConfigPersister, PENDING_TOAST_TTL, push_toast_to_slot, take_fresh_toast_from_slot,
};
use self::paste_executor::PasteExecutor;
pub use self::services::{LoadedSyncCredentials, RuntimeEventSink};
pub use self::storage_worker::SyncCredentialsStore;
use self::storage_worker::spawn_isolated_engine_actor_with_cap;
use self::updater_worker::{
    PeriodicWebDavSyncDeps, spawn_background_maintenance, spawn_periodic_update_check,
    spawn_periodic_webdav_sync,
};
pub(crate) use self::updater_worker::{load_fresh_pending_update, save_or_clear_pending_update};

/// Events sent from background listeners, engine snapshots, or settings to the GPUI UI loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiEvent {
    HistoryUpdated,
    ConfigUpdated,
    UpdateStateChanged,
    ToastUpdated,
    ActivateExistingInstance,
    TogglePanelFromCli,
    ShutdownAndRelaunch,
    WorkerShowPanel,
    WorkerTogglePanel,
    WorkerTogglePanelReleased,
    WorkerToggleCompact,
    WorkerAdvancePasteQueue,
    WorkerQueueClipCaptured(ClipItemId),
    WorkerHotkeyIssueUpdated,
    WorkerOpenSettings(Option<SettingsTab>),
    WorkerHistoryReload,
    WorkerPausedChanged(bool),
    WorkerIgnoreNextCopyChanged(bool),
    WorkerVaultLocked,
    WorkerShutdown,
}

/// Identifies one of the four configurable global shortcut bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeySlot {
    Toggle,
    Compact,
    Pause,
    QueueAdvance,
}

/// Runtime state machine for zero-telemetry background and manual software updates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(UpdateReleaseInfo),
    Downloading(UpdateReleaseInfo),
    ReadyToRestart {
        info: UpdateReleaseInfo,
        staged: StagedUpdate,
    },
    AppliedPendingRelaunch(String),
    Error(String),
}

impl UpdateStatus {
    /// Returns the active release metadata across `Available`, `Downloading`, and `ReadyToRestart`.
    pub fn release_info(&self) -> Option<&UpdateReleaseInfo> {
        match self {
            Self::Available(info) | Self::Downloading(info) | Self::ReadyToRestart { info, .. } => {
                Some(info)
            }
            _ => None,
        }
    }

    /// Returns whether an actionable update should surface subtle indicators in the UI.
    pub fn has_actionable_update(&self) -> bool {
        matches!(
            self,
            Self::Available(_) | Self::Downloading(_) | Self::ReadyToRestart { .. }
        )
    }
}

/// Download and SHA-256 verification state machine for the optional RapidOCR ONNX plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum OcrDownloadStatus {
    #[default]
    Idle,
    Downloading {
        stage: String,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Error(String),
}

/// Breakdown of local encrypted storage disk usage in bytes.
#[derive(Debug, Clone, Copy, Default)]
pub struct StorageBreakdown {
    pub db_bytes: u64,
    pub blobs_bytes: u64,
    pub thumbs_bytes: u64,
}

impl StorageBreakdown {
    pub fn total_bytes(self) -> u64 {
        self.db_bytes
            .saturating_add(self.blobs_bytes)
            .saturating_add(self.thumbs_bytes)
    }
}

pub(crate) type PendingToastSlot = Arc<Mutex<Option<(String, Instant)>>>;

/// RAII scope guard incremented while an OS native modal file dialog is open so focus-blur
/// auto-hide or capsule collapse never dismisses the floating panel mid-dialog.
pub struct ModalDialogGuard {
    depth: Arc<AtomicUsize>,
}

impl ModalDialogGuard {
    fn acquire(depth: Arc<AtomicUsize>) -> Self {
        depth.fetch_add(1, Ordering::AcqRel);
        Self { depth }
    }
}

impl Drop for ModalDialogGuard {
    fn drop(&mut self) {
        let mut cur = self.depth.load(Ordering::Acquire);
        while let Err(next) = self.depth.compare_exchange_weak(
            cur,
            cur.saturating_sub(1),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            cur = next;
        }
    }
}

/// Shared application runtime coordinating [`CoreEngineActor`], wait-free [`RenderSnapshot`]
/// reads, cross-platform [`PlatformBundle`] services, and UI-thread GPU image caches.
pub struct AppRuntime {
    pub(super) data_dir: PathBuf,
    pub(super) bootstrap_dir: PathBuf,
    pub(super) data_dir_source: DataDirSource,
    history_db_path: PathBuf,
    vault_db_path: PathBuf,
    blobs_dir: PathBuf,
    thumbs_dir: PathBuf,
    updates_dir: PathBuf,
    config_persister: ConfigPersister,
    pub config: Arc<ArcSwap<AppConfig>>,
    pub(super) config_write_lock: Arc<Mutex<()>>,
    pub engine: CoreEngineActor,
    pub(super) sync_credentials: SyncCredentialsStore,
    snapshot: SnapshotReadHandle,
    pub ocr_plugins: OcrPluginManager,
    ocr_worker: LazyOcrWorker,
    ocr_in_flight: Arc<Mutex<HashSet<ClipItemId>>>,
    ocr_download_status: Arc<Mutex<OcrDownloadStatus>>,
    update_status: Arc<Mutex<UpdateStatus>>,
    update_banner_dismissed: AtomicBool,
    modal_dialog_depth: Arc<AtomicUsize>,
    pub(super) external_editor_depth: Arc<AtomicUsize>,
    sync_in_flight_depth: Arc<AtomicUsize>,
    pub platform: Arc<PlatformBundle>,
    pub cached_capabilities: PlatformCapabilities,
    async_portal_hotkey_init: bool,
    capture_gate: CaptureGate,
    pub suppressor: SelfWriteSuppressor,
    pub paused: Arc<AtomicBool>,
    hotkey_sub: Mutex<Option<Box<dyn HotkeySubscription>>>,
    last_hotkey_issue: Arc<Mutex<Option<String>>>,
    pub trigger_sm: Mutex<HotkeyTriggerStateMachine>,
    tray: Mutex<Option<Box<dyn TrayController>>>,
    pub last_foreground: Mutex<Option<ForegroundWindowToken>>,
    pub last_foreground_app: Mutex<Option<String>>,
    pub(crate) image_cache: RefCell<BoundedImageLruCache>,
    pub(crate) full_image_cache: RefCell<BoundedImageLruCache>,
    pub(crate) evicted_gpu_images: RefCell<Vec<CachedGpuImage>>,
    pub(crate) deferred_allocator_trim_needed: AtomicBool,
    pub(crate) display_scale_milli: AtomicU32,
    _watcher: Mutex<Option<Box<dyn ClipboardWatchSubscription>>>,
    _wakeup_guard: Option<Box<dyn Send>>,
    _shutdown_hook_guard: ShutdownHookGuard,
    pub(super) paste_executor: PasteExecutor,
    pub(super) confidential_scrubber: ConfidentialClipboardScrubber,
    ui_rx: Mutex<Receiver<UiEvent>>,
    pub(super) ui_tx: Sender<UiEvent>,
    pub(super) ui_wakeup: UiWakeupSlot,
    pub(super) pending_toast: PendingToastSlot,
    pub(super) pending_auto_paste: Mutex<Option<(Option<ForegroundWindowToken>, &'static str)>>,
    pub(super) paste_queue: Arc<Mutex<SequentialPasteQueue>>,
    pub(crate) worker_ipc: Option<Arc<WorkerIpcClient>>,
    pub(super) worker_ready_sent: AtomicBool,
    pub(super) hot_index_expanded: AtomicBool,
}

impl AppRuntime {
    /// Initializes directories, master keys, single-writer encrypted engine actor,
    /// OS tray, global hotkeys, and background clipboard capture.
    pub fn bootstrap(
        before_opening_data: impl FnOnce() -> Result<(), ClipboardXError>,
    ) -> Result<Rc<Self>, ClipboardXError> {
        let paths = AppPaths::resolve_default()?;
        Self::bootstrap_with_paths(paths, before_opening_data)
    }

    /// Initializes the full production runtime against pre-resolved [`AppPaths`].
    pub fn bootstrap_with_paths(
        paths: AppPaths,
        before_opening_data: impl FnOnce() -> Result<(), ClipboardXError>,
    ) -> Result<Rc<Self>, ClipboardXError> {
        Self::bootstrap_with_options(
            paths,
            false,
            true,
            true,
            DEFAULT_HOT_INDEX_SOFT_CAP,
            false,
            before_opening_data,
        )
    }

    /// Initializes a fast-boot ephemeral `--ui-worker` runtime connected to the parent thin daemon
    /// over anonymous stdio pipes, hydrating only the first 200 items before first paint.
    pub fn bootstrap_ui_worker(
        paths: AppPaths,
        isolated_local_secret: bool,
    ) -> Result<Rc<Self>, ClipboardXError> {
        Self::bootstrap_with_options(
            paths,
            isolated_local_secret,
            false,
            false,
            200,
            true,
            || Ok(()),
        )
    }

    /// Initializes an isolated encrypted runtime for native `--smoke-test` startup verification
    /// without touching the user's real data directory, OS keyring, autostart entries, or
    /// background clipboard/update watchers.
    pub fn bootstrap_smoke(paths: AppPaths) -> Result<Rc<Self>, ClipboardXError> {
        Self::bootstrap_with_options(
            paths,
            true,
            false,
            false,
            DEFAULT_HOT_INDEX_SOFT_CAP,
            false,
            || Ok(()),
        )
    }

    /// Initializes a deterministic, fully encrypted isolated runtime for headless GPUI UI tests.
    #[cfg(test)]
    pub fn new_for_headless_ui_test(root: PathBuf) -> Result<Rc<Self>, ClipboardXError> {
        Self::new_for_headless_ui_test_with_paths(AppPaths::from_root(root))
    }

    /// Initializes a deterministic headless UI test runtime with custom [`AppPaths`] provenance.
    #[cfg(test)]
    pub fn new_for_headless_ui_test_with_paths(
        paths: AppPaths,
    ) -> Result<Rc<Self>, ClipboardXError> {
        Self::bootstrap_with_options(
            paths,
            true,
            false,
            false,
            DEFAULT_HOT_INDEX_SOFT_CAP,
            false,
            || Ok(()),
        )
    }

    fn bootstrap_with_options(
        paths: AppPaths,
        isolated_local_secret: bool,
        start_background_workers: bool,
        sync_os_autostart: bool,
        initial_hot_soft_cap: usize,
        ephemeral_ui_worker: bool,
        before_opening_data: impl FnOnce() -> Result<(), ClipboardXError>,
    ) -> Result<Rc<Self>, ClipboardXError> {
        ensure_runtime_dirs(&paths)?;

        if start_background_workers {
            let _ = cleanup_stale_temp_drag_pngs(Duration::from_secs(300));
            let _ = prune_paste_staging_dir(&paths.data_dir);
            let _ = prune_stale_updates_dir(&paths.updates_dir, Duration::ZERO);
        }

        let config_store = ConfigStore::new(paths.config_path.clone());
        let mut config = config_store.load_or_default()?;
        config.normalize_legacy_fields();
        crate::i18n::set_locale(config.locale.code());

        let suppressor = SelfWriteSuppressor::new();
        let platform = Arc::new(PlatformBundle::detect_with_suppressor(suppressor.clone()));
        platform.sync_user_app_paste_rules(&paths.data_dir, &config.app_paste_rules);
        let caps = platform.capabilities();
        let async_portal_hotkey_init = start_background_workers && caps.portal_global_shortcuts;

        let (ui_tx, ui_rx) = mpsc::channel();
        let ui_wakeup: UiWakeupSlot = Arc::new(Mutex::new(None));

        let engine_tx = ui_tx.clone();
        let engine_wakeup_slot = Arc::clone(&ui_wakeup);
        let engine_wakeup: EngineWakeup = Arc::new(move |_rev| {
            let _ = engine_tx.send(UiEvent::HistoryUpdated);
            trigger_ui_wakeup(&engine_wakeup_slot);
        });

        let (engine, sync_credentials) = spawn_isolated_engine_actor_with_cap(
            &paths,
            config.clone(),
            &caps,
            isolated_local_secret,
            Some(initial_hot_soft_cap),
            Some(engine_wakeup),
            before_opening_data,
        )?;
        let last_hotkey_issue: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let worker_ipc = if ephemeral_ui_worker {
            let ipc_tx = ui_tx.clone();
            let ipc_wakeup = Arc::clone(&ui_wakeup);
            let ipc_hotkey_issue = Arc::clone(&last_hotkey_issue);
            let client = WorkerIpcClient::connect(Arc::new(move |ev| {
                let mapped = match ev {
                    WorkerPushEvent::ShowPanel => UiEvent::WorkerShowPanel,
                    WorkerPushEvent::TogglePanel => UiEvent::WorkerTogglePanel,
                    WorkerPushEvent::TogglePanelReleased => UiEvent::WorkerTogglePanelReleased,
                    WorkerPushEvent::ToggleCompact => UiEvent::WorkerToggleCompact,
                    WorkerPushEvent::AdvancePasteQueue => UiEvent::WorkerAdvancePasteQueue,
                    WorkerPushEvent::QueueClipCaptured(id) => {
                        UiEvent::WorkerQueueClipCaptured(ClipItemId(id))
                    }
                    WorkerPushEvent::HotkeyIssue(message) => {
                        if let Ok(mut slot) = ipc_hotkey_issue.lock() {
                            *slot = message;
                        }
                        UiEvent::WorkerHotkeyIssueUpdated
                    }
                    WorkerPushEvent::OpenSettings(tab) => UiEvent::WorkerOpenSettings(tab),
                    WorkerPushEvent::HistoryUpdated => UiEvent::WorkerHistoryReload,
                    WorkerPushEvent::PausedChanged(p) => UiEvent::WorkerPausedChanged(p),
                    WorkerPushEvent::IgnoreNextCopyChanged(a) => {
                        UiEvent::WorkerIgnoreNextCopyChanged(a)
                    }
                    WorkerPushEvent::VaultLocked => UiEvent::WorkerVaultLocked,
                    WorkerPushEvent::Shutdown | WorkerPushEvent::ParentDisconnected => {
                        UiEvent::WorkerShutdown
                    }
                };
                let _ = ipc_tx.send(mapped);
                trigger_ui_wakeup(&ipc_wakeup);
            }));
            let active_client = Arc::clone(&client);
            let expired_client = Arc::clone(&client);
            let _ = engine.set_vault_session_hooks(
                Arc::new(move || active_client.touch_vault_activity()),
                Arc::new(move || expired_client.lock_vault_session()),
            );
            if let Some((dek, remaining_ttl_ms)) = client.query_vault_dek() {
                let _ = engine.restore_vault_dek(dek, remaining_ttl_ms);
            }
            Some(client)
        } else {
            None
        };
        let snapshot = engine.snapshot_handle();
        if ephemeral_ui_worker {
            // Reclaim SQLite hydration page cache immediately after the initial 200-row snapshot
            // is published so the UI worker does not keep duplicate DB pages resident alongside
            // the thin daemon.
            let _ = engine.shrink_memory();
            platform.system.trim_allocator_caches();
        }

        let gate = CaptureGate::from_config(&config);
        let paused = Arc::new(AtomicBool::new(false));
        let shared_config = Arc::new(ArcSwap::from_pointee(config));
        let desktop_for_autostart = Arc::clone(&platform.desktop);
        let config_persister = ConfigPersister::spawn(
            config_store,
            Arc::clone(&shared_config),
            Arc::new(move |enabled| {
                if sync_os_autostart
                    && let Err(err) = desktop_for_autostart.sync_launch_at_startup(enabled)
                {
                    tracing::warn!(error = %err, "launch-at-startup synchronization failed");
                }
            }),
        );

        let shutdown_persister = config_persister.clone();
        let shutdown_engine = engine.clone();
        let shutdown_flush_hook: ShutdownFlushHook = Arc::new(move || {
            shutdown_persister.flush_now();
            if !ephemeral_ui_worker {
                shutdown_engine.checkpoint_wal_truncate();
            }
        });
        let shutdown_hook_guard = platform
            .desktop
            .register_shutdown_flush(shutdown_flush_hook);

        let plugins_dir = paths.plugins_dir.clone();
        let system_for_plugins = Arc::clone(&platform.system);
        let ocr_plugins = OcrPluginManager::new(plugins_dir.clone()).with_command_configurator(
            Arc::new(move |cmd| {
                system_for_plugins.configure_background_child_command(cmd);
            }),
        );
        let ocr_in_flight = Arc::new(Mutex::new(HashSet::new()));
        let writes_since_prune = Arc::new(AtomicUsize::new(0));
        let ocr_worker = LazyOcrWorker::new(OcrWorkerDeps {
            platform: Arc::clone(&platform),
            engine: engine.clone(),
            config: Arc::clone(&shared_config),
            plugins_dir: plugins_dir.clone(),
            ocr_in_flight: Arc::clone(&ocr_in_flight),
            ui_tx: ui_tx.clone(),
            ui_wakeup: Arc::clone(&ui_wakeup),
        });

        let paste_queue = Arc::new(Mutex::new(SequentialPasteQueue::new()));
        let watcher = if start_background_workers {
            start_background_clipboard_watcher(ClipboardWatcherDeps {
                platform: Arc::clone(&platform),
                gate: gate.clone(),
                engine: engine.clone(),
                config: Arc::clone(&shared_config),
                paused: Arc::clone(&paused),
                plugins_dir,
                ocr_worker: ocr_worker.clone(),
                ocr_in_flight: Arc::clone(&ocr_in_flight),
                writes_since_prune: Arc::clone(&writes_since_prune),
                paste_queue: Arc::clone(&paste_queue),
                on_queue_captured: None,
                ui_tx: ui_tx.clone(),
                ui_wakeup: Arc::clone(&ui_wakeup),
            })
        } else {
            None
        };

        let ocr_download_status = Arc::new(Mutex::new(OcrDownloadStatus::Idle));
        let initial_update_status = if ephemeral_ui_worker {
            let cfg_now = shared_config.load();
            load_fresh_pending_update(
                &paths.data_dir,
                env!("CARGO_PKG_VERSION"),
                cfg_now.ignored_update_version.as_deref(),
            )
            .map_or(UpdateStatus::Idle, UpdateStatus::Available)
        } else {
            UpdateStatus::Idle
        };
        let update_status = Arc::new(Mutex::new(initial_update_status));
        let sync_in_flight_depth = Arc::new(AtomicUsize::new(0));
        let updates_dir = paths.updates_dir.clone();
        let confidential_scrubber = ConfidentialClipboardScrubber::new();

        let wakeup_guard = if start_background_workers {
            let wakeup_ui_tx = ui_tx.clone();
            let wakeup_slot = Arc::clone(&ui_wakeup);
            let guard = platform.desktop.start_wakeup_listener(
                &paths.data_dir,
                Arc::new(move |signal| {
                    let ev = match signal {
                        SingleInstanceWakeup::Toggle => UiEvent::TogglePanelFromCli,
                        SingleInstanceWakeup::Wake => UiEvent::ActivateExistingInstance,
                    };
                    let _ = wakeup_ui_tx.send(ev);
                    trigger_ui_wakeup(&wakeup_slot);
                }),
            );
            let has_native_wakeup_listener = guard.is_some();

            spawn_periodic_update_check(
                Arc::clone(&platform),
                Arc::clone(&shared_config),
                Arc::clone(&update_status),
                ui_tx.clone(),
                Arc::clone(&ui_wakeup),
            );

            spawn_periodic_webdav_sync(PeriodicWebDavSyncDeps {
                platform: Arc::clone(&platform),
                engine: engine.clone(),
                config: Arc::clone(&shared_config),
                sync_credentials: sync_credentials.clone(),
                sync_in_flight_depth: Arc::clone(&sync_in_flight_depth),
                ui_tx: ui_tx.clone(),
                ui_wakeup: Arc::clone(&ui_wakeup),
            });

            spawn_background_maintenance(updater_worker::BackgroundMaintenanceDeps {
                platform: Arc::clone(&platform),
                engine: engine.clone(),
                config: Arc::clone(&shared_config),
                confidential_scrubber: confidential_scrubber.clone(),
                data_dir: paths.data_dir.clone(),
                has_native_wakeup_listener,
                writes_since_prune,
                ui_tx: ui_tx.clone(),
                ui_wakeup: Arc::clone(&ui_wakeup),
            });
            guard
        } else {
            None
        };

        let thumbs_dir = paths.data_dir.join("thumbs");
        Ok(Rc::new(Self {
            data_dir: paths.data_dir,
            bootstrap_dir: paths.bootstrap_dir,
            data_dir_source: paths.source,
            history_db_path: paths.history_db_path,
            vault_db_path: paths.vault_db_path,
            blobs_dir: paths.blobs_dir,
            thumbs_dir,
            updates_dir,
            config_persister,
            config: shared_config,
            config_write_lock: Arc::new(Mutex::new(())),
            engine,
            sync_credentials,
            snapshot,
            ocr_plugins,
            ocr_worker,
            ocr_in_flight,
            ocr_download_status,
            update_status,
            update_banner_dismissed: AtomicBool::new(false),
            modal_dialog_depth: Arc::new(AtomicUsize::new(0)),
            external_editor_depth: Arc::new(AtomicUsize::new(0)),
            sync_in_flight_depth,
            platform,
            cached_capabilities: caps,
            async_portal_hotkey_init,
            capture_gate: gate,
            suppressor,
            paused,
            hotkey_sub: Mutex::new(None),
            trigger_sm: Mutex::new(HotkeyTriggerStateMachine::new()),
            tray: Mutex::new(None),
            last_foreground: Mutex::new(None),
            last_foreground_app: Mutex::new(None),
            image_cache: RefCell::new(BoundedImageLruCache::new(
                MAX_SHARED_IMAGE_CACHE,
                MAX_SHARED_IMAGE_BYTES,
            )),
            full_image_cache: RefCell::new(BoundedImageLruCache::new(
                MAX_FULL_IMAGE_CACHE,
                MAX_FULL_IMAGE_BYTES,
            )),
            evicted_gpu_images: RefCell::new(Vec::new()),
            deferred_allocator_trim_needed: AtomicBool::new(false),
            display_scale_milli: AtomicU32::new(2000),
            _watcher: Mutex::new(watcher),
            _wakeup_guard: wakeup_guard,
            _shutdown_hook_guard: shutdown_hook_guard,
            paste_executor: PasteExecutor::new(),
            confidential_scrubber,
            ui_rx: Mutex::new(ui_rx),
            ui_tx,
            ui_wakeup,
            pending_toast: Arc::new(Mutex::new(None)),
            pending_auto_paste: Mutex::new(None),
            paste_queue,
            worker_ipc,
            worker_ready_sent: AtomicBool::new(false),
            hot_index_expanded: AtomicBool::new(!ephemeral_ui_worker),
            last_hotkey_issue,
        }))
    }

    /// Returns a wait-free [`SnapshotReadHandle`] for high-refresh UI views.
    pub fn snapshot_handle(&self) -> SnapshotReadHandle {
        self.snapshot.clone()
    }

    /// Loads the latest immutable [`RenderSnapshot`] (`ClipRowMeta`, `Group`, password-free
    /// `VaultRowMeta`) with zero SQLite locking.
    pub fn render_snapshot(&self) -> Arc<RenderSnapshot> {
        self.snapshot.load_full()
    }

    fn build_hotkey_issue_callback(&self) -> HotkeyRegistrationIssueCallback {
        let sink = Arc::clone(&self.last_hotkey_issue);
        let toast_slot = Arc::clone(&self.pending_toast);
        let ui_tx = self.ui_tx.clone();
        let wakeup = Arc::clone(&self.ui_wakeup);
        Arc::new(move |issue| {
            tracing::warn!(
                slot = ?issue.slot,
                shortcut = %issue.shortcut,
                reason = %issue.reason,
                "global hotkey registration reported issue"
            );
            if let Ok(mut guard) = sink.lock() {
                *guard = Some(format!("{}: {}", issue.shortcut, issue.reason));
            }
            if issue.slot == Some(HotkeyEventKind::TogglePanelPressed) {
                let msg = crate::t!(
                    "toast.toggle_hotkey_conflict",
                    shortcut = issue.shortcut.as_str()
                )
                .into_owned();
                push_toast_to_slot(&toast_slot, &ui_tx, &wakeup, msg);
            }
            let _ = ui_tx.send(UiEvent::ConfigUpdated);
            if let Ok(guard) = wakeup.lock()
                && let Some(cb) = guard.as_ref()
            {
                cb();
            }
        })
    }

    /// Returns the most recent asynchronous global hotkey registration diagnostic (e.g. Wayland
    /// Portal cancellation or secondary shortcut conflict), if any.
    pub fn last_hotkey_issue(&self) -> Option<String> {
        self.last_hotkey_issue
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn register_hotkeys_with_slot(
        &self,
        toggle: &str,
        compact: &str,
        pause: &str,
        queue: Option<&str>,
        required_slot: Option<HotkeyEventKind>,
    ) -> Result<Box<dyn HotkeySubscription>, cbx_model::PlatformError> {
        if let Ok(mut guard) = self.last_hotkey_issue.lock() {
            *guard = None;
        }
        self.platform.input.register_hotkeys_with_queue(
            toggle,
            compact,
            pause,
            queue,
            required_slot,
            self.build_hotkey_issue_callback(),
        )
    }

    /// Initializes the OS tray icon and global hotkeys **after** GPUI has started its native
    /// application loop (`Application::run`).
    ///
    /// On Wayland sessions backed by `xdg-desktop-portal` (`portal_global_shortcuts == true`),
    /// initial registration runs asynchronously on a background worker thread so interactive
    /// portal permission prompts never block cold-start window rendering.
    pub fn init_desktop_integrations(&self) {
        let cfg = self.snapshot_config();
        let sub: Option<Box<dyn HotkeySubscription>> = if self.async_portal_hotkey_init {
            if let Ok(mut guard) = self.last_hotkey_issue.lock() {
                *guard = None;
            }
            let input = Arc::clone(&self.platform.input);
            let toggle = cfg.toggle_hotkey.clone();
            let compact = cfg.compact_hotkey.clone();
            let pause = cfg.pause_hotkey.clone();
            let queue = cfg.queue_paste_hotkey.clone();
            let issue_cb = self.build_hotkey_issue_callback();
            let ui_tx = self.ui_tx.clone();
            let wakeup = Arc::clone(&self.ui_wakeup);
            let proxy = WorkerOwnedHotkeySubscription::spawn(
                move || {
                    input.register_hotkeys_with_queue(
                        &toggle,
                        &compact,
                        &pause,
                        Some(&queue),
                        None,
                        issue_cb,
                    )
                },
                move || {
                    let _ = ui_tx.send(UiEvent::ConfigUpdated);
                    trigger_ui_wakeup(&wakeup);
                },
            );
            Some(Box::new(proxy))
        } else {
            match self.register_hotkeys_with_slot(
                &cfg.toggle_hotkey,
                &cfg.compact_hotkey,
                &cfg.pause_hotkey,
                Some(&cfg.queue_paste_hotkey),
                None,
            ) {
                Ok(sub) => Some(sub),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "global hotkey registration partially unavailable"
                    );
                    None
                }
            }
        };
        if let Ok(mut guard) = self.hotkey_sub.lock() {
            *guard = sub;
        }

        if cfg.show_tray_icon {
            let _ = self.ensure_tray_created();
        } else {
            self.destroy_tray();
        }
    }

    /// Starts an interactive global hotkey capture session for Settings when supported by the OS.
    pub fn start_hotkey_capture(&self) -> Option<Box<dyn HotkeyCaptureSubscription>> {
        self.platform.input.start_hotkey_capture().ok().flatten()
    }

    /// Returns `true` when the system tray icon is currently registered and active.
    pub fn has_tray(&self) -> bool {
        self.tray.lock().is_ok_and(|g| g.is_some())
    }

    /// Builds a localized snapshot of OS-native tray menu labels matching current pause,
    /// one-shot privacy bypass, and active UI locale state.
    pub fn current_tray_labels(&self) -> NativeTrayLabels {
        let pause_toggle = if self.is_paused() {
            crate::t!("tray.resume").into_owned()
        } else {
            crate::t!("tray.pause_manual").into_owned()
        };
        let ignore_next_copy = if self.is_ignore_next_copy_armed() {
            crate::t!("tray.ignore_next_copy_armed").into_owned()
        } else {
            crate::t!("tray.ignore_next_copy").into_owned()
        };
        NativeTrayLabels {
            show_hide: crate::t!("tray.show_hide").into_owned(),
            pause_toggle,
            ignore_next_copy,
            settings: crate::t!("tray.settings").into_owned(),
            quit: crate::t!("tray.quit").into_owned(),
        }
    }

    /// Synchronizes live OS-native tray menu labels in place when the tray is active.
    pub fn sync_tray_labels(&self) {
        let labels = self.current_tray_labels();
        if let Ok(guard) = self.tray.lock()
            && let Some(tray) = guard.as_ref()
        {
            tray.sync_labels(&labels);
        }
    }

    /// Attempts to create and attach the OS tray icon if not already present.
    pub fn ensure_tray_created(&self) -> bool {
        if self.has_tray() {
            return true;
        }
        let labels = self.current_tray_labels();
        match self.platform.desktop.create_tray(&labels) {
            Ok(svc) => {
                if let Ok(mut guard) = self.tray.lock() {
                    *guard = Some(svc);
                }
                true
            }
            Err(err) => {
                tracing::warn!(error = %err, "system tray initialization failed");
                false
            }
        }
    }

    /// Explicitly removes and drops the OS tray icon when `show_tray_icon` is disabled or on exit.
    pub fn destroy_tray(&self) {
        if let Ok(mut guard) = self.tray.lock() {
            *guard = None;
        }
    }

    /// Blocks until any queued serial `config.toml` write has finished persisting to disk.
    pub fn flush_pending_config(&self) {
        self.config_persister.flush();
    }

    /// Flushes pending config writes, checkpoints and truncates SQLite WAL files via the
    /// single-writer actor, and drops global OS hotkey and tray registrations before process exit.
    pub fn shutdown_gracefully(&self) {
        self.config_persister.flush_now();
        if let Some(ipc) = self.worker_ipc.as_ref() {
            let _ = ipc.sync_barrier();
        } else {
            self.engine.checkpoint_wal_truncate();
        }
        if let Ok(mut guard) = self.hotkey_sub.lock() {
            *guard = None;
        }
        self.destroy_tray();
    }

    /// Enqueues a transient user-facing Toast notification and wakes the UI loop immediately.
    pub fn push_toast(&self, message: impl Into<String>) {
        push_toast_to_slot(
            &self.pending_toast,
            &self.ui_tx,
            &self.ui_wakeup,
            message.into(),
        );
    }

    /// Takes the latest queued Toast message if it has not expired past [`PENDING_TOAST_TTL`].
    pub fn take_pending_toast(&self) -> Option<String> {
        take_fresh_toast_from_slot(&self.pending_toast, Instant::now(), PENDING_TOAST_TTL)
    }

    /// Installs a thread-safe wakeup callback invoked whenever background threads enqueue a `UiEvent`.
    pub fn set_ui_wakeup(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut slot) = self.ui_wakeup.lock() {
            *slot = Some(cb);
        }
    }

    pub fn notify_ui(&self, ev: UiEvent) {
        let _ = self.ui_tx.send(ev);
        trigger_ui_wakeup(&self.ui_wakeup);
    }

    /// Asks the single-writer engine actor to shrink non-essential hot-index and SQLite heap
    /// caches, then purges the engine thread's own allocator caches (`mi_collect` / Apple zones).
    pub fn reclaim_storage_memory(&self) {
        let system = Arc::clone(&self.platform.system);
        let _ = self.engine.send(EngineCommand::Task(Box::new(move |e| {
            e.shrink_memory();
            system.trim_allocator_caches();
        })));
    }

    pub fn drain_ui_events(&self) -> Vec<UiEvent> {
        let mut events = Vec::new();
        if let Ok(rx) = self.ui_rx.lock() {
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
        }
        events
    }

    pub fn poll_tray_action(&self) -> Option<TrayAction> {
        let guard = self.tray.lock().ok()?;
        guard.as_ref()?.poll_action()
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Arms a one-shot privacy bypass that skips the next external clipboard copy.
    pub fn ignore_next_copy(&self) {
        self.capture_gate.ignore_next_once();
        if let Some(ipc) = self.worker_ipc.as_ref() {
            ipc.arm_ignore_next_copy();
        }
        self.sync_tray_labels();
    }

    /// Returns `true` while the one-shot "ignore next copy" privacy bypass is armed.
    pub fn is_ignore_next_copy_armed(&self) -> bool {
        self.capture_gate.is_ignore_next_once_armed()
    }

    pub fn toggle_pause(&self) -> bool {
        let next = !self.paused.load(Ordering::Acquire);
        self.sync_remote_paused_state(next);
        if let Some(ipc) = self.worker_ipc.as_ref() {
            ipc.set_paused(next);
        }
        next
    }

    /// Lock-free wait-free atomic load of the latest [`AppConfig`] snapshot (`O(1)`, zero deep clone).
    pub fn snapshot_config(&self) -> Arc<AppConfig> {
        self.config.load_full()
    }

    fn mutate_config_locked<R>(
        &self,
        mutator: impl FnOnce(&mut AppConfig) -> R,
    ) -> (Arc<AppConfig>, R) {
        let _write_guard = self.config_write_lock.lock();
        let mut next = (**self.config.load()).clone();
        let outcome = mutator(&mut next);
        let next_arc = Arc::new(next);
        self.config.store(Arc::clone(&next_arc));
        (next_arc, outcome)
    }

    /// Mutates persistent settings atomically, updates runtime locale/autostart/engine config,
    /// schedules a serial `config.toml` save off the UI thread, and notifies open UI windows.
    pub fn update_config(&self, mutator: impl FnOnce(&mut AppConfig)) -> AppConfig {
        let (snapshot_arc, (prev_locale, prev_startup)) = self.mutate_config_locked(|cfg| {
            let prev = (cfg.locale, cfg.launch_at_startup);
            mutator(cfg);
            prev
        });
        let snapshot = (*snapshot_arc).clone();

        if snapshot.locale != prev_locale {
            crate::i18n::set_locale(snapshot.locale.code());
            self.sync_tray_labels();
        }
        self.capture_gate.update_from_config(&snapshot);
        self.platform
            .sync_user_app_paste_rules(&self.data_dir, &snapshot.app_paste_rules);
        let _ = self.engine.update_config(snapshot.clone());
        self.notify_ui(UiEvent::ConfigUpdated);

        let sync_startup =
            (snapshot.launch_at_startup != prev_startup).then_some(snapshot.launch_at_startup);
        self.save_config_and_sync_daemon(sync_startup);
        snapshot
    }

    fn save_config_and_sync_daemon(&self, sync_startup: Option<bool>) {
        self.config_persister.schedule_save(sync_startup);
        if let Some(ipc) = self.worker_ipc.as_ref() {
            self.config_persister.flush_now();
            ipc.reload_config();
        }
    }

    /// Updates user-defined per-application paste rules, persists `config.toml`, and refreshes
    /// the live [`cbx_platform::QuirkEngine`] immediately.
    pub fn mutate_app_paste_rules(&self, mutator: impl FnOnce(&mut Vec<cbx_model::AppPasteRule>)) {
        self.update_config(|cfg| mutator(&mut cfg.app_paste_rules));
    }

    pub fn set_compact_mode(&self, compact: bool) {
        if self.config.load().is_compact_mode == compact {
            return;
        }
        let (next_arc, should_save) = self.mutate_config_locked(|cfg| {
            cfg.is_compact_mode = compact;
            cfg.remember_compact_mode
        });
        let _ = self.engine.update_config((*next_arc).clone());
        if should_save {
            self.save_config_and_sync_daemon(None);
        }
    }

    /// Silently persists the last manually dragged panel origin without broadcasting `ConfigUpdated`.
    pub fn persist_window_origin(&self, origin: (i32, i32)) {
        if self.config.load().remembered_window_origin == Some(origin) {
            return;
        }
        let _ = self.mutate_config_locked(|cfg| {
            cfg.remembered_window_origin = Some(origin);
        });
        self.save_config_and_sync_daemon(None);
    }

    /// Silently persists the user's custom logical panel height without broadcasting `ConfigUpdated`.
    pub fn persist_window_height(&self, height: Option<f32>) {
        let normalized = height
            .filter(|h| h.is_finite())
            .map(AppConfig::clamp_window_height);
        let unchanged = match (self.config.load().remembered_window_height, normalized) {
            (None, None) => true,
            (Some(a), Some(b)) => (a - b).abs() < 0.5,
            _ => false,
        };
        if unchanged {
            return;
        }
        let _ = self.mutate_config_locked(|cfg| {
            cfg.remembered_window_height = normalized;
        });
        self.save_config_and_sync_daemon(None);
    }

    /// Silently persists the user's custom logical panel width for slim or dual mode independently.
    pub fn persist_window_width(&self, is_slim: bool, width: Option<f32>) {
        let normalized = width.filter(|w| w.is_finite()).map(|w| {
            if is_slim {
                AppConfig::clamp_slim_width(w)
            } else {
                AppConfig::clamp_dual_width(w)
            }
        });
        let current = self.config.load();
        let existing = if is_slim {
            current.remembered_slim_width
        } else {
            current.remembered_dual_width
        };
        let unchanged = match (existing, normalized) {
            (None, None) => true,
            (Some(a), Some(b)) => (a - b).abs() < 0.5,
            _ => false,
        };
        if unchanged {
            return;
        }
        let _ = self.mutate_config_locked(|cfg| {
            if is_slim {
                cfg.remembered_slim_width = normalized;
            } else {
                cfg.remembered_dual_width = normalized;
            }
        });
        self.save_config_and_sync_daemon(None);
    }

    /// Silently persists the user's preferred hover preview card height without broadcasting `ConfigUpdated`.
    pub fn persist_hover_preview_height(&self, height: Option<f32>) {
        let normalized = height
            .filter(|h| h.is_finite())
            .map(AppConfig::clamp_hover_preview_height);
        let unchanged = match (self.config.load().hover_preview_height, normalized) {
            (None, None) => true,
            (Some(a), Some(b)) => (a - b).abs() < 0.5,
            _ => false,
        };
        if unchanged {
            return;
        }
        let _ = self.mutate_config_locked(|cfg| {
            cfg.hover_preview_height = normalized;
        });
        self.save_config_and_sync_daemon(None);
    }

    /// Acquires a RAII guard indicating an OS modal dialog (open/save file picker) is active.
    pub fn enter_modal_dialog(&self) -> ModalDialogGuard {
        ModalDialogGuard::acquire(Arc::clone(&self.modal_dialog_depth))
    }

    /// Returns `true` while any OS modal file dialog initiated by the panel is currently open.
    pub fn has_active_modal_dialog(&self) -> bool {
        self.modal_dialog_depth.load(Ordering::Acquire) > 0
    }

    /// Acquires a RAII guard indicating a WebDAV/LAN sync transfer is in progress.
    pub fn enter_sync_operation(&self) -> ModalDialogGuard {
        ModalDialogGuard::acquire(Arc::clone(&self.sync_in_flight_depth))
    }

    /// Returns `true` while any manual sync operation is running in this process.
    pub fn has_in_flight_sync(&self) -> bool {
        self.sync_in_flight_depth.load(Ordering::Acquire) > 0
    }

    /// Returns `true` while any background OCR task is active in this process.
    pub fn has_in_flight_ocr(&self) -> bool {
        self.ocr_in_flight.lock().is_ok_and(|set| !set.is_empty())
    }

    /// Returns `true` while a verified staged update is awaiting user restart confirmation.
    pub fn has_ready_update(&self) -> bool {
        matches!(self.update_status(), UpdateStatus::ReadyToRestart { .. })
    }

    pub fn remember_foreground_window(&self) {
        if self.platform.window_focus.is_own_process_foreground() {
            return;
        }
        let token = self.platform.window_focus.capture_foreground_window();
        let prev_token = if let Ok(mut guard) = self.last_foreground.lock() {
            let prev = *guard;
            if token.is_some() {
                *guard = token;
            }
            prev
        } else {
            None
        };
        let has_cached_app = self
            .last_foreground_app
            .lock()
            .is_ok_and(|guard| guard.is_some());
        if !should_refresh_foreground_app_metadata(prev_token, token, has_cached_app) {
            return;
        }
        let app_info = self.platform.window_focus.query_active_window_info();
        if let Some(app_name) = app_info.app_name.filter(|name| !name.trim().is_empty()) {
            if let Ok(mut guard) = self.last_foreground_app.lock() {
                *guard = Some(app_name.clone());
            }
            let _ = self.engine.set_active_app(Some(app_name));
        }
    }

    /// Returns the last captured external foreground application name for contextual Frecency.
    pub fn last_foreground_app_name(&self) -> Option<String> {
        self.last_foreground_app
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Returns the last captured external OS foreground window token.
    pub fn current_foreground_target(&self) -> Option<ForegroundWindowToken> {
        self.last_foreground.lock().ok().and_then(|guard| *guard)
    }

    /// Consumes and translates global hotkey state transitions cleanly, reconciling
    /// `trigger_sm.visible` against the true window visibility before evaluating toggle presses.
    pub fn handle_hotkey_tick(
        &self,
        panel_actually_visible: bool,
    ) -> (Option<HotkeyEventKind>, TriggerOutcome) {
        let cfg = self.snapshot_config();
        let ev = self
            .hotkey_sub
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().and_then(|sub| sub.poll_event()));

        let toggle_outcome = match ev {
            Some(HotkeyEventKind::TogglePanelPressed) => self
                .trigger_sm
                .lock()
                .map(|mut sm| {
                    sync_trigger_visibility(&mut sm, panel_actually_visible);
                    sm.on_hotkey_pressed(cfg.hotkey_trigger_mode, Instant::now())
                })
                .unwrap_or(TriggerOutcome::None),
            Some(HotkeyEventKind::TogglePanelReleased) => self
                .trigger_sm
                .lock()
                .map(|mut sm| {
                    sm.on_modifier_tick(
                        cfg.hotkey_trigger_mode,
                        false,
                        cfg.hold_threshold_ms,
                        Instant::now(),
                    )
                })
                .unwrap_or(TriggerOutcome::None),
            _ => TriggerOutcome::None,
        };

        (ev, toggle_outcome)
    }

    /// Returns `true` when at least one `Win+*` hotkey is currently overridden via Windows
    /// low-level keyboard hook instead of `RegisterHotKey`.
    pub fn is_hotkey_hook_active(&self) -> bool {
        self.hotkey_sub
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|s| s.is_system_hook_active()))
            .unwrap_or(false)
    }

    /// Dynamically validates, re-registers, and persists a modified global hotkey binding,
    /// rolling back to the previous OS registration if the target shortcut is already claimed.
    pub fn update_hotkey(&self, slot: HotkeySlot, new_spec: String) -> Result<(), String> {
        parse_hotkey(&new_spec).map_err(|err| err.to_string())?;
        if is_reserved_system_hotkey(&new_spec) {
            return Err(format!(
                "reserved system security shortcut '{new_spec}' cannot be overridden"
            ));
        }
        let prev = self.snapshot_config();
        let (next_toggle, next_compact, next_pause, next_queue) = match slot {
            HotkeySlot::Toggle => (
                new_spec,
                prev.compact_hotkey.clone(),
                prev.pause_hotkey.clone(),
                prev.queue_paste_hotkey.clone(),
            ),
            HotkeySlot::Compact => (
                prev.toggle_hotkey.clone(),
                new_spec,
                prev.pause_hotkey.clone(),
                prev.queue_paste_hotkey.clone(),
            ),
            HotkeySlot::Pause => (
                prev.toggle_hotkey.clone(),
                prev.compact_hotkey.clone(),
                new_spec,
                prev.queue_paste_hotkey.clone(),
            ),
            HotkeySlot::QueueAdvance => (
                prev.toggle_hotkey.clone(),
                prev.compact_hotkey.clone(),
                prev.pause_hotkey.clone(),
                new_spec,
            ),
        };

        if self.worker_ipc.is_none() {
            let mut guard = self
                .hotkey_sub
                .lock()
                .map_err(|_| "hotkey mutex poisoned".to_owned())?;
            let required_event = match slot {
                HotkeySlot::Toggle => HotkeyEventKind::TogglePanelPressed,
                HotkeySlot::Compact => HotkeyEventKind::ToggleCompactPressed,
                HotkeySlot::Pause => HotkeyEventKind::TogglePausePressed,
                HotkeySlot::QueueAdvance => HotkeyEventKind::AdvancePasteQueuePressed,
            };
            *guard = None;
            match self.register_hotkeys_with_slot(
                &next_toggle,
                &next_compact,
                &next_pause,
                Some(&next_queue),
                Some(required_event),
            ) {
                Ok(sub) => {
                    *guard = Some(sub);
                }
                Err(err) => {
                    *guard = self
                        .register_hotkeys_with_slot(
                            &prev.toggle_hotkey,
                            &prev.compact_hotkey,
                            &prev.pause_hotkey,
                            Some(&prev.queue_paste_hotkey),
                            None,
                        )
                        .ok();
                    return Err(err.to_string());
                }
            }
        }

        self.update_config(|c| {
            c.toggle_hotkey = next_toggle;
            c.compact_hotkey = next_compact;
            c.pause_hotkey = next_pause;
            c.queue_paste_hotkey = next_queue;
        });
        Ok(())
    }

    /// Resets all four global hotkeys back to platform defaults and re-registers them.
    pub fn reset_default_hotkeys(&self) -> Result<(), String> {
        let defaults = AppConfig::default_for_capabilities(&self.capabilities());
        let prev = self.snapshot_config();
        if self.worker_ipc.is_none() {
            let mut guard = self
                .hotkey_sub
                .lock()
                .map_err(|_| "hotkey mutex poisoned".to_owned())?;
            *guard = None;
            match self.register_hotkeys_with_slot(
                &defaults.toggle_hotkey,
                &defaults.compact_hotkey,
                &defaults.pause_hotkey,
                Some(&defaults.queue_paste_hotkey),
                None,
            ) {
                Ok(sub) => *guard = Some(sub),
                Err(err) => {
                    *guard = self
                        .register_hotkeys_with_slot(
                            &prev.toggle_hotkey,
                            &prev.compact_hotkey,
                            &prev.pause_hotkey,
                            Some(&prev.queue_paste_hotkey),
                            None,
                        )
                        .ok();
                    return Err(err.to_string());
                }
            }
        }
        self.update_config(|c| {
            c.toggle_hotkey = defaults.toggle_hotkey;
            c.compact_hotkey = defaults.compact_hotkey;
            c.pause_hotkey = defaults.pause_hotkey;
            c.queue_paste_hotkey = defaults.queue_paste_hotkey;
        });
        Ok(())
    }
}

/// Reconciles `HotkeyTriggerStateMachine::visible` against actual window visibility.
pub fn sync_trigger_visibility(sm: &mut HotkeyTriggerStateMachine, panel_actually_visible: bool) {
    if sm.is_visible() != panel_actually_visible {
        if panel_actually_visible {
            sm.mark_shown();
        } else {
            sm.mark_hidden();
        }
    }
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Decides whether `remember_foreground_window` must query active-window metadata IPC
/// (`AXUIElement` / Win32 / X11) and notify the engine actor, skipping redundant cross-process
/// queries when the active external foreground token has not changed.
pub(crate) fn should_refresh_foreground_app_metadata(
    prev_token: Option<ForegroundWindowToken>,
    next_token: Option<ForegroundWindowToken>,
    has_cached_app: bool,
) -> bool {
    match next_token {
        Some(next) => prev_token != Some(next) || !has_cached_app,
        None => !has_cached_app,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbx_model::HotkeyTriggerMode;

    #[test]
    fn hotkey_trigger_syncs_after_external_focus_blur_hide() {
        let mut sm = HotkeyTriggerStateMachine::new();
        let t0 = Instant::now();
        assert_eq!(
            sm.on_hotkey_pressed(HotkeyTriggerMode::Toggle, t0),
            TriggerOutcome::Show
        );
        assert!(sm.is_visible());
        sync_trigger_visibility(&mut sm, false);
        assert!(!sm.is_visible());
        assert_eq!(
            sm.on_hotkey_pressed(HotkeyTriggerMode::Toggle, t0),
            TriggerOutcome::Show
        );
    }

    #[test]
    fn paste_plain_mode_resolves_default_toggle_xor_shift_override() {
        assert!(!AppRuntime::resolve_paste_plain_mode(false, false));
        assert!(AppRuntime::resolve_paste_plain_mode(false, true));
        assert!(AppRuntime::resolve_paste_plain_mode(true, false));
        assert!(!AppRuntime::resolve_paste_plain_mode(true, true));
    }

    #[test]
    fn modal_dialog_guard_tracks_nested_native_pickers_with_raii_cleanup() {
        let depth = Arc::new(AtomicUsize::new(0));
        assert_eq!(depth.load(Ordering::Acquire), 0);
        {
            let _g1 = ModalDialogGuard::acquire(Arc::clone(&depth));
            assert_eq!(depth.load(Ordering::Acquire), 1);
            {
                let _g2 = ModalDialogGuard::acquire(Arc::clone(&depth));
                assert_eq!(depth.load(Ordering::Acquire), 2);
            }
            assert_eq!(depth.load(Ordering::Acquire), 1);
        }
        assert_eq!(depth.load(Ordering::Acquire), 0);
    }

    #[test]
    fn isolated_headless_runtime_bootstraps_and_publishes_empty_snapshot() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_app_runtime_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let rt = AppRuntime::new_for_headless_ui_test(dir.clone());
        assert!(rt.is_ok());
        if let Ok(rt) = rt {
            let snap = rt.render_snapshot();
            assert_eq!(snap.total_clip_count, 0);
            assert!(snap.clips.is_empty());
            assert!(snap.vault_rows.is_empty());
            rt.engine.shutdown();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counterexample_and_property_foreground_metadata_refresh_invariants() {
        let browser = Some(ForegroundWindowToken(101));
        let editor = Some(ForegroundWindowToken(202));
        assert!(should_refresh_foreground_app_metadata(None, browser, false));
        assert!(!should_refresh_foreground_app_metadata(
            browser, browser, true
        ));
        assert!(should_refresh_foreground_app_metadata(
            browser, editor, true
        ));

        let tokens = [
            None,
            Some(ForegroundWindowToken(1)),
            Some(ForegroundWindowToken(2)),
            Some(ForegroundWindowToken(isize::MAX)),
        ];
        for prev in tokens {
            for next in tokens {
                for has_cached_app in [false, true] {
                    let expected = match next {
                        Some(n) => prev != Some(n) || !has_cached_app,
                        None => !has_cached_app,
                    };
                    assert_eq!(
                        should_refresh_foreground_app_metadata(prev, next, has_cached_app),
                        expected
                    );
                }
            }
        }
    }
}
