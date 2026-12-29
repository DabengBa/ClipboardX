//! Serial `config.toml` persistence worker, pre-ingestion payload privacy filtering,
//! and localized Toast notification slots.

use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use cbx_config::ConfigStore;
use cbx_domain::{AppConfig, ClipboardXError, PlatformError, VaultUnlockPolicy};

pub use crate::host::shared::should_skip_captured_payload;

use super::{PendingToastSlot, UiEvent, UiWakeupSlot, trigger_ui_wakeup};

const CONFIG_FLUSH_TIMEOUT: Duration = Duration::from_secs(3);
const SHUTDOWN_CONFIG_FLUSH_TIMEOUT: Duration = Duration::from_millis(1500);

enum ConfigPersistMsg {
    Wake,
    Flush(mpsc::SyncSender<Result<(), String>>),
}

#[derive(Debug, Default)]
struct PersistGenerations {
    desired_config_gen: u64,
    persisted_config_gen: u64,
    desired_window_gen: u64,
    persisted_window_gen: u64,
    pending_startup: Option<bool>,
}

impl PersistGenerations {
    const fn has_dirty(&self) -> bool {
        self.desired_config_gen > self.persisted_config_gen
            || self.desired_window_gen > self.persisted_window_gen
            || self.pending_startup.is_some()
    }
}

/// Persists any unacknowledged config or window-state generations under `persist_lock`.
/// Advances `persisted_*_gen` only after the corresponding disk write succeeds so transient write
/// errors remain dirty and are retried/reported on the next flush or mutation.
fn persist_dirty_generations(
    config_store: &ConfigStore,
    config: &Arc<ArcSwap<AppConfig>>,
    startup_sync: &Arc<dyn Fn(bool) -> Result<(), String> + Send + Sync>,
    persist_lock: &Arc<Mutex<()>>,
    generations: &Arc<Mutex<PersistGenerations>>,
) -> Result<(), String> {
    let _serial = persist_lock
        .lock()
        .map_err(|_| "config persistence lock poisoned".to_owned())?;
    let (target_config_gen, persisted_config_gen, target_window_gen, persisted_window_gen, startup) = {
        let g = generations
            .lock()
            .map_err(|_| "config persistence generation lock poisoned".to_owned())?;
        let startup = g.pending_startup;
        (
            g.desired_config_gen,
            g.persisted_config_gen,
            g.desired_window_gen,
            g.persisted_window_gen,
            startup,
        )
    };

    let mut persist_result: Result<(), String> = Ok(());
    if target_config_gen > persisted_config_gen {
        let latest = config.load();
        match config_store.save(&latest) {
            Ok(()) => {
                if let Ok(mut g) = generations.lock() {
                    g.persisted_config_gen = g.persisted_config_gen.max(target_config_gen);
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "serial config.toml persistence failed");
                persist_result = Err(err.to_string());
            }
        }
    }
    if target_window_gen > persisted_window_gen {
        let latest = config.load();
        match config_store.save_window_state(&latest.window) {
            Ok(()) => {
                if let Ok(mut g) = generations.lock() {
                    g.persisted_window_gen = g.persisted_window_gen.max(target_window_gen);
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "serial window-state.toml persistence failed");
                if persist_result.is_ok() {
                    persist_result = Err(err.to_string());
                }
            }
        }
    }
    if let Some(enabled) = startup
        && persist_result.is_ok()
    {
        // Only clear `pending_startup` when the OS registration actually succeeded; a failed
        // autostart sync stays pending so the next flush retries it and the error surfaces.
        match startup_sync(enabled) {
            Ok(()) => {
                if let Ok(mut g) = generations.lock()
                    && g.pending_startup == Some(enabled)
                {
                    g.pending_startup = None;
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "launch-at-startup synchronization failed; will retry");
                persist_result = Err(err);
            }
        }
    }
    persist_result
}

