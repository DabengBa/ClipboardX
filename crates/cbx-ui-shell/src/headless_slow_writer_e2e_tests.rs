//! End-to-end headless GPUI shell tests under real >= 2-second writer latches and saturated dual
//! queues, recording monotonic timelines, Esc clear vs. hide transitions, external target focus
//! restoration, revoked/cold safe-empty convergence, and full UI control/shutdown reconciliation.

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use cbx_config::AppPaths;
    use cbx_domain::{
        ActiveWindowInfo, ForegroundWindowToken, PasteActionMode, PlatformError, WindowBlurBehavior,
    };
    use cbx_host::platform_bundle::resolve_headless_test_platform_bundle;
    use cbx_host::runtime::AppRuntime;
    use cbx_host::test_support::{
        IndependentWriterLatch, IsolatedTestDir, bump_privacy_epoch, cancel_engine_background_work,
        engine_queue_metrics, engine_visibility_state, ingest_text, pause_engine_writer,
        send_engine_background_task, spawn_engine_text_write,
    };
    use cbx_platform::{PlatformBackends, PlatformBundle, WindowFocusBackend, WindowFrameBackend};
    use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
    use gpui_kit::{Keystroke, TestAppContext};

    use crate::ShellController;

    const EXTERNAL_TARGET_TOKEN: ForegroundWindowToken = ForegroundWindowToken(0x0000_CAFE_0801);

    struct ExternalTargetFocusState {
        own_foreground: AtomicBool,
        captures: AtomicUsize,
        restores: Mutex<Vec<(ForegroundWindowToken, Instant)>>,
    }

    impl ExternalTargetFocusState {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                own_foreground: AtomicBool::new(false),
                captures: AtomicUsize::new(0),
                restores: Mutex::new(Vec::new()),
            })
        }

        fn restore_log(&self) -> Vec<(ForegroundWindowToken, Instant)> {
            self.restores.lock().map(|v| v.clone()).unwrap_or_default()
        }
    }

    struct TrackingWindowFocusBackend {
        state: Arc<ExternalTargetFocusState>,
    }

    impl WindowFocusBackend for TrackingWindowFocusBackend {
        fn query_active_window_info(&self) -> ActiveWindowInfo {
            ActiveWindowInfo {
                app_name: Some("ExternalEditor".to_owned()),
                app_id: Some("external.editor".to_owned()),
                window_title: Some("Notes.txt".to_owned()),
            }
        }

        fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
            self.state.captures.fetch_add(1, Ordering::AcqRel);
            Some(EXTERNAL_TARGET_TOKEN)
        }

        fn restore_foreground_window(
            &self,
            token: ForegroundWindowToken,
        ) -> Result<(), PlatformError> {
            self.state.own_foreground.store(false, Ordering::Release);
            if let Ok(mut log) = self.state.restores.lock() {
                log.push((token, Instant::now()));
            }
            Ok(())
        }

        fn is_foreground_window(&self, token: ForegroundWindowToken) -> bool {
            !self.state.own_foreground.load(Ordering::Acquire) && token == EXTERNAL_TARGET_TOKEN
        }

        fn relinquish_own_window_focus(&self) {
            self.state.own_foreground.store(false, Ordering::Release);
        }

        fn is_own_process_foreground(&self) -> bool {
            self.state.own_foreground.load(Ordering::Acquire)
        }
    }

    struct ResidentWindowFrameState {
        visible: AtomicBool,
        visibility_events: Mutex<Vec<(bool, Instant)>>,
    }

    impl ResidentWindowFrameState {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                visible: AtomicBool::new(false),
                visibility_events: Mutex::new(Vec::new()),
            })
        }
    }

    struct TrackingWindowFrameBackend {
        state: Arc<ResidentWindowFrameState>,
    }

    impl WindowFrameBackend for TrackingWindowFrameBackend {
        fn set_main_window_visible(&self, visible: bool) -> bool {
            self.state.visible.store(visible, Ordering::Release);
            if let Ok(mut log) = self.state.visibility_events.lock() {
                log.push((visible, Instant::now()));
            }
            true
        }
    }

    fn build_tracking_runtime(
        dir: &IsolatedTestDir,
        focus_state: Arc<ExternalTargetFocusState>,
        queue_caps: Option<(usize, usize, usize)>,
    ) -> Rc<AppRuntime> {
        let base = resolve_headless_test_platform_bundle();
        let frame_state = ResidentWindowFrameState::new();
        let custom = PlatformBundle::from_backends(PlatformBackends {
            window_frame: Arc::new(TrackingWindowFrameBackend { state: frame_state }),
            window_focus: Arc::new(TrackingWindowFocusBackend { state: focus_state }),
            display: Arc::clone(&base.display),
            clipboard: Arc::clone(&base.clipboard),
            input: Arc::clone(&base.input),
            drag: Arc::clone(&base.drag),
            desktop: Arc::clone(&base.desktop),
            system: Arc::clone(&base.system),
            suppressor: base.suppressor.clone(),
        });
        let paths = AppPaths::from_root(dir.path());
        let rt = match queue_caps {
            Some((ctrl_cap, work_cap, work_bytes)) => {
                AppRuntime::new_for_headless_ui_test_with_platform_and_queue_caps(
                    paths,
                    Arc::new(custom),
                    ctrl_cap,
                    work_cap,
                    work_bytes,
                )
            }
            None => AppRuntime::new_for_headless_ui_test_with_platform(paths, Arc::new(custom)),
        }
        .unwrap_or_else(|err| panic!("failed to bootstrap tracking runtime: {err}"));
        rt.config().update_config(|c| {
            c.window.is_compact_mode = false;
            c.portable.paste_mode = PasteActionMode::CopyOnly;
            c.portable.smooth_collapse_animation = false;
            c.portable.blur_behavior = WindowBlurBehavior::AutoHide;
            c.portable.hide_capsule_in_fullscreen = false;
        });
        rt
    }

    fn panel_visible(ctrl: &Rc<RefCell<ShellController>>, cx: &mut TestAppContext) -> bool {
        cx.update(|cx| ctrl.borrow().is_full_panel_visible(cx))
    }

    fn dispatch_keys_on_main_window(
        ctrl: &Rc<RefCell<ShellController>>,
        keys: &[&'static str],
        cx: &mut TestAppContext,
    ) {
        let parsed: Vec<Keystroke> = keys
            .iter()
            .filter_map(|key| Keystroke::parse(key).ok())
            .collect();
        let Some((handle, view)) = ctrl.borrow().active_window.as_ref().cloned() else {
            panic!("expected active main window to dispatch keys");
        };
        cx.update(|cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let history = view.read(cx).test_history();
                for ks in &parsed {
                    window.dispatch_keystroke(ks.clone(), cx);
                }
                let _ = history.read(cx).test_search_input_value(cx);
                let _ = window.draw(cx);
            });
        });
    }

    fn focus_search_box(ctrl: &Rc<RefCell<ShellController>>, cx: &mut TestAppContext) {
        let Some((handle, view)) = ctrl.borrow().active_window.as_ref().cloned() else {
            panic!("expected active main window to focus search");
        };
        cx.update(|cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let history = view.read(cx).test_history();
                history.update(cx, |h, cx| {
                    h.focus_for_trigger(
                        cbx_shell_fsm::SearchFocusTrigger::ExplicitShortcut,
                        window,
                        cx,
                    );
                });
                let _ = window.draw(cx);
            });
        });
    }

    fn current_search_input(
        ctrl: &Rc<RefCell<ShellController>>,
        cx: &mut TestAppContext,
    ) -> String {
        let Some((_, view)) = ctrl.borrow().active_window.as_ref().cloned() else {
            return String::new();
        };
        cx.update(|cx| {
            let history = view.read(cx).test_history();
            history.read(cx).test_search_input_value(cx)
        })
    }

    fn current_first_screen_state(
        ctrl: &Rc<RefCell<ShellController>>,
        cx: &mut TestAppContext,
    ) -> (bool, usize, Option<String>) {
        let Some((_, view)) = ctrl.borrow().active_window.as_ref().cloned() else {
            return (false, 0, None);
        };
        cx.update(|cx| {
            let history = view.read(cx).test_history();
            let h = history.read(cx);
            (
                h.test_first_screen_confirmed(),
                h.test_visible_row_count(),
                h.test_first_clip_summary().map(|s| s.preview_text),
            )
        })
    }

    fn flush_search_on_main_window(ctrl: &Rc<RefCell<ShellController>>, cx: &mut TestAppContext) {
        let (_, view) = ctrl
            .borrow()
            .active_window
            .as_ref()
            .cloned()
            .expect("active search window");
        cx.update(|cx| {
            let history = view.read(cx).test_history();
            history.update(cx, |h, cx| {
                let _ = h.flush_pending_search(cx);
            });
        });
    }

    /// Real >= 2s writer latch held by an independent controller: summoning, exact first-screen
    /// paint, typing echo, Esc-1 search clear, Esc-2 panel hide, and external target handoff must
    /// all complete strictly before latch release, while writer-dependent search results converge
    /// accurately once the latch releases.
    #[gpui_kit::test]
    fn rev08_a_real_2s_writer_latch_summon_type_esc_clear_vs_hide_and_target_handoff(
        cx: &mut TestAppContext,
    ) {
        let _serial_guard = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("rev08_a_real_2s_latch");
        let focus = ExternalTargetFocusState::new();
        let runtime = build_tracking_runtime(&dir, Arc::clone(&focus), None);

        ingest_text(
            &runtime,
            "rev08-secondary-alpha",
            "Notes",
            1_700_000_001_000,
        );
        ingest_text(&runtime, "rev08-sentinel-top", "Editor", 1_700_000_002_000);
        let _ = runtime.history().sync_barrier();

        cx.update(gpui_kit::init);
        let ctrl = cx.update(|cx| ShellController::build(Rc::clone(&runtime), cx));
        cx.update(|cx| ShellController::open_initial_surface(&ctrl, false, None, cx));
        cx.run_until_parked();
        cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
        cx.run_until_parked();
        assert!(!panel_visible(&ctrl, cx));
        if let Ok(mut restores) = focus.restores.lock() {
            restores.clear();
        }

        // Independent controller holds the single-writer engine thread for at least 2.1 seconds.
        let latch = IndependentWriterLatch::start(&runtime, Duration::from_millis(2_100))
            .unwrap_or_else(|err| panic!("failed to start writer latch: {err}"));
        let t_entered = latch.entered_at();

        // 1. Summon panel while writer is actively latched; confirm exact top sentinel row.
        let t_summon_start = Instant::now();
        focus.own_foreground.store(true, Ordering::Release);
        cx.update(|cx| ctrl.borrow_mut().show_panel(cx));
        cx.update(|cx| ctrl.borrow_mut().drain_pending_actions(cx));
        let t_summon_done = Instant::now();
        assert!(
            t_summon_done.saturating_duration_since(t_summon_start) < Duration::from_millis(350),
            "summon stalled behind 2s writer latch"
        );
        assert!(panel_visible(&ctrl, cx));
        let (confirmed, row_count, top_text) = current_first_screen_state(&ctrl, cx);
        assert!(
            confirmed,
            "valid cached projection must confirm first screen"
        );
        assert_eq!(row_count, 2);
        assert_eq!(top_text.as_deref(), Some("rev08-sentinel-top"));

        // 2. Type into search box while writer is latched and verify immediate echo.
        focus_search_box(&ctrl, cx);
        dispatch_keys_on_main_window(&ctrl, &["a", "l", "p", "h", "a"], cx);
        let t_typed = Instant::now();
        assert_eq!(current_search_input(&ctrl, cx), "alpha");

        // 3. First Esc clears search ONLY; panel remains open and external target is not restored.
        dispatch_keys_on_main_window(&ctrl, &["escape"], cx);
        cx.update(|cx| ctrl.borrow_mut().drain_pending_actions(cx));
        let t_esc_clear = Instant::now();
        assert_eq!(
            current_search_input(&ctrl, cx),
            "",
            "first Esc must clear the search box immediately"
        );
        assert!(
            panel_visible(&ctrl, cx),
            "first Esc with non-empty query must keep panel visible"
        );
        assert!(
            focus.restore_log().is_empty(),
            "first Esc clear must not restore external target yet"
        );

        // 4. Second Esc dismisses panel and hands focus back to external target before release.
        dispatch_keys_on_main_window(&ctrl, &["escape"], cx);
        cx.update(|cx| ctrl.borrow_mut().drain_pending_actions(cx));
        let t_esc_hide = Instant::now();
        assert!(
            !panel_visible(&ctrl, cx),
            "second Esc must hide the panel immediately while writer is still latched"
        );
        let restores = focus.restore_log();
        assert!(
            !restores.is_empty(),
            "second Esc hide must hand foreground focus back to the external target"
        );
        assert_eq!(restores[0].0, EXTERNAL_TARGET_TOKEN);
        let t_target_restored = restores[0].1;
        assert!(!focus.own_foreground.load(Ordering::Acquire));

        // 5. Re-summon while still latched and type a writer-dependent search query (`secondary`).
        cx.update(|cx| ctrl.borrow_mut().show_panel(cx));
        cx.update(|cx| ctrl.borrow_mut().drain_pending_actions(cx));
        focus_search_box(&ctrl, cx);
        dispatch_keys_on_main_window(&ctrl, &["s", "e", "c", "o", "n", "d", "a", "r", "y"], cx);
        assert_eq!(current_search_input(&ctrl, cx), "secondary");
        assert!(
            !latch.is_released(),
            "writer latch must STILL be held after summon, typing, Esc-clear, Esc-hide, and target handoff"
        );

        // 6. Wait for independent controller to finish the >= 2s hold and release the writer.
        let (entered, released) = latch
            .wait_for_release()
            .unwrap_or_else(|err| panic!("writer latch release failed: {err}"));
        let blocked_ms = released.saturating_duration_since(entered).as_millis();
        assert!(
            blocked_ms >= 2_000,
            "writer latch must actually block for >= 2000ms, observed {blocked_ms}ms"
        );
        assert!(t_entered <= t_summon_done);
        assert!(t_summon_done <= t_typed);
        assert!(t_typed <= t_esc_clear);
        assert!(t_esc_clear <= t_esc_hide);
        assert!(t_target_restored < released);

        // 7. After release, flush and run writer-dependent query; verify convergence to target row.
        flush_search_on_main_window(&ctrl, cx);
        cx.run_until_parked();
        let _ = runtime.history().sync_barrier();
        cx.update(|cx| ctrl.borrow_mut().drain_and_reconcile(cx));
        cx.run_until_parked();

        let (settled_confirmed, settled_rows, settled_top) = current_first_screen_state(&ctrl, cx);
        assert!(settled_confirmed);
        assert_eq!(settled_rows, 1);
        assert_eq!(settled_top.as_deref(), Some("rev08-secondary-alpha"));
        eprintln!(
            "REV08_A_TIMELINE: blocked_ms={blocked_ms} summon_ms={} esc_clear_at_ms={} esc_hide_at_ms={} target_restored_at_ms={} settled_top={:?}",
            t_summon_done
                .saturating_duration_since(t_summon_start)
                .as_millis(),
            t_esc_clear.saturating_duration_since(entered).as_millis(),
            t_esc_hide.saturating_duration_since(entered).as_millis(),
            t_target_restored
                .saturating_duration_since(entered)
                .as_millis(),
            settled_top
        );

        runtime.shell().shutdown_gracefully();
        runtime.history().shutdown();
    }

    /// Revoked cache and cold uncached summon under real >= 2s writer latches must paint an
    /// unconfirmed safe empty state that still accepts typing, never expose revoked markers,
    /// never resurrect a closed window after release, and converge an open window cleanly.
    #[gpui_kit::test]
    fn rev08_b_revoked_cache_and_cold_empty_under_2s_latch_converge_without_resurrecting_closed_window(
        cx: &mut TestAppContext,
    ) {
        let _serial_guard = acquire_headless_ui_test_lock();

        // Part 1: Revoked old cache under >= 2s latch + closing before release must not resurrect.
        {
            let dir = IsolatedTestDir::new("rev08_b_revoked_cache");
            let focus = ExternalTargetFocusState::new();
            let runtime = build_tracking_runtime(&dir, Arc::clone(&focus), None);
            ingest_text(
                &runtime,
                "rev08-revoked-secret-marker",
                "SecretApp",
                1_700_000_010_000,
            );
            let _ = runtime.history().sync_barrier();

            cx.update(gpui_kit::init);
            let ctrl = cx.update(|cx| ShellController::build(Rc::clone(&runtime), cx));
            cx.update(|cx| ShellController::open_initial_surface(&ctrl, false, None, cx));
            cx.run_until_parked();
            cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
            cx.run_until_parked();

            let latch = IndependentWriterLatch::start(&runtime, Duration::from_millis(2_050))
                .unwrap_or_else(|err| panic!("failed to start writer latch: {err}"));
            bump_privacy_epoch(&runtime);

            let t_revoked_summon = Instant::now();
            cx.update(|cx| ctrl.borrow_mut().show_panel(cx));
            cx.update(|cx| ctrl.borrow_mut().drain_pending_actions(cx));
            assert!(t_revoked_summon.elapsed() < Duration::from_millis(350));
            assert!(panel_visible(&ctrl, cx));

            let (confirmed, rows, top) = current_first_screen_state(&ctrl, cx);
            assert!(
                !confirmed,
                "safe empty shell after revocation must never count as a confirmed first screen"
            );
            assert_eq!(rows, 0, "revoked marker must never appear on screen");
            assert_eq!(top, None);

            // Safe empty state must still accept live typing immediately.
            focus_search_box(&ctrl, cx);
            dispatch_keys_on_main_window(&ctrl, &["f", "r", "e", "s", "h"], cx);
            assert_eq!(current_search_input(&ctrl, cx), "fresh");

            // Hide panel before writer unblocks.
            cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
            cx.update(|cx| ctrl.borrow_mut().drain_pending_actions(cx));
            assert!(!panel_visible(&ctrl, cx));
            assert!(!latch.is_released());

            let (entered, released) = latch
                .wait_for_release()
                .unwrap_or_else(|err| panic!("writer latch release failed: {err}"));
            let blocked_ms = released.saturating_duration_since(entered).as_millis();
            assert!(blocked_ms >= 2_000);

            let _ = runtime.history().sync_barrier();
            cx.update(|cx| ctrl.borrow_mut().drain_and_reconcile(cx));
            cx.run_until_parked();

            // Closed window must stay closed after writer recovery (never resurrected).
            assert!(
                !panel_visible(&ctrl, cx),
                "writer recovery must never resurrect a panel that was already hidden"
            );
            let (_, _, desired_vis, applied_vis) = engine_visibility_state(&runtime);
            assert!(!desired_vis && !applied_vis);
            eprintln!("REV08_B_PART1: blocked_ms={blocked_ms} revoked_rows=0 resurrected=false");

            runtime.shell().shutdown_gracefully();
            runtime.history().shutdown();
        }

        // Part 2: Cold uncached summon under >= 2s latch allows typing and converges once released.
        {
            let dir = IsolatedTestDir::new("rev08_b_cold_empty");
            let focus = ExternalTargetFocusState::new();
            let runtime = build_tracking_runtime(&dir, Arc::clone(&focus), None);
            ingest_text(
                &runtime,
                "rev08-cold-target-row",
                "Terminal",
                1_700_000_020_000,
            );
            let _ = runtime.history().sync_barrier();

            cx.update(gpui_kit::init);
            let ctrl = cx.update(|cx| ShellController::build(Rc::clone(&runtime), cx));
            cx.update(|cx| ShellController::open_initial_surface(&ctrl, false, None, cx));
            cx.run_until_parked();
            cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
            cx.run_until_parked();

            // Force cold unconfirmed state by bumping privacy epoch right before latch so no
            // cached snapshot can satisfy first-screen confirmation until the writer unblocks.
            let latch = IndependentWriterLatch::start(&runtime, Duration::from_millis(2_050))
                .unwrap_or_else(|err| panic!("failed to start writer latch: {err}"));
            bump_privacy_epoch(&runtime);

            cx.update(|cx| ctrl.borrow_mut().show_panel(cx));
            cx.update(|cx| ctrl.borrow_mut().drain_pending_actions(cx));
            assert!(panel_visible(&ctrl, cx));
            let (confirmed_before, rows_before, _) = current_first_screen_state(&ctrl, cx);
            assert!(!confirmed_before);
            assert_eq!(rows_before, 0);

            // Type query while cold safe-empty screen is open and writer is still latched.
            focus_search_box(&ctrl, cx);
            dispatch_keys_on_main_window(&ctrl, &["c", "o", "l", "d"], cx);
            assert_eq!(current_search_input(&ctrl, cx), "cold");
            assert!(!latch.is_released());

            let (entered, released) = latch
                .wait_for_release()
                .unwrap_or_else(|err| panic!("writer latch release failed: {err}"));
            let blocked_ms = released.saturating_duration_since(entered).as_millis();
            assert!(blocked_ms >= 2_000);

            flush_search_on_main_window(&ctrl, cx);
            cx.run_until_parked();
            let _ = runtime.history().sync_barrier();
            cx.update(|cx| ctrl.borrow_mut().drain_and_reconcile(cx));
            cx.run_until_parked();

            let (confirmed_after, rows_after, top_after) = current_first_screen_state(&ctrl, cx);
            assert!(confirmed_after);
            assert_eq!(rows_after, 1);
            assert_eq!(top_after.as_deref(), Some("rev08-cold-target-row"));
            eprintln!(
                "REV08_B_PART2: blocked_ms={blocked_ms} cold_before_rows={rows_before} converged_top={:?}",
                top_after
            );

            runtime.shell().shutdown_gracefully();
            runtime.history().shutdown();
        }
    }

    /// Under saturated work + control queues driven through the real UI shell and host ports,
    /// vault lock, hide, and background cancel must return non-blockingly before writer release
    /// and converge to exact terminal lock, visibility, write-commit, and shutdown states.
    #[gpui_kit::test]
    fn rev08_c_dual_full_queues_real_ui_lock_hide_cancel_and_ordered_shutdown(
        cx: &mut TestAppContext,
    ) {
        let _serial_guard = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("rev08_c_dual_full_ui");
        let focus = ExternalTargetFocusState::new();
        let runtime =
            build_tracking_runtime(&dir, Arc::clone(&focus), Some((6, 6, 4 * 1024 * 1024)));

        // Initialize and unlock vault so real UI lock transitions are observable.
        let init_ticket = runtime
            .vault()
            .begin_vault_auth_ticket(cbx_domain::VaultAuthOrigin::ExplicitPassphrase);
        runtime
            .vault()
            .auth_service()
            .unlock_or_init_vault_with_passphrase(
                init_ticket,
                zeroize::Zeroizing::new(b"rev08-test-passphrase-!@#".to_vec()),
            )
            .unwrap_or_else(|err| panic!("init_vault failed: {err:?}"));
        let _ = runtime.history().sync_barrier();
        assert!(runtime.render_snapshot().vault_unlocked);

        cx.update(gpui_kit::init);
        let ctrl = cx.update(|cx| ShellController::build(Rc::clone(&runtime), cx));
        cx.update(|cx| ShellController::open_initial_surface(&ctrl, false, None, cx));
        cx.run_until_parked();
        assert!(panel_visible(&ctrl, cx));

        // --- Round 1: dual-full -> UI lock + hide + cancel -> release -> reconcile ---
        let latch1 = pause_engine_writer(&runtime, Duration::from_secs(5));
        let bg_ran_r1 = Arc::new(AtomicUsize::new(0));
        let mut write_handles_r1 = Vec::new();
        for i in 0..3 {
            write_handles_r1.push(spawn_engine_text_write(
                &runtime,
                &format!("rev08-r1-write-{i}"),
                "Editor",
                1_700_000_100_000 + i,
            ));
        }
        // Wait until all 3 interactive writes have actually entered the work queue.
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while engine_queue_metrics(&runtime).work_depth < 3 && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..3 {
            let counter = Arc::clone(&bg_ran_r1);
            send_engine_background_task(&runtime, 64, move || {
                counter.fetch_add(1, Ordering::AcqRel);
            })
            .unwrap_or_else(|err| panic!("expected bg task to fit in work queue: {err}"));
        }
        // Confirm work queue is 100% saturated (6/6).
        assert!(
            send_engine_background_task(&runtime, 64, || {}).is_err(),
            "work queue must be full at capacity 6"
        );
        // Saturate control channel completely (6/6).
        for _ in 0..6 {
            cancel_engine_background_work(&runtime);
        }
        let metrics_before_ui_r1 = engine_queue_metrics(&runtime);
        assert_eq!(metrics_before_ui_r1.work_peak_depth, 6);

        // Drive lock + hide + cancel through real UI shell/host ports while both queues are full.
        let t_ctrl_r1 = Instant::now();
        runtime
            .vault()
            .lock_vault_session()
            .unwrap_or_else(|err| panic!("lock_vault must succeed non-blockingly: {err}"));
        cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
        cancel_engine_background_work(&runtime);
        let ctrl_r1_elapsed = t_ctrl_r1.elapsed();
        assert!(
            ctrl_r1_elapsed < Duration::from_millis(250),
            "UI lock+hide+cancel blocked for {ctrl_r1_elapsed:?} under dual-full queues"
        );
        assert!(
            !runtime.render_snapshot().vault_unlocked,
            "vault authorization must be revoked immediately before writer unblocks"
        );
        assert!(!panel_visible(&ctrl, cx));

        // Release writer and verify exact terminal convergence.
        latch1.release();
        let mut r1_ids = Vec::new();
        for handle in write_handles_r1 {
            let id = handle
                .join()
                .unwrap_or_else(|_| panic!("write thread panicked"))
                .unwrap_or_else(|err| panic!("accepted write failed: {err}"))
                .unwrap_or_else(|| panic!("expected persisted ClipItemId in round 1"));
            r1_ids.push(id);
        }
        let _ = runtime.history().sync_barrier();
        let (_, _, des_vis, app_vis) = engine_visibility_state(&runtime);
        assert!(!des_vis && !app_vis);
        assert!(!runtime.render_snapshot().vault_unlocked);
        assert_eq!(
            bg_ran_r1.load(Ordering::Acquire),
            0,
            "cancelled background tasks must not execute"
        );
        // Verify every accepted Round-1 write is durably persisted in SQLite via cold read.
        for (idx, id) in r1_ids.iter().copied().enumerate() {
            let item = runtime
                .history()
                .load_cold_clip(id)
                .unwrap_or_else(|err| panic!("r1 write {idx} missing from SQLite: {err}"));
            assert_eq!(item.full_text, format!("rev08-r1-write-{idx}"));
        }

        // --- Round 2: unlock + re-summon + dual-full -> UI lock + hide + cancel + ordered shutdown ---
        let reunlock_ticket = runtime
            .vault()
            .begin_vault_auth_ticket(cbx_domain::VaultAuthOrigin::ExplicitPassphrase);
        runtime
            .vault()
            .auth_service()
            .unlock_or_init_vault_with_passphrase(
                reunlock_ticket,
                zeroize::Zeroizing::new(b"rev08-test-passphrase-!@#".to_vec()),
            )
            .unwrap_or_else(|err| panic!("re-unlock failed: {err:?}"));
        let _ = runtime.history().sync_barrier();
        assert!(runtime.render_snapshot().vault_unlocked);

        cx.update(|cx| ctrl.borrow_mut().show_panel(cx));
        cx.update(|cx| ctrl.borrow_mut().drain_pending_actions(cx));
        assert!(panel_visible(&ctrl, cx));

        let latch2 = pause_engine_writer(&runtime, Duration::from_secs(5));
        let bg_ran_r2 = Arc::new(AtomicUsize::new(0));
        let mut write_handles_r2 = Vec::new();
        for i in 0..2 {
            write_handles_r2.push(spawn_engine_text_write(
                &runtime,
                &format!("rev08-r2-write-{i}"),
                "Editor",
                1_700_000_200_000 + i,
            ));
        }
        let wait_deadline2 = Instant::now() + Duration::from_secs(2);
        while engine_queue_metrics(&runtime).work_depth < 2 && Instant::now() < wait_deadline2 {
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..4 {
            let counter = Arc::clone(&bg_ran_r2);
            send_engine_background_task(&runtime, 64, move || {
                counter.fetch_add(1, Ordering::AcqRel);
            })
            .unwrap_or_else(|err| panic!("expected r2 bg task to fit: {err}"));
        }
        assert!(send_engine_background_task(&runtime, 64, || {}).is_err());
        for _ in 0..6 {
            cancel_engine_background_work(&runtime);
        }

        let t_ctrl_r2 = Instant::now();
        runtime
            .vault()
            .lock_vault_session()
            .unwrap_or_else(|err| panic!("r2 lock_vault failed: {err}"));
        cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
        cancel_engine_background_work(&runtime);
        assert!(t_ctrl_r2.elapsed() < Duration::from_millis(250));
        assert!(!runtime.render_snapshot().vault_unlocked);

        // Release latch concurrently with ordered shutdown so all accepted interactive writes drain
        // cleanly before worker exit.
        let release_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            latch2.release();
        });
        let t_shutdown = Instant::now();
        runtime.shell().shutdown_gracefully();
        let shutdown_elapsed = t_shutdown.elapsed();
        let _ = release_thread.join();
        assert!(
            shutdown_elapsed < Duration::from_secs(3),
            "ordered shutdown stalled for {shutdown_elapsed:?}"
        );

        let mut r2_ids = Vec::new();
        for handle in write_handles_r2 {
            let id = handle
                .join()
                .unwrap_or_else(|_| panic!("r2 write thread panicked"))
                .unwrap_or_else(|err| panic!("r2 accepted write failed: {err}"))
                .unwrap_or_else(|| panic!("expected persisted ClipItemId in round 2"));
            r2_ids.push(id);
        }
        assert_eq!(bg_ran_r2.load(Ordering::Acquire), 0);

        let final_metrics = engine_queue_metrics(&runtime);
        assert_eq!(final_metrics.work_peak_depth, 6);
        assert!(final_metrics.rejected_background >= 2);
        assert!(final_metrics.cancelled_tasks >= 7);

        // Cold reopen the same isolated directory to prove all 5 accepted writes survived shutdown.
        let reopen_focus = ExternalTargetFocusState::new();
        let reopened = build_tracking_runtime(&dir, reopen_focus, None);
        let _ = reopened.history().sync_barrier();
        assert_eq!(reopened.render_snapshot().total_clip_count, 5);
        for id in r1_ids.into_iter().chain(r2_ids) {
            assert!(
                reopened.history().load_cold_clip(id).is_ok(),
                "persisted clip {id:?} must survive ordered shutdown"
            );
        }
        reopened.shell().shutdown_gracefully();
        reopened.history().shutdown();

        eprintln!(
            "REV08_C_SUMMARY: ctrl_r1_ms={} shutdown_ms={} work_peak={} rejected_bg={} cancelled={} completed_writes={}",
            ctrl_r1_elapsed.as_millis(),
            shutdown_elapsed.as_millis(),
            final_metrics.work_peak_depth,
            final_metrics.rejected_background,
            final_metrics.cancelled_tasks,
            final_metrics.completed_writes
        );
    }
}
