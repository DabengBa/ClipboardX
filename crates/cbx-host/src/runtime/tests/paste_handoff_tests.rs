use std::io;
use std::sync::atomic::{AtomicBool, AtomicIsize};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use cbx_domain::{HotkeyEventKind, PlatformCapabilities, SimulatedKey};
use cbx_platform_shared::{
    GlobalHotkeySlots, HotkeyRegistrationIssueCallback, HotkeySubscription, InputBackend,
    OrdinaryPasteDispatch, PasteShortcut, SystemBackend, WindowFocusBackend,
};

use super::*;
use crate::test_support::{IsolatedTestDir, acquire_headless_ui_test_lock};

type InjectionBarrier = Mutex<Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>>;

fn arm(barrier: &InjectionBarrier) -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    *barrier.lock().expect("injection barrier") = Some((entered_tx, release_rx));
    (entered_rx, release_tx)
}

fn pause(barrier: &InjectionBarrier) {
    let blocked = barrier.lock().expect("injection barrier").take();
    if let Some((entered, release)) = blocked {
        entered.send(()).expect("report backend entry");
        release
            .recv_timeout(Duration::from_secs(3))
            .expect("release backend");
    }
}

struct TestDesktop {
    target: AtomicIsize,
    trusted: AtomicBool,
    foreground_capture: AtomicBool,
    deliveries: Mutex<Vec<ForegroundWindowToken>>,
    blocked_injection: InjectionBarrier,
    blocked_send: InjectionBarrier,
}

impl WindowFocusBackend for TestDesktop {
    fn query_active_window_info(&self) -> cbx_domain::ActiveWindowInfo {
        cbx_domain::ActiveWindowInfo {
            app_name: (self.target.load(Ordering::Acquire) == 1).then(|| "Editor".into()),
            ..Default::default()
        }
    }

    fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
        Some(ForegroundWindowToken(self.target.load(Ordering::Acquire)))
    }

    fn is_foreground_window(&self, token: ForegroundWindowToken) -> bool {
        self.capture_foreground_window() == Some(token)
    }
}

impl InputBackend for TestDesktop {
    fn is_hotkey_modifier_held(&self, _: &str) -> bool {
        false
    }
    fn is_hotkey_main_key_held(&self, _: &str) -> bool {
        false
    }
    fn are_any_modifiers_held(&self) -> bool {
        false
    }
    fn is_left_mouse_button_down(&self) -> bool {
        false
    }
    fn is_any_mouse_button_down(&self) -> bool {
        false
    }
    fn is_accessibility_trusted(&self) -> bool {
        self.trusted.load(Ordering::Acquire)
    }
    fn send_native_paste_with_shortcut(
        &self,
        _: PasteShortcut,
        _target: Option<cbx_domain::ForegroundWindowToken>,
    ) -> Option<Result<(), PlatformError>> {
        pause(&self.blocked_send);
        let target = ForegroundWindowToken(self.target.load(Ordering::Acquire));
        self.deliveries.lock().expect("delivery trace").push(target);
        Some(Ok(()))
    }
    fn send_native_ordinary_paste(
        &self,
        shortcut: PasteShortcut,
        target: Option<cbx_domain::ForegroundWindowToken>,
        dispatch: &OrdinaryPasteDispatch<'_>,
    ) -> Result<(), PlatformError> {
        pause(&self.blocked_injection);
        dispatch(&mut || {
            self.send_native_paste_with_shortcut(shortcut, target)
                .expect("fake backend")
        })
    }
    fn send_native_key_tap(&self, _: SimulatedKey) -> Option<Result<(), PlatformError>> {
        None
    }
    fn register_global_hotkeys(
        &self,
        _: &GlobalHotkeySlots,
        _: Option<HotkeyEventKind>,
        _: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        Err(PlatformError::unsupported(
            "test desktop has no native shortcut hook",
        ))
    }
}

