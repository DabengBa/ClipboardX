//! Encrypted account vault service orchestrating passphrase envelopes, trusted keyring caching,
//! password-free row projections (`VaultRowMeta`), and on-demand secret loading (`VaultSecretDetail`).

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_model::{
    ClipboardXError, SecretStore, StorageError, VaultEntry, VaultEntryDraft, VaultEntryId,
    VaultRowMeta, VaultSecretDetail, VaultUnlockPolicy,
};
use cbx_storage::VaultStore;
use zeroize::Zeroizing;

use crate::pinyin_index::build_pinyin_index;

/// Orchestrates encrypted `vault.db` access, OS keyring trusted caching,
/// passphrase lifecycle, and pinyin-indexed credential search.
#[derive(Clone)]
pub struct VaultService {
    store: VaultStore,
    secret_store: Arc<dyn SecretStore>,
}

impl VaultService {
    pub fn new(store: VaultStore, secret_store: Arc<dyn SecretStore>) -> Self {
        Self {
            store,
            secret_store,
        }
    }

    pub fn exists(&self) -> bool {
        self.store.exists()
    }

    pub fn has_passphrase_envelope(&self) -> bool {
        self.store.has_passphrase_envelope()
    }

    pub fn set_lock_config(&self, policy: VaultUnlockPolicy, timeout_minutes: u32) -> bool {
        self.store.set_lock_config(policy, timeout_minutes)
    }

    pub fn expire_if_timed_out(&self) -> bool {
        self.store.expire_if_timed_out()
    }

    pub fn is_unlocked(&self) -> bool {
        self.store.is_unlocked()
    }

    pub fn remaining_unlock_seconds(&self) -> Option<u64> {
        self.store.remaining_unlock_seconds()
    }

    pub fn lock(&self) {
        self.store.lock();
    }

    pub fn shrink_memory(&self) {
        self.store.shrink_memory();
    }

    pub fn checkpoint_wal_passive(&self) {
        self.store.checkpoint_wal_passive();
    }

