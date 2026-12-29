//! Shared desktop application runtime assembling the single-writer [`CoreEngineActor`],
//! wait-free [`RenderSnapshot`] read handle, OS capability bundle, global hotkeys, system tray,
//! OCR plugins, background self-updater, and dual-layer GPU image LRU caches.

mod clipboard_dispatch;
mod components;
mod config_methods;
pub mod config_persister;
pub mod external_editor;
mod host_ports;
mod host_ports_shell;
mod lan_drop;
mod lifecycle;
mod maintenance_worker;
mod ocr_download_worker;
mod ocr_methods;
pub mod paste_executor;
mod paste_handoff;
mod paste_queue_runtime;
#[cfg(feature = "perf-probe")]
mod perf_probe;
pub mod services;
mod sync_worker;
mod tray_hotkeys;
mod ui_event_routes;
mod update_worker;
mod vault_auth;
mod worker_supervisor;

use cbx_ipc::host::HotkeySlot;
use cbx_ipc::host::ModalDialogGuard;
use cbx_ipc::host::OcrDownloadStatus;
use cbx_ipc::host::UiEvent;
use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use cbx_config::{AppPaths, ConfigStore};
use cbx_domain::RenderSnapshot;
use cbx_domain::{
    AppConfig, ClipItemId, ClipboardXError, ForegroundWindowToken, HotkeyEventKind,
    PlatformCapabilities, QuickPasteHotkeyPrefix, SingleInstanceWakeup, UpdateReleaseInfo,
};
use cbx_engine::{CoreEngineActor, EngineWakeup, SnapshotReadHandle};
use cbx_ocr::{ChildCommandConfigurator, OcrPluginManager, OcrRuntimeRegistry};
use cbx_platform::{
    CaptureGate, ClipboardWatchSubscription, GlobalHotkeySlots, HotkeySubscription,
    HotkeyTriggerStateMachine, PlatformBundle, SelfWriteSuppressor, TrayController, TriggerOutcome,
    cleanup_stale_temp_drag_pngs, is_reserved_system_hotkey, parse_hotkey,
};
use cbx_platform_shared::{ForegroundObservation, ShutdownHookGuard};
use cbx_shell_fsm::SequentialPasteQueue;
use cbx_updater::{StagedUpdate, prune_stale_updates_dir};

pub use crate::host::shared::{dir_size, ensure_runtime_dirs};
pub use crate::host::shared::{request_relaunch_on_exit, take_relaunch_request_on_exit};

use self::clipboard_dispatch::ClipboardDispatch;
use self::components::{RuntimePaths, RuntimeUiBridge};
use self::config_persister::{
    ConfigPersister, PENDING_TOAST_TTL, push_toast_to_slot, take_fresh_toast_from_slot,
};

use self::lan_drop::LanDropRegistry;
use self::maintenance_worker::{MaintenanceDeps, MaintenanceSignal, MaintenanceWorkerHandle};
use self::paste_executor::PasteExecutor;
pub use self::services::RuntimeEventSink;
use self::sync_worker::{AutoSyncWorkerHandle, PeriodicWebDavSyncDeps};
pub use self::ui_event_routes::{UiEventRoute, classify_ui_event};
pub use self::update_worker::save_or_clear_pending_update;
use self::update_worker::{UpdateWork, load_fresh_pending_update};
pub use crate::host::background_workers::prune_transient_disk_caches;
use crate::host::background_workers::{
    ClipboardWatcherDeps, LazyOcrWorker, OcrWorkerDeps, WorkerOwnedHotkeySubscription,
    prune_paste_staging_dir, start_background_clipboard_watcher,
};
use crate::host::confidential_scrubber::ConfidentialClipboardScrubber;
pub use crate::host::storage_worker::{
    EngineAuditBootstrapTuning, StartupAuditWorkerHandle, SyncCredentialsStore,
    spawn_engine_actor_with_audit,
};

type UiWakeupCallback = Arc<dyn Fn() + Send + Sync>;
pub type UiWakeupSlot = Arc<Mutex<Option<UiWakeupCallback>>>;

pub fn trigger_ui_wakeup(slot: &UiWakeupSlot) {
    let cb = slot.lock().ok().and_then(|g| g.clone());
    if let Some(cb) = cb {
        cb();
    }
}

/// Runtime state machine for zero-telemetry background and manual software updates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(UpdateReleaseInfo),
    Downloading(UpdateReleaseInfo),
    ReadyToRestart {
        info: UpdateReleaseInfo,
        staged: Box<StagedUpdate>,
    },
    AppliedPendingRelaunch(String),
    Error(String),
}

impl UpdateState {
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

    /// Projects the internal state, which also carries the staged package, onto the UI-facing
    /// [`cbx_ipc::host::UpdateStatus`].
    pub fn to_public(&self) -> cbx_ipc::host::UpdateStatus {
        use cbx_ipc::host::UpdateStatus as Public;
        match self {
            Self::Idle => Public::Idle,
            Self::Checking => Public::Checking,
            Self::UpToDate => Public::UpToDate,
            Self::Available(info) => Public::Available(info.clone()),
            Self::Downloading(info) => Public::Downloading(info.clone()),
            Self::ReadyToRestart { info, .. } => Public::ReadyToRestart { info: info.clone() },
            Self::AppliedPendingRelaunch(version) => {
                Public::AppliedPendingRelaunch(version.clone())
            }
            Self::Error(err) => Public::Error(err.clone()),
        }
    }
}

pub type PendingToastSlot = Arc<Mutex<Option<(String, Instant)>>>;

