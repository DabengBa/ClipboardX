#![forbid(unsafe_code)]

//! Offline release manifest signing tool generating `clipboardx-manifest.json`.

use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use cbx_domain::UpdateChannel;
use cbx_updater::{
    DEFAULT_RELEASE_PUBLIC_KEY_HEX, ManifestAsset, RELEASE_MANIFEST_ASSET_NAME,
    SignedUpdateManifest, canonical_asset_signing_bytes, canonical_manifest_signing_bytes,
    verify_ed25519_hex,
};
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};

const PLATFORM_ASSETS: &[(&str, &str)] = &[
    ("windows-x86_64", "clipboardx-windows-x86_64-portable.zip"),
    ("macos-aarch64", "clipboardx-macos-aarch64.zip"),
    ("macos-x86_64", "clipboardx-macos-x86_64.zip"),
    ("linux-x86_64", "clipboardx-linux-x86_64.AppImage"),
    ("linux-x86_64-tarball", "clipboardx-linux-x86_64.tar.gz"),
    ("linux-aarch64", "clipboardx-linux-aarch64.AppImage"),
    ("linux-aarch64-tarball", "clipboardx-linux-aarch64.tar.gz"),
];

fn sha256_file_hex(path: &Path) -> Result<(String, u64), Box<dyn Error>> {
    let mut file = File::open(path)?;
    let size_bytes = file.metadata()?.len();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok((hex::encode(hasher.finalize()), size_bytes))
}

type Inventory = BTreeMap<&'static str, (&'static str, String, u64)>;

const INSTALLERS: &[&str] = &[
    "clipboardx-windows-x86_64-setup.exe",
    "clipboardx-macos-aarch64.dmg",
    "clipboardx-macos-x86_64.dmg",
];

const WINDOWS_ARM: (&str, &str) = ("windows-aarch64", "clipboardx-windows-aarch64-portable.zip");

fn release_inventory(artifacts_dir: &Path) -> Result<Inventory, Box<dyn Error>> {
    let mut files = std::collections::BTreeSet::new();
    for entry in fs::read_dir(artifacts_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            return Err(format!("not a regular release file: {:?}", entry.file_name()).into());
        }
        files.insert(
            entry
                .file_name()
                .into_string()
                .map_err(|_| "invalid filename")?,
        );
    }
    files.remove("SHA256SUMS.txt");
    let mut sums = BTreeMap::new();
    for line in fs::read_to_string(artifacts_dir.join("SHA256SUMS.txt"))?.lines() {
        let (digest, name) = line.split_once("  ").ok_or("malformed checksum line")?;
        if sums.insert(name.to_owned(), digest.to_owned()).is_some() {
            return Err(format!("duplicate checksum: {name}").into());
        }
    }
    let mut inventory = BTreeMap::new();
    let optional = files.contains(WINDOWS_ARM.1).then_some(WINDOWS_ARM);
    let updates = PLATFORM_ASSETS
        .iter()
        .copied()
        .chain(optional)
        .map(|(key, file)| (Some(key), file));
    let installers = INSTALLERS.iter().map(|&file| (None, file));
    for (key, name) in updates.chain(installers) {
        if !files.remove(name) {
            return Err(format!("missing release file: {name}").into());
        }
        let (digest, size) = sha256_file_hex(&artifacts_dir.join(name))?;
        if size == 0 || sums.remove(name).as_ref() != Some(&digest) {
            return Err(format!("empty or mismatched release file: {name}").into());
        }
        if let Some(key) = key {
            inventory.insert(key, (name, digest, size));
        }
    }
    if !files.is_empty() || !sums.is_empty() {
        return Err("unexpected release files or checksums".into());
    }
    Ok(inventory)
}

struct ReleaseVersion<'a> {
    tag: &'a str,
    version: &'a str,
    channel: UpdateChannel,
}

impl<'a> ReleaseVersion<'a> {
    fn for_package(tag: &'a str, package: &str) -> Result<Self, Box<dyn Error>> {
        let version = tag
            .strip_prefix('v')
            .ok_or("expected a v-prefixed release tag")?;
        if version != package {
            return Err(format!("release tag does not match package version {package}").into());
        }
        let channel = if version.contains('-') {
            UpdateChannel::Beta
        } else {
            UpdateChannel::Stable
        };
        if version.starts_with(['v', 'V'])
            || !cbx_updater::version_matches_update_channel(version, channel)
        {
            return Err("release version is not accepted by the updater".into());
        }
        Ok(Self {
            tag,
            version,
            channel,
        })
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 5 {
        return Err(
            "usage: sign_manifest <tag> <owner/repo> <artifacts_dir> <published_at> [notes]".into(),
        );
    }

    let release = ReleaseVersion::for_package(&args[1], env!("CARGO_PKG_VERSION"))?;
    let repo = args[2].trim();
    let artifacts_dir = Path::new(&args[3]);
    let published_at = args[4].trim().to_owned();
    let notes = args
        .get(5)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("ClipboardX {}", release.tag));

