//! Offline verification of signed update manifests for an explicit installation.

use cbx_domain::{UpdateChannel, UpdateReleaseInfo, UpdaterError};

use crate::manifest::{
    SignedUpdateManifest, canonical_asset_signing_bytes, is_newer_semver, verify_ed25519_hex,
};

const DEFAULT_GITHUB_RELEASE_TAG_BASE_URL: &str =
    "https://github.com/GXSZone/ClipboardX/releases/tag";

/// The caller supplies the installed version, release platform and trusted public key.
pub struct ManifestVerifier<'a> {
    current_version: &'a str,
    platform_key: &'a str,
    public_key_hex: &'a str,
}

impl<'a> ManifestVerifier<'a> {
    pub fn new(current_version: &'a str, platform_key: &'a str, public_key_hex: &'a str) -> Self {
        Self {
            current_version,
            platform_key,
            public_key_hex,
        }
    }

    /// Require the signed version to match the discovered tag exactly, including build metadata.
    pub fn evaluate_for_tag(
        &self,
        tag: &str,
        json: &str,
        channel: UpdateChannel,
    ) -> Result<Option<UpdateReleaseInfo>, UpdaterError> {
        // A received document that cannot be parsed is not a transport outage.
        let manifest = serde_json::from_str(json).map_err(|_| UpdaterError::VerificationFailed)?;
        self.verify(manifest, channel, Some(tag))
    }

    /// Evaluates a fetched signed manifest JSON against current version, channel, and public key.
    pub fn evaluate_manifest_json(
        &self,
        manifest_json: &str,
        channel: UpdateChannel,
    ) -> Result<Option<UpdateReleaseInfo>, UpdaterError> {
        let manifest: SignedUpdateManifest = serde_json::from_str(manifest_json)
            .map_err(|err| UpdaterError::network(format!("invalid release manifest: {err}")))?;

        self.verify(manifest, channel, None)
    }

    fn verify(
        &self,
        manifest: SignedUpdateManifest,
        channel: UpdateChannel,
        discovered_tag: Option<&str>,
    ) -> Result<Option<UpdateReleaseInfo>, UpdaterError> {
        if !matches!(manifest.schema_version, 1 | 2) {
            return Err(UpdaterError::VerificationFailed);
        }

        if !crate::manifest::version_matches_update_channel(&manifest.version, manifest.channel) {
            return Err(UpdaterError::VerificationFailed);
        }

        let Some(manifest_sig) = manifest.manifest_signature_hex.as_deref() else {
            // Schema v1 manifests without a detached top-level signature leave version, notes,
            // published_at and asset URLs unauthenticated; reject them instead of trusting only
            // the per-asset signature.
            return Err(UpdaterError::VerificationFailed);
        };
        let manifest_msg = crate::manifest::canonical_manifest_signing_bytes(&manifest);
        verify_ed25519_hex(self.public_key_hex, &manifest_msg, manifest_sig)?;

        if discovered_tag
            .is_some_and(|tag| unprefixed_version(&manifest.version) != unprefixed_version(tag))
        {
            return Err(UpdaterError::VerificationFailed);
        }

        if channel == UpdateChannel::Stable && manifest.channel == UpdateChannel::Beta {
            return Ok(None);
        }

        if !is_newer_semver(self.current_version, &manifest.version) {
            return Ok(None);
        }

        let Some(asset) = manifest.assets.get(self.platform_key) else {
            return Ok(None);
        };

        if !asset
            .url
            .trim()
            .to_ascii_lowercase()
            .starts_with("https://")
        {
            return Err(UpdaterError::VerificationFailed);
        }

        let msg =
            canonical_asset_signing_bytes(&manifest.version, self.platform_key, &asset.sha256_hex);
        verify_ed25519_hex(self.public_key_hex, &msg, &asset.signature_hex)?;

        let release_url = format!(
            "{DEFAULT_GITHUB_RELEASE_TAG_BASE_URL}/v{}",
            manifest.version.trim_start_matches(['v', 'V'])
        );

        Ok(Some(UpdateReleaseInfo {
            version: manifest.version,
            published_at: manifest.published_at,
            release_url,
            notes: manifest.notes,
            download_url: asset.url.clone(),
            sha256_hex: asset.sha256_hex.clone(),
            signature_hex: asset.signature_hex.clone(),
        }))
    }
}

