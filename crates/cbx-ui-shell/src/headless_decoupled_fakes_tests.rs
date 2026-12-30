//! Minimal in-memory fake-port tests covering TrayMenuView, ColorLoupePopupView,
//! VaultUiState, SettingsView, HistoryPanel, AppWorkspaceView, and ShellController
//! with zero `AppRuntime`, zero `Host`, zero `HostPorts`, and zero SQLite.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use cbx_domain::{AppConfig, HotkeyEventKind, RgbColor, ScreenPixelGrid, ScreenRect, SettingsTab};
use cbx_ipc::host::{HotkeyTriggerDecision, UiEvent};
use cbx_ui_core::image_registry::ImageRegistry;
use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
use cbx_ui_core::view_ports::{ColorLoupePort, TrayMenuPort};
use cbx_ui_history::{HistoryPanel, PanelRequest};
use cbx_ui_settings::SettingsView;
use cbx_ui_vault::VaultUiState;
use gpui_kit::{
    Context, Entity, Render, TestAppContext, VisualTestContext, Window, prelude::*, px, size,
};

use crate::color_loupe::{ColorLoupeOutcome, ColorLoupePopupView};
use crate::headless_decoupled_fakes_support::{build_fake_bundles, sample_clip_summary};
use crate::tray_menu::{TrayMenuCommand, TrayMenuView};
use crate::{ActivePage, AppWorkspaceView, ShellController};

#[gpui_kit::test]
fn queue_failure_does_not_open_panel_or_duplicate_host_feedback(cx: &mut TestAppContext) {
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let (fake, _, ports) = build_fake_bundles(Vec::new());
    let controller = cx.update(|cx| ShellController::build_with_ports(ports, cx));
    fake.trace.fail_queue.set(true);
    cx.update(|cx| controller.borrow_mut().trigger_advance_paste_queue(cx));
    let shell = controller.borrow();
    assert!(shell.active_window.is_none() && !shell.main_window_opening);
    assert_eq!(
        shell.ports.shell().take_pending_toast().as_deref(),
        Some("synthetic queue failure")
    );
    assert_eq!(shell.ports.shell().take_pending_toast(), None);
}