    let inventory = release_inventory(artifacts_dir)?;
    let key_hex = env::var("CLIPBOARDX_RELEASE_SIGNING_KEY")?;
    let seed_bytes = hex::decode(key_hex.trim())?;
    let seed_array: [u8; 32] = seed_bytes
        .try_into()
        .map_err(|_| "CLIPBOARDX_RELEASE_SIGNING_KEY must be 64 hex chars (32 bytes)")?;
    let signing_key = SigningKey::from_bytes(&seed_array);

    let derived_pub = hex::encode(signing_key.verifying_key().to_bytes());
    if !derived_pub.eq_ignore_ascii_case(DEFAULT_RELEASE_PUBLIC_KEY_HEX) {
        return Err(format!(
            "signing key public half ({derived_pub}) does not match DEFAULT_RELEASE_PUBLIC_KEY_HEX ({DEFAULT_RELEASE_PUBLIC_KEY_HEX})"
        )
        .into());
    }

    let manifest = sign_release(release, repo, published_at, notes, inventory, &signing_key)?;
    let out_path = artifacts_dir.join(RELEASE_MANIFEST_ASSET_NAME);
    let json = serde_json::to_string_pretty(&manifest)?;
    fs::write(&out_path, json)?;
    println!("Signed update manifest generated at {}", out_path.display());
    Ok(())
}

