//! Policy-driven secret storage backed by native OS credential stores or `0o600` local key files.

use std::fs;
use std::path::{Path, PathBuf};

use cbx_model::{SecretStore, SecretStorePolicy, StorageError};
use chacha20poly1305::XChaCha20Poly1305;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use keyring::Entry;
use rand::Rng;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::crypto::CryptoKeys;

const KEYRING_SERVICE: &str = "io.clipboardx.app";
const MASTER_KEY_ACCOUNT: &str = "master_key_v1";
const VAULT_DEK_ACCOUNT: &str = "vault_trusted_dek_v1";
const SYNC_CREDENTIALS_ACCOUNT: &str = "webdav_e2ee_sync_v1";
const LOCAL_SYNC_CREDENTIALS_FILE: &str = ".sync_credentials.enc";
const SYNC_CREDENTIALS_AAD: &[u8] = b"clipboardx.sync.credentials.v1";
const MASTER_KEY_LEN: usize = 32;

/// Zeroizing `(webdav_password, e2ee_passphrase)` credential pair loaded from [`OsSecretStore`].
pub type StoredSyncCredentialPair = (Zeroizing<String>, Zeroizing<Vec<u8>>);

#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
struct StoredSyncCredentials {
    webdav_password: String,
    e2ee_passphrase_hex: String,
}

/// Production `SecretStore` driven entirely by the platform-detected [`SecretStorePolicy`].
///
/// - [`SecretStorePolicy::OsKeyring`]: stores both the database master key and optional trusted
///   vault DEK in the native OS credential store (Windows Credential Manager, Developer ID signed
///   macOS Keychain, or Linux Secret Service).
/// - [`SecretStorePolicy::LocalProtectedFileWithKeyringMigration`]: stores the database master key
///   in a `0o600` local file (`<data_dir>/.master.key`) with one-time automatic migration from the
///   legacy OS keyring entry (`io.clipboardx.app / master_key_v1`), and disables trusted
///   passwordless vault DEK caching so startup never triggers spurious Keychain/keyring prompts.
#[derive(Debug)]
pub struct OsSecretStore {
    policy: SecretStorePolicy,
    data_dir: Option<PathBuf>,
    allow_legacy_keyring_migration: bool,
}

impl Default for OsSecretStore {
    fn default() -> Self {
        Self::new()
    }
}

impl OsSecretStore {
    /// Creates an OS credential-store backed `SecretStore` using [`SecretStorePolicy::OsKeyring`].
    pub const fn new() -> Self {
        Self {
            policy: SecretStorePolicy::OsKeyring,
            data_dir: None,
            allow_legacy_keyring_migration: false,
        }
    }

