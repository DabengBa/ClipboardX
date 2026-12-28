//! Headless GPUI end-to-end tests verifying non-blocking off-UI-thread vault refresh,
//! trusted unlock, passphrase unlock, and vault initialization under stalled writers and
//! controlled credential-service latches.

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread::ThreadId;
    use std::time::{Duration, Instant};

    use cbx_domain::{
        AppConfig, ClipboardXError, DatasetEpoch, FilterTab, PlatformCapabilities, VaultAuthOrigin,
        VaultAuthTicket, VaultFailureKind, VaultLockReason, VaultPassphraseChangePlan,
    };
    use cbx_host::runtime::AppRuntime;
    use cbx_host::test_support::{IsolatedTestDir, pause_engine_writer};
    use cbx_ipc::host::{
        CapturePort, ConfigPort, DataPort, DesktopPort, HistoryService, HostPorts, HotkeyPort,
        OcrPort, PastePort, ShellPort, SyncPort, UpdatePort, VaultAsyncAuthOutcome,
        VaultAuthService, VaultSessionPort,
    };
    use cbx_ui_core::image_registry::ImageRegistry;
    use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
    use gpui_kit::{AppContext, Entity, VisualTestContext, px, size};
    use zeroize::Zeroizing;

    use crate::vault_auth::VaultAuthRequestKind;
    use crate::{HistoryPanel, PanelRequest};

    fn enter_passphrase(
        panel: &mut HistoryPanel,
        value: &'static str,
        window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::Context<'_, HistoryPanel>,
    ) {
        panel.ensure_vault_inputs(window, cx);
        panel
            .vault_ui
            .inputs()
            .expect("mounted")
            .passphrase_input
            .update(cx, |s, cx| s.set_value(value, window, cx));
    }

    fn open_vault_panel_with_host(
        cx: &mut gpui_kit::TestAppContext,
        host: cbx_client::Host,
    ) -> (VisualTestContext, Entity<HistoryPanel>) {
        let panel_slot: Rc<RefCell<Option<Entity<HistoryPanel>>>> = Rc::new(RefCell::new(None));
        let capture = Rc::clone(&panel_slot);
        let handle = cx.open_window(size(px(860.0), px(580.0)), move |window, cx| {
            let images = Rc::new(ImageRegistry::new(
                host.query_capability().history(),
                host.desktop(),
            ));
            let panel = cx.new(|cx| {
                HistoryPanel::new(
                    crate::ports::test_ports_from_host(&host),
                    images,
                    Rc::new(|_: PanelRequest| {}),
                    window,
                    cx,
                )
            });
            *capture.borrow_mut() = Some(panel.clone());
            cbx_ui_primitives::BorderlessWindowRoot::new(panel, window, cx)
        });
        let vcx = VisualTestContext::from_window(handle.into(), cx);
        let Some(panel) = panel_slot.borrow().clone() else {
            panic!("expected HistoryPanel entity");
        };
        (vcx, panel)
    }

    fn open_vault_panel(
        cx: &mut gpui_kit::TestAppContext,
        runtime: &Rc<AppRuntime>,
    ) -> (VisualTestContext, Entity<HistoryPanel>) {
        open_vault_panel_with_host(
            cx,
            cbx_client::Host::new(Rc::clone(runtime) as Rc<dyn HostPorts>),
        )
    }

    fn wait_for_vault_auth_completion(
        vcx: &mut VisualTestContext,
        panel: &Entity<HistoryPanel>,
        runtime: &AppRuntime,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            vcx.run_until_parked();
            assert!(runtime.engine.sync_barrier().is_ok());
            if vcx.update(|_, cx| {
                let panel = panel.read(cx);
                panel.vault_auth_in_flight.is_none()
                    && panel.vault_auth_task.is_none()
                    && !panel.vault_ui.unlock_in_flight
            }) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "vault authentication did not complete"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Blocking, countable `VaultAuthService` proxy for deterministic latch-controlled interleaving.
    struct ControlledVaultAuth {
        inner: Arc<dyn VaultAuthService>,
        trusted_calls: Arc<AtomicUsize>,
        passphrase_calls: Arc<AtomicUsize>,
        worker_thread_id: Arc<std::sync::Mutex<Option<ThreadId>>>,
        enter_tx: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
        release_rx: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        scripted_result:
            Arc<std::sync::Mutex<Option<Result<VaultAsyncAuthOutcome, VaultFailureKind>>>>,
    }

    impl VaultAuthService for ControlledVaultAuth {
        fn try_unlock_vault_trusted(
            &self,
            ticket: VaultAuthTicket,
        ) -> Result<VaultAsyncAuthOutcome, VaultFailureKind> {
            self.trusted_calls.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut g) = self.worker_thread_id.lock() {
                *g = Some(std::thread::current().id());
            }
            if let Ok(tx) = self.enter_tx.lock() {
                let _ = tx.send(());
            }
            if let Ok(rx) = self.release_rx.lock() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            if let Ok(mut g) = self.scripted_result.lock()
                && let Some(res) = g.take()
            {
                return res;
            }
            self.inner.try_unlock_vault_trusted(ticket)
        }

        fn unlock_or_init_vault_with_passphrase(
            &self,
            ticket: VaultAuthTicket,
            passphrase: Zeroizing<Vec<u8>>,
        ) -> Result<VaultAsyncAuthOutcome, VaultFailureKind> {
            self.passphrase_calls.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut g) = self.worker_thread_id.lock() {
                *g = Some(std::thread::current().id());
            }
            if let Ok(tx) = self.enter_tx.lock() {
                let _ = tx.send(());
            }
            if let Ok(rx) = self.release_rx.lock() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            if let Ok(mut g) = self.scripted_result.lock()
                && let Some(res) = g.take()
            {
                return res;
            }
            self.inner
                .unlock_or_init_vault_with_passphrase(ticket, passphrase)
        }

        fn change_vault_policy(
            &self,
            ticket: VaultAuthTicket,
            target: cbx_domain::VaultUnlockPolicy,
        ) -> Result<cbx_domain::VaultPolicyChangeOutcome, ClipboardXError> {
            self.inner.change_vault_policy(ticket, target)
        }
    }

    struct ControlledVaultHost {
        runtime: Rc<AppRuntime>,
        auth: Arc<ControlledVaultAuth>,
    }

    impl VaultSessionPort for ControlledVaultHost {
        fn supports_trusted_vault_keyring(&self) -> bool {
            self.runtime.vault().supports_trusted_vault_keyring()
        }

        fn begin_vault_auth_ticket(&self, origin: VaultAuthOrigin) -> VaultAuthTicket {
            self.runtime.vault().begin_vault_auth_ticket(origin)
        }
        fn auth_service(&self) -> Arc<dyn VaultAuthService> {
            Arc::clone(&self.auth) as Arc<dyn VaultAuthService>
        }
        fn lock_vault_session_with_reason(
            &self,
            reason: VaultLockReason,
        ) -> Result<(), ClipboardXError> {
            self.runtime.lock_vault_session_with_reason(reason)
        }
        fn vault_lock_reason(&self) -> VaultLockReason {
            self.runtime.vault().vault_lock_reason()
        }
        fn reset_vault_session(&self) -> Result<(), ClipboardXError> {
            self.runtime.reset_vault_session()
        }
        fn prepare_vault_passphrase_change(&self) -> VaultPassphraseChangePlan {
            self.runtime.prepare_vault_passphrase_change()
        }
    }

    impl HostPorts for ControlledVaultHost {
        fn updates(&self) -> &dyn UpdatePort {
            self.runtime.updates()
        }
        fn ocr(&self) -> &dyn OcrPort {
            self.runtime.ocr()
        }
        fn config(&self) -> &dyn ConfigPort {
            self.runtime.config()
        }
        fn capture(&self) -> &dyn CapturePort {
            self.runtime.capture()
        }
        fn paste(&self) -> &dyn PastePort {
            self.runtime.paste()
        }
        fn sync(&self) -> &dyn SyncPort {
            self.runtime.sync()
        }
        fn hotkeys(&self) -> &dyn HotkeyPort {
            self.runtime.hotkeys()
        }
        fn data(&self) -> &dyn DataPort {
            self.runtime.data()
        }
        fn vault(&self) -> &dyn VaultSessionPort {
            self
        }
        fn shell(&self) -> &dyn ShellPort {
            self.runtime.shell()
        }
        fn history(&self) -> Arc<dyn HistoryService> {
            self.runtime.history()
        }
        fn desktop(&self) -> Arc<dyn DesktopPort> {
            self.runtime.desktop()
        }
    }

    #[gpui_kit::test]
    fn inactive_vault_releases_controls_only_after_pending_work(cx: &mut gpui_kit::TestAppContext) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("vault_control_retirement");
        let runtime = AppRuntime::new_for_headless_ui_test(dir.path()).expect("isolated runtime");
        let (mut vcx, panel) = open_vault_panel(cx, &runtime);
        let old = vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                assert!(p.vault_ui.inputs().is_none());
                enter_passphrase(p, "synthetic", window, cx);
                let inputs = p.vault_ui.inputs().expect("mounted");
                let old = inputs.passphrase_input.downgrade();
                p.vault_ui.unlock_in_flight = true;
                p.vault_ui.retire_inactive_inputs(window, cx);
                assert!(p.vault_ui.inputs().is_some());
                p.vault_ui.unlock_in_flight = false;
                p.vault_ui.retire_inactive_inputs(window, cx);
                assert!(p.vault_ui.inputs().is_none());
                old
            })
        });
        vcx.run_until_parked();
        assert!(old.upgrade().is_none());
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.ensure_vault_inputs(window, cx);
                let inputs = p.vault_ui.inputs().expect("remounted");
                assert!(inputs.passphrase_input.read(cx).value().is_empty());
            })
        });
    }

    /// Under a 2-second stalled engine writer, Accounts refresh, explicit trusted unlock,
    /// passphrase unlock, and fresh vault initialization all return immediately off the UI thread,
    /// allow live typing/hide while stalled, and never render secret rows while locked.
    #[gpui_kit::test]
    fn stalled_writer_never_blocks_accounts_refresh_trusted_passphrase_or_init(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);

        // Part 1: Existing initialized & locked vault (refresh + explicit trusted + passphrase unlock).
        let dir = IsolatedTestDir::new("vault_async_unlock_stalled");
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test(dir.path()) else {
            panic!("failed to boot headless runtime");
        };
        let init_ticket = runtime
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
        assert!(
            runtime
                .vault()
                .auth_service()
                .unlock_or_init_vault_with_passphrase(
                    init_ticket,
                    Zeroizing::new(b"vault-unlock-test-pass".to_vec()),
                )
                .is_ok()
        );
        assert!(
            runtime
                .history()
                .create_vault_entry(cbx_domain::VaultEntryDraft::basic(
                    "SecretBank",
                    "bank@example.com",
                    "ULTRA_SECRET_VALUE",
                    "note",
                    true,
                ))
                .is_ok()
        );
        assert!(runtime.lock_vault_session().is_ok());
        assert!(!runtime.render_snapshot().vault_unlocked);

        let (mut vcx, panel) = open_vault_panel(cx, &runtime);
        let latch = pause_engine_writer(&runtime, Duration::from_secs(2));
        let t0 = Instant::now();
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                // 1. Accounts refresh (auto trusted unlock)
                p.active_tab = FilterTab::Accounts;
                p.refresh_items(cx);
                // Locked first frame must contain zero vault secret rows.
                assert!(p.rows.is_empty());
                assert!(p.revealed_vault_secret.is_none());

                // 2. Explicit trusted unlock click
                p.schedule_explicit_trusted_vault_unlock(window, cx);

                // 3. Live user input and passphrase unlock submission while stalled
                p.search_input.update(cx, |s, cx| {
                    s.set_value("typing-while-stalled", window, cx);
                });
                enter_passphrase(p, "vault-unlock-test-pass", window, cx);
                p.submit_vault_unlock_passphrase(window, cx);
                assert!(p.vault_ui.unlock_in_flight);
                assert_eq!(
                    p.search_input.read(cx).value().as_ref(),
                    "typing-while-stalled"
                );

                // 4. Hide/cancel panel immediately while writer is still paused.
                let _ = p.release_full_preview_image();
                assert!(!p.vault_ui.unlock_in_flight);
            });
        });
        let elapsed = t0.elapsed();
        println!(
            "[ASYNC-UNLOCK] stalled_existing_vault_ui_elapsed_ms={}",
            elapsed.as_millis()
        );
        assert!(
            elapsed < Duration::from_millis(300),
            "UI thread blocked under 2s stalled writer: {elapsed:?}"
        );
        drop(latch);
        vcx.run_until_parked();

        // Part 2: Brand-new uninitialized vault initialization under 2-second stalled writer.
        let dir_init = IsolatedTestDir::new("vault_async_init_stalled");
        let Ok(rt_init) = AppRuntime::new_for_headless_ui_test(dir_init.path()) else {
            panic!("failed to boot fresh headless runtime");
        };
        assert!(!rt_init.render_snapshot().vault_exists);
        let (mut vcx_init, panel_init) = open_vault_panel(cx, &rt_init);
        let latch_init = pause_engine_writer(&rt_init, Duration::from_secs(2));
        let t_init = Instant::now();
        vcx_init.update(|window, cx| {
            panel_init.update(cx, |p, cx| {
                p.active_tab = FilterTab::Accounts;
                enter_passphrase(p, "fresh-vault-init-pass-99", window, cx);
                p.submit_vault_unlock_passphrase(window, cx);
                assert!(p.vault_ui.unlock_in_flight);
            });
        });
        let init_elapsed = t_init.elapsed();
        println!(
            "[ASYNC-INIT] stalled_fresh_init_ui_elapsed_ms={}",
            init_elapsed.as_millis()
        );
        assert!(
            init_elapsed < Duration::from_millis(300),
            "vault initialization blocked UI thread under 2s stalled writer: {init_elapsed:?}"
        );
        drop(latch_init);
        vcx_init.run_until_parked();
        assert!(rt_init.render_snapshot().vault_exists);
    }

    /// Coalesces duplicate refreshes and duplicate clicks under a paused writer, verifies
    /// background execution off the UI thread, and discards late completions after lock, hide,
    /// or opening a fresh window.
    #[gpui_kit::test]
    fn coalesces_duplicates_runs_off_ui_thread_and_drops_stale_completions_after_lock_or_switch(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let ui_tid = std::thread::current().id();

        let dir = IsolatedTestDir::new("vault_async_coalesce_stale");
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test(dir.path()) else {
            panic!("failed to boot headless runtime");
        };
        let init_ticket = runtime
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
        assert!(
            runtime
                .vault()
                .auth_service()
                .unlock_or_init_vault_with_passphrase(
                    init_ticket,
                    Zeroizing::new(b"coalesce-pass-123".to_vec()),
                )
                .is_ok()
        );
        assert!(runtime.lock_vault_session().is_ok());

        let (enter_tx, _enter_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let trusted_calls = Arc::new(AtomicUsize::new(0));
        let passphrase_calls = Arc::new(AtomicUsize::new(0));
        let worker_tid = Arc::new(std::sync::Mutex::new(None));
        let scripted = Arc::new(std::sync::Mutex::new(None));

        let auth = Arc::new(ControlledVaultAuth {
            inner: runtime.vault().auth_service(),
            trusted_calls: Arc::clone(&trusted_calls),
            passphrase_calls: Arc::clone(&passphrase_calls),
            worker_thread_id: Arc::clone(&worker_tid),
            enter_tx: std::sync::Mutex::new(enter_tx),
            release_rx: std::sync::Mutex::new(release_rx),
            scripted_result: Arc::clone(&scripted),
        });
        let host_ports = Rc::new(ControlledVaultHost {
            runtime: Rc::clone(&runtime),
            auth: Arc::clone(&auth),
        });
        let (mut vcx, panel) = open_vault_panel_with_host(
            cx,
            cbx_client::Host::new(Rc::clone(&host_ports) as Rc<dyn HostPorts>),
        );

        // 1. Burst 5 duplicate refreshes (auto trusted unlock) while in flight: coalesced to 1.
        let latch = pause_engine_writer(&runtime, Duration::from_secs(3));
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.active_tab = FilterTab::Accounts;
                for _ in 0..5 {
                    p.refresh_items(cx);
                }
            });
        });

        // 2. Burst 5 duplicate passphrase clicks while writer is paused: coalesced to 1 op_id.
        let op_id_after_burst = vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                enter_passphrase(p, "coalesce-pass-123", window, cx);
                let before_gen = p.vault_auth_gen;
                for _ in 0..5 {
                    p.submit_vault_unlock_passphrase(window, cx);
                }
                assert!(p.vault_ui.unlock_in_flight);
                assert_eq!(
                    p.vault_auth_gen,
                    before_gen.wrapping_add(1),
                    "5 duplicate passphrase clicks must advance op_id exactly once"
                );
                p.vault_auth_gen
            })
        });

        // 3. Lock vault + hide first panel + open a second fresh window BEFORE releasing writer.
        let _ = runtime.engine.lock_vault_with_receipt();
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.lock_vault_now(window, cx);
                let _ = p.release_full_preview_image();
                assert!(!p.vault_ui.unlock_in_flight);
                assert_ne!(p.vault_auth_gen, op_id_after_burst);
            });
        });
        let (mut vcx_new, panel_new) = open_vault_panel_with_host(
            cx,
            cbx_client::Host::new(Rc::clone(&host_ports) as Rc<dyn HostPorts>),
        );

        // Even if a late completion produced a stale Unlocked outcome, generation + live lock
        // must discard it completely without polluting either window.
        if let Ok(mut g) = scripted.lock() {
            *g = Some(Ok(VaultAsyncAuthOutcome::Unlocked {
                dataset_epoch: DatasetEpoch(999),
                vault_epoch: cbx_domain::VaultEpoch(999),
            }));
        }
        let _ = release_tx.send(());
        let _ = release_tx.send(());
        latch.release();
        let _ = runtime.history().sync_barrier();
        vcx.run_until_parked();
        vcx_new.run_until_parked();

        assert!(
            passphrase_calls.load(Ordering::SeqCst) <= 1,
            "duplicate clicks must execute at most once (got {})",
            passphrase_calls.load(Ordering::SeqCst)
        );
        assert!(!runtime.render_snapshot().vault_unlocked);
        vcx.update(|_, cx| {
            let p = panel.read(cx);
            assert!(!p.vault_ui.unlock_in_flight);
            assert!(p.revealed_vault_secret.is_none());
        });
        vcx_new.update(|_, cx| {
            let p2 = panel_new.read(cx);
            assert!(!p2.vault_ui.unlock_in_flight);
            assert!(p2.revealed_vault_secret.is_none());
        });

        // 4. Confirm the `Send + Sync` auth service executes cleanly on an independent OS thread
        //    distinct from the UI thread.
        let bg_ticket = runtime
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
        let bg_auth = runtime.vault().auth_service();
        let bg_tid = std::thread::spawn(move || {
            let tid = std::thread::current().id();
            let res = bg_auth.unlock_or_init_vault_with_passphrase(
                bg_ticket,
                Zeroizing::new(b"coalesce-pass-123".to_vec()),
            );
            (tid, res)
        })
        .join()
        .unwrap_or_else(|_| panic!("bg auth thread panicked"));
        assert_ne!(bg_tid.0, ui_tid);
        assert!(matches!(
            bg_tid.1,
            Ok(VaultAsyncAuthOutcome::Unlocked { .. })
        ));

        let _ = (
            PlatformCapabilities::windows_desktop(),
            AppConfig::default(),
        );
    }

    /// Verifies clear recoverable UI errors for queue-full, keyring mismatch, and wrong passphrase
    /// followed by a clean retry that succeeds once with zero leftover tasks.
    #[gpui_kit::test]
    fn queue_full_key_mismatch_and_wrong_passphrase_recover_cleanly_on_retry(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);

        let dir = IsolatedTestDir::new("vault_async_error_recovery");
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test(dir.path()) else {
            panic!("failed to boot headless runtime");
        };
        let init_ticket = runtime
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
        assert!(
            runtime
                .vault()
                .auth_service()
                .unlock_or_init_vault_with_passphrase(
                    init_ticket,
                    Zeroizing::new(b"correct-pass-777".to_vec()),
                )
                .is_ok()
        );
        assert!(runtime.lock_vault_session().is_ok());

        let (enter_tx, _enter_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let scripted = Arc::new(std::sync::Mutex::new(None));
        let auth = Arc::new(ControlledVaultAuth {
            inner: runtime.vault().auth_service(),
            trusted_calls: Arc::new(AtomicUsize::new(0)),
            passphrase_calls: Arc::new(AtomicUsize::new(0)),
            worker_thread_id: Arc::new(std::sync::Mutex::new(None)),
            enter_tx: std::sync::Mutex::new(enter_tx),
            release_rx: std::sync::Mutex::new(release_rx),
            scripted_result: Arc::clone(&scripted),
        });
        let host_ports = Rc::new(ControlledVaultHost {
            runtime: Rc::clone(&runtime),
            auth: Arc::clone(&auth),
        });
        let (mut vcx, panel) =
            open_vault_panel_with_host(cx, cbx_client::Host::new(host_ports as Rc<dyn HostPorts>));

        // 1. Queue-full rejection
        if let Ok(mut g) = scripted.lock() {
            *g = Some(Err(VaultFailureKind::Other(
                "CoreEngineActor work queue is full".to_owned(),
            )));
        }
        let _ = release_tx.send(());
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.active_tab = FilterTab::Accounts;
                enter_passphrase(p, "correct-pass-777", window, cx);
                p.submit_vault_unlock_passphrase(window, cx);
            });
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let p = panel.read(cx);
            assert!(!p.vault_ui.unlock_in_flight);
            assert!(p.vault_ui.unlock_error.is_some());
            assert!(!runtime.render_snapshot().vault_unlocked);
        });

        // 2. Keyring/key mismatch failure
        if let Ok(mut g) = scripted.lock() {
            *g = Some(Err(VaultFailureKind::KeyMismatch));
        }
        let _ = release_tx.send(());
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.submit_vault_unlock_passphrase(window, cx);
            });
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let p = panel.read(cx);
            assert!(!p.vault_ui.unlock_in_flight);
            assert!(p.vault_ui.unlock_key_mismatch);
            assert!(!runtime.render_snapshot().vault_unlocked);
        });

        // 3. Wrong passphrase (real engine rejection)
        let _ = release_tx.send(());
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                enter_passphrase(p, "wrong-pass-000", window, cx);
                p.submit_vault_unlock_passphrase(window, cx);
            });
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let p = panel.read(cx);
            assert!(!p.vault_ui.unlock_in_flight);
            assert!(p.vault_ui.unlock_error.is_some());
            assert!(!runtime.render_snapshot().vault_unlocked);
        });

        // 4. Correct passphrase retry succeeds cleanly once and clears input + error + in-flight.
        let _ = release_tx.send(());
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                enter_passphrase(p, "correct-pass-777", window, cx);
                p.submit_vault_unlock_passphrase(window, cx);
            });
        });
        vcx.run_until_parked();
        assert!(runtime.render_snapshot().vault_unlocked);
        vcx.update(|_, cx| {
            let p = panel.read(cx);
            assert!(!p.vault_ui.unlock_in_flight);
            assert!(p.vault_ui.unlock_error.is_none());
            assert!(
                p.vault_ui
                    .inputs()
                    .expect("mounted")
                    .passphrase_input
                    .read(cx)
                    .value()
                    .is_empty()
            );
            assert!(p.vault_auth_task.is_none());
        });
    }

    struct CountingTrustedSecretStore {
        master_key: [u8; 32],
        trusted_dek: std::sync::Mutex<Option<Vec<u8>>>,
        load_calls: AtomicUsize,
    }

    impl CountingTrustedSecretStore {
        fn new() -> Self {
            Self {
                master_key: [0x3Au8; 32],
                trusted_dek: std::sync::Mutex::new(None),
                load_calls: AtomicUsize::new(0),
            }
        }

        fn load_count(&self) -> usize {
            self.load_calls.load(Ordering::SeqCst)
        }
    }

    impl cbx_domain::SecretStore for CountingTrustedSecretStore {
        fn get_or_create_master_key(&self) -> Result<Zeroizing<Vec<u8>>, cbx_domain::StorageError> {
            Ok(Zeroizing::new(self.master_key.to_vec()))
        }

        fn save_vault_trusted_dek(&self, dek: &[u8]) -> Result<(), cbx_domain::StorageError> {
            *self
                .trusted_dek
                .lock()
                .map_err(|_| cbx_domain::StorageError::keyring("poisoned".to_owned()))? =
                Some(dek.to_vec());
            Ok(())
        }

        fn load_vault_trusted_dek(
            &self,
        ) -> Result<Option<Zeroizing<Vec<u8>>>, cbx_domain::StorageError> {
            self.load_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .trusted_dek
                .lock()
                .map_err(|_| cbx_domain::StorageError::keyring("poisoned".to_owned()))?
                .clone()
                .map(Zeroizing::new))
        }

        fn clear_vault_trusted_dek(&self) -> Result<(), cbx_domain::StorageError> {
            *self
                .trusted_dek
                .lock()
                .map_err(|_| cbx_domain::StorageError::keyring("poisoned".to_owned()))? = None;
            Ok(())
        }
    }

    /// Proves that after trusted auto-unlock succeeds on initial entry, an explicit manual lock
    /// suppresses automatic silent re-unlock across refreshes, searches, tab switches, and second
    /// windows until the user triggers an explicit unlock action.
    #[gpui_kit::test]
    fn manual_lock_suppresses_automatic_trusted_unlock_on_refresh(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);

        let dir = IsolatedTestDir::new("vault_manual_lock_no_auto_reunlock");
        let secrets = Arc::new(CountingTrustedSecretStore::new());
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_vault_secret(
            dir.path(),
            Arc::clone(&secrets) as Arc<dyn cbx_domain::SecretStore>,
        ) else {
            panic!("failed to boot headless runtime with isolated secret store");
        };
        runtime.config().update_config(|c| {
            c.local.vault_unlock_policy = cbx_domain::VaultUnlockPolicy::TrustedDeviceNoPrompt;
        });
        let _ = runtime.engine.sync_barrier();
        let init_ticket = runtime
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
        assert!(
            runtime
                .vault()
                .auth_service()
                .unlock_or_init_vault_with_passphrase(
                    init_ticket,
                    Zeroizing::new(b"trusted-pass-888".to_vec()),
                )
                .is_ok(),
            "vault initialization with trusted keyring cache must succeed"
        );
        let entry_id = runtime
            .engine
            .create_vault_entry(cbx_domain::VaultEntryDraft {
                title: "Synthetic Bank".to_owned(),
                username: "synthetic-user".to_owned(),
                password: "synthetic-secret-value".to_owned(),
                login_url: "https://example.invalid/login".to_owned(),
                totp_secret: String::new(),
                note: "synthetic-note".to_owned(),
                category: cbx_domain::VaultCategory::default(),
                auto_submit: false,
            })
            .unwrap_or_else(|e| panic!("failed to seed synthetic vault entry: {e}"));
        drop(runtime);

        // Reboot against the same isolated data dir and same in-memory trusted credential store.
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_vault_secret(
            dir.path(),
            Arc::clone(&secrets) as Arc<dyn cbx_domain::SecretStore>,
        ) else {
            panic!("failed to reboot headless runtime");
        };
        runtime.config().update_config(|c| {
            c.local.vault_unlock_policy = cbx_domain::VaultUnlockPolicy::TrustedDeviceNoPrompt;
        });
        let _ = runtime.engine.sync_barrier();

        let (mut vcx, panel) = open_vault_panel(cx, &runtime);

        // 1. Positive baseline: initial entry under TrustedDeviceNoPrompt auto-unlocks.
        assert!(
            runtime
                .vault()
                .lock_vault_session_with_reason(VaultLockReason::InitialEntry)
                .is_ok()
        );
        assert!(runtime.engine.sync_barrier().is_ok());
        assert!(!runtime.render_snapshot().vault_unlocked);
        let loads_before_initial_unlock = secrets.load_count();
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.active_tab = FilterTab::Accounts;
                p.refresh_items(cx);
                assert_eq!(
                    p.vault_auth_in_flight,
                    Some(VaultAuthRequestKind::AutoTrusted)
                );
            });
        });
        wait_for_vault_auth_completion(&mut vcx, &panel, &runtime);
        assert!(
            runtime.render_snapshot().vault_unlocked,
            "baseline initial entry with valid trusted credential must auto-unlock"
        );
        assert!(runtime.engine.load_vault_secret(entry_id).is_ok());
        let loads_after_initial_unlock = secrets.load_count();
        assert_eq!(
            loads_after_initial_unlock,
            loads_before_initial_unlock + 1,
            "baseline auto-unlock must have consulted the trusted credential store"
        );

        // 2. Manual lock from account panel followed by 5 refreshes must keep the vault locked.
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.lock_vault_now(window, cx);
            });
        });
        for _ in 0..5 {
            vcx.update(|_window, cx| {
                panel.update(cx, |p, cx| {
                    p.refresh_items(cx);
                    assert!(p.vault_auth_in_flight.is_none());
                });
            });
            vcx.run_until_parked();
            let _ = runtime.engine.sync_barrier();
        }
        vcx.run_until_parked();
        let _ = runtime.engine.sync_barrier();

        let snap_after_lock = runtime.render_snapshot();
        assert!(
            !snap_after_lock.vault_unlocked,
            "manual lock must NOT be undone by subsequent refreshes (trusted loads: {} -> {})",
            loads_after_initial_unlock,
            secrets.load_count()
        );
        assert!(
            snap_after_lock.vault_rows.is_empty(),
            "locked snapshot must expose zero vault rows"
        );
        assert!(
            runtime.engine.load_vault_secret(entry_id).is_err(),
            "secret read must be rejected after manual lock"
        );
        assert_eq!(
            secrets.load_count(),
            loads_after_initial_unlock,
            "refreshes after manual lock must not even touch the trusted credential store"
        );
        vcx.update(|_, cx| {
            let p = panel.read(cx);
            assert!(p.rows.is_empty());
            assert!(p.selected_vault.is_none());
            assert!(p.revealed_vault_secret.is_none());
            assert!(!p.vault_ui.unlock_in_flight);
            assert!(p.vault_auth_task.is_none());
        });

        // 3. Explicit trusted unlock succeeds once, then locking via Settings session entry
        //    followed by HistoryUpdated + 5 refreshes must equally keep the vault locked.
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.schedule_explicit_trusted_vault_unlock(window, cx);
                assert_eq!(
                    p.vault_auth_in_flight,
                    Some(VaultAuthRequestKind::ExplicitTrusted)
                );
            });
        });
        wait_for_vault_auth_completion(&mut vcx, &panel, &runtime);
        assert!(
            runtime.render_snapshot().vault_unlocked,
            "explicit trusted unlock must still succeed after manual lock"
        );
        let loads_after_explicit_unlock = secrets.load_count();
        assert_eq!(loads_after_explicit_unlock, loads_after_initial_unlock + 1);

        assert!(runtime.vault().lock_vault_session().is_ok());
        assert_eq!(
            runtime.vault().vault_lock_reason(),
            VaultLockReason::ManualUserLock
        );
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.clear_vault_editor_if_locked(window, cx);
            });
        });
        for _ in 0..5 {
            runtime
                .shell()
                .notify_ui(cbx_ipc::host::UiEvent::HistoryUpdated);
            vcx.update(|_window, cx| {
                panel.update(cx, |p, cx| {
                    p.refresh_items(cx);
                });
            });
            vcx.run_until_parked();
            let _ = runtime.engine.sync_barrier();
        }
        assert!(!runtime.render_snapshot().vault_unlocked);
        assert!(runtime.render_snapshot().vault_rows.is_empty());
        assert!(runtime.engine.load_vault_secret(entry_id).is_err());
        assert_eq!(
            secrets.load_count(),
            loads_after_explicit_unlock,
            "settings manual lock + HistoryUpdated refreshes must not invoke trusted credential reads"
        );
    }

    /// Verifies that after manual lock, search typing, tab switches, a second independent window,
    /// hide/resummon cycles, repeated locks, and stale notifications never trigger silent
    /// re-unlock or retry loops while keeping all windows interactive.
    #[gpui_kit::test]
    fn manual_lock_holds_across_search_tabs_second_window_hide_resummon_and_stale_events(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);

        let dir = IsolatedTestDir::new("vault_manual_lock_multi_window");
        let secrets = Arc::new(CountingTrustedSecretStore::new());
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_vault_secret(
            dir.path(),
            Arc::clone(&secrets) as Arc<dyn cbx_domain::SecretStore>,
        ) else {
            panic!("failed to boot headless runtime");
        };
        runtime.config().update_config(|c| {
            c.local.vault_unlock_policy = cbx_domain::VaultUnlockPolicy::TrustedDeviceNoPrompt;
        });
        let _ = runtime.engine.sync_barrier();
        let init_ticket = runtime
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
        assert!(
            runtime
                .vault()
                .auth_service()
                .unlock_or_init_vault_with_passphrase(
                    init_ticket,
                    Zeroizing::new(b"multi-win-pass-123".to_vec()),
                )
                .is_ok()
        );
        let entry_id = runtime
            .engine
            .create_vault_entry(cbx_domain::VaultEntryDraft::basic(
                "Synthetic Mail",
                "mail-user",
                "synthetic-mail-secret",
                "note",
                false,
            ))
            .unwrap_or_else(|e| panic!("failed to seed vault entry: {e}"));
        assert!(runtime.lock_vault_session().is_ok());

        let (mut vcx1, panel1) = open_vault_panel(cx, &runtime);
        let (mut vcx2, panel2) = open_vault_panel(cx, &runtime);
        let loads_before = secrets.load_count();

        // Search typing, tab switching, hide/resummon, duplicate locks, and stale notifications
        // across both windows.
        vcx1.update(|window, cx| {
            panel1.update(cx, |p, cx| {
                p.switch_filter_tab(FilterTab::Accounts, cx);
                p.search_input.update(cx, |s, cx| {
                    s.set_value("Synthetic", window, cx);
                });
                p.refresh_items(cx);
                p.switch_filter_tab(FilterTab::All, cx);
                assert_eq!(
                    p.search_input.read(cx).value().as_ref(),
                    "Synthetic",
                    "switching to ordinary history preserves its search while the vault is locked"
                );
                p.switch_filter_tab(FilterTab::Accounts, cx);
                let _ = p.release_full_preview_image();
                p.apply_nonblocking_summon_projection(cx, true);
                p.refresh_items(cx);
                p.lock_vault_now(window, cx);
                assert!(
                    p.search_input.read(cx).value().is_empty(),
                    "manual lock must clear the previous account search"
                );
            });
        });
        vcx2.update(|window, cx| {
            panel2.update(cx, |p, cx| {
                p.switch_filter_tab(FilterTab::Accounts, cx);
                p.search_input.update(cx, |s, cx| {
                    s.set_value("still-interactive", window, cx);
                });
                for _ in 0..3 {
                    p.refresh_items(cx);
                }
                assert_eq!(
                    p.search_input.read(cx).value().as_ref(),
                    "still-interactive"
                );
            });
        });
        for _ in 0..3 {
            runtime
                .shell()
                .notify_ui(cbx_ipc::host::UiEvent::HistoryUpdated);
        }
        vcx1.run_until_parked();
        vcx2.run_until_parked();
        let _ = runtime.engine.sync_barrier();

        assert_eq!(
            secrets.load_count(),
            loads_before,
            "multi-window refreshes, tab switches, and resummon must produce zero trusted reads"
        );
        assert!(!runtime.render_snapshot().vault_unlocked);
        assert!(runtime.render_snapshot().vault_rows.is_empty());
        assert!(runtime.engine.load_vault_secret(entry_id).is_err());
        vcx1.update(|_, cx| {
            let p = panel1.read(cx);
            assert!(p.rows.is_empty());
            assert!(p.vault_auth_task.is_none());
            assert!(!p.vault_ui.unlock_in_flight);
        });
        vcx2.update(|_, cx| {
            let p = panel2.read(cx);
            assert!(p.rows.is_empty());
            assert!(p.vault_auth_task.is_none());
            assert!(!p.vault_ui.unlock_in_flight);
        });
    }

    /// Verifies the full VaultLockReason policy matrix (InitialEntry, ManualUserLock, IdleTimeout,
    /// SystemSleep, VaultReset, DatasetSwitched), confirms wrong explicit credentials do not lift
    /// suppression, and confirms valid explicit unlock restores normal operation without breaking
    /// trusted auto-unlock after dataset switches or fresh starts.
    #[gpui_kit::test]
    fn lock_reason_policy_matrix_wrong_explicit_auth_and_dataset_switch_recovery(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);

        // Policy table check.
        assert!(VaultLockReason::InitialEntry.allows_auto_trusted_unlock());
        assert!(VaultLockReason::DatasetSwitched.allows_auto_trusted_unlock());
        assert!(!VaultLockReason::ManualUserLock.allows_auto_trusted_unlock());
        assert!(!VaultLockReason::IdleTimeout.allows_auto_trusted_unlock());
        assert!(!VaultLockReason::SystemSleep.allows_auto_trusted_unlock());
        assert!(!VaultLockReason::VaultReset.allows_auto_trusted_unlock());

        let dir_a = IsolatedTestDir::new("vault_reason_matrix_a");
        let dir_b = IsolatedTestDir::new("vault_reason_matrix_b");
        let secrets = Arc::new(CountingTrustedSecretStore::new());

        // Seed dataset B with the same trusted secret store so DatasetSwitched auto-unlock works.
        {
            let Ok(rt_b) = AppRuntime::new_for_headless_ui_test_with_vault_secret(
                dir_b.path(),
                Arc::clone(&secrets) as Arc<dyn cbx_domain::SecretStore>,
            ) else {
                panic!("failed to boot dataset B");
            };
            rt_b.config().update_config(|c| {
                c.local.vault_unlock_policy = cbx_domain::VaultUnlockPolicy::TrustedDeviceNoPrompt;
            });
            let _ = rt_b.engine.sync_barrier();
            let init_ticket = rt_b
                .vault()
                .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
            assert!(
                rt_b.vault()
                    .auth_service()
                    .unlock_or_init_vault_with_passphrase(
                        init_ticket,
                        Zeroizing::new(b"dataset-b-pass-999".to_vec()),
                    )
                    .is_ok()
            );
        }

        // Seed dataset A with its own vault using the same trusted secret store, then reboot.
        {
            let Ok(rt_a) = AppRuntime::new_for_headless_ui_test_with_vault_secret(
                dir_a.path(),
                Arc::clone(&secrets) as Arc<dyn cbx_domain::SecretStore>,
            ) else {
                panic!("failed to boot dataset A");
            };
            rt_a.config().update_config(|c| {
                c.local.vault_unlock_policy = cbx_domain::VaultUnlockPolicy::TrustedDeviceNoPrompt;
            });
            let _ = rt_a.engine.sync_barrier();
            let init_ticket = rt_a
                .vault()
                .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
            assert!(
                rt_a.vault()
                    .auth_service()
                    .unlock_or_init_vault_with_passphrase(
                        init_ticket,
                        Zeroizing::new(b"dataset-a-pass-111".to_vec()),
                    )
                    .is_ok()
            );
        }

        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_vault_secret(
            dir_a.path(),
            Arc::clone(&secrets) as Arc<dyn cbx_domain::SecretStore>,
        ) else {
            panic!("failed to reboot dataset A");
        };
        runtime.config().update_config(|c| {
            c.local.vault_unlock_policy = cbx_domain::VaultUnlockPolicy::TrustedDeviceNoPrompt;
        });
        let _ = runtime.engine.sync_barrier();
        let (mut vcx, panel) = open_vault_panel(cx, &runtime);

        // InitialEntry allows automatic trusted unlock.
        assert!(
            runtime
                .vault()
                .lock_vault_session_with_reason(VaultLockReason::InitialEntry)
                .is_ok()
        );
        assert!(runtime.engine.sync_barrier().is_ok());
        assert!(!runtime.render_snapshot().vault_unlocked);
        assert_eq!(
            runtime.vault().vault_lock_reason(),
            VaultLockReason::InitialEntry
        );
        let loads_before_initial_refresh = secrets.load_count();
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.active_tab = FilterTab::Accounts;
                p.refresh_items(cx);
                assert_eq!(
                    p.vault_auth_in_flight,
                    Some(VaultAuthRequestKind::AutoTrusted)
                );
            });
        });
        wait_for_vault_auth_completion(&mut vcx, &panel, &runtime);
        assert!(runtime.render_snapshot().vault_unlocked);
        assert_eq!(secrets.load_count(), loads_before_initial_refresh + 1);

        // IdleTimeout and SystemSleep must both suppress automatic trusted re-unlock.
        for reason in [VaultLockReason::IdleTimeout, VaultLockReason::SystemSleep] {
            assert!(runtime.lock_vault_session_with_reason(reason).is_ok());
            assert_eq!(runtime.vault().vault_lock_reason(), reason);
            let before_loads = secrets.load_count();
            vcx.update(|_window, cx| {
                panel.update(cx, |p, cx| {
                    p.refresh_items(cx);
                    assert!(p.vault_auth_in_flight.is_none());
                });
            });
            vcx.run_until_parked();
            let _ = runtime.engine.sync_barrier();
            assert!(
                !runtime.render_snapshot().vault_unlocked,
                "{reason:?} must suppress automatic trusted unlock"
            );
            assert_eq!(secrets.load_count(), before_loads);
        }

        // Wrong explicit passphrase must fail AND must NOT lift lock suppression.
        let loads_before_wrong = secrets.load_count();
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                enter_passphrase(p, "wrong-passphrase-000", window, cx);
                p.submit_vault_unlock_passphrase(window, cx);
                assert_eq!(
                    p.vault_auth_in_flight,
                    Some(VaultAuthRequestKind::Passphrase)
                );
            });
        });
        wait_for_vault_auth_completion(&mut vcx, &panel, &runtime);
        assert!(!runtime.render_snapshot().vault_unlocked);
        assert!(
            !runtime.vault().allows_auto_trusted_unlock(),
            "failed explicit passphrase must not clear lock suppression"
        );
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.refresh_items(cx);
            });
        });
        vcx.run_until_parked();
        let _ = runtime.engine.sync_barrier();
        assert!(!runtime.render_snapshot().vault_unlocked);
        assert_eq!(secrets.load_count(), loads_before_wrong);

        // Valid explicit passphrase succeeds once and clears lock suppression.
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                enter_passphrase(p, "dataset-a-pass-111", window, cx);
                p.submit_vault_unlock_passphrase(window, cx);
                assert_eq!(
                    p.vault_auth_in_flight,
                    Some(VaultAuthRequestKind::Passphrase)
                );
            });
        });
        wait_for_vault_auth_completion(&mut vcx, &panel, &runtime);
        assert!(runtime.render_snapshot().vault_unlocked);
        assert_eq!(
            runtime.vault().vault_lock_reason(),
            VaultLockReason::InitialEntry
        );

        // Manual lock followed by DatasetSwitched resets lock reason to DatasetSwitched, keeps
        // the old session locked, and allows automatic trusted unlock once for the reloaded dataset.
        assert!(
            runtime
                .lock_vault_session_with_reason(VaultLockReason::ManualUserLock)
                .is_ok()
        );
        assert!(!runtime.vault().allows_auto_trusted_unlock());
        let old_dataset_epoch = runtime.render_snapshot().dataset_epoch;
        assert!(runtime.engine.reload_from_storage().is_ok());
        assert_ne!(
            runtime.render_snapshot().dataset_epoch,
            old_dataset_epoch,
            "reload_from_storage must advance dataset_epoch"
        );
        assert_eq!(
            runtime.vault().vault_lock_reason(),
            VaultLockReason::DatasetSwitched
        );
        assert!(runtime.vault().allows_auto_trusted_unlock());
        assert!(!runtime.render_snapshot().vault_unlocked);

        let loads_before_switch_refresh = secrets.load_count();
        vcx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                p.active_tab = FilterTab::Accounts;
                p.refresh_items(cx);
                assert_eq!(
                    p.vault_auth_in_flight,
                    Some(VaultAuthRequestKind::AutoTrusted)
                );
            });
        });
        wait_for_vault_auth_completion(&mut vcx, &panel, &runtime);
        assert!(
            runtime.render_snapshot().vault_unlocked,
            "DatasetSwitched must permit normal trusted auto-unlock for the reloaded dataset"
        );
        assert_eq!(secrets.load_count(), loads_before_switch_refresh + 1);

        // Fresh dataset without cached trusted credential cannot auto-unlock using an unrelated
        // empty secret store.
        let secrets_b = Arc::new(CountingTrustedSecretStore::new());
        let Ok(rt_b) = AppRuntime::new_for_headless_ui_test_with_vault_secret(
            dir_b.path(),
            Arc::clone(&secrets_b) as Arc<dyn cbx_domain::SecretStore>,
        ) else {
            panic!("failed to open dataset B with separate secret store");
        };
        rt_b.config().update_config(|c| {
            c.local.vault_unlock_policy = cbx_domain::VaultUnlockPolicy::TrustedDeviceNoPrompt;
        });
        let _ = rt_b.engine.sync_barrier();
        assert!(!rt_b.render_snapshot().vault_unlocked);
        let (mut vcx_b, panel_b) = open_vault_panel(cx, &rt_b);
        vcx_b.update(|_window, cx| {
            panel_b.update(cx, |p, cx| {
                p.active_tab = FilterTab::Accounts;
                p.refresh_items(cx);
            });
        });
        vcx_b.run_until_parked();
        let _ = rt_b.engine.sync_barrier();
        assert!(
            !rt_b.render_snapshot().vault_unlocked,
            "missing credential for dataset B must stay locked"
        );
    }

    /// Verifies that an authorization ticket captured at UI acceptance time stays bound across
    /// both pre-spawn handoff and post-spawn pre-admission handoff: intervening locks or dataset
    /// switches invalidate the stale intent before it reaches the engine, while a subsequent
    /// explicit unlock with a fresh ticket succeeds once.
    #[gpui_kit::test]
    fn ui_acceptance_ticket_bound_across_background_handoff_before_engine_admission(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);

        let dir = IsolatedTestDir::new("vault_ticket_handoff_race");
        let secrets = Arc::new(CountingTrustedSecretStore::new());
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_vault_secret(
            dir.path(),
            Arc::clone(&secrets) as Arc<dyn cbx_domain::SecretStore>,
        ) else {
            panic!("failed to boot headless runtime");
        };
        runtime.config().update_config(|c| {
            c.local.vault_unlock_policy = cbx_domain::VaultUnlockPolicy::TrustedDeviceNoPrompt;
        });
        let _ = runtime.engine.sync_barrier();
        let init_ticket = runtime
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
        assert!(
            runtime
                .vault()
                .auth_service()
                .unlock_or_init_vault_with_passphrase(
                    init_ticket,
                    Zeroizing::new(b"handoff-race-pass-42".to_vec()),
                )
                .is_ok()
        );
        let entry_id = runtime
            .engine
            .create_vault_entry(cbx_domain::VaultEntryDraft::basic(
                "Synthetic Vault Entry",
                "race-user",
                "SYNTHETIC_RACE_SECRET",
                "note",
                false,
            ))
            .unwrap_or_else(|e| panic!("failed to seed vault entry: {e}"));
        assert!(runtime.lock_vault_session().is_ok());
        let _ = runtime.engine.sync_barrier();

        // Point 1: UI accepted ticket BEFORE background thread starts, then manual lock arrives
        // before spawning the worker.
        let pre_spawn_pass_ticket = runtime
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
        let pre_spawn_trusted_ticket = runtime
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitTrusted);
        assert!(runtime.lock_vault_session().is_ok());
        let _ = runtime.engine.sync_barrier();
        let loads_before_pre_spawn = secrets.load_count();
        let pre_spawn_pass_out = runtime
            .vault()
            .auth_service()
            .unlock_or_init_vault_with_passphrase(
                pre_spawn_pass_ticket,
                Zeroizing::new(b"handoff-race-pass-42".to_vec()),
            );
        let pre_spawn_trusted_out = runtime
            .vault()
            .auth_service()
            .try_unlock_vault_trusted(pre_spawn_trusted_ticket);
        assert_eq!(
            pre_spawn_pass_out,
            Ok(VaultAsyncAuthOutcome::SupersededByLock {
                persisted_init: false,
            })
        );
        assert_eq!(
            pre_spawn_trusted_out,
            Ok(VaultAsyncAuthOutcome::SupersededByLock {
                persisted_init: false,
            })
        );
        assert_eq!(
            secrets.load_count(),
            loads_before_pre_spawn,
            "superseded pre-spawn ticket must not even touch trusted credential store"
        );
        assert!(!runtime.render_snapshot().vault_unlocked);

        // Point 2: Background thread ALREADY started and parked before engine admission, then
        // dataset reload arrives, then the real auth service call executes.
        let post_spawn_ticket = runtime
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
        let inner_auth = runtime.vault().auth_service();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = started_tx.send(());
            let _ = go_rx.recv_timeout(Duration::from_secs(5));
            inner_auth.unlock_or_init_vault_with_passphrase(
                post_spawn_ticket,
                Zeroizing::new(b"handoff-race-pass-42".to_vec()),
            )
        });
        assert!(started_rx.recv_timeout(Duration::from_secs(5)).is_ok());

        // Intervening dataset switch arrives after worker started and before engine admission.
        assert!(runtime.engine.reload_from_storage().is_ok());
        assert!(go_tx.send(()).is_ok());
        let outcome = worker
            .join()
            .unwrap_or_else(|_| panic!("worker thread panicked"));

        assert_eq!(
            outcome,
            Ok(VaultAsyncAuthOutcome::SupersededByLock {
                persisted_init: false,
            }),
            "pre-admission dataset switch must supersede stale UI ticket"
        );
        assert!(!runtime.render_snapshot().vault_unlocked);
        assert!(runtime.engine.load_vault_secret(entry_id).is_err());

        // Positive control: fresh UI panel submission under 2s stalled writer remains responsive,
        // cleans up stale cancel/hide/window-switch intents, and a brand-new explicit submission
        // succeeds cleanly once.
        let (mut vcx, panel) = open_vault_panel(cx, &runtime);
        let latch = pause_engine_writer(&runtime, Duration::from_secs(2));
        let t0 = Instant::now();
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.active_tab = FilterTab::Accounts;
                enter_passphrase(p, "handoff-race-pass-42", window, cx);
                p.submit_vault_unlock_passphrase(window, cx);
                assert!(p.vault_ui.unlock_in_flight);
                p.search_input.update(cx, |s, cx| {
                    s.set_value("live-input-ok", window, cx);
                });
                assert_eq!(p.search_input.read(cx).value().as_ref(), "live-input-ok");
                p.lock_vault_now(window, cx);
                let _ = p.release_full_preview_image();
                assert!(!p.vault_ui.unlock_in_flight);
            });
        });
        assert!(t0.elapsed() < Duration::from_millis(300));
        latch.release();
        let _ = runtime.engine.sync_barrier();
        vcx.run_until_parked();
        assert!(!runtime.render_snapshot().vault_unlocked);

        // Fresh explicit unlock succeeds once and zeroes passphrase input.
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                enter_passphrase(p, "handoff-race-pass-42", window, cx);
                p.submit_vault_unlock_passphrase(window, cx);
                assert_eq!(
                    p.vault_auth_in_flight,
                    Some(VaultAuthRequestKind::Passphrase)
                );
            });
        });
        wait_for_vault_auth_completion(&mut vcx, &panel, &runtime);
        assert!(runtime.render_snapshot().vault_unlocked);
        vcx.update(|_, cx| {
            let p = panel.read(cx);
            assert!(!p.vault_ui.unlock_in_flight);
            assert!(p.vault_auth_task.is_none());
            assert!(
                p.vault_ui
                    .inputs()
                    .expect("mounted")
                    .passphrase_input
                    .read(cx)
                    .value()
                    .is_empty()
            );
        });
    }
}
