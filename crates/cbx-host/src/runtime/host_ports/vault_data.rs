//! Engine-backed credential access bound to the active vault generation.

use super::*;

impl VaultDataPort for EngineHistory {
    fn vault_rows_for(&self, history: &HistoryProjection) -> Arc<[cbx_domain::VaultRowMeta]> {
        let current = self.snapshot.load_full();
        if !history.confirmed
            || !history.vault_unlocked
            || !current.vault_unlocked
            || history.revision != current.revision
            || history.dataset_epoch != current.dataset_epoch
            || history.privacy_epoch != current.privacy_epoch
            || history.vault_epoch != current.vault_epoch
        {
            return Arc::from([]);
        }
        Arc::clone(&current.vault_rows)
    }

    fn load_vault_secret(
        &self,
        id: VaultEntryId,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        self.engine.load_vault_secret_for_epoch(id, epochs)
    }
    fn load_vault_secret_passive(
        &self,
        id: VaultEntryId,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        self.engine.load_vault_secret_passive_for_epoch(id, epochs)
    }
    fn init_vault_with_passphrase(
        &self,
        passphrase: &[u8],
        cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        self.engine
            .init_vault_with_passphrase(passphrase, cache_trusted)
    }
    fn enable_vault_trusted_while_unlocked(&self) -> Result<(), ClipboardXError> {
        self.engine.enable_vault_trusted_while_unlocked()
    }
    fn execute_create_vault_entry(
        &self,
        cmd: cbx_domain::CreateVaultEntryCommand,
    ) -> cbx_domain::WriteOutcome<VaultEntryId> {
        self.engine.execute_create_vault_entry(cmd)
    }
    fn execute_update_vault_entry(
        &self,
        cmd: cbx_domain::UpdateVaultEntryCommand,
    ) -> cbx_domain::WriteOutcome<()> {
        self.engine.execute_update_vault_entry(cmd)
    }
    fn execute_delete_vault_entry(
        &self,
        cmd: cbx_domain::DeleteVaultEntryCommand,
    ) -> cbx_domain::WriteOutcome<()> {
        self.engine.execute_delete_vault_entry(cmd)
    }
    fn create_vault_entry(&self, draft: VaultEntryDraft) -> Result<VaultEntryId, ClipboardXError> {
        self.engine.create_vault_entry(draft)
    }
    fn update_vault_entry(
        &self,
        id: VaultEntryId,
        draft: VaultEntryDraft,
    ) -> Result<(), ClipboardXError> {
        self.engine.update_vault_entry(id, draft)
    }
    fn delete_vault_entry(&self, id: VaultEntryId) -> Result<(), ClipboardXError> {
        self.engine.delete_vault_entry(id)
    }
    fn toggle_vault_auto_submit(
        &self,
        id: VaultEntryId,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<bool, ClipboardXError> {
        self.engine.toggle_vault_auto_submit(id, epochs)
    }
    fn clear_vault_trusted_cache(&self) -> Result<(), ClipboardXError> {
        self.engine.clear_vault_trusted_cache()
    }
}