    /// Creates a policy-driven `SecretStore` bound to the application's local data directory.
    pub fn with_policy(policy: SecretStorePolicy, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            policy,
            data_dir: Some(data_dir.into()),
            allow_legacy_keyring_migration: policy
                == SecretStorePolicy::LocalProtectedFileWithKeyringMigration,
        }
    }

    /// Creates a strictly isolated local-file-only `SecretStore` (`<data_dir>/.master.key`)
    /// that never queries or migrates from the host OS keyring (used by `--smoke-test` and
    /// headless UI tests so host credentials are never touched or leaked).
    pub fn local_file_only(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            policy: SecretStorePolicy::LocalProtectedFileWithKeyringMigration,
            data_dir: Some(data_dir.into()),
            allow_legacy_keyring_migration: false,
        }
    }

    /// Returns the active [`SecretStorePolicy`] governing this store.
    pub const fn policy(&self) -> SecretStorePolicy {
        self.policy
    }

    /// Returns the configured local data directory, if any.
    pub fn data_dir(&self) -> Option<&Path> {
        self.data_dir.as_deref()
    }

    /// Persists the WebDAV application password and client-side E2EE master passphrase in the
    /// active secret store (native OS credential manager under [`SecretStorePolicy::OsKeyring`],
    /// or `XChaCha20-Poly1305` sealed under `.master.key` inside `<data_dir>/.sync_credentials.enc`
    /// under [`SecretStorePolicy::LocalProtectedFileWithKeyringMigration`]), never writing
    /// plaintext secrets to `config.toml`.
    pub fn save_sync_credentials(
        &self,
        webdav_password: &str,
        e2ee_passphrase: &[u8],
    ) -> Result<(), StorageError> {
        let record = StoredSyncCredentials {
            webdav_password: webdav_password.to_owned(),
            e2ee_passphrase_hex: hex::encode(e2ee_passphrase),
        };
        let serialized = Zeroizing::new(
            serde_json::to_vec(&record)
                .map_err(|err| StorageError::Crypto(format!("encode sync credentials: {err}")))?,
        );
        match self.policy {
            SecretStorePolicy::OsKeyring => {
                let entry = Self::entry(SYNC_CREDENTIALS_ACCOUNT)?;
                entry.set_secret(&serialized).map_err(|err| {
                    StorageError::Keyring(format!("save sync credentials failed: {err}"))
                })
            }
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration => {
                let data_dir = self.data_dir.as_deref().ok_or_else(|| {
                    StorageError::Keyring(
                        "local protected key policy requires a configured data_dir".to_owned(),
                    )
                })?;
                let master_key = self.get_or_create_master_key()?;
                let subkeys = CryptoKeys::derive_from_master(&master_key)?;
                let cipher = XChaCha20Poly1305::new((&*subkeys.blob_key).into());
                let mut nonce = [0u8; 24];
                rand::rng().fill_bytes(&mut nonce);
                let ct = cipher
                    .encrypt(
                        (&nonce).into(),
                        Payload {
                            msg: &serialized,
                            aad: SYNC_CREDENTIALS_AAD,
                        },
                    )
                    .map_err(|_| {
                        StorageError::Crypto("encrypt local sync credentials failed".to_owned())
                    })?;
                let mut sealed = Vec::with_capacity(24 + ct.len());
                sealed.extend_from_slice(&nonce);
                sealed.extend_from_slice(&ct);
                file_migration::write_master_key_file_atomic(
                    &data_dir.join(LOCAL_SYNC_CREDENTIALS_FILE),
                    &sealed,
                )
            }
        }
    }

    /// Loads previously saved `(webdav_password, e2ee_passphrase)` from the active secret store.
    pub fn load_sync_credentials(&self) -> Result<Option<StoredSyncCredentialPair>, StorageError> {
        let raw_json: Zeroizing<Vec<u8>> = match self.policy {
            SecretStorePolicy::OsKeyring => {
                let entry = Self::entry(SYNC_CREDENTIALS_ACCOUNT)?;
                match entry.get_secret() {
                    Ok(bytes) if !bytes.is_empty() => Zeroizing::new(bytes),
                    Ok(_) | Err(keyring::Error::NoEntry) => return Ok(None),
                    Err(err) => {
                        return Err(StorageError::Keyring(format!(
                            "load sync credentials failed: {err}"
                        )));
                    }
                }
            }
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration => {
                let Some(data_dir) = self.data_dir.as_deref() else {
                    return Ok(None);
                };
                let path = data_dir.join(LOCAL_SYNC_CREDENTIALS_FILE);
                if !path.is_file() {
                    return Ok(None);
                }
                let sealed = fs::read(&path).map_err(|err| {
                    StorageError::Keyring(format!("read sealed sync credentials: {err}"))
                })?;
                if sealed.len() <= 24 {
                    return Ok(None);
                }
                let (nonce_slice, ct) = sealed.split_at(24);
                let Ok(nonce_arr) = <[u8; 24]>::try_from(nonce_slice) else {
                    return Ok(None);
                };
                let master_key = self.get_or_create_master_key()?;
                let subkeys = CryptoKeys::derive_from_master(&master_key)?;
                let cipher = XChaCha20Poly1305::new((&*subkeys.blob_key).into());
                let pt = cipher
                    .decrypt(
                        (&nonce_arr).into(),
                        Payload {
                            msg: ct,
                            aad: SYNC_CREDENTIALS_AAD,
                        },
                    )
                    .map_err(|_| {
                        StorageError::Crypto("decrypt local sync credentials failed".to_owned())
                    })?;
                Zeroizing::new(pt)
            }
        };

        let mut parsed: StoredSyncCredentials = serde_json::from_slice(&raw_json)
            .map_err(|err| StorageError::Crypto(format!("parse sync credentials: {err}")))?;
        let e2ee_bytes = hex::decode(&parsed.e2ee_passphrase_hex)
            .map_err(|err| StorageError::Crypto(format!("decode sync passphrase hex: {err}")))?;
        let webdav_pw = std::mem::take(&mut parsed.webdav_password);
        Ok(Some((
            Zeroizing::new(webdav_pw),
            Zeroizing::new(e2ee_bytes),
        )))
    }

    /// Removes stored WebDAV and E2EE sync credentials from the active secret store.
    pub fn clear_sync_credentials(&self) -> Result<(), StorageError> {
        match self.policy {
            SecretStorePolicy::OsKeyring => {
                let entry = Self::entry(SYNC_CREDENTIALS_ACCOUNT)?;
                match entry.delete_credential() {
                    Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                    Err(err) => Err(StorageError::Keyring(format!(
                        "clear sync credentials failed: {err}"
                    ))),
                }
            }
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration => {
                if let Some(data_dir) = self.data_dir.as_deref() {
                    let path = data_dir.join(LOCAL_SYNC_CREDENTIALS_FILE);
                    if path.exists() {
                        let _ = fs::remove_file(path);
                    }
                }
                Ok(())
            }
        }
    }

    /// Reads an already-existing legacy `v0.7.x` master key for one-time `history.db` decryption
    /// migration without ever generating or persisting a random replacement key when absent.
    pub fn load_existing_legacy_master_key(&self) -> Result<Zeroizing<Vec<u8>>, StorageError> {
        match self.policy {
            SecretStorePolicy::OsKeyring => {
                let entry = Self::entry(MASTER_KEY_ACCOUNT)?;
                match entry.get_secret() {
                    Ok(secret) if !secret.is_empty() => decode_master_key_bytes(Zeroizing::new(
                        secret,
                    ))
                    .ok_or_else(|| {
                        StorageError::Keyring(
                            "stored legacy master key has unexpected length".to_owned(),
                        )
                    }),
                    Ok(_) | Err(keyring::Error::NoEntry) => Err(StorageError::Keyring(
                        "legacy master key not found in OS credential store for encrypted history.db"
                            .to_owned(),
                    )),
                    Err(err) => Err(StorageError::Keyring(format!(
                        "read legacy master key from OS credential store failed: {err}"
                    ))),
                }
            }
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration => {
                let data_dir = self.data_dir.as_deref().ok_or_else(|| {
                    StorageError::Keyring(
                        "local protected key file policy requires a configured data_dir".to_owned(),
                    )
                })?;
                if self.allow_legacy_keyring_migration {
                    file_migration::FileMasterKeyMigration::new(data_dir)
                        .resolve_existing_only(read_legacy_keychain_master_key)
                } else {
                    file_migration::FileMasterKeyMigration::new(data_dir)
                        .resolve_existing_only(|| file_migration::LegacyKeyLookup::NotFound)
                }
            }
        }
    }

    fn entry(account: &str) -> Result<Entry, StorageError> {
        Entry::new(KEYRING_SERVICE, account)
            .map_err(|err| StorageError::Keyring(format!("create keyring entry failed: {err}")))
    }

    fn get_or_create_os_keyring_master_key() -> Result<Zeroizing<Vec<u8>>, StorageError> {
        let entry = Self::entry(MASTER_KEY_ACCOUNT)?;
        match entry.get_secret() {
            Ok(secret) if !secret.is_empty() => decode_master_key_bytes(Zeroizing::new(secret))
                .ok_or_else(|| {
                    StorageError::Keyring("stored master key has unexpected length".to_owned())
                }),
            Ok(_) | Err(keyring::Error::NoEntry) => {
                let key = generate_random_master_key();
                entry.set_secret(&key).map_err(|err| {
                    StorageError::Keyring(format!("persist master key failed: {err}"))
                })?;
                Ok(key)
            }
            Err(err) => Err(StorageError::Keyring(format!(
                "read master key failed: {err}"
            ))),
        }
    }
}

