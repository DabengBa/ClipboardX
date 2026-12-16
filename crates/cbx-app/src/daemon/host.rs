//! Zero-GPU thin background daemon host keeping standby RAM in the 3-8 MiB range.
//!
//! Never initializes GPUI, wgpu, Vulkan, Mesa, EGL, or Fontconfig inside the resident process.
//! Owns the single-instance lock, sub-millisecond wakeup listener, clipboard capture & selection
//! ownership, KSNI D-Bus system tray, global hotkeys, confidential clipboard 30s scrubber,
//! serial auto-paste/autofill executor, and short-lived zeroizing vault DEK handoff cache,
//! spawning an ephemeral `--ui-worker` child process strictly while a window is needed.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use cbx_engine::{AppPaths, ConfigStore, EngineWakeup};
use cbx_model::{
    AppConfig, ClipItemId, ClipboardXError, HotkeyEventKind, NativeTrayLabels, SettingsTab,
    SingleInstanceWakeup, TrayAction,
};
use cbx_platform::{
    CaptureGate, HotkeySubscription, PlatformBundle, SelfWriteSuppressor, TrayController,
    clear_stale_single_instance_wakeup, poll_single_instance_wakeup,
};
use cbx_platform_shared::ShutdownFlushHook;
use cbx_shell_fsm::SequentialPasteQueue;
use cbx_updater::prune_stale_updates_dir;
use zeroize::Zeroize;

use super::capsule_host::{CapsuleHostAction, NativeCapsuleHost};
use super::ipc::{
    DaemonToWorkerMsg, WorkerToDaemonMsg, ZeroizedString, build_transient_autofill_secret,
    decode_autofill_action, decode_dek_hex, decode_ipc_frame, encode_dek_hex, encode_ipc_frame,
};
use super::state::{
    AutoWebDavSyncScheduler, DAEMON_MIN_IDLE_WAIT, DaemonIdleWaitInputs,
    DaemonUpdateCheckScheduler, DaemonVaultDekCache, RetentionPruneReason, RetentionPruneTracker,
    WorkerDispatchPlan, WorkerSlotState, compute_daemon_idle_wait,
    compute_main_thread_daemon_pump_timeout, decide_worker_dispatch, parse_sync_once_pulled_count,
    should_poll_wakeup_signal_file, should_retry_without_gpu_affinity,
};
use super::{
    CHECK_UPDATE_ONCE_CLI_FLAG, ISOLATED_SECRET_CLI_FLAG, OPEN_SETTINGS_CLI_FLAG,
    SYNC_WEBDAV_ONCE_CLI_FLAG, UI_WORKER_CLI_FLAG, resolve_sibling_ui_binary,
    settings_tab_cli_token,
};
use crate::daemon::paste_worker::PasteExecutor;
use crate::daemon::shared::{ensure_runtime_dirs, request_relaunch_on_exit};
use crate::runtime::UiEvent;
use crate::runtime::background_workers::{
    ClipboardWatcherDeps, LazyOcrWorker, OcrWorkerDeps, WorkerOwnedHotkeySubscription,
    prune_transient_disk_caches, start_background_clipboard_watcher,
};
use crate::runtime::confidential_scrubber::ConfidentialClipboardScrubber;
use crate::runtime::storage_worker::spawn_isolated_engine_actor_with_cap;

const WORKER_SHUTDOWN_GRACE: Duration = Duration::from_millis(1_500);
const OTP_PURGE_INTERVAL: Duration = Duration::from_secs(5);
const VAULT_DEK_SWEEP_INTERVAL: Duration = Duration::from_secs(2);

enum DaemonEvent {
    WakeupSignal(SingleInstanceWakeup),
    PollSubsystems,
    HistoryMutated,
    QueueClipCaptured(ClipItemId),
    HotkeyIssueReported(Option<String>),
    WorkerMessage {
        worker_id: u64,
        msg: WorkerToDaemonMsg,
    },
    WorkerExited {
        worker_id: u64,
    },
    UpdateCheckFinished {
        succeeded: bool,
    },
    AutoSyncFinished {
        succeeded: bool,
        pulled_events: usize,
    },
    ShutdownSignal,
}

struct ActiveUiWorker {
    id: u64,
    child: Child,
    stdin: ChildStdin,
    ready: bool,
    exiting: bool,
    used_gpu_affinity_overrides: bool,
    initial_settings_tab: Option<SettingsTab>,
}

struct WorkerSpawnContext<'a> {
    platform: &'a PlatformBundle,
    cli_data_dir: Option<&'a Path>,
    event_tx: &'a Sender<DaemonEvent>,
    gpu_affinity_disabled: bool,
}

impl ActiveUiWorker {
    fn send(&mut self, msg: &DaemonToWorkerMsg) -> bool {
        let Ok(frame) = encode_ipc_frame(msg) else {
            return false;
        };
        self.stdin
            .write_all(frame.as_bytes())
            .and_then(|()| self.stdin.flush())
            .is_ok()
    }

    fn send_ack<E: std::fmt::Display>(&mut self, req_id: u64, res: Result<(), E>) {
        let _ = self.send(&DaemonToWorkerMsg::Ack {
            req_id,
            ok: res.is_ok(),
            error: res.err().map(|e| e.to_string()),
        });
    }
}

fn sync_daemon_tray_labels(
    tray: &Option<Box<dyn TrayController>>,
    paused: bool,
    ignore_next_armed: bool,
) {
    if let Some(t) = tray.as_ref() {
        t.sync_labels(&build_daemon_tray_labels(paused, ignore_next_armed));
    }
}

fn apply_daemon_paused(
    platform: &PlatformBundle,
    gate: &CaptureGate,
    paused: &AtomicBool,
    tray: &Option<Box<dyn TrayController>>,
    active_worker: Option<&mut ActiveUiWorker>,
    next: bool,
) {
    if next {
        gate.pause_indefinitely();
        paused.store(true, Ordering::Release);
    } else {
        platform.resume_capture(gate);
        paused.store(false, Ordering::Release);
    }
    sync_daemon_tray_labels(tray, next, gate.is_ignore_next_once_armed());
    if let Some(worker) = active_worker {
        let _ = worker.send(&DaemonToWorkerMsg::PausedChanged { paused: next });
    }
}

fn resolve_worker_env_overrides(
    platform: &PlatformBundle,
    gpu_affinity_disabled: bool,
) -> Vec<(String, String)> {
    if gpu_affinity_disabled {
        return Vec::new();
    }
    platform.system.ui_worker_launch_env_overrides()
}

fn send_daemon_event(platform: &PlatformBundle, tx: &Sender<DaemonEvent>, ev: DaemonEvent) {
    let _ = tx.send(ev);
    platform.desktop.wake_resident_daemon_event_pump();
}

