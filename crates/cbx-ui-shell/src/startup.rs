//! Shell controller bootstrap: starts the event-driven wakeup pump and opens the initial floating
//! panel (or parks in capsule/tray standby when launched minimized) with zero periodic polling.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::Write;
use std::process::ExitCode;
use std::rc::{Rc, Weak};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use cbx_shell_fsm::{FocusInput, InputSession, SessionPolicy, ShellFocusPolicy};

use cbx_config::AppPaths;
use cbx_domain::{SettingsTab, WindowBlurBehavior};
use cbx_host::cli;
use cbx_host::launch;
use cbx_host::launch::handle_updater_cli_args;
use cbx_host::logging;
use cbx_shell_fsm::{
    ExternalContextHoverTracker, HoverAimTracker, IdleReclaimTier, MouseHoldTriggerFsm,
    ShellMachine, TrayRetryState,
};
use gpui_kit::App;

use cbx_host::runtime::AppRuntime;
use cbx_ipc::host::{HostPorts, PreviewCopyPort, ShellControlPort};
use cbx_ui_core::platform_bridge::{effective_blur_behavior, global_platform_bundle};
use cbx_ui_history::HistoryPanelPorts;
use cbx_ui_settings::SettingsViewPorts;

use super::{ShellAction, ShellController};
use crate::focus_events::focus_policy_caps;
use crate::host_adapters::ShellViewPorts;
use crate::shell_ports::{ShellControllerPorts, WorkspacePorts};

/// Projects the single host [`AppRuntime`] into a least-privilege [`WorkspacePorts`] bundle at
/// the composition-root boundary.
pub(crate) fn project_runtime_to_workspace_ports(runtime: &Rc<AppRuntime>) -> WorkspacePorts {
    let host = cbx_client::Host::new(Rc::clone(runtime) as Rc<dyn HostPorts>);
    let history_runtime = Rc::clone(runtime);
    let history = Rc::new(move || {
        let host = cbx_client::Host::new(Rc::clone(&history_runtime) as Rc<dyn HostPorts>);
        let data = host.data_port();
        let maint = host.settings_capability().maintenance();
        let maint_rebuild = Arc::clone(&maint);
        let maint_reclaim = Arc::clone(&maint);
        let maint_clear = Arc::clone(&maint);

        HistoryPanelPorts {
            query: host.query_capability(),
            commands: host.command_capability(),
            vault: host.vault_capability(),
            capture: host.capture_port(),
            config: host.config_port(),
            sync: host.sync_port(),
            ocr: host.ocr_port(),
            updates: host.update_port(),
            shell: host.shell_port(),
            desktop: host.desktop(),
            backup_dir: Rc::new(move || data.backup_dir()),
            rebuild_projections: Arc::new(move || maint_rebuild.rebuild_projections()),
            reclaim_disk_space: Arc::new(move || maint_reclaim.reclaim_disk_space()),
            clear_unprotected: Arc::new(move || maint_clear.clear_unprotected()),
        }
    });
    let settings_runtime = Rc::clone(runtime);
    let settings = Rc::new(move || {
        let host = cbx_client::Host::new(Rc::clone(&settings_runtime) as Rc<dyn HostPorts>);
        let paste_for_settings = host.paste_port();
        SettingsViewPorts {
            settings: host.settings_capability(),
            lifecycle: host.lifecycle_capability(),
            desktop: host.desktop(),
            copy: Rc::clone(&paste_for_settings) as Rc<dyn PreviewCopyPort>,
            reconcile_paste_queue: Rc::new(move || paste_for_settings.reconcile_paste_queue()),
        }
    });
    WorkspacePorts {
        config: host.config_port(),
        capture: host.capture_port(),
        paste: host.paste_port(),
        sync: host.sync_port(),
        query: host.query_capability(),
        lifecycle: host.lifecycle_capability(),
        desktop: host.desktop(),
        history,
        settings,
    }
}

