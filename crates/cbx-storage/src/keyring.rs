//! Policy-driven secret storage backed by native OS credential stores or `0o600` local key files.

use std::fs;
use std::path::{Path, PathBuf};

use cbx_domain::{SecretStore, SecretStorePolicy, StorageError};
use chacha20poly1305::XChaCha20Poly1305;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use hkdf::Hkdf;
use keyring::Entry;
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

const KEYRING_SERVICE: &str = "io.clipboardx.app";
const MASTER_KEY_ACCOUNT: &str = "master_key_v1";
const VAULT_DEK_ACCOUNT: &str = "vault_trusted_dek_v1";
const SYNC_CREDENTIALS_ACCOUNT: &str = "webdav_e2ee_sync_v1";
const LOCAL_SYNC_CREDENTIALS_FILE: &str = ".sync_credentials.enc";
const SYNC_CREDENTIALS_AAD: &[u8] = b"clipboardx.sync.credentials.v1";
const SYNC_CREDENTIALS_HKDF_SALT: &[u8] = b"clipboardx.hkdf.salt.v1";
const SYNC_CREDENTIALS_HKDF_INFO: &[u8] = b"clipboardx.blob.key.v1";
const MASTER_KEY_LEN: usize = 32;

fn derive_local_sync_credentials_key(
    master_key: &[u8],
) -> Result<Zeroizing<[u8; 32]>, StorageError> {
    let hk = Hkdf::<Sha256>::new(Some(SYNC_CREDENTIALS_HKDF_SALT), master_key);
    let mut subkey = Zeroizing::new([0u8; 32]);
    hk.expand(SYNC_CREDENTIALS_HKDF_INFO, subkey.as_mut())
        .map_err(|err| {
            StorageError::crypto(format!("HKDF sync credentials key expand failed: {err}"))
        })?;
    Ok(subkey)
}

/// Zeroizing `(webdav_password, e2ee_passphrase)` credential pair loaded from [`OsSecretStore`].
pub type StoredSyncCredentialPair = (Zeroizing<String>, Zeroizing<Vec<u8>>);

/// Derived E2EE AEAD master key cached alongside [`StoredSyncCredentials`] inside the sealed
/// OS keyring / encrypted local credential store so short-lived headless `--sync-webdav-once`
/// runs skip repeated 64 MiB Argon2id derivations.
#[derive(Clone, PartialEq, Eq)]
pub struct CachedDerivedSyncKey {
    pub passphrase_sha256_hex: String,
    pub repo_salt_hex: String,
    pub aead_key: Zeroizing<[u8; 32]>,
}

/// Full sync credential record loaded from [`OsSecretStore`] with optional pre-derived AEAD key.
pub type StoredSyncCredentialsWithCache = (
    Zeroizing<String>,
    Zeroizing<Vec<u8>>,
    Option<CachedDerivedSyncKey>,
);

