use cbx_engine::{ClipboardService, VaultService};
use cbx_model::{SecretStore, StorageError};
use cbx_storage::{BlobStore, HistoryStore, VaultStore};
use std::path::Path;
use std::sync::Arc;
use zeroize::Zeroizing;

struct MemorySecretStore;

impl SecretStore for MemorySecretStore {
    fn get_or_create_master_key(&self) -> Result<Zeroizing<Vec<u8>>, StorageError> {
        Ok(Zeroizing::new(vec![0x77; 32]))
    }

    fn save_vault_trusted_dek(&self, _: &[u8]) -> Result<(), StorageError> {
        Ok(())
    }

    fn load_vault_trusted_dek(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError> {
        Ok(None)
    }

    fn clear_vault_trusted_dek(&self) -> Result<(), StorageError> {
        Ok(())
    }
}

pub fn open_services(
    dir: &Path,
) -> Result<(ClipboardService, VaultService), Box<dyn std::error::Error>> {
    let blobs = BlobStore::new(dir.join("blobs"))?;
    let history = HistoryStore::open(&dir.join("history.db"), Arc::new(blobs))?;
    let vault = VaultService::new(
        VaultStore::new(dir.join("vault.db")),
        Arc::new(MemorySecretStore),
    );
    Ok((ClipboardService::new(history), vault))
}
