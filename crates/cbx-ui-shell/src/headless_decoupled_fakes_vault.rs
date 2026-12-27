//! Credential-port behavior for decoupled headless shell tests.

use super::*;

impl VaultDataPort for FakeBackgroundHistory {
    fn load_vault_secret(
        &self,
        _id: VaultEntryId,
        _epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        Err(ClipboardXError::validation("locked in fake"))
    }
    fn load_vault_secret_passive(
        &self,
        _id: VaultEntryId,
        _epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        Err(ClipboardXError::validation("locked in fake"))
    }
    fn init_vault_with_passphrase(
        &self,
        _passphrase: &[u8],
        _cache_trusted: bool,
    ) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn enable_vault_trusted_while_unlocked(&self) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn execute_create_vault_entry(
        &self,
        _cmd: CreateVaultEntryCommand,
    ) -> WriteOutcome<VaultEntryId> {
        WriteOutcome::Committed {
            value: VaultEntryId(1),
            command_id: CommandId(1),
            data_revision: DataRevision(1),
            projection_revision: ProjectionRevision(1),
            cleanup_warning: None,
        }
    }
    fn execute_update_vault_entry(&self, _cmd: UpdateVaultEntryCommand) -> WriteOutcome<()> {
        WriteOutcome::Committed {
            value: (),
            command_id: CommandId(1),
            data_revision: DataRevision(1),
            projection_revision: ProjectionRevision(1),
            cleanup_warning: None,
        }
    }
    fn execute_delete_vault_entry(&self, _cmd: DeleteVaultEntryCommand) -> WriteOutcome<()> {
        WriteOutcome::Committed {
            value: (),
            command_id: CommandId(1),
            data_revision: DataRevision(1),
            projection_revision: ProjectionRevision(1),
            cleanup_warning: None,
        }
    }
    fn create_vault_entry(&self, _draft: VaultEntryDraft) -> Result<VaultEntryId, ClipboardXError> {
        Ok(VaultEntryId(1))
    }
    fn update_vault_entry(
        &self,
        _id: VaultEntryId,
        _draft: VaultEntryDraft,
    ) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn delete_vault_entry(&self, _id: VaultEntryId) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn toggle_vault_auto_submit(
        &self,
        _id: VaultEntryId,
        _epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<bool, ClipboardXError> {
        Ok(true)
    }
    fn clear_vault_trusted_cache(&self) -> Result<(), ClipboardXError> {
        Ok(())
    }
}