#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
struct StoredSyncCredentials {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_scope: Option<String>,
    webdav_password: String,
    e2ee_passphrase_hex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cached_passphrase_sha256_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cached_repo_salt_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cached_aead_key_hex: Option<String>,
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
        remote_scope: &str,
        webdav_password: &str,
        e2ee_passphrase: &[u8],
    ) -> Result<(), StorageError> {
        self.load_sync_credentials()?;
        let record = StoredSyncCredentials {
            remote_scope: Some(remote_scope.to_owned()),
            webdav_password: webdav_password.to_owned(),
            e2ee_passphrase_hex: hex::encode(e2ee_passphrase),
            cached_passphrase_sha256_hex: None,
            cached_repo_salt_hex: None,
            cached_aead_key_hex: None,
        };
        self.write_sync_credentials_record(&record)
    }

    fn write_sync_credentials_record(
        &self,
        record: &StoredSyncCredentials,
    ) -> Result<(), StorageError> {
        let serialized = Zeroizing::new(
            serde_json::to_vec(record)
                .map_err(|err| StorageError::crypto(format!("encode sync credentials: {err}")))?,
        );
        match self.policy {
            SecretStorePolicy::OsKeyring => {
                let entry = Self::entry(SYNC_CREDENTIALS_ACCOUNT)?;
                entry.set_secret(&serialized).map_err(|err| {
                    StorageError::keyring(format!("save sync credentials failed: {err}"))
                })
            }
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration => {
                let data_dir = self.data_dir.as_deref().ok_or_else(|| {
                    StorageError::keyring(
                        "local protected key policy requires a configured data_dir".to_owned(),
                    )
                })?;
                let master_key = self.get_or_create_master_key()?;
                let sync_key = derive_local_sync_credentials_key(&master_key)?;
                let cipher = XChaCha20Poly1305::new((&*sync_key).into());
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
                        StorageError::crypto("encrypt local sync credentials failed".to_owned())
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

    fn read_sync_credentials_record(&self) -> Result<Option<StoredSyncCredentials>, StorageError> {
        let raw_json: Zeroizing<Vec<u8>> = match self.policy {
            SecretStorePolicy::OsKeyring => {
                let entry = Self::entry(SYNC_CREDENTIALS_ACCOUNT)?;
                match entry.get_secret() {
                    Ok(bytes) if !bytes.is_empty() => Zeroizing::new(bytes),
                    Err(keyring::Error::NoEntry) => return Ok(None),
                    Ok(_) => {
                        return Err(StorageError::keyring(
                            "empty sync credential record".to_owned(),
                        ));
                    }
                    Err(err) => {
                        return Err(StorageError::keyring(format!(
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
                let sealed = match fs::read(&path) {
                    Ok(sealed) => sealed,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => {
                        return Err(StorageError::keyring(format!(
                            "read sealed sync credentials: {error}"
                        )));
                    }
                };
                if sealed.len() <= 24 {
                    return Err(StorageError::crypto(
                        "truncated sync credential record".to_owned(),
                    ));
                }
                let (nonce_slice, ct) = sealed.split_at(24);
                let Ok(nonce_arr) = <[u8; 24]>::try_from(nonce_slice) else {
                    return Ok(None);
                };
                let master_key = self.get_or_create_master_key()?;
                let sync_key = derive_local_sync_credentials_key(&master_key)?;
                let cipher = XChaCha20Poly1305::new((&*sync_key).into());
                let pt = cipher
                    .decrypt(
                        (&nonce_arr).into(),
                        Payload {
                            msg: ct,
                            aad: SYNC_CREDENTIALS_AAD,
                        },
                    )
                    .map_err(|_| {
                        StorageError::crypto("decrypt local sync credentials failed".to_owned())
                    })?;
                Zeroizing::new(pt)
            }
        };

        let parsed: StoredSyncCredentials = serde_json::from_slice(&raw_json)
            .map_err(|err| StorageError::crypto(format!("parse sync credentials: {err}")))?;
        Ok(Some(parsed))
    }

    /// Loads previously saved `(webdav_password, e2ee_passphrase)` from the active secret store.
    pub fn load_sync_credentials(&self) -> Result<Option<StoredSyncCredentialPair>, StorageError> {
        Ok(self
            .load_sync_credentials_with_cache()?
            .map(|(pw, pass, _)| (pw, pass)))
    }

    /// Loads previously saved credentials together with any cached Argon2id-derived AEAD key.
    pub fn load_sync_credentials_with_cache(
        &self,
    ) -> Result<Option<StoredSyncCredentialsWithCache>, StorageError> {
        self.decode_sync_credentials(self.read_sync_credentials_record()?)
    }

    /// Returns saved credentials only for their explicitly authorized remote identity.
    pub fn load_sync_credentials_for_remote(
        &self,
        scope: &str,
    ) -> Result<Option<StoredSyncCredentialsWithCache>, StorageError> {
        let record = self.read_sync_credentials_record()?;
        self.decode_sync_credentials(
            record.filter(|entry| entry.remote_scope.as_deref() == Some(scope)),
        )
    }

    fn decode_sync_credentials(
        &self,
        record: Option<StoredSyncCredentials>,
    ) -> Result<Option<StoredSyncCredentialsWithCache>, StorageError> {
        let Some(mut parsed) = record else {
            return Ok(None);
        };
        let e2ee_bytes = hex::decode(&parsed.e2ee_passphrase_hex)
            .map_err(|err| StorageError::crypto(format!("decode sync passphrase hex: {err}")))?;
        let webdav_pw = std::mem::take(&mut parsed.webdav_password);
        let cached_key = match (
            parsed.cached_passphrase_sha256_hex.take(),
            parsed.cached_repo_salt_hex.take(),
            parsed.cached_aead_key_hex.take(),
        ) {
            (Some(pass_fp), Some(salt_hex), Some(key_hex)) => {
                let raw_key = Zeroizing::new(hex::decode(key_hex.trim()).unwrap_or_default());
                if raw_key.len() == 32 && !pass_fp.is_empty() && !salt_hex.is_empty() {
                    let mut arr = Zeroizing::new([0u8; 32]);
                    arr.copy_from_slice(&raw_key);
                    Some(CachedDerivedSyncKey {
                        passphrase_sha256_hex: pass_fp,
                        repo_salt_hex: salt_hex,
                        aead_key: arr,
                    })
                } else {
                    None
                }
            }
            _ => None,
        };
        Ok(Some((
            Zeroizing::new(webdav_pw),
            Zeroizing::new(e2ee_bytes),
            cached_key,
        )))
    }

    /// Persists or clears the cached Argon2id-derived AEAD key inside the existing sealed
    /// sync credentials entry without altering the stored WebDAV password or E2EE passphrase.
    pub fn update_cached_sync_derived_key(
        &self,
        cached: Option<&CachedDerivedSyncKey>,
    ) -> Result<(), StorageError> {
        let Some(mut record) = self.read_sync_credentials_record()? else {
            return Ok(());
        };
        match cached {
            Some(c) => {
                let next_key_hex = Zeroizing::new(hex::encode(*c.aead_key));
                if record.cached_passphrase_sha256_hex.as_deref() == Some(&c.passphrase_sha256_hex)
                    && record.cached_repo_salt_hex.as_deref() == Some(&c.repo_salt_hex)
                    && record.cached_aead_key_hex.as_deref() == Some(next_key_hex.as_str())
                {
                    return Ok(());
                }
                record.cached_passphrase_sha256_hex = Some(c.passphrase_sha256_hex.clone());
                record.cached_repo_salt_hex = Some(c.repo_salt_hex.clone());
                record.cached_aead_key_hex = Some(next_key_hex.as_str().to_owned());
            }
            None => {
                if record.cached_passphrase_sha256_hex.is_none()
                    && record.cached_repo_salt_hex.is_none()
                    && record.cached_aead_key_hex.is_none()
                {
                    return Ok(());
                }
                record.cached_passphrase_sha256_hex = None;
                record.cached_repo_salt_hex = None;
                record.cached_aead_key_hex = None;
            }
        }
        self.write_sync_credentials_record(&record)
    }

    /// Removes stored WebDAV and E2EE sync credentials from the active secret store.
    pub fn clear_sync_credentials(&self) -> Result<(), StorageError> {
        match self.policy {
            SecretStorePolicy::OsKeyring => {
                let entry = Self::entry(SYNC_CREDENTIALS_ACCOUNT)?;
                match entry.delete_credential() {
                    Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                    Err(err) => Err(StorageError::keyring(format!(
                        "clear sync credentials failed: {err}"
                    ))),
                }
            }
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration => {
                if let Some(data_dir) = self.data_dir.as_deref() {
                    let path = data_dir.join(LOCAL_SYNC_CREDENTIALS_FILE);
                    match fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => {
                            return Err(StorageError::keyring(format!(
                                "clear local sync credentials failed: {err}"
                            )));
                        }
                    }
                }
                Ok(())
            }
        }
    }

    /// Reads an already-existing legacy `v0.7.x` master key for one-time `history.db` decryption
    /// migration without ever generating or persisting a random replacement key when absent.
    fn entry(account: &str) -> Result<Entry, StorageError> {
        Entry::new(KEYRING_SERVICE, account)
            .map_err(|err| StorageError::keyring(format!("create keyring entry failed: {err}")))
    }

    fn get_or_create_os_keyring_master_key() -> Result<Zeroizing<Vec<u8>>, StorageError> {
        let entry = Self::entry(MASTER_KEY_ACCOUNT)?;
        match entry.get_secret() {
            Ok(secret) if !secret.is_empty() => decode_master_key_bytes(Zeroizing::new(secret))
                .ok_or_else(|| {
                    StorageError::keyring("stored master key has unexpected length".to_owned())
                }),
            Ok(_) | Err(keyring::Error::NoEntry) => {
                let key = generate_random_master_key();
                entry.set_secret(&key).map_err(|err| {
                    StorageError::keyring(format!("persist master key failed: {err}"))
                })?;
                Ok(key)
            }
            Err(err) => Err(StorageError::keyring(format!(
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
                    StorageError::keyring(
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
                    StorageError::keyring(format!("save trusted vault DEK failed: {err}"))
                })
            }
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration => {
                Err(StorageError::keyring(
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
    ///   and surfaces credential-store access errors as `Err(StorageError::keyring(_))` so callers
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
                    Err(err) => Err(StorageError::keyring(format!(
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
    StorageError::keyring(format!(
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

    use cbx_domain::StorageError;
    use zeroize::Zeroizing;

    use super::{decode_master_key_bytes, generate_random_master_key};

    pub(super) const MASTER_KEY_FILE_NAME: &str = ".master.key";

    #[derive(Debug)]
    pub(super) enum LegacyKeyLookup {
        Found(Zeroizing<Vec<u8>>),
        NotFound,
        StoreUnavailable(String),
        Error(String),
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
                        return Err(StorageError::keyring(
                            "legacy OS keyring master key has unexpected length or encoding"
                                .to_owned(),
                        ));
                    }
                },
                LegacyKeyLookup::NotFound => generate_random_master_key(),
                LegacyKeyLookup::StoreUnavailable(reason) => {
                    tracing::info!(
                        reason = %reason,
                        "no OS keyring backend configured; generating local protected master key"
                    );
                    generate_random_master_key()
                }
                LegacyKeyLookup::Error(err) => {
                    return Err(StorageError::keyring(format!(
                        "read legacy OS keyring master key failed ({err}). \
                         Please allow one-time credential store access for ClipboardX so your \
                         existing encryption key can be automatically migrated to the local \
                         protected key file ({MASTER_KEY_FILE_NAME}) without data loss."
                    )));
                }
            };

            // Create-if-absent: two processes (UI + headless sync) starting on a fresh data
            // directory may both generate a candidate key. The first committer wins; the loser
            // re-reads the winner's key instead of overwriting it (which would orphan every
            // credential encrypted with the winner).
            write_master_key_file_if_absent(&key_path, &key)
        }
    }

    /// Atomically creates the local master key file only if it does not yet exist and returns the
    /// key that actually won the race (either `key` or the concurrently written existing file).
    pub(super) fn write_master_key_file_if_absent(
        target_path: &Path,
        key: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, StorageError> {
        let parent = target_path.parent().ok_or_else(|| {
            StorageError::keyring("local master key path has no parent directory".to_owned())
        })?;
        fs::create_dir_all(parent).map_err(|err| {
            StorageError::keyring(format!("create master key directory failed: {err}"))
        })?;

        let tmp_path = stage_master_key_temp_file(parent, key)?;
        let linked = fs::hard_link(&tmp_path, target_path);
        crate::fault_log::remove_file(&tmp_path, "master key temp cleanup");
        match linked {
            Ok(()) => Ok(Zeroizing::new(key.to_vec())),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                read_master_key_file(target_path)?.ok_or_else(|| {
                    StorageError::keyring(
                        "local master key file vanished during concurrent creation".to_owned(),
                    )
                })
            }
            Err(_) => {
                // Filesystem without hard-link support: fall back to an exclusive create.
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                match options.open(target_path) {
                    Ok(mut file) => {
                        let write_res = (|| -> std::io::Result<()> {
                            file.write_all(key)?;
                            file.sync_all()
                        })();
                        drop(file);
                        if let Err(err) = write_res {
                            crate::fault_log::remove_file(
                                target_path,
                                "master key rollback cleanup",
                            );
                            return Err(StorageError::keyring(format!(
                                "write local master key file failed: {err}"
                            )));
                        }
                        enforce_owner_only_permissions(target_path)?;
                        Ok(Zeroizing::new(key.to_vec()))
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                        read_master_key_file(target_path)?.ok_or_else(|| {
                            StorageError::keyring(
                                "local master key file vanished during concurrent creation"
                                    .to_owned(),
                            )
                        })
                    }
                    Err(err) => Err(StorageError::keyring(format!(
                        "create local master key file failed: {err}"
                    ))),
                }
            }
        }
    }

    /// Writes `key` into a fresh sibling temp file with owner-only permissions and returns its path.
    fn stage_master_key_temp_file(parent: &Path, key: &[u8]) -> Result<PathBuf, StorageError> {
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
            StorageError::keyring(format!("create temporary master key file failed: {err}"))
        })?;
        let write_res = (|| -> std::io::Result<()> {
            file.write_all(key)?;
            file.sync_all()
        })();
        drop(file);
        if let Err(err) = write_res {
            crate::fault_log::remove_file(&tmp_path, "master key temp cleanup");
            return Err(StorageError::keyring(format!(
                "write temporary master key file failed: {err}"
            )));
        }
        if let Err(err) = enforce_owner_only_permissions(&tmp_path) {
            crate::fault_log::remove_file(&tmp_path, "master key temp cleanup");
            return Err(err);
        }
        Ok(tmp_path)
    }

    fn read_master_key_file(path: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError> {
        let bytes = match fs::read(path) {
            Ok(bytes) => Zeroizing::new(bytes),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(StorageError::keyring(format!(
                    "read local master key file failed: {err}"
                )));
            }
        };

        let key = decode_master_key_bytes(bytes).ok_or_else(|| {
            StorageError::keyring(format!(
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
            StorageError::keyring("local master key path has no parent directory".to_owned())
        })?;
        fs::create_dir_all(parent).map_err(|err| {
            StorageError::keyring(format!("create master key directory failed: {err}"))
        })?;

        let tmp_path = stage_master_key_temp_file(parent, key)?;
        if let Err(err) = fs::rename(&tmp_path, target_path) {
            crate::fault_log::remove_file(&tmp_path, "master key commit cleanup");
            return Err(StorageError::keyring(format!(
                "commit local master key file failed: {err}"
            )));
        }
        Ok(())
    }

    #[cfg(unix)]
    fn enforce_owner_only_permissions(path: &Path) -> Result<(), StorageError> {
        use std::os::unix::fs::PermissionsExt;

        let metadata = fs::metadata(path).map_err(|err| {
            StorageError::keyring(format!("inspect master key file permissions failed: {err}"))
        })?;
        let mode = metadata.permissions().mode() & 0o777;
        if mode != 0o600 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|err| {
                StorageError::keyring(format!("tighten master key file permissions failed: {err}"))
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

    use super::file_migration::{
        FileMasterKeyMigration, LegacyKeyLookup, MASTER_KEY_FILE_NAME,
        write_master_key_file_if_absent,
    };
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
        if let Err(StorageError::Keyring(detail)) = result {
            let msg = detail.message();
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
    fn store_unavailable_creates_local_key_cleanly() -> TestResult {
        // Fresh data directory or existing plaintext history.db: missing OS keyring backend falls
        // back directly to a local 0o600 protected key file for sync credentials.
        let fresh = TempDirGuard::new("fresh_no_store")?;
        let created = FileMasterKeyMigration::new(fresh.path()).resolve(|| {
            LegacyKeyLookup::StoreUnavailable("No default store has been set".to_owned())
        })?;
        assert_eq!(created.len(), MASTER_KEY_LEN);
        assert!(fresh.path().join(MASTER_KEY_FILE_NAME).exists());

        let plaintext = TempDirGuard::new("plaintext_db_no_store")?;
        fs::write(plaintext.path().join("history.db"), b"SQLite format 3\0")?;
        let plain_key = FileMasterKeyMigration::new(plaintext.path()).resolve(|| {
            LegacyKeyLookup::StoreUnavailable("No default store has been set".to_owned())
        })?;
        assert_eq!(plain_key.len(), MASTER_KEY_LEN);
        assert!(plaintext.path().join(MASTER_KEY_FILE_NAME).exists());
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
        store.save_sync_credentials(
            "remote-fixture",
            "dav-secret-pw-99",
            b"e2ee-master-pass-2026",
        )?;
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
    #[test]
    fn credential_binding_and_corrupt_record_fail_closed() -> TestResult {
        let dir = TempDirGuard::new("credential-scope")?;
        let secret_store = OsSecretStore::local_file_only(dir.path());
        secret_store.save_sync_credentials("account-a", "fixture-a", b"fixture-a-encryption")?;
        assert!(
            secret_store
                .load_sync_credentials_for_remote("account-a")?
                .is_some()
        );
        assert!(
            secret_store
                .load_sync_credentials_for_remote("account-b")?
                .is_none()
        );

        let path = dir.path().join(LOCAL_SYNC_CREDENTIALS_FILE);
        fs::write(&path, b"truncated sealed fixture")?;
        assert!(
            secret_store
                .load_sync_credentials_for_remote("account-a")
                .is_err()
        );
        assert!(
            secret_store
                .save_sync_credentials("account-b", "fixture-b", b"fixture-b-encryption")
                .is_err()
        );
        assert_eq!(fs::read(path)?, b"truncated sealed fixture");
        Ok(())
    }

    #[test]
    fn counterexample_concurrent_first_master_key_creation_keeps_first_writer() -> TestResult {
        let dir = TempDirGuard::new("master_key_race")?;
        let key_path = dir.path().join(MASTER_KEY_FILE_NAME);
        let first_key = vec![0x11u8; 32];
        let second_key = vec![0x22u8; 32];

        // First committer creates the file and receives its own key.
        let winner = write_master_key_file_if_absent(&key_path, &first_key)?;
        assert_eq!(*winner, first_key);

        // Second process that generated a different candidate must NOT overwrite the winner; it
        // re-reads the existing key so both processes share one master key.
        let loser = write_master_key_file_if_absent(&key_path, &second_key)?;
        assert_eq!(*loser, first_key);
        assert_eq!(fs::read(&key_path)?, first_key);
        Ok(())
    }
}