/// Projects the single host [`AppRuntime`] into a narrow [`ShellControllerPorts`] bundle at the
/// composition-root boundary so the running controller holds no concrete runtime reference.
pub(crate) fn project_runtime_to_shell_ports(runtime: Rc<AppRuntime>) -> ShellControllerPorts {
    let workspace = project_runtime_to_workspace_ports(&runtime);
    let host = cbx_client::Host::new(Rc::clone(&runtime) as Rc<dyn HostPorts>);
    let platform = Arc::clone(&runtime.platform);
    let paste = host.paste_port();
    let copy = Rc::clone(&paste) as Rc<dyn PreviewCopyPort>;
    let view_ports = ShellViewPorts::new(
        host.preview_capability(),
        host.capture_port(),
        Rc::clone(&paste),
        host.ocr_port(),
        Arc::clone(&platform),
    );
    let control: Rc<dyn ShellControlPort> = runtime;
    ShellControllerPorts {
        control,
        config: host.config_port(),
        capture: host.capture_port(),
        paste,
        copy,
        sync: host.sync_port(),
        data: host.data_port(),
        query: host.query_capability(),
        lifecycle: host.lifecycle_capability(),
        desktop: host.desktop(),
        platform,
        workspace,
        view_ports,
    }
}

#[cfg(feature = "perf-probe")]
pub(crate) fn bootstrap_probe_host(
    directory: &cbx_host::perf_probe::PerfProbeDirectory,
    options: cbx_host::perf_probe::PerfProbeHostOptions,
    stage: crate::perf_probe_args::options::Stage,
) -> Result<crate::perf_probe::ProbeHost, cbx_domain::ClipboardXError> {
    use crate::perf_probe_args::options::Stage;

    let runtime = AppRuntime::bootstrap_perf_probe(directory, options)?;
    let (workspace, shell) = match stage {
        Stage::HCapsuleOff | Stage::HCapsuleOn => (
            None,
            Some(project_runtime_to_shell_ports(Rc::clone(&runtime))),
        ),
        Stage::E
        | Stage::F
        | Stage::FSearch
        | Stage::FWake
        | Stage::GGlyph
        | Stage::GImageBaseline
        | Stage::GImage
        | Stage::GPreview
        | Stage::HRetain
        | Stage::HDestroy
        | Stage::HRebuild => (Some(project_runtime_to_workspace_ports(&runtime)), None),
        Stage::A
        | Stage::BStorage
        | Stage::BIndex
        | Stage::BEmpty
        | Stage::B40
        | Stage::B51
        | Stage::CListener
        | Stage::CTray
        | Stage::CBoth
        | Stage::D => (None, None),
    };
    Ok(crate::perf_probe::ProbeHost {
        platform: Arc::clone(&runtime.platform),
        workspace,
        shell,
        reclaim: Box::new({
            let runtime = Rc::clone(&runtime);
            move || runtime.reclaim_storage_memory()
        }),
        create_tray: Box::new({
            let runtime = Rc::clone(&runtime);
            move || runtime.ensure_tray_created() && runtime.has_tray()
        }),
        shutdown: Box::new(move || runtime.shutdown_gracefully()),
    })
}

/// Focus loss right after launch is the launcher handing over the foreground, not the user.
const STARTUP_BLUR_SUPPRESS_MS: u64 = 400;
use crate::smoke::{parse_smoke_launch_config, run_smoke_test};

impl ShellController {
    /// Launches the event-driven wakeup pump, opens the initial floating panel (or parks quietly
    /// in capsule/tray standby when `--minimized` is requested at OS login), and reconciles
    /// initial one-shot deadlines and on-demand OS observers once.
    /// `initial_settings_tab` (from `--open-settings <tab>`) opens that settings tab directly.
    pub(crate) fn start(
        controller: &Rc<RefCell<Self>>,
        start_minimized: bool,
        initial_settings_tab: Option<SettingsTab>,
        cx: &mut App,
        complete: impl FnOnce(bool) + 'static,
    ) {
        Self::spawn_wakeup_pump(controller, cx);
        Self::start_surface(
            controller,
            start_minimized,
            initial_settings_tab,
            cx,
            complete,
        );
    }

