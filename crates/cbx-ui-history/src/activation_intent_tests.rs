//! Headless GPUI and host-runtime tests verifying unified activation intent validation across
//! mouse click, drag-fallback click, Enter, numeric quick-paste shortcuts, OCR/plain-text
//! branches, and host-side pre-write/pre-injection precondition checks.

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use cbx_domain::{
        ActivationCancelReason, ActivationOutcome, ActivationPrecondition, AutofillAction,
        CapturedClipboardEvent, CheckedActivationKind, ClipItemId, ClipVersionFingerprint,
        ClipboardPayload, ClipboardXError, CommandId, DeleteItemCommand, ForegroundWindowToken,
        PlatformError, QuickPasteTargetOverride, ShortcutAction, VaultEntryId,
    };
    use cbx_host::runtime::AppRuntime;
    use cbx_host::test_support::{IndependentWriterLatch, IsolatedTestDir, ingest_text};
    use cbx_ipc::host::{
        CapturePort, ConfigPort, DataPort, DesktopPort, HistoryService, HostPorts, HotkeyPort,
        OcrPort, PastePort, ShellPort, SyncPort, UpdatePort, VaultSessionPort,
    };
    use cbx_shell_fsm::{PasteQueueSnapshot, QueueAdvanceOutcome};
    use cbx_ui_core::image_registry::ImageRegistry;
    use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
    use gpui_kit::{AppContext, Entity, VisualTestContext, px, size};

    use crate::{HistoryPanel, PanelRequest, RowEntry, RowIconDragState};

    struct MockCapture {
        target: Arc<Mutex<Option<ForegroundWindowToken>>>,
        app: Arc<Mutex<Option<String>>>,
    }

    impl CapturePort for MockCapture {
        fn toggle_pause(&self) -> bool {
            false
        }
        fn is_paused(&self) -> bool {
            false
        }
        fn ignore_next_copy(&self) {}
        fn is_ignore_next_copy_armed(&self) -> bool {
            false
        }
        fn remember_foreground_window(&self) {}
        fn current_foreground_target(&self) -> Option<ForegroundWindowToken> {
            self.target.lock().ok().and_then(|g| *g)
        }
        fn last_foreground_app_name(&self) -> Option<String> {
            self.app.lock().ok().and_then(|g| g.clone())
        }
    }

    struct SpyPaste {
        runtime: Rc<AppRuntime>,
        checked_calls: Arc<Mutex<Vec<(CheckedActivationKind, ActivationPrecondition)>>>,
        legacy_clip_pastes: Arc<Mutex<Vec<(ClipItemId, bool, bool)>>>,
        usage_commits: Arc<Mutex<Vec<ClipItemId>>>,
    }

    impl cbx_ipc::host::PreviewCopyPort for SpyPaste {
        fn execute_raw_text_copy_only(&self, _plain: String) -> Result<(), PlatformError> {
            Ok(())
        }
        fn write_clipboard_with_copy_cue(
            &self,
            payload: &ClipboardPayload,
        ) -> Result<(), PlatformError> {
            self.runtime.write_clipboard_with_copy_cue(payload)
        }
    }

    impl PastePort for SpyPaste {
        fn execute_checked_activation(
            &self,
            kind: CheckedActivationKind,
            precondition: ActivationPrecondition,
        ) -> ActivationOutcome {
            if let Ok(mut g) = self.checked_calls.lock() {
                g.push((kind, precondition));
            }
            ActivationOutcome::Executed {
                stage2_enqueued: true,
            }
        }
        fn execute_paste(
            &self,
            id: ClipItemId,
            shift_held: bool,
            copy_only: bool,
        ) -> Result<(), ClipboardXError> {
            if let Ok(mut g) = self.legacy_clip_pastes.lock() {
                g.push((id, shift_held, copy_only));
            }
            Ok(())
        }
        fn execute_paste_with_mode(
            &self,
            id: ClipItemId,
            effective_plain: bool,
            copy_only: bool,
        ) -> Result<(), ClipboardXError> {
            if let Ok(mut g) = self.legacy_clip_pastes.lock() {
                g.push((id, effective_plain, copy_only));
            }
            Ok(())
        }
        fn execute_raw_text_paste(&self, _plain: String) -> Result<(), PlatformError> {
            Ok(())
        }
        fn write_vault_secret_to_clipboard(
            &self,
            _id: cbx_domain::VaultEntryId,
            _field: cbx_domain::VaultCopyField,
            _epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
        ) -> Result<bool, cbx_domain::ClipboardXError> {
            Ok(true)
        }
        fn execute_vault_autofill(
            &self,
            _id: VaultEntryId,
            _action: AutofillAction,
            _epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
        ) {
        }
        fn execute_quick_paste_slot(
            &self,
            _slot: u8,
            _target_override: Option<QuickPasteTargetOverride>,
        ) {
        }
        fn pending_paste_handoff(&self) -> cbx_ipc::host::PasteHandoff {
            cbx_ipc::host::PasteHandoff::default()
        }
        fn dispatch_pending_auto_paste(
            &self,
            _handoff: cbx_ipc::host::PasteHandoff,
            _target: Option<ForegroundWindowToken>,
        ) {
        }
        fn discard_pending_auto_paste(&self, _handoff: cbx_ipc::host::PasteHandoff) {}
        fn publish_input_session(&self, _session: u64) {}
        fn restore_foreground_now(&self) {}
        fn restore_foreground_target_now(&self, _target: Option<ForegroundWindowToken>) {}
        fn emit_paste_sound_cue_if_enabled(&self) {}
        fn commit_clip_usage(&self, id: ClipItemId) {
            if let Ok(mut g) = self.usage_commits.lock() {
                g.push(id);
            }
        }
        fn paste_queue_snapshot(&self) -> PasteQueueSnapshot {
            PasteQueueSnapshot::default()
        }
        fn reconcile_paste_queue(&self) {}
        fn advance_sequential_paste_queue(
            &self,
            _expected: Option<cbx_ipc::host::QueuePasteGuard>,
        ) -> Result<QueueAdvanceOutcome, ClipboardXError> {
            Ok(QueueAdvanceOutcome::Empty)
        }
        fn toggle_sequential_queue_recording(&self) -> bool {
            false
        }
        fn clear_sequential_paste_queue(&self) {}
        fn enqueue_sequential_paste(&self, _ordered_ids: Vec<ClipItemId>) -> usize {
            0
        }
        fn notify_clip_deleted_for_queue(&self, _id: ClipItemId) {}
    }

    struct SpyHostPorts {
        runtime: Rc<AppRuntime>,
        capture: MockCapture,
        paste: SpyPaste,
    }

    impl HostPorts for SpyHostPorts {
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
            &self.capture
        }
        fn paste(&self) -> &dyn PastePort {
            &self.paste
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
            self.runtime.vault()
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

    fn synthetic_png_bytes() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x64, 0xF8, 0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89,
            0x99, 0x3D, 0x1D, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60,
            0x82,
        ]
    }

    type CheckedCallLog = Arc<Mutex<Vec<(CheckedActivationKind, ActivationPrecondition)>>>;
    type LegacyPasteLog = Arc<Mutex<Vec<(ClipItemId, bool, bool)>>>;

    fn open_spy_panel(
        cx: &mut gpui_kit::TestAppContext,
        runtime: &Rc<AppRuntime>,
        target: &Arc<Mutex<Option<ForegroundWindowToken>>>,
        checked_calls: &CheckedCallLog,
        legacy_pastes: &LegacyPasteLog,
        after_paste_count: &Arc<AtomicUsize>,
    ) -> (VisualTestContext, Entity<HistoryPanel>) {
        let ports: Rc<dyn HostPorts> = Rc::new(SpyHostPorts {
            runtime: runtime.clone(),
            capture: MockCapture {
                target: Arc::clone(target),
                app: Arc::new(Mutex::new(Some("Notes".to_owned()))),
            },
            paste: SpyPaste {
                runtime: runtime.clone(),
                checked_calls: Arc::clone(checked_calls),
                legacy_clip_pastes: Arc::clone(legacy_pastes),
                usage_commits: Arc::new(Mutex::new(Vec::new())),
            },
        });
        let slot: Rc<RefCell<Option<Entity<HistoryPanel>>>> = Rc::new(RefCell::new(None));
        let capture = Rc::clone(&slot);
        let after_paste_cb = Arc::clone(after_paste_count);
        let handle = cx.open_window(size(px(860.0), px(560.0)), move |window, cx| {
            let panel = cx.new(|cx| {
                let host = cbx_client::Host::new(Rc::clone(&ports));
                HistoryPanel::new(
                    crate::ports::test_ports_from_host(&host),
                    Rc::new(ImageRegistry::new(
                        host.query_capability().history(),
                        host.desktop(),
                    )),
                    Rc::new(move |req| {
                        if matches!(req, PanelRequest::AfterPaste) {
                            after_paste_cb.fetch_add(1, Ordering::AcqRel);
                        }
                    }),
                    window,
                    cx,
                )
            });
            *capture.borrow_mut() = Some(panel.clone());
            cbx_ui_primitives::BorderlessWindowRoot::new(panel, window, cx)
        });
        let vcx = VisualTestContext::from_window(handle.into(), cx);
        let Some(panel) = slot.borrow().clone() else {
            panic!("panel missing");
        };
        (vcx, panel)
    }

    #[gpui_kit::test]
    fn focused_first_key_dispatches_once_and_followups_remain_debounced(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use cbx_ui_core::test_support::redraw_headless;
        use gpui_kit::{EntityInputHandler, KeyDownEvent, Keystroke, Modifiers, PlatformInput};

        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("focused-first-search-key");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let runtime = AppRuntime::new_for_headless_ui_test_with_paths(paths).expect("runtime");
        ingest_text(&runtime, "zulu", "Notes", 1_700_000_001_000);
        ingest_text(&runtime, "alpha", "Notes", 1_700_000_002_000);

        let target = Arc::new(Mutex::new(Some(ForegroundWindowToken(1001))));
        let checked_calls = Arc::new(Mutex::new(Vec::new()));
        let legacy_pastes = Arc::new(Mutex::new(Vec::new()));
        let after_paste = Arc::new(AtomicUsize::new(0));
        let (mut vcx, panel) = open_spy_panel(
            cx,
            &runtime,
            &target,
            &checked_calls,
            &legacy_pastes,
            &after_paste,
        );
        vcx.run_until_parked();

        let reset_search = |vcx: &mut VisualTestContext| {
            vcx.update(|window, cx| {
                panel.update(cx, |p, cx| {
                    p.search_input
                        .update(cx, |s, cx| s.set_value("", window, cx));
                    p.test_set_search_query("", cx);
                    p.focus_search_for_typing(window, cx);
                    assert!(p.first_screen_confirmed);
                    assert!(p.is_query_settled_for_activation());
                });
            });
            redraw_headless(vcx);
        };
        reset_search(&mut vcx);

        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.search_input
                    .update(cx, |s, cx| s.set_value("p", window, cx));
            });
        });
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert_eq!(p.search_input.read(cx).value().as_ref(), "p");
            assert!(p.search_query.is_empty());
            assert!(p.pending_search_query.is_none());
        });
        reset_search(&mut vcx);

        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.search_input
                    .update(cx, |s, cx| s.replace_all("p", window, cx));
            });
        });
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert!(p.search_query.is_empty());
            assert_eq!(p.pending_search_query.as_deref(), Some("p"));
        });
        reset_search(&mut vcx);

        let press_z = |vcx: &mut VisualTestContext, prefer_character_input| {
            vcx.update(|window, cx| {
                let result = window.dispatch_event(
                    PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: Keystroke {
                            modifiers: Modifiers::default(),
                            key: "z".into(),
                            key_char: Some("z".into()),
                        },
                        is_held: false,
                        prefer_character_input,
                    }),
                    cx,
                );
                assert!(result.propagate);
            });
        };
        // A raw key followed by marked text must not authorize an eager commit.
        press_z(&mut vcx, true);
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.search_input.update(cx, |s, cx| {
                    EntityInputHandler::replace_and_mark_text_in_range(
                        s,
                        None,
                        "z",
                        Some(1..1),
                        window,
                        cx,
                    );
                });
            });
        });
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert!(p.search_input.read(cx).is_composing());
            assert!(p.search_query.is_empty());
            assert!(p.pending_search_query.is_none());
        });
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.search_input.update(cx, |s, cx| {
                    EntityInputHandler::replace_text_in_range(s, None, "z", window, cx);
                });
            });
        });
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert!(!p.search_input.read(cx).is_composing());
            assert!(p.search_query.is_empty());
            assert_eq!(p.pending_search_query.as_deref(), Some("z"));
        });
        reset_search(&mut vcx);

        press_z(&mut vcx, false);
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert!(p.search_input.read(cx).value().is_empty());
            assert!(p.search_query.is_empty());
            assert!(p.pending_search_query.is_none());
        });
        // Windows delivers the key packet and the actual text in separate updates.
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                assert!(p.is_search_focused(window, cx));
                p.search_input.update(cx, |s, cx| {
                    EntityInputHandler::replace_text_in_range(s, None, "z", window, cx);
                });
            });
        });
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert_eq!(p.search_input.read(cx).value().as_ref(), "z");
            assert_eq!(
                p.search_query, "z",
                "the committed first key must dispatch without advancing the debounce clock"
            );
            assert!(p.pending_search_query.is_none());
        });
        vcx.run_until_parked();
        redraw_headless(&mut vcx);
        let first = vcx.read(|cx| {
            let p = panel.read(cx);
            let first = p.test_first_clip_id().expect("the confirmed z row");
            p.capture_clip_intent_for_id(first)
                .expect("confirmed intent")
        });

        vcx.update(|window, cx| {
            let key = Keystroke::parse("u").expect("following search key");
            assert!(window.dispatch_keystroke(key, cx));
        });
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert_eq!(p.search_input.read(cx).value().as_ref(), "zu");
            assert_eq!(p.search_query, "z");
            assert_eq!(p.pending_search_query.as_deref(), Some("zu"));
            assert!(!p.is_query_settled_for_activation());
        });
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                assert_eq!(
                    p.activate_captured_clip_intent(first, false, None, false, cx),
                    ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::QueryUnsettled,
                    },
                );
            });
        });
        assert!(checked_calls.lock().expect("paste log").is_empty());

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert!(p.search_input.read(cx).value().is_empty());
            assert!(p.search_query.is_empty());
            assert!(p.pending_search_query.is_none());
        });

        reset_search(&mut vcx);
        let writer =
            IndependentWriterLatch::start(&runtime, Duration::from_secs(30)).expect("writer latch");
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                let filter = p.current_view_filter();
                let epochs = p.ports.query().live_epochs();
                p.enqueue_single_flight_query(cx, filter, epochs, true, None, false);
                assert!(p.query_coordinator.has_in_flight());
            });
        });
        vcx.update(|window, cx| {
            let key = Keystroke::parse("z").expect("first search key while busy");
            assert!(window.dispatch_keystroke(key, cx));
        });
        vcx.read(|cx| {
            let p = panel.read(cx);
            assert!(p.search_query.is_empty());
            assert_eq!(p.pending_search_query.as_deref(), Some("z"));
        });
        drop(writer);
        runtime.shell().shutdown_gracefully();
    }

    #[gpui_kit::test]
    fn passive_refresh_binds_only_the_confirmed_unchanged_row(cx: &mut gpui_kit::TestAppContext) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("passive-refresh-enter");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let runtime = AppRuntime::new_for_headless_ui_test_with_paths(paths).expect("runtime");
        ingest_text(&runtime, "older-filtered-row", "Notes", 1_700_000_001_000);
        ingest_text(&runtime, "new-first-row", "Notes", 1_700_000_002_000);

        let target = Arc::new(Mutex::new(Some(ForegroundWindowToken(1001))));
        let checked_calls = Arc::new(Mutex::new(Vec::new()));
        let legacy_pastes = Arc::new(Mutex::new(Vec::new()));
        let after_paste = Arc::new(AtomicUsize::new(0));
        let (mut vcx, panel) = open_spy_panel(
            cx,
            &runtime,
            &target,
            &checked_calls,
            &legacy_pastes,
            &after_paste,
        );
        vcx.run_until_parked();

        for case in [
            "enter",
            "slot",
            "target",
            "selection",
            "reset",
            "anchor",
            "center",
            "filter",
            "queued",
            "reordered",
            "repeat",
        ] {
            *target.lock().expect("target") = Some(ForegroundWindowToken(1001));
            vcx.update(|_, cx| {
                panel.update(cx, |p, cx| {
                    p.test_set_search_query("",cx);
                    p.active_index=Some(0);
                    let epochs=p.ports.query().live_epochs();
                    let mut filter=p.current_view_filter();
                    assert!(p.is_query_settled_for_activation());
                    let index=usize::from(case=="slot");
                    let expected=match &p.rows[index] {
                        crate::RowEntry::Clip(row)=>row.id,
                        _=>unreachable!(),
                    };
                    if case=="filter" { filter.search_query="older".into(); }
                    let anchor=(case=="anchor").then_some(expected);
                    let query=p.query_coordinator.submit(filter.clone(),epochs,case=="reset",anchor,case=="center").expect("single flight").request;
                    checked_calls.lock().expect("trace").clear();
                    if case=="queued" {
                        assert!(p.query_coordinator.submit(filter.clone(),epochs,false,None,false).is_none());
                    }
                    if case=="slot" {p.activate_slot(2,cx);} else {
                        p.defer_displayed_activation(crate::DeferredActivationTarget::Selection);
                    }
                    assert!(checked_calls.lock().expect("trace").is_empty());
                    if matches!(case,"filter"|"queued"|"reset"|"anchor"|"center") {
                        assert!(p.pending_activation.is_none(),"{case}");
                        return;
                    }
                    assert!(p.pending_activation.is_some(),"{case}");
                    match case {
                        "target"=>*target.lock().expect("target")=Some(ForegroundWindowToken(2002)),
                        "selection"=>p.select_index(1,cx),
                        "reordered"=>Rc::make_mut(&mut p.rows).swap(0,1),
                        "repeat"=>p.enqueue_single_flight_query(cx,filter,epochs,false,None,false),
                        _=>{}
                    }
                    let generation=query.query_gen;
                    let response=p.ports.query().execute_query(query);
                    p.finish_query_dispatch(generation,response,false,None,false,cx);
                    assert!(p.pending_activation.is_none());
                    let calls=checked_calls.lock().expect("trace");
                    if matches!(case,"enter"|"slot"|"repeat"){
                        assert!(matches!(&calls[..],[(CheckedActivationKind::Clip{version,..},_)] if version.id==expected),"{case}");
                    } else {assert!(calls.is_empty(),"{case}");}
                });
            });
        }
        assert!(legacy_pastes.lock().expect("legacy").is_empty());
    }

    #[gpui_kit::test]
    fn first_screen_enter_and_slot_revalidate_target_selection_deadline_and_visibility(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("deferred-enter");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let runtime = AppRuntime::new_for_headless_ui_test_with_paths(paths).expect("runtime");
        ingest_text(&runtime, "older-filtered-row", "Notes", 1_700_000_001_000);
        ingest_text(&runtime, "new-first-row", "Notes", 1_700_000_002_000);

        let target = Arc::new(Mutex::new(Some(ForegroundWindowToken(1001))));
        let checked_calls = Arc::new(Mutex::new(Vec::new()));
        let legacy_pastes = Arc::new(Mutex::new(Vec::new()));
        let after_paste = Arc::new(AtomicUsize::new(0));
        let (mut vcx, panel) = open_spy_panel(
            cx,
            &runtime,
            &target,
            &checked_calls,
            &legacy_pastes,
            &after_paste,
        );
        vcx.run_until_parked();
        for case in [
            "slot",
            "slot-changed",
            "slot-reordered",
            "slot-timeout",
            "slot-hidden",
            "hidden",
            "changed",
            "timeout",
            "moved",
            "overlay",
            "passive-search",
            "slot-handoff",
            #[cfg(debug_assertions)]
            "pointer-search",
            "ime-cancel",
            "valid",
            "superseded",
        ] {
            *target.lock().expect("target") = Some(ForegroundWindowToken(1001));
            let (query, expected) = vcx.update(|window, cx| {
                panel.update(cx, |p, cx| {
                    p.test_set_search_query("", cx);
                    let epochs = p.ports.query().live_epochs();
                    let filter = p.current_view_filter();
                    p.active_index = Some(0);
                    p.query_coordinator.note_provisional_projection(
                        epochs.0,
                        epochs.1,
                        epochs.2,
                        cbx_domain::ProjectionRevision(0),
                    );
                    let query = p
                        .query_coordinator
                        .submit(filter, epochs, true, None, false)
                        .expect("single flight")
                        .request;
                    checked_calls.lock().expect("trace").clear();
                    let slot = case.starts_with("slot");
                    let expected = match &p.rows[usize::from(slot)] {
                        crate::RowEntry::Clip(row) => row.id,
                        _ => unreachable!(),
                    };
                    if slot {
                        p.activate_slot(2, cx);
                    } else {
                        assert!(p.defer_displayed_activation(
                            crate::DeferredActivationTarget::Selection
                        ));
                    }
                    assert!(checked_calls.lock().expect("trace").is_empty());
                    match case {
                        "hidden" | "slot-hidden" => {
                            p.dismiss_transient_popovers(cx);
                        }
                        "slot-reordered" => Rc::make_mut(&mut p.rows).swap(0, 1),
                        "changed" | "slot-changed" => {
                            *target.lock().expect("target") = Some(ForegroundWindowToken(1002))
                        }
                        "timeout" | "slot-timeout" => {
                            p.pending_activation.as_mut().expect("activation").started -=
                                Duration::from_secs(1)
                        }
                        "moved" => p.select_index(1, cx),
                        "overlay" => p.confirm_clear_open = true,
                        "passive-search" => {
                            assert!(p.dispatch_shortcut_action(
                                ShortcutAction::FocusSearch,
                                false,
                                true,
                                window,
                                cx,
                            ));
                            assert!(p.is_search_focused(window, cx));
                        }
                        "slot-handoff" => p.focus_search_for_typing(window, cx),
                        "ime-cancel" => {
                            use gpui_kit::EntityInputHandler;
                            p.search_input.update(cx, |s, cx| {
                                EntityInputHandler::replace_and_mark_text_in_range(
                                    s,
                                    None,
                                    "ni",
                                    Some(2..2),
                                    window,
                                    cx,
                                );
                            });
                            p.sync_ime_composition(cx);
                            assert!(p.ime_composing);
                            assert!(p.pending_activation.is_none());
                            p.search_input.update(cx, |s, cx| {
                                EntityInputHandler::replace_text_in_range(s, None, "", window, cx);
                            });
                            p.sync_ime_composition(cx);
                            assert!(!p.ime_composing);
                        }
                        "valid" | "superseded" => {
                            let mut refresh = p.current_view_filter();
                            if case == "superseded" {
                                refresh.search_query = "older".into();
                            }
                            p.enqueue_single_flight_query(cx, refresh, epochs, false, None, false);
                            assert_eq!(p.pending_activation.is_some(), case == "valid");
                        }
                        _ => {}
                    }
                    (query, expected)
                })
            });
            #[cfg(debug_assertions)]
            if case == "pointer-search" {
                use cbx_ui_core::test_support::{click_debug_selector, redraw_headless};
                redraw_headless(&mut vcx);
                assert!(vcx.read(|cx| panel.read(cx).pending_activation.is_some()));
                click_debug_selector(&mut vcx, "topbar-search-box", gpui_kit::Modifiers::none());
                assert!(vcx.read(|cx| panel.read(cx).pending_activation.is_none()));
            }
            vcx.update(|_, cx| {
                panel.update(cx, |p, cx| {
                    let gen_id = query.query_gen;
                    let response = p.ports.query().execute_query(query);
                    p.finish_query_dispatch(gen_id, response, true, None, false, cx);
                    p.confirm_clear_open = false;
                    assert!(p.pending_activation.is_none());
                    let calls = checked_calls.lock().expect("trace");
                    if matches!(case, "valid" | "slot") {
                        assert!(matches!(&calls[..], [(CheckedActivationKind::Clip { version, .. }, _)] if version.id == expected), "{case}");
                    } else {
                        assert!(calls.is_empty(), "{case}");
                    }
                });
            });
        }
        assert!(legacy_pastes.lock().expect("legacy").is_empty());
    }

    #[gpui_kit::test]
    fn clearing_search_waits_for_an_activatable_first_row(cx: &mut gpui_kit::TestAppContext) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("clear-search-activation");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let runtime = AppRuntime::new_for_headless_ui_test_with_paths(paths).expect("runtime");
        ingest_text(&runtime, "older-filtered-row", "Notes", 1_700_000_001_000);
        ingest_text(&runtime, "new-first-row", "Notes", 1_700_000_002_000);

        let target = Arc::new(Mutex::new(Some(ForegroundWindowToken(1001))));
        let checked_calls = Arc::new(Mutex::new(Vec::new()));
        let legacy_pastes = Arc::new(Mutex::new(Vec::new()));
        let after_paste = Arc::new(AtomicUsize::new(0));
        let (mut vcx, panel) = open_spy_panel(
            cx,
            &runtime,
            &target,
            &checked_calls,
            &legacy_pastes,
            &after_paste,
        );
        vcx.run_until_parked();
        let expected = vcx.read(|cx| {
            panel
                .read(cx)
                .test_first_clip_id()
                .expect("initial first row")
        });
        let filtered_intent = vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.search_input
                    .update(cx, |input, cx| input.set_value("older", window, cx));
                p.test_set_search_query("older", cx);
                let filtered = p.test_first_clip_id().expect("filtered row");
                assert_ne!(filtered, expected);
                p.capture_clip_intent_for_id(filtered)
                    .expect("filtered intention")
            })
        });

        let writer =
            IndependentWriterLatch::start(&runtime, Duration::from_secs(30)).expect("writer latch");
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.search_input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                p.schedule_search_query(String::new(), cx);
                assert!(p.dispatch_shortcut_action(
                    ShortcutAction::PasteOrAutofill,
                    true,
                    true,
                    window,
                    cx
                ));
                assert!(!p.is_query_settled_for_activation());
                assert!(
                    p.rows.is_empty(),
                    "clearing must not show an unconfirmed first row"
                );
                assert!(
                    p.active_index.is_none()
                        && p.selected_item.is_none()
                        && p.prepared_preview.is_none()
                );
            });
        });
        assert!(!writer.is_released());
        assert!(checked_calls.lock().expect("paste log").is_empty());
        assert_eq!(after_paste.load(Ordering::Acquire), 0);
        drop(writer);
        vcx.run_until_parked();
        assert!(checked_calls.lock().expect("paste log").is_empty());

        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                assert!(p.is_query_settled_for_activation());
                assert_eq!(p.test_first_clip_id(), Some(expected));
                assert_eq!(p.active_index, Some(0));
                assert_eq!(
                    p.activate_captured_clip_intent(filtered_intent, false, None, false, cx),
                    ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::ViewOrQueryGenerationMismatch
                    }
                );
                assert!(p.dispatch_shortcut_action(
                    ShortcutAction::PasteOrAutofill,
                    true,
                    true,
                    window,
                    cx
                ));
                let fresh_intent = p
                    .capture_clip_intent_for_id(expected)
                    .expect("confirmed intention");
                assert!(
                    p.ports
                        .commands()
                        .execute_delete_item(DeleteItemCommand {
                            command_id: CommandId(907_001),
                            id: expected,
                            expected_dataset_epoch: None,
                            expected_updated_at_ms: None,
                        })
                        .is_committed()
                );
                assert_eq!(
                    p.activate_captured_clip_intent(fresh_intent, false, None, false, cx),
                    ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::AuthorizationRevoked
                    }
                );
            });
        });
        let calls = checked_calls.lock().expect("paste log");
        assert!(
            matches!(&calls[..], [(CheckedActivationKind::Clip { version, .. }, _)] if version.id == expected)
        );
        assert_eq!(after_paste.load(Ordering::Acquire), 1);
        drop(calls);

        let hide_requests = Rc::new(Cell::new(0));
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                let hides = Rc::clone(&hide_requests);
                p.on_request = Rc::new(move |request| {
                    if matches!(request, PanelRequest::HideWindow) {
                        hides.set(hides.get() + 1);
                    }
                });
                p.search_input
                    .update(cx, |input, cx| input.set_value("older", window, cx));
                p.test_set_search_query("older", cx);
                assert!(p.dispatch_shortcut_action(
                    ShortcutAction::HideOrClearSearch,
                    true,
                    false,
                    window,
                    cx
                ));
                assert!(p.search_query.is_empty());
                assert!(p.search_input.read(cx).value().is_empty());
                assert_eq!(hide_requests.get(), 0);
                assert!(p.dispatch_shortcut_action(
                    ShortcutAction::HideOrClearSearch,
                    true,
                    true,
                    window,
                    cx
                ));
                assert_eq!(hide_requests.get(), 1);
            });
        });
        runtime.history().shutdown();
    }

    #[gpui_kit::test]
    fn rev06_a_pointer_press_to_release_blocks_query_change_deletion_and_cross_dataset_id_reuse(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("rev06_a_press_release");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_paths(paths) else {
            panic!("failed to construct headless runtime");
        };
        ingest_text(&runtime, "alpha-only-clip", "Notes", 1_700_000_001_000);
        ingest_text(&runtime, "beta-only-clip", "Notes", 1_700_000_002_000);

        let target = Arc::new(Mutex::new(Some(ForegroundWindowToken(1001))));
        let checked_calls = Arc::new(Mutex::new(Vec::new()));
        let legacy_pastes = Arc::new(Mutex::new(Vec::new()));
        let after_paste = Arc::new(AtomicUsize::new(0));
        let (mut vcx, panel) = open_spy_panel(
            cx,
            &runtime,
            &target,
            &checked_calls,
            &legacy_pastes,
            &after_paste,
        );
        vcx.run_until_parked();

        // 1. Capture intent at pointer-down on alpha, switch query to "beta", then release.
        let alpha_intent = vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                let alpha_id = p
                    .rows
                    .iter()
                    .find_map(|r| match r {
                        RowEntry::Clip(s) if s.preview_text.contains("alpha") => Some(s.id),
                        _ => None,
                    })
                    .expect("alpha clip present");
                let intent = p.capture_clip_intent_for_id(alpha_id).expect("intent");
                p.search_input
                    .update(cx, |s, cx| s.set_value("beta".to_owned(), window, cx));
                p.test_set_search_query("beta", cx);
                let out1 = p.activate_captured_clip_intent(intent.clone(), false, None, false, cx);
                assert_eq!(
                    out1,
                    ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::ViewOrQueryGenerationMismatch
                    }
                );
                // Attempting to capture a new intent for missing row must return None (zero bypass).
                assert!(p.capture_clip_intent_for_id(alpha_id).is_none());
                intent
            })
        });

        // 2. Capture intent on beta, delete beta before release.
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                let beta_id = p.test_first_clip_id().expect("beta clip present");
                let beta_intent = p.capture_clip_intent_for_id(beta_id).expect("beta intent");
                let del = p.ports.commands().execute_delete_item(DeleteItemCommand {
                    command_id: CommandId(906_001),
                    id: beta_id,
                    expected_dataset_epoch: None,
                    expected_updated_at_ms: None,
                });
                assert!(del.is_committed());
                let out2 = p.activate_captured_clip_intent(beta_intent, false, None, false, cx);
                assert_eq!(
                    out2,
                    ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::AuthorizationRevoked
                    }
                );
            });
        });

        // 3. Cross-dataset reuse of identical ClipItemId: open a brand-new dataset/panel whose
        //    first clip reuses the exact same `ClipItemId(1)` as `alpha_intent`, then attempt to
        //    replay `alpha_intent` on the new panel/dataset.
        let dir2 = IsolatedTestDir::new("rev06_a_dataset_b");
        let root2 = dir2.path();
        let paths2 = cbx_config::AppPaths::from_root_with_meta(
            root2.clone(),
            root2,
            cbx_config::DataDirSource::Portable,
        );
        let Ok(runtime2) = AppRuntime::new_for_headless_ui_test_with_paths(paths2) else {
            panic!("failed to construct second runtime");
        };
        ingest_text(
            &runtime2,
            "completely-different-dataset-b-secret",
            "Notes",
            1_700_000_009_000,
        );
        let (mut vcx2, panel2) = open_spy_panel(
            cx,
            &runtime2,
            &target,
            &checked_calls,
            &legacy_pastes,
            &after_paste,
        );
        vcx2.run_until_parked();
        vcx2.update(|_, cx| {
            panel2.update(cx, |p2, cx| {
                assert_eq!(p2.test_first_clip_id(), Some(alpha_intent.version.id));
                let out3 =
                    p2.activate_captured_clip_intent(alpha_intent.clone(), false, None, false, cx);
                assert!(matches!(
                    out3,
                    ActivationOutcome::CancelledBeforeWrite { .. }
                ));
            });
        });

        assert!(checked_calls.lock().map(|g| g.is_empty()).unwrap_or(false));
        assert!(legacy_pastes.lock().map(|g| g.is_empty()).unwrap_or(false));
        assert_eq!(after_paste.load(Ordering::Acquire), 0);

        runtime.history().shutdown();
        runtime2.history().shutdown();
    }

    #[gpui_kit::test]
    fn rev06_b_enter_slot_click_drag_fallback_and_ocr_enforce_version_auth_and_target(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("rev06_b_all_entries");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_paths(paths) else {
            panic!("failed to construct headless runtime");
        };
        ingest_text(&runtime, "plain-entry-v1", "Notes", 1_700_000_001_000);
        let img_id = runtime
            .history()
            .ingest_event(CapturedClipboardEvent {
                payload: ClipboardPayload::Image {
                    png_bytes: synthetic_png_bytes(),
                    width: 1,
                    height: 1,
                },
                source_app_name: Some("Notes".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 1_700_000_002_000,
                native_formats: Vec::new(),
            })
            .expect("ingest image")
            .expect("image id");
        runtime
            .engine
            .update_ocr_text(img_id, "OCR-TOKEN-9988")
            .expect("ocr");

        let target = Arc::new(Mutex::new(Some(ForegroundWindowToken(1001))));
        let checked_calls = Arc::new(Mutex::new(Vec::new()));
        let legacy_pastes = Arc::new(Mutex::new(Vec::new()));
        let after_paste = Arc::new(AtomicUsize::new(0));
        let (mut vcx, panel) = open_spy_panel(
            cx,
            &runtime,
            &target,
            &checked_calls,
            &legacy_pastes,
            &after_paste,
        );
        vcx.run_until_parked();

        // 1. Capture intent before foreground switches, then change foreground target to 2002;
        //    click and drag-fallback must cancel before write.
        let img_intent = vcx.read(|cx| {
            panel
                .read(cx)
                .capture_clip_intent_for_id(img_id)
                .expect("img intent")
        });
        if let Ok(mut t) = target.lock() {
            *t = Some(ForegroundWindowToken(2002));
        }
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                let click_out =
                    p.activate_captured_clip_intent(img_intent.clone(), false, None, false, cx);
                assert_eq!(
                    click_out,
                    ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::ForegroundTargetChanged
                    }
                );
                // Drag-fallback with stale target intent must also cancel with zero side effects.
                p.row_icon_drag = Some(RowIconDragState {
                    item_id: img_id,
                    intent: img_intent.clone(),
                    source_row_index: 0,
                    is_top_pinned: false,
                    start_pos: gpui_kit::point(px(10.0), px(10.0)),
                    active: false,
                    target_pinned_index: None,
                });
                let drag = p.row_icon_drag.take().expect("drag state");
                let drag_out = p.activate_captured_clip_intent(drag.intent, false, None, false, cx);
                assert_eq!(
                    drag_out,
                    ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::ForegroundTargetChanged
                    }
                );
            });
        });
        assert!(checked_calls.lock().map(|g| g.is_empty()).unwrap_or(false));

        // 2. Restore target 1001, mutate item version, verify old intent rejected by ItemVersionMismatch.
        if let Ok(mut t) = target.lock() {
            *t = Some(ForegroundWindowToken(1001));
        }
        let mut stale_version_intent = img_intent.clone();
        stale_version_intent.version.content_hash = "mutated-hash".to_owned();
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                let ver_out =
                    p.activate_captured_clip_intent(stale_version_intent, false, None, false, cx);
                assert_eq!(
                    ver_out,
                    ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::ItemVersionMismatch
                    }
                );
            });
        });

        // 3. Normal paths: Enter (Shift on image -> OCR branch), numeric slot 2 (plain text),
        //    click, and drag-fallback each execute exactly once through checked activation.
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                p.select_index(0, cx);
                // Enter with Shift on image clip with OCR -> ClipOcrText branch.
                p.activate_selected(true, cx);
                // Numeric quick-paste slot 2 -> plain clip branch.
                p.activate_slot(2, cx);
                // Valid pointer click on slot 1.
                let fresh_intent = p.capture_clip_intent_for_id(img_id).expect("fresh intent");
                let click_ok =
                    p.activate_captured_clip_intent(fresh_intent.clone(), false, None, false, cx);
                assert!(click_ok.is_executed());
                // Valid drag-fallback click.
                let drag_ok = p.activate_captured_clip_intent(fresh_intent, false, None, false, cx);
                assert!(drag_ok.is_executed());
            });
        });

        let calls = checked_calls.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(calls.len(), 4);
        assert!(matches!(
            calls[0].0,
            CheckedActivationKind::ClipOcrText { ref ocr_text, copy_only: false, .. } if ocr_text == "OCR-TOKEN-9988"
        ));
        assert!(matches!(
            calls[1].0,
            CheckedActivationKind::Clip {
                copy_only: false,
                ..
            }
        ));
        assert!(matches!(
            calls[2].0,
            CheckedActivationKind::Clip {
                version: ClipVersionFingerprint { id, .. },
                ..
            } if id == img_id
        ));
        assert!(matches!(
            calls[3].0,
            CheckedActivationKind::Clip {
                version: ClipVersionFingerprint { id, .. },
                ..
            } if id == img_id
        ));
        assert_eq!(after_paste.load(Ordering::Acquire), 4);
        assert!(legacy_pastes.lock().map(|g| g.is_empty()).unwrap_or(false));

        runtime.history().shutdown();
    }

    #[test]
    fn rev06_c_host_pre_write_revocation_cancels_cleanly_and_committed_write_never_replays() {
        let dir = IsolatedTestDir::new("rev06_c_host_precondition");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_paths(paths) else {
            panic!("failed to construct headless runtime");
        };
        ingest_text(&runtime, "host-checked-payload", "Notes", 1_700_000_001_000);
        let snap = runtime.history().render_snapshot();
        let summary = snap.clips[0].clone();
        let version = ClipVersionFingerprint::from_summary(&summary);
        let (ds, vault, priv_ep) = runtime.history().live_epochs();

        // 1. Pre-write revocation: delete clip after authorization capture but before host
        //    executes clipboard write -> CancelledBeforeWrite with zero clipboard/usage side effect.
        let del = runtime.history().execute_delete_item(DeleteItemCommand {
            command_id: CommandId(906_002),
            id: summary.id,
            expected_dataset_epoch: None,
            expected_updated_at_ms: None,
        });
        assert!(del.is_committed());

        let cancelled = runtime.execute_checked_activation(
            CheckedActivationKind::Clip {
                version: version.clone(),
                shift_held: false,
                explicit_plain: Some(true),
                transform: None,
                copy_only: true,
            },
            ActivationPrecondition {
                dataset_epoch: ds,
                vault_epoch: vault,
                privacy_epoch: priv_ep,
                expected_foreground: None,
            },
        );
        assert_eq!(
            cancelled,
            ActivationOutcome::CancelledBeforeWrite {
                reason: ActivationCancelReason::AuthorizationRevoked
            }
        );

        // 2. Valid activation on a fresh clip: executes once, commits usage, and a subsequent
        //    revocation/stale replay neither falsely claims the earlier execution did not occur
        //    nor auto-replays a second write.
        ingest_text(
            &runtime,
            "host-committed-payload-v2",
            "Notes",
            1_700_000_005_000,
        );
        let snap2 = runtime.history().render_snapshot();
        let sum2 = snap2
            .clips
            .iter()
            .find(|c| c.preview_text.contains("host-committed-payload-v2"))
            .expect("second clip present")
            .clone();
        let ver2 = ClipVersionFingerprint::from_summary(&sum2);
        let (ds2, vault2, priv2) = runtime.history().live_epochs();

        // Simulate committed copy-only checked activation.
        let first = runtime.execute_checked_activation(
            CheckedActivationKind::Clip {
                version: ver2.clone(),
                shift_held: false,
                explicit_plain: Some(true),
                transform: None,
                copy_only: true,
            },
            ActivationPrecondition {
                dataset_epoch: ds2,
                vault_epoch: vault2,
                privacy_epoch: priv2,
                expected_foreground: None,
            },
        );
        assert!(
            matches!(
                first,
                ActivationOutcome::Executed {
                    stage2_enqueued: false
                }
            ),
            "valid checked activation must execute once and report Executed honestly: {first:?}"
        );

        // Now bump privacy epoch (late revocation after side effect already committed):
        // replaying the old precondition must cancel without auto-replaying a second write.
        runtime.engine.revocation_gate().bump_privacy_epoch();
        let late_replay = runtime.execute_checked_activation(
            CheckedActivationKind::Clip {
                version: ver2,
                shift_held: false,
                explicit_plain: Some(true),
                transform: None,
                copy_only: true,
            },
            ActivationPrecondition {
                dataset_epoch: ds2,
                vault_epoch: vault2,
                privacy_epoch: priv2,
                expected_foreground: None,
            },
        );
        assert_eq!(
            late_replay,
            ActivationOutcome::CancelledBeforeWrite {
                reason: ActivationCancelReason::AuthorizationRevoked
            }
        );

        runtime.history().shutdown();
    }
    #[gpui_kit::test]
    fn stale_clean_menu_cannot_paste_an_item_filtered_out_of_the_view(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("stale-clean-menu");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let runtime = AppRuntime::new_for_headless_ui_test_with_paths(paths).expect("runtime");
        ingest_text(&runtime, "older-filtered-row", "Notes", 1_700_000_001_000);
        ingest_text(&runtime, "new-first-row", "Notes", 1_700_000_002_000);
        let target = Arc::new(Mutex::new(Some(ForegroundWindowToken(1001))));
        let checked = Arc::new(Mutex::new(Vec::new()));
        let legacy = Arc::new(Mutex::new(Vec::new()));
        let after = Arc::new(AtomicUsize::new(0));
        let (mut vcx, panel) = open_spy_panel(cx, &runtime, &target, &checked, &legacy, &after);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                let id = p.test_first_clip_id().expect("initial row");
                let intent = p.capture_clip_intent_for_id(id).expect("menu intent");
                p.search_input
                    .update(cx, |input, cx| input.set_value("older", window, cx));
                p.test_set_search_query("older", cx);
                assert_ne!(p.test_first_clip_id().expect("filtered row"), id);
                assert!(p.capture_clip_intent_for_id(id).is_none());
                p.execute_context_menu_action(
                    crate::ContextMenuAction::ClipCleanTransform {
                        intent,
                        kind: cbx_domain::TextTransformKind::Trim,
                        copy_only: false,
                    },
                    window,
                    cx,
                );
            });
        });
        runtime.history().shutdown();
        assert_eq!(
            after.load(Ordering::SeqCst),
            0,
            "stale clean paste completed"
        );
        assert!(checked.lock().expect("checked").is_empty());
        assert!(legacy.lock().expect("legacy").is_empty());
    }
    #[test]
    fn checked_clean_copy_writes_only_transformed_plain_text_and_rejects_deleted_source() {
        let dir = IsolatedTestDir::new("checked-clean-copy");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root,
            cbx_config::DataDirSource::Portable,
        );
        let runtime = AppRuntime::new_for_headless_ui_test_with_paths(paths).expect("runtime");
        ingest_text(&runtime, "Alpha   Bravo 中文", "Notes", 1_700_000_001_000);
        let snap = runtime.history().render_snapshot();
        let summary = &snap.clips[0];
        let (dataset_epoch, vault_epoch, privacy_epoch) = runtime.history().live_epochs();
        let run = |transform| {
            runtime.execute_checked_activation(
                CheckedActivationKind::Clip {
                    version: ClipVersionFingerprint::from_summary(summary),
                    shift_held: false,
                    explicit_plain: None,
                    copy_only: true,
                    transform: Some(transform),
                },
                ActivationPrecondition {
                    dataset_epoch,
                    vault_epoch,
                    privacy_epoch,
                    expected_foreground: None,
                },
            )
        };
        assert!(matches!(
            run(cbx_domain::TextTransformKind::Uppercase),
            ActivationOutcome::Executed {
                stage2_enqueued: false
            }
        ));
        let check = || {
            let value = runtime
                .platform
                .read_clipboard_snapshot()
                .expect("test clipboard");
            assert!(
                matches!(value, Some(ClipboardPayload::Text { plain }) if plain == "ALPHA   BRAVO 中文")
            );
        };
        check();
        assert!(
            runtime
                .history()
                .execute_delete_item(DeleteItemCommand::new(summary.id))
                .is_committed()
        );
        assert!(matches!(
            run(cbx_domain::TextTransformKind::Lowercase),
            ActivationOutcome::CancelledBeforeWrite { .. }
        ));
        check();
        runtime.history().shutdown();
    }

    mod menu;
}