struct RuntimeLifecycleGuards {
    _shutdown_hook: ShutdownHookGuard,
    startup_audit: StartupAuditWorkerHandle,
}

/// Shared application runtime coordinating [`CoreEngineActor`], wait-free [`RenderSnapshot`]
/// reads, cross-platform [`PlatformBundle`] services, and UI-thread GPU image caches.
pub struct AppRuntime {
    pub paths: RuntimePaths,
    config_persister: ConfigPersister,
    pub config: Arc<ArcSwap<AppConfig>>,
    pub(super) config_write_lock: Arc<Mutex<()>>,
    pub engine: CoreEngineActor,
    pub(super) sync_credentials: SyncCredentialsStore,
    snapshot: SnapshotReadHandle,
    pub ocr_plugins: OcrPluginManager,
    pub(super) ocr_registry: Arc<OcrRuntimeRegistry>,
    pub(super) ocr_worker: LazyOcrWorker,
    ocr_in_flight: Arc<Mutex<HashSet<ClipItemId>>>,
    ocr_download_status: Arc<Mutex<OcrDownloadStatus>>,
    update_status: Arc<UpdateWork>,
    update_banner_dismissed: AtomicBool,
    modal_dialog_depth: Arc<AtomicUsize>,
    pub(super) external_editor_depth: Arc<AtomicUsize>,
    pub(super) sync_in_flight_depth: Arc<AtomicUsize>,
    pub(super) last_webdav_sync_status: Arc<Mutex<Option<cbx_domain::WebDavSyncStatusRecord>>>,
    auto_sync_worker: Option<AutoSyncWorkerHandle>,
    lan_drop: LanDropRegistry,
    maintenance_worker: Option<MaintenanceWorkerHandle>,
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
    _watcher: Mutex<Option<Box<dyn ClipboardWatchSubscription>>>,
    _wakeup_guard: Mutex<Option<Box<dyn Send>>>,
    lifecycle_guards: RuntimeLifecycleGuards,
    pub ui: RuntimeUiBridge,
    pub(super) paste_queue: Arc<Mutex<SequentialPasteQueue>>,
    pub(super) dispatch: ClipboardDispatch,
}

