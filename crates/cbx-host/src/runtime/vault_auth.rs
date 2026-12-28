//! Vault authorization and unlock-policy host adapters.

use std::sync::Arc;

use cbx_domain::{
    AppConfig, ClipboardXError, PlatformCapabilities, VaultAuthOrigin, VaultFailureKind,
    VaultPassphraseChangePlan, VaultPolicyChangeOutcome, VaultUnlockPolicy,
};
use cbx_engine::{CoreEngineActor, VaultAuthOutcome};
use cbx_ipc::host::{VaultAsyncAuthOutcome, VaultAuthService, VaultSessionPort};
use zeroize::Zeroizing;

use super::AppRuntime;

struct RuntimeVaultAuthService {
    engine: CoreEngineActor,
    config: Arc<arc_swap::ArcSwap<AppConfig>>,
    capabilities: PlatformCapabilities,
    config_write_lock: Arc<std::sync::Mutex<()>>,
    config_persister: super::ConfigPersister,
    events: super::RuntimeEventSink,
}

impl RuntimeVaultAuthService {
    fn map_engine_outcome(outcome: VaultAuthOutcome) -> VaultAsyncAuthOutcome {
        match outcome {
            VaultAuthOutcome::Unlocked {
                dataset_epoch,
                vault_epoch,
            } => VaultAsyncAuthOutcome::Unlocked {
                dataset_epoch,
                vault_epoch,
            },
            VaultAuthOutcome::NotUnlocked => VaultAsyncAuthOutcome::NotUnlocked,
            VaultAuthOutcome::SupersededByLock { persisted_init } => {
                VaultAsyncAuthOutcome::SupersededByLock { persisted_init }
            }
        }
    }

    fn should_cache_trusted(&self) -> bool {
        self.capabilities.secret_store_state().is_supported()
            && self.config.load().local.vault_unlock_policy
                == VaultUnlockPolicy::TrustedDeviceNoPrompt
    }
}

impl VaultAuthService for RuntimeVaultAuthService {
    fn try_unlock_vault_trusted(
        &self,
        ticket: cbx_domain::VaultAuthTicket,
    ) -> Result<VaultAsyncAuthOutcome, VaultFailureKind> {
        if !self.capabilities.secret_store_state().is_supported() {
            return Ok(VaultAsyncAuthOutcome::NotUnlocked);
        }
        if ticket.origin == VaultAuthOrigin::ExplicitTrusted {
            return self
                .change_vault_policy(ticket, VaultUnlockPolicy::TrustedDeviceNoPrompt)
                .map(|outcome| match outcome {
                    VaultPolicyChangeOutcome::Applied {
                        dataset_epoch,
                        vault_epoch,
                    } => VaultAsyncAuthOutcome::Unlocked {
                        dataset_epoch,
                        vault_epoch,
                    },
                    VaultPolicyChangeOutcome::CredentialUnavailable => {
                        VaultAsyncAuthOutcome::NotUnlocked
                    }
                    VaultPolicyChangeOutcome::Superseded => {
                        VaultAsyncAuthOutcome::SupersededByLock {
                            persisted_init: false,
                        }
                    }
                })
                .map_err(|err| VaultFailureKind::classify(&err));
        }
        self.engine
            .try_unlock_vault_trusted_checked_with_ticket(ticket)
            .map(Self::map_engine_outcome)
            .map_err(|err| {
                tracing::warn!(error = %err, "background trusted vault unlock failed");
                VaultFailureKind::classify(&err)
            })
    }

    fn unlock_or_init_vault_with_passphrase(
        &self,
        ticket: cbx_domain::VaultAuthTicket,
        passphrase: Zeroizing<Vec<u8>>,
    ) -> Result<VaultAsyncAuthOutcome, VaultFailureKind> {
        if passphrase.len() < 4 {
            return Err(VaultFailureKind::PassphraseTooShort);
        }
        let snap = self.engine.snapshot_handle().load();
        let cache_trusted = self.should_cache_trusted();
        let res = if ticket.origin == cbx_domain::VaultAuthOrigin::AttachPassphrase {
            self.engine
                .attach_vault_passphrase_checked_with_ticket(ticket, &passphrase)
        } else if !snap.vault_exists || !snap.vault_has_passphrase {
            if snap.vault_unlocked {
                self.engine
                    .attach_vault_passphrase_checked_with_ticket(ticket, &passphrase)
            } else {
                self.engine.init_vault_with_passphrase_checked_with_ticket(
                    ticket,
                    &passphrase,
                    cache_trusted,
                )
            }
        } else {
            self.engine
                .unlock_vault_with_passphrase_checked_with_ticket(
                    ticket,
                    &passphrase,
                    cache_trusted,
                )
        };
        drop(passphrase);
        res.map(Self::map_engine_outcome).map_err(|err| {
            tracing::warn!(error = %err, "background passphrase vault unlock failed");
            VaultFailureKind::classify(&err)
        })
    }