fn spawn_next_ui_worker(
    next_worker_id: &mut u64,
    spawn_ctx: &WorkerSpawnContext<'_>,
    initial_settings_tab: Option<SettingsTab>,
) -> Option<ActiveUiWorker> {
    let wid = *next_worker_id;
    *next_worker_id = next_worker_id.wrapping_add(1);
    let env_overrides =
        resolve_worker_env_overrides(spawn_ctx.platform, spawn_ctx.gpu_affinity_disabled);
    let spawned = spawn_ui_worker_process(
        wid,
        spawn_ctx.cli_data_dir,
        false,
        initial_settings_tab,
        &env_overrides,
        spawn_ctx.event_tx.clone(),
        Arc::clone(&spawn_ctx.platform.desktop),
    );
    spawn_ctx
        .platform
        .window_focus
        .set_companion_ui_pid(spawned.as_ref().map(|w| w.child.id()));
    spawned
}

fn dispatch_or_spawn_worker(
    active_worker: &mut Option<ActiveUiWorker>,
    retiring_workers: &mut Vec<Child>,
    next_worker_id: &mut u64,
    spawn_ctx: &WorkerSpawnContext<'_>,
    msg: &DaemonToWorkerMsg,
    initial_settings_tab: Option<SettingsTab>,
) {
    let slot_state = match active_worker.as_ref() {
        None => WorkerSlotState::Absent,
        Some(w) if w.exiting => WorkerSlotState::ExitingStandbyHandoff,
        Some(w) if !w.ready => WorkerSlotState::Starting,
        Some(_) => WorkerSlotState::Ready,
    };
    let is_panel_show_or_toggle = matches!(
        msg,
        DaemonToWorkerMsg::ShowPanel | DaemonToWorkerMsg::TogglePanel
    );
    match decide_worker_dispatch(slot_state, is_panel_show_or_toggle) {
        WorkerDispatchPlan::SuppressDuplicateWhileStarting => {}
        WorkerDispatchPlan::ForwardToActive => {
            if let Some(worker) = active_worker.as_mut()
                && !worker.send(msg)
            {
                shutdown_worker_gracefully(worker);
                *active_worker = None;
                spawn_ctx.platform.window_focus.set_companion_ui_pid(None);
                *active_worker =
                    spawn_next_ui_worker(next_worker_id, spawn_ctx, initial_settings_tab);
            }
        }
        WorkerDispatchPlan::RetireExitingAndSpawnNew => {
            if let Some(old_worker) = active_worker.take() {
                retiring_workers.push(old_worker.child);
            }
            spawn_ctx.platform.window_focus.set_companion_ui_pid(None);
            *active_worker = spawn_next_ui_worker(next_worker_id, spawn_ctx, initial_settings_tab);
        }
        WorkerDispatchPlan::SpawnNew => {
            *active_worker = spawn_next_ui_worker(next_worker_id, spawn_ctx, initial_settings_tab);
        }
    }
}

fn build_daemon_tray_labels(paused: bool, ignore_next_armed: bool) -> NativeTrayLabels {
    let pause_toggle = if paused {
        crate::t!("tray.resume").into_owned()
    } else {
        crate::t!("tray.pause_manual").into_owned()
    };
    let ignore_next_copy = if ignore_next_armed {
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

fn spawn_ui_worker_process(
    worker_id: u64,
    data_dir_override: Option<&Path>,
    isolated_secret: bool,
    initial_settings_tab: Option<SettingsTab>,
    env_overrides: &[(String, String)],
    event_tx: Sender<DaemonEvent>,
    desktop: Arc<dyn cbx_platform::DesktopBackend>,
) -> Option<ActiveUiWorker> {
    let exe = match std::env::current_exe() {
        Ok(path) => resolve_sibling_ui_binary(&path),
        Err(err) => {
            tracing::error!(error = %err, "thin daemon could not resolve current executable");
            return None;
        }
    };
    let mut cmd = Command::new(exe);
    cmd.arg(UI_WORKER_CLI_FLAG);
    if isolated_secret {
        cmd.arg(ISOLATED_SECRET_CLI_FLAG);
    }
    if let Some(dir) = data_dir_override {
        cmd.arg("--data-dir").arg(dir);
    }
    if let Some(tab) = initial_settings_tab {
        cmd.arg(OPEN_SETTINGS_CLI_FLAG)
            .arg(settings_tab_cli_token(tab));
    }
    if !env_overrides.is_empty() {
        for (k, v) in env_overrides {
            cmd.env(k, v);
        }
        let applied_keys: Vec<&str> = env_overrides.iter().map(|(k, _)| k.as_str()).collect();
        tracing::info!(
            worker_id,
            override_count = env_overrides.len(),
            keys = %applied_keys.join(","),
            "applied GPU affinity environment overrides to ephemeral UI worker"
        );
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            tracing::error!(error = %err, "thin daemon failed to spawn ephemeral UI worker");
            return None;
        }
    };
    let Some(stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };

    let _ = thread::Builder::new()
        .name(format!("clipboardx-worker-rx-{worker_id}"))
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.zeroize();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        line.zeroize();
                        break;
                    }
                    Ok(_) => {
                        let decoded = decode_ipc_frame::<WorkerToDaemonMsg>(&line);
                        line.zeroize();
                        if let Some(msg) = decoded {
                            let _ = event_tx.send(DaemonEvent::WorkerMessage { worker_id, msg });
                            desktop.wake_resident_daemon_event_pump();
                        }
                    }
                }
            }
            let _ = event_tx.send(DaemonEvent::WorkerExited { worker_id });
            desktop.wake_resident_daemon_event_pump();
        });

    Some(ActiveUiWorker {
        id: worker_id,
        child,
        stdin,
        ready: false,
        exiting: false,
        used_gpu_affinity_overrides: !env_overrides.is_empty(),
        initial_settings_tab,
    })
}

fn shutdown_worker_gracefully(worker: &mut ActiveUiWorker) {
    let _ = worker.send(&DaemonToWorkerMsg::Shutdown);
    let deadline = Instant::now() + WORKER_SHUTDOWN_GRACE;
    while Instant::now() < deadline {
        match worker.child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => thread::sleep(Duration::from_millis(15)),
            Err(_) => break,
        }
    }
    let _ = worker.child.kill();
    let _ = worker.child.wait();
}

fn wire_tray_wakeup(
    tray: &Option<Box<dyn TrayController>>,
    platform: &Arc<PlatformBundle>,
    event_tx: &Sender<DaemonEvent>,
) -> bool {
    let Some(t) = tray.as_ref() else {
        return true;
    };
    let plat = Arc::clone(platform);
    let tx = event_tx.clone();
    t.set_wakeup_callback(Arc::new(move || {
        send_daemon_event(&plat, &tx, DaemonEvent::PollSubsystems);
    }))
}

fn wire_hotkey_wakeup(
    hotkey_sub: &Option<Box<dyn HotkeySubscription>>,
    platform: &Arc<PlatformBundle>,
    event_tx: &Sender<DaemonEvent>,
) -> bool {
    let Some(sub) = hotkey_sub.as_ref() else {
        return true;
    };
    let plat = Arc::clone(platform);
    let tx = event_tx.clone();
    sub.set_wakeup_callback(Arc::new(move || {
        send_daemon_event(&plat, &tx, DaemonEvent::PollSubsystems);
    }))
}

