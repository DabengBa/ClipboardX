//! Integration, counterexample, and property tests for `VaultStore` public contract invariants,
//! cross-process remaining-TTL restoration, lifecycle hooks, and Unicode/LIKE query semantics.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use cbx_model::{SecretStore, StorageError, VaultEntryDraft, VaultEntryId, VaultUnlockPolicy};
use cbx_storage::VaultStore;
use proptest::prelude::*;
use zeroize::Zeroizing;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct MemorySecretStore {
    trusted_dek: Mutex<Option<Vec<u8>>>,
}

impl SecretStore for MemorySecretStore {
    fn get_or_create_master_key(&self) -> Result<Zeroizing<Vec<u8>>, StorageError> {
        Ok(Zeroizing::new(vec![0xAB; 32]))
    }

    fn save_vault_trusted_dek(&self, dek: &[u8]) -> Result<(), StorageError> {
        let mut guard = self
            .trusted_dek
            .lock()
            .map_err(|_| StorageError::Keyring("memory secret mutex poisoned".to_owned()))?;
        *guard = Some(dek.to_vec());
        Ok(())
    }

    fn load_vault_trusted_dek(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError> {
        let guard = self
            .trusted_dek
            .lock()
            .map_err(|_| StorageError::Keyring("memory secret mutex poisoned".to_owned()))?;
        Ok(guard.clone().map(Zeroizing::new))
    }

    fn clear_vault_trusted_dek(&self) -> Result<(), StorageError> {
        let mut guard = self
            .trusted_dek
            .lock()
            .map_err(|_| StorageError::Keyring("memory secret mutex poisoned".to_owned()))?;
        *guard = None;
        Ok(())
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "cbx_vault_it_{label}_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn unlock_trusted_refuses_to_create_passphrase_free_bare_vault() -> TestResult {
    let dir = TempDirGuard::new("no_bare_vault")?;
    let store = VaultStore::new(dir.path().join("vault.db"));
    let secrets = MemorySecretStore::default();

    assert!(matches!(
        store.unlock_trusted(&secrets),
        Err(StorageError::VaultLocked)
    ));
    assert!(!store.exists());
    assert!(!store.has_passphrase_envelope());
    assert!(secrets.load_vault_trusted_dek()?.is_none());
    Ok(())
}

#[test]
fn row_metas_like_escaping_and_unicode_search_preserve_semantics() -> TestResult {
    let dir = TempDirGuard::new("like_escape_and_row_metas")?;
    let db_path = dir.path().join("vault.db");
    let envelope_path = db_path.with_extension("key.json");
    let store = VaultStore::new(db_path);
    store.set_lock_config(VaultUnlockPolicy::OncePerSession, 10);

    store.init_with_passphrase(b"pass-secure-1", None)?;
    assert!(envelope_path.exists());
    assert_eq!(store.pragma_temp_store()?, 2);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&envelope_path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let mut last_id = VaultEntryId(0);
    for (idx, (title, user, note)) in [
        ("100% Discount", "u1", "promo"),
        ("my_secret_vault", "u2", "underscore"),
        ("corp\\admin", "u3", "backslash"),
        ("ordinary entry", "u4", "plain"),
        ("Привет Пароль", "u5", "cyrillic"),
    ]
    .into_iter()
    .enumerate()
    {
        last_id = store.create_entry(
            &VaultEntryDraft::basic(title, user, format!("pw-{idx}"), note, idx % 2 == 0),
            "",
            1_000 + idx as i64,
        )?;
    }

    assert_eq!(store.list_row_metas("%")?.len(), 1);
    assert_eq!(store.list_row_metas("_")?.len(), 1);
    assert_eq!(store.list_row_metas("\\")?.len(), 1);
    assert_eq!(store.list_row_metas("привет")?.len(), 1);
    assert_eq!(store.get_secret_detail(last_id)?.password, "pw-4");
    assert!(matches!(
        store.get_secret_detail(VaultEntryId(99_999)),
        Err(StorageError::NotFound(_))
    ));
    Ok(())
}

#[test]
fn counterexample_restore_session_preserves_remaining_ttl_and_fires_lifecycle_hooks() -> TestResult
{
    let dir = TempDirGuard::new("restore_remaining_ttl")?;
    let db_path = dir.path().join("vault.db");
    let store = VaultStore::new(db_path.clone());
    store.set_lock_config(VaultUnlockPolicy::PromptWithTimeout, 5);
    store.init_with_passphrase(b"handoff-pass", None)?;
    let entry_id = store.create_entry(
        &VaultEntryDraft::basic("Bank", "alice", "s3cr3t", "", false),
        "bank",
        1_000,
    )?;
    let exported_dek = store
        .export_unlocked_dek()
        .ok_or_else(|| std::io::Error::other("missing active DEK"))?;
    store.lock();

    // Zero remaining TTL must be rejected immediately without resurrecting the session.
    assert!(matches!(
        store.restore_unlocked_session_with_dek(Zeroizing::new(*exported_dek), Some(0)),
        Err(StorageError::VaultLocked)
    ));
    assert!(!store.is_unlocked());

    // Restoring with 20s remaining on a 5-minute policy must preserve ~20s remaining, NOT 300s.
    let active_hits = Arc::new(AtomicUsize::new(0));
    let expired_hits = Arc::new(AtomicUsize::new(0));
    let active_cb = Arc::clone(&active_hits);
    let expired_cb = Arc::clone(&expired_hits);
    store.set_session_lifecycle_hooks(
        Arc::new(move || {
            active_cb.fetch_add(1, Ordering::AcqRel);
        }),
        Arc::new(move || {
            expired_cb.fetch_add(1, Ordering::AcqRel);
        }),
    );

    store.restore_unlocked_session_with_dek(Zeroizing::new(*exported_dek), Some(20_000))?;
    let rem = store
        .remaining_unlock_seconds()
        .ok_or_else(|| std::io::Error::other("expected remaining seconds"))?;
    assert!(
        rem <= 20,
        "restored session must honor daemon remaining TTL <= 20s, got {rem}s"
    );

    // Passive read must NOT fire on_active_activity or extend TTL.
    let _ = store.list_row_metas("")?;
    let _ = store.get_secret_detail_passive(entry_id)?;
    assert_eq!(active_hits.load(Ordering::Acquire), 0);
    assert!(store.remaining_unlock_seconds().is_some_and(|s| s <= 20));

    // Explicit user read MUST fire on_active_activity and renew back to full 300s window.
    let detail = store.get_secret_detail(entry_id)?;
    assert_eq!(detail.password, "s3cr3t");
    assert_eq!(active_hits.load(Ordering::Acquire), 1);
    assert!(store.remaining_unlock_seconds().is_some_and(|s| s >= 295));

    // Tightening timeout below accumulated idle time fires on_timeout_expired once.
    store.lock();
    store.restore_unlocked_session_with_dek(Zeroizing::new(*exported_dek), Some(5_000))?;
    assert!(store.set_lock_config(VaultUnlockPolicy::PromptWithTimeout, 1));
    assert!(!store.is_unlocked());
    assert_eq!(expired_hits.load(Ordering::Acquire), 1);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]
    #[test]
    fn property_restore_with_remaining_ttl_clamps_to_policy_timeout(
        timeout_minutes in 1u32..=15,
        rem_secs in 1u64..=1_200,
    ) {
        let dir = TempDirGuard::new("prop_restore_ttl")
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let store = VaultStore::new(dir.path().join("vault.db"));
        store.set_lock_config(VaultUnlockPolicy::PromptWithTimeout, timeout_minutes);
        store
            .init_with_passphrase(b"prop-pass", None)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let dek = store
            .export_unlocked_dek()
            .ok_or_else(|| TestCaseError::fail("expected DEK"))?;
        store.lock();

        store
            .restore_unlocked_session_with_dek(dek, Some(rem_secs * 1_000))
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let cap_secs = u64::from(timeout_minutes) * 60;
        let expected_upper = rem_secs.min(cap_secs);
        let got = store
            .remaining_unlock_seconds()
            .ok_or_else(|| TestCaseError::fail("expected remaining seconds"))?;
        prop_assert!(
            got <= expected_upper,
            "remaining {got}s exceeded capped TTL {expected_upper}s"
        );
        prop_assert!(
            got + 2 >= expected_upper,
            "remaining {got}s drifted below expected {expected_upper}s"
        );
    }
}
