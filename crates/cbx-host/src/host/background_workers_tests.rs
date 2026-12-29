use cbx_domain::HotkeyEventKind;
use std::rc::Rc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::*;

#[test]
fn worker_owned_hotkey_subscription_bridges_non_send_handle_without_blocking_caller() {
    struct NonSendStubSub {
        _not_send: Rc<()>,
        fired: AtomicBool,
        dropped: Arc<AtomicBool>,
    }

    impl HotkeySubscription for NonSendStubSub {
        fn poll_event(&self) -> Option<cbx_platform_shared::input::TimedHotkey> {
            if !self.fired.swap(true, Ordering::AcqRel) {
                Some(cbx_platform_shared::input::TimedHotkey::observed(
                    HotkeyEventKind::TogglePanelPressed,
                ))
            } else {
                None
            }
        }

        fn is_system_hook_active(&self) -> bool {
            true
        }
    }

    impl Drop for NonSendStubSub {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
    let dropped = Arc::new(AtomicBool::new(false));
    let dropped_in_worker = Arc::clone(&dropped);

    let proxy = WorkerOwnedHotkeySubscription::spawn(
        move || {
            let _ = release_rx.recv_timeout(Duration::from_secs(2));
            Ok(Box::new(NonSendStubSub {
                _not_send: Rc::new(()),
                fired: AtomicBool::new(false),
                dropped: dropped_in_worker,
            }))
        },
        move || {
            let _ = ready_tx.send(());
        },
    );

    assert_eq!(proxy.poll_event(), None);
    assert!(!proxy.is_system_hook_active());

    let _ = release_tx.send(());
    assert!(ready_rx.recv_timeout(Duration::from_secs(2)).is_ok());

    assert!(proxy.is_system_hook_active());
    assert_eq!(
        proxy.poll_event().map(|e| e.kind),
        Some(HotkeyEventKind::TogglePanelPressed)
    );
    assert_eq!(proxy.poll_event(), None);

    drop(proxy);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !dropped.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(dropped.load(Ordering::Acquire));
}

#[test]
fn prune_paste_staging_dir_preserves_freshly_staged_png() {
    let dir = std::env::temp_dir().join(format!(
        "cbx_bg_staging_test_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let staged = ImagePasteStaging::stage_png(&dir.join("paste_staging"), b"\x89PNG\r\n\x1a\n");
    assert!(staged.is_ok());
    assert_eq!(prune_paste_staging_dir(&dir), 0);
    if let Ok(path) = staged {
        assert!(path.is_file());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prune_transient_disk_caches_reclaims_oversized_legacy_logs_while_keeping_fresh_updates() {
    let dir = std::env::temp_dir().join(format!(
        "cbx_bg_transient_prune_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let logs_dir = dir.join("logs");
    let updates_dir = dir.join("updates");
    assert!(std::fs::create_dir_all(&logs_dir).is_ok());
    assert!(std::fs::create_dir_all(&updates_dir).is_ok());

    let oversized_log = logs_dir.join("clipboardx.log.2026-12-06");
    let oversized_len = (crate::logging::MAX_LOG_BYTES_PER_DAY as usize) + 1024;
    assert!(std::fs::write(&oversized_log, vec![b'E'; oversized_len]).is_ok());

    let fresh_part = updates_dir.join(".unverified-release-0.8.7-1-0.part");
    assert!(std::fs::write(&fresh_part, b"in-flight").is_ok());

    let reclaimed = prune_transient_disk_caches(&dir, &updates_dir);
    assert!(reclaimed >= oversized_len as u64);
    assert!(!oversized_log.exists());
    assert!(fresh_part.is_file());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn counterexample_heavy_text_and_native_format_captures_trigger_watcher_allocator_trim() {
    let small_text = ClipboardPayload::Text {
        plain: "hello".to_owned(),
    };
    assert!(!should_trim_allocator_after_capture(&small_text, &[]));

    let large_text = ClipboardPayload::Text {
        plain: "a".repeat(HEAVY_CAPTURE_ALLOCATOR_TRIM_THRESHOLD_BYTES),
    };
    assert!(should_trim_allocator_after_capture(&large_text, &[]));

    let heavy_native = vec![CapturedNativeFormat {
        os_kind: cbx_domain::OsKind::MacOs,
        format_name: "public.html".to_owned(),
        bytes: vec![b'x'; HEAVY_CAPTURE_ALLOCATOR_TRIM_THRESHOLD_BYTES],
    }];
    assert!(should_trim_allocator_after_capture(
        &small_text,
        &heavy_native
    ));

    let tiny_img = ClipboardPayload::Image {
        png_bytes: vec![1, 2, 3],
        width: 1,
        height: 1,
    };
    assert!(should_trim_allocator_after_capture(&tiny_img, &[]));
}

#[test]
fn counterexample_linux_without_ocr_plugin_skips_image_load_and_stays_unavailable() {
    // Real Linux default configuration without tesseract or plugin: stays Unavailable.
    assert_eq!(
        select_ocr_dispatch_mode(None, false, false),
        OcrDispatchMode::Unavailable
    );
    // Configured plugin ID whose binary is missing/uninstalled also resolves to Unavailable.
    assert_eq!(
        select_ocr_dispatch_mode(Some("rapidocr.missing"), false, false),
        OcrDispatchMode::Unavailable
    );
    // Installing a valid plugin enables DirectProvider immediately.
    assert_eq!(
        select_ocr_dispatch_mode(Some("rapidocr.official"), true, false),
        OcrDispatchMode::DirectProvider
    );
}

#[test]
fn property_select_ocr_dispatch_mode_covers_plugin_native_and_unavailable_matrix() {
    for active_plugin in [None, Some(""), Some("   "), Some("rapidocr.official")] {
        let has_named_plugin = active_plugin.is_some_and(|s| !s.trim().is_empty());
        for plugin_available in [false, true] {
            for native_available in [false, true] {
                let got =
                    select_ocr_dispatch_mode(active_plugin, plugin_available, native_available);
                let expected = if (has_named_plugin && plugin_available) || native_available {
                    OcrDispatchMode::DirectProvider
                } else {
                    OcrDispatchMode::Unavailable
                };
                assert_eq!(
                    got, expected,
                    "active_plugin={active_plugin:?} plugin_avail={plugin_available} native_avail={native_available}"
                );
            }
        }
    }
}

#[test]
fn counterexample_ocr_provider_cache_reuses_warm_instance_across_requests_and_drops_on_switch() {
    struct CountingProvider {
        id: String,
        available: bool,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for CountingProvider {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    impl OcrProvider for CountingProvider {
        fn id(&self) -> &str {
            &self.id
        }
        fn display_name(&self) -> &str {
            &self.id
        }
        fn is_available(&self) -> bool {
            self.available
        }
        fn recognize_png(
            &self,
            _png_bytes: &[u8],
            _lang_hint: Option<&str>,
        ) -> Result<cbx_domain::OcrOutput, cbx_domain::OcrError> {
            Ok(cbx_domain::OcrOutput {
                full_text: "ok".to_owned(),
                provider_id: self.id.clone(),
            })
        }
    }

    let mut cache = OcrProviderCache::default();
    let build_count = AtomicUsize::new(0);
    let first_dropped = Arc::new(AtomicBool::new(false));
    let second_dropped = Arc::new(AtomicBool::new(false));

    let p1 = cache.resolve_or_reuse(Some("rapidocr.onnx"), 1, || {
        build_count.fetch_add(1, Ordering::AcqRel);
        Arc::new(CountingProvider {
            id: "rapidocr.onnx".to_owned(),
            available: true,
            dropped: Arc::clone(&first_dropped),
        })
    });
    let p2 = cache.resolve_or_reuse(Some(" rapidocr.onnx "), 1, || {
        build_count.fetch_add(1, Ordering::AcqRel);
        Arc::new(CountingProvider {
            id: "should-not-build".to_owned(),
            available: true,
            dropped: Arc::new(AtomicBool::new(false)),
        })
    });
    assert_eq!(
        build_count.load(Ordering::Acquire),
        1,
        "same active plugin must reuse the cached warm provider instance"
    );
    assert!(Arc::ptr_eq(&p1, &p2));
    drop(p1);
    drop(p2);
    assert!(!first_dropped.load(Ordering::Acquire));

    // Bumping registry generation (e.g. plugin reinstall) drops the old warm provider.
    let p3 = cache.resolve_or_reuse(Some("rapidocr.onnx"), 2, || {
        build_count.fetch_add(1, Ordering::AcqRel);
        Arc::new(CountingProvider {
            id: "rapidocr.onnx".to_owned(),
            available: true,
            dropped: Arc::clone(&second_dropped),
        })
    });
    assert_eq!(build_count.load(Ordering::Acquire), 2);
    assert!(first_dropped.load(Ordering::Acquire));
    assert_eq!(p3.id(), "rapidocr.onnx");
    drop(p3);
    drop(cache);
    assert!(second_dropped.load(Ordering::Acquire));
}

#[test]
fn counterexample_worker_hotkey_subscription_push_callback_wakes_and_drains_queue() {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    struct PushStubSub {
        queue: Arc<Mutex<VecDeque<HotkeyEventKind>>>,
        wakeup: HotkeyWakeupSlot,
        poll_calls: Arc<AtomicUsize>,
    }

    impl HotkeySubscription for PushStubSub {
        fn poll_event(&self) -> Option<cbx_platform_shared::input::TimedHotkey> {
            self.poll_calls.fetch_add(1, Ordering::AcqRel);
            self.queue
                .lock()
                .ok()?
                .pop_front()
                .map(cbx_platform_shared::input::TimedHotkey::observed)
        }

        fn set_wakeup_callback(&self, callback: Arc<dyn Fn() + Send + Sync + 'static>) -> bool {
            if let Ok(mut slot) = self.wakeup.lock() {
                *slot = Some(callback);
                true
            } else {
                false
            }
        }
    }

    let queue = Arc::new(Mutex::new(VecDeque::new()));
    let sub_wakeup: HotkeyWakeupSlot = Arc::new(Mutex::new(None));
    let poll_calls = Arc::new(AtomicUsize::new(0));
    let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
    let q_worker = Arc::clone(&queue);
    let w_worker = Arc::clone(&sub_wakeup);
    let p_worker = Arc::clone(&poll_calls);

    let proxy = WorkerOwnedHotkeySubscription::spawn(
        move || {
            Ok(Box::new(PushStubSub {
                queue: q_worker,
                wakeup: w_worker,
                poll_calls: p_worker,
            }))
        },
        move || {
            let _ = ready_tx.send(());
        },
    );
    let wake_hits = Arc::new(AtomicUsize::new(0));
    let wake_hits_cb = Arc::clone(&wake_hits);
    assert!(proxy.set_wakeup_callback(Arc::new(move || {
        wake_hits_cb.fetch_add(1, Ordering::AcqRel);
    })));
    assert!(ready_rx.recv_timeout(Duration::from_secs(2)).is_ok());

    // Drain initial ready probe, then verify repeated idle `poll_event()` does NOT wake worker.
    assert_eq!(proxy.poll_event(), None);
    let polls_after_idle_start = poll_calls.load(Ordering::Acquire);
    for _ in 0..10 {
        assert_eq!(proxy.poll_event(), None);
    }
    assert_eq!(
        poll_calls.load(Ordering::Acquire),
        polls_after_idle_start,
        "idle polls must short-circuit with zero worker round-trips when push is active"
    );

    // Push two back-to-back events and verify wakeup fires and both drain cleanly.
    if let Ok(mut q) = queue.lock() {
        q.push_back(HotkeyEventKind::TogglePanelPressed);
        q.push_back(HotkeyEventKind::TogglePausePressed);
    }
    if let Some(cb) = sub_wakeup.lock().ok().and_then(|g| g.clone()) {
        cb();
    }
    assert!(wake_hits.load(Ordering::Acquire) >= 1);
    assert_eq!(
        proxy.poll_event().map(|e| e.kind),
        Some(HotkeyEventKind::TogglePanelPressed)
    );
    assert_eq!(
        proxy.poll_event().map(|e| e.kind),
        Some(HotkeyEventKind::TogglePausePressed)
    );
    assert_eq!(proxy.poll_event(), None);
}

#[test]
fn counterexample_lazy_ocr_worker_spawns_on_demand_exits_after_idle_and_respawns_cleanly() {
    let disabled = LazyOcrWorker::disabled();
    disabled.enqueue(ClipItemId(1));
    assert!(!disabled.is_worker_running());

    let processed = Arc::new(Mutex::new(Vec::<i64>::new()));
    let processed_in_worker = Arc::clone(&processed);
    let (done_tx, done_rx) = mpsc::channel::<i64>();
    let worker = LazyOcrWorker::with_runner(
        Duration::from_millis(60),
        Arc::new(move |_cache, id| {
            if let Ok(mut list) = processed_in_worker.lock() {
                list.push(id.0);
            }
            let _ = done_tx.send(id.0);
        }),
    );

    // Zero resident threads before any OCR item is enqueued.
    assert!(!worker.is_worker_running());

    // First burst spawns the worker and drains items in FIFO order.
    worker.enqueue(ClipItemId(10));
    worker.enqueue(ClipItemId(20));
    assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).ok(), Some(10));
    assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).ok(), Some(20));

    // After the idle timeout elapses, the worker exits and releases its thread.
    let exit_deadline = Instant::now() + Duration::from_secs(2);
    while worker.is_worker_running() && Instant::now() < exit_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !worker.is_worker_running(),
        "lazy OCR worker must exit after idle timeout instead of staying resident"
    );

    // Enqueueing after idle exit seamlessly respawns a fresh worker with zero dropped tasks.
    worker.enqueue(ClipItemId(30));
    assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).ok(), Some(30));
    let recorded = processed
        .lock()
        .map(|list| list.clone())
        .unwrap_or_default();
    assert_eq!(recorded, vec![10, 20, 30]);
}

#[test]
fn ocr_shutdown_cancels_active_request_and_discards_pending_work() {
    let (started_tx, started_rx) = mpsc::channel();
    let (cancelled_tx, cancelled_rx) = mpsc::channel();
    let worker = LazyOcrWorker::with_runner(
        Duration::from_secs(2),
        Arc::new(move |cache, id| {
            let _ = started_tx.send(id);
            let deadline = Instant::now() + Duration::from_secs(2);
            while !cache.cancellation.is_cancelled() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            let _ = cancelled_tx.send(cache.cancellation.is_cancelled());
        }),
    );
    assert!(worker.enqueue(ClipItemId(7)));
    assert_eq!(
        started_rx.recv_timeout(Duration::from_secs(2)).ok(),
        Some(ClipItemId(7))
    );
    assert!(worker.enqueue_automatic(ClipItemId(8)));
    assert!(worker.shutdown());
    assert_eq!(
        cancelled_rx.recv_timeout(Duration::from_secs(2)).ok(),
        Some(true)
    );
    assert!(!worker.is_worker_running());
    assert!(!worker.enqueue(ClipItemId(9)));
    assert!(started_rx.try_recv().is_err());
}

struct CaptureTestDirectory(std::path::PathBuf);

impl CaptureTestDirectory {
    fn new(label: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let path = std::env::temp_dir().join(format!(
            "cbx-{label}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for CaptureTestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn private_payload_rejection_precedes_cache_history_sync_and_first_screen()
-> Result<(), Box<dyn std::error::Error>> {
    use cbx_engine::{CoreEngine, VaultService};
    use cbx_storage::{BlobStore, HistoryStore, OsSecretStore, VaultStore};

    let root = CaptureTestDirectory::new("private-capture")?;
    let db_path = root.0.join("history.db");
    let store = HistoryStore::open(&db_path, Arc::new(BlobStore::new(root.0.join("blobs"))?))?;
    let vault = VaultService::new(
        VaultStore::new(root.0.join("vault.db")),
        Arc::new(OsSecretStore::local_file_only(root.0.clone())),
    );

    let mut config = AppConfig::default();
    config.portable.ignore_regex_rules = vec!["CBX-FAKE-REJECTED".to_owned()];
    config.portable.auto_ocr_native = true;
    config.portable.sound_on_copy = false;
    let engine = CoreEngineActor::spawn(CoreEngine::new(store.clone(), vault, config.clone())?)?;
    struct EngineShutdown(CoreEngineActor);
    impl Drop for EngineShutdown {
        fn drop(&mut self) {
            self.0.shutdown();
        }
    }
    let shutdown = EngineShutdown(engine.clone());
    let mut queue = SequentialPasteQueue::new();
    queue.set_capture_recording(true);
    let notified = Arc::new(AtomicUsize::new(0));
    let ctx = ClipboardWatchEventCtx {
        platform: crate::platform_bundle::resolve_headless_test_platform_bundle(),
        coalescer: Arc::new(Mutex::new(ClipboardCoalescer::new(2_000))),
        engine,
        config: Arc::new(ArcSwap::from_pointee(config.clone())),
        paused: Arc::new(AtomicBool::new(false)),
        ocr_registry: Arc::new(OcrRuntimeRegistry::new(
            root.0.join("plugins"),
            Arc::new(cbx_ocr::UnavailableNativeOcrProvider),
            None,
            None,
        )),
        ocr_worker: LazyOcrWorker::disabled(),
        ocr_in_flight: Arc::new(Mutex::new(HashSet::new())),
        writes_since_prune: Arc::new(AtomicUsize::new(0)),
        paste_queue: Arc::new(Mutex::new(queue)),
        on_queue_captured: None,
        on_history_updated: {
            let notified = Arc::clone(&notified);
            Arc::new(move || {
                notified.fetch_add(1, Ordering::Relaxed);
            })
        },
    };

    let marker = "CBX-FAKE-REJECTED";
    let event = |plain: &str, captured_at_ms| CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: plain.to_owned(),
        },
        native_formats: vec![],
        source_app_name: Some("Synthetic Browser".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms,
    };
    let at_ms = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    let logs_dir = root.0.join("logs");
    std::fs::create_dir(&logs_dir)?;
    let log_path = logs_dir.join("clipboardx.log.2026-12-25");
    let log_file = std::fs::File::create(&log_path)?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Mutex::new(log_file))
        .finish();
    let _log_scope = tracing::subscriber::set_default(subscriber);
    ctx.coalescer
        .lock()
        .expect("test coalescer")
        .record_observed("expired synthetic observation", None, at_ms - 2_001);
    handle_captured_clipboard_event(&ctx, event(marker, at_ms));
    assert_eq!(
        ctx.coalescer.lock().expect("test coalescer").tracked_len(),
        1,
        "rejected events must not advance the deduplication window"
    );
    assert_eq!(store.clips().total_count()?, 0);
    assert!(store.sync_oplog().list_sync_oplog_since(0, 10)?.is_empty());
    assert!(ctx.engine.current_first_screen().clips.is_empty());
    assert!(
        ctx.paste_queue
            .lock()
            .expect("test paste queue")
            .items()
            .is_empty()
    );
    assert_eq!(notified.load(Ordering::Relaxed), 0);

    config.portable.ignore_regex_rules.clear();
    ctx.config.store(Arc::new(config));
    handle_captured_clipboard_event(&ctx, event(marker, at_ms + 1));
    let positive_fingerprint = payload_coalesce_fingerprint(&event(marker, at_ms + 1).payload);
    assert!(
        ctx.coalescer
            .lock()
            .expect("test coalescer")
            .is_duplicate(&positive_fingerprint, at_ms + 1)
    );
    assert_eq!(store.clips().total_count()?, 1);
    assert_eq!(store.sync_oplog().list_sync_oplog_since(0, 10)?.len(), 1);
    assert_eq!(notified.load(Ordering::Relaxed), 1);
    let projection = ctx.engine.current_first_screen();
    assert!(projection.confirmed);
    assert_eq!(projection.clips.len(), 1);
    assert_eq!(projection.clips[0].preview_text, marker);
    assert_eq!(
        ctx.paste_queue.lock().expect("test paste queue").items(),
        [projection.clips[0].id],
    );

    drop(shutdown);
    let failed = event("CBX-FAKE-FAILED-WRITE", at_ms + 2);
    let fingerprint = payload_coalesce_fingerprint(&failed.payload);
    handle_captured_clipboard_event(&ctx, failed);
    let log = std::fs::read_to_string(&log_path)?;
    assert!(log.contains("clipboard event ingestion failed"));
    assert!(!log.contains("CBX-FAKE"));
    assert!(!log.contains(&fingerprint));
    assert_eq!(
        crate::diagnose::collect_recent_warn_error_logs(&logs_dir, 30),
        ["WARN"]
    );
    Ok(())
}

#[test]
fn background_ocr_logs_error_code_without_provider_text() -> Result<(), Box<dyn std::error::Error>>
{
    struct PollutedProvider;
    impl OcrProvider for PollutedProvider {
        fn id(&self) -> &str {
            "test.polluted"
        }
        fn display_name(&self) -> &str {
            "Synthetic OCR provider"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn recognize_png(
            &self,
            _: &[u8],
            _: Option<&str>,
        ) -> Result<cbx_domain::OcrOutput, cbx_domain::OcrError> {
            Err(cbx_domain::OcrError::inference(
                "plaintext=CBX-FAKE-PRIVATE base64=Q0JYLUZBS0UtUFJJVkFURQ==",
            ))
        }
    }

    let root = CaptureTestDirectory::new("ocr-log")?;
    let log_path = root.0.join("clipboardx.log.2026-12-25");
    let log_file = std::fs::File::create(&log_path)?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Mutex::new(log_file))
        .finish();
    let _log_scope = tracing::subscriber::set_default(subscriber);

    assert_eq!(
        recognize_background_ocr(&PollutedProvider, b"synthetic image", None, ClipItemId(1)),
        None,
    );
    let log = std::fs::read_to_string(&log_path)?;
    assert!(log.contains("background OCR provider failed"));
    assert!(!log.contains("CBX-FAKE-PRIVATE"));
    assert!(!log.contains("Q0JYLUZBS0UtUFJJVkFURQ"));
    assert!(log.contains("OcrInference"));
    Ok(())
}