fn register_daemon_hotkeys(
    platform: &Arc<PlatformBundle>,
    cfg: &AppConfig,
    async_portal: bool,
    event_tx: &Sender<DaemonEvent>,
) -> Option<Box<dyn HotkeySubscription>> {
    let issue_tx = event_tx.clone();
    let issue_plat = Arc::clone(platform);
    let issue_cb = Arc::new(move |issue: cbx_platform::HotkeyRegistrationIssue| {
        let formatted = format!("{} ({})", issue.shortcut, issue.reason);
        tracing::warn!(
            slot = ?issue.slot,
            shortcut = %issue.shortcut,
            reason = %issue.reason,
            "daemon global hotkey registration reported issue"
        );
        send_daemon_event(
            &issue_plat,
            &issue_tx,
            DaemonEvent::HotkeyIssueReported(Some(formatted)),
        );
    });
    if async_portal {
        let input = Arc::clone(&platform.input);
        let toggle = cfg.toggle_hotkey.clone();
        let compact = cfg.compact_hotkey.clone();
        let pause = cfg.pause_hotkey.clone();
        let queue = cfg.queue_paste_hotkey.clone();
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
            || {},
        );
        Some(Box::new(proxy))
    } else {
        match platform.input.register_hotkeys_with_queue(
            &cfg.toggle_hotkey,
            &cfg.compact_hotkey,
            &cfg.pause_hotkey,
            Some(&cfg.queue_paste_hotkey),
            None,
            issue_cb,
        ) {
            Ok(sub) => Some(sub),
            Err(err) => {
                send_daemon_event(
                    platform,
                    event_tx,
                    DaemonEvent::HotkeyIssueReported(Some(err.to_string())),
                );
                None
            }
        }
    }
}