fn sign_release(
    release: ReleaseVersion<'_>,
    repo: &str,
    published_at: String,
    notes: String,
    inventory: Inventory,
    signing_key: &SigningKey,
) -> Result<SignedUpdateManifest, Box<dyn Error>> {
    let public_key = hex::encode(signing_key.verifying_key().to_bytes());
    let ReleaseVersion {
        tag,
        version,
        channel,
    } = release;

    let mut assets = BTreeMap::new();
    for (platform_key, (filename, sha256_hex, size_bytes)) in inventory {
        let signing_msg = canonical_asset_signing_bytes(version, platform_key, &sha256_hex);
        let signature_hex = hex::encode(signing_key.sign(&signing_msg).to_bytes());
        verify_ed25519_hex(&public_key, &signing_msg, &signature_hex)?;

        assets.insert(
            platform_key.to_owned(),
            ManifestAsset {
                url: format!("https://github.com/{repo}/releases/download/{tag}/{filename}"),
                sha256_hex,
                signature_hex,
                size_bytes,
            },
        );
    }

    let mut manifest = SignedUpdateManifest {
        schema_version: 1,
        version: version.to_owned(),
        channel,
        published_at,
        notes,
        assets,
        manifest_signature_hex: None,
    };
    let manifest_msg = canonical_manifest_signing_bytes(&manifest);
    let manifest_sig = hex::encode(signing_key.sign(&manifest_msg).to_bytes());
    verify_ed25519_hex(&public_key, &manifest_msg, &manifest_sig)?;
    manifest.manifest_signature_hex = Some(manifest_sig);

    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_requires_every_package_and_matching_checksums() -> Result<(), Box<dyn Error>> {
        let root = env::temp_dir().join(format!("cbx-release-{}", rand::random::<u64>()));
        fs::create_dir(&root)?;
        let result = std::panic::catch_unwind(|| exercise_inventory(&root));
        fs::remove_dir_all(root)?;
        match result {
            Ok(result) => result,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    #[test]
    fn release_tag_must_identify_the_exact_package_before_signing() {
        let package = env!("CARGO_PKG_VERSION");
        assert!(ReleaseVersion::for_package(&format!("v{package}"), package).is_ok());
        for tag in [
            "v1.2.4",
            "v1.2.2",
            "v1.2.3-beta.1",
            "v1.2.3+build",
            "v1.2.3 ",
            "1.2.3",
            "V1.2.3",
        ] {
            assert!(ReleaseVersion::for_package(tag, "1.2.3").is_err());
        }
        assert!(ReleaseVersion::for_package("v1.2.3", "1.2.3-beta.1").is_err());
        for invalid in ["vbad", "vv1.2.3", "v1.2.3-preview..1"] {
            assert!(ReleaseVersion::for_package(invalid, &invalid[1..]).is_err());
        }
    }

    #[test]
    fn signed_channels_and_platforms_match_the_publisher() -> Result<(), Box<dyn Error>> {
        let key = SigningKey::from_bytes(&[42; 32]);
        let public_key = hex::encode(key.verifying_key().to_bytes());
        for tag in ["v1.2.3", "v1.2.3-rc.1", "v1.2.3-preview.1"] {
            let inventory = PLATFORM_ASSETS
                .iter()
                .map(|&(platform, name)| {
                    (
                        platform,
                        (
                            name,
                            hex::encode(Sha256::digest(name.as_bytes())),
                            name.len() as u64,
                        ),
                    )
                })
                .collect();
            let mut manifest = sign_release(
                ReleaseVersion::for_package(tag, &tag[1..])?,
                "fixture/clipboardx",
                "2026-01-01T00:00:00Z".into(),
                "fixture".into(),
                inventory,
                &key,
            )?;
            let json = serde_json::to_string(&manifest)?;
            for &(platform, name) in PLATFORM_ASSETS {
                let client = cbx_updater::ManifestVerifier::new("1.0.0", platform, &public_key);
                let stable = client.evaluate_for_tag(tag, &json, UpdateChannel::Stable)?;
                assert_eq!(stable.is_some(), !tag.contains('-'), "{tag} {platform}");
                let release = client
                    .evaluate_for_tag(tag, &json, UpdateChannel::Beta)?
                    .ok_or("missing asset")?;
                assert_eq!(
                    release.download_url,
                    format!("https://github.com/fixture/clipboardx/releases/download/{tag}/{name}")
                );
                assert_eq!(
                    release.sha256_hex,
                    hex::encode(Sha256::digest(name.as_bytes()))
                );
            }
            manifest.notes.push('!');
            let client = cbx_updater::ManifestVerifier::new("1.0.0", "windows-x86_64", &public_key);
            assert!(
                client
                    .evaluate_manifest_json(&serde_json::to_string(&manifest)?, UpdateChannel::Beta)
                    .is_err()
            );
        }
        Ok(())
    }

    fn exercise_inventory(root: &Path) -> Result<(), Box<dyn Error>> {
        let required = [
            "clipboardx-windows-x86_64-portable.zip",
            "clipboardx-windows-x86_64-setup.exe",
            "clipboardx-macos-aarch64.zip",
            "clipboardx-macos-aarch64.dmg",
            "clipboardx-macos-x86_64.zip",
            "clipboardx-macos-x86_64.dmg",
            "clipboardx-linux-x86_64.AppImage",
            "clipboardx-linux-x86_64.tar.gz",
            "clipboardx-linux-aarch64.AppImage",
            "clipboardx-linux-aarch64.tar.gz",
        ];
        let checksums = root.join("SHA256SUMS.txt");
        let mut sums = String::new();
        for name in required {
            let path = root.join(name);
            fs::write(&path, name)?;
            sums.push_str(&format!("{}  {name}\n", sha256_file_hex(&path)?.0));
        }
        fs::write(&checksums, &sums)?;
        let assets = release_inventory(root)?;
        assert_eq!(assets.len(), 7);
        for name in required {
            let path = root.join(name);
            let valid_sum = sha256_file_hex(&path)?.0;
            fs::remove_file(&path)?;
            assert!(release_inventory(root).is_err(), "accepted missing {name}");
            fs::write(&path, [])?;
            let empty_sum = sha256_file_hex(&path)?.0;
            fs::write(&checksums, sums.replace(&valid_sum, &empty_sum))?;
            assert!(release_inventory(root).is_err(), "accepted empty {name}");
            fs::write(&checksums, &sums)?;
            fs::write(&path, "changed")?;
            assert!(release_inventory(root).is_err(), "accepted modified {name}");
            fs::write(&path, name)?;
        }
        fs::write(&checksums, format!("{sums}{sums}"))?;
        assert!(release_inventory(root).is_err());
        fs::write(
            &checksums,
            sums.lines().skip(1).collect::<Vec<_>>().join("\n"),
        )?;
        assert!(release_inventory(root).is_err());
        fs::write(&checksums, &sums)?;
        let optional = root.join(WINDOWS_ARM.1);
        fs::write(&optional, b"arm")?;
        assert!(release_inventory(root).is_err());
        let extra = format!("{}  {}\n", sha256_file_hex(&optional)?.0, WINDOWS_ARM.1);
        fs::write(&checksums, format!("{sums}{extra}"))?;
        assert_eq!(release_inventory(root)?.len(), 8);
        fs::remove_file(optional)?;
        assert!(release_inventory(root).is_err());
        fs::write(&checksums, sums)?;
        fs::write(root.join("stale.zip"), b"old")?;
        assert!(release_inventory(root).is_err());
        Ok(())
    }
}
