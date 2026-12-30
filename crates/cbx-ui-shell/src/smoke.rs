//! Native `--smoke-test` verification flow: isolated runtime bootstrap, tray exercise, and
//! hide/show plus full close/reopen window lifecycles on live native windows.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use cbx_config::AppPaths;
use cbx_domain::{CapturedClipboardEvent, ClipboardPayload, LayoutSpec, WindowRole};
use cbx_host::cli;
use cbx_host::launch;
use cbx_host::runtime::AppRuntime;
use cbx_platform_shared::NativeWindowHandle;
use cbx_ui_core::platform_bridge::{
    bind_gpui_frame_window_role, mount_borderless_window_root, window_options_for_role,
    window_shadow_margin,
};
use cbx_ui_primitives::{ensure_embedded_fonts_registered, init_gpui_kit_with_fonts};
use gpui_kit::{
    AnyWindowHandle, App, AppContext, Bounds, WindowBounds, WindowOptions, point, px, size,
};

use crate::AppWorkspaceView;
use crate::startup::build_gpui_application;

/// Parsed smoke-test launch intent from CLI flags and process environment overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmokeLaunchConfig {
    pub enabled: bool,
    pub data_dir: Option<PathBuf>,
}

/// Resolves whether the native smoke test was requested and which isolated data directory to use.
pub fn parse_smoke_launch_config(
    args: &[String],
    env_smoke: Option<&str>,
    env_data_dir: Option<&str>,
) -> SmokeLaunchConfig {
    let cli_smoke = cli::has_flag(args, "--smoke-test");
    let env_smoke_on = env_smoke.is_some_and(|v| {
        let trimmed = v.trim();
        trimmed == "1"
            || trimmed.eq_ignore_ascii_case("true")
            || trimmed.eq_ignore_ascii_case("yes")
    });

    let cli_data_dir = cbx_config::extract_cli_data_dir_arg(args);
    let data_dir = cli_data_dir.or_else(|| {
        env_data_dir
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    });

    SmokeLaunchConfig {
        enabled: cli_smoke || env_smoke_on,
        data_dir,
    }
}

/// Boots an isolated runtime and verifies tray, resident hide/show reuse, and full window
/// close/reopen lifecycles before reporting `CLIPBOARDX_SMOKE_OK` or a failure sentinel.
pub fn run_smoke_test(data_dir_override: Option<PathBuf>) -> ExitCode {
    let (data_dir, cleanup_guard) = launch::smoke_dir(data_dir_override, "clipboardx_smoke");
    let completed = launch::smoke_watchdog(
        "clipboardx-smoke-watchdog",
        25,
        "CLIPBOARDX_SMOKE_TIMEOUT: native startup smoke test did not finish within 25s",
    );

    let paths = AppPaths::from_root(data_dir);
    let runtime = match AppRuntime::bootstrap_smoke(paths) {
        Ok(rt) => rt,
        Err(err) => {
            completed.store(true, Ordering::Release);
            let _ = writeln!(std::io::stderr(), "CLIPBOARDX_SMOKE_BOOTSTRAP_ERR: {err}");
            return ExitCode::FAILURE;
        }
    };

    let smoke_event = smoke_test_event();
    if let Err(err) = runtime.history().ingest_event(smoke_event) {
        completed.store(true, Ordering::Release);
        runtime.shell().shutdown_gracefully();
        runtime.history().shutdown();
        let _ = writeln!(std::io::stderr(), "CLIPBOARDX_SMOKE_STORAGE_ERR: {err}");
        return ExitCode::FAILURE;
    }

    let completion = Rc::new(SmokeCompletion::default());
    let completion_in_app = Rc::clone(&completion);
    let completed_in_app = Arc::clone(&completed);

    build_gpui_application(false).run(move |cx| {
        init_gpui_kit_with_fonts(cx);

        let active_handle: Rc<RefCell<Option<AnyWindowHandle>>> = Rc::new(RefCell::new(None));
        let active_native: Rc<Cell<Option<NativeWindowHandle>>> = Rc::new(Cell::new(None));
        let finish: SmokeFinish = {
            let cleanup_guard = RefCell::new(Some(cleanup_guard));
            let completed = Arc::clone(&completed_in_app);
            let rt = Rc::clone(&runtime);
            let active_handle = Rc::clone(&active_handle);
            let active_native = Rc::clone(&active_native);
            Rc::new(move |cx: &mut App, verification| {
                let Some(passed) = completion_in_app.finish(
                    verification,
                    || {
                        let closed = close_smoke_window(cx, &rt, &active_handle, &active_native);
                        rt.shell().shutdown_gracefully();
                        rt.history().shutdown();
                        drop(cleanup_guard.borrow_mut().take());
                        closed
                    },
                    std::io::stdout(),
                    std::io::stderr(),
                ) else {
                    return;
                };
                completed.store(true, Ordering::Release);
                if !passed {
                    // AppKit can exit from quit without returning to the caller.
                    std::process::exit(1);
                }
                cx.quit();
            })
        };

        if runtime.shell().capabilities().uses_native_tray_menu {
            if !runtime.ensure_tray_created() {
                finish(cx, Err("native tray creation failed"));
                return;
            }
            let _ = runtime.capture().toggle_pause();
            let _ = runtime.capture().toggle_pause();
            runtime.capture().ignore_next_copy();
        }

        // Exercise both resident window hide/show reuse and full close -> async DestroyWindow -> reopen
        // lifecycles on live native windows.
        spawn_smoke_window_lifecycle(cx, &runtime, &finish, &active_handle, &active_native);
    });

    completed.store(true, Ordering::Release);
    if completion.0.get() == Some(true) {
        ExitCode::SUCCESS
    } else {
        let _ = writeln!(
            std::io::stderr(),
            "CLIPBOARDX_SMOKE_FAILED: GPUI application exited before window verification completed"
        );
        ExitCode::FAILURE
    }
}

