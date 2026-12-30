use super::*;

#[gpui_kit::test]
fn first_screen_keys_bind_only_the_already_queued_matching_confirmation(
    cx: &mut gpui_kit::TestAppContext,
) {
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let dir = IsolatedTestDir::new("queued-confirmation");
    let root = dir.path();
    let paths = cbx_config::AppPaths::from_root_with_meta(
        root.clone(),
        root,
        cbx_config::DataDirSource::Portable,
    );
    let runtime = AppRuntime::new_for_headless_ui_test_with_paths(paths).expect("runtime");
    ingest_text(&runtime, "confirmed clip", "Notes", 1_700_000_001_000);
    let target = Arc::new(Mutex::new(Some(ForegroundWindowToken(1001))));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let legacy = Arc::new(Mutex::new(Vec::new()));
    let dismiss = Arc::new(AtomicUsize::new(0));
    let (mut vcx, panel) = open_spy_panel(cx, &runtime, &target, &calls, &legacy, &dismiss);
    vcx.run_until_parked();
    for case in [
        "enter",
        "copy",
        "target",
        "reset",
        "filter",
        "superseded",
        "anchor",
        "hidden",
    ] {
        *target.lock().expect("target") = Some(ForegroundWindowToken(1001));
        calls.lock().expect("calls").clear();
        dismiss.store(0, Ordering::Release);
        let (request, expected) = vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.test_set_search_query("", cx);
                p.focus_panel_host(window, cx);
                p.active_index = Some(0);
                let crate::RowEntry::Clip(row) = &p.rows[0] else {
                    panic!("expected row")
                };
                let id = row.id;
                let epochs = p.ports.query().live_epochs();
                let mut filter = p.current_view_filter();
                p.query_coordinator.note_provisional_projection(
                    epochs.0,
                    epochs.1,
                    epochs.2,
                    cbx_domain::ProjectionRevision(0),
                );
                let request = p
                    .query_coordinator
                    .submit(filter.clone(), epochs, true, None, false)
                    .expect("first")
                    .request;
                if case == "filter" {
                    filter.search_query = "different".into();
                }
                p.enqueue_single_flight_query(
                    cx,
                    filter.clone(),
                    epochs,
                    case == "reset",
                    (case == "anchor").then_some(id),
                    false,
                );
                if case == "superseded" {
                    p.enqueue_single_flight_query(cx, filter, epochs, false, None, false);
                }
                (request, id)
            })
        });
        let chord = if case == "copy" {
            if runtime.shell().capabilities().primary_modifier_is_command {
                "cmd-enter"
            } else {
                "ctrl-enter"
            }
        } else {
            "enter"
        };
        vcx.simulate_keystrokes(chord);
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                assert!(calls.lock().expect("calls").is_empty(), "{case}");
                let eligible = matches!(case, "enter" | "copy" | "hidden" | "target");
                assert_eq!(p.pending_activation.is_some(), eligible, "{case}");
                if let Some(pending) = &p.pending_activation {
                    assert_eq!(pending.intent.query_gen.0, request.query_gen.0 + 1);
                }
                if case == "target" {
                    *target.lock().expect("target") = Some(ForegroundWindowToken(2002));
                }
                if case == "hidden" {
                    p.dismiss_transient_popovers(cx);
                }
                let generation = request.query_gen;
                let response = p.ports.query().execute_query(request);
                p.finish_query_dispatch(generation, response, true, None, false, cx);
                assert!(calls.lock().expect("calls").is_empty(), "{case}");
            })
        });
        vcx.run_until_parked();
        let recorded = calls.lock().expect("trace");
        let accepted = matches!(case, "enter" | "copy");
        assert_eq!(recorded.len(), usize::from(accepted), "{case}");
        if accepted {
            assert!(
                matches!(&recorded[0].0,CheckedActivationKind::Clip {version,copy_only, explicit_plain,..}
                if version.id==expected && *copy_only==(case=="copy") && *explicit_plain==(case=="copy").then_some(false))
            );
        }
        assert_eq!(
            dismiss.load(Ordering::Acquire),
            usize::from(accepted),
            "{case}"
        );
        assert!(vcx.read(|cx| panel.read(cx).pending_activation.is_none()));
    }
    assert!(legacy.lock().expect("legacy").is_empty());
    runtime.history().shutdown();
}