    pub(crate) fn start_surface(
        controller: &Rc<RefCell<Self>>,
        start_minimized: bool,
        initial_settings_tab: Option<SettingsTab>,
        cx: &mut App,
        complete: impl FnOnce(bool) + 'static,
    ) {
        Self::open_initial_surface(controller, start_minimized, initial_settings_tab, cx);
        let mut shell = controller.borrow_mut();
        // A tray-only launch has no window task. All other launches need a mounted workspace.
        let tray_only = start_minimized
            && initial_settings_tab.is_none()
            && effective_blur_behavior(&shell.ports.config().snapshot_config())
                != WindowBlurBehavior::DockRightCapsule;
        let pending = shell.main_window_opening;
        shell.drain_and_reconcile(cx);
        if pending {
            shell.initial_window_result = Some(Box::new(complete));
        } else {
            let ready = tray_only || shell.active_window.is_some();
            drop(shell);
            complete(ready);
        }
    }

    /// Test helper creating a controller from a concrete runtime via the startup projection.
    #[cfg(test)]
    pub(crate) fn build(runtime: Rc<AppRuntime>, cx: &mut App) -> Rc<RefCell<Self>> {
        Self::build_with_ports(project_runtime_to_shell_ports(runtime), cx)
    }

    /// Creates the controller solely from narrow capability ports without any concrete runtime,
    /// enabling deterministic headless controller testing with minimal fakes.
    pub(crate) fn build_with_ports(ports: ShellControllerPorts, cx: &mut App) -> Rc<RefCell<Self>> {
        install_window_selection_copy_handler(&ports.copy);
        let (action_tx, action_rx) = mpsc::channel();
        let (tray_menu_tx, tray_menu_rx) = mpsc::channel();
        let (pin_close_tx, pin_close_rx) = mpsc::channel();
        let (dataset, vault, _) = ports.query().live_epochs();
        let controller = Rc::new(RefCell::new(Self {
            weak_self: Weak::new(),
            ports,
            active_window: None,
            main_native_handle: None,
            main_window_hidden: false,
            main_window_opening: false,
            initial_window_result: None,
            pending_open_target: (None, None),
            pending_open_standby: false,
            tray_menu_window: None,
            tray_menu_native_handle: None,
            tray_menu_opening: false,
            tray_menu_gen: Rc::new(Cell::new(0)),
            context_popup_window: None,
            context_popup_native_handle: None,
            context_popup_opening: false,
            context_popup_non_activating: false,
            context_popup_gen: Rc::new(Cell::new(0)),
            context_hover_tracker: ExternalContextHoverTracker::new(),
            context_hovered_preview_req: None,
            color_loupe_window: None,
            color_loupe_native_handle: None,
            color_loupe_opening: false,
            color_loupe_gen: Rc::new(Cell::new(0)),
            hover_preview_window: None,
            hover_preview_native_handle: None,
            hover_preview_opening: false,
            hover_preview_visible: false,
            hover_preview_active_target: None,
            hover_preview_last_req: None,
            hover_preview_last_shown_at: None,
            hover_preview_pending: None,
            hover_preview_aim_deferred: false,
            hover_preview_leave_at: None,
            hover_preview_keyboard_pinned: false,
            hover_aim: HoverAimTracker::new(),
            action_rx,
            action_tx,
            tray_menu_rx,
            tray_menu_tx,
            pin_stickers: Vec::new(),
            pin_sticker_seq: 0,
            pin_sticker_loads: Default::default(),
            pin_close_rx,
            pin_close_tx,
            wake_drain: Rc::new(|| {}),
            remote_wake: None,
            capability_changes: None,
            focus: ShellFocusPolicy::new(focus_policy_caps(), Instant::now()),
            focus_facts: None,
            focus_queue: VecDeque::from([(
                Instant::now(),
                FocusInput::BlurSuppressedUntil(
                    Instant::now() + Duration::from_millis(STARTUP_BLUR_SUPPRESS_MS),
                ),
            )]),
            focus_dirty: true,
            focus_pumping: false,
            focus_wake: None,
            pointer_watch_armed: false,
            pointer_motion_watch_armed: false,
            hotkey_release_watch: None,
            hotkey_release_watch_seq: 1,
            queue_release: None,
            deadlines: crate::deadline_timers::DeadlineTimers::default(),
            awaiting_initial_focus: false,
            deferred_editor_probe: None,
            view_session: Rc::new(Cell::new(0)),
            input: InputSession::new(SessionPolicy {
                passive_capture: cbx_ui_core::platform_bridge::static_capabilities()
                    .supports_passive_overlay_key_hook(),
                foreground_window_capture: cbx_ui_core::platform_bridge::static_capabilities()
                    .foreground_window_capture,
            }),
            pending_capsule_expand: None,
            passive_epoch: 0,
            paste_decision: None,
            suppress_focus_expand_until: None,
            quiet_idle_since: None,
            standby_background_dirty_since: None,
            idle_reclaim_tier: IdleReclaimTier::Active,
            startup_trim_at: Some(Instant::now() + Duration::from_millis(450)),
            tray_retry: TrayRetryState::new(),
            last_tray_ignore_next_armed: false,
            capsule_hidden_for_fullscreen: false,
            fullscreen_watch_armed: false,
            last_fullscreen_active: false,
            last_applied_topmost: None,
            window_bounds_gen: Rc::new(Cell::new(0)),
            window_focus_gen: Rc::new(Cell::new(0)),
            hover_op_gen: Rc::new(Cell::new(0)),
            mouse_hold_fsm: MouseHoldTriggerFsm::new(),
            last_vault_epochs: (dataset, vault),
            reconcile_count: 0,
            machine: ShellMachine::new(),
        }));
        controller.borrow_mut().weak_self = Rc::downgrade(&controller);

        let async_app = cx.to_async();
        let wake_ctrl = Rc::downgrade(&controller);
        let wake_pending = Rc::new(Cell::new(false));
        let wake_drain: Rc<dyn Fn()> = Rc::new(move || {
            if wake_pending.replace(true) {
                return;
            }
            let ctrl = wake_ctrl.clone();
            let flag = Rc::clone(&wake_pending);
            async_app
                .spawn(async move |cx| {
                    flag.set(false);
                    if let Some(ctrl) = ctrl.upgrade() {
                        cx.update(|cx| {
                            ctrl.borrow_mut().drain_and_reconcile(cx);
                        });
                    }
                })
                .detach();
        });
        controller.borrow_mut().wake_drain = wake_drain;
        controller
    }