/// Single-threaded serial `config.toml` writer that always snapshots the latest in-memory
/// [`AppConfig`] before persisting, eliminating out-of-order stale overwrites across concurrent
/// settings or window updates and supporting deterministic shutdown flushing.
///
/// Tracks monotonic desired vs. persisted generations so neither a failed worker spawn (`EAGAIN`)
/// nor a transient disk write error in a prior worker batch can ever be masked as `Ok(())` on a
/// subsequent [`Self::flush`].
/// Bounded capacity for coalesced config persistence wakeups and flush barriers.
const CONFIG_PERSIST_QUEUE_CAPACITY: usize = 64;

#[derive(Clone)]
pub struct ConfigPersister {
    config_store: ConfigStore,
    config: Arc<ArcSwap<AppConfig>>,
    startup_sync: Arc<dyn Fn(bool) -> Result<(), String> + Send + Sync>,
    tx: Arc<Mutex<Option<mpsc::SyncSender<ConfigPersistMsg>>>>,
    persist_lock: Arc<Mutex<()>>,
    generations: Arc<Mutex<PersistGenerations>>,
}

impl ConfigPersister {
    /// Saves the policy before publishing it to readers or the normal asynchronous writer.
    pub(super) fn commit_vault_policy(
        &self,
        config_write_lock: &Mutex<()>,
        target: VaultUnlockPolicy,
    ) -> Result<AppConfig, ClipboardXError> {
        let _serial = self
            .persist_lock
            .lock()
            .map_err(|_| ClipboardXError::config("config persistence lock poisoned"))?;
        let _write = config_write_lock
            .lock()
            .map_err(|_| ClipboardXError::config("config mutation lock poisoned"))?;
        let mut config = (**self.config.load()).clone();
        config.local.vault_unlock_policy = target;
        self.config_store.save_config_file(&config)?;
        self.config.store(Arc::new(config.clone()));
        Ok(config)
    }

    pub fn spawn(
        config_store: ConfigStore,
        config: Arc<ArcSwap<AppConfig>>,
        startup_sync: Arc<dyn Fn(bool) -> Result<(), String> + Send + Sync>,
    ) -> Self {
        Self {
            config_store,
            config,
            startup_sync,
            tx: Arc::new(Mutex::new(None)),
            persist_lock: Arc::new(Mutex::new(())),
            generations: Arc::new(Mutex::new(PersistGenerations::default())),
        }
    }

    fn ensure_worker_tx(&self) -> Option<mpsc::SyncSender<ConfigPersistMsg>> {
        self.ensure_worker_tx_with(|task| {
            thread::Builder::new()
                .name("clipboardx-config-writer".to_owned())
                .spawn(task)
                .map(|_| ())
        })
    }