    fn change_vault_policy(
        &self,
        ticket: cbx_domain::VaultAuthTicket,
        target: VaultUnlockPolicy,
    ) -> Result<VaultPolicyChangeOutcome, ClipboardXError> {
        if target == VaultUnlockPolicy::TrustedDeviceNoPrompt
            && !self.capabilities.secret_store_state().is_supported()
        {
            return Ok(VaultPolicyChangeOutcome::CredentialUnavailable);
        }
        let persister = self.config_persister.clone();
        let config_write_lock = Arc::clone(&self.config_write_lock);
        let outcome = self
            .engine
            .change_vault_policy(ticket, target, move |policy| {
                persister.commit_vault_policy(&config_write_lock, policy)
            })?;
        if matches!(outcome, VaultPolicyChangeOutcome::Applied { .. }) {
            self.events.notify_ui(super::UiEvent::ConfigUpdated);
        }
        Ok(outcome)
    }
}

impl VaultSessionPort for AppRuntime {
    fn begin_vault_auth_ticket(
        &self,
        origin: cbx_domain::VaultAuthOrigin,
    ) -> cbx_domain::VaultAuthTicket {
        self.engine.capture_vault_auth_ticket(origin)
    }
    fn auth_service(&self) -> Arc<dyn VaultAuthService> {
        Arc::new(RuntimeVaultAuthService {
            engine: self.engine.clone(),
            config: Arc::clone(&self.config),
            capabilities: self.capabilities(),
            config_write_lock: Arc::clone(&self.config_write_lock),
            config_persister: self.config_persister.clone(),
            events: self.event_sink(),
        })
    }

