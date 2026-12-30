//! Headless tests that drive a complete [`ShellController`] without background wakeup pumps:
//! each step calls `drain_and_reconcile` and parks the executor, so launch and summon sequences
//! replay deterministically.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use cbx_domain::WindowBlurBehavior;
use cbx_ipc::host::UiEvent;
use gpui_kit::TestAppContext;

use crate::{FloatingStage, ShellController};
use cbx_host::test_support::{IsolatedTestDir, build_test_runtime};
use cbx_ui_core::platform_bridge::effective_blur_behavior;
use cbx_ui_core::test_support::acquire_headless_ui_test_lock;

/// Advances virtual time in small steps, reconciling the controller after each one.
fn settle(ctrl: &Rc<RefCell<ShellController>>, cx: &mut TestAppContext, total_ms: u64) {
    let mut elapsed = 0;
    while elapsed < total_ms {
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.update(|cx| ctrl.borrow_mut().drain_and_reconcile(cx));
        cx.run_until_parked();
        elapsed += 50;
    }
}

/// Stage of the main workspace view and whether the controller considers it hidden.
fn main_window_state(
    ctrl: &Rc<RefCell<ShellController>>,
    cx: &mut TestAppContext,
) -> Option<(FloatingStage, bool)> {
    cx.update(|cx| {
        let shell = ctrl.borrow();
        let hidden = shell.main_window_hidden;
        shell
            .active_window
            .as_ref()
            .map(|(_, view)| (view.read(cx).stage, hidden))
    })
}

/// After a minimized start parks the capsule, the very first CLI toggle must expand it into
/// the full panel. The window opens at panel size and the capsule bounds land one task later; a
/// frame rendered in between used to "heal" the capsule back to `FullPanel`, so the first toggle
/// dismissed a panel nobody could see. The native footprint only exists on a real desktop, so the
/// race itself is replayed by the Xvfb system script; this test pins the shell-level sequence and
/// that the in-flight capsule placement marker never outlives its placement task.
#[gpui_kit::test]
fn counterexample_first_cli_toggle_after_minimized_start_expands_parked_capsule(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("shell_f1_first_toggle");
    let runtime = build_test_runtime(&dir).expect("bootstrap isolated runtime");
    runtime.config().update_config(|c| {
        c.portable.blur_behavior = WindowBlurBehavior::DockRightCapsule;
        c.portable.smooth_collapse_animation = false;
        // The host desktop's real foreground app must not hide the capsule mid-test.
        c.portable.hide_capsule_in_fullscreen = false;
    });
    let docked = effective_blur_behavior(&runtime.config().snapshot_config())
        == WindowBlurBehavior::DockRightCapsule;
    cx.update(gpui_kit::init);

    let ctrl = cx.update(|cx| ShellController::build(Rc::clone(&runtime), cx));
    cx.update(|cx| ShellController::open_initial_surface(&ctrl, true, None, cx));
    cx.run_until_parked();
    settle(&ctrl, cx, 1_500);
    let parked = main_window_state(&ctrl, cx);
    if docked {
        assert_eq!(
            parked.map(|(stage, _)| stage),
            Some(FloatingStage::MiniCapsuleIdle),
            "a minimized start must park the capsule"
        );
    } else {
        assert_eq!(parked, None, "auto-hide must not allocate a startup window");
    }
    let leaked_token = cx.update(|cx| {
        ctrl.borrow()
            .active_window
            .as_ref()
            .and_then(|(_, view)| view.read(cx).capsule_placement_token())
    });
    assert_eq!(
        leaked_token, None,
        "the capsule placement marker must clear once its placement task ran"
    );

    runtime.shell().notify_ui(UiEvent::TogglePanelFromCli);
    cx.update(|cx| ctrl.borrow_mut().drain_and_reconcile(cx));
    cx.run_until_parked();
    let immediate = cx.update(|cx| {
        ctrl.borrow().active_window.as_ref().map(|(_, view)| {
            let ws = view.read(cx);
            (ws.stage, ws.shell_morph.is_none(), ws.history().is_some())
        })
    });
    assert_eq!(
        immediate,
        Some((FloatingStage::FullPanel, true, true)),
        "an explicit summon must expose the mounted history without waiting for a fade"
    );
    settle(&ctrl, cx, 1_000);
    assert_eq!(
        main_window_state(&ctrl, cx),
        Some((FloatingStage::FullPanel, false)),
        "the first CLI toggle must expose the full panel"
    );
}

