//! Vault mutation boundary regressions.
use cbx_domain::{StorageError, VaultEntryId};
use cbx_storage::VaultStore;
use std::fs;
#[test]
fn counterexample_vault_mutations_report_not_found_for_missing_id() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir =
        std::env::temp_dir().join(format!("cbx_storage_vault_{}_{nanos}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    assert!(fs::create_dir_all(&dir).is_ok());
    let store = VaultStore::new(dir.join("vault.db"));
    assert!(
        store
            .init_with_passphrase(b"StrongPass#2026!", None)
            .is_ok()
    );

    let missing = VaultEntryId(424_242);
    assert!(matches!(
        store.toggle_auto_submit(missing, 1_750_000_000_000),
        Err(StorageError::NotFound(_))
    ));
    assert!(matches!(
        store.delete_entry(missing),
        Err(StorageError::NotFound(_))
    ));
    let _ = fs::remove_dir_all(&dir);
}