    fn supports_trusted_vault_keyring(&self) -> bool {
        self.cached_capabilities.supports_trusted_vault_keyring()
    }
    fn lock_vault_session_with_reason(
        &self,
        reason: cbx_domain::VaultLockReason,
    ) -> Result<(), ClipboardXError> {
        AppRuntime::lock_vault_session_with_reason(self, reason)
    }
    fn vault_lock_reason(&self) -> cbx_domain::VaultLockReason {
        self.engine.vault_lock_reason()
    }
    fn reset_vault_session(&self) -> Result<(), ClipboardXError> {
        AppRuntime::reset_vault_session(self)
    }
    fn prepare_vault_passphrase_change(&self) -> VaultPassphraseChangePlan {
        AppRuntime::prepare_vault_passphrase_change(self)
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(super) struct TestVaultSystem(PlatformCapabilities);

#[cfg(any(test, feature = "test-support"))]
impl TestVaultSystem {
    pub(super) fn new(caps: PlatformCapabilities, policy: cbx_domain::SecretStorePolicy) -> Self {
        Self(caps.with_secret_store_policy(policy))
    }
}

#[cfg(any(test, feature = "test-support"))]
impl cbx_platform::SystemBackend for TestVaultSystem {
    fn detect_capabilities(&self) -> PlatformCapabilities {
        self.0.clone()
    }

    fn local_utc_offset_seconds(&self) -> i32 {
        0
    }

    fn trim_allocator_caches(&self) {}

    fn show_native_confirm_dialog(&self, _: &str, _: &str, _: &str) -> std::io::Result<bool> {
        Ok(false)
    }

    fn open_external_url(&self, _: &str) -> Result<(), cbx_domain::PlatformError> {
        Err(cbx_domain::PlatformError::unsupported(
            "isolated vault test cannot open a browser".to_owned(),
        ))
    }

    fn reveal_file_in_os(&self, _: &str) -> Result<(), cbx_domain::PlatformError> {
        Err(cbx_domain::PlatformError::unsupported(
            "isolated vault test cannot open a file manager".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;

    use cbx_config::ConfigStore;
    use cbx_domain::{SecretStore, StorageError, VaultAuthTicket};

    use crate::test_support::{IsolatedTestDir, acquire_headless_ui_test_lock};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;
    type ReadLatch = (mpsc::Sender<()>, mpsc::Receiver<()>);

    #[derive(Default)]
    struct PolicyTestKeyring {
        credential: Mutex<Option<Zeroizing<Vec<u8>>>>,
        fail_save: AtomicBool,
        fail_clear: AtomicBool,
        trusted_reads_unavailable: AtomicBool,
        reads: AtomicUsize,
        read_latch: Mutex<Option<ReadLatch>>,
    }

    impl PolicyTestKeyring {
        fn has_credential(&self) -> bool {
            self.credential.lock().is_ok_and(|slot| slot.is_some())
        }
    }

    impl SecretStore for PolicyTestKeyring {
        fn get_or_create_master_key(&self) -> Result<Zeroizing<Vec<u8>>, StorageError> {
            Ok(Zeroizing::new(vec![0x45; 32]))
        }

        fn save_vault_trusted_dek(&self, bytes: &[u8]) -> Result<(), StorageError> {
            if self.fail_save.swap(false, Ordering::SeqCst) {
                return Err(StorageError::keyring("injected keyring save error"));
            }
            *self
                .credential
                .lock()
                .map_err(|_| StorageError::keyring("test keyring lock"))? =
                Some(Zeroizing::new(bytes.to_vec()));
            Ok(())
        }

        fn load_vault_trusted_dek(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.trusted_reads_unavailable.load(Ordering::SeqCst) {
                return Ok(None);
            }
            let latch = self
                .read_latch
                .lock()
                .map_err(|_| StorageError::keyring("test read latch"))?
                .take();
            if let Some((entered, release)) = latch {
                entered
                    .send(())
                    .map_err(|_| StorageError::keyring("test latch receiver missing"))?;
                release
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|_| StorageError::keyring("test read latch timed out"))?;
            }
            Ok(self
                .credential
                .lock()
                .map_err(|_| StorageError::keyring("test keyring lock"))?
                .clone())
        }

        fn clear_vault_trusted_dek(&self) -> Result<(), StorageError> {
            if self.fail_clear.swap(false, Ordering::SeqCst) {
                return Err(StorageError::keyring("injected keyring clear error"));
            }
            self.credential
                .lock()
                .map_err(|_| StorageError::keyring("test keyring lock"))?
                .take();
            Ok(())
        }
    }

    fn ticket(runtime: &AppRuntime) -> VaultAuthTicket {
        runtime
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitTrusted)
    }

    #[test]
    fn explicit_policy_uses_real_credential_and_reopens_under_saved_policy() -> TestResult {
        let _serial = acquire_headless_ui_test_lock();
        for strict_policy in [
            VaultUnlockPolicy::PromptWithTimeout,
            VaultUnlockPolicy::OncePerSession,
        ] {
            let dir = IsolatedTestDir::new("vault_policy_restart");
            let keys = Arc::new(PolicyTestKeyring::default());
            let rt =
                AppRuntime::new_for_headless_ui_test_with_vault_secret(dir.path(), keys.clone())?;
            let auth = rt.vault().auth_service();
            assert!(matches!(
                auth.change_vault_policy(ticket(&rt), strict_policy)?,
                VaultPolicyChangeOutcome::Applied { .. }
            ));
            rt.engine
                .init_vault_with_passphrase(b"test-only-passphrase", false)?;
            rt.engine.lock_vault()?;
            rt.engine.sync_barrier()?;
            assert_eq!(
                auth.change_vault_policy(ticket(&rt), VaultUnlockPolicy::TrustedDeviceNoPrompt)?,
                VaultPolicyChangeOutcome::CredentialUnavailable
            );
            assert_eq!(
                rt.snapshot_config().local.vault_unlock_policy,
                strict_policy
            );
            keys.save_vault_trusted_dek(&[0x98; 32])?;
            assert!(auth.try_unlock_vault_trusted(ticket(&rt)).is_err());
            assert_eq!(
                rt.snapshot_config().local.vault_unlock_policy,
                strict_policy
            );

            rt.engine
                .unlock_vault_with_passphrase(b"test-only-passphrase", true)?;
            rt.vault()
                .lock_vault_session_with_reason(cbx_domain::VaultLockReason::InitialEntry)?;
            rt.engine.sync_barrier()?;
            let automatic = rt
                .vault()
                .begin_vault_auth_ticket(VaultAuthOrigin::AutoTrustedRefresh);
            assert_eq!(
                auth.try_unlock_vault_trusted(automatic)
                    .map_err(|err| format!("{err:?}"))?,
                VaultAsyncAuthOutcome::NotUnlocked
            );
            assert!(matches!(
                auth.try_unlock_vault_trusted(ticket(&rt))
                    .map_err(|err| format!("{err:?}"))?,
                VaultAsyncAuthOutcome::Unlocked { .. }
            ));
            assert!(rt.render_snapshot().vault_unlocked);
            assert!(keys.has_credential());
            rt.shutdown_gracefully();
            rt.engine.shutdown();
            drop(auth);
            drop(rt);

            let reopened =
                AppRuntime::new_for_headless_ui_test_with_vault_secret(dir.path(), keys.clone())?;
            assert_eq!(
                reopened.snapshot_config().local.vault_unlock_policy,
                VaultUnlockPolicy::TrustedDeviceNoPrompt
            );
            let auth = reopened.vault().auth_service();
            let automatic = reopened
                .vault()
                .begin_vault_auth_ticket(VaultAuthOrigin::AutoTrustedRefresh);
            assert!(matches!(
                auth.try_unlock_vault_trusted(automatic)
                    .map_err(|err| format!("{err:?}"))?,
                VaultAsyncAuthOutcome::Unlocked { .. }
            ));
            assert!(matches!(
                auth.change_vault_policy(ticket(&reopened), strict_policy)?,
                VaultPolicyChangeOutcome::Applied { .. }
            ));
            assert!(!keys.has_credential());
            reopened.shutdown_gracefully();
            reopened.engine.shutdown();
        }
        Ok(())
    }

    #[test]
    fn degraded_secret_store_reopens_locked_with_passphrase_recovery() -> TestResult {
        let _serial = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("vault_policy_degraded_reopen");
        let keys = Arc::new(PolicyTestKeyring::default());
        let passphrase = b"test-only-passphrase";
        let trusted = VaultUnlockPolicy::TrustedDeviceNoPrompt;
        let rt = AppRuntime::new_for_headless_ui_test_with_vault_secret(dir.path(), keys.clone())?;
        rt.engine.init_vault_with_passphrase(passphrase, false)?;
        assert!(matches!(
            rt.vault()
                .auth_service()
                .change_vault_policy(ticket(&rt), trusted)?,
            VaultPolicyChangeOutcome::Applied { .. }
        ));
        rt.shutdown_gracefully();
        rt.engine.shutdown();
        drop(rt);

        keys.trusted_reads_unavailable.store(true, Ordering::SeqCst);
        let reopened = AppRuntime::new_for_headless_ui_test_with_vault_secret_policy(
            dir.path(),
            keys.clone(),
            cbx_domain::SecretStorePolicy::LocalProtectedFileWithKeyringMigration,
        )?;
        assert!(!reopened.vault().supports_trusted_vault_keyring());
        assert_eq!(
            reopened.snapshot_config().local.vault_unlock_policy,
            trusted
        );
        assert!(keys.has_credential());
        assert!(!reopened.render_snapshot().vault_unlocked);
        // Even if the backend can read the old credential again, the host must refuse it.
        keys.trusted_reads_unavailable
            .store(false, Ordering::SeqCst);
        let auth = reopened.vault().auth_service();
        let reads = keys.reads.load(Ordering::SeqCst);
        for origin in [
            VaultAuthOrigin::AutoTrustedRefresh,
            VaultAuthOrigin::ExplicitTrusted,
        ] {
            let accepted = reopened.vault().begin_vault_auth_ticket(origin);
            assert_eq!(
                auth.try_unlock_vault_trusted(accepted)
                    .map_err(|err| format!("{err:?}"))?,
                VaultAsyncAuthOutcome::NotUnlocked
            );
        }
        assert_eq!(
            auth.change_vault_policy(ticket(&reopened), trusted)?,
            VaultPolicyChangeOutcome::CredentialUnavailable
        );
        assert!(!reopened.render_snapshot().vault_unlocked);
        let passphrase_ticket = reopened
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitPassphrase);
        keys.fail_save.store(true, Ordering::SeqCst);
        assert!(matches!(
            auth.unlock_or_init_vault_with_passphrase(
                passphrase_ticket,
                Zeroizing::new(passphrase.to_vec()),
            )
            .map_err(|err| format!("{err:?}"))?,
            VaultAsyncAuthOutcome::Unlocked { .. }
        ));
        assert!(reopened.render_snapshot().vault_unlocked);
        assert_eq!(keys.reads.load(Ordering::SeqCst), reads);
        assert!(keys.fail_save.load(Ordering::SeqCst));
        assert_eq!(
            reopened.snapshot_config().local.vault_unlock_policy,
            trusted
        );
        assert!(keys.has_credential());
        reopened.shutdown_gracefully();
        reopened.engine.shutdown();
        Ok(())
    }

    #[test]
    fn keyring_and_config_failures_preserve_previous_policy_and_credential() -> TestResult {
        let _serial = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("vault_policy_io_failures");
        let keys = Arc::new(PolicyTestKeyring::default());
        let rt = AppRuntime::new_for_headless_ui_test_with_vault_secret(dir.path(), keys.clone())?;
        let auth = rt.vault().auth_service();
        let path = dir.path().join("config.toml");
        let strict = VaultUnlockPolicy::PromptWithTimeout;
        let trusted = VaultUnlockPolicy::TrustedDeviceNoPrompt;
        auth.change_vault_policy(ticket(&rt), strict)?;
        rt.engine
            .init_vault_with_passphrase(b"test-only-passphrase", false)?;
        keys.fail_save.store(true, Ordering::SeqCst);
        assert!(auth.change_vault_policy(ticket(&rt), trusted).is_err());
        assert!(!keys.has_credential());
        assert_eq!(rt.snapshot_config().local.vault_unlock_policy, strict);

        let backup = dir.path().join("config.test-backup");
        std::fs::rename(&path, &backup)?;
        std::fs::create_dir(&path)?;
        assert!(auth.change_vault_policy(ticket(&rt), trusted).is_err());
        assert!(!keys.has_credential());
        assert_eq!(rt.snapshot_config().local.vault_unlock_policy, strict);
        std::fs::remove_dir(&path)?;
        std::fs::rename(&backup, &path)?;

        auth.change_vault_policy(ticket(&rt), trusted)?;
        keys.fail_clear.store(true, Ordering::SeqCst);
        assert!(auth.change_vault_policy(ticket(&rt), strict).is_err());
        assert!(keys.has_credential());
        assert_eq!(rt.snapshot_config().local.vault_unlock_policy, trusted);

        std::fs::rename(&path, &backup)?;
        std::fs::create_dir(&path)?;
        assert!(auth.change_vault_policy(ticket(&rt), strict).is_err());
        assert!(keys.has_credential());
        assert_eq!(rt.snapshot_config().local.vault_unlock_policy, trusted);
        std::fs::remove_dir(&path)?;
        std::fs::rename(&backup, &path)?;
        let reloaded = ConfigStore::new(path).load_or_default()?;
        assert_eq!(reloaded.local.vault_unlock_policy, trusted);
        rt.shutdown_gracefully();
        rt.engine.shutdown();
        Ok(())
    }

    #[test]
    fn lock_during_keyring_read_revokes_policy_change_and_preserves_recovery() -> TestResult {
        let _serial = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("vault_policy_revoked");
        let keys = Arc::new(PolicyTestKeyring::default());
        let rt = AppRuntime::new_for_headless_ui_test_with_vault_secret(dir.path(), keys.clone())?;
        rt.engine
            .init_vault_with_passphrase(b"test-only-passphrase", true)?;
        rt.engine.lock_vault()?;
        rt.engine.sync_barrier()?;
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *keys.read_latch.lock().map_err(|_| "test read latch lock")? =
            Some((entered_tx, release_rx));
        let auth = rt.vault().auth_service();
        let accepted = ticket(&rt);
        let trusted = VaultUnlockPolicy::TrustedDeviceNoPrompt;
        let run = std::thread::spawn(move || auth.change_vault_policy(accepted, trusted));
        let entered = entered_rx.recv_timeout(Duration::from_secs(2));
        let locked = rt.engine.lock_vault();
        let release = release_tx.send(());
        let outcome = run.join().map_err(|_| "policy worker panicked")??;
        entered?;
        locked?;
        release?;
        assert_eq!(outcome, VaultPolicyChangeOutcome::Superseded);
        assert_eq!(
            rt.snapshot_config().local.vault_unlock_policy,
            VaultUnlockPolicy::PromptWithTimeout
        );
        assert!(!rt.render_snapshot().vault_unlocked);
        assert!(keys.has_credential());
        assert!(matches!(
            rt.vault()
                .auth_service()
                .change_vault_policy(ticket(&rt), trusted)?,
            VaultPolicyChangeOutcome::Applied { .. }
        ));
        rt.shutdown_gracefully();
        rt.engine.shutdown();
        Ok(())
    }
}