impl SecretStore for OsSecretStore {
    fn get_or_create_master_key(&self) -> Result<Zeroizing<Vec<u8>>, StorageError> {
        match self.policy {
            SecretStorePolicy::OsKeyring => Self::get_or_create_os_keyring_master_key(),
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration => {
                let data_dir = self.data_dir.as_deref().ok_or_else(|| {
                    StorageError::Keyring(
                        "local protected key file policy requires a configured data_dir".to_owned(),
                    )
                })?;
                if self.allow_legacy_keyring_migration {
                    file_migration::FileMasterKeyMigration::new(data_dir)
                        .resolve(read_legacy_keychain_master_key)
                } else {
                    file_migration::FileMasterKeyMigration::new(data_dir)
                        .resolve(|| file_migration::LegacyKeyLookup::NotFound)
                }
            }
        }
    }

    fn save_vault_trusted_dek(&self, dek: &[u8]) -> Result<(), StorageError> {
        match self.policy {
            SecretStorePolicy::OsKeyring => {
                let entry = Self::entry(VAULT_DEK_ACCOUNT)?;
                entry.set_secret(dek).map_err(|err| {
                    StorageError::Keyring(format!("save trusted vault DEK failed: {err}"))
                })
            }
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration => {
                Err(StorageError::Keyring(
                    "trusted passwordless vault unlock is unavailable because the current \
                     runtime does not provide a stable OS keyring; unlock the vault with your \
                     master passphrase instead"
                        .to_owned(),
                ))
            }
        }
    }