impl SystemBackend for TestDesktop {
    fn detect_capabilities(&self) -> PlatformCapabilities {
        let mut caps = PlatformCapabilities::windows_desktop();
        caps.accessibility_granted = self.trusted.load(Ordering::Acquire);
        caps.foreground_window_capture = self.foreground_capture.load(Ordering::Acquire);
        caps
    }
    fn local_utc_offset_seconds(&self) -> i32 {
        0
    }
    fn trim_allocator_caches(&self) {}
    fn show_native_confirm_dialog(&self, _: &str, _: &str, _: &str) -> io::Result<bool> {
        Ok(false)
    }
    fn open_external_url(&self, _: &str) -> Result<(), PlatformError> {
        Err(PlatformError::unsupported(
            "test desktop does not open URLs",
        ))
    }
    fn reveal_file_in_os(&self, _: &str) -> Result<(), PlatformError> {
        Err(PlatformError::unsupported(
            "test desktop does not reveal files",
        ))
    }
}

/// Wait until all earlier work on the production serial paste worker has finished.
fn flush(runtime: &AppRuntime) {
    let (done, finished) = mpsc::sync_channel(1);
    runtime
        .dispatch
        .paste_executor
        .enqueue(move || {
            done.send(()).expect("waiting test");
        })
        .expect("queue test barrier");
    finished
        .recv_timeout(Duration::from_secs(4))
        .expect("paste worker finished");
}

fn isolated_target_runtime(
    directory: &IsolatedTestDir,
    alpha: ForegroundWindowToken,
) -> (std::rc::Rc<AppRuntime>, Arc<TestDesktop>) {
    let desktop = Arc::new(TestDesktop {
        target: AtomicIsize::new(alpha.0),
        trusted: AtomicBool::new(true),
        foreground_capture: AtomicBool::new(true),
        deliveries: Mutex::new(Vec::new()),
        blocked_injection: Mutex::new(None),
        blocked_send: Mutex::new(None),
    });
    let mut bundle = crate::platform_bundle::resolve_headless_test_platform_bundle();
    let platform = Arc::get_mut(&mut bundle).expect("isolated platform bundle");
    platform.window_focus = desktop.clone();
    platform.input = desktop.clone();
    platform.system = desktop.clone();
    let runtime = AppRuntime::new_for_headless_ui_test_with_platform(
        cbx_config::AppPaths::from_root(directory.path().to_path_buf()),
        bundle,
    )
    .expect("isolated paste runtime");
    runtime.publish_input_session(1);
    (runtime, desktop)
}

#[test]
fn queue_switch_drops_the_previous_app_before_the_clipboard_write() {
    let _lock = acquire_headless_ui_test_lock();
    let directory = IsolatedTestDir::new("queue_target_metadata");
    let alpha = ForegroundWindowToken(1);
    let beta = ForegroundWindowToken(2);
    let (runtime, desktop) = isolated_target_runtime(&directory, alpha);
    runtime.update_config(|cfg| cfg.portable.paste_mode = cbx_domain::PasteActionMode::AutoPaste);
    runtime.remember_foreground_window();
    assert_eq!(
        runtime.last_foreground_app_name().as_deref(),
        Some("Editor")
    );
    crate::test_support::ingest_text(
        &runtime,
        "queue target fixture",
        "Editor",
        1_700_000_101_000,
    );
    let id = runtime.render_snapshot().clips[0].id;
    runtime.enqueue_sequential_paste(vec![id]);
    desktop.target.store(beta.0, Ordering::Release);
    let outcome = runtime
        .advance_sequential_paste_queue_with_ops(
            None,
            |batch| {
                assert_eq!(runtime.current_foreground_target(), Some(beta));
                assert_eq!(runtime.last_foreground_app_name(), None);
                runtime.write_clipboard_batch_checked(batch)
            },
            |target, _, current| {
                assert!(current());
                assert_eq!(target, Some(beta));
                Ok(())
            },
        )
        .expect("isolated queue");
    assert!(
        matches!(outcome, cbx_shell_fsm::QueueAdvanceOutcome::Completed { item_id, .. } if item_id == id)
    );
    runtime.shutdown_gracefully();
}