    fn ensure_worker_tx_with<F>(
        &self,
        spawn_worker: F,
    ) -> Option<mpsc::SyncSender<ConfigPersistMsg>>
    where
        F: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    {
        let mut slot = self.tx.lock().ok()?;
        if let Some(existing) = slot.as_ref() {
            return Some(existing.clone());
        }
        let (tx, rx) = mpsc::sync_channel::<ConfigPersistMsg>(CONFIG_PERSIST_QUEUE_CAPACITY);
        let config_store = self.config_store.clone();
        let config = Arc::clone(&self.config);
        let startup_sync = Arc::clone(&self.startup_sync);
        let persist_lock = Arc::clone(&self.persist_lock);
        let generations = Arc::clone(&self.generations);
        let task: Box<dyn FnOnce() + Send> = Box::new(move || {
            while let Ok(first) = rx.recv() {
                let mut flush_acks = Vec::new();
                let mut absorb = |msg: ConfigPersistMsg| {
                    if let ConfigPersistMsg::Flush(ack) = msg {
                        flush_acks.push(ack);
                    }
                };
                absorb(first);
                while let Ok(extra) = rx.try_recv() {
                    absorb(extra);
                }

                let persist_result = persist_dirty_generations(
                    &config_store,
                    &config,
                    &startup_sync,
                    &persist_lock,
                    &generations,
                );
                for ack in flush_acks {
                    let _ = ack.send(persist_result.clone());
                }
            }
        });
        match spawn_worker(task) {
            Ok(()) => {
                *slot = Some(tx.clone());
                Some(tx)
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed to spawn config persistence worker thread; falling back to inline save"
                );
                None
            }
        }
    }

    fn mark_dirty(&self, save_config: bool, save_window_state: bool, sync_startup: Option<bool>) {
        if let Ok(mut g) = self.generations.lock() {
            if save_config {
                g.desired_config_gen = g.desired_config_gen.saturating_add(1);
            }
            if save_window_state {
                g.desired_window_gen = g.desired_window_gen.saturating_add(1);
            }
            if sync_startup.is_some() {
                g.pending_startup = sync_startup;
            }
        }
    }

    fn persist_dirty_inline(&self) -> Result<(), String> {
        let needs_work = self.generations.lock().is_ok_and(|g| g.has_dirty());
        if !needs_work {
            return Ok(());
        }
        persist_dirty_generations(
            &self.config_store,
            &self.config,
            &self.startup_sync,
            &self.persist_lock,
            &self.generations,
        )
    }

    pub fn schedule_save(&self, sync_startup: Option<bool>) {
        self.mark_dirty(true, false, sync_startup);
        if let Some(tx) = self.ensure_worker_tx() {
            match tx.try_send(ConfigPersistMsg::Wake) {
                Ok(()) | Err(mpsc::TrySendError::Full(_)) => return,
                Err(mpsc::TrySendError::Disconnected(_)) => {}
            }
            if let Ok(mut slot) = self.tx.lock() {
                *slot = None;
            }
        }
        let _ = self.persist_dirty_inline();
    }

    pub fn schedule_window_state_save(&self) {
        self.mark_dirty(false, true, None);
        if let Some(tx) = self.ensure_worker_tx() {
            match tx.try_send(ConfigPersistMsg::Wake) {
                Ok(()) | Err(mpsc::TrySendError::Full(_)) => return,
                Err(mpsc::TrySendError::Disconnected(_)) => {}
            }
            if let Ok(mut slot) = self.tx.lock() {
                *slot = None;
            }
        }
        let _ = self.persist_dirty_inline();
    }

    #[cfg(test)]
    fn schedule_save_with_spawner<F>(&self, sync_startup: Option<bool>, spawn_worker: F)
    where
        F: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    {
        self.mark_dirty(true, false, sync_startup);
        if let Some(tx) = self.ensure_worker_tx_with(spawn_worker) {
            match tx.try_send(ConfigPersistMsg::Wake) {
                Ok(()) | Err(mpsc::TrySendError::Full(_)) => return,
                Err(mpsc::TrySendError::Disconnected(_)) => {}
            }
            if let Ok(mut slot) = self.tx.lock() {
                *slot = None;
            }
        }
        let _ = self.persist_dirty_inline();
    }

    pub fn flush(&self) -> Result<(), String> {
        self.flush_with_timeout(CONFIG_FLUSH_TIMEOUT)
    }

    /// Synchronously flushes any queued dirty `config.toml` snapshot within a bounded `1500ms`
    /// shutdown budget and returns the persistence outcome.
    pub fn flush_now(&self) -> Result<(), String> {
        self.flush_with_timeout(SHUTDOWN_CONFIG_FLUSH_TIMEOUT)
    }

    fn flush_with_timeout(&self, timeout: Duration) -> Result<(), String> {
        if let Some(tx) = self.tx.lock().ok().and_then(|slot| slot.clone()) {
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            if tx.send(ConfigPersistMsg::Flush(ack_tx)).is_ok() {
                return match ack_rx.recv_timeout(timeout) {
                    Ok(res) => res,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        Err("config persistence flush timed out".to_owned())
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        Err("config persistence worker disconnected".to_owned())
                    }
                };
            }
            if let Ok(mut slot) = self.tx.lock() {
                *slot = None;
            }
        }
        self.persist_dirty_inline()
    }

    #[cfg(test)]
    fn is_worker_spawned(&self) -> bool {
        self.tx.lock().is_ok_and(|slot| slot.is_some())
    }
}