    /// Attempts silent unlock of an already-initialized vault when policy is `TrustedDeviceNoPrompt`.
    /// Returns `Ok(true)` if unlocked silently, `Ok(false)` if uninitialized or a passphrase is required.
    pub fn try_unlock_trusted(&self, policy: VaultUnlockPolicy) -> Result<bool, ClipboardXError> {
        if policy != VaultUnlockPolicy::TrustedDeviceNoPrompt {
            return Ok(false);
        }
        match self.store.unlock_trusted(&*self.secret_store) {
            Ok(()) => Ok(true),
            Err(StorageError::VaultLocked) => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    /// Initializes a brand-new vault with a master passphrase, or seamlessly attaches a
    /// passphrase envelope to an existing trusted-keyring-only `vault.db` using its original DEK.
    pub fn init_with_passphrase(
        &self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        if self.store.exists() && !self.store.has_passphrase_envelope() {
            self.store.attach_passphrase_via_trusted(
                passphrase,
                &*self.secret_store,
                cache_trusted,
            )?;
            return Ok(());
        }
        let store_opt = cache_trusted.then_some(&*self.secret_store);
        self.store.init_with_passphrase(passphrase, store_opt)?;
        Ok(())
    }

    /// Resets an unrecoverable or key-mismatched vault database and envelope so it can be recreated.
    pub fn reset_vault(&self) -> Result<(), ClipboardXError> {
        self.store.reset_vault(&*self.secret_store)?;
        Ok(())
    }

    /// Unlocks an existing passphrase-sealed vault, optionally caching trusted DEK afterward.
    pub fn unlock_with_passphrase(
        &self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        self.store.unlock_with_passphrase(passphrase)?;
        if cache_trusted {
            self.store.enable_trusted_cache(&*self.secret_store)?;
        }
        Ok(())
    }

    /// Exports a zeroizing copy of the currently active in-memory DEK without renewing timeout.
    pub fn export_unlocked_dek(&self) -> Option<Zeroizing<[u8; 32]>> {
        self.store.export_unlocked_dek()
    }

    /// Registers lifecycle callbacks fired on explicit user vault activity or timeout expiration.
    pub fn set_session_lifecycle_hooks(
        &self,
        on_active_activity: Arc<dyn Fn() + Send + Sync>,
        on_timeout_expired: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.store
            .set_session_lifecycle_hooks(on_active_activity, on_timeout_expired);
    }

    /// Restores an unlocked session directly from a zeroizing DEK handed over via daemon IPC,
    /// preserving `remaining_ttl_ms` so passive UI summons never extend idle expiration.
    pub fn restore_unlocked_session_with_dek(
        &self,
        dek: Zeroizing<[u8; 32]>,
        remaining_ttl_ms: Option<u64>,
    ) -> Result<(), ClipboardXError> {
        self.store
            .restore_unlocked_session_with_dek(dek, remaining_ttl_ms)?;
        Ok(())
    }

    /// Enables trusted passwordless unlock for an already unlocked vault session.
    pub fn enable_trusted_while_unlocked(&self) -> Result<(), ClipboardXError> {
        self.store.enable_trusted_cache(&*self.secret_store)?;
        Ok(())
    }

    /// Clears trusted DEK from the OS keyring when switching back to passphrase prompt policies.
    pub fn clear_trusted_cache(&self) -> Result<(), ClipboardXError> {
        self.secret_store.clear_vault_trusted_dek()?;
        Ok(())
    }

    pub fn change_passphrase(&self, current: &[u8], next: &[u8]) -> Result<(), ClipboardXError> {
        self.store.change_passphrase(current, next)?;
        Ok(())
    }

    pub fn attach_passphrase_while_unlocked(&self, next: &[u8]) -> Result<(), ClipboardXError> {
        self.store.attach_passphrase_while_unlocked(next)?;
        Ok(())
    }

    /// Lists password-free vault row metadata inside the unlocked vault without selecting
    /// the `password` column, passively enforcing session timeout without extending expiration.
    pub fn list_row_metas(&self, query: &str) -> Result<Vec<VaultRowMeta>, ClipboardXError> {
        Ok(self.store.list_row_metas(query)?)
    }

    /// Fetches a single decrypted credential detail with zeroizing drop protection on demand
    /// for an explicit user action, enforcing session timeout and renewing idle expiration.
    pub fn get_secret_detail(
        &self,
        id: VaultEntryId,
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        Ok(self.store.get_secret_detail(id)?)
    }

    /// Fetches a single decrypted credential detail passively for UI TOTP countdown rendering,
    /// enforcing session timeout strictly without extending idle expiration.
    pub fn get_secret_detail_passive(
        &self,
        id: VaultEntryId,
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        Ok(self.store.get_secret_detail_passive(id)?)
    }

    pub fn export_all_entries(&self) -> Result<Vec<VaultEntry>, ClipboardXError> {
        Ok(self.store.export_all_entries()?)
    }

    pub fn create_entry(&self, draft: &VaultEntryDraft) -> Result<VaultEntryId, ClipboardXError> {
        let pinyin_idx = build_pinyin_index(&format!(
            "{} {} {}",
            draft.title, draft.login_url, draft.note
        ));
        Ok(self.store.create_entry(draft, &pinyin_idx, now_ms())?)
    }

    pub fn update_entry(
        &self,
        id: VaultEntryId,
        draft: &VaultEntryDraft,
    ) -> Result<(), ClipboardXError> {
        let pinyin_idx = build_pinyin_index(&format!(
            "{} {} {}",
            draft.title, draft.login_url, draft.note
        ));
        Ok(self.store.update_entry(id, draft, &pinyin_idx, now_ms())?)
    }

    pub fn toggle_auto_submit(&self, id: VaultEntryId) -> Result<bool, ClipboardXError> {
        Ok(self.store.toggle_auto_submit(id, now_ms())?)
    }

    pub fn delete_entry(&self, id: VaultEntryId) -> Result<(), ClipboardXError> {
        Ok(self.store.delete_entry(id)?)
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