    /// Wakes the controller from runtime and passive-overlay signals delivered off the UI thread.
    fn spawn_wakeup_pump(controller: &Rc<RefCell<Self>>, cx: &mut App) {
        let control_for_wake = Rc::clone(&controller.borrow().ports.control);
        let platform_for_wake = Arc::clone(&controller.borrow().ports.platform);
        use cbx_host::resident::{ResidentInbox, WakeReason};
        let mut inbox = ResidentInbox::default();
        let remote_wake = inbox.signal(WakeReason::Background);
        control_for_wake.set_ui_wakeup(Arc::clone(&remote_wake));
        controller
            .borrow_mut()
            .install_focus_event_sources(Arc::clone(&remote_wake));
        match crate::capability_events::CapabilityChangeWatch::subscribe(remote_wake, |sink| {
            platform_for_wake.watch_capability_changes(sink)
        }) {
            Ok(watch) => controller.borrow_mut().capability_changes = watch,
            Err(error) => tracing::warn!(%error, "desktop capability change subscription failed"),
        }
        platform_for_wake
            .input
            .set_passive_overlay_wakeup(Some(inbox.signal(WakeReason::Interaction)));
        let close = inbox.close_handle();
        cx.on_app_quit(move |_| {
            close();
            std::future::ready(())
        })
        .detach();
        let owner = Rc::clone(controller);
        cx.spawn(async move |cx| {
            inbox
                .run(|reason| {
                    cx.update(|cx| {
                        let mut shell = owner.borrow_mut();
                        if reason == WakeReason::Interaction {
                            let _ = shell.action_tx.send(ShellAction::WakeStandby);
                        }
                        shell.drain_and_reconcile(cx);
                    });
                })
                .await;
        })
        .detach();
    }

