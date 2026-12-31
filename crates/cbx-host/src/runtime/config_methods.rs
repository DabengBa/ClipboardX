//! Configuration mutation and window-geometry persistence methods of [`AppRuntime`].

use std::sync::Arc;

use cbx_domain::AppConfig;

use super::{AppRuntime, UiEvent};

impl AppRuntime {
    /// Blocks until any queued serial `config.toml` write has finished persisting to disk.
    pub fn flush_pending_config(&self) {
        if let Err(err) = self.config_persister.flush() {
            tracing::warn!(error = %err, "flush_pending_config failed");
        }
    }

    /// Lock-free load of the latest [`AppConfig`] snapshot.
    pub fn snapshot_config(&self) -> Arc<AppConfig> {
        self.config.load_full()
    }

    pub(super) fn mutate_config_locked<R>(
        &self,
        mutator: impl FnOnce(&mut AppConfig) -> R,
    ) -> (Arc<AppConfig>, R) {
        let _write_guard = self.config_write_lock.lock();
        let mut next = (**self.config.load()).clone();
        let outcome = mutator(&mut next);
        let next_arc = Arc::new(next);
        self.config.store(Arc::clone(&next_arc));
        (next_arc, outcome)
    }

    /// Mutates persistent settings atomically and schedules a `config.toml` write.
    pub fn update_config(&self, mutator: impl FnOnce(&mut AppConfig)) -> AppConfig {
        let (snapshot_arc, (prev_locale, prev_startup, prev_ocr_plugin)) = self
            .mutate_config_locked(|cfg| {
                let prev = (
                    cfg.portable.locale,
                    cfg.local.launch_at_startup,
                    cfg.local.active_ocr_plugin.clone(),
                );
                mutator(cfg);
                prev
            });
        let snapshot = (*snapshot_arc).clone();

        if snapshot.portable.locale != prev_locale {
            cbx_config::i18n::set_locale(snapshot.portable.locale.code());
            self.sync_tray_labels();
        }
        if snapshot.local.active_ocr_plugin != prev_ocr_plugin {
            self.ocr_worker.release_warm_worker();
            self.ocr_registry
                .refresh(snapshot.local.active_ocr_plugin.as_deref());
        }
        self.capture_gate.update_from_config(&snapshot);
        self.platform
            .sync_user_app_paste_rules(&self.paths.data_dir, &snapshot.portable.app_paste_rules);
        self.refresh_engine_config();
        self.notify_ui(UiEvent::ConfigUpdated);

        let sync_startup = (snapshot.local.launch_at_startup != prev_startup)
            .then_some(snapshot.local.launch_at_startup);
        self.save_config(sync_startup);
        snapshot
    }

    /// Schedules a `config.toml` write and tells the maintenance worker the config changed.
    pub(super) fn save_config(&self, sync_startup: Option<bool>) {
        self.config_persister.schedule_save(sync_startup);
        self.dispatch.notify_config_changed();
    }

    pub(super) fn refresh_engine_config(&self) {
        let config = Arc::clone(&self.config);
        if let Err(err) = self
            .engine
            .refresh_config(move || (**config.load()).clone())
        {
            tracing::warn!(error = %err, "failed to enqueue runtime configuration update");
        }
    }

    pub(super) fn save_window_state(&self) {
        self.config_persister.schedule_window_state_save();
        self.dispatch.notify_config_changed();
    }

    /// Updates user-defined per-application paste rules and refreshes the quirk engine.
    pub fn mutate_app_paste_rules(&self, mutator: impl FnOnce(&mut Vec<cbx_domain::AppPasteRule>)) {
        self.update_config(|cfg| mutator(&mut cfg.portable.app_paste_rules));
    }

    pub fn set_compact_mode(&self, compact: bool) {
        if self.config.load().window.is_compact_mode == compact {
            return;
        }
        let (_, should_save) = self.mutate_config_locked(|cfg| {
            cfg.window.is_compact_mode = compact;
            cfg.portable.remember_compact_mode
        });
        self.refresh_engine_config();
        if should_save {
            self.save_window_state();
        }
    }

    /// Silently persists the last manually dragged panel origin into `window-state.toml`.
    pub fn persist_window_placement(
        &self,
        origin: (i32, i32),
        capsule: Option<cbx_domain::SavedCapsule>,
    ) {
        let capsule_origin = capsule.map(|c| c.origin);
        let anchor = capsule.map(|c| c.anchor);
        let work = capsule.map(|c| c.work);
        {
            let cfg = self.config.load();
            let win = &cfg.window;
            if win.remembered_window_origin == Some(origin)
                && win.remembered_capsule_origin == capsule_origin
                && win.capsule_anchor == anchor
                && win.capsule_work_area == work
            {
                return;
            }
        }
        let _ = self.mutate_config_locked(|cfg| {
            cfg.window.remembered_window_origin = Some(origin);
            cfg.window.remembered_capsule_origin = capsule_origin;
            cfg.window.capsule_anchor = anchor;
            cfg.window.capsule_work_area = work;
        });
        self.save_window_state();
    }

    /// Silently persists the user's custom logical panel height into `window-state.toml`.
    pub fn persist_window_height(&self, height: Option<f32>) {
        let normalized = height
            .filter(|h| h.is_finite())
            .map(AppConfig::clamp_window_height);
        let unchanged = match (
            self.config.load().window.remembered_window_height,
            normalized,
        ) {
            (None, None) => true,
            (Some(a), Some(b)) => (a - b).abs() < 0.5,
            _ => false,
        };
        if unchanged {
            return;
        }
        let _ = self.mutate_config_locked(|cfg| cfg.window.remembered_window_height = normalized);
        self.save_window_state();
    }

    /// Silently persists the user's custom logical panel width for slim or dual mode independently.
    pub fn persist_window_width(&self, is_slim: bool, width: Option<f32>) {
        let normalized = width.filter(|w| w.is_finite()).map(|w| {
            if is_slim {
                AppConfig::clamp_slim_width(w)
            } else {
                AppConfig::clamp_dual_width(w)
            }
        });
        let current = self.config.load();
        let existing = if is_slim {
            current.window.remembered_slim_width
        } else {
            current.window.remembered_dual_width
        };
        let unchanged = match (existing, normalized) {
            (None, None) => true,
            (Some(a), Some(b)) => (a - b).abs() < 0.5,
            _ => false,
        };
        if unchanged {
            return;
        }
        let _ = self.mutate_config_locked(|cfg| {
            if is_slim {
                cfg.window.remembered_slim_width = normalized;
            } else {
                cfg.window.remembered_dual_width = normalized;
            }
        });
        self.save_window_state();
    }
}
