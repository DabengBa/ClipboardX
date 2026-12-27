//! Encrypted account vault lifecycle and credential CRUD operations on [`CoreEngine`].

use cbx_domain::{
    AppConfig, ClipboardXError, StorageError, VaultEntryDraft, VaultEntryId, VaultSecretDetail,
};

use super::{CoreEngine, MutationEffects};

impl CoreEngine {
    pub(crate) fn adopt_vault_policy(&mut self, config: &AppConfig) -> bool {
        self.config.local.vault_unlock_policy = config.local.vault_unlock_policy;
        self.config.local.vault_timeout_minutes = config.local.vault_timeout_minutes;
        self.vault.set_lock_config(
            config.local.vault_unlock_policy,
            config.local.vault_timeout_minutes,
        )
    }

    /// Passively checks whether the active vault session has timed out, zeroing its DEK and
    /// publishing a locked snapshot immediately when an unlocked session transitions to locked.
    pub fn expire_vault_if_timed_out(&mut self) -> Result<bool, ClipboardXError> {
        let expired = self.vault.expire_if_timed_out();
        if expired || (self.snapshot_cell.load().vault_unlocked && !self.vault.is_unlocked()) {
            self.revocation_gate.bump_vault_epoch();
            self.clear_vault_rows_cache();
            self.apply_effects(MutationEffects::VAULT_AND_SNAPSHOT)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn try_unlock_vault_trusted_raw(&mut self) -> Result<bool, ClipboardXError> {
        self.vault
            .try_unlock_trusted(self.config.local.vault_unlock_policy)
    }

    pub(crate) fn init_vault_with_passphrase_raw(
        &mut self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        self.vault.init_with_passphrase(passphrase, cache_trusted)
    }

    pub(crate) fn unlock_vault_with_passphrase_raw(
        &mut self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        self.vault.unlock_with_passphrase(passphrase, cache_trusted)
    }

    pub(crate) fn attach_vault_passphrase_raw(
        &mut self,
        next: &[u8],
    ) -> Result<(), ClipboardXError> {
        self.vault.attach_passphrase_while_unlocked(next)
    }

    pub(crate) fn clear_vault_rows_cache(&mut self) {
        self.vault_rows_cache = std::sync::Arc::from([]);
        zeroize::Zeroize::zeroize(&mut self.vault_cache_query);
        if self.view_filter.active_tab == cbx_domain::FilterTab::Accounts
            || cbx_content::parse_query(&self.view_filter.search_query).type_filter
                == Some(cbx_domain::FilterTab::Accounts)
        {
            zeroize::Zeroize::zeroize(&mut self.view_filter.search_query);
        }
    }

    pub(crate) fn publish_vault_state_snapshot(&mut self) -> Result<(), ClipboardXError> {
        self.apply_effects(MutationEffects::VAULT_AND_SNAPSHOT)
    }

    /// Immediately zeroizes any in-memory vault DEK and publishes a locked snapshot without
    /// rolling back already-persisted vault initialization files on disk.
    pub(crate) fn force_lock_vault_session(&mut self) {
        self.vault.lock();
        self.clear_vault_rows_cache();
        if let Err(err) = self.apply_effects(MutationEffects::VAULT_AND_SNAPSHOT) {
            tracing::warn!(
                error = %err,
                "failed to refresh locked vault snapshot after superseded auth rollback"
            );
        }
    }

    /// Completes an actor-dispatched vault lock whose `VaultEpoch` was already bumped by
    /// `CoreEngineActor::lock_vault_with_receipt`, zeroing the DEK and publishing the locked
    /// snapshot without issuing a second redundant epoch bump that would invalidate a subsequent
    /// explicit unlock queued after the lock returned.
    pub(crate) fn apply_actor_lock_vault(&mut self) -> Result<(), ClipboardXError> {
        let needs_lock = self.vault.is_unlocked() || self.snapshot_cell.load().vault_unlocked;
        if !needs_lock {
            return Ok(());
        }
        self.vault.lock();
        self.clear_vault_rows_cache();
        self.apply_effects(MutationEffects::VAULT_AND_SNAPSHOT)
    }

    pub fn try_unlock_vault_trusted(&mut self) -> Result<bool, ClipboardXError> {
        let unlocked = self.try_unlock_vault_trusted_raw()?;
        if unlocked {
            self.revocation_gate.bump_vault_epoch();
        }
        self.publish_vault_state_snapshot()?;
        Ok(unlocked)
    }

    pub fn init_vault_with_passphrase(
        &mut self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        self.init_vault_with_passphrase_raw(passphrase, cache_trusted)?;
        self.revocation_gate.bump_vault_epoch();
        self.publish_vault_state_snapshot()
    }

    pub fn unlock_vault_with_passphrase(
        &mut self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        self.unlock_vault_with_passphrase_raw(passphrase, cache_trusted)?;
        self.revocation_gate.bump_vault_epoch();
        self.publish_vault_state_snapshot()
    }

    pub fn lock_vault(&mut self) -> Result<(), ClipboardXError> {
        let needs_lock = self.vault.is_unlocked() || self.snapshot_cell.load().vault_unlocked;
        if !needs_lock {
            return Ok(());
        }
        self.revocation_gate.bump_vault_epoch();
        self.vault.lock();
        self.clear_vault_rows_cache();
        self.apply_effects(MutationEffects::VAULT_AND_SNAPSHOT)
    }

    /// Returns `true` when the vault DEK is currently loaded in memory.
    pub fn is_vault_unlocked(&self) -> bool {
        self.vault.is_unlocked()
    }

    pub fn reset_vault(&mut self) -> Result<(), ClipboardXError> {
        self.revocation_gate.bump_vault_epoch();
        self.clear_vault_rows_cache();
        self.vault.reset_vault()?;
        self.apply_effects(MutationEffects::VAULT_AND_SNAPSHOT)
    }

    pub fn change_vault_passphrase(
        &mut self,
        current: &[u8],
        next: &[u8],
    ) -> Result<(), ClipboardXError> {
        self.vault.change_passphrase(current, next)?;
        self.revocation_gate.bump_vault_epoch();
        self.apply_effects(MutationEffects::VAULT_AND_SNAPSHOT)
    }

    pub(super) fn sync_snapshot_if_vault_locked<T>(&mut self, res: &Result<T, ClipboardXError>) {
        if matches!(
            res,
            Err(ClipboardXError::Storage(StorageError::VaultLocked))
        ) && self.snapshot_cell.load().vault_unlocked
        {
            self.revocation_gate.bump_vault_epoch();
            self.clear_vault_rows_cache();
            let _ = self.apply_effects(MutationEffects::VAULT_AND_SNAPSHOT);
        }
    }

    fn run_vault_mutation<T>(
        &mut self,
        res: Result<T, ClipboardXError>,
    ) -> Result<T, ClipboardXError> {
        self.sync_snapshot_if_vault_locked(&res);
        let value = res?;
        self.apply_effects(MutationEffects::VAULT_AND_SNAPSHOT)?;
        Ok(value)
    }

    pub fn attach_vault_passphrase_while_unlocked(
        &mut self,
        next: &[u8],
    ) -> Result<(), ClipboardXError> {
        let res = self.vault.attach_passphrase_while_unlocked(next);
        self.run_vault_mutation(res)
    }

    pub fn enable_vault_trusted_while_unlocked(&mut self) -> Result<(), ClipboardXError> {
        let res = self.vault.enable_trusted_while_unlocked();
        self.sync_snapshot_if_vault_locked(&res);
        res
    }

    pub fn clear_vault_trusted_cache(&mut self) -> Result<(), ClipboardXError> {
        self.vault.clear_trusted_cache()
    }

    pub fn create_vault_entry(
        &mut self,
        draft: &VaultEntryDraft,
    ) -> Result<VaultEntryId, ClipboardXError> {
        let res = self.vault.create_entry(draft);
        self.run_vault_mutation(res)
    }

    pub fn update_vault_entry(
        &mut self,
        id: VaultEntryId,
        draft: &VaultEntryDraft,
    ) -> Result<(), ClipboardXError> {
        let res = self.vault.update_entry(id, draft);
        self.run_vault_mutation(res)
    }

    pub fn toggle_vault_auto_submit(&mut self, id: VaultEntryId) -> Result<bool, ClipboardXError> {
        let res = self.vault.toggle_auto_submit(id);
        self.run_vault_mutation(res)
    }

    pub fn delete_vault_entry(&mut self, id: VaultEntryId) -> Result<(), ClipboardXError> {
        self.revocation_gate.suppress_vault_entry(id);
        let res = self.vault.delete_entry(id);
        if res.is_err() {
            self.revocation_gate.unsuppress_vault_entry(id);
        }
        self.run_vault_mutation(res)
    }

    pub fn load_vault_secret(
        &mut self,
        id: VaultEntryId,
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        let res = self.vault.get_secret_detail(id);
        self.sync_snapshot_if_vault_locked(&res);
        res
    }

    /// Passively loads a single decrypted vault entry for UI TOTP countdown rendering without
    /// renewing the session idle timer, immediately syncing a locked snapshot on timeout.
    pub fn load_vault_secret_passive(
        &mut self,
        id: VaultEntryId,
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        let res = self.vault.get_secret_detail_passive(id);
        self.sync_snapshot_if_vault_locked(&res);
        res
    }
}