/// Runs the zero-GPU thin background daemon host loop.
///
/// When `smoke_mode` is `true`, exercises clipboard storage, tray initialization, a full
/// ephemeral `--ui-worker` launch/shutdown cycle, and working-set reclamation, printing a
/// machine-readable `CLIPBOARDX_DAEMON_SMOKE_IDLE pid=<pid>` marker for CI RSS measurement.
pub fn run_thin_daemon(
    paths: AppPaths,
    cli_data_dir: Option<&Path>,
    start_minimized: bool,
    smoke_mode: bool,
    before_opening_data: impl FnOnce() -> Result<(), ClipboardXError>,
    on_startup_ready: impl FnOnce(),
) -> Result<ExitCode, ClipboardXError> {
    ensure_runtime_dirs(&paths)?;
    let suppressor = SelfWriteSuppressor::new();
    let platform = Arc::new(PlatformBundle::detect_with_suppressor(suppressor));
    let caps = platform.capabilities();

    let config_store = ConfigStore::new(paths.config_path.clone());
    let mut initial_config = config_store.load_or_default_for_os(caps.os_kind())?;
    initial_config.normalize_legacy_fields();
    crate::i18n::set_locale(initial_config.locale.code());

    if !smoke_mode {
        let _ = prune_stale_updates_dir(&paths.updates_dir, Duration::from_secs(60 * 60));
        let _ = prune_transient_disk_caches(&paths.data_dir, &paths.updates_dir);
    }

    platform.sync_user_app_paste_rules(&paths.data_dir, &initial_config.app_paste_rules);
    if !smoke_mode && caps.daemon_requires_main_thread_event_pump() {
        platform.desktop.prepare_resident_daemon_host();
    }

    let (event_tx, event_rx): (Sender<DaemonEvent>, Receiver<DaemonEvent>) = mpsc::channel();
    let engine_tx = event_tx.clone();
    let engine_plat = Arc::clone(&platform);
    let engine_wakeup: EngineWakeup = Arc::new(move |_rev| {
        send_daemon_event(&engine_plat, &engine_tx, DaemonEvent::HistoryMutated);
    });

    let (engine, sync_creds) = spawn_isolated_engine_actor_with_cap(
        &paths,
        initial_config.clone(),
        &caps,
        smoke_mode,
        None,
        Some(engine_wakeup),
        before_opening_data,
    )?;
    let _secret_store_refs = sync_creds.ref_count();

    let shared_config = Arc::new(ArcSwap::from_pointee(initial_config.clone()));
    let paused = Arc::new(AtomicBool::new(false));
    let gate = CaptureGate::from_config(&initial_config);
    let paste_queue = Arc::new(Mutex::new(SequentialPasteQueue::new()));
    let paste_executor = PasteExecutor::new();
    let confidential_scrubber = ConfidentialClipboardScrubber::new();
    let mut vault_dek_cache = DaemonVaultDekCache::default();

    let shutdown_engine = engine.clone();
    let shutdown_tx = event_tx.clone();
    let shutdown_plat = Arc::clone(&platform);
    let shutdown_hook: ShutdownFlushHook = Arc::new(move || {
        shutdown_engine.checkpoint_wal_truncate();
        send_daemon_event(&shutdown_plat, &shutdown_tx, DaemonEvent::ShutdownSignal);
    });
    let _shutdown_guard = platform.desktop.register_shutdown_flush(shutdown_hook);

    clear_stale_single_instance_wakeup(&paths.data_dir);
    let wakeup_tx = event_tx.clone();
    let wakeup_plat = Arc::clone(&platform);
    let _wakeup_guard = platform.desktop.start_wakeup_listener(
        &paths.data_dir,
        Arc::new(move |signal| {
            send_daemon_event(&wakeup_plat, &wakeup_tx, DaemonEvent::WakeupSignal(signal));
        }),
    );
    let has_native_wakeup_listener = _wakeup_guard.is_some();

    let (dummy_ui_tx, _dummy_ui_rx) = mpsc::channel::<UiEvent>();
    let dummy_ui_wakeup = Arc::new(Mutex::new(None));
    let ocr_in_flight = Arc::new(Mutex::new(HashSet::<ClipItemId>::new()));
    let writes_since_prune = Arc::new(AtomicUsize::new(0));
    let ocr_worker = if !smoke_mode {
        LazyOcrWorker::new(OcrWorkerDeps {
            platform: Arc::clone(&platform),
            engine: engine.clone(),
            config: Arc::clone(&shared_config),
            plugins_dir: paths.plugins_dir.clone(),
            ocr_in_flight: Arc::clone(&ocr_in_flight),
            ui_tx: dummy_ui_tx.clone(),
            ui_wakeup: Arc::clone(&dummy_ui_wakeup),
        })
    } else {
        LazyOcrWorker::disabled()
    };

    let queue_cap_tx = event_tx.clone();
    let queue_cap_plat = Arc::clone(&platform);
    let _watcher = if !smoke_mode {
        start_background_clipboard_watcher(ClipboardWatcherDeps {
            platform: Arc::clone(&platform),
            gate: gate.clone(),
            engine: engine.clone(),
            config: Arc::clone(&shared_config),
            paused: Arc::clone(&paused),
            plugins_dir: paths.plugins_dir.clone(),
            ocr_worker,
            ocr_in_flight,
            writes_since_prune: Arc::clone(&writes_since_prune),
            paste_queue: Arc::clone(&paste_queue),
            on_queue_captured: Some(Arc::new(move |id| {
                send_daemon_event(
                    &queue_cap_plat,
                    &queue_cap_tx,
                    DaemonEvent::QueueClipCaptured(id),
                );
            })),
            ui_tx: dummy_ui_tx.clone(),
            ui_wakeup: Arc::clone(&dummy_ui_wakeup),
        })
    } else {
        None
    };

    let mut last_hotkey_issue: Option<String> = None;
    let mut hotkey_sub = if !smoke_mode {
        register_daemon_hotkeys(
            &platform,
            &initial_config,
            caps.portal_global_shortcuts,
            &event_tx,
        )
    } else {
        None
    };
    let mut hotkey_push_driven = wire_hotkey_wakeup(&hotkey_sub, &platform, &event_tx);

    let mut tray: Option<Box<dyn TrayController>> = if initial_config.show_tray_icon {
        let labels = build_daemon_tray_labels(false, false);
        platform.desktop.create_tray(&labels).ok()
    } else {
        None
    };
    let mut tray_push_driven = wire_tray_wakeup(&tray, &platform, &event_tx);

    on_startup_ready();
    if !smoke_mode
        && let Err(err) = platform
            .desktop
            .sync_launch_at_startup(initial_config.launch_at_startup)
    {
        tracing::warn!(error = %err, "daemon launch-at-startup synchronization failed");
    }
    let _ = engine.shrink_memory();
    platform.system.trim_process_working_set();

    tracing::info!(
        start_minimized,
        smoke_mode,
        "ClipboardX zero-GPU thin daemon initialized"
    );

    let mut next_worker_id: u64 = 1;
    let mut active_worker: Option<ActiveUiWorker> = None;
    let mut retiring_workers: Vec<Child> = Vec::new();
    let mut gpu_affinity_disabled = false;

    if smoke_mode {
        // Verify storage write, ephemeral UI worker full launch+teardown cycle, and post-exit RSS.
        let _ = engine.create_text_item("ClipboardX thin daemon smoke item", "", None)?;
        let smoke_worker_id = next_worker_id;
        let smoke_env_overrides = resolve_worker_env_overrides(&platform, false);
        let mut worker = spawn_ui_worker_process(
            smoke_worker_id,
            Some(&paths.data_dir),
            true,
            None,
            &smoke_env_overrides,
            event_tx.clone(),
            Arc::clone(&platform.desktop),
        )
        .ok_or_else(|| {
            ClipboardXError::Validation("daemon smoke test failed to spawn UI worker".to_owned())
        })?;

        let ready_deadline = Instant::now() + Duration::from_secs(18);
        let mut worker_ready = false;
        while Instant::now() < ready_deadline {
            match event_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(DaemonEvent::WorkerMessage {
                    worker_id,
                    msg: WorkerToDaemonMsg::Ready,
                }) if worker_id == smoke_worker_id => {
                    worker_ready = true;
                    break;
                }
                Ok(DaemonEvent::WorkerExited { worker_id }) if worker_id == smoke_worker_id => {
                    break;
                }
                _ => {}
            }
        }
        shutdown_worker_gracefully(&mut worker);
        if !worker_ready {
            return Err(ClipboardXError::Validation(
                "ephemeral UI worker did not signal Ready within 18s during daemon smoke test"
                    .to_owned(),
            ));
        }

        let _ = engine.shrink_memory();
        platform.system.trim_process_working_set();
        let pid = std::process::id();
        let _ = writeln!(std::io::stderr(), "CLIPBOARDX_DAEMON_SMOKE_IDLE pid={pid}");
        let _ = std::io::stderr().flush();
        // Hold briefly so external Linux CI harness can sample live `/proc/<pid>/status` VmRSS.
        let hold_ms = std::env::var("CLIPBOARDX_DAEMON_SMOKE_HOLD_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(200)
            .min(10_000);
        if hold_ms > 0 {
            thread::sleep(Duration::from_millis(hold_ms));
        }
        drop(tray);
        engine.checkpoint_wal_truncate();
        engine.shutdown();
        return Ok(ExitCode::SUCCESS);
    }

    if !start_minimized {
        let spawn_ctx = WorkerSpawnContext {
            platform: &platform,
            cli_data_dir,
            event_tx: &event_tx,
            gpu_affinity_disabled,
        };
        active_worker = spawn_next_ui_worker(&mut next_worker_id, &spawn_ctx, None);
    }

    let mut capsule_host =
        NativeCapsuleHost::new(&platform, &initial_config, &caps, active_worker.is_some());

    let start_instant = Instant::now();
    let mut last_otp_sweep = start_instant;
    let mut otp_sweep_armed =
        initial_config.auto_expire_otp_seconds > 0 && engine.has_active_otp_items().unwrap_or(true);
    let mut last_vault_sweep = start_instant;
    let mut last_tray_retry = start_instant;
    let mut retention_tracker = RetentionPruneTracker::new(start_instant);
    let mut update_scheduler = DaemonUpdateCheckScheduler::new(start_instant);
    let mut auto_sync_scheduler = AutoWebDavSyncScheduler::new(start_instant);
    let mut running = true;

    while running {
        retiring_workers.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        let mut pending_events: Vec<DaemonEvent> = Vec::new();
        if caps.daemon_requires_main_thread_event_pump() {
            let cfg_now = shared_config.load();
            let pump_timeout = compute_main_thread_daemon_pump_timeout(
                capsule_host.needs_fast_poll(&cfg_now),
                capsule_host.is_visible(&cfg_now, &caps),
                active_worker.is_some(),
            );
            platform.desktop.pump_resident_daemon_events(pump_timeout);
            while let Ok(ev) = event_rx.try_recv() {
                pending_events.push(ev);
            }
        } else {
            let loop_now = Instant::now();
            let cfg_now = shared_config.load();
            let mut idle_wait = compute_daemon_idle_wait(DaemonIdleWaitInputs {
                has_native_wakeup_listener,
                tray_push_driven,
                hotkey_push_driven,
                capsule_needs_fast_poll: capsule_host.needs_fast_poll(&cfg_now),
                next_maintenance_in: retention_tracker
                    .next_due_in(loop_now, cfg_now.retention.max_items > 0),
                next_otp_sweep_in: (cfg_now.auto_expire_otp_seconds > 0 && otp_sweep_armed).then(
                    || {
                        OTP_PURGE_INTERVAL
                            .saturating_sub(loop_now.saturating_duration_since(last_otp_sweep))
                    },
                ),
                next_vault_sweep_in: vault_dek_cache.is_populated().then(|| {
                    VAULT_DEK_SWEEP_INTERVAL
                        .saturating_sub(loop_now.saturating_duration_since(last_vault_sweep))
                }),
                next_scrubber_in: confidential_scrubber.time_until_due(loop_now),
            });
            if cfg_now.show_tray_icon && tray.is_none() && platform.desktop.has_tray_session_bus() {
                const TRAY_RETRY_INTERVAL: Duration = Duration::from_secs(5);
                let retry_in = TRAY_RETRY_INTERVAL
                    .saturating_sub(loop_now.saturating_duration_since(last_tray_retry));
                idle_wait = idle_wait.min(retry_in);
            }
            if active_worker.is_none()
                && let Some(sync_in) = auto_sync_scheduler.next_due_in(
                    loop_now,
                    cfg_now.webdav_sync_enabled,
                    !cfg_now.webdav_endpoint_url.trim().is_empty(),
                )
            {
                idle_wait = idle_wait.min(sync_in.max(DAEMON_MIN_IDLE_WAIT));
            }
            match event_rx.recv_timeout(idle_wait) {
                Ok(ev) => {
                    pending_events.push(ev);
                    while let Ok(more) = event_rx.try_recv() {
                        pending_events.push(more);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        for ev in pending_events {
            match ev {
                DaemonEvent::PollSubsystems => {}
                DaemonEvent::WakeupSignal(sig) => {
                    let msg = match sig {
                        SingleInstanceWakeup::Toggle => DaemonToWorkerMsg::TogglePanel,
                        SingleInstanceWakeup::Wake => DaemonToWorkerMsg::ShowPanel,
                    };
                    let spawn_ctx = WorkerSpawnContext {
                        platform: &platform,
                        cli_data_dir,
                        event_tx: &event_tx,
                        gpu_affinity_disabled,
                    };
                    dispatch_or_spawn_worker(
                        &mut active_worker,
                        &mut retiring_workers,
                        &mut next_worker_id,
                        &spawn_ctx,
                        &msg,
                        None,
                    );
                }
                DaemonEvent::HistoryMutated => {
                    otp_sweep_armed = shared_config.load().auto_expire_otp_seconds > 0;
                    auto_sync_scheduler.note_local_mutation(Instant::now());
                    if let Some(worker) = active_worker.as_mut()
                        && !worker.exiting
                    {
                        let _ = worker.send(&DaemonToWorkerMsg::HistoryUpdated);
                    } else {
                        capsule_host.on_history_captured();
                    }
                }
                DaemonEvent::QueueClipCaptured(id) => {
                    if let Some(worker) = active_worker.as_mut()
                        && !worker.exiting
                    {
                        let _ =
                            worker.send(&DaemonToWorkerMsg::QueueClipCaptured { item_id: id.0 });
                    }
                }
                DaemonEvent::HotkeyIssueReported(message) => {
                    last_hotkey_issue = message.clone();
                    if let Some(worker) = active_worker.as_mut()
                        && !worker.exiting
                    {
                        let _ = worker.send(&DaemonToWorkerMsg::HotkeyIssue { message });
                    }
                }
                DaemonEvent::WorkerExited { worker_id } => {
                    if active_worker.as_ref().is_some_and(|w| w.id == worker_id) {
                        let mut retry_settings_tab = None;
                        let mut should_retry = false;
                        if let Some(mut worker) = active_worker.take() {
                            let _ = worker.child.wait();
                            if should_retry_without_gpu_affinity(
                                worker.ready,
                                worker.used_gpu_affinity_overrides,
                                gpu_affinity_disabled,
                            ) {
                                tracing::warn!(
                                    worker_id,
                                    "UI worker exited before Ready with GPU affinity overrides; retrying with default environment"
                                );
                                gpu_affinity_disabled = true;
                                retry_settings_tab = worker.initial_settings_tab;
                                should_retry = true;
                            }
                        }
                        if should_retry {
                            let spawn_ctx = WorkerSpawnContext {
                                platform: &platform,
                                cli_data_dir,
                                event_tx: &event_tx,
                                gpu_affinity_disabled,
                            };
                            active_worker = spawn_next_ui_worker(
                                &mut next_worker_id,
                                &spawn_ctx,
                                retry_settings_tab,
                            );
                        } else {
                            platform.window_focus.set_companion_ui_pid(None);
                            let cfg_now = shared_config.load();
                            capsule_host.on_worker_exited(&platform, &cfg_now, &caps);
                            let _ = engine.shrink_memory();
                            platform.system.trim_process_working_set();
                        }
                    }
                }
                DaemonEvent::UpdateCheckFinished { succeeded } => {
                    update_scheduler.mark_finished(Instant::now(), succeeded);
                }
                DaemonEvent::AutoSyncFinished {
                    succeeded,
                    pulled_events,
                } => {
                    auto_sync_scheduler.mark_finished(Instant::now(), succeeded);
                    if pulled_events > 0 {
                        let _ = engine.reload_from_storage();
                        if let Some(worker) = active_worker.as_mut() {
                            let _ = worker.send(&DaemonToWorkerMsg::HistoryUpdated);
                        }
                    }
                }
                DaemonEvent::ShutdownSignal => {
                    running = false;
                }
                DaemonEvent::WorkerMessage { worker_id, msg } => {
                    let is_current = active_worker.as_ref().is_some_and(|w| w.id == worker_id);
                    match msg {
                        WorkerToDaemonMsg::Ready => {
                            if is_current && let Some(worker) = active_worker.as_mut() {
                                worker.ready = true;
                                let cfg_now = shared_config.load();
                                capsule_host
                                    .set_worker_panel_active(true, &platform, &cfg_now, &caps);
                                if paused.load(Ordering::Acquire) {
                                    let _ = worker
                                        .send(&DaemonToWorkerMsg::PausedChanged { paused: true });
                                }
                                if let Some(issue) = last_hotkey_issue.clone() {
                                    let _ = worker.send(&DaemonToWorkerMsg::HotkeyIssue {
                                        message: Some(issue),
                                    });
                                }
                            }
                        }
                        WorkerToDaemonMsg::WriteClipboardBatch { req_id, batch } => {
                            let res = platform.write_clipboard_batch(&batch);
                            if is_current && let Some(worker) = active_worker.as_mut() {
                                worker.send_ack(req_id, res);
                            }
                        }
                        WorkerToDaemonMsg::WriteClipboardPayload { req_id, payload } => {
                            let res = platform.write_clipboard(&payload);
                            if is_current && let Some(worker) = active_worker.as_mut() {
                                worker.send_ack(req_id, res);
                            }
                        }
                        WorkerToDaemonMsg::WriteConfidentialText { req_id, secret } => {
                            let res = platform.write_confidential_text(secret.as_str());
                            if res.is_ok() {
                                let seq = platform.clipboard.sequence_number();
                                confidential_scrubber.arm(secret.as_str(), seq);
                            }
                            if is_current && let Some(worker) = active_worker.as_mut() {
                                worker.send_ack(req_id, res);
                            }
                        }
                        WorkerToDaemonMsg::AutoPaste { target, label } => {
                            let plat = Arc::clone(&platform);
                            paste_executor.enqueue(move || {
                                if let Some(tok) = target
                                    && let Err(err) = plat.verify_and_paste(tok)
                                {
                                    tracing::warn!(
                                        action = %label,
                                        error = %err,
                                        "daemon auto-paste failed"
                                    );
                                }
                            });
                        }
                        WorkerToDaemonMsg::VaultAutofill {
                            target,
                            username,
                            password,
                            totp_code,
                            auto_submit,
                            action_code,
                            restore_clipboard,
                        } => {
                            let plat = Arc::clone(&platform);
                            let scrubber = confidential_scrubber.clone();
                            let wake_tx = event_tx.clone();
                            let action = decode_autofill_action(action_code);
                            let secret = build_transient_autofill_secret(
                                username,
                                password,
                                totp_code,
                                auto_submit,
                            );
                            paste_executor.enqueue(move || {
                                let degraded_copy = !plat.capabilities().auto_paste
                                    && matches!(
                                        action,
                                        cbx_platform::AutofillAction::FullSequence
                                            | cbx_platform::AutofillAction::PasswordOnly
                                    );
                                if let Err(err) =
                                    plat.autofill_secret(target, &secret, action, restore_clipboard)
                                {
                                    tracing::warn!(error = %err, "daemon vault autofill failed");
                                } else if degraded_copy {
                                    scrubber
                                        .arm(&secret.password, plat.clipboard.sequence_number());
                                    // Wake the idle daemon loop immediately so `next_scrubber_in`
                                    // shortens the sleep deadline from 60s down to the 30s scrub.
                                    send_daemon_event(&plat, &wake_tx, DaemonEvent::PollSubsystems);
                                }
                            });
                        }
                        WorkerToDaemonMsg::CacheVaultDek { dek_hex } => {
                            if let Some(dek) = decode_dek_hex(&dek_hex) {
                                let cfg = shared_config.load();
                                vault_dek_cache.put(dek, &cfg);
                            }
                        }
                        WorkerToDaemonMsg::QueryVaultDek { req_id } => {
                            let cfg = shared_config.load();
                            let (dek_hex, remaining_ttl_ms) =
                                match vault_dek_cache.query_passive(&cfg) {
                                    Some((dek, rem_ms)) => (
                                        Some(ZeroizedString::from_zeroizing(encode_dek_hex(&dek))),
                                        rem_ms,
                                    ),
                                    None => (None, None),
                                };
                            if is_current && let Some(worker) = active_worker.as_mut() {
                                let _ = worker.send(&DaemonToWorkerMsg::VaultDekReply {
                                    req_id,
                                    dek_hex,
                                    remaining_ttl_ms,
                                });
                            }
                        }
                        WorkerToDaemonMsg::TouchVaultActivity => {
                            let cfg = shared_config.load();
                            if !vault_dek_cache.touch_activity(&cfg)
                                && is_current
                                && let Some(worker) = active_worker.as_mut()
                            {
                                let _ = worker.send(&DaemonToWorkerMsg::VaultLocked);
                            }
                        }
                        WorkerToDaemonMsg::LockVaultSession => {
                            vault_dek_cache.clear();
                        }
                        WorkerToDaemonMsg::ReloadConfig => {
                            if let Ok(mut reloaded) =
                                config_store.load_or_default_for_os(caps.os_kind())
                            {
                                reloaded.normalize_legacy_fields();
                                let prev = shared_config.load();
                                crate::i18n::set_locale(reloaded.locale.code());
                                gate.update_from_config(&reloaded);
                                platform.sync_user_app_paste_rules(
                                    &paths.data_dir,
                                    &reloaded.app_paste_rules,
                                );
                                let _ = engine.update_config(reloaded.clone());
                                if reloaded.launch_at_startup != prev.launch_at_startup
                                    && let Err(err) = platform
                                        .desktop
                                        .sync_launch_at_startup(reloaded.launch_at_startup)
                                {
                                    tracing::warn!(
                                        error = %err,
                                        "daemon launch-at-startup update failed"
                                    );
                                }
                                if vault_dek_cache.expire_if_due(&reloaded)
                                    && let Some(worker) = active_worker.as_mut()
                                {
                                    let _ = worker.send(&DaemonToWorkerMsg::VaultLocked);
                                }

                                let retention_tightened = reloaded.retention.max_items
                                    != prev.retention.max_items
                                    || reloaded.retention.max_days != prev.retention.max_days;
                                if retention_tightened {
                                    retention_tracker.force_startup_or_config_sweep();
                                }
                                if reloaded.auto_expire_otp_seconds != prev.auto_expire_otp_seconds
                                {
                                    otp_sweep_armed = reloaded.auto_expire_otp_seconds > 0;
                                }
                                if reloaded.webdav_sync_enabled && !prev.webdav_sync_enabled {
                                    auto_sync_scheduler.arm_soon(Instant::now());
                                }

                                let hotkeys_changed = prev.toggle_hotkey != reloaded.toggle_hotkey
                                    || prev.compact_hotkey != reloaded.compact_hotkey
                                    || prev.pause_hotkey != reloaded.pause_hotkey
                                    || prev.queue_paste_hotkey != reloaded.queue_paste_hotkey;
                                if hotkeys_changed {
                                    // Drop the previous registration first so old OS bindings never
                                    // collide with the new subscription.
                                    drop(hotkey_sub.take());
                                    last_hotkey_issue = None;
                                    if let Some(worker) = active_worker.as_mut()
                                        && !worker.exiting
                                    {
                                        let _ = worker.send(&DaemonToWorkerMsg::HotkeyIssue {
                                            message: None,
                                        });
                                    }
                                    hotkey_sub = register_daemon_hotkeys(
                                        &platform,
                                        &reloaded,
                                        caps.portal_global_shortcuts,
                                        &event_tx,
                                    );
                                    hotkey_push_driven =
                                        wire_hotkey_wakeup(&hotkey_sub, &platform, &event_tx);
                                }
                                if reloaded.show_tray_icon {
                                    let labels = build_daemon_tray_labels(
                                        paused.load(Ordering::Acquire),
                                        gate.is_ignore_next_once_armed(),
                                    );
                                    if let Some(t) = tray.as_ref() {
                                        t.sync_labels(&labels);
                                    } else {
                                        tray = platform.desktop.create_tray(&labels).ok();
                                        tray_push_driven =
                                            wire_tray_wakeup(&tray, &platform, &event_tx);
                                    }
                                } else {
                                    tray = None;
                                    tray_push_driven = true;
                                }
                                capsule_host.on_config_reloaded(&platform, &reloaded, &caps);
                                shared_config.store(Arc::new(reloaded));
                            }
                        }
                        WorkerToDaemonMsg::SetPaused { paused: next } => {
                            apply_daemon_paused(&platform, &gate, &paused, &tray, None, next);
                            let cfg_now = shared_config.load();
                            capsule_host.set_paused(next, &platform, &cfg_now, &caps);
                        }
                        WorkerToDaemonMsg::ArmIgnoreNextCopy => {
                            gate.ignore_next_once();
                            sync_daemon_tray_labels(
                                &tray,
                                paused.load(Ordering::Acquire),
                                gate.is_ignore_next_once_armed(),
                            );
                        }
                        WorkerToDaemonMsg::SyncBarrier { req_id } => {
                            if is_current && let Some(worker) = active_worker.as_mut() {
                                worker.send_ack(req_id, Ok::<(), &str>(()));
                            }
                        }
                        WorkerToDaemonMsg::PrepareStandbyHandoff {
                            req_id,
                            show_native_capsule,
                            capsule_bounds,
                            is_dark,
                        } => {
                            if let Ok(mut reloaded) =
                                config_store.load_or_default_for_os(caps.os_kind())
                            {
                                reloaded.normalize_legacy_fields();
                                shared_config.store(Arc::new(reloaded));
                            }
                            let cfg_now = shared_config.load();
                            capsule_host.accept_standby_handoff(
                                show_native_capsule,
                                capsule_bounds,
                                is_dark,
                                &platform,
                                &cfg_now,
                                &caps,
                            );
                            if is_current && let Some(worker) = active_worker.as_mut() {
                                worker.send_ack(req_id, Ok::<(), &str>(()));
                                // Mark immediately as exiting so any wakeup arriving before the
                                // child closes its pipe spawns a fresh worker instead of writing
                                // into a dying stdin stream.
                                worker.exiting = true;
                            }
                        }
                        WorkerToDaemonMsg::PasteQueueChanged { remaining } => {
                            let cfg_now = shared_config.load();
                            capsule_host.set_queue_remaining(remaining, &platform, &cfg_now, &caps);
                        }
                        WorkerToDaemonMsg::SetPasteQueueRecording { enabled } => {
                            if let Ok(mut q) = paste_queue.lock() {
                                q.set_capture_recording(enabled);
                            }
                        }
                        WorkerToDaemonMsg::QuitForUpdate { req_id } => {
                            if is_current && let Some(worker) = active_worker.as_mut() {
                                worker.send_ack(req_id, Ok::<(), &str>(()));
                            }
                            running = false;
                        }
                        WorkerToDaemonMsg::QuitDaemon => {
                            running = false;
                        }
                        WorkerToDaemonMsg::RelaunchDaemon => {
                            request_relaunch_on_exit();
                            running = false;
                        }
                    }
                }
            }
        }

        // Drain OS tray actions, global hotkeys, and (only when no native wakeup socket is active)
        // fallback file wakeup signals.
        while let Some(action) = tray.as_ref().and_then(|t| t.poll_action()) {
            match action {
                TrayAction::ShowOrHide => {
                    let _ = event_tx.send(DaemonEvent::WakeupSignal(SingleInstanceWakeup::Toggle));
                }
                TrayAction::TogglePause => {
                    let next = !paused.load(Ordering::Acquire);
                    apply_daemon_paused(
                        &platform,
                        &gate,
                        &paused,
                        &tray,
                        active_worker.as_mut(),
                        next,
                    );
                    let cfg_now = shared_config.load();
                    capsule_host.set_paused(next, &platform, &cfg_now, &caps);
                }
                TrayAction::IgnoreNextCopy => {
                    gate.ignore_next_once();
                    let armed = gate.is_ignore_next_once_armed();
                    sync_daemon_tray_labels(&tray, paused.load(Ordering::Acquire), armed);
                    if let Some(worker) = active_worker.as_mut() {
                        let _ = worker.send(&DaemonToWorkerMsg::IgnoreNextCopyChanged { armed });
                    }
                }
                TrayAction::OpenSettings => {
                    let tab = Some(SettingsTab::GeneralPaste);
                    let spawn_ctx = WorkerSpawnContext {
                        platform: &platform,
                        cli_data_dir,
                        event_tx: &event_tx,
                        gpu_affinity_disabled,
                    };
                    dispatch_or_spawn_worker(
                        &mut active_worker,
                        &mut retiring_workers,
                        &mut next_worker_id,
                        &spawn_ctx,
                        &DaemonToWorkerMsg::OpenSettings { tab },
                        tab,
                    );
                }
                TrayAction::OpenMenu { .. } => {
                    let _ = event_tx.send(DaemonEvent::WakeupSignal(SingleInstanceWakeup::Wake));
                }
                TrayAction::Quit => {
                    running = false;
                }
            }
        }

        if tray.is_none()
            && shared_config.load().show_tray_icon
            && last_tray_retry.elapsed() >= Duration::from_secs(5)
            && platform.desktop.has_tray_session_bus()
        {
            last_tray_retry = Instant::now();
            let labels = build_daemon_tray_labels(
                paused.load(Ordering::Acquire),
                gate.is_ignore_next_once_armed(),
            );
            if let Ok(new_tray) = platform.desktop.create_tray(&labels) {
                tray = Some(new_tray);
                tray_push_driven = wire_tray_wakeup(&tray, &platform, &event_tx);
            }
        }

        while let Some(hk) = hotkey_sub.as_ref().and_then(|s| s.poll_event()) {
            match hk {
                HotkeyEventKind::TogglePanelPressed => {
                    let _ = event_tx.send(DaemonEvent::WakeupSignal(SingleInstanceWakeup::Toggle));
                }
                HotkeyEventKind::TogglePausePressed => {
                    let next = !paused.load(Ordering::Acquire);
                    apply_daemon_paused(
                        &platform,
                        &gate,
                        &paused,
                        &tray,
                        active_worker.as_mut(),
                        next,
                    );
                    let cfg_now = shared_config.load();
                    capsule_host.set_paused(next, &platform, &cfg_now, &caps);
                }
                HotkeyEventKind::ToggleCompactPressed => {
                    if let Some(worker) = active_worker.as_mut()
                        && !worker.exiting
                    {
                        let _ = worker.send(&DaemonToWorkerMsg::ToggleCompact);
                    }
                }
                HotkeyEventKind::TogglePanelReleased => {
                    if let Some(worker) = active_worker.as_mut()
                        && !worker.exiting
                    {
                        let _ = worker.send(&DaemonToWorkerMsg::TogglePanelReleased);
                    }
                }
                HotkeyEventKind::AdvancePasteQueuePressed => {
                    if let Some(worker) = active_worker.as_mut()
                        && !worker.exiting
                    {
                        let _ = worker.send(&DaemonToWorkerMsg::AdvancePasteQueue);
                    }
                }
            }
        }

        {
            let cfg_now = shared_config.load();
            for action in capsule_host.poll_tick(&platform, &cfg_now, &caps) {
                match action {
                    CapsuleHostAction::SummonPanel => {
                        let spawn_ctx = WorkerSpawnContext {
                            platform: &platform,
                            cli_data_dir,
                            event_tx: &event_tx,
                            gpu_affinity_disabled,
                        };
                        dispatch_or_spawn_worker(
                            &mut active_worker,
                            &mut retiring_workers,
                            &mut next_worker_id,
                            &spawn_ctx,
                            &DaemonToWorkerMsg::ShowPanel,
                            None,
                        );
                    }
                    CapsuleHostAction::PersistOrigin { x, y } => {
                        let mut updated = config_store
                            .load_or_default_for_os(caps.os_kind())
                            .map(|mut c| {
                                c.normalize_legacy_fields();
                                c
                            })
                            .unwrap_or_else(|_| (**shared_config.load()).clone());
                        if updated.remembered_capsule_origin != Some((x, y)) {
                            updated.remembered_capsule_origin = Some((x, y));
                            shared_config.store(Arc::new(updated.clone()));
                            if let Err(err) = config_store.save(&updated) {
                                tracing::warn!(
                                    error = %err,
                                    "failed to persist dragged native capsule origin"
                                );
                            }
                        }
                    }
                }
            }
        }

        if should_poll_wakeup_signal_file(has_native_wakeup_listener)
            && let Some(sig) = poll_single_instance_wakeup(&paths.data_dir)
        {
            let _ = event_tx.send(DaemonEvent::WakeupSignal(sig));
        }

        let _ = confidential_scrubber.poll_and_scrub_due(&platform);

        let newly_written = writes_since_prune.swap(0, Ordering::AcqRel);
        if newly_written > 0 {
            retention_tracker.record_writes(newly_written);
            auto_sync_scheduler.note_local_mutation(Instant::now());
        }

        let now = Instant::now();
        if vault_dek_cache.is_populated()
            && now.saturating_duration_since(last_vault_sweep) >= VAULT_DEK_SWEEP_INTERVAL
        {
            last_vault_sweep = now;
            let cfg = shared_config.load();
            if vault_dek_cache.expire_if_due(&cfg)
                && let Some(worker) = active_worker.as_mut()
            {
                let _ = worker.send(&DaemonToWorkerMsg::VaultLocked);
            }
        }
        if otp_sweep_armed && now.saturating_duration_since(last_otp_sweep) >= OTP_PURGE_INTERVAL {
            last_otp_sweep = now;
            let otp_ttl = shared_config.load().auto_expire_otp_seconds;
            if otp_ttl > 0 {
                let _ = engine.purge_expired_otp();
                otp_sweep_armed = engine.has_active_otp_items().unwrap_or(true);
            } else {
                otp_sweep_armed = false;
            }
        }
        let cfg_for_jobs = shared_config.load();
        let bg_update_enabled = cfg_for_jobs.background_auto_update;
        if active_worker.is_none() && update_scheduler.should_trigger(now, bg_update_enabled) {
            update_scheduler.mark_started();
            let data_dir_arg = cli_data_dir.map(Path::to_path_buf);
            let tx = event_tx.clone();
            let plat = Arc::clone(&platform);
            let _ = thread::Builder::new()
                .name("clipboardx-daemon-update-probe".to_owned())
                .spawn(move || {
                    let succeeded = std::env::current_exe().ok().is_some_and(|cur| {
                        let ui_bin = resolve_sibling_ui_binary(&cur);
                        let mut cmd = Command::new(ui_bin);
                        cmd.arg(CHECK_UPDATE_ONCE_CLI_FLAG);
                        if let Some(dir) = data_dir_arg.as_deref() {
                            cmd.arg("--data-dir").arg(dir);
                        }
                        cmd.stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null());
                        plat.system.configure_background_child_command(&mut cmd);
                        cmd.status().is_ok_and(|s| s.success())
                    });
                    send_daemon_event(&plat, &tx, DaemonEvent::UpdateCheckFinished { succeeded });
                });
        }
        let auto_sync_enabled = cfg_for_jobs.webdav_sync_enabled;
        let auto_sync_endpoint_ok = !cfg_for_jobs.webdav_endpoint_url.trim().is_empty();
        if active_worker.is_none()
            && auto_sync_scheduler.should_trigger(now, auto_sync_enabled, auto_sync_endpoint_ok)
        {
            auto_sync_scheduler.mark_started();
            let data_dir_arg = cli_data_dir.map(Path::to_path_buf);
            let tx = event_tx.clone();
            let plat = Arc::clone(&platform);
            let _ = thread::Builder::new()
                .name("clipboardx-daemon-auto-sync".to_owned())
                .spawn(move || {
                    let (succeeded, pulled_events) =
                        std::env::current_exe().ok().map_or((false, 0), |cur| {
                            let ui_bin = resolve_sibling_ui_binary(&cur);
                            let mut cmd = Command::new(ui_bin);
                            cmd.arg(SYNC_WEBDAV_ONCE_CLI_FLAG);
                            if let Some(dir) = data_dir_arg.as_deref() {
                                cmd.arg("--data-dir").arg(dir);
                            }
                            cmd.stdin(Stdio::null())
                                .stdout(Stdio::piped())
                                .stderr(Stdio::null());
                            plat.system.configure_background_child_command(&mut cmd);
                            match cmd.output() {
                                Ok(out) if out.status.success() => {
                                    let stdout = String::from_utf8_lossy(&out.stdout);
                                    (true, parse_sync_once_pulled_count(&stdout))
                                }
                                _ => (false, 0),
                            }
                        });
                    send_daemon_event(
                        &plat,
                        &tx,
                        DaemonEvent::AutoSyncFinished {
                            succeeded,
                            pulled_events,
                        },
                    );
                });
        }
        let max_items_enabled = shared_config.load().retention.max_items > 0;
        if let Some(reason) = retention_tracker.due_reason(now, max_items_enabled) {
            let pruned = engine.prune_retention().unwrap_or(0);
            retention_tracker.mark_completed(now, reason);
            if pruned > 0
                && let Some(worker) = active_worker.as_mut()
            {
                let _ = worker.send(&DaemonToWorkerMsg::HistoryUpdated);
            }
            if reason == RetentionPruneReason::PeriodicMaintenance || pruned > 0 {
                if reason == RetentionPruneReason::PeriodicMaintenance {
                    let _ = prune_transient_disk_caches(&paths.data_dir, &paths.updates_dir);
                }
                if active_worker.is_none() {
                    engine.checkpoint_wal_passive();
                }
                let _ = engine.shrink_memory();
                platform.system.trim_allocator_caches();
            }
        }
    }

    if let Some(mut worker) = active_worker.take() {
        shutdown_worker_gracefully(&mut worker);
    }
    for mut child in retiring_workers {
        let _ = child.kill();
        let _ = child.wait();
    }
    drop(capsule_host);
    drop(hotkey_sub);
    drop(tray);
    engine.checkpoint_wal_truncate();
    engine.shutdown();
    Ok(ExitCode::SUCCESS)
}