/// Builds the deterministic text clipboard event ingested during the smoke test.
pub fn smoke_test_event() -> CapturedClipboardEvent {
    CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: "ClipboardX smoke check".to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some("SmokeTest".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: 1_700_000_000_000,
    }
}

/// Builds the borderless main window options used by both smoke-test window lifecycles.
pub fn smoke_window_options(compositor: &str) -> WindowOptions {
    let mut options = window_options_for_role(
        WindowRole::Main,
        WindowBounds::Windowed(Bounds::new(
            point(px(32.0), px(32.0)),
            size(px(680.0), px(420.0)),
        )),
        false,
        compositor,
    );
    // Smoke windows stay passive and fixed while exercising the role's native presentation.
    options.focus = false;
    options.is_movable = false;
    options.is_resizable = false;
    options
}

type SmokeVerification = Result<(), &'static str>;
type SmokeFinish = Rc<dyn Fn(&mut App, SmokeVerification)>;

#[derive(Default)]
struct SmokeCompletion(Cell<Option<bool>>);

impl SmokeCompletion {
    fn finish(
        &self,
        verification: SmokeVerification,
        cleanup: impl FnOnce() -> SmokeVerification,
        mut stdout: impl Write,
        mut stderr: impl Write,
    ) -> Option<bool> {
        if self.0.get().is_some() {
            return None;
        }
        self.0.set(Some(false));
        let cleaned = cleanup();
        let result = verification.and(cleaned).and_then(|()| {
            writeln!(stdout, "CLIPBOARDX_SMOKE_OK")
                .and_then(|()| stdout.flush())
                .map_err(|_| "could not write or flush the success marker")
        });
        if let Err(reason) = result {
            let _ = writeln!(stderr, "CLIPBOARDX_SMOKE_FAILED: {reason}");
        }
        let passed = result.is_ok();
        self.0.set(Some(passed));
        Some(passed)
    }
}

fn close_smoke_window(
    cx: &mut App,
    runtime: &AppRuntime,
    active_handle: &RefCell<Option<AnyWindowHandle>>,
    active_native: &Cell<Option<NativeWindowHandle>>,
) -> SmokeVerification {
    let active = active_handle.borrow_mut().take();
    let closed = active.is_none_or(|handle| {
        handle
            .update(cx, |_, window, _| window.remove_window())
            .is_ok()
    });
    if let Some(expected) = active_native.take() {
        runtime
            .platform
            .window_frame
            .unbind_window_role(WindowRole::Main, Some(expected));
    }
    if closed {
        Ok(())
    } else {
        Err("live smoke window could not be closed")
    }
}