    /// Loads the optional cached trusted-device vault DEK.
    ///
    /// - Under [`SecretStorePolicy::LocalProtectedFileWithKeyringMigration`], returns `Ok(None)`
    ///   directly without touching the OS credential store so startup never triggers spurious
    ///   re-authorization dialogs.
    /// - Under [`SecretStorePolicy::OsKeyring`], returns `Ok(None)` on `keyring::Error::NoEntry`,
    ///   and surfaces credential-store access errors as `Err(StorageError::Keyring(_))` so callers
    ///   never overwrite an existing vault.
    fn load_vault_trusted_dek(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError> {
        match self.policy {
            SecretStorePolicy::OsKeyring => {
                let entry = Self::entry(VAULT_DEK_ACCOUNT)?;
                match entry.get_secret() {
                    Ok(secret) => Ok(Some(Zeroizing::new(secret))),
                    Err(keyring::Error::NoEntry) => Ok(None),
                    Err(err) => Err(format_trusted_dek_load_error(&err.to_string())),
                }
            }
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration => Ok(None),
        }
    }

    fn clear_vault_trusted_dek(&self) -> Result<(), StorageError> {
        match self.policy {
            SecretStorePolicy::OsKeyring => {
                let entry = Self::entry(VAULT_DEK_ACCOUNT)?;
                match entry.delete_credential() {
                    Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                    Err(err) => Err(StorageError::Keyring(format!(
                        "clear trusted vault DEK failed: {err}"
                    ))),
                }
            }
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration => Ok(()),
        }
    }
}

fn generate_random_master_key() -> Zeroizing<Vec<u8>> {
    let mut key = Zeroizing::new(vec![0u8; MASTER_KEY_LEN]);
    rand::rng().fill_bytes(&mut key);
    key
}

fn decode_master_key_bytes(raw: Zeroizing<Vec<u8>>) -> Option<Zeroizing<Vec<u8>>> {
    if raw.len() == MASTER_KEY_LEN {
        return Some(raw);
    }
    let trimmed = raw.trim_ascii();
    if trimmed.len() == MASTER_KEY_LEN * 2
        && let Ok(decoded) = hex::decode(trimmed)
        && decoded.len() == MASTER_KEY_LEN
    {
        return Some(Zeroizing::new(decoded));
    }
    None
}

fn format_trusted_dek_load_error(err_msg: &str) -> StorageError {
    StorageError::Keyring(format!(
        "load trusted vault DEK from OS credential store failed ({err_msg}); \
         trusted passwordless unlock is unavailable until you unlock the vault \
         with your master passphrase"
    ))
}

fn classify_keyring_lookup_error(err: &keyring::Error) -> file_migration::LegacyKeyLookup {
    let message = err.to_string();
    let lower = message.to_ascii_lowercase();
    if matches!(err, keyring::Error::NoStorageAccess(_))
        || lower.contains("no default store")
        || lower.contains("no storage")
        || lower.contains("secret service")
    {
        file_migration::LegacyKeyLookup::StoreUnavailable(message)
    } else {
        file_migration::LegacyKeyLookup::Error(message)
    }
}

fn read_legacy_keychain_master_key() -> file_migration::LegacyKeyLookup {
    let entry = match Entry::new(KEYRING_SERVICE, MASTER_KEY_ACCOUNT) {
        Ok(entry) => entry,
        Err(err) => return classify_keyring_lookup_error(&err),
    };
    match entry.get_secret() {
        Ok(secret) if secret.is_empty() => file_migration::LegacyKeyLookup::NotFound,
        Ok(secret) => file_migration::LegacyKeyLookup::Found(Zeroizing::new(secret)),
        Err(keyring::Error::NoEntry) => file_migration::LegacyKeyLookup::NotFound,
        Err(err) => classify_keyring_lookup_error(&err),
    }
}

mod file_migration {
    use std::fs::{self, OpenOptions};
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};

    use cbx_model::StorageError;
    use zeroize::Zeroizing;

    use super::{decode_master_key_bytes, generate_random_master_key};

    pub(super) const MASTER_KEY_FILE_NAME: &str = ".master.key";
    const LEGACY_HISTORY_DB_NAME: &str = "history.db";

    #[derive(Debug)]
    pub(super) enum LegacyKeyLookup {
        Found(Zeroizing<Vec<u8>>),
        NotFound,
        StoreUnavailable(String),
        Error(String),
    }