struct RuntimeBootstrapOptions {
    isolated_local_secret: bool,
    start_background_workers: bool,
    sync_os_autostart: bool,
    register_shutdown_hook: bool,
    queue_limits: cbx_engine::EngineQueueLimits,
    #[cfg(any(test, feature = "test-support"))]
    vault_secret_store_override: Option<Arc<dyn cbx_domain::SecretStore>>,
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
        let platform = crate::platform_bundle::resolve_runtime_platform_bundle(false);
        Self::bootstrap_with_platform(
            paths,
            platform,
            RuntimeBootstrapOptions {
                isolated_local_secret: false,
                start_background_workers: true,
                sync_os_autostart: true,
                register_shutdown_hook: true,
                queue_limits: cbx_engine::EngineQueueLimits::default(),
                #[cfg(any(test, feature = "test-support"))]
                vault_secret_store_override: None,
            },
            before_opening_data,
        )
    }

    /// Initializes an isolated encrypted runtime for native `--smoke-test` startup verification
    /// without touching the user's real data directory, OS keyring, autostart entries, or
    /// background clipboard/update watchers.
    pub fn bootstrap_smoke(paths: AppPaths) -> Result<Rc<Self>, ClipboardXError> {
        let platform = crate::platform_bundle::resolve_runtime_platform_bundle(true);
        Self::bootstrap_with_platform(
            paths,
            platform,
            RuntimeBootstrapOptions {
                isolated_local_secret: true,
                start_background_workers: false,
                sync_os_autostart: false,
                register_shutdown_hook: true,
                queue_limits: cbx_engine::EngineQueueLimits::default(),
                #[cfg(any(test, feature = "test-support"))]
                vault_secret_store_override: None,
            },
            || Ok(()),
        )
    }

    /// Initializes a deterministic, fully encrypted isolated runtime for headless GPUI UI tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new_for_headless_ui_test(root: std::path::PathBuf) -> Result<Rc<Self>, ClipboardXError> {
        Self::new_for_headless_ui_test_with_paths(AppPaths::from_root(root))
    }

    /// Initializes a deterministic headless UI test runtime with an injected in-memory
    /// [`cbx_domain::SecretStore`] so trusted-keyring vault flows can be exercised end-to-end
    /// without touching the host OS credential store.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new_for_headless_ui_test_with_vault_secret(
        root: std::path::PathBuf,
        secret_store: Arc<dyn cbx_domain::SecretStore>,
    ) -> Result<Rc<Self>, ClipboardXError> {
        Self::new_for_headless_ui_test_with_vault_secret_policy(
            root,
            secret_store,
            cbx_domain::SecretStorePolicy::OsKeyring,
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    fn new_for_headless_ui_test_with_vault_secret_policy(
        root: std::path::PathBuf,
        secret_store: Arc<dyn cbx_domain::SecretStore>,
        policy: cbx_domain::SecretStorePolicy,
    ) -> Result<Rc<Self>, ClipboardXError> {
        let mut platform = crate::platform_bundle::resolve_headless_test_platform_bundle();
        let bundle = Arc::get_mut(&mut platform).ok_or_else(|| {
            cbx_domain::PlatformError::unsupported("headless test bundle is shared".to_owned())
        })?;
        bundle.system = Arc::new(vault_auth::TestVaultSystem::new(
            bundle.capabilities(),
            policy,
        ));
        let defaults = cbx_engine::EngineQueueLimits::default();
        Self::bootstrap_with_platform(
            AppPaths::from_root(root),
            platform,
            RuntimeBootstrapOptions {
                isolated_local_secret: true,
                start_background_workers: false,
                sync_os_autostart: false,
                register_shutdown_hook: true,
                queue_limits: defaults,
                vault_secret_store_override: Some(secret_store),
            },
            || Ok(()),
        )
    }

    /// Initializes a deterministic headless UI test runtime with custom [`AppPaths`] provenance.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new_for_headless_ui_test_with_paths(
        paths: AppPaths,
    ) -> Result<Rc<Self>, ClipboardXError> {
        let platform = crate::platform_bundle::resolve_headless_test_platform_bundle();
        Self::new_for_headless_ui_test_with_platform(paths, platform)
    }

    /// Initializes a deterministic headless UI test runtime with an explicit [`PlatformBundle`]
    /// so shell integration tests can inject controllable input, focus, and clipboard doubles.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new_for_headless_ui_test_with_platform(
        paths: AppPaths,
        platform: Arc<PlatformBundle>,
    ) -> Result<Rc<Self>, ClipboardXError> {
        let defaults = cbx_engine::EngineQueueLimits::default();
        Self::new_for_headless_ui_test_with_platform_and_queue_caps(
            paths,
            platform,
            defaults.control_capacity,
            defaults.work_capacity,
            defaults.work_max_bytes,
        )
    }

    /// Initializes a deterministic headless UI test runtime with an explicit [`PlatformBundle`]
    /// and bounded engine queue limits for dual-queue saturation verification.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new_for_headless_ui_test_with_platform_and_queue_caps(
        paths: AppPaths,
        platform: Arc<PlatformBundle>,
        control_capacity: usize,
        work_capacity: usize,
        work_max_bytes: usize,
    ) -> Result<Rc<Self>, ClipboardXError> {
        Self::bootstrap_with_platform(
            paths,
            platform,
            RuntimeBootstrapOptions {
                isolated_local_secret: true,
                start_background_workers: false,
                sync_os_autostart: false,
                register_shutdown_hook: true,
                queue_limits: cbx_engine::EngineQueueLimits {
                    control_capacity,
                    work_capacity,
                    work_max_bytes,
                },
                vault_secret_store_override: None,
            },
            || Ok(()),
        )
    }

    fn bootstrap_with_platform(
        paths: AppPaths,
        platform: Arc<PlatformBundle>,
        opts: RuntimeBootstrapOptions,
        before_opening_data: impl FnOnce() -> Result<(), ClipboardXError>,
    ) -> Result<Rc<Self>, ClipboardXError> {
        let RuntimeBootstrapOptions {
            isolated_local_secret,
            start_background_workers,
            sync_os_autostart,
            register_shutdown_hook,
            queue_limits,
            #[cfg(any(test, feature = "test-support"))]
            vault_secret_store_override,
        } = opts;
        ensure_runtime_dirs(&paths)?;

        if start_background_workers {
            let _ = cleanup_stale_temp_drag_pngs(Duration::from_secs(300));
            let _ = prune_paste_staging_dir(&paths.data_dir);
            let _ = prune_stale_updates_dir(&paths.updates_dir, Duration::ZERO);
        }

        let config_store = ConfigStore::new(paths.config_path.clone());
        let mut config = config_store.load_or_default()?;
        config.normalize_legacy_fields();
        cbx_config::i18n::set_locale(config.portable.locale.code());

        let suppressor = platform.suppressor.clone();
        platform.sync_user_app_paste_rules(&paths.data_dir, &config.portable.app_paste_rules);
        let caps = platform.capabilities();
        let async_portal_hotkey_init = start_background_workers && caps.portal_global_shortcuts;

        let (ui_tx, ui_rx) = mpsc::channel();
        let ui_wakeup: UiWakeupSlot = Arc::new(Mutex::new(None));

        let pending_toast: PendingToastSlot = Arc::new(Mutex::new(None));
        let last_hotkey_issue = Arc::new(Mutex::new(None));
        // X11 grabs can queue events before the UI loop drains its first batch.
        let early_hotkeys = if start_background_workers && caps.supports_early_hotkey_registration()
        {
            let issues = Self::hotkey_issue_callback(
                Arc::clone(&last_hotkey_issue),
                Arc::clone(&pending_toast),
                ui_tx.clone(),
                Arc::clone(&ui_wakeup),
            );
            match platform.input.register_global_hotkeys(
                &GlobalHotkeySlots::from_config(&config),
                None,
                issues,
            ) {
                Ok(sub) => {
                    Self::attach_hotkey_wakeup(sub.as_ref(), Arc::clone(&ui_wakeup));
                    crate::perf_trace::mark("early_hotkeys_attached");
                    Some(sub)
                }
                Err(err) => {
                    tracing::warn!(error = %err, "early hotkey registration failed; retrying on desktop initialization");
                    None
                }
            }
        } else {
            None
        };

        let auto_sync_worker = start_background_workers.then(AutoSyncWorkerHandle::new_unattached);
        let maintenance_worker = (start_background_workers || isolated_local_secret)
            .then(MaintenanceWorkerHandle::new_unattached);
        let engine_wakeup =
            build_engine_wakeup(&ui_tx, &ui_wakeup, &auto_sync_worker, &maintenance_worker);

        #[cfg(any(test, feature = "test-support"))]
        let (engine, sync_credentials, startup_audit) =
            crate::host::storage_worker::spawn_engine_actor_with_audit_and_vault_secret(
                &paths,
                config.clone(),
                &caps,
                Some(engine_wakeup),
                EngineAuditBootstrapTuning {
                    isolated_local_secret,
                    queue_limits,
                    audit_budget: cbx_storage::CasAuditBudget::default(),
                },
                vault_secret_store_override,
                before_opening_data,
            )?;
        #[cfg(not(any(test, feature = "test-support")))]
        let (engine, sync_credentials, startup_audit) = spawn_engine_actor_with_audit(
            &paths,
            config.clone(),
            &caps,
            Some(engine_wakeup),
            EngineAuditBootstrapTuning {
                isolated_local_secret,
                queue_limits,
                audit_budget: cbx_storage::CasAuditBudget::default(),
            },
            before_opening_data,
        )?;
        let snapshot = engine.snapshot_handle();

        let gate = CaptureGate::from_config(&config);
        let paused = Arc::new(AtomicBool::new(false));
        let confidential_scrubber = ConfidentialClipboardScrubber::new();
        let lan_drop = LanDropRegistry::new(isolated_local_secret);
        let (shared_config, config_persister) =
            spawn_config_persister(&platform, config_store, config, sync_os_autostart);

        let ocr_bundle = build_ocr_and_watcher_bundle(&BootstrapOcrCtx {
            paths: &paths,
            platform: &platform,
            engine: &engine,
            shared_config: &shared_config,
            gate: &gate,
            paused: &paused,
            ui_tx: &ui_tx,
            ui_wakeup: &ui_wakeup,
            start_background_workers,
        });

        let ocr_download_status = Arc::new(Mutex::new(OcrDownloadStatus::Idle));
        // A `--check-update-once` run may have recorded a release; surface it until checked again.
        let cfg_now = shared_config.load();
        let initial_update_status = load_fresh_pending_update(
            &paths.data_dir,
            env!("CARGO_PKG_VERSION"),
            cfg_now.local.ignored_update_version.as_deref(),
        )
        .map_or(UpdateState::Idle, UpdateState::Available);
        let update_status = Arc::new(UpdateWork::new(initial_update_status));
        let sync_in_flight_depth = Arc::new(AtomicUsize::new(0));
        let last_webdav_sync_status = Arc::new(Mutex::new(cbx_sync::load_webdav_sync_status(
            &paths.data_dir,
        )));
        let wakeup_guard = start_bootstrap_workers(BootstrapWorkersCtx {
            platform: &platform,
            paths: &paths,
            engine: &engine,
            shared_config: &shared_config,
            sync_credentials: &sync_credentials,
            auto_sync_worker: &auto_sync_worker,
            maintenance_worker: &maintenance_worker,
            confidential_scrubber: &confidential_scrubber,
            update_status: &update_status,
            writes_since_prune: Arc::clone(&ocr_bundle.writes_since_prune),
            sync_in_flight_depth: &sync_in_flight_depth,
            last_webdav_sync_status: &last_webdav_sync_status,
            pending_toast: &pending_toast,
            ui_tx: &ui_tx,
            ui_wakeup: &ui_wakeup,
            start_background_workers,
        });

        let dispatch = ClipboardDispatch {
            platform: Arc::clone(&platform),
            engine: engine.clone(),
            paste_executor: ocr_bundle.paste_executor.clone(),
            confidential_scrubber: confidential_scrubber.clone(),
            maintenance_worker: maintenance_worker.clone(),
            pending_toast: Arc::clone(&pending_toast),
            ui_tx: ui_tx.clone(),
            ui_wakeup: Arc::clone(&ui_wakeup),
        };

        let shutdown_hook_guard = if register_shutdown_hook {
            lifecycle::ShutdownServices {
                platform: Arc::clone(&platform),
                config: config_persister.clone(),
                engine: engine.clone(),
                lan_drop: lan_drop.clone(),
                clipboard: confidential_scrubber.clone(),
                sync: auto_sync_worker.clone(),
                maintenance: maintenance_worker.clone(),
                update_status: Arc::clone(&update_status),
                ocr_plugins: ocr_bundle.ocr_plugins.clone(),
                ocr_worker: ocr_bundle.ocr_worker.clone(),
            }
            .register()
        } else {
            ShutdownHookGuard::noop()
        };

        let runtime_paths = RuntimePaths::from_app_paths(&paths);
        let runtime = Rc::new(Self {
            paths: runtime_paths,
            config_persister,
            config: shared_config,
            config_write_lock: Arc::new(Mutex::new(())),
            engine,
            sync_credentials,
            snapshot,
            ocr_plugins: ocr_bundle.ocr_plugins,
            ocr_registry: ocr_bundle.ocr_registry,
            ocr_worker: ocr_bundle.ocr_worker,
            ocr_in_flight: ocr_bundle.ocr_in_flight,
            ocr_download_status,
            update_status,
            update_banner_dismissed: AtomicBool::new(false),
            modal_dialog_depth: Arc::new(AtomicUsize::new(0)),
            external_editor_depth: Arc::new(AtomicUsize::new(0)),
            sync_in_flight_depth,
            last_webdav_sync_status,
            auto_sync_worker,
            lan_drop,
            maintenance_worker,
            platform,
            cached_capabilities: caps,
            async_portal_hotkey_init,
            capture_gate: gate,
            suppressor,
            paused,
            hotkey_sub: Mutex::new(early_hotkeys),
            trigger_sm: Mutex::new(HotkeyTriggerStateMachine::new()),
            tray: Mutex::new(None),
            last_foreground: Mutex::new(None),
            last_foreground_app: Mutex::new(None),
            _watcher: Mutex::new(ocr_bundle.watcher),
            _wakeup_guard: Mutex::new(wakeup_guard),
            lifecycle_guards: RuntimeLifecycleGuards {
                _shutdown_hook: shutdown_hook_guard,
                startup_audit,
            },
            ui: RuntimeUiBridge {
                ui_rx: Mutex::new(ui_rx),
                ui_tx,
                ui_wakeup,
                pending_toast,
                auto_paste: Arc::default(),
                input_session: Arc::new(AtomicU64::new(0)),
            },
            paste_queue: ocr_bundle.paste_queue,
            dispatch,
            last_hotkey_issue,
        });
        Ok(runtime)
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

    /// Executes ordered shutdown:
    /// 1. Stop external producers (clipboard watcher, single-instance wakeup, hotkeys, tray).
    /// 2. Revoke vault authorization, cancel queued low-priority background work, and stop
    ///    accepting new paste tasks.
    /// 3. Flush persisted configuration state.
    /// 4. Checkpoint SQLite WAL and shut down the single-writer engine (draining every
    ///    already-accepted interactive write to a terminal reply before joining).
    pub fn shutdown_gracefully(&self) {
        self.lan_drop.close();
        self.engine.close_webdav_sync();
        self.dispatch.confidential_scrubber.begin_shutdown();
        update_worker::close_update_work(&self.update_status);
        self.ocr_plugins.cancel();
        if let Some(worker) = &self.auto_sync_worker {
            worker.close();
        }
        if let Some(worker) = &self.maintenance_worker {
            worker.close();
        }
        self.engine.cancel_background_work();
        self.dispatch.paste_executor.shutdown();
        let _ = self.lifecycle_guards.startup_audit.cancel_and_join();
        if let Ok(mut guard) = self._watcher.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self._wakeup_guard.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.hotkey_sub.lock() {
            *guard = None;
        }
        self.destroy_tray();
        if let Err(err) = self.engine.lock_vault() {
            tracing::debug!(error = %err, "shutdown_gracefully lock_vault skipped");
        }
        if let Err(err) = self.dispatch.confidential_scrubber.shutdown(&self.platform) {
            tracing::warn!(error = %err, "confidential clipboard cleanup failed during shutdown");
        }
        self.shutdown_ocr();
        update_worker::cancel_update_work(&self.update_status);
        self.lan_drop.drain();
        self.engine.wait_for_webdav_sync();
        if let Some(worker) = &self.auto_sync_worker {
            worker.wait_until_stopped();
        }
        if let Some(worker) = &self.maintenance_worker {
            worker.wait_until_stopped();
        }
        if let Err(err) = self.config_persister.flush_now() {
            tracing::warn!(error = %err, "shutdown_gracefully config flush failed");
        }
        self.engine.checkpoint_wal_truncate();
        self.engine.shutdown();
    }

    /// Enqueues a transient user-facing Toast notification and wakes the UI loop immediately.
    pub fn push_toast(&self, message: impl Into<String>) {
        push_toast_to_slot(
            &self.ui.pending_toast,
            &self.ui.ui_tx,
            &self.ui.ui_wakeup,
            message.into(),
        );
    }

    /// Takes the latest queued Toast message if it has not expired past [`PENDING_TOAST_TTL`].
    pub fn take_pending_toast(&self) -> Option<String> {
        take_fresh_toast_from_slot(&self.ui.pending_toast, Instant::now(), PENDING_TOAST_TTL)
    }

    /// Installs a thread-safe wakeup callback invoked whenever background threads enqueue a `UiEvent`.
    pub fn set_ui_wakeup(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut slot) = self.ui.ui_wakeup.lock() {
            *slot = Some(cb);
        }
    }

    pub fn notify_ui(&self, ev: UiEvent) {
        let _ = self.ui.ui_tx.send(ev);
        trigger_ui_wakeup(&self.ui.ui_wakeup);
    }

    /// Asks the single-writer engine actor to shrink non-essential hot-index and SQLite heap
    /// caches, then purges the engine thread's own allocator caches (`malloc_trim` / Apple zones).
    pub fn reclaim_storage_memory(&self) {
        let system = Arc::clone(&self.platform.system);
        if let Err(err) = self.engine.send_background_task(64, move |e| {
            e.shrink_memory();
            system.trim_allocator_caches();
        }) {
            tracing::debug!(error = %err, "reclaim_storage_memory skipped under backpressure");
        }
    }

    pub fn drain_ui_events(&self) -> Vec<UiEvent> {
        let mut events = Vec::new();
        if let Ok(rx) = self.ui.ui_rx.lock() {
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
        }
        events
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Arms a one-shot privacy bypass that skips the next external clipboard copy.
    pub fn ignore_next_copy(&self) {
        self.capture_gate.ignore_next_once();
        self.sync_tray_labels();
    }

    pub fn is_ignore_next_copy_armed(&self) -> bool {
        self.capture_gate.is_ignore_next_once_armed()
    }

    pub fn toggle_pause(&self) -> bool {
        let prev = self.paused.load(Ordering::Acquire);
        let next = !prev;
        if next {
            self.capture_gate.pause_indefinitely();
        } else {
            self.platform.resume_capture(&self.capture_gate);
        }
        self.paused.store(next, Ordering::Release);
        self.sync_tray_labels();
        next
    }

    /// Acquires a RAII guard indicating an OS modal dialog (open/save file picker) is active,
    /// waking the UI loop on both open and close so topmost and focus exemptions stay in sync.
    pub fn enter_modal_dialog(&self) -> ModalDialogGuard {
        let wakeup = Arc::clone(&self.ui.ui_wakeup);
        ModalDialogGuard::acquire_with_notifier(
            Arc::clone(&self.modal_dialog_depth),
            Some(Arc::new(move || trigger_ui_wakeup(&wakeup))),
        )
    }

    /// Returns `true` while any OS modal file dialog initiated by the panel is currently open.
    pub fn has_active_modal_dialog(&self) -> bool {
        self.modal_dialog_depth.load(Ordering::Acquire) > 0
    }

    /// Returns `true` while any background OCR task is active in this process.
    pub fn has_in_flight_ocr(&self) -> bool {
        self.ocr_in_flight.lock().is_ok_and(|set| !set.is_empty())
    }

    /// Returns `true` while a verified staged update is awaiting user restart confirmation.
    pub fn has_ready_update(&self) -> bool {
        matches!(self.update_status(), UpdateState::ReadyToRestart { .. })
    }

    pub fn remember_foreground_window(&self) {
        let token = match self.platform.window_focus.observe_foreground() {
            ForegroundObservation::Own => return,
            ForegroundObservation::External(token) => Some(token),
            ForegroundObservation::Unavailable => None,
        };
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

        let Some(event) = ev else {
            return (None, TriggerOutcome::None);
        };
        let toggle_outcome = match event.kind {
            HotkeyEventKind::TogglePanelPressed => self
                .trigger_sm
                .lock()
                .map(|mut sm| {
                    sync_trigger_visibility(&mut sm, panel_actually_visible);
                    sm.on_hotkey_pressed(cfg.portable.hotkey_trigger_mode, event.occurred_at)
                })
                .unwrap_or(TriggerOutcome::None),
            HotkeyEventKind::TogglePanelReleased => self
                .trigger_sm
                .lock()
                .map(|mut sm| {
                    let Some(session) = sm.active_session() else {
                        return TriggerOutcome::None;
                    };
                    sm.on_hotkey_release_event(
                        session,
                        cfg.portable.hotkey_trigger_mode,
                        false,
                        false,
                        cfg.portable.hold_threshold_ms,
                        event.occurred_at,
                    )
                })
                .unwrap_or(TriggerOutcome::None),
            _ => TriggerOutcome::None,
        };

        (Some(event.kind), toggle_outcome)
    }

    /// Replaces the runtime hotkey subscription directly for headless shell integration tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_install_hotkey_subscription(&self, sub: Box<dyn cbx_platform::HotkeySubscription>) {
        if let Ok(mut guard) = self.hotkey_sub.lock() {
            *guard = Some(sub);
        }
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
        let mut next_cfg = (*prev).clone();
        match slot {
            HotkeySlot::Toggle => next_cfg.portable.toggle_hotkey = new_spec,
            HotkeySlot::Compact => next_cfg.portable.compact_hotkey = new_spec,
            HotkeySlot::Pause => next_cfg.portable.pause_hotkey = new_spec,
            HotkeySlot::QueueAdvance => next_cfg.portable.queue_paste_hotkey = new_spec,
        }
        let next_slots = GlobalHotkeySlots::from_config(&next_cfg);
        let prev_slots = GlobalHotkeySlots::from_config(&prev);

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
        match self.register_hotkeys_with_slot(&next_slots, Some(required_event)) {
            Ok(sub) => {
                *guard = Some(sub);
            }
            Err(err) => {
                *guard = self.register_hotkeys_with_slot(&prev_slots, None).ok();
                return Err(err.to_string());
            }
        }
        drop(guard);
        self.update_config(|c| {
            c.portable.toggle_hotkey = next_cfg.portable.toggle_hotkey;
            c.portable.compact_hotkey = next_cfg.portable.compact_hotkey;
            c.portable.pause_hotkey = next_cfg.portable.pause_hotkey;
            c.portable.queue_paste_hotkey = next_cfg.portable.queue_paste_hotkey;
        });
        Ok(())
    }

    /// Updates the out-of-panel global quick-paste `1..=9` modifier prefix and re-registers OS
    /// shortcuts immediately (rolling back if re-registration fails).
    pub fn update_quick_paste_hotkey_prefix(
        &self,
        next_prefix: QuickPasteHotkeyPrefix,
    ) -> Result<(), String> {
        let prev = self.snapshot_config();
        if prev.portable.quick_paste_hotkey_prefix == next_prefix {
            return Ok(());
        }
        let mut next_cfg = (*prev).clone();
        next_cfg.portable.quick_paste_hotkey_prefix = next_prefix;
        let next_slots = GlobalHotkeySlots::from_config(&next_cfg);
        let prev_slots = GlobalHotkeySlots::from_config(&prev);

        self.reregister_hotkeys(&next_slots, &prev_slots)?;
        self.update_config(|c| {
            c.portable.quick_paste_hotkey_prefix = next_prefix;
        });
        Ok(())
    }

    /// Replaces the OS hotkey registration with `next`, restoring `prev` if registration fails.
    fn reregister_hotkeys(
        &self,
        next: &GlobalHotkeySlots,
        prev: &GlobalHotkeySlots,
    ) -> Result<(), String> {
        let mut guard = self
            .hotkey_sub
            .lock()
            .map_err(|_| "hotkey mutex poisoned".to_owned())?;
        *guard = None;
        match self.register_hotkeys_with_slot(next, None) {
            Ok(sub) => {
                *guard = Some(sub);
                Ok(())
            }
            Err(err) => {
                *guard = self.register_hotkeys_with_slot(prev, None).ok();
                Err(err.to_string())
            }
        }
    }

    /// Resets all global hotkeys back to platform defaults and re-registers them.
    pub fn reset_default_hotkeys(&self) -> Result<(), String> {
        let defaults = AppConfig::default_for_capabilities(&self.capabilities());
        let prev = self.snapshot_config();
        let default_slots = GlobalHotkeySlots::from_config(&defaults);
        let prev_slots = GlobalHotkeySlots::from_config(&prev);
        self.reregister_hotkeys(&default_slots, &prev_slots)?;
        self.update_config(|c| {
            c.portable.toggle_hotkey = defaults.portable.toggle_hotkey;
            c.portable.compact_hotkey = defaults.portable.compact_hotkey;
            c.portable.pause_hotkey = defaults.portable.pause_hotkey;
            c.portable.queue_paste_hotkey = defaults.portable.queue_paste_hotkey;
            c.portable.quick_paste_hotkey_prefix = defaults.portable.quick_paste_hotkey_prefix;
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
pub fn should_refresh_foreground_app_metadata(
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
#[path = "mod_tests.rs"]
mod tests;

/// Wires engine snapshots into UI wakeup, sync worker, maintenance worker, and wakeup slot.
fn build_engine_wakeup(
    ui_tx: &mpsc::Sender<UiEvent>,
    ui_wakeup: &UiWakeupSlot,
    auto_sync_worker: &Option<AutoSyncWorkerHandle>,
    maintenance_worker: &Option<MaintenanceWorkerHandle>,
) -> EngineWakeup {
    let engine_tx = ui_tx.clone();
    let engine_wakeup_slot = Arc::clone(ui_wakeup);
    let engine_sync_worker = auto_sync_worker.clone();
    let engine_maint_worker = maintenance_worker.clone();
    Arc::new(move |_rev| {
        let _ = engine_tx.send(UiEvent::HistoryUpdated);
        if let Some(ref worker) = engine_sync_worker {
            let _ = worker.send(sync_worker::AutoSyncSignal::LocalMutation);
        }
        if let Some(ref worker) = engine_maint_worker {
            let _ = worker.send(MaintenanceSignal::ClipboardWritten);
        }
        trigger_ui_wakeup(&engine_wakeup_slot);
    })
}

/// Spawns the config persister and wraps config in an `ArcSwap`.
fn spawn_config_persister(
    platform: &Arc<PlatformBundle>,
    config_store: ConfigStore,
    config: AppConfig,
    sync_os_autostart: bool,
) -> (Arc<ArcSwap<AppConfig>>, ConfigPersister) {
    let shared_config = Arc::new(ArcSwap::from_pointee(config));
    let desktop_for_autostart = Arc::clone(&platform.desktop);
    let config_persister = ConfigPersister::spawn(
        config_store,
        Arc::clone(&shared_config),
        Arc::new(move |enabled| {
            if !sync_os_autostart {
                return Ok(());
            }
            desktop_for_autostart
                .sync_launch_at_startup(enabled)
                .map_err(|err| err.to_string())
        }),
    );
    (shared_config, config_persister)
}

struct BootstrapOcrCtx<'a> {
    paths: &'a AppPaths,
    platform: &'a Arc<PlatformBundle>,
    engine: &'a CoreEngineActor,
    shared_config: &'a Arc<ArcSwap<AppConfig>>,
    gate: &'a CaptureGate,
    paused: &'a Arc<AtomicBool>,
    ui_tx: &'a mpsc::Sender<UiEvent>,
    ui_wakeup: &'a UiWakeupSlot,
    start_background_workers: bool,
}

struct BootstrapOcrBundle {
    ocr_plugins: OcrPluginManager,
    ocr_registry: Arc<OcrRuntimeRegistry>,
    ocr_worker: LazyOcrWorker,
    ocr_in_flight: Arc<Mutex<HashSet<ClipItemId>>>,
    writes_since_prune: Arc<AtomicUsize>,
    paste_executor: PasteExecutor,
    paste_queue: Arc<Mutex<SequentialPasteQueue>>,
    watcher: Option<Box<dyn ClipboardWatchSubscription>>,
}

/// Builds OCR plugin/registry/worker state, shared status slots, and the clipboard watcher.
fn build_ocr_and_watcher_bundle(ctx: &BootstrapOcrCtx<'_>) -> BootstrapOcrBundle {
    let plugins_dir = ctx.paths.plugins_dir.clone();
    let system_for_plugins = Arc::clone(&ctx.platform.system);
    let ocr_cmd_hook: ChildCommandConfigurator = Arc::new(move |cmd| {
        system_for_plugins.configure_background_child_command(cmd);
    });
    let ocr_plugins = OcrPluginManager::new(plugins_dir.clone())
        .with_command_configurator(Arc::clone(&ocr_cmd_hook));
    let ocr_registry = Arc::new(OcrRuntimeRegistry::new(
        plugins_dir,
        ctx.platform.system.native_ocr_provider(),
        Some(ocr_cmd_hook),
        ctx.shared_config.load().local.active_ocr_plugin.as_deref(),
    ));
    let ocr_in_flight = Arc::new(Mutex::new(HashSet::new()));
    let writes_since_prune = Arc::new(AtomicUsize::new(0));
    let paste_executor = PasteExecutor::new();
    let history_updated_hook: crate::host::HistoryUpdatedHook = {
        let tx = ctx.ui_tx.clone();
        let slot = Arc::clone(ctx.ui_wakeup);
        Arc::new(move || {
            let _ = tx.send(UiEvent::HistoryUpdated);
            trigger_ui_wakeup(&slot);
        })
    };
    let ocr_worker = LazyOcrWorker::new(OcrWorkerDeps {
        platform: Arc::clone(ctx.platform),
        engine: ctx.engine.clone(),
        config: Arc::clone(ctx.shared_config),
        ocr_registry: Arc::clone(&ocr_registry),
        ocr_in_flight: Arc::clone(&ocr_in_flight),
        on_history_updated: Arc::clone(&history_updated_hook),
    });

    let paste_queue = Arc::new(Mutex::new(SequentialPasteQueue::new()));
    let watcher = if ctx.start_background_workers {
        let started = start_background_clipboard_watcher(ClipboardWatcherDeps {
            platform: Arc::clone(ctx.platform),
            gate: ctx.gate.clone(),
            engine: ctx.engine.clone(),
            config: Arc::clone(ctx.shared_config),
            paused: Arc::clone(ctx.paused),
            ocr_registry: Arc::clone(&ocr_registry),
            ocr_worker: ocr_worker.clone(),
            ocr_in_flight: Arc::clone(&ocr_in_flight),
            writes_since_prune: Arc::clone(&writes_since_prune),
            paste_queue: Arc::clone(&paste_queue),
            on_queue_captured: None,
            on_history_updated: history_updated_hook,
        });
        started.log_startup_status("single-process");
        Some(started.subscription)
    } else {
        None
    };
    BootstrapOcrBundle {
        ocr_plugins,
        ocr_registry,
        ocr_worker,
        ocr_in_flight,
        writes_since_prune,
        paste_executor,
        paste_queue,
        watcher,
    }
}

struct BootstrapWorkersCtx<'a> {
    platform: &'a Arc<PlatformBundle>,
    paths: &'a AppPaths,
    engine: &'a CoreEngineActor,
    shared_config: &'a Arc<ArcSwap<AppConfig>>,
    sync_credentials: &'a SyncCredentialsStore,
    auto_sync_worker: &'a Option<AutoSyncWorkerHandle>,
    maintenance_worker: &'a Option<MaintenanceWorkerHandle>,
    confidential_scrubber: &'a ConfidentialClipboardScrubber,
    update_status: &'a Arc<UpdateWork>,
    writes_since_prune: Arc<AtomicUsize>,
    sync_in_flight_depth: &'a Arc<AtomicUsize>,
    last_webdav_sync_status: &'a Arc<Mutex<Option<cbx_domain::WebDavSyncStatusRecord>>>,
    pending_toast: &'a PendingToastSlot,
    ui_tx: &'a mpsc::Sender<UiEvent>,
    ui_wakeup: &'a UiWakeupSlot,
    start_background_workers: bool,
}

/// Starts the wakeup listener and attaches the periodic sync and maintenance workers.
fn start_bootstrap_workers(ctx: BootstrapWorkersCtx<'_>) -> Option<Box<dyn Send>> {
    let wakeup_ui_tx = ctx.ui_tx.clone();
    let wakeup_slot = Arc::clone(ctx.ui_wakeup);
    let guard = ctx
        .start_background_workers
        .then(|| {
            ctx.platform.desktop.start_wakeup_listener(
                &ctx.paths.data_dir,
                Arc::new(move |signal| {
                    let ev = match signal {
                        SingleInstanceWakeup::Toggle => UiEvent::TogglePanelFromCli,
                        SingleInstanceWakeup::Wake => UiEvent::ActivateExistingInstance,
                        SingleInstanceWakeup::PasteSlot(slot) => {
                            UiEvent::QuickPasteSlotFromCli(slot)
                        }
                    };
                    let _ = wakeup_ui_tx.send(ev);
                    trigger_ui_wakeup(&wakeup_slot);
                }),
            )
        })
        .flatten();
    let has_native_wakeup_listener = guard.is_some();

    if let Some(worker) = ctx.auto_sync_worker {
        worker.attach_and_start(PeriodicWebDavSyncDeps {
            platform: Arc::clone(ctx.platform),
            engine: ctx.engine.clone(),
            config: Arc::clone(ctx.shared_config),
            data_dir: ctx.paths.data_dir.clone(),
            sync_credentials: ctx.sync_credentials.clone(),
            sync_in_flight_depth: Arc::clone(ctx.sync_in_flight_depth),
            last_sync_status: Arc::clone(ctx.last_webdav_sync_status),
            ui_tx: ctx.ui_tx.clone(),
            ui_wakeup: Arc::clone(ctx.ui_wakeup),
        });
    }

    if let Some(worker) = ctx.maintenance_worker {
        worker.attach_and_start(MaintenanceDeps {
            platform: Arc::clone(ctx.platform),
            engine: ctx.engine.clone(),
            config: Arc::clone(ctx.shared_config),
            confidential_scrubber: ctx.confidential_scrubber.clone(),
            pending_toast: Arc::clone(ctx.pending_toast),
            clipboard_only: !ctx.start_background_workers,
            update_status: Arc::clone(ctx.update_status),
            data_dir: ctx.paths.data_dir.clone(),
            has_native_wakeup_listener,
            writes_since_prune: Arc::clone(&ctx.writes_since_prune),
            ui_tx: ctx.ui_tx.clone(),
            ui_wakeup: Arc::clone(ctx.ui_wakeup),
            self_notify: Default::default(),
        });
    }
    guard
}