/// Maps actionable cross-platform paste / autofill restriction errors to localized Toast copy.
pub fn toast_message_for_platform_error(err: &PlatformError) -> Option<String> {
    match err {
        PlatformError::PasteKeyNotSent => {
            Some(cbx_config::t!("toast.paste_key_not_sent").into_owned())
        }
        PlatformError::PasteClipboardChanged => {
            Some(cbx_config::t!("toast.paste_clipboard_changed").into_owned())
        }
        PlatformError::PasteConfidential => {
            Some(cbx_config::t!("toast.paste_confidential").into_owned())
        }
        PlatformError::PasteTransferBusy => {
            Some(cbx_config::t!("toast.paste_transfer_busy").into_owned())
        }
        PlatformError::PasteSuperseded => None,
        PlatformError::ModifiersHeld => {
            Some(cbx_config::t!("toast.paste_modifiers_held").into_owned())
        }
        PlatformError::InputSimulation(_) => {
            Some(cbx_config::t!("toast.paste_not_confirmed").into_owned())
        }
        PlatformError::ElevatedTargetBlocked => {
            Some(cbx_config::t!("toast.paste_elevated_blocked").into_owned())
        }
        PlatformError::SecureInputBlocked => {
            Some(cbx_config::t!("toast.paste_secure_input_blocked").into_owned())
        }
        PlatformError::AccessibilityPermissionDenied => {
            Some(cbx_config::t!("toast.paste_accessibility_denied").into_owned())
        }
        _ => None,
    }
}

pub(super) const PENDING_TOAST_TTL: Duration = Duration::from_secs(2);

pub(super) fn push_toast_to_slot(
    slot: &PendingToastSlot,
    ui_tx: &Sender<UiEvent>,
    ui_wakeup: &UiWakeupSlot,
    message: String,
) {
    if let Ok(mut guard) = slot.lock() {
        *guard = Some((message, Instant::now()));
    }
    let _ = ui_tx.send(UiEvent::ToastUpdated);
    trigger_ui_wakeup(ui_wakeup);
}