    /// Opens the first surface: a settings tab, the parked capsule for a minimized start, or
    /// the panel.
    pub(crate) fn open_initial_surface(
        controller: &Rc<RefCell<Self>>,
        start_minimized: bool,
        initial_settings_tab: Option<SettingsTab>,
        cx: &mut App,
    ) {
        if let Some(tab) = initial_settings_tab {
            controller.borrow_mut().show_settings_tab_inline(tab, cx);
        } else if start_minimized {
            let blur_mode =
                effective_blur_behavior(&controller.borrow().ports.config().snapshot_config());
            if blur_mode == WindowBlurBehavior::DockRightCapsule {
                controller.borrow_mut().park_initial_capsule_standby(cx);
            }
        } else {
            controller.borrow_mut().show_panel(cx);
        }
    }
}

/// Routes window-root text selection copies through the narrow clipboard copy port.
fn install_window_selection_copy_handler(copy_port: &Rc<dyn PreviewCopyPort>) {
    let weak_copy = Rc::downgrade(copy_port);
    cbx_ui_primitives::set_selection_copy_handler(Some(Rc::new(move |text: String| {
        if let Some(copy) = weak_copy.upgrade()
            && let Err(err) = copy
                .write_clipboard_with_copy_cue(&cbx_domain::ClipboardPayload::Text { plain: text })
        {
            tracing::warn!(error = %err, "window root selection copy failed");
        }
    })));
}

pub(crate) fn should_preinit_logging_for_cli(args: &[String]) -> bool {
    cbx_config::paths::cli_options(args).any(|(arg, _)| {
        !matches!(
            arg,
            "--data-dir"
                | "--minimized"
                | "--silent"
                | "--background"
                | "--toggle"
                | "--diagnose"
                | "--smoke-test"
                | cli::INSTALL_GNOME_EXTENSION_CLI_FLAG
                | cli::OPEN_SETTINGS_CLI_FLAG
        ) && !arg.starts_with("--data-dir=")
            && !arg.starts_with("--open-settings=")
    })
}

pub(crate) fn build_gpui_application() -> gpui_kit::Application {
    let app = gpui_kit::application()
        .with_assets(cbx_ui_primitives::AppAssets)
        .with_quit_mode(gpui_kit::QuitMode::Explicit);
    if cbx_ui_core::platform_bridge::should_remember_window_on_launch() {
        app.with_windowing(gpui_kit::WindowingRequest::Headless)
    } else {
        app
    }
}

