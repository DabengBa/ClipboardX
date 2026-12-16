//! Client-side zero-trust end-to-end encryption envelopes (`CBXSYNC1`):
//! - Session-reusable [`E2eeMasterKey`] derived once from user passphrase + 16-byte repository
//!   salt via `Argon2id` + `HKDF-SHA256` and zeroized automatically on drop
//! - Authenticated encryption with `XChaCha20-Poly1305` (24-byte random nonce) binding explicit
//!   contextual path `aad` bytes to defeat server-side file-swap and replay attacks

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use rand::Rng;
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::error::SyncError;

/// 8-byte wire format magic identifying ClipboardX E2EE sync envelopes.
pub const E2EE_ENVELOPE_MAGIC: &[u8; 8] = b"CBXSYNC1";

/// Required byte length of the per-repository KDF salt stored in `repo_meta.json`.
pub const E2EE_REPO_SALT_LEN: usize = 16;

const E2EE_KEY_LEN: usize = 32;
const E2EE_NONCE_LEN: usize = 24;
const E2EE_TAG_LEN: usize = 16;
/// Lower cryptographic floor kept at 4 bytes for backward-compatible opening of existing sync
/// repositories; the Settings UI enforces a stricter 6-character minimum for newly saved passphrases.
const MIN_PASSPHRASE_BYTES: usize = 4;
const HKDF_SYNC_AEAD_INFO: &[u8] = b"clipboardx.sync.e2ee.aead.v1";

/// Zeroizing 256-bit symmetric master key derived once per synchronization session so multi-batch
/// push/pull runs do not repeat expensive `Argon2id` hashing on every envelope.
#[derive(Clone)]
pub struct E2eeMasterKey {
    key: Zeroizing<[u8; E2EE_KEY_LEN]>,
}

impl E2eeMasterKey {
    /// Derives a 256-bit AEAD key from `passphrase` and `repo_salt` using `Argon2id` (`64 MiB`,
    /// `t = 3`, `p = 1`) followed by domain-separated `HKDF-SHA256` expansion.
    pub fn derive(
        passphrase: &[u8],
        repo_salt: &[u8; E2EE_REPO_SALT_LEN],
    ) -> Result<Self, SyncError> {
        Self::derive_with_cost(passphrase, repo_salt, 64 * 1024, 3)
    }

    fn derive_with_cost(
        passphrase: &[u8],
        repo_salt: &[u8; E2EE_REPO_SALT_LEN],
        m_cost_kib: u32,
        t_cost: u32,
    ) -> Result<Self, SyncError> {
        if passphrase.len() < MIN_PASSPHRASE_BYTES {
            return Err(SyncError::InvalidPassphrase(format!(
                "sync E2EE passphrase must be at least {MIN_PASSPHRASE_BYTES} bytes"
            )));
        }

        let params = Params::new(m_cost_kib, t_cost, 1, Some(E2EE_KEY_LEN))
            .map_err(|err| SyncError::Crypto(format!("invalid Argon2id parameters: {err}")))?;
        let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);

        let mut ikm = Zeroizing::new([0u8; E2EE_KEY_LEN]);
        argon2
            .hash_password_into(passphrase, repo_salt, &mut *ikm)
            .map_err(|err| SyncError::Crypto(format!("Argon2id derivation failed: {err}")))?;

        let hk = Hkdf::<Sha256>::new(Some(repo_salt), &*ikm);
        let mut aead_key = Zeroizing::new([0u8; E2EE_KEY_LEN]);
        hk.expand(HKDF_SYNC_AEAD_INFO, &mut *aead_key)
            .map_err(|err| SyncError::Crypto(format!("HKDF-SHA256 expand failed: {err}")))?;

        Ok(Self { key: aead_key })
    }

    pub(crate) fn as_bytes(&self) -> &[u8; E2EE_KEY_LEN] {
        &self.key
    }
}

/// Generates a fresh 128-bit cryptographically random repository salt.
pub fn generate_repo_salt() -> [u8; E2EE_REPO_SALT_LEN] {
    let mut salt = [0u8; E2EE_REPO_SALT_LEN];
    rand::rng().fill_bytes(&mut salt);
    salt
}

/// Seals `plaintext` into a `CBXSYNC1 || 24B-Nonce || XChaCha20-Poly1305(plaintext, aad)` envelope.
///
/// Binding the logical storage path in `aad` (e.g. `b"batch:nodeA:12"` or `b"blob:<sha256>"`)
/// prevents a malicious or compromised WebDAV server from renaming or swapping encrypted files.
pub fn seal_e2ee_payload(
    key: &E2eeMasterKey,
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, SyncError> {
    let mut nonce_bytes = [0u8; E2EE_NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce_bytes);

    let cipher = XChaCha20Poly1305::new(key.as_bytes().into());
    let nonce = XNonce::from(nonce_bytes);
    let encrypted = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|err| SyncError::Crypto(format!("XChaCha20-Poly1305 seal failed: {err}")))?;

    let mut framed =
        Vec::with_capacity(E2EE_ENVELOPE_MAGIC.len() + E2EE_NONCE_LEN + encrypted.len());
    framed.extend_from_slice(E2EE_ENVELOPE_MAGIC);
    framed.extend_from_slice(&nonce_bytes);
    framed.extend_from_slice(&encrypted);
    Ok(framed)
}