pub(super) fn take_fresh_toast_from_slot(
    slot: &PendingToastSlot,
    now: Instant,
    ttl: Duration,
) -> Option<String> {
    let entry = slot.lock().ok().and_then(|mut guard| guard.take())?;
    if now.saturating_duration_since(entry.1) <= ttl {
        Some(entry.0)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbx_domain::ClipboardPayload;

    #[test]
    fn serial_config_persister_always_writes_latest_snapshot_in_order() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_serial_cfg_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.toml");
        let store = ConfigStore::new(cfg_path);
        let shared = Arc::new(ArcSwap::from_pointee(AppConfig::default()));
        let persister =
            ConfigPersister::spawn(store.clone(), Arc::clone(&shared), Arc::new(|_| Ok(())));
        assert!(!persister.is_worker_spawned());
        assert!(persister.flush_now().is_ok());
        assert!(!persister.is_worker_spawned());

        for step in 1..=25u32 {
            let mut next = (**shared.load()).clone();
            next.local.vault_timeout_minutes = step;
            next.portable.show_tray_icon = step % 2 == 1;
            shared.store(Arc::new(next));
            persister.schedule_save(None);
        }
        assert!(persister.is_worker_spawned());
        assert!(persister.flush_now().is_ok());

        let loaded = store.load_or_default().ok();
        assert!(loaded.is_some());
        if let Some(cfg) = loaded {
            assert_eq!(cfg.local.vault_timeout_minutes, 25);
            assert!(cfg.portable.show_tray_icon);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counterexample_config_persister_handles_worker_spawn_failure_without_silent_loss() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_cfg_spawn_fail_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.toml");
        let store = ConfigStore::new(cfg_path.clone());
        let shared = Arc::new(ArcSwap::from_pointee(AppConfig::default()));
        let persister =
            ConfigPersister::spawn(store.clone(), Arc::clone(&shared), Arc::new(|_| Ok(())));

        // 1. Spawn fails (EAGAIN), disk is writable: inline fallback persists immediately.
        let mut next = (**shared.load()).clone();
        next.local.vault_timeout_minutes = 42;
        shared.store(Arc::new(next));
        persister.schedule_save_with_spawner(None, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "EAGAIN",
            ))
        });
        assert!(!persister.is_worker_spawned());
        assert!(persister.flush().is_ok());
        assert_eq!(
            store
                .load_or_default()
                .ok()
                .map(|c| c.local.vault_timeout_minutes),
            Some(42),
            "inline fallback must persist config.toml when worker thread spawn fails"
        );

        // 2. Spawn fails AND config path is blocked by a directory: flush() must return Err, not Ok.
        let _ = std::fs::remove_file(&cfg_path);
        assert!(std::fs::create_dir(&cfg_path).is_ok());
        let mut next2 = (**shared.load()).clone();
        next2.local.vault_timeout_minutes = 77;
        shared.store(Arc::new(next2));
        persister.schedule_save_with_spawner(None, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "EAGAIN",
            ))
        });
        assert!(
            persister.flush().is_err(),
            "flush() must report Err when neither worker thread nor inline save persisted changes"
        );

        // 3. Once path obstruction is cleared, flush() retries and persists cleanly.
        assert!(std::fs::remove_dir(&cfg_path).is_ok());
        assert!(persister.flush().is_ok());
        assert_eq!(
            store
                .load_or_default()
                .ok()
                .map(|c| c.local.vault_timeout_minutes),
            Some(77)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counterexample_running_worker_retains_dirty_generation_after_transient_save_error() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_cfg_worker_retry_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.toml");
        let store = ConfigStore::new(cfg_path.clone());
        let shared = Arc::new(ArcSwap::from_pointee(AppConfig::default()));
        let persister =
            ConfigPersister::spawn(store.clone(), Arc::clone(&shared), Arc::new(|_| Ok(())));

        // 1. Spawn the real worker with an initial successful save.
        let mut init = (**shared.load()).clone();
        init.local.vault_timeout_minutes = 11;
        shared.store(Arc::new(init));
        persister.schedule_save(None);
        assert!(persister.flush().is_ok());
        assert!(persister.is_worker_spawned());

        // 2. Replace config.toml with a non-empty directory so the worker's Save batch fails.
        assert!(std::fs::remove_file(&cfg_path).is_ok());
        assert!(std::fs::create_dir(&cfg_path).is_ok());
        assert!(std::fs::write(cfg_path.join("blocker"), b"x").is_ok());

        let mut updated = (**shared.load()).clone();
        updated.local.vault_timeout_minutes = 88;
        shared.store(Arc::new(updated));
        persister.schedule_save(None);

        // Give the worker thread a moment to process the Save batch on its own, then flush:
        // flush() must still observe the unpersisted generation and fail while blocked.
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            persister.flush().is_err(),
            "subsequent flush() must not return Ok while a prior Save batch failed on disk"
        );

        // 3. Remove the blocking directory and flush again: worker must retry and persist 88.
        assert!(std::fs::remove_dir_all(&cfg_path).is_ok());
        assert!(persister.flush().is_ok());
        assert_eq!(
            store
                .load_or_default()
                .ok()
                .map(|c| c.local.vault_timeout_minutes),
            Some(88),
            "flush() after clearing transient disk obstruction must persist the dirty generation"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn payload_privacy_filter_skips_secrets_and_ignore_regex_rules() {
        let mut cfg = AppConfig::default();
        let secret = ClipboardPayload::Text {
            plain: "ghp_1234567890abcdefghij1234567890abcd".to_owned(),
        };
        assert!(should_skip_captured_payload(&secret, &cfg));

        cfg.portable.filter_sensitive_secrets = false;
        assert!(!should_skip_captured_payload(&secret, &cfg));

        cfg.portable.filter_sensitive_secrets = true;
        assert!(should_skip_captured_payload(&secret, &cfg));

        let ordinary = ClipboardPayload::Text {
            plain: "INTERNAL_TOKEN_999".to_owned(),
        };
        assert!(!should_skip_captured_payload(&ordinary, &cfg));

        cfg.portable.ignore_regex_rules = vec![r"^INTERNAL_TOKEN_\d+$".to_owned()];
        assert!(should_skip_captured_payload(&ordinary, &cfg));
    }

    #[test]
    fn platform_paste_errors_map_to_localized_toast_messages() {
        for locale in ["zh-CN", "en-US"] {
            cbx_config::i18n::set_locale(locale);
            let messages = [
                PlatformError::PasteKeyNotSent,
                PlatformError::PasteClipboardChanged,
                PlatformError::PasteConfidential,
                PlatformError::PasteTransferBusy,
                PlatformError::ModifiersHeld,
                PlatformError::input_simulation("internal fixture"),
            ]
            .map(|error| {
                toast_message_for_platform_error(&error).expect("localized paste outcome")
            });
            assert_eq!(
                messages
                    .iter()
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                messages.len()
            );
            assert!(messages.iter().all(|s| !s.is_empty()
                && !s.contains("internal fixture")
                && !s.starts_with("toast.")));
            assert_eq!(
                toast_message_for_platform_error(&PlatformError::PasteSuperseded),
                None
            );
        }
        cbx_config::i18n::set_locale("zh-CN");
        let elevated_zh = toast_message_for_platform_error(&PlatformError::ElevatedTargetBlocked);
        assert!(elevated_zh.as_deref().is_some_and(|s| s.contains("管理员")));
        let blocked = PlatformError::input_simulation("synthetic");
        let not_confirmed_zh = toast_message_for_platform_error(&blocked);
        assert!(
            not_confirmed_zh
                .as_deref()
                .is_some_and(|s| s.contains("目标"))
        );
        let mods_zh = toast_message_for_platform_error(&PlatformError::ModifiersHeld);
        assert!(
            mods_zh
                .as_deref()
                .is_some_and(|s| s.contains("修饰键") && !s.contains("避免重复"))
        );
        assert_ne!(mods_zh, not_confirmed_zh);
        let secure_zh = toast_message_for_platform_error(&PlatformError::SecureInputBlocked);
        assert!(secure_zh.as_deref().is_some_and(|s| s.contains("安全")));
        let ax_zh = toast_message_for_platform_error(&PlatformError::AccessibilityPermissionDenied);
        assert!(ax_zh.as_deref().is_some_and(|s| s.contains("辅助功能")));

        cbx_config::i18n::set_locale("en-US");
        let elevated_en = toast_message_for_platform_error(&PlatformError::ElevatedTargetBlocked);
        assert!(
            elevated_en
                .as_deref()
                .is_some_and(|s| s.to_ascii_lowercase().contains("elevated"))
        );
        let not_confirmed_en = toast_message_for_platform_error(&blocked);
        assert!(
            not_confirmed_en
                .as_deref()
                .is_some_and(|s| s.contains("destination"))
        );
        let mods_en = toast_message_for_platform_error(&PlatformError::ModifiersHeld);
        assert!(
            mods_en
                .as_deref()
                .is_some_and(|s| s.to_ascii_lowercase().contains("modifier"))
        );
        assert_ne!(mods_en, not_confirmed_en);
        let secure_en = toast_message_for_platform_error(&PlatformError::SecureInputBlocked);
        assert!(
            secure_en
                .as_deref()
                .is_some_and(|s| s.to_ascii_lowercase().contains("secure"))
        );
        let ax_en = toast_message_for_platform_error(&PlatformError::AccessibilityPermissionDenied);
        assert!(
            ax_en
                .as_deref()
                .is_some_and(|s| s.to_ascii_lowercase().contains("accessibility"))
        );
        assert!(toast_message_for_platform_error(&PlatformError::window("other")).is_none());
        cbx_config::i18n::set_locale("zh-CN");
    }

    #[test]
    fn pending_toast_slot_expires_stale_messages_after_ttl() {
        let slot: PendingToastSlot = Arc::new(std::sync::Mutex::new(None));
        let t0 = Instant::now();
        if let Ok(mut g) = slot.lock() {
            *g = Some(("fresh".to_owned(), t0));
        }
        assert_eq!(
            take_fresh_toast_from_slot(&slot, t0 + Duration::from_millis(500), PENDING_TOAST_TTL),
            Some("fresh".to_owned())
        );

        if let Ok(mut g) = slot.lock() {
            *g = Some(("stale".to_owned(), t0));
        }
        assert_eq!(
            take_fresh_toast_from_slot(
                &slot,
                t0 + PENDING_TOAST_TTL + Duration::from_millis(1),
                PENDING_TOAST_TTL
            ),
            None
        );
    }

    #[test]
    fn counterexample_config_persister_flush_surfaces_disk_save_failure() {
        let blocker = std::env::temp_dir().join(format!(
            "cbx_cfg_blocker_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        assert!(std::fs::write(&blocker, b"not-a-directory").is_ok());

        let store = ConfigStore::new(blocker.join("config.toml"));
        let cfg = Arc::new(ArcSwap::from_pointee(AppConfig::default()));
        let persister = ConfigPersister::spawn(store, cfg, Arc::new(|_| Ok(())));
        persister.schedule_save(None);
        let flush_res = persister.flush();
        assert!(
            flush_res.is_err(),
            "flush must return Err when config.toml cannot be persisted"
        );

        let _ = std::fs::remove_file(&blocker);
    }

    #[test]
    fn counterexample_pending_startup_survives_disk_save_failure() {
        let blocker = std::env::temp_dir().join(format!(
            "cbx_cfg_blocker_startup_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        assert!(std::fs::write(&blocker, b"not-a-directory").is_ok());
        let store = ConfigStore::new(blocker.join("config.toml"));
        let cfg = Arc::new(ArcSwap::from_pointee(AppConfig::default()));
        let called = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let called_for_closure = Arc::clone(&called);
        let persister = ConfigPersister::spawn(
            store,
            cfg,
            Arc::new(move |enabled| {
                if enabled {
                    called_for_closure.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                }
                Ok(())
            }),
        );
        persister.schedule_save(Some(true));
        assert!(persister.flush().is_err());
        assert_eq!(called.load(std::sync::atomic::Ordering::Acquire), 0);
        assert_eq!(
            persister
                .generations
                .lock()
                .ok()
                .and_then(|g| g.pending_startup),
            Some(true),
            "pending_startup must survive a failed config save"
        );

        let _ = std::fs::remove_file(&blocker);
        assert!(std::fs::create_dir_all(&blocker).is_ok());
        persister.schedule_save(None);
        assert!(persister.flush().is_ok());
        assert_eq!(called.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(
            persister
                .generations
                .lock()
                .ok()
                .and_then(|g| g.pending_startup),
            None
        );
        let _ = std::fs::remove_dir_all(&blocker);
    }
    #[test]
    fn counterexample_failed_os_autostart_sync_keeps_pending_startup_and_surfaces_error() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_cfg_autostart_retry_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let store = ConfigStore::new(dir.join("config.toml"));
        let cfg = Arc::new(ArcSwap::from_pointee(AppConfig::default()));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fail_first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let attempts_c = Arc::clone(&attempts);
        let fail_c = Arc::clone(&fail_first);
        let persister = ConfigPersister::spawn(
            store,
            cfg,
            Arc::new(move |enabled| {
                attempts_c.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                if enabled && fail_c.load(std::sync::atomic::Ordering::Acquire) {
                    Err("simulated OS autostart registration refusal".to_owned())
                } else {
                    Ok(())
                }
            }),
        );
        persister.schedule_save(Some(true));
        assert!(
            persister.flush().is_err(),
            "OS autostart failure must surface as a persistence error"
        );
        // The worker may run the queued save and the flush as one batch or as two, so the
        // failing registration ran at least once.
        assert!(attempts.load(std::sync::atomic::Ordering::Acquire) >= 1);
        assert_eq!(
            persister
                .generations
                .lock()
                .ok()
                .and_then(|g| g.pending_startup),
            Some(true),
            "pending_startup must survive a failed OS autostart sync so it retries"
        );

        // Next flush retries and succeeds once the OS accepts registration; only then is
        // pending_startup cleared.
        fail_first.store(false, std::sync::atomic::Ordering::Release);
        let before = attempts.load(std::sync::atomic::Ordering::Acquire);
        assert!(persister.flush().is_ok());
        assert!(attempts.load(std::sync::atomic::Ordering::Acquire) > before);
        assert_eq!(
            persister
                .generations
                .lock()
                .ok()
                .and_then(|g| g.pending_startup),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
#[path = "config_characterization_tests.rs"]
mod characterization_tests;