fn unprefixed_version(version: &str) -> &str {
    version.strip_prefix(['v', 'V']).unwrap_or(version)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ed25519_dalek::{Signer, SigningKey};

    use super::*;
    use crate::manifest::ManifestAsset;

    #[test]
    fn evaluates_and_verifies_signed_manifest_respecting_channel_and_https() {
        let signing_key = SigningKey::from_bytes(&[11u8; 32]);
        let pub_hex = hex::encode(signing_key.verifying_key().to_bytes());
        let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let sig_hex = hex::encode(
            signing_key
                .sign(&canonical_asset_signing_bytes(
                    "0.2.0",
                    "windows-x86_64",
                    sha,
                ))
                .to_bytes(),
        );

        let mut assets = BTreeMap::new();
        assets.insert(
            "windows-x86_64".to_owned(),
            ManifestAsset {
                url: "https://github.com/GXSZone/ClipboardX/releases/download/v0.2.0/clipboardx-windows-x86_64.zip".to_owned(),
                sha256_hex: sha.to_owned(),
                signature_hex: sig_hex.clone(),
                size_bytes: 4096,
            },
        );

        let mut manifest = SignedUpdateManifest {
            schema_version: 1,
            version: "0.2.0".to_owned(),
            channel: UpdateChannel::Beta,
            published_at: "2026-11-23T00:00:00Z".to_owned(),
            notes: "Beta fixes".to_owned(),
            assets,
            manifest_signature_hex: None,
        };
        let manifest_msg = crate::manifest::canonical_manifest_signing_bytes(&manifest);
        manifest.manifest_signature_hex =
            Some(hex::encode(signing_key.sign(&manifest_msg).to_bytes()));
        let json = serde_json::to_string(&manifest).unwrap_or_default();

        let client = ManifestVerifier::new("0.1.0", "windows-x86_64", &pub_hex);

        assert!(matches!(
            client.evaluate_manifest_json(&json, UpdateChannel::Stable),
            Ok(None)
        ));

        let found = client
            .evaluate_manifest_json(&json, UpdateChannel::Beta)
            .ok()
            .flatten();
        assert_eq!(found.as_ref().map(|r| r.version.as_str()), Some("0.2.0"));

        assert!(matches!(
            client.evaluate_for_tag("v0.3.0", &json, UpdateChannel::Beta),
            Err(UpdaterError::VerificationFailed)
        ));

        for tag in ["v0.2.0", "0.2.0"] {
            assert!(matches!(
                client.evaluate_for_tag(tag, &json, UpdateChannel::Beta),
                Ok(Some(_))
            ));
        }

        // Tampering with release notes or channel must fail manifest_signature_hex verification.
        let mut tampered_notes = manifest.clone();
        tampered_notes.notes = "Forged phishing link".to_owned();
        let tampered_notes_json = serde_json::to_string(&tampered_notes).unwrap_or_default();
        assert!(matches!(
            client.evaluate_manifest_json(&tampered_notes_json, UpdateChannel::Beta),
            Err(UpdaterError::VerificationFailed)
        ));

        // Non-HTTPS download asset URL must fail verification even with a valid signature.
        let mut insecure_assets = BTreeMap::new();
        insecure_assets.insert(
            "windows-x86_64".to_owned(),
            ManifestAsset {
                url: "http://evil.example/clipboardx-windows-x86_64.zip".to_owned(),
                sha256_hex: sha.to_owned(),
                signature_hex: sig_hex,
                size_bytes: 4096,
            },
        );
        let insecure_manifest = SignedUpdateManifest {
            assets: insecure_assets,
            ..manifest
        };
        let insecure_json = serde_json::to_string(&insecure_manifest).unwrap_or_default();
        assert!(matches!(
            client.evaluate_manifest_json(&insecure_json, UpdateChannel::Beta),
            Err(UpdaterError::VerificationFailed)
        ));
    }

    #[test]
    fn counterexample_signed_placeholder_notes_are_preserved_without_unsigned_override() {
        let signing_key = SigningKey::from_bytes(&[19u8; 32]);
        let pub_hex = hex::encode(signing_key.verifying_key().to_bytes());
        let sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let sig_hex = hex::encode(
            signing_key
                .sign(&canonical_asset_signing_bytes(
                    "0.8.18",
                    "windows-x86_64",
                    sha,
                ))
                .to_bytes(),
        );

        let mut assets = BTreeMap::new();
        assets.insert(
            "windows-x86_64".to_owned(),
            ManifestAsset {
                url: "https://github.com/GXSZone/ClipboardX/releases/download/v0.8.18/clipboardx-windows-x86_64.zip".to_owned(),
                sha256_hex: sha.to_owned(),
                signature_hex: sig_hex,
                size_bytes: 2048,
            },
        );

        // Even when signed notes are terse or look like a generic placeholder, the client must
        // strictly return the Ed25519-authenticated notes and never pull unsigned release body text.
        for signed_notes in [
            "",
            "ClipboardX v0.8.18 release",
            "ClipboardX 0.8.18 release",
            "### Signed highlights\n- Verified fix",
        ] {
            let mut manifest = SignedUpdateManifest {
                schema_version: 2,
                version: "0.8.18".to_owned(),
                channel: UpdateChannel::Stable,
                published_at: "2026-12-18T00:00:00Z".to_owned(),
                notes: signed_notes.to_owned(),
                assets: assets.clone(),
                manifest_signature_hex: None,
            };
            let manifest_msg = crate::manifest::canonical_manifest_signing_bytes(&manifest);
            manifest.manifest_signature_hex =
                Some(hex::encode(signing_key.sign(&manifest_msg).to_bytes()));
            let json = serde_json::to_string(&manifest).unwrap_or_default();

            let client = ManifestVerifier::new("0.8.17", "windows-x86_64", &pub_hex);
            let evaluated = client
                .evaluate_manifest_json(&json, UpdateChannel::Stable)
                .ok()
                .flatten();
            assert_eq!(
                evaluated.as_ref().map(|r| r.notes.as_str()),
                Some(signed_notes)
            );
        }
    }
}