/// Composition-root entry for the desktop binary: dispatches early CLI modes, enforces the
/// single-instance lock, and boots the GPUI event loop with the resolved runtime.
pub fn run_ui_binary(bin_name: &str) -> ExitCode {
    if std::env::args_os()
        .skip(1)
        .any(|arg| crate::perf_probe_args::is_probe_option(&arg))
    {
        #[cfg(feature = "perf-probe")]
        return crate::perf_probe::run(&std::env::args_os().skip(1).collect::<Vec<_>>());
        #[cfg(not(feature = "perf-probe"))]
        {
            eprintln!("ClipboardX performance probes are disabled in this build.");
            return ExitCode::FAILURE;
        }
    }
    let Some(cli_args) = launch::startup_args(bin_name) else {
        return ExitCode::SUCCESS;
    };

    if let Some(exit_code) = dispatch_early_cli_modes(&cli_args) {
        return exit_code;
    }

    let helper_log_guard = if should_preinit_logging_for_cli(&cli_args) {
        logging::init_logging()
    } else {
        None
    };
    let platform = global_platform_bundle();
    if let Some(exit_code) = handle_updater_cli_args(&cli_args, platform.system.as_ref()) {
        return exit_code;
    }

    let paste_slot = match launch::parse_cli_paste_slot_or_report(&cli_args) {
        Ok(slot) => slot,
        Err(code) => return code,
    };
    let toggle_requested = cli::has_flag(&cli_args, "--toggle");
    let start_minimized = cli::is_start_minimized_requested(&cli_args, toggle_requested);
    let initial_settings_tab = cli::parse_open_settings_arg(&cli_args);

    let instance_guard = match launch::acquire_or_wake(platform, toggle_requested, paste_slot) {
        launch::SingleInstanceAttempt::Acquired(guard) => guard,
        launch::SingleInstanceAttempt::SignaledExisting => return ExitCode::SUCCESS,
        launch::SingleInstanceAttempt::LockFailed => return ExitCode::FAILURE,
        launch::SingleInstanceAttempt::SignalFailed(err) => {
            let _ = writeln!(
                std::io::stderr(),
                "ClipboardX failed to deliver command to running instance: {err}"
            );
            return ExitCode::FAILURE;
        }
    };
    if paste_slot.is_some() {
        let _ = writeln!(
            std::io::stderr(),
            "ClipboardX is not running; start it first (e.g. `clipboardx --minimized`) before using --paste-slot"
        );
        return ExitCode::FAILURE;
    }

    let (paths, mut startup_guard) =
        match launch::prepare_startup_storage(launch::is_update_handoff_launch(&cli_args)) {
            Ok(prepared) => prepared,
            Err(err) => {
                let err_text = err.to_string();
                let _ = writeln!(
                    std::io::stderr(),
                    "ClipboardX failed to resolve data directory: {err_text}"
                );
                if !launch::is_update_handoff_launch(&cli_args)
                    && let Ok(fallback) =
                        AppPaths::resolve_for_os(platform.capabilities().os_kind(), |k| {
                            std::env::var_os(k)
                        })
                {
                    launch::present_bootstrap_failure_dialog(
                        platform.system.as_ref(),
                        &fallback,
                        &err_text,
                    );
                }
                return ExitCode::FAILURE;
            }
        };

    let log_guard = helper_log_guard.or_else(|| logging::init_logging_at(&paths.logs_dir));

    if startup_guard.should_abort_startup() {
        tracing::error!("invalid ClipboardX update startup request");
        return ExitCode::FAILURE;
    }

    let runtime = match AppRuntime::bootstrap_with_paths(paths.clone(), || {
        startup_guard
            .mark_opening_data()
            .map_err(cbx_domain::ClipboardXError::from)
    }) {
        Ok(rt) => rt,
        Err(err) => {
            let err_text = err.to_string();
            startup_guard.mark_startup_failed(&err_text);
            tracing::error!(error = %err, "ClipboardX runtime bootstrap failed");
            let _ = writeln!(std::io::stderr(), "ClipboardX failed to initialize: {err}");
            if !launch::is_update_handoff_launch(&cli_args) {
                launch::present_bootstrap_failure_dialog(
                    platform.system.as_ref(),
                    &paths,
                    &err_text,
                );
            }
            return ExitCode::FAILURE;
        }
    };

    let startup_guard = Rc::new(RefCell::new(startup_guard));
    let startup_guard_for_run = Rc::downgrade(&startup_guard);
    let runtime_for_shutdown = std::rc::Rc::clone(&runtime);

    tracing::info!(
        start_minimized,
        toggle_requested,
        "ClipboardX runtime initialized; starting GPUI event loop"
    );

    let manages_graphics =
        cbx_ui_core::platform_bridge::static_capabilities().supports_windowless_graphics_session();
    let preference = match runtime.snapshot_config().local.render_preference {
        cbx_domain::RenderPreference::Auto => None,
        cbx_domain::RenderPreference::Cpu => Some(false),
        cbx_domain::RenderPreference::Gpu => Some(true),
    };
    let display = Arc::clone(&runtime.platform.display);
    let application = build_gpui_application()
        .with_renderer_preference(preference, move || display.max_monitor_scale_factor());
    let application = if manages_graphics && start_minimized && initial_settings_tab.is_none() {
        application.with_windowing(gpui_kit::WindowingRequest::Headless)
    } else {
        application
    };
    application.run(move |cx| {
        if manages_graphics {
            crate::window_session::manage_windowless_session(
                cx,
                Arc::clone(&runtime.platform.window_frame),
            );
        }
        runtime.init_desktop_integrations();
        runtime.emit_startup_migration_toast_if_any();
        let controller =
            ShellController::build_with_ports(project_runtime_to_shell_ports(runtime), cx);
        ShellController::start(
            &controller,
            start_minimized,
            initial_settings_tab,
            cx,
            move |ready| {
                if let Some(owner) = startup_guard_for_run.upgrade() {
                    let mut guard = owner.borrow_mut();
                    if ready {
                        let recovery_notice = guard.take_recovery_notice();
                        launch::confirm_startup(&mut guard, &platform.system, recovery_notice);
                    } else {
                        guard.mark_startup_failed("initial window could not be opened");
                    }
                }
            },
        );
    });

    // Stop background workers and the single-writer engine BEFORE releasing the update session
    // lock, log handles, and OS single-instance lock so relaunch/migration sees zero open handles.
    runtime_for_shutdown.shutdown_gracefully();
    drop(runtime_for_shutdown);
    drop(startup_guard);
    drop(log_guard);
    drop(instance_guard);
    if let Err(err) = launch::relaunch_if_requested(&cli_args, platform.system.as_ref()) {
        let _ = writeln!(std::io::stderr(), "ClipboardX relaunch failed: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

/// Dispatches early CLI modes (one-shot updater/sync, companion bridge, smoke tests).
fn dispatch_early_cli_modes(cli_args: &[String]) -> Option<ExitCode> {
    if cli::has_flag(cli_args, cli::CHECK_UPDATE_ONCE_CLI_FLAG) {
        return Some(cbx_host::cli_ops::run_check_update_once());
    }
    if cli::has_flag(cli_args, cli::SYNC_WEBDAV_ONCE_CLI_FLAG) {
        return Some(cbx_host::cli_ops::run_sync_webdav_once(cli_args));
    }
    if cli::has_flag(cli_args, cli::INSTALL_GNOME_EXTENSION_CLI_FLAG) {
        return Some(launch::run_install_companion_bridge_cli());
    }

    let smoke_cfg = parse_smoke_launch_config(
        cli_args,
        std::env::var("CLIPBOARDX_SMOKE_TEST").ok().as_deref(),
        std::env::var("CLIPBOARDX_DATA_DIR").ok().as_deref(),
    );
    if smoke_cfg.enabled {
        return Some(run_smoke_test(smoke_cfg.data_dir));
    }
    None
}

#[cfg(test)]
mod tests {
    use cbx_domain::SingleInstanceWakeup;

    #[test]
    fn property_cli_values_never_change_launch_mode_or_relaunch_arguments() {
        for prefix in ["--data-dir", "--open-settings", "--"] {
            for value in [
                "--toggle",
                "--diagnose",
                "--smoke-test",
                "--start-macos-update",
                "--data-dir=wrong",
            ] {
                let args = ["cbx", prefix, value].map(String::from);
                assert!(!cbx_host::cli::has_flag(&args, value), "{args:?}");
                assert!(
                    !crate::smoke::parse_smoke_launch_config(&args, None, None).enabled,
                    "{args:?}"
                );
                assert!(
                    !cbx_host::launch::is_update_handoff_launch(&args),
                    "{args:?}"
                );
                let expected = if prefix == "--data-dir" {
                    &args[1..]
                } else {
                    &[]
                };
                assert_eq!(
                    cbx_host::launch::build_relaunch_args(&args),
                    expected,
                    "{args:?}"
                );
            }
        }
    }

    #[test]
    fn cli_wakeup_signal_and_helper_logging_heuristics_work() {
        assert_eq!(
            cbx_host::launch::wakeup_signal_kind(false, None),
            SingleInstanceWakeup::Wake
        );
        assert_eq!(
            cbx_host::launch::wakeup_signal_kind(true, None),
            SingleInstanceWakeup::Toggle
        );
        for slot in 1u8..=9 {
            assert_eq!(
                cbx_host::launch::wakeup_signal_kind(false, Some(slot)),
                SingleInstanceWakeup::PasteSlot(slot)
            );
            assert_eq!(
                cbx_host::launch::wakeup_signal_kind(true, Some(slot)),
                SingleInstanceWakeup::PasteSlot(slot)
            );
        }

        assert!(!super::should_preinit_logging_for_cli(&[
            "clipboardx".to_owned(),
            "--toggle".to_owned(),
        ]));
        assert!(!super::should_preinit_logging_for_cli(&[
            "clipboardx".to_owned(),
            "--minimized".to_owned(),
        ]));
        assert!(!super::should_preinit_logging_for_cli(&[
            "clipboardx".to_owned(),
            "--diagnose".to_owned(),
        ]));
        assert!(cbx_host::cli::has_flag(
            &["clipboardx".to_owned(), "--diagnose".to_owned(),],
            "--diagnose"
        ));
        assert!(!cbx_host::cli::has_flag(
            &["clipboardx".to_owned(), "--toggle".to_owned(),],
            "--diagnose"
        ));
        assert!(super::should_preinit_logging_for_cli(&[
            "clipboardx".to_owned(),
            "--install-macos-update".to_owned(),
        ]));
    }

    #[test]
    fn format_bootstrap_failure_dialog_includes_error_and_logs_dir() {
        let logs_dir = std::path::Path::new("/tmp/clipboardx/logs");
        let err = "keyring access denied by user";

        let (zh_title, zh_msg, zh_btn) =
            cbx_host::launch::format_bootstrap_failure_dialog("zh-CN", err, logs_dir);
        assert_ne!(zh_title, "app.startup_failed_title");
        assert!(zh_msg.contains(err), "zh message missing error: {zh_msg}");
        assert!(
            zh_msg.contains(&logs_dir.display().to_string()),
            "zh message missing logs_dir: {zh_msg}"
        );
        assert_eq!(zh_btn, "打开日志目录");

        let (en_title, en_msg, en_btn) =
            cbx_host::launch::format_bootstrap_failure_dialog("en-US", err, logs_dir);
        assert_ne!(en_title, "app.startup_failed_title");
        assert!(en_msg.contains(err), "en message missing error: {en_msg}");
        assert!(
            en_msg.contains(&logs_dir.display().to_string()),
            "en message missing logs_dir: {en_msg}"
        );
        assert_eq!(en_btn, "Open Logs Folder");
    }

    #[test]
    fn update_handoff_and_saved_locale_detection_work() {
        assert!(!cbx_host::launch::is_update_handoff_launch(&[
            "clipboardx".to_owned()
        ]));
        assert!(!cbx_host::launch::is_update_handoff_launch(&[
            "clipboardx".to_owned(),
            "--minimized".to_owned(),
        ]));
        assert!(cbx_host::launch::is_update_handoff_launch(&[
            "clipboardx".to_owned(),
            "--start-macos-update".to_owned(),
            "/Applications/Previous.app".to_owned(),
        ]));

        let temp_path = std::env::temp_dir().join(format!(
            "clipboardx_startup_locale_{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&temp_path);
        assert_eq!(cbx_host::launch::detect_saved_locale(&temp_path), "zh-CN");

        let write_ok = std::fs::write(&temp_path, "locale = \"en-US\" # preferred\n[retention]\n");
        assert!(write_ok.is_ok());
        assert_eq!(cbx_host::launch::detect_saved_locale(&temp_path), "en-US");
        let _ = std::fs::remove_file(&temp_path);
    }
}