#[gpui_kit::test]
fn stale_paste_callback_in_same_session_has_no_focus_or_window_side_effects(
    cx: &mut TestAppContext,
) {
    use cbx_ipc::host::PasteHandoff;

    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let (fake, _, ports) = build_fake_bundles(Vec::new());
    let controller = cx.update(|cx| ShellController::build_with_ports(ports, cx));
    let target = Some(cbx_domain::ForegroundWindowToken(100));
    let session = {
        let mut shell = controller.borrow_mut();
        shell.input = cbx_shell_fsm::InputSession::new(cbx_shell_fsm::SessionPolicy {
            passive_capture: false,
            foreground_window_capture: true,
        });
        shell.input.step(cbx_shell_fsm::InputEvent::Summon {
            kind: cbx_shell_fsm::SummonKind::Passive,
            anchor: target,
        });
        let session = shell.input.current_session();
        shell
            .input
            .step(cbx_shell_fsm::InputEvent::Shown { session });
        session
    };
    let previous = PasteHandoff {
        session,
        request: Some(1),
        target,
        watermark: 2,
    };
    let current = PasteHandoff {
        session,
        request: Some(2),
        target,
        watermark: 3,
    };
    fake.trace.paste_handoff.set(current);
    let phase = controller.borrow().input.phase();

    cx.update(|cx| controller.borrow_mut().handle_after_paste(previous, cx));
    assert_eq!(controller.borrow().input.phase(), phase);
    assert_eq!(fake.trace.foreground_restores.get(), 0);
    assert_eq!(fake.trace.trigger_hidden.get(), 0);
    assert!(fake.trace.dispatched_paste.borrow().is_empty());
    assert_eq!(*fake.trace.discarded_paste.borrow(), [previous]);

    fake.trace
        .foreground_target
        .set(Some(cbx_domain::ForegroundWindowToken(200)));
    cx.update(|cx| controller.borrow_mut().handle_after_paste(current, cx));
    assert_eq!(fake.trace.foreground_restores.get(), 0);
    assert_eq!(*fake.trace.discarded_paste.borrow(), [previous, current]);
    assert!(fake.trace.dispatched_paste.borrow().is_empty());

    fake.trace.foreground_target.set(target);
    cx.update(|cx| controller.borrow_mut().handle_after_paste(current, cx));
    assert_eq!(fake.trace.foreground_restores.get(), 1);
    assert_eq!(*fake.trace.dispatched_paste.borrow(), [current]);
    assert_eq!(*fake.trace.restored_paste_targets.borrow(), [target]);

    let copy_only = PasteHandoff {
        session,
        watermark: current.watermark,
        ..PasteHandoff::default()
    };
    fake.trace.paste_handoff.set(copy_only);
    let late_pin = PasteHandoff {
        watermark: previous.watermark,
        ..copy_only
    };
    cx.update(|cx| controller.borrow_mut().handle_after_paste(late_pin, cx));
    assert_eq!(fake.trace.foreground_restores.get(), 1);
    cx.update(|cx| controller.borrow_mut().handle_after_paste(copy_only, cx));
    assert_eq!(fake.trace.foreground_restores.get(), 2);
    assert_eq!(*fake.trace.dispatched_paste.borrow(), [current]);

    controller.borrow_mut().input =
        cbx_shell_fsm::InputSession::new(cbx_shell_fsm::SessionPolicy {
            passive_capture: false,
            foreground_window_capture: false,
        });
    let untracked = PasteHandoff {
        session: 0,
        request: Some(3),
        target,
        watermark: 4,
    };
    fake.trace.paste_handoff.set(untracked);
    cx.update(|cx| controller.borrow_mut().handle_after_paste(untracked, cx));
    assert_eq!(*fake.trace.dispatched_paste.borrow(), [current, untracked]);
    assert_eq!(
        *fake.trace.restored_paste_targets.borrow(),
        [target, target]
    );
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_visible_settings_refresh_after_permission_changes(cx: &mut TestAppContext) {
    struct OtherWindow;
    impl Render for OtherWindow {
        fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
            gpui_kit::div()
        }
    }

    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let (fake, _, ports) = build_fake_bundles(Vec::new());
    let capabilities = cbx_domain::PlatformCapabilities::macos_cocoa;
    *fake.capabilities.borrow_mut() = capabilities(false);
    let workspace_view = Rc::new(RefCell::new(None));
    let view_slot = Rc::clone(&workspace_view);
    let workspace = cx.open_window(size(px(820.0), px(580.0)), move |window, cx| {
        let view = cx.new(|cx| {
            AppWorkspaceView::new_standalone_with_ports(ports.workspace, ports.platform, window, cx)
        });
        view.update(cx, |view, cx| {
            view.open_settings(Some(SettingsTab::AboutUpdates), window, cx);
        });
        *view_slot.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let other = cx.open_window(size(px(200.0), px(120.0)), |_, _| OtherWindow);
    let mut workspace_context = VisualTestContext::from_window(workspace.into(), cx);
    let draw = |context: &mut VisualTestContext| {
        context.update(|window, cx| {
            let _ = window.draw(cx);
        });
        context
            .debug_bounds("capability-accessibility-hint")
            .is_some()
    };
    assert!(draw(&mut workspace_context));
    for granted in [true, false, true] {
        other
            .update(cx, |_, window, _| window.activate_window())
            .expect("activate second window");
        cx.run_until_parked();
        *fake.capabilities.borrow_mut() = capabilities(granted);
        workspace_context.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert_eq!(draw(&mut workspace_context), !granted);
    }
    *fake.capabilities.borrow_mut() = capabilities(false);
    let display = gpui_kit::DisplayId::new(44);
    cx.simulate_display_added(display, None);
    cx.run_until_parked();
    assert!(draw(&mut workspace_context));
    *fake.capabilities.borrow_mut() = capabilities(true);
    cx.simulate_display_removed(display);
    cx.run_until_parked();
    assert!(!draw(&mut workspace_context));

    let view = workspace_view.borrow().clone().expect("workspace view");
    let cached_settings = cx
        .read(|cx| view.read(cx).settings_view().cloned())
        .expect("settings view");
    workspace_context.update(|window, cx| {
        view.update(cx, |view, cx| view.exit_settings(window, cx));
    });
    other
        .update(cx, |_, window, _| window.activate_window())
        .expect("activate second window");
    cx.run_until_parked();
    *fake.capabilities.borrow_mut() = capabilities(false);
    workspace_context.update(|window, _| window.activate_window());
    cx.run_until_parked();
    workspace_context.update(|window, cx| {
        view.update(cx, |view, cx| {
            assert_eq!(view.page, ActivePage::History);
            view.open_settings(None, window, cx);
            assert_eq!(view.settings_view(), Some(&cached_settings));
        });
    });
    assert!(draw(&mut workspace_context));
}

#[gpui_kit::test]
fn fake_tray_menu_and_color_loupe_views_construct_and_render_without_runtime(
    cx: &mut TestAppContext,
) {
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);

    // 1. TrayMenuView driven solely by minimal TrayMenuPort fake.
    struct MinimalTrayFake {
        cfg: Arc<AppConfig>,
        paused: bool,
    }
    impl TrayMenuPort for MinimalTrayFake {
        fn snapshot_config(&self) -> Arc<AppConfig> {
            Arc::clone(&self.cfg)
        }
        fn is_paused(&self) -> bool {
            self.paused
        }
        fn is_ignore_next_copy_armed(&self) -> bool {
            true
        }
    }
    let actions = Rc::new(RefCell::new(Vec::<TrayMenuCommand>::new()));
    let act_cb = Rc::clone(&actions);
    let tray_port: Rc<dyn TrayMenuPort> = Rc::new(MinimalTrayFake {
        cfg: Arc::new(AppConfig::default()),
        paused: true,
    });
    let tray_win = cx.open_window(size(px(260.0), px(300.0)), move |window, cx| {
        let view = cx.new(|cx| {
            TrayMenuView::new(
                tray_port,
                Rc::new(move |cmd| act_cb.borrow_mut().push(cmd)),
                Rc::new(|| {}),
                Rc::new(|| {}),
                window,
                cx,
            )
        });
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let mut tray_vcx = VisualTestContext::from_window(tray_win.into(), cx);
    tray_vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(actions.borrow().is_empty());

    // 2. ColorLoupePopupView driven solely by minimal ColorLoupePort fake.
    struct MinimalLoupeFake {
        cfg: Arc<AppConfig>,
        samples: Cell<usize>,
    }
    impl ColorLoupePort for MinimalLoupeFake {
        fn snapshot_config(&self) -> Arc<AppConfig> {
            Arc::clone(&self.cfg)
        }
        fn is_left_mouse_button_down(&self) -> bool {
            false
        }
        fn is_any_mouse_button_down(&self) -> bool {
            false
        }
        fn sample_cursor_pixel_grid(&self, _radius: u32) -> Option<ScreenPixelGrid> {
            self.samples.set(self.samples.get() + 1);
            None
        }
        fn sample_screen_pixel_grid(
            &self,
            _x: i32,
            _y: i32,
            _radius: u32,
        ) -> Option<ScreenPixelGrid> {
            None
        }
        fn monitor_work_area_at(&self, _x: i32, _y: i32) -> Option<ScreenRect> {
            Some((0, 0, 1920, 1080))
        }
        fn monitor_scale_factor_at(&self, _x: i32, _y: i32) -> Option<f32> {
            Some(1.0)
        }
    }
    let loupe_outcomes = Rc::new(RefCell::new(Vec::<ColorLoupeOutcome>::new()));
    let loupe_cb = Rc::clone(&loupe_outcomes);
    let loupe_port: Rc<dyn ColorLoupePort> = Rc::new(MinimalLoupeFake {
        cfg: Arc::new(AppConfig::default()),
        samples: Cell::new(0),
    });
    let grid = ScreenPixelGrid {
        center_x: 100,
        center_y: 100,
        radius: 1,
        side_len: 3,
        pixels: vec![RgbColor::new(0x11, 0x22, 0x33); 9],
    };
    let loupe_win = cx.open_window(size(px(240.0), px(260.0)), move |window, cx| {
        let view = cx.new(|cx| {
            ColorLoupePopupView::new(
                loupe_port,
                grid,
                true,
                Rc::new(move |out| loupe_cb.borrow_mut().push(out)),
                window,
                cx,
            )
        });
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let mut loupe_vcx = VisualTestContext::from_window(loupe_win.into(), cx);
    loupe_vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(loupe_outcomes.borrow().is_empty());
}

#[gpui_kit::test]
fn fake_vault_ui_state_operates_standalone_without_runtime(cx: &mut TestAppContext) {
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);

    struct StandaloneVaultHost {
        vault_ui: VaultUiState,
        unlock_hits: usize,
        save_hits: usize,
    }
    impl Render for StandaloneVaultHost {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut Context<'_, Self>,
        ) -> impl IntoElement {
            gpui_kit::div()
        }
    }

    let slot: Rc<RefCell<Option<Entity<StandaloneVaultHost>>>> = Rc::new(RefCell::new(None));
    let cap = Rc::clone(&slot);
    let win = cx.open_window(size(px(400.0), px(300.0)), move |window, cx| {
        let view = cx.new(|cx| {
            let mut vault_ui = VaultUiState::default();
            assert!(vault_ui.inputs().is_none());
            vault_ui.mount(|| {
                cbx_ui_vault::VaultInputs::new(
                    window,
                    cx,
                    |_, _| {},
                    |this: &mut StandaloneVaultHost, _, _| this.unlock_hits += 1,
                    |this: &mut StandaloneVaultHost, _, _| this.save_hits += 1,
                )
            });
            vault_ui.mount(|| panic!("inputs mounted twice"));
            StandaloneVaultHost {
                vault_ui,
                unlock_hits: 0,
                save_hits: 0,
            }
        });
        *cap.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    let Some(host_view) = slot.borrow().clone() else {
        panic!("expected StandaloneVaultHost");
    };
    let field = vcx.update(|window, cx| {
        host_view.update(cx, |this, cx| {
            this.vault_ui.open_new(window, cx);
            assert!(this.vault_ui.editor_open);
            let field = this
                .vault_ui
                .inputs()
                .expect("mounted")
                .pass_input
                .downgrade();
            this.vault_ui.clear_sensitive_editor(window, cx);
            assert!(!this.vault_ui.editor_open);
            this.vault_ui = VaultUiState::default();
            field
        })
    });
    vcx.run_until_parked();
    assert!(field.upgrade().is_none());
}

#[gpui_kit::test]
fn fake_settings_history_workspace_and_shell_controller_operate_without_runtime(
    cx: &mut TestAppContext,
) {
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);

    let items = vec![
        sample_clip_summary(11, "alpha-fake-entry"),
        sample_clip_summary(12, "beta-fake-entry"),
    ];
    let (fake, bg, shell_ports) = build_fake_bundles(items);

    // 1. SettingsView driven solely by minimal SettingsViewPorts.
    let settings_ports = (shell_ports.workspace.settings)();
    let settings_slot: Rc<RefCell<Option<Entity<SettingsView>>>> = Rc::new(RefCell::new(None));
    let s_cap = Rc::clone(&settings_slot);
    let s_win = cx.open_window(size(px(820.0), px(580.0)), move |window, cx| {
        let view = cx.new(|cx| SettingsView::new(settings_ports, Rc::new(|_, _| {}), window, cx));
        *s_cap.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let mut s_vcx = VisualTestContext::from_window(s_win.into(), cx);
    let Some(s_view) = settings_slot.borrow().clone() else {
        panic!("expected SettingsView");
    };
    s_vcx.update(|window, cx| {
        s_view.update(cx, |v, cx| {
            v.select_tab(SettingsTab::StorageBackup, cx);
            v.refresh_active_tab_metrics();
            assert_eq!(v.active_tab, SettingsTab::StorageBackup);
        });
        let _ = window.draw(cx);
    });

    // 2. HistoryPanel driven solely by minimal HistoryPanelPorts.
    let history_ports = (shell_ports.workspace.history)();
    let history_images = Rc::new(ImageRegistry::new(
        shell_ports.query(),
        shell_ports.desktop(),
    ));
    let panel_reqs = Rc::new(RefCell::new(Vec::<PanelRequest>::new()));
    let req_cb = Rc::clone(&panel_reqs);
    let h_slot: Rc<RefCell<Option<Entity<HistoryPanel>>>> = Rc::new(RefCell::new(None));
    let h_cap = Rc::clone(&h_slot);
    let h_win = cx.open_window(size(px(760.0), px(520.0)), move |window, cx| {
        let view = cx.new(|cx| {
            HistoryPanel::new(
                history_ports,
                history_images,
                Rc::new(move |req| req_cb.borrow_mut().push(req)),
                window,
                cx,
            )
        });
        *h_cap.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let mut h_vcx = VisualTestContext::from_window(h_win.into(), cx);
    let Some(h_view) = h_slot.borrow().clone() else {
        panic!("expected HistoryPanel");
    };
    h_vcx.update(|window, cx| {
        h_view.update(cx, |panel, cx| {
            assert_eq!(panel.test_visible_row_count(), 2);
            panel.test_set_search_query("alpha", cx);
        });
        let _ = window.draw(cx);
    });
    h_vcx.run_until_parked();
    assert!(
        bg.query_requests
            .lock()
            .map(|g| g.iter().any(|q| q == "alpha"))
            .unwrap_or(false),
        "HistoryPanel search must dispatch through narrow HistoryQueryPort fake"
    );

    // 3. AppWorkspaceView driven solely by minimal WorkspacePorts.
    let mut ws_ports = shell_ports.workspace.clone();
    let builds = Rc::new(std::cell::Cell::new(0));
    let count = Rc::clone(&builds);
    let factory = ws_ports.settings;
    ws_ports.settings = Rc::new(move || {
        count.set(count.get() + 1);
        factory()
    });
    let ws_platform = Arc::clone(&shell_ports.platform);
    let ws_slot: Rc<RefCell<Option<Entity<AppWorkspaceView>>>> = Rc::new(RefCell::new(None));
    let ws_cap = Rc::clone(&ws_slot);
    let ws_win = cx.open_window(size(px(760.0), px(520.0)), move |window, cx| {
        let view = cx.new(|cx| {
            AppWorkspaceView::new_standalone_with_ports(ws_ports, ws_platform, window, cx)
        });
        *ws_cap.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let mut ws_vcx = VisualTestContext::from_window(ws_win.into(), cx);
    let Some(ws_view) = ws_slot.borrow().clone() else {
        panic!("expected AppWorkspaceView");
    };
    assert_eq!(builds.get(), 0);
    for expected in 1..=2 {
        let previous = ws_vcx.update(|window, cx| {
            ws_view.update(cx, |ws, cx| {
                assert!(ws.settings_view().is_none());
                ws.open_settings(None, window, cx);
                assert_eq!(ws.page, ActivePage::Settings);
                let previous = ws.ensure_settings_view(window, cx).downgrade();
                assert_eq!(builds.get(), expected);
                ws.exit_settings(window, cx);
                assert_eq!(ws.page, ActivePage::History);
                ws.reclaim_light_idle_caches(window, cx);
                previous
            })
        });
        ws_vcx.run_until_parked();
        assert!(previous.upgrade().is_none());
    }
    ws_vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 4. ShellController driven solely by minimal ShellControllerPorts (zero AppRuntime).
    let ctrl = cx.update(|cx| ShellController::build_with_ports(shell_ports, cx));
    fake.trace.queued_hotkey_ticks.borrow_mut().push_back((
        HotkeyEventKind::TogglePausePressed,
        HotkeyTriggerDecision::None,
    ));
    cx.update(|cx| ctrl.borrow_mut().drain_and_reconcile(cx));
    cx.run_until_parked();
    assert!(
        fake.trace.paused.get(),
        "ShellController must route hotkey pause toggle through narrow CapturePort"
    );
    assert!(
        fake.trace
            .ui_events_posted
            .borrow()
            .contains(&UiEvent::HistoryUpdated),
        "ShellController must emit UI update notification through narrow ShellPort"
    );

    // Trigger panel summon & explicit dismiss via ShellController fake control port.
    fake.trace.queued_hotkey_ticks.borrow_mut().push_back((
        HotkeyEventKind::TogglePanelPressed,
        HotkeyTriggerDecision::Show,
    ));
    cx.update(|cx| ctrl.borrow_mut().drain_and_reconcile(cx));
    cx.run_until_parked();
    assert!(
        fake.trace.trigger_shown.get() >= 1,
        "ShellController show must notify ShellControlPort::trigger_mark_shown"
    );
    assert!(
        bg.ui_visible
            .lock()
            .map(|g| g.contains(&true))
            .unwrap_or(false),
        "ShellController show must notify EngineLifecyclePort::set_ui_visible(true)"
    );

    cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
    cx.run_until_parked();
    assert!(
        fake.trace.trigger_hidden.get() >= 1,
        "ShellController hide_panel must notify ShellControlPort::trigger_mark_hidden"
    );
    assert!(
        bg.ui_visible
            .lock()
            .map(|g| g.contains(&false))
            .unwrap_or(false),
        "ShellController hide_panel must notify EngineLifecyclePort::set_ui_visible(false)"
    );
    assert!(
        cx.update(|cx| !ctrl.borrow().is_full_panel_visible(cx)),
        "ShellController hide_panel must leave the full panel hidden"
    );
    assert!(
        ctrl.borrow().main_window_hidden || ctrl.borrow().active_window.is_none(),
        "ShellController hide_panel must either hide the resident surface or drop it on fallback"
    );

    // Queue an explicit ShutdownAndRelaunch event and verify narrow ShellPort shutdown path.
    fake.trace
        .queued_ui_events
        .borrow_mut()
        .push_back(UiEvent::ShutdownAndRelaunch);
    cx.update(|cx| ctrl.borrow_mut().drain_and_reconcile(cx));
    assert!(
        fake.trace.shutdown_calls.get() >= 1,
        "ShellController shutdown event must invoke ShellPort::shutdown_gracefully"
    );
}

#[gpui_kit::test]
fn queued_input_from_previous_summon_cannot_mutate_reused_panel(cx: &mut TestAppContext) {
    use crate::ShellAction;
    use cbx_shell_fsm::{InputEvent, InputPhase, SummonKind};
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let (fake, _, ports) = build_fake_bundles(Vec::new());
    let controller = cx.update(|cx| ShellController::build_with_ports(ports, cx));
    let lifetime = Arc::new(());
    cx.update(|cx| {
        let mut shell = controller.borrow_mut();
        let show = |shell: &mut ShellController, cx: &mut gpui_kit::App| {
            shell.run_input(
                InputEvent::Summon {
                    kind: SummonKind::Active,
                    anchor: None,
                },
                cx,
            );
            let session = shell.input.current_session();
            shell.run_input(InputEvent::Shown { session }, cx);
            shell.run_input(
                InputEvent::OwnFocus {
                    session,
                    gained: true,
                },
                cx,
            );
            session
        };
        let a = show(&mut shell, cx);
        assert_eq!(shell.view_session.get(), a);
        let delayed = [
            ShellAction::WindowShown(a),
            ShellAction::ActivationSettled(a),
            ShellAction::FocusWake(std::time::Instant::now()),
            ShellAction::CapsuleExpandShown(7),
            ShellAction::Panel(
                Arc::downgrade(&lifetime),
                shell.view_session.get(),
                PanelRequest::ImeComposition(true),
            ),
            ShellAction::OwnFocusChanged(shell.view_session.get(), false),
            ShellAction::HideInput(shell.view_session.get()),
        ];
        shell.run_input(InputEvent::Hide, cx);
        assert_eq!(fake.trace.foreground_restores.get(), 1);
        let session = show(&mut shell, cx);
        assert_ne!(a, session);
        shell.pending_capsule_expand = Some((8, session));
        for action in delayed.into_iter().rev() {
            assert!(shell.action_tx.send(action).is_ok());
            shell.drain_pending_actions(cx);
            assert_eq!(shell.input.phase(), InputPhase::Editing { session });
            assert_eq!(shell.pending_capsule_expand, Some((8, session)));
            assert_eq!(fake.trace.foreground_restores.get(), 1);
        }
        for (composing, expected) in [
            (true, InputPhase::Composing { session }),
            (false, InputPhase::Editing { session }),
        ] {
            let current = ShellAction::Panel(
                Arc::downgrade(&lifetime),
                shell.view_session.get(),
                PanelRequest::ImeComposition(composing),
            );
            assert!(shell.action_tx.send(current).is_ok());
            shell.drain_pending_actions(cx);
            assert_eq!(shell.input.phase(), expected);
            if composing {
                for delayed in [
                    ShellAction::Panel(
                        Arc::downgrade(&lifetime),
                        a,
                        PanelRequest::ImeComposition(false),
                    ),
                    ShellAction::HideInput(a),
                    ShellAction::OwnFocusChanged(a, false),
                ] {
                    assert!(shell.action_tx.send(delayed).is_ok());
                }
                shell.drain_pending_actions(cx);
                assert_eq!(shell.input.phase(), expected);
                assert_eq!(fake.trace.foreground_restores.get(), 1);
            }
        }
    });
}

#[test]
fn partial_native_delivery_is_not_retried_after_session_replacement() {
    use cbx_domain::{ForegroundWindowToken, PassivePanelKeyEvent};
    use cbx_platform_shared::{DrainProgress, HeldKey, HeldVerdict, KeystrokeHandoffGate};
    use cbx_shell_fsm::{InputEffect, InputEvent, InputSession, SessionPolicy, SummonKind};
    let mut input = InputSession::new(SessionPolicy {
        passive_capture: true,
        foreground_window_capture: true,
    });
    let mut gate = KeystrokeHandoffGate::new();
    let key = |vk| HeldKey {
        vk,
        scan: 0,
        extended: false,
        key_up: false,
    };
    let summon = |id| InputEvent::Summon {
        kind: SummonKind::Passive,
        anchor: Some(ForegroundWindowToken(id)),
    };
    input.step(summon(1));
    let a = input.current_session();
    gate.begin(key(65));
    assert_eq!(gate.on_real_key(key(66)), HeldVerdict::Hold);
    input.step(InputEvent::PassiveKey {
        session: a,
        key: PassivePanelKeyEvent::TextInputHandoff,
    });
    input.step(InputEvent::OwnFocus {
        session: a,
        gained: true,
    });
    let effects = input.step(InputEvent::Shown { session: a });
    assert!(effects.contains(&InputEffect::FocusSearch { session: a }));
    let batch = gate.take_batch().unwrap();
    assert_eq!(batch, [key(65), key(66)]);
    let mut received = vec![(a, batch[0])];
    assert_eq!(
        gate.on_batch_injected(batch.len(), 1),
        DrainProgress::InFlight
    );
    assert_eq!(gate.on_real_key(key(67)), HeldVerdict::Hold);
    let hidden = input.step(InputEvent::Hide);
    assert!(matches!(
        hidden.first(),
        Some(InputEffect::DisarmPassiveCapture)
    ));
    gate.reset();
    assert_eq!(gate.on_replayed_key(), DrainProgress::Ignored);
    assert!(gate.take_batch().is_none());
    input.step(summon(2));
    let b = input.current_session();
    input.step(InputEvent::Shown { session: b });
    let snapshot = input.clone();
    for event in [
        InputEvent::PassiveKey {
            session: a,
            key: PassivePanelKeyEvent::TextInputSettled,
        },
        InputEvent::PassiveKey {
            session: a,
            key: PassivePanelKeyEvent::TypeToSearch('b'),
        },
        InputEvent::ImeStarted { session: a },
        InputEvent::OwnFocus {
            session: a,
            gained: true,
        },
        InputEvent::ActivationFailed { session: a },
        InputEvent::Shown { session: a },
    ] {
        assert!(input.step(event).is_empty());
        assert_eq!(input, snapshot);
    }
    gate.begin(key(68));
    let next = gate.take_batch().unwrap();
    received.extend(next.into_iter().map(|key| (input.current_session(), key)));
    assert_eq!(gate.on_replayed_key(), DrainProgress::Settled);
    assert!(!gate.is_engaged());
    assert_eq!(received, [(a, key(65)), (b, key(68))]);
}

#[gpui_kit::test]
fn reversing_capsule_collapse_cannot_restore_focus_over_the_reopened_panel(
    cx: &mut TestAppContext,
) {
    struct OwnFocus;
    impl cbx_platform::WindowFocusBackend for OwnFocus {
        fn is_own_process_foreground(&self) -> bool {
            true
        }
    }
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let (fake, _, ports) = build_fake_bundles(Vec::new());
    let mut platform = cbx_platform::PlatformBundle::detect();
    platform.window_focus = Arc::new(OwnFocus);
    let slot = Rc::new(RefCell::new(None));
    let capture = Rc::clone(&slot);
    let handle = cx.open_window(size(px(796.0), px(540.0)), move |window, cx| {
        let view = cx.new(|cx| {
            AppWorkspaceView::new_standalone_with_ports(
                ports.workspace,
                Arc::new(platform),
                window,
                cx,
            )
        });
        *capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = slot.borrow_mut().take().expect("workspace mounted");
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.update(|window, cx| {
        view.update(cx, |ws, cx| {
            ws.enter_mini_capsule_idle(window, cx);
            let closing = ws.geom_gen;
            ws.restore_full_panel(true, true, true, window, cx);
            assert_ne!(ws.geom_gen, closing);
        })
    });
    vcx.run_until_parked();
    assert_eq!(
        fake.trace.foreground_restores.get(),
        0,
        "stale focus restore"
    );
}

#[gpui_kit::test]
fn retired_context_popup_events_cannot_close_or_resize_the_next_menu(cx: &mut TestAppContext) {
    use crate::ShellAction;
    use cbx_shell_fsm::HoverCardRect;

    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let (_fake, _, ports) = build_fake_bundles(Vec::new());
    let controller = cx.update(|cx| ShellController::build_with_ports(ports, cx));
    cx.update(|cx| {
        let mut shell = controller.borrow_mut();
        let existing = HoverCardRect::from_i32(0, 0, 100, 100, false);
        let replacement = HoverCardRect::from_i32(200, 0, 300, 100, false);
        let old = shell.context_popup_gen.get();
        let pending = [
            ShellAction::ContextPopupCardResized(old, existing),
            ShellAction::ContextPopupDismissed(old),
            ShellAction::ContextPopupAction(
                old,
                cbx_ui_history::ContextMenuAction::OpenTextCleanSubmenu,
            ),
        ];
        for event in pending {
            assert!(shell.action_tx.send(event).is_ok());
        }
        shell.close_external_context_menu(cx);
        let (_, current) = crate::effect_executor::bump_effect_gen(&shell.context_popup_gen);
        shell
            .context_hover_tracker
            .open(1, Some(replacement), None, std::time::Instant::now());
        shell.drain_pending_actions(cx);
        assert_eq!(
            shell.context_popup_gen.get(),
            current,
            "retired popup closed the replacement"
        );
        assert_eq!(
            shell
                .context_hover_tracker
                .is_cursor_over_menu_card(Some((250, 50))),
            Some(true)
        );

        assert!(
            shell
                .action_tx
                .send(ShellAction::ContextPopupCardResized(current, existing))
                .is_ok()
        );
        shell.drain_pending_actions(cx);
        assert_eq!(
            shell
                .context_hover_tracker
                .is_cursor_over_menu_card(Some((50, 50))),
            Some(true)
        );
        assert!(
            shell
                .action_tx
                .send(ShellAction::ContextPopupDismissed(current))
                .is_ok()
        );
        shell.drain_pending_actions(cx);
        assert_ne!(shell.context_popup_gen.get(), current);
        assert_eq!(
            shell
                .context_hover_tracker
                .is_cursor_over_menu_card(Some((50, 50))),
            None
        );
    });
}

#[gpui_kit::test]
fn retired_tray_menu_cannot_arm_capture_or_dismiss_its_replacement(cx: &mut TestAppContext) {
    use crate::ShellAction;
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let (_fake, _, ports) = build_fake_bundles(Vec::new());
    let controller = cx.update(|cx| ShellController::build_with_ports(ports, cx));
    cx.update(|cx| {
        let mut shell = controller.borrow_mut();
        let old = shell.tray_menu_gen.get();
        assert!(
            shell
                .action_tx
                .send(ShellAction::TrayMenuCommand(
                    old,
                    TrayMenuCommand::IgnoreNextCopy
                ))
                .is_ok()
        );
        assert!(
            shell
                .action_tx
                .send(ShellAction::TrayMenuDismissed(old))
                .is_ok()
        );
        shell.close_tray_menu(cx);
        let (_, current) = crate::effect_executor::bump_effect_gen(&shell.tray_menu_gen);
        shell.drain_pending_actions(cx);
        assert!(
            !shell.last_tray_ignore_next_armed,
            "retired tray command reached capture"
        );
        assert_eq!(shell.tray_menu_gen.get(), current);
        assert!(
            shell
                .action_tx
                .send(ShellAction::TrayMenuCommand(
                    current,
                    TrayMenuCommand::IgnoreNextCopy
                ))
                .is_ok()
        );
        shell.drain_pending_actions(cx);
        assert!(shell.last_tray_ignore_next_armed);
        assert_ne!(shell.tray_menu_gen.get(), current);
    });
}

#[gpui_kit::test]
fn composition_admission_prevents_direct_paste_during_focus_transfer(cx: &mut TestAppContext) {
    use cbx_domain::PassivePanelKeyEvent;
    use cbx_ipc::host::PasteHandoff;
    use cbx_shell_fsm::{InputEvent, InputSession, SessionPolicy, SummonKind};
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    for focused in [false, true] {
        let (fake, _, ports) = build_fake_bundles(Vec::new());
        let controller = cx.update(|cx| ShellController::build_with_ports(ports, cx));
        let mut shell = controller.borrow_mut();
        let target = Some(cbx_domain::ForegroundWindowToken(100));
        fake.trace.foreground_target.set(target);
        shell.input = InputSession::new(SessionPolicy {
            passive_capture: true,
            foreground_window_capture: true,
        });
        shell.input.step(InputEvent::Summon {
            kind: SummonKind::Passive,
            anchor: target,
        });
        let session = shell.input.current_session();
        shell.input.step(InputEvent::Shown { session });
        shell.input.step(InputEvent::PassiveKey {
            session,
            key: PassivePanelKeyEvent::TextInputHandoff,
        });
        if focused {
            shell.input.step(InputEvent::OwnFocus {
                session,
                gained: true,
            });
        }
        shell.input.step(InputEvent::ImeStarted { session });
        let phase = shell.input.phase();
        let pending = PasteHandoff {
            session,
            request: Some(1),
            target,
            watermark: 2,
        };
        fake.trace.paste_handoff.set(pending);
        cx.update(|cx| shell.handle_after_paste(pending, cx));
        assert_eq!(fake.trace.foreground_restores.get(), 0);
        assert_eq!(fake.trace.trigger_hidden.get(), 0);
        assert!(fake.trace.dispatched_paste.borrow().is_empty());
        assert_eq!(*fake.trace.discarded_paste.borrow(), [pending]);
        assert_eq!(shell.input.phase(), phase);
        assert!(shell.input.is_capture_armed());
        shell.input.step(InputEvent::PassiveKey {
            session,
            key: PassivePanelKeyEvent::TextInputSettled,
        });
        shell.input.step(InputEvent::OwnFocus {
            session,
            gained: true,
        });
        shell.input.step(InputEvent::ImeEnded { session });
        let next = PasteHandoff {
            request: Some(2),
            watermark: 3,
            ..pending
        };
        fake.trace.paste_handoff.set(next);
        cx.update(|cx| shell.handle_after_paste(next, cx));
        assert_eq!(*fake.trace.dispatched_paste.borrow(), [next]);
    }
}

#[gpui_kit::test]
fn unfinished_or_retired_panel_never_dispatches_a_paste_callback(cx: &mut TestAppContext) {
    use cbx_shell_fsm::{InputEvent, SummonKind};
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let (fake, _, ports) = build_fake_bundles(Vec::new());
    let controller = cx.update(|cx| ShellController::build_with_ports(ports, cx));
    let mut shell = controller.borrow_mut();
    let target = Some(cbx_domain::ForegroundWindowToken(100));
    fake.trace.foreground_target.set(target);
    shell.input.step(InputEvent::Summon {
        kind: SummonKind::Passive,
        anchor: target,
    });
    let session = shell.input.current_session();
    for retired in [false, true] {
        if retired {
            shell.input.step(InputEvent::Hide);
        }
        let callback = cbx_ipc::host::PasteHandoff {
            session,
            request: Some(1),
            target,
            watermark: 2,
        };
        fake.trace.paste_handoff.set(callback);
        let phase = shell.input.phase();
        cx.update(|cx| shell.handle_after_paste(callback, cx));
        assert_eq!(shell.input.phase(), phase);
        assert_eq!(fake.trace.foreground_restores.get(), 0);
        assert_eq!(fake.trace.trigger_hidden.get(), 0);
        assert!(fake.trace.dispatched_paste.borrow().is_empty());
        assert_eq!(
            fake.trace.discarded_paste.borrow_mut().pop(),
            Some(callback)
        );
    }
}

#[gpui_kit::test]
fn old_focus_receipts_cannot_consume_another_sessions_editor_request(cx: &mut TestAppContext) {
    use cbx_shell_fsm::{InputEvent, SummonKind};
    use cbx_ui_primitives::{request_active_input_promotion, take_active_input_promotion_request};
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let (fake, _, ports) = build_fake_bundles(Vec::new());
    *fake.capabilities.borrow_mut() = cbx_domain::PlatformCapabilities::macos_cocoa(false);
    let controller = cx.update(|cx| ShellController::build_with_ports(ports, cx));
    cx.update(|cx| {
        let mut shell = controller.borrow_mut();
        assert!(!shell.panel_policy.focus().strict_os_foreground_focus);
        assert!(!shell.panel_policy.uses_atomic_transition());
        let summon = InputEvent::Summon {
            kind: SummonKind::Passive,
            anchor: None,
        };
        shell.input.step(summon);
        let previous = shell.input.current_session();
        shell.input.step(InputEvent::Hide);
        shell.input.step(summon);
        let current = shell.input.current_session();
        assert_ne!(current, previous);
        shell.input.step(InputEvent::Shown { session: current });
        let phase = shell.input.phase();
        request_active_input_promotion();
        shell.on_own_focus_changed(previous, true, cx);
        shell.on_activation_settled(previous, cx);
        assert!(take_active_input_promotion_request());
        assert_eq!(shell.input.phase(), phase);
        shell.input.step(InputEvent::Hide);
        request_active_input_promotion();
        shell.on_own_focus_changed(current, false, cx);
        shell.on_activation_settled(current, cx);
        assert!(take_active_input_promotion_request());
    });
}

#[gpui_kit::test]
fn capsule_callbacks_belong_to_the_live_window_and_geometry(cx: &mut TestAppContext) {
    use crate::ShellAction;
    use cbx_shell_fsm::SummonKind;
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let (_, _, ports) = build_fake_bundles(Vec::new());
    let open = |cx: &mut TestAppContext| {
        let slot = Rc::new(RefCell::new(None));
        let capture = Rc::clone(&slot);
        let workspace = ports.workspace.clone();
        let platform = Arc::clone(&ports.platform);
        let handle = cx.open_window(size(px(796.0), px(540.0)), move |window, cx| {
            let view = cx.new(|cx| {
                AppWorkspaceView::new_standalone_with_ports(workspace, platform, window, cx)
            });
            *capture.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted workspace");
        (handle, view)
    };
    let (_, previous) = open(cx);
    let (handle, current) = open(cx);
    cx.update(|cx| {
        let controller = ShellController::build_with_ports(ports, cx);
        let mut shell = controller.borrow_mut();
        let stale = previous.update(cx, |ws, _| ws.cancel_pending_geometry());
        let live = current.update(cx, |ws, _| ws.cancel_pending_geometry());
        assert_ne!(stale, live);
        shell.active_window = Some((handle.into(), current.clone()));
        let session = shell.input.current_session();
        let send = |shell: &mut ShellController, action, cx: &mut gpui_kit::App| {
            assert!(shell.action_tx.send(action).is_ok());
            shell.drain_pending_actions(cx);
        };
        let start = |geom_token| ShellAction::CapsuleExpandStarted {
            summon_kind: None,
            geom_token,
        };
        send(&mut shell, start(live), cx);
        for action in [
            ShellAction::CapsuleExpandShown(stale),
            start(stale),
            ShellAction::ExpandSummonImmediate(stale, SummonKind::Active),
            ShellAction::CapsuleExpandFull(stale),
        ] {
            send(&mut shell, action, cx);
            assert_eq!(shell.pending_capsule_expand, Some((live, session)));
            assert_eq!(shell.input.current_session(), session);
        }
        send(&mut shell, ShellAction::CapsuleExpandShown(live), cx);
        assert_eq!(shell.pending_capsule_expand, None);
        current.update(cx, |ws, _| ws.cancel_pending_geometry());
        send(&mut shell, start(live), cx);
        assert_eq!(shell.pending_capsule_expand, None);
    });
}