/// Authenticates and decrypts a `CBXSYNC1` envelope against `key` and expected context `aad`.
pub fn open_e2ee_payload(
    key: &E2eeMasterKey,
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, SyncError> {
    let header_len = E2EE_ENVELOPE_MAGIC.len() + E2EE_NONCE_LEN;
    if ciphertext.len() < header_len + E2EE_TAG_LEN {
        return Err(SyncError::AuthenticationFailed(
            "E2EE envelope truncated below minimum header + tag length".to_owned(),
        ));
    }
    if &ciphertext[..E2EE_ENVELOPE_MAGIC.len()] != E2EE_ENVELOPE_MAGIC {
        return Err(SyncError::AuthenticationFailed(
            "E2EE envelope header magic mismatch".to_owned(),
        ));
    }

    let mut nonce_bytes = [0u8; E2EE_NONCE_LEN];
    nonce_bytes.copy_from_slice(&ciphertext[E2EE_ENVELOPE_MAGIC.len()..header_len]);
    let body = &ciphertext[header_len..];

    let cipher = XChaCha20Poly1305::new(key.as_bytes().into());
    cipher
        .decrypt(
            &XNonce::from(nonce_bytes),
            Payload { msg: body, aad },
        )
        .map_err(|_| {
            SyncError::AuthenticationFailed(
                "AEAD authentication tag mismatch (wrong passphrase, corrupted payload, or mismatched AAD)"
                    .to_owned(),
            )
        })
}

#[cfg(test)]
mod tests {
    use proptest::collection::vec as prop_vec;
    use proptest::prelude::any;
    use proptest::test_runner::{Config, TestCaseError, TestRunner};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn counterexample_aad_path_swap_wrong_passphrase_and_short_passphrase_are_rejected()
    -> TestResult {
        assert!(E2eeMasterKey::derive(b"abc", &[0x11; 16]).is_err());

        let salt_a = [0x42u8; 16];
        let salt_b = [0x99u8; 16];
        let key_good = E2eeMasterKey::derive_with_cost(b"correct-horse-battery", &salt_a, 1024, 1)?;
        let key_wrong_pass =
            E2eeMasterKey::derive_with_cost(b"wrong-horse-battery!!", &salt_a, 1024, 1)?;
        let key_wrong_salt =
            E2eeMasterKey::derive_with_cost(b"correct-horse-battery", &salt_b, 1024, 1)?;

        let secret_clip = b"super-confidential-clipboard-token-sk_live_987654321";
        let sealed = seal_e2ee_payload(&key_good, b"batch:node01:1", secret_clip)?;

        // Ciphertext must never expose plaintext substrings.
        assert!(!sealed.windows(secret_clip.len()).any(|w| w == secret_clip));

        // Authentic key + exact AAD decrypts cleanly.
        let opened = open_e2ee_payload(&key_good, b"batch:node01:1", &sealed)?;
        assert_eq!(opened, secret_clip);

        // Counterexample 1: Server renames/swaps `node01:1` envelope onto `node01:2`.
        assert!(matches!(
            open_e2ee_payload(&key_good, b"batch:node01:2", &sealed),
            Err(SyncError::AuthenticationFailed(_))
        ));

        // Counterexample 2: Wrong passphrase or wrong repository salt must fail authentication.
        assert!(matches!(
            open_e2ee_payload(&key_wrong_pass, b"batch:node01:1", &sealed),
            Err(SyncError::AuthenticationFailed(_))
        ));
        assert!(matches!(
            open_e2ee_payload(&key_wrong_salt, b"batch:node01:1", &sealed),
            Err(SyncError::AuthenticationFailed(_))
        ));

        Ok(())
    }

    #[test]
    fn proptest_e2ee_roundtrip_zero_plaintext_leak_and_single_bit_tamper_rejection() -> TestResult {
        let salt = [0x5Au8; 16];
        let key = E2eeMasterKey::derive_with_cost(b"proptest-session-master-key", &salt, 1024, 1)?;

        let mut config = Config::with_cases(96);
        config.failure_persistence = None;
        let mut runner = TestRunner::new(config);

        let strategy = (
            prop_vec(any::<u8>(), 0..=4096),
            prop_vec(any::<u8>(), 1..=128),
            any::<usize>(),
            0u8..8u8,
        );

        runner
            .run(&strategy, |(plaintext, aad, idx_seed, bit_pos)| {
                let sealed = seal_e2ee_payload(&key, &aad, &plaintext)
                    .map_err(|err| TestCaseError::fail(format!("seal failed: {err}")))?;

                if plaintext.len() >= 16
                    && plaintext.iter().any(|&b| b != plaintext[0])
                    && sealed
                        .windows(plaintext.len())
                        .any(|w| w == plaintext.as_slice())
                {
                    return Err(TestCaseError::fail("ciphertext leaked plaintext substring"));
                }

                let opened = open_e2ee_payload(&key, &aad, &sealed)
                    .map_err(|err| TestCaseError::fail(format!("open failed: {err}")))?;
                if opened != plaintext {
                    return Err(TestCaseError::fail("decrypted plaintext mismatch"));
                }

                // Flipping any single bit anywhere in `[magic || nonce || ciphertext || tag]` must fail.
                let flip_idx = idx_seed % sealed.len();
                let mut tampered = sealed;
                tampered[flip_idx] ^= 1u8 << bit_pos;
                if open_e2ee_payload(&key, &aad, &tampered).is_ok() {
                    return Err(TestCaseError::fail(
                        "1-bit tampered E2EE envelope unexpectedly authenticated",
                    ));
                }

                Ok(())
            })
            .map_err(|err| std::io::Error::other(err.to_string()))?;

        Ok(())
    }
}