#[test]
fn isolated_stage_one_and_stage_two_reject_stale_wrong_or_revoked_targets() {
    let _lock = acquire_headless_ui_test_lock();
    let directory = IsolatedTestDir::new("paste_handoff_target");
    let alpha = ForegroundWindowToken(1);
    let beta = ForegroundWindowToken(2);
    let (runtime, desktop) = isolated_target_runtime(&directory, alpha);
    runtime.remember_foreground_window();
    assert_eq!(runtime.current_foreground_target(), Some(alpha));
    assert_eq!(
        runtime.last_foreground_app_name().as_deref(),
        Some("Editor")
    );
    let old_empty = runtime.pending_paste_handoff();
    let prepare = || {
        runtime
            .execute_raw_text_paste("synthetic handoff fixture".into())
            .expect("memory clipboard");
        let request = runtime.pending_paste_handoff();
        assert!(request.request.is_some());
        request
    };

    crate::test_support::ingest_text(&runtime, "synthetic queue B", "Editor", 1_700_000_101_000);
    let id = runtime.render_snapshot().clips[0].id;
    runtime.enqueue_sequential_paste(vec![id]);
    let (entered, release) = arm(&desktop.blocked_injection);
    runtime.dispatch_pending_auto_paste(prepare(), Some(alpha));
    entered
        .recv_timeout(Duration::from_secs(3))
        .expect("A paused before final guard");
    runtime
        .advance_sequential_paste_queue_with_ops(
            None,
            |batch| runtime.write_clipboard_batch_checked(batch),
            |_, _, _| Ok(()),
        )
        .expect("queue write B");
    release.send(()).expect("resume A");
    flush(&runtime);
    assert!(
        desktop
            .deliveries
            .lock()
            .expect("delivery trace")
            .is_empty(),
        "old A must not inject after B"
    );

    // An out-of-process change can invalidate the clipboard without a new UI session.
    let (entered, release) = arm(&desktop.blocked_injection);
    runtime.dispatch_pending_auto_paste(prepare(), Some(alpha));
    entered
        .recv_timeout(Duration::from_secs(3))
        .expect("pause before external change");
    runtime
        .platform
        .write_clipboard(&cbx_domain::ClipboardPayload::Text {
            plain: "synthetic external".into(),
        })
        .expect("external clipboard fixture");
    release.send(()).expect("resume stale paste");
    flush(&runtime);
    assert!(
        desktop
            .deliveries
            .lock()
            .expect("delivery trace")
            .is_empty()
    );

    let (entered, release) = arm(&desktop.blocked_injection);
    runtime.execute_quick_paste_slot(1, None);
    entered
        .recv_timeout(Duration::from_secs(3))
        .expect("pause quick paste");
    runtime
        .execute_raw_text_copy_only("replacement for quick paste".into())
        .expect("manual copy");
    release.send(()).expect("resume stale quick paste");
    flush(&runtime);
    assert!(
        desktop
            .deliveries
            .lock()
            .expect("delivery trace")
            .is_empty()
    );

    let (entered, release) = arm(&desktop.blocked_injection);
    runtime.dispatch_pending_auto_paste(prepare(), Some(alpha));
    entered
        .recv_timeout(Duration::from_secs(3))
        .expect("pause before vault reservation");
    let reservation = runtime
        .reserve_paste(runtime.pending_paste_handoff())
        .expect("reserve");
    release.send(()).expect("resume replaced request");
    flush(&runtime);
    assert!(
        desktop
            .deliveries
            .lock()
            .expect("delivery trace")
            .is_empty()
    );
    let vault_guard = runtime.paste_guard(reservation);
    runtime
        .execute_raw_text_copy_only("new copy".into())
        .expect("replace reservation");
    assert!(!vault_guard.still_current("vault fixture"));

    let first_request = prepare();
    desktop.target.store(beta.0, Ordering::Release);
    runtime.remember_foreground_window();
    assert_eq!(runtime.current_foreground_target(), Some(beta));
    assert_eq!(runtime.last_foreground_app_name(), None);
    let second_request = prepare();
    runtime.discard_pending_auto_paste(first_request);
    runtime.dispatch_pending_auto_paste(first_request, Some(alpha));
    assert_eq!(runtime.pending_paste_handoff(), second_request);
    runtime.dispatch_pending_auto_paste(second_request, Some(alpha));
    let empty_after_paste = runtime.pending_paste_handoff();
    assert!(empty_after_paste.request.is_none());
    assert_ne!(empty_after_paste, old_empty);
    flush(&runtime);
    assert!(
        desktop
            .deliveries
            .lock()
            .expect("delivery trace")
            .is_empty()
    );

    let lost_focus = prepare();
    desktop.target.store(alpha.0, Ordering::Release);
    runtime.dispatch_pending_auto_paste(lost_focus, Some(beta));
    flush(&runtime);
    assert!(
        desktop
            .deliveries
            .lock()
            .expect("delivery trace")
            .is_empty()
    );

    desktop.target.store(beta.0, Ordering::Release);
    let (release, blocked) = mpsc::sync_channel(1);
    runtime
        .dispatch
        .paste_executor
        .enqueue(move || {
            blocked
                .recv_timeout(Duration::from_secs(3))
                .expect("release paste worker");
        })
        .expect("queue worker barrier");
    runtime.dispatch_pending_auto_paste(prepare(), Some(beta));
    runtime.publish_input_session(2);
    release.send(()).expect("release paste worker");
    flush(&runtime);
    assert!(
        desktop
            .deliveries
            .lock()
            .expect("delivery trace")
            .is_empty()
    );

    runtime.dispatch_pending_auto_paste(prepare(), Some(beta));
    flush(&runtime);
    assert_eq!(*desktop.deliveries.lock().expect("delivery trace"), [beta]);

    let (entered_rx, release_tx) = arm(&desktop.blocked_injection);
    runtime.dispatch_pending_auto_paste(prepare(), Some(beta));
    entered_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("old injection reached backend");
    let replacement = prepare();
    release_tx.send(()).expect("release old injection");
    flush(&runtime);
    assert_eq!(*desktop.deliveries.lock().expect("delivery trace"), [beta]);
    runtime.dispatch_pending_auto_paste(replacement, Some(beta));
    flush(&runtime);
    assert_eq!(
        *desktop.deliveries.lock().expect("delivery trace"),
        [beta, beta]
    );

    let (entered, release) = arm(&desktop.blocked_injection);
    runtime.dispatch_pending_auto_paste(prepare(), Some(beta));
    entered
        .recv_timeout(Duration::from_secs(3))
        .expect("before permission check");
    desktop.trusted.store(false, Ordering::Release);
    release.send(()).expect("release revoked injection");
    flush(&runtime);
    assert_eq!(
        *desktop.deliveries.lock().expect("delivery trace"),
        [beta, beta]
    );

    desktop.trusted.store(true, Ordering::Release);
    desktop.foreground_capture.store(false, Ordering::Release);
    runtime.remember_observation(cbx_platform_shared::ForegroundObservation::Unavailable);
    assert_eq!(runtime.current_foreground_target(), None);
    runtime.dispatch_pending_auto_paste(prepare(), None);
    flush(&runtime);
    assert_eq!(
        *desktop.deliveries.lock().expect("delivery trace"),
        [beta, beta, beta]
    );

    let (entered, release) = arm(&desktop.blocked_injection);
    let superseded = prepare();
    runtime.dispatch_pending_auto_paste(superseded, None);
    entered
        .recv_timeout(Duration::from_secs(3))
        .expect("before tokenless send");
    runtime
        .execute_raw_text_copy_only("synthetic manual copy only".into())
        .expect("memory clipboard");
    assert!(runtime.pending_paste_handoff().request.is_none());
    release.send(()).expect("release tokenless injection");
    flush(&runtime);
    assert_eq!(desktop.deliveries.lock().expect("delivery trace").len(), 3);

    let (entered, release) = arm(&desktop.blocked_injection);
    runtime.dispatch_pending_auto_paste(prepare(), None);
    entered
        .recv_timeout(Duration::from_secs(3))
        .expect("before failing replacement write");
    let origin = runtime.pending_paste_handoff();
    let error = PlatformError::input_simulation("fixture write rejected");
    assert_eq!(
        runtime.write_for_paste_handoff(origin, || Err(error.clone())),
        Err(error)
    );
    assert_ne!(runtime.pending_paste_handoff().watermark, origin.watermark);
    release.send(()).expect("release superseded injection");
    flush(&runtime);
    assert_eq!(desktop.deliveries.lock().expect("delivery trace").len(), 3);

    let (entered, release) = arm(&desktop.blocked_send);
    runtime.dispatch_pending_auto_paste(prepare(), None);
    entered
        .recv_timeout(Duration::from_secs(3))
        .expect("native send in progress");
    let before = runtime.pending_paste_handoff();
    assert!(
        runtime
            .execute_raw_text_copy_only("must not overwrite active paste".into())
            .is_err()
    );
    assert_ne!(runtime.pending_paste_handoff().watermark, before.watermark);
    release
        .send(())
        .expect("UI returned before native send resumed");
    flush(&runtime);
    assert_eq!(desktop.deliveries.lock().expect("delivery trace").len(), 4);

    runtime.shutdown_gracefully();
}
