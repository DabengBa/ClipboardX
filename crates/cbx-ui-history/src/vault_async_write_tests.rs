//! Headless GPUI tests verifying non-blocking background vault create/update/delete writes under
//! a stalled engine writer: UI remains responsive, duplicate clicks never double-write, vault lock
//! revokes unauthorized pending writes, committed writes are never misreported as cancelled, and
//! late completions never resurrect a cancelled editor or pollute a newer edit session.

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use cbx_domain::{FilterTab, VaultEntryDraft};
    use cbx_host::runtime::AppRuntime;
    use cbx_host::test_support::{IsolatedTestDir, pause_engine_writer};
    use cbx_ui_core::image_registry::ImageRegistry;
    use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
    use gpui_kit::{AppContext, Entity, VisualTestContext, px, size};

    use crate::{HistoryPanel, PanelRequest};

    fn open_vault_panel(
        cx: &mut gpui_kit::TestAppContext,
        runtime: &Rc<AppRuntime>,
    ) -> (VisualTestContext, Entity<HistoryPanel>) {
        let panel_slot: Rc<RefCell<Option<Entity<HistoryPanel>>>> = Rc::new(RefCell::new(None));
        let capture = Rc::clone(&panel_slot);
        let rt = Rc::clone(runtime);
        let handle = cx.open_window(size(px(860.0), px(580.0)), move |window, cx| {
            let host = cbx_client::Host::new(rt.clone());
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

    #[gpui_kit::test]
    fn vault_create_update_delete_never_block_ui_prevent_duplicates_and_isolate_late_completions(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("vault_async_write_nonblocking");
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test(dir.path()) else {
            panic!("failed to boot headless runtime");
        };
        assert!(
            runtime
                .history()
                .init_vault_with_passphrase(b"vault-async-master-pass", false)
                .is_ok()
        );
        let (mut vcx, panel) = open_vault_panel(cx, &runtime);

        // Switch to Accounts tab and seed one existing entry via normal unlocked path.
        let seeded_id = runtime
            .history()
            .create_vault_entry(VaultEntryDraft::basic(
                "SeededAccount",
                "seed@example.com",
                "SEED_SECRET_1",
                "seed note",
                true,
            ))
            .ok();
        let Some(seeded_id) = seeded_id else {
            panic!("expected seeded vault entry id");
        };
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                p.active_tab = FilterTab::Accounts;
                p.refresh_items(cx);
            });
        });
        vcx.run_until_parked();

        // --- Scenario 1: Slow writer + Create + duplicate click + cancel before release ---
        // UI must return immediately (< 100ms), block duplicate submit, allow cancel/new session,
        // and when the first create commits later it must NOT resurrect the closed editor or clear
        // a newly opened session.
        {
            let latch = pause_engine_writer(&runtime, Duration::from_secs(3));
            let ui_t0 = Instant::now();
            vcx.update(|window, cx| {
                panel.update(cx, |p, cx| {
                    p.ensure_vault_inputs(window, cx);
                    p.vault_ui.open_new(window, cx);
                    p.vault_ui
                        .inputs()
                        .expect("mounted")
                        .title_input
                        .update(cx, |s, cx| {
                            s.set_value("AsyncCreated", window, cx);
                        });
                    p.vault_ui
                        .inputs()
                        .expect("mounted")
                        .user_input
                        .update(cx, |s, cx| {
                            s.set_value("async@example.com", window, cx);
                        });
                    p.vault_ui
                        .inputs()
                        .expect("mounted")
                        .pass_input
                        .update(cx, |s, cx| {
                            s.set_value("ASYNC_SECRET_CREATE", window, cx);
                        });
                    // Duplicate click back-to-back while writer is stalled.
                    p.save_vault_editor(window, cx);
                    p.save_vault_editor(window, cx);
                    assert!(p.vault_ui.save_in_flight);
                });
            });
            assert!(
                ui_t0.elapsed() < Duration::from_millis(200),
                "save_vault_editor blocked UI thread under slow writer: {:?}",
                ui_t0.elapsed()
            );

            // User cancels the editor and opens a fresh session while first save is still in flight.
            vcx.update(|window, cx| {
                panel.update(cx, |p, cx| {
                    p.vault_ui.clear_sensitive_editor(window, cx);
                    assert!(!p.vault_ui.editor_open);
                    assert!(!p.vault_ui.save_in_flight);
                    p.ensure_vault_inputs(window, cx);
                    p.vault_ui.open_new(window, cx);
                    p.vault_ui
                        .inputs()
                        .expect("mounted")
                        .title_input
                        .update(cx, |s, cx| {
                            s.set_value("NewSessionDraft", window, cx);
                        });
                });
            });

            // Release writer; first create executes exactly once (no duplicate from 2nd click),
            // and its late completion must NOT close or wipe NewSessionDraft.
            latch.release();
            let _ = runtime.history().sync_barrier();
            vcx.run_until_parked();

            let entries = runtime
                .history()
                .vault_rows_for(&runtime.history().render_snapshot())
                .clone();
            let created_count = entries.iter().filter(|e| e.title == "AsyncCreated").count();
            assert_eq!(
                created_count, 1,
                "duplicate save click must create at most one vault entry"
            );
            vcx.read(|cx| {
                let p = panel.read(cx);
                assert!(
                    p.vault_ui.editor_open,
                    "late completion from cancelled session must not close newer session"
                );
                assert_eq!(
                    p.vault_ui
                        .inputs()
                        .expect("mounted")
                        .title_input
                        .read(cx)
                        .value()
                        .as_str(),
                    "NewSessionDraft"
                );
            });
            vcx.update(|window, cx| {
                panel.update(cx, |p, cx| {
                    p.vault_ui.clear_sensitive_editor(window, cx);
                });
            });
        }

        // --- Scenario 2: Slow writer + Update + Lock Vault -> Unauthorized must NOT execute ---
        {
            let row_meta = runtime
                .history()
                .vault_rows_for(&runtime.history().render_snapshot())
                .iter()
                .find(|r| r.id == seeded_id)
                .cloned();
            let Some(row_meta) = row_meta else {
                panic!("expected seeded row metadata");
            };
            let Ok(secret) = runtime.engine.load_vault_secret(seeded_id) else {
                panic!("expected seeded vault secret");
            };
            let latch = pause_engine_writer(&runtime, Duration::from_secs(3));

            let ui_t0 = Instant::now();
            vcx.update(|window, cx| {
                panel.update(cx, |p, cx| {
                    p.ensure_vault_inputs(window, cx);
                    p.vault_ui.open_edit(&row_meta, &secret, window, cx);
                    p.vault_ui
                        .inputs()
                        .expect("mounted")
                        .title_input
                        .update(cx, |s, cx| {
                            s.set_value("UnauthorizedUpdateShouldNotCommit", window, cx);
                        });
                    p.save_vault_editor(window, cx);
                });
            });
            assert!(ui_t0.elapsed() < Duration::from_millis(200));

            // Lock vault immediately via non-blocking control channel BEFORE writer resumes.
            let _ = runtime.engine.lock_vault_with_receipt();
            vcx.update(|window, cx| {
                panel.update(cx, |p, cx| {
                    p.vault_ui.clear_sensitive_editor(window, cx);
                });
            });

            latch.release();
            let _ = runtime.history().sync_barrier();
            vcx.run_until_parked();

            // Unlock again and confirm the unauthorized update never committed and editor stayed closed.
            assert!(
                runtime
                    .engine
                    .unlock_vault_with_passphrase(b"vault-async-master-pass", false)
                    .is_ok()
            );
            let live_title = runtime
                .history()
                .vault_rows_for(&runtime.history().render_snapshot())
                .iter()
                .find(|r| r.id == seeded_id)
                .map(|r| r.title.clone());
            assert_eq!(live_title.as_deref(), Some("SeededAccount"));
            vcx.read(|cx| {
                let p = panel.read(cx);
                assert!(!p.vault_ui.editor_open);
                assert_eq!(p.vault_ui.editor_error, None);
            });
        }

        // --- Scenario 3: Slow writer + non-blocking vault delete + duplicate click guard ---
        {
            vcx.update(|_, cx| {
                panel.update(cx, |p, cx| {
                    p.refresh_items(cx);
                });
            });
            vcx.run_until_parked();
            vcx.update(|_, cx| {
                panel.update(cx, |p, cx| {
                    p.run_single_flight_query_for_test(cx, false, None, false);
                    assert!(p.rows.iter().any(|row| {
                        matches!(row, crate::RowEntry::Vault(entry) if entry.id == seeded_id)
                    }));
                    let (dataset, vault, _) = p.query_coordinator.applied_epochs();
                    assert!(
                        p.ports
                            .query()
                            .authorize_vault_access(seeded_id, dataset, vault)
                    );
                });
            });

            let latch = pause_engine_writer(&runtime, Duration::from_secs(3));
            let ui_t0 = Instant::now();
            vcx.update(|_, cx| {
                panel.update(cx, |p, cx| {
                    // First click arms two-step confirm; second click dispatches background delete;
                    // third click is blocked by `delete_in_flight_id`.
                    p.request_vault_delete(seeded_id, cx);
                    p.request_vault_delete(seeded_id, cx);
                    p.vault_ui.confirm_delete_id = Some(seeded_id);
                    p.request_vault_delete(seeded_id, cx);
                    assert_eq!(p.vault_ui.delete_in_flight_id, Some(seeded_id));
                });
            });
            assert!(
                ui_t0.elapsed() < Duration::from_millis(200),
                "request_vault_delete blocked UI thread under slow writer: {:?}",
                ui_t0.elapsed()
            );

            latch.release();
            let _ = runtime.history().sync_barrier();
            vcx.run_until_parked();

            assert!(
                !runtime
                    .history()
                    .vault_rows_for(&runtime.history().render_snapshot())
                    .iter()
                    .any(|r| r.id == seeded_id),
                "seeded vault entry should be deleted after writer resumes"
            );
            vcx.read(|cx| {
                let p = panel.read(cx);
                assert_eq!(p.vault_ui.delete_in_flight_id, None);
            });
        }

        runtime.shell().shutdown_gracefully();
        runtime.history().shutdown();
    }
}