    fn has_existing_encrypted_history_db(data_dir: &Path) -> bool {
        let history_path = data_dir.join(LEGACY_HISTORY_DB_NAME);
        matches!(
            crate::legacy_decrypt::is_plaintext_or_new_sqlite_file(&history_path),
            Ok(false)
        )
    }

    pub(super) struct FileMasterKeyMigration<'a> {
        data_dir: &'a Path,
    }

    impl<'a> FileMasterKeyMigration<'a> {
        pub(super) fn new(data_dir: &'a Path) -> Self {
            Self { data_dir }
        }

        pub(super) fn key_path(&self) -> PathBuf {
            self.data_dir.join(MASTER_KEY_FILE_NAME)
        }

        pub(super) fn resolve<F>(
            &self,
            read_legacy_keychain: F,
        ) -> Result<Zeroizing<Vec<u8>>, StorageError>
        where
            F: FnOnce() -> LegacyKeyLookup,
        {
            let key_path = self.key_path();
            if let Some(existing) = read_master_key_file(&key_path)? {
                return Ok(existing);
            }

            let key = match read_legacy_keychain() {
                LegacyKeyLookup::Found(raw) => match decode_master_key_bytes(raw) {
                    Some(decoded) => {
                        tracing::info!(
                            "migrated legacy OS keyring master key to local protected key file"
                        );
                        decoded
                    }
                    None => {
                        return Err(StorageError::Keyring(
                            "legacy OS keyring master key has unexpected length or encoding"
                                .to_owned(),
                        ));
                    }
                },
                LegacyKeyLookup::NotFound => generate_random_master_key(),
                LegacyKeyLookup::StoreUnavailable(reason)
                    if !has_existing_encrypted_history_db(self.data_dir) =>
                {
                    tracing::info!(
                        reason = %reason,
                        "no OS keyring backend configured on fresh install; generating local protected master key"
                    );
                    generate_random_master_key()
                }
                LegacyKeyLookup::StoreUnavailable(err) | LegacyKeyLookup::Error(err) => {
                    return Err(StorageError::Keyring(format!(
                        "read legacy OS keyring master key failed ({err}). \
                         Please allow one-time credential store access for ClipboardX so your \
                         existing encryption key can be automatically migrated to the local \
                         protected key file ({MASTER_KEY_FILE_NAME}) without data loss."
                    )));
                }
            };

            write_master_key_file_atomic(&key_path, &key)?;
            Ok(key)
        }

        pub(super) fn resolve_existing_only<F>(
            &self,
            read_legacy_keychain: F,
        ) -> Result<Zeroizing<Vec<u8>>, StorageError>
        where
            F: FnOnce() -> LegacyKeyLookup,
        {
            let key_path = self.key_path();
            if let Some(existing) = read_master_key_file(&key_path)? {
                return Ok(existing);
            }

            match read_legacy_keychain() {
                LegacyKeyLookup::Found(raw) => {
                    let decoded = decode_master_key_bytes(raw).ok_or_else(|| {
                        StorageError::Keyring(
                            "legacy OS keyring master key has unexpected length or encoding"
                                .to_owned(),
                        )
                    })?;
                    let _ = write_master_key_file_atomic(&key_path, &decoded);
                    Ok(decoded)
                }
                LegacyKeyLookup::NotFound => Err(StorageError::Keyring(format!(
                    "legacy master key file ({MASTER_KEY_FILE_NAME}) not found for encrypted history.db"
                ))),
                LegacyKeyLookup::StoreUnavailable(err) | LegacyKeyLookup::Error(err) => {
                    Err(StorageError::Keyring(format!(
                        "read legacy OS keyring master key failed ({err})"
                    )))
                }
            }
        }
    }

    fn read_master_key_file(path: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError> {
        let bytes = match fs::read(path) {
            Ok(bytes) => Zeroizing::new(bytes),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(StorageError::Keyring(format!(
                    "read local master key file failed: {err}"
                )));
            }
        };

        let key = decode_master_key_bytes(bytes).ok_or_else(|| {
            StorageError::Keyring(format!(
                "local master key file ({MASTER_KEY_FILE_NAME}) is corrupted or has unexpected length"
            ))
        })?;
        enforce_owner_only_permissions(path)?;
        Ok(Some(key))
    }

    pub(super) fn write_master_key_file_atomic(
        target_path: &Path,
        key: &[u8],
    ) -> Result<(), StorageError> {
        let parent = target_path.parent().ok_or_else(|| {
            StorageError::Keyring("local master key path has no parent directory".to_owned())
        })?;
        fs::create_dir_all(parent).map_err(|err| {
            StorageError::Keyring(format!("create master key directory failed: {err}"))
        })?;

        let tmp_name = format!(
            "{MASTER_KEY_FILE_NAME}.tmp.{}.{:016x}",
            std::process::id(),
            rand::random::<u64>()
        );
        let tmp_path = parent.join(tmp_name);

        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        let mut file = options.open(&tmp_path).map_err(|err| {
            StorageError::Keyring(format!("create temporary master key file failed: {err}"))
        })?;

        let commit_result = (|| -> Result<(), StorageError> {
            file.write_all(key).map_err(|err| {
                StorageError::Keyring(format!("write temporary master key file failed: {err}"))
            })?;
            file.sync_all().map_err(|err| {
                StorageError::Keyring(format!("sync temporary master key file failed: {err}"))
            })?;
            drop(file);
            enforce_owner_only_permissions(&tmp_path)?;
            fs::rename(&tmp_path, target_path).map_err(|err| {
                StorageError::Keyring(format!("commit local master key file failed: {err}"))
            })?;
            Ok(())
        })();

        if let Err(err) = commit_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        Ok(())
    }

    #[cfg(unix)]
    fn enforce_owner_only_permissions(path: &Path) -> Result<(), StorageError> {
        use std::os::unix::fs::PermissionsExt;

        let metadata = fs::metadata(path).map_err(|err| {
            StorageError::Keyring(format!("inspect master key file permissions failed: {err}"))
        })?;
        let mode = metadata.permissions().mode() & 0o777;
        if mode != 0o600 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|err| {
                StorageError::Keyring(format!("tighten master key file permissions failed: {err}"))
            })?;
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn enforce_owner_only_permissions(_path: &Path) -> Result<(), StorageError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::file_migration::{FileMasterKeyMigration, LegacyKeyLookup, MASTER_KEY_FILE_NAME};
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!(
                "cbx_keyring_{label}_{}_{:016x}",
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
    fn os_secret_store_constructors_preserve_policy_and_data_dir() {
        let default_store = OsSecretStore::new();
        assert_eq!(default_store.policy(), SecretStorePolicy::OsKeyring);
        assert!(default_store.data_dir().is_none());
        assert_eq!(
            OsSecretStore::default().policy(),
            SecretStorePolicy::OsKeyring
        );
        assert!(OsSecretStore::default().data_dir().is_none());

        let os_store =
            OsSecretStore::with_policy(SecretStorePolicy::OsKeyring, PathBuf::from("os-data"));
        assert_eq!(os_store.policy(), SecretStorePolicy::OsKeyring);
        assert_eq!(os_store.data_dir(), Some(Path::new("os-data")));

        let local_store = OsSecretStore::with_policy(
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration,
            PathBuf::from("local-data"),
        );
        assert_eq!(
            local_store.policy(),
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration
        );
        assert_eq!(local_store.data_dir(), Some(Path::new("local-data")));
    }

    #[test]
    fn local_file_policy_uses_existing_master_key_file_and_disables_trusted_vault_keyring()
    -> TestResult {
        let dir = TempDirGuard::new("local_policy")?;
        let key_path = dir.path().join(MASTER_KEY_FILE_NAME);
        let expected: Vec<u8> = (10u8..42u8).collect();
        fs::write(&key_path, &expected)?;

        let store = OsSecretStore::with_policy(
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration,
            dir.path(),
        );

        let loaded_master = store.get_or_create_master_key()?;
        assert_eq!(*loaded_master, expected);

        assert!(store.load_vault_trusted_dek()?.is_none());
        let save_res = store.save_vault_trusted_dek(&expected);
        assert!(matches!(save_res, Err(StorageError::Keyring(_))));
        store.clear_vault_trusted_dek()?;
        Ok(())
    }

    #[test]
    fn fresh_install_generates_persists_and_reuses_master_key_without_keychain() -> TestResult {
        let dir = TempDirGuard::new("fresh")?;
        let migration = FileMasterKeyMigration::new(dir.path());
        let legacy_calls = AtomicUsize::new(0);

        let created = migration.resolve(|| {
            legacy_calls.fetch_add(1, Ordering::SeqCst);
            LegacyKeyLookup::NotFound
        })?;
        assert_eq!(created.len(), MASTER_KEY_LEN);
        assert_eq!(legacy_calls.load(Ordering::SeqCst), 1);

        let key_path = dir.path().join(MASTER_KEY_FILE_NAME);
        assert!(key_path.exists());
        assert_eq!(fs::read(&key_path)?, *created);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&key_path)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let entries: Vec<_> = fs::read_dir(dir.path())?.collect::<Result<_, _>>()?;
        assert_eq!(entries.len(), 1);

        let loaded = migration.resolve(|| {
            legacy_calls.fetch_add(1, Ordering::SeqCst);
            LegacyKeyLookup::Error("keychain must not be touched after file creation".to_owned())
        })?;
        assert_eq!(*loaded, *created);
        assert_eq!(legacy_calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn existing_hex_master_key_file_is_loaded_and_tightened_without_keychain() -> TestResult {
        let dir = TempDirGuard::new("hex_file")?;
        let key_path = dir.path().join(MASTER_KEY_FILE_NAME);
        let expected: Vec<u8> = (0u8..32u8).collect();
        fs::write(&key_path, hex::encode(&expected))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644))?;
        }

        let legacy_calls = AtomicUsize::new(0);
        let loaded = FileMasterKeyMigration::new(dir.path()).resolve(|| {
            legacy_calls.fetch_add(1, Ordering::SeqCst);
            LegacyKeyLookup::Error("should not consult keychain".to_owned())
        })?;
        assert_eq!(*loaded, expected);
        assert_eq!(legacy_calls.load(Ordering::SeqCst), 0);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&key_path)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        Ok(())
    }

    #[test]
    fn migrates_legacy_keychain_key_once_then_uses_local_file_only() -> TestResult {
        let dir = TempDirGuard::new("migrate_raw")?;
        let migration = FileMasterKeyMigration::new(dir.path());
        let legacy_key = vec![0x5Au8; MASTER_KEY_LEN];
        let legacy_calls = AtomicUsize::new(0);

        let migrated = migration.resolve(|| {
            legacy_calls.fetch_add(1, Ordering::SeqCst);
            LegacyKeyLookup::Found(Zeroizing::new(legacy_key.clone()))
        })?;
        assert_eq!(*migrated, legacy_key);
        assert_eq!(legacy_calls.load(Ordering::SeqCst), 1);

        let key_path = dir.path().join(MASTER_KEY_FILE_NAME);
        assert_eq!(fs::read(&key_path)?, legacy_key);

        let reloaded = migration.resolve(|| {
            legacy_calls.fetch_add(1, Ordering::SeqCst);
            LegacyKeyLookup::Error("legacy keychain must never be queried again".to_owned())
        })?;
        assert_eq!(*reloaded, legacy_key);
        assert_eq!(legacy_calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn migrates_legacy_hex_encoded_keychain_key_to_raw_file() -> TestResult {
        let dir = TempDirGuard::new("migrate_hex")?;
        let migration = FileMasterKeyMigration::new(dir.path());
        let expected: Vec<u8> = (100u8..132u8).collect();
        let legacy_hex = hex::encode(&expected).into_bytes();
        let legacy_calls = AtomicUsize::new(0);

        let migrated = migration.resolve(|| {
            legacy_calls.fetch_add(1, Ordering::SeqCst);
            LegacyKeyLookup::Found(Zeroizing::new(legacy_hex))
        })?;
        assert_eq!(*migrated, expected);
        assert_eq!(legacy_calls.load(Ordering::SeqCst), 1);

        let key_path = dir.path().join(MASTER_KEY_FILE_NAME);
        assert_eq!(fs::read(&key_path)?, expected);
        Ok(())
    }

    #[test]
    fn legacy_keychain_error_fails_strictly_without_creating_key_file() -> TestResult {
        let dir = TempDirGuard::new("legacy_err")?;
        let migration = FileMasterKeyMigration::new(dir.path());

        let result = migration.resolve(|| {
            LegacyKeyLookup::Error("errSecAuthFailed: user canceled authorization".to_owned())
        });
        assert!(matches!(result, Err(StorageError::Keyring(_))));
        if let Err(StorageError::Keyring(msg)) = result {
            assert!(msg.contains("errSecAuthFailed"));
            assert!(msg.contains(MASTER_KEY_FILE_NAME));
            assert!(msg.contains("one-time credential store access"));
        }

        let key_path = dir.path().join(MASTER_KEY_FILE_NAME);
        assert!(!key_path.exists());
        let entries: Vec<_> = fs::read_dir(dir.path())?.collect::<Result<_, _>>()?;
        assert!(entries.is_empty());
        Ok(())
    }

    #[test]
    fn legacy_keychain_corrupted_payload_is_rejected_without_creating_file() -> TestResult {
        let dir = TempDirGuard::new("legacy_corrupt")?;
        let migration = FileMasterKeyMigration::new(dir.path());

        let result = migration.resolve(|| LegacyKeyLookup::Found(Zeroizing::new(vec![0xFF; 12])));
        assert!(matches!(result, Err(StorageError::Keyring(_))));
        assert!(!dir.path().join(MASTER_KEY_FILE_NAME).exists());
        Ok(())
    }

    #[test]
    fn corrupted_master_key_file_is_rejected_without_touching_keychain() -> TestResult {
        for (label, payload) in [
            ("empty", Vec::new()),
            ("short", vec![0xAA; 16]),
            ("bad_hex", vec![b'z'; 64]),
            ("oversized", vec![0xBB; 48]),
        ] {
            let dir = TempDirGuard::new(label)?;
            let key_path = dir.path().join(MASTER_KEY_FILE_NAME);
            fs::write(&key_path, &payload)?;

            let legacy_calls = AtomicUsize::new(0);
            let result = FileMasterKeyMigration::new(dir.path()).resolve(|| {
                legacy_calls.fetch_add(1, Ordering::SeqCst);
                LegacyKeyLookup::NotFound
            });
            assert!(matches!(result, Err(StorageError::Keyring(_))));
            assert_eq!(legacy_calls.load(Ordering::SeqCst), 0);
            assert_eq!(fs::read(&key_path)?, payload);
        }
        Ok(())
    }

    #[test]
    fn trusted_dek_load_error_preserves_keyring_error_variant() {
        let err = format_trusted_dek_load_error("errSecAuthFailed");
        assert!(matches!(err, StorageError::Keyring(_)));
        assert!(err.to_string().contains("errSecAuthFailed"));
    }

    #[test]
    fn store_unavailable_creates_local_key_on_fresh_install_but_protects_existing_db() -> TestResult
    {
        // Fresh data directory with no history.db: missing OS keyring backend is safe to initialize.
        let fresh = TempDirGuard::new("fresh_no_store")?;
        let created = FileMasterKeyMigration::new(fresh.path()).resolve(|| {
            LegacyKeyLookup::StoreUnavailable("No default store has been set".to_owned())
        })?;
        assert_eq!(created.len(), MASTER_KEY_LEN);
        assert!(fresh.path().join(MASTER_KEY_FILE_NAME).exists());

        // Plaintext history.db (current format): no legacy encryption key is needed, so missing
        // OS keyring must not block generating a fresh local protected key file.
        let plaintext = TempDirGuard::new("plaintext_db_no_store")?;
        fs::write(plaintext.path().join("history.db"), b"SQLite format 3\0")?;
        let plain_key = FileMasterKeyMigration::new(plaintext.path()).resolve(|| {
            LegacyKeyLookup::StoreUnavailable("No default store has been set".to_owned())
        })?;
        assert_eq!(plain_key.len(), MASTER_KEY_LEN);
        assert!(plaintext.path().join(MASTER_KEY_FILE_NAME).exists());

        // Legacy encrypted history.db (non-plaintext header): refuse to overwrite key when OS
        // keyring backend is unavailable so user data cannot become unreadable.
        let existing = TempDirGuard::new("existing_encrypted_db_no_store")?;
        fs::write(existing.path().join("history.db"), vec![0x8F; 64])?;
        let err = FileMasterKeyMigration::new(existing.path()).resolve(|| {
            LegacyKeyLookup::StoreUnavailable("No default store has been set".to_owned())
        });
        assert!(matches!(err, Err(StorageError::Keyring(_))));
        assert!(!existing.path().join(MASTER_KEY_FILE_NAME).exists());
        Ok(())
    }

    #[test]
    fn local_file_only_secret_store_generates_and_reloads_without_os_keyring() -> TestResult {
        let dir = TempDirGuard::new("local_only")?;
        let store = OsSecretStore::local_file_only(dir.path());
        let first = store.get_or_create_master_key()?;
        assert_eq!(first.len(), MASTER_KEY_LEN);
        let second = store.get_or_create_master_key()?;
        assert_eq!(*first, *second);
        assert!(store.load_vault_trusted_dek()?.is_none());
        assert!(store.load_sync_credentials()?.is_none());
        store.save_sync_credentials("dav-secret-pw-99", b"e2ee-master-pass-2026")?;
        let raw_file = fs::read(dir.path().join(LOCAL_SYNC_CREDENTIALS_FILE))?;
        assert!(
            !raw_file
                .windows(b"dav-secret-pw-99".len())
                .any(|w| w == b"dav-secret-pw-99")
        );
        let Some((loaded_pw, loaded_e2ee)) = store.load_sync_credentials()? else {
            return Err("expected saved sync credentials".into());
        };
        assert_eq!(loaded_pw.as_str(), "dav-secret-pw-99");
        assert_eq!(loaded_e2ee.as_slice(), b"e2ee-master-pass-2026");
        store.clear_sync_credentials()?;
        assert!(store.load_sync_credentials()?.is_none());
        Ok(())
    }
}
