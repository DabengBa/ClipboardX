use std::rc::Rc;
use std::sync::Arc;

use cbx_domain::{
    CapturedClipboardEvent, ClipboardEventHandler, ClipboardPayload, ClipboardXError, PlatformError,
};
use cbx_platform_shared::{
    CaptureGate, ClipboardBackend, ClipboardWatchSubscription, ForegroundWindowProbe,
    SelfWriteSuppressor,
};

use super::{AppRuntime, RuntimeBootstrapOptions};
use crate::perf_probe::{PerfProbeDirectory, PerfProbeHostOptions, PerfProbeSeed};

impl AppRuntime {
    /// Boots the production storage and engine without user credentials or background services.
    pub fn bootstrap_perf_probe(
        directory: &PerfProbeDirectory,
        options: PerfProbeHostOptions,
    ) -> Result<Rc<Self>, ClipboardXError> {
        if options.listener && !options.isolated_listener {
            return Err(ClipboardXError::validation(
                "native performance probe listener requires an explicitly isolated session",
            ));
        }
        let paths = directory.claim()?;
        let mut platform = cbx_platform::PlatformBundle::detect();
        let native_clipboard = options.listener.then(|| Arc::clone(&platform.clipboard));
        platform.clipboard = Arc::new(DisabledClipboard);
        let runtime = Self::bootstrap_with_platform(
            paths,
            Arc::new(platform),
            RuntimeBootstrapOptions {
                isolated_local_secret: true,
                start_background_workers: false,
                sync_os_autostart: false,
                register_shutdown_hook: false,
                queue_limits: cbx_engine::EngineQueueLimits::default(),
                #[cfg(any(test, feature = "test-support"))]
                vault_secret_store_override: None,
            },
            || Ok(()),
        )?;
        if let Err(error) = runtime.prepare_perf_probe(options.seed, native_clipboard) {
            runtime.shutdown_gracefully();
            return Err(error);
        }
        Ok(runtime)
    }

    fn prepare_perf_probe(
        &self,
        seed: PerfProbeSeed,
        native_clipboard: Option<Arc<dyn ClipboardBackend>>,
    ) -> Result<(), ClipboardXError> {
        let events = seed_events(seed);
        if seed != PerfProbeSeed::Empty {
            for event in events {
                if self.engine.ingest_event(event)?.is_none() {
                    return Err(ClipboardXError::validation(
                        "performance probe fixture was rejected by the clipboard engine",
                    ));
                }
            }
            self.engine.sync_barrier()?;
        }
        if let Some(clipboard) = native_clipboard {
            // This gate is owned solely by the watcher, so a UI action cannot resume capture.
            let gate = CaptureGate::from_config(&self.config.load());
            gate.pause_indefinitely();
            let subscription = clipboard.start_watcher(
                gate,
                SelfWriteSuppressor::default(),
                Arc::new(Default::default),
                Box::new(|_| {}),
            )?;
            let mut watcher = self._watcher.lock().map_err(|_| {
                ClipboardXError::validation("performance probe listener ownership was poisoned")
            })?;
            *watcher = Some(subscription);
        }
        Ok(())
    }
}

fn seed_events(seed: PerfProbeSeed) -> impl Iterator<Item = CapturedClipboardEvent> {
    let count: u32 = match seed {
        PerfProbeSeed::Empty => 0,
        PerfProbeSeed::History40 => 40,
        PerfProbeSeed::History51 | PerfProbeSeed::History51Image => 51,
    };
    (0..count).map(move |index| {
        let payload = if seed == PerfProbeSeed::History51Image && index == 50 {
            ClipboardPayload::Image {
                png_bytes: include_bytes!("perf_probe_image.png").to_vec(),
                width: 128,
                height: 96,
            }
        } else {
            let marker = if index == 39 && count == 40 || index == 49 {
                " CBX-PERF-ANCHOR"
            } else {
                ""
            };
            ClipboardPayload::Text {
                plain: format!("CBX-PERF-ROW-{index:02}{marker} Synthetic history fixture"),
            }
        };
        CapturedClipboardEvent {
            payload,
            native_formats: Vec::new(),
            source_app_name: Some("ClipboardX performance fixture".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: 1_700_000_000_000 + i64::from(index) * 1_000,
        }
    })
}

struct DisabledClipboard;

fn disabled() -> PlatformError {
    PlatformError::unsupported("clipboard access is disabled in the performance probe")
}

impl ClipboardBackend for DisabledClipboard {
    fn sequence_number(&self) -> Option<u64> {
        None
    }

    fn has_confidential_marker(&self) -> bool {
        false
    }

    fn native_png_format_name(&self) -> &'static str {
        "image/png"
    }

    fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
        Err(disabled())
    }

    fn write_payload(
        &self,
        _payload: &ClipboardPayload,
        _suppressor: &SelfWriteSuppressor,
    ) -> Result<(), PlatformError> {
        Err(disabled())
    }

    fn clear(&self, _suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
        Err(disabled())
    }

    fn start_watcher(
        &self,
        _gate: CaptureGate,
        _suppressor: SelfWriteSuppressor,
        _foreground_probe: ForegroundWindowProbe,
        _on_event: ClipboardEventHandler,
    ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
        Err(disabled())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::IsolatedTestDir;
    use cbx_domain::ClipKind;

    #[test]
    fn probe_seeded_runtimes_have_independent_rows_and_disabled_clipboards() {
        let parent = IsolatedTestDir::new("perf-probe-seeds");
        for (name, seed, total) in [
            ("empty", PerfProbeSeed::Empty, 0),
            ("forty", PerfProbeSeed::History40, 40),
            ("fifty-one", PerfProbeSeed::History51, 51),
            ("image", PerfProbeSeed::History51Image, 51),
        ] {
            let directory = PerfProbeDirectory::create(&parent.path().join(name))
                .expect("create probe directory");
            let runtime = AppRuntime::bootstrap_perf_probe(
                &directory,
                PerfProbeHostOptions {
                    seed,
                    listener: false,
                    isolated_listener: false,
                },
            )
            .expect("bootstrap probe runtime");
            let snapshot = runtime.render_snapshot();
            let reads = runtime.platform.clipboard.read_snapshot();
            let writes = runtime.platform.clipboard.write_payload(
                &ClipboardPayload::Text {
                    plain: "Synthetic".to_owned(),
                },
                &SelfWriteSuppressor::default(),
            );
            runtime.shutdown_gracefully();
            assert_eq!(snapshot.total_clip_count, total);
            assert_eq!(
                snapshot
                    .clips
                    .iter()
                    .filter(|row| row.preview_text.contains("CBX-PERF-ANCHOR"))
                    .count(),
                usize::from(total != 0)
            );
            assert_eq!(
                snapshot
                    .clips
                    .iter()
                    .filter(|row| row.kind == ClipKind::Image)
                    .count(),
                usize::from(seed == PerfProbeSeed::History51Image)
            );
            assert!(reads.is_err());
            assert!(writes.is_err());
        }
    }

    #[test]
    fn probe_rejects_listener_without_explicit_isolation_before_bootstrap() {
        let parent = IsolatedTestDir::new("perf-probe-listener");
        let directory =
            PerfProbeDirectory::create(&parent.path().join("run")).expect("create probe directory");
        let result = AppRuntime::bootstrap_perf_probe(
            &directory,
            PerfProbeHostOptions {
                seed: PerfProbeSeed::Empty,
                listener: true,
                isolated_listener: false,
            },
        );
        assert!(result.is_err());
        assert!(!directory.path().join("history.db").exists());
    }
}