/// With the single-writer engine thread blocked behind a 2-second latch, summoning the panel,
/// typing in the search box, dismissing via Escape, and degrading to a safe empty state when
/// privacy is revoked must all complete immediately without stalling on the writer.
#[gpui_kit::test]
fn counterexample_summon_type_esc_and_safe_empty_under_2s_writer_latch(cx: &mut TestAppContext) {
    use std::time::Instant;

    use cbx_domain::PasteActionMode;
    use cbx_host::test_support::{bump_privacy_epoch, ingest_text, pause_engine_writer};
    use gpui_kit::{AppContext, Styled, VisualTestContext, px, size};

    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("summon_under_2s_writer_latch");
    let runtime = build_test_runtime(&dir).expect("bootstrap isolated runtime");
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.portable.paste_mode = PasteActionMode::CopyOnly;
    });
    ingest_text(&runtime, "older-clip", "Notes", 1_700_000_001_000);
    ingest_text(&runtime, "top-sentinel-row", "Editor", 1_700_000_002_000);
    let _ = runtime.history().sync_barrier();

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<crate::AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(720.0), px(480.0)), move |window, cx| {
        let view = cx.new(|cx| crate::AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let workspace = ws_slot.borrow_mut().take().expect("mount test entity");
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    let history = vcx.read(|cx| workspace.read(cx).test_history());

    // Pause the single-writer thread for 2 seconds and keep the latch held throughout summon,
    // typing, Escape dismissal, and revoked-cache fallback.
    let latch = pause_engine_writer(&runtime, Duration::from_secs(2));

    let t_summon = Instant::now();
    runtime.history().set_ui_visible(true);
    vcx.update(|_, cx| {
        workspace.update(cx, |ws, cx| ws.reset_history_for_panel_summon(cx));
    });
    let summon_elapsed = t_summon.elapsed();
    assert!(
        summon_elapsed < Duration::from_millis(250),
        "summon blocked for {summon_elapsed:?} while writer was latched"
    );
    assert!(vcx.read(|cx| history.read(cx).test_first_screen_confirmed()));
    assert_eq!(
        vcx.read(|cx| {
            history
                .read(cx)
                .test_first_clip_summary()
                .map(|s| s.preview_text)
        }),
        Some("top-sentinel-row".to_owned()),
        "valid cached projection must paint the exact top row while writer is latched"
    );

    // Typing and Escape on the UI thread complete immediately without waiting for the writer latch.
    // Drive real keystrokes directly on the window so the assertion measures true UI-thread
    // responsiveness (rather than `TestAppContext::run_until_parked` draining background tasks
    // parked behind the intentional 2-second writer latch).
    let t_input = Instant::now();
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.focus_for_trigger(
                cbx_shell_fsm::SearchFocusTrigger::ExplicitShortcut,
                window,
                cx,
            );
        });
        for key in ["a", "b", "c"] {
            if let Ok(ks) = gpui_kit::Keystroke::parse(key) {
                window.dispatch_keystroke(ks, cx);
            }
        }
        let _ = window.draw(cx);
    });
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_input_value(cx)),
        "abc",
        "typing into search box must apply immediately while writer is latched"
    );
    vcx.update(|window, cx| {
        if let Ok(esc) = gpui_kit::Keystroke::parse("escape") {
            window.dispatch_keystroke(esc.clone(), cx);
            window.dispatch_keystroke(esc, cx);
        }
        let _ = window.draw(cx);
    });
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_input_value(cx)),
        "",
        "Escape must clear search input immediately while writer is latched"
    );
    runtime.history().set_ui_visible(false);
    let input_elapsed = t_input.elapsed();
    assert!(
        input_elapsed < Duration::from_millis(250),
        "typing + Esc + hide blocked for {input_elapsed:?} while writer was latched"
    );

    // Revoke privacy while the writer is still latched: re-summoning must paint a safe empty
    // state with `first_screen_confirmed == false` instead of stale rows.
    bump_privacy_epoch(&runtime);
    let t_revoked = Instant::now();
    runtime.history().set_ui_visible(true);
    vcx.update(|_, cx| {
        workspace.update(cx, |ws, cx| ws.reset_history_for_panel_summon(cx));
    });
    let revoked_elapsed = t_revoked.elapsed();
    assert!(
        revoked_elapsed < Duration::from_millis(250),
        "revoked summon blocked for {revoked_elapsed:?} while writer was latched"
    );
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_row_count()), 0);
    assert!(
        !vcx.read(|cx| history.read(cx).test_first_screen_confirmed()),
        "untrusted safe empty state must never be reported as a confirmed first screen"
    );

    // Release the latch and confirm normal projection resumes cleanly.
    latch.release();
    let _ = runtime.history().sync_barrier();
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn minimized_start_keeps_workspace_unmounted_until_explicit_summon(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("minimized_capsule_workspace");
    let runtime = build_test_runtime(&dir).expect("bootstrap isolated runtime");
    runtime.config().update_config(|config| {
        config.portable.blur_behavior = cbx_domain::WindowBlurBehavior::DockRightCapsule;
    });
    let controller = cx.update(|cx| {
        gpui_kit::init(cx);
        let controller = crate::ShellController::build(runtime.clone(), cx);
        crate::ShellController::open_initial_surface(&controller, true, None, cx);
        controller
    });
    cx.run_until_parked();
    let (window, view) = controller
        .borrow()
        .active_window
        .clone()
        .expect("parked capsule");
    cx.update(|cx| {
        assert!(view.read(cx).test_is_mini_capsule_idle());
        assert!(view.read(cx).history().is_none());
        assert!(view.read(cx).settings_view().is_none());
        assert!(cx.try_global::<cbx_ui_history::HistoryUndo>().is_none());
        controller.borrow_mut().show_panel(cx);
    });
    cx.run_until_parked();
    for _ in 0..3 {
        let old = cx.update(|cx| {
            let history = view.read(cx).test_history().downgrade();
            window
                .update(cx, |_, window, cx| {
                    view.update(cx, |ws, cx| {
                        ws.test_enter_capsule_stage_immediate(window, cx)
                    });
                })
                .expect("capsule window remains live");
            history
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(old.upgrade().is_none());
            assert!(view.read(cx).history().is_none());
            assert!(view.read(cx).settings_view().is_none());
            controller.borrow_mut().show_panel(cx);
        });
        cx.run_until_parked();
    }
    cx.update(|cx| {
        let (current, view) = controller
            .borrow()
            .active_window
            .clone()
            .expect("opened panel");
        assert_eq!(current, window);
        assert!(view.read(cx).history().is_some());
        assert!(cx.try_global::<cbx_ui_history::HistoryUndo>().is_some());
        controller.borrow_mut().destroy_main_window(cx);
    });
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn counterexample_main_exit_rechecks_preview_without_a_final_mouse_move(cx: &mut TestAppContext) {
    use cbx_ui_core::test_support::redraw_headless;
    use gpui_kit::{AppContext, Modifiers, MouseExitEvent, VisualTestContext, point, px, size};
    use std::cell::Cell;

    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("main_exit_preview");
    let runtime = build_test_runtime(&dir).expect("bootstrap isolated runtime");
    runtime.config().update_config(|cfg| {
        cfg.window.is_compact_mode = true;
        cfg.portable.smooth_collapse_animation = false;
    });
    cx.update(gpui_kit::init);
    let exits = Rc::new(Cell::new(0));
    let observed = Rc::clone(&exits);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(300.0), px(440.0)), move |window, cx| {
        let view = cx.new(|cx| {
            let mut view = crate::AppWorkspaceView::new_standalone(rt, window, cx);
            view.stage = FloatingStage::FullPanel;
            view.on_action = Rc::new(move |action| {
                if matches!(action, crate::ShellAction::MainPointerExited) {
                    observed.set(observed.get() + 1);
                }
            });
            view
        });
        gpui_kit::base::Root::new(view, window, cx)
    });
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);
    vcx.simulate_mouse_move(point(px(150.0), px(210.0)), None, Modifiers::none());
    redraw_headless(&mut vcx);
    let before = exits.get();
    vcx.simulate_event(MouseExitEvent {
        position: point(px(-80.0), px(480.0)),
        pressed_button: None,
        modifiers: Modifiers::none(),
    });
    redraw_headless(&mut vcx);
    assert_eq!(exits.get(), before + 1);
    vcx.simulate_event(MouseExitEvent {
        position: point(px(150.0), px(210.0)),
        pressed_button: None,
        modifiers: Modifiers::none(),
    });
    redraw_headless(&mut vcx);
    assert_eq!(exits.get(), before + 1);
    vcx.simulate_mouse_move(point(px(150.0), px(210.0)), None, Modifiers::none());
    redraw_headless(&mut vcx);
    vcx.simulate_event(MouseExitEvent {
        position: point(px(-80.0), px(480.0)),
        pressed_button: None,
        modifiers: Modifiers::none(),
    });
    redraw_headless(&mut vcx);
    assert_eq!(exits.get(), before + 2);

    // Native hover callbacks can arrive without a separate motion or exit event.
    let inside = point(px(150.0), px(210.0));
    for expected in [3, 4] {
        vcx.simulate_hover_status(Some(inside));
        redraw_headless(&mut vcx);
        vcx.simulate_hover_status(None);
        redraw_headless(&mut vcx);
        vcx.simulate_hover_status(None);
        redraw_headless(&mut vcx);
        assert_eq!(exits.get(), before + expected);
    }
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn startup_confirmation_waits_for_workspace_and_never_confirms_failed_open(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("initial_surface_receipt");
    let runtime = build_test_runtime(&dir).expect("bootstrap isolated runtime");
    runtime
        .config()
        .update_config(|c| c.portable.blur_behavior = WindowBlurBehavior::AutoHide);
    cx.update(gpui_kit::init);
    for (minimized, reject) in [(true, false), (false, true), (false, false)] {
        let ctrl = cx.update(|cx| ShellController::build(Rc::clone(&runtime), cx));
        let receipts = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&receipts);
        cx.update(|cx| {
            if reject {
                cx.set_global(crate::window_session::RejectNextOpen);
            }
            ShellController::start_surface(&ctrl, minimized, None, cx, move |ready| {
                sink.borrow_mut().push(ready);
            });
            if !minimized {
                assert!(
                    receipts.borrow().is_empty(),
                    "confirmed before the window task completed"
                );
            }
        });
        cx.run_until_parked();
        assert_eq!(*receipts.borrow(), vec![!reject]);
        if reject {
            cx.update(|cx| ctrl.borrow_mut().show_panel(cx));
            cx.run_until_parked();
            assert!(ctrl.borrow().active_window.is_some());
            assert_eq!(*receipts.borrow(), vec![false]);
        }
        let window = ctrl.borrow_mut().active_window.take();
        if let Some((handle, _)) = window {
            cx.update(|cx| handle.update(cx, |_, window, _| window.remove_window()))
                .expect("close test window");
        }
    }
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}