fn spawn_smoke_window_lifecycle(
    cx: &mut App,
    runtime: &Rc<AppRuntime>,
    finish: &SmokeFinish,
    active_handle: &Rc<RefCell<Option<AnyWindowHandle>>>,
    active_native: &Rc<Cell<Option<NativeWindowHandle>>>,
) {
    let finish_cycle = Rc::clone(finish);
    let active_for_cycle = Rc::clone(active_handle);
    let native_for_cycle = Rc::clone(active_native);
    let rt_for_cycle = Rc::clone(runtime);
    let compositor = cx.compositor_name().to_owned();
    let hide_resident = runtime
        .shell()
        .capabilities()
        .supports_resident_window_visibility();
    cx.spawn(async move |cx| {
        let rt_first = Rc::clone(&rt_for_cycle);
        let native_first = Rc::clone(&native_for_cycle);
        let first_task = cx.update(|cx| {
            ensure_embedded_fonts_registered(cx);
            cx.open_window(smoke_window_options(&compositor), move |window, cx| {
                native_first.set(bind_gpui_frame_window_role(
                    &rt_first.platform,
                    WindowRole::Main,
                    window,
                ));
                let scale = window.scale_factor().max(0.5);
                rt_first
                    .platform
                    .window_frame
                    .configure_custom_shadow_window(
                        (window_shadow_margin() * scale).round() as i32,
                        (LayoutSpec::WINDOW_RADIUS * scale).round() as i32,
                    );
                let plat_first = Arc::clone(&rt_first.platform);
                let ports_first = crate::startup::project_runtime_to_workspace_ports(&rt_first);
                let view = cx.new(|cx| {
                    AppWorkspaceView::new_standalone_with_ports(ports_first, plat_first, window, cx)
                });
                mount_borderless_window_root(view, LayoutSpec::WINDOW_RADIUS, window, cx)
            })
        });

        let Ok(first_handle) = first_task.await else {
            cx.update(|cx| finish_cycle(cx, Err("initial window creation failed")));
            return;
        };
        *active_for_cycle.borrow_mut() = Some(first_handle.into());
        if native_for_cycle.get().is_none() {
            cx.update(|cx| finish_cycle(cx, Err("initial window has no native handle")));
            return;
        }
        let _ = rt_for_cycle
            .platform
            .window_frame
            .apply_main_window_visual_bounds(48, 48, 680, 420, None);

        cx.background_executor()
            .timer(Duration::from_millis(80))
            .await;
        if hide_resident {
            let frame = &rt_for_cycle.platform.window_frame;
            if !frame.set_main_window_visible(false) {
                cx.update(|cx| finish_cycle(cx, Err("resident window could not be hidden")));
                return;
            }
            cx.background_executor()
                .timer(Duration::from_millis(60))
                .await;
            if !frame.set_main_window_visible(true) {
                cx.update(|cx| finish_cycle(cx, Err("resident window could not be shown")));
                return;
            }
        }

        cx.background_executor()
            .timer(Duration::from_millis(80))
            .await;
        let closed = cx.update(|cx| {
            close_smoke_window(cx, &rt_for_cycle, &active_for_cycle, &native_for_cycle)
        });
        if closed.is_err() {
            cx.update(|cx| finish_cycle(cx, closed));
            return;
        }

        cx.background_executor()
            .timer(Duration::from_millis(160))
            .await;

        // Exercise the live allocator release paths (macOS `malloc_zone_pressure_relief(NULL, 0)`,
        // Linux `malloc_trim(0)`; the Windows heap needs no purge) before reopening a second
        // native window so any allocator or heap corruption fails CI immediately.
        rt_for_cycle.data().reclaim_storage_memory();
        rt_for_cycle.platform.system.trim_allocator_caches();

        let second_task = cx.update(|cx| {
            let rt_second = Rc::clone(&rt_for_cycle);
            let native_second = Rc::clone(&native_for_cycle);
            let comp = cx.compositor_name().to_owned();
            cx.open_window(smoke_window_options(&comp), move |window, cx| {
                native_second.set(bind_gpui_frame_window_role(
                    &rt_second.platform,
                    WindowRole::Main,
                    window,
                ));
                let scale = window.scale_factor().max(0.5);
                rt_second
                    .platform
                    .window_frame
                    .configure_custom_shadow_window(
                        (window_shadow_margin() * scale).round() as i32,
                        (LayoutSpec::WINDOW_RADIUS * scale).round() as i32,
                    );
                let plat_second = Arc::clone(&rt_second.platform);
                let ports_second = crate::startup::project_runtime_to_workspace_ports(&rt_second);
                let view = cx.new(|cx| {
                    AppWorkspaceView::new_standalone_with_ports(
                        ports_second,
                        plat_second,
                        window,
                        cx,
                    )
                });
                mount_borderless_window_root(view, LayoutSpec::WINDOW_RADIUS, window, cx)
            })
        });

        let Ok(second_handle) = second_task.await else {
            cx.update(|cx| finish_cycle(cx, Err("reopened window creation failed")));
            return;
        };
        let any_second: AnyWindowHandle = second_handle.into();
        *active_for_cycle.borrow_mut() = Some(any_second);
        if native_for_cycle.get().is_none() {
            cx.update(|cx| finish_cycle(cx, Err("reopened window has no native handle")));
            return;
        }

        let drawn = cx.update(|cx| {
            any_second.update(cx, |_, window, cx| {
                // A passive window may not receive a display-link callback. Exercise GPUI's
                // real draw pipeline on the live native surface before requesting presentation.
                window.refresh();
                window.draw(cx).clear(cx);
                window.refresh();
            })
        });
        if drawn.is_err() {
            cx.update(|cx| finish_cycle(cx, Err("could not draw reopened native window")));
            return;
        }
        cx.background_executor()
            .timer(Duration::from_millis(80))
            .await;
        cx.update(|cx| finish_cycle(cx, Ok(())));
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        SmokeCompletion, parse_smoke_launch_config, smoke_test_event, smoke_window_options,
    };
    use crate::startup::should_preinit_logging_for_cli;
    use cbx_domain::ClipboardPayload;
    use cbx_host::{cli, launch};

    #[test]
    fn smoke_marker_is_emitted_once_after_verification_and_cleanup() {
        let completion = SmokeCompletion::default();
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            completion.finish(Ok(()), || Ok(()), &mut out, &mut err),
            Some(true)
        );
        assert_eq!(
            completion.finish(
                Err("late timeout"),
                || panic!("cleanup already ran"),
                &mut out,
                &mut err
            ),
            None
        );
        assert_eq!(out, b"CLIPBOARDX_SMOKE_OK\n");
        assert!(err.is_empty());
    }

    #[test]
    fn smoke_verification_or_cleanup_failure_prevents_success_marker() {
        for (verification, cleanup) in [
            (Err("reopened window creation failed"), Ok(())),
            (Err("could not draw reopened native window"), Ok(())),
            (Ok(()), Err("live smoke window could not be closed")),
        ] {
            let completion = SmokeCompletion::default();
            let mut out = Vec::new();
            let mut err = Vec::new();
            let mut cleanup_ran = false;
            assert_eq!(
                completion.finish(
                    verification,
                    || {
                        cleanup_ran = true;
                        cleanup
                    },
                    &mut out,
                    &mut err
                ),
                Some(false)
            );
            assert!(cleanup_ran);
            assert_eq!(
                completion.finish(Ok(()), || Ok(()), &mut out, &mut err),
                None
            );
            assert!(out.is_empty());
            assert!(err.starts_with(b"CLIPBOARDX_SMOKE_FAILED"));
        }
    }

    #[test]
    fn smoke_launch_config_parses_cli_and_env_overrides() {
        let disabled = parse_smoke_launch_config(&["clipboardx".to_owned()], None, None);
        assert!(!disabled.enabled);
        assert!(disabled.data_dir.is_none());

        let cli = parse_smoke_launch_config(
            &[
                "clipboardx".to_owned(),
                "--smoke-test".to_owned(),
                "--data-dir".to_owned(),
                "/tmp/cbx-smoke".to_owned(),
            ],
            None,
            None,
        );
        assert!(cli.enabled);
        assert_eq!(cli.data_dir, Some(PathBuf::from("/tmp/cbx-smoke")));

        let env_cfg = parse_smoke_launch_config(
            &["clipboardx".to_owned()],
            Some("1"),
            Some("/tmp/env-smoke"),
        );
        assert!(env_cfg.enabled);
        assert_eq!(env_cfg.data_dir, Some(PathBuf::from("/tmp/env-smoke")));

        assert!(!should_preinit_logging_for_cli(&[
            "clipboardx".to_owned(),
            "--smoke-test".to_owned(),
            "--data-dir=/tmp/cbx".to_owned(),
        ]));
        assert!(!should_preinit_logging_for_cli(&[
            "clipboardx".to_owned(),
            "--data-dir".to_owned(),
            "/tmp/cbx".to_owned(),
            "--minimized".to_owned(),
        ]));
        assert_eq!(
            launch::build_relaunch_args(&[
                "clipboardx".to_owned(),
                "--minimized".to_owned(),
                "--data-dir".to_owned(),
                "/mnt/d/cbx".to_owned(),
                "--toggle".to_owned(),
            ]),
            vec!["--data-dir".to_owned(), "/mnt/d/cbx".to_owned()]
        );
    }

    #[test]
    fn smoke_launch_config_env_truthiness_and_data_dir_precedence_are_bounded() {
        for enabled in ["1", "true", "TRUE", "yes", "Yes", " true "] {
            let cfg = parse_smoke_launch_config(&["clipboardx".to_owned()], Some(enabled), None);
            assert!(cfg.enabled, "env value `{enabled}` must enable smoke mode");
        }
        for disabled in ["", "0", "false", "no", "on", "  ", "2"] {
            let cfg = parse_smoke_launch_config(&["clipboardx".to_owned()], Some(disabled), None);
            assert!(
                !cfg.enabled,
                "env value `{disabled}` must not enable smoke mode"
            );
        }

        // CLI `--data-dir` takes precedence over the environment override.
        let both = parse_smoke_launch_config(
            &[
                "clipboardx".to_owned(),
                "--data-dir".to_owned(),
                "/tmp/cli-dir".to_owned(),
            ],
            None,
            Some("/tmp/env-dir"),
        );
        assert!(!both.enabled);
        assert_eq!(both.data_dir, Some(PathBuf::from("/tmp/cli-dir")));

        // Blank environment data dir is ignored instead of creating an empty path.
        let blank_env =
            parse_smoke_launch_config(&["clipboardx".to_owned()], Some("true"), Some("   "));
        assert!(blank_env.enabled);
        assert!(blank_env.data_dir.is_none());

        // A positional value bound to `--data-dir` is never treated as a launch mode flag.
        let positional = parse_smoke_launch_config(
            &[
                "clipboardx".to_owned(),
                "--data-dir".to_owned(),
                "--smoke-test".to_owned(),
            ],
            None,
            None,
        );
        assert!(
            !positional.enabled,
            "`--smoke-test` bound as the `--data-dir` value must not enable smoke mode"
        );
        assert_eq!(positional.data_dir, Some(PathBuf::from("--smoke-test")));
        assert!(!cli::has_flag(
            &[
                "clipboardx".to_owned(),
                "--data-dir".to_owned(),
                "--smoke-test".to_owned(),
            ],
            "--smoke-test"
        ));
    }

    #[test]
    fn smoke_probe_event_is_deterministic_text_payload() {
        let event = smoke_test_event();
        assert_eq!(
            event.payload,
            ClipboardPayload::Text {
                plain: "ClipboardX smoke check".to_owned(),
            }
        );
        assert!(event.native_formats.is_empty());
        assert_eq!(event.source_app_name.as_deref(), Some("SmokeTest"));
        assert!(event.source_app_id.is_none());
        assert!(event.source_window_title.is_none());
        assert_eq!(event.captured_at_ms, 1_700_000_000_000);
    }

    #[test]
    fn smoke_window_options_stay_borderless_fixed_and_wayland_role_tagged() {
        let wayland = smoke_window_options("Wayland");
        assert_eq!(
            wayland.app_id,
            Some(cbx_domain::WAYLAND_DESKTOP_APP_ID.to_owned())
        );
        assert!(!wayland.focus);
        assert!(wayland.show);
        assert!(!wayland.is_movable && !wayland.is_resizable && !wayland.is_minimizable);

        let x11 = smoke_window_options("X11");
        assert_eq!(x11.app_id, None);
    }
}
