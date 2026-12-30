//! Deterministic compatibility fixtures for `clipboardx-manifest.json` and release archives:
//! schema/signature verification with a fixed test key, tampered/missing-field/bad-version/
//! insecure-URL/prerelease counterexamples, ZIP/tar.gz traversal and extraction-bound gates, and
//! a deterministic manifest JSON roundtrip property.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_domain::{UpdateChannel, UpdateReleaseInfo, UpdaterError};
use cbx_updater::{
    MAX_EXTRACTED_BINARY_BYTES, MAX_UPDATE_ARCHIVE_BYTES, ManifestAsset, ManifestVerifier,
    RELEASE_MANIFEST_ASSET_NAME, SignedUpdateManifest, canonical_asset_signing_bytes,
    canonical_manifest_signing_bytes, verify_ed25519_hex, verify_staged_file,
};
use ed25519_dalek::{Signer, SigningKey};
use proptest::prelude::*;
use proptest::test_runner::{RngSeed, TestCaseError};
use sha2::{Digest, Sha256};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FIXTURE_ROOT: &str = "tests/fixtures/compat";
const TEST_PUBLIC_KEY_HEX: &str =
    "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c";
const WINDOWS_ZIP_SHA256: &str = "70745f5cee0b713f967cd36673f1cf3279bb347a03c24ec96b1be1553e455db1";
const LINUX_BIN_SHA256: &str = "88bceaf5930ee974d7f98071eb66cf7b760af0167490534b1b3cd7adfc22e37c";
const DUAL_TAR_SHA256: &str = "f3078a4acd202067b1a0521e323cb10f6967fde1c60fba6c0decb1d4115c2994";

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> std::io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "cbx_compat_updater_{label}_{}_{nanos}",
            std::process::id()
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

fn fixture_path(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(FIXTURE_ROOT)
        .join(rel)
}

fn fixture_copy(
    dir: &TempDirGuard,
    rel: &str,
    name: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let dest = dir.path().join(name);
    fs::copy(fixture_path(rel), &dest)?;
    Ok(dest)
}

fn test_signing_key() -> SigningKey {
    SigningKey::from_bytes(&[7u8; 32])
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn signed_release_info(
    artifact_bytes: &[u8],
    version: &str,
    platform_key: &str,
    download_url: &str,
) -> UpdateReleaseInfo {
    let sha = sha256_hex(artifact_bytes);
    let msg = canonical_asset_signing_bytes(version, platform_key, &sha);
    let sig = hex::encode(test_signing_key().sign(&msg).to_bytes());
    UpdateReleaseInfo {
        version: version.to_owned(),
        published_at: "2026-12-22T00:00:00Z".to_owned(),
        release_url: format!("https://github.com/GXSZone/ClipboardX/releases/tag/v{version}"),
        notes: "Compat archive fixture".to_owned(),
        download_url: download_url.to_owned(),
        sha256_hex: sha,
        signature_hex: sig,
    }
}

fn verifier(platform_key: &str) -> ManifestVerifier<'_> {
    ManifestVerifier::new("0.8.23", platform_key, TEST_PUBLIC_KEY_HEX)
}

#[test]
fn discovery_tag_is_bound_before_filtering_platform_or_version() -> TestResult {
    let raw = fs::read_to_string(fixture_path("manifest/clipboardx-manifest.json"))?;
    for verifier in [
        verifier("windows-x86_64"),
        verifier("unavailable"),
        ManifestVerifier::new("1.0.0", "windows-x86_64", TEST_PUBLIC_KEY_HEX),
    ] {
        for tag in ["v0.9.1", "v0.9.0+other", "vv0.9.0", "v0.9.0-rc.1"] {
            assert!(
                matches!(
                    verifier.evaluate_for_tag(tag, &raw, UpdateChannel::Stable),
                    Err(UpdaterError::VerificationFailed)
                ),
                "accepted mismatched tag {tag}"
            );
        }
        assert!(matches!(
            verifier.evaluate_for_tag("v0.9.0", "{", UpdateChannel::Stable),
            Err(UpdaterError::VerificationFailed)
        ));
    }
    Ok(())
}

#[test]
fn valid_manifest_fixture_parses_and_verifies_every_signature_field() -> TestResult {
    assert_eq!(RELEASE_MANIFEST_ASSET_NAME, "clipboardx-manifest.json");
    let raw = fs::read_to_string(fixture_path("manifest/clipboardx-manifest.json"))?;
    let manifest: SignedUpdateManifest = serde_json::from_str(&raw)?;
    assert_eq!(manifest.schema_version, 2);
    assert_eq!(manifest.version, "0.9.0");
    assert_eq!(manifest.channel, UpdateChannel::Stable);
    assert_eq!(manifest.published_at, "2026-12-22T00:00:00Z");
    assert_eq!(manifest.notes, "Compatibility fixture release");
    assert_eq!(manifest.assets.len(), 3);
    assert_eq!(
        manifest.assets["windows-x86_64"].sha256_hex,
        WINDOWS_ZIP_SHA256
    );
    assert_eq!(manifest.assets["linux-x86_64"].sha256_hex, LINUX_BIN_SHA256);
    assert_eq!(
        manifest.assets["linux-x86_64-tarball"].sha256_hex,
        DUAL_TAR_SHA256
    );
    let manifest_sig = manifest
        .manifest_signature_hex
        .as_deref()
        .ok_or("valid fixture must carry manifest_signature_hex")?;
    assert_eq!(manifest_sig.len(), 128);
    let canonical = canonical_manifest_signing_bytes(&manifest);
    verify_ed25519_hex(TEST_PUBLIC_KEY_HEX, &canonical, manifest_sig)?;
    for (platform, asset) in &manifest.assets {
        assert_eq!(asset.signature_hex.len(), 128, "asset {platform}");
        assert!(asset.url.starts_with("https://"));
        let asset_msg =
            canonical_asset_signing_bytes(&manifest.version, platform, &asset.sha256_hex);
        verify_ed25519_hex(TEST_PUBLIC_KEY_HEX, &asset_msg, &asset.signature_hex)?;
    }

    // Mutating any signed metadata field changes the canonical manifest bytes.
    let base_bytes = canonical.clone();
    let mut modified = manifest.clone();
    modified.notes = "Tampered notes".to_owned();
    assert_ne!(base_bytes, canonical_manifest_signing_bytes(&modified));
    let mut modified = manifest.clone();
    if let Some(asset) = modified.assets.get_mut("linux-x86_64") {
        asset.url = "https://evil.example/download".to_owned();
    }
    assert_ne!(base_bytes, canonical_manifest_signing_bytes(&modified));

    // Evaluation yields the expected Windows release info for an older current version.
    let client = verifier("windows-x86_64");
    let info = client
        .evaluate_manifest_json(&raw, UpdateChannel::Stable)?
        .ok_or("valid stable manifest must be offered to 0.8.23")?;
    assert_eq!(info.version, "0.9.0");
    assert_eq!(info.published_at, "2026-12-22T00:00:00Z");
    assert_eq!(info.notes, "Compatibility fixture release");
    assert_eq!(
        info.release_url,
        "https://github.com/GXSZone/ClipboardX/releases/tag/v0.9.0"
    );
    assert_eq!(
        info.download_url,
        "https://example.invalid/download/clipboardx-windows-x86_64.zip"
    );
    assert_eq!(info.sha256_hex, WINDOWS_ZIP_SHA256);
    assert_eq!(info.signature_hex.len(), 128);

    // Boundary: same or newer current version is not offered as an update.
    for current in ["0.9.0", "0.10.0", "1.0.0"] {
        let up_to_date = ManifestVerifier::new(current, "windows-x86_64", TEST_PUBLIC_KEY_HEX);
        assert!(
            up_to_date
                .evaluate_manifest_json(&raw, UpdateChannel::Stable)?
                .is_none(),
            "current version {current} must not update to 0.9.0"
        );
    }
    Ok(())
}

#[test]
fn counterexample_manifests_fail_closed_with_verification_or_parse_errors() -> TestResult {
    let cases = [
        (
            "manifest/counterexamples/manifest_tampered_notes.json",
            true,
        ),
        (
            "manifest/counterexamples/manifest_tampered_asset_url.json",
            true,
        ),
        (
            "manifest/counterexamples/manifest_tampered_asset_signature.json",
            true,
        ),
        (
            "manifest/counterexamples/manifest_missing_signature.json",
            true,
        ),
        (
            "manifest/counterexamples/manifest_bad_schema_version.json",
            true,
        ),
        (
            "manifest/counterexamples/manifest_prerelease_on_stable.json",
            true,
        ),
        (
            "manifest/counterexamples/manifest_http_asset_url.json",
            true,
        ),
        (
            "manifest/counterexamples/manifest_missing_asset_field.json",
            false,
        ),
    ];
    let client = verifier("windows-x86_64");
    for (fixture, expect_verification_failed) in cases {
        let raw = fs::read_to_string(fixture_path(fixture))?;
        let err = client
            .evaluate_manifest_json(&raw, UpdateChannel::Stable)
            .err()
            .ok_or_else(|| format!("{fixture} must be rejected"))?;
        if expect_verification_failed {
            assert!(
                matches!(err, UpdaterError::VerificationFailed),
                "fixture {fixture}: unexpected error {err:?}"
            );
        } else {
            assert!(
                matches!(err, UpdaterError::Network(_)),
                "fixture {fixture}: malformed schema must be a network/parse error, got {err:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn valid_manifest_stages_windows_linux_and_tarball_archive_fixtures() -> TestResult {
    let raw = fs::read_to_string(fixture_path("manifest/clipboardx-manifest.json"))?;

    // Windows ZIP archive referenced by the valid manifest stages the expected executable.
    let dir = TempDirGuard::new("stage_windows")?;
    let client = verifier("windows-x86_64");
    let info = client
        .evaluate_manifest_json(&raw, UpdateChannel::Stable)?
        .ok_or("windows manifest must evaluate")?;
    let artifact = fixture_copy(&dir, "archives/archive_windows_valid.zip", "release.zip")?;
    let current_exe = dir.path().join("clipboardx.exe");
    let staging = dir.path().join("updates");
    let staged = verify_staged_file(
        &artifact,
        &info,
        &staging,
        TEST_PUBLIC_KEY_HEX,
        "windows-x86_64",
        &current_exe,
    )?;
    assert_eq!(staged.version(), "0.9.0");
    assert_eq!(staged.release_url(), info.release_url);
    assert_eq!(fs::read(staged.staged_path())?, b"COMPAT-WINDOWS-EXE-V1");

    // Linux raw AppImage payload stages byte-for-byte.
    let dir = TempDirGuard::new("stage_linux")?;
    let client = verifier("linux-x86_64");
    let info = client
        .evaluate_manifest_json(&raw, UpdateChannel::Stable)?
        .ok_or("linux manifest must evaluate")?;
    let artifact = fixture_copy(
        &dir,
        "archives/archive_linux_valid.bin",
        "ClipboardX.AppImage",
    )?;
    let current_exe = dir.path().join("clipboardx");
    let staging = dir.path().join("updates");
    let staged = verify_staged_file(
        &artifact,
        &info,
        &staging,
        TEST_PUBLIC_KEY_HEX,
        "linux-x86_64",
        &current_exe,
    )?;
    assert_eq!(staged.version(), "0.9.0");
    assert_eq!(fs::read(staged.staged_path())?, b"COMPAT-LINUX-APPIMAGE-V1");

    // Linux tar.gz stages only the running executable; an extra legacy entry is skipped.
    let dir = TempDirGuard::new("stage_tarball")?;
    let client = verifier("linux-x86_64-tarball");
    let info = client
        .evaluate_manifest_json(&raw, UpdateChannel::Stable)?
        .ok_or("tarball manifest must evaluate")?;
    let artifact = fixture_copy(&dir, "archives/archive_dual_ok.tar.gz", "release.tar.gz")?;
    let current_exe = dir.path().join("clipboardx");
    let staging = dir.path().join("updates");
    let staged = verify_staged_file(
        &artifact,
        &info,
        &staging,
        TEST_PUBLIC_KEY_HEX,
        "linux-x86_64-tarball",
        &current_exe,
    )?;
    assert_eq!(staged.version(), "0.9.0");
    let staged_root = staged.staged_path();
    assert_eq!(fs::read(staged_root.join("clipboardx"))?, b"COMPAT-UI-V2");
    assert!(!staged_root.join("clipboardx-daemon").exists());
    Ok(())
}

#[test]
fn linux_release_member_is_independent_of_the_local_install_name() -> TestResult {
    for platform in ["linux-x86_64-tarball", "linux-aarch64-tarball"] {
        for name in ["my-clipboard", "clipboardx-daemon", "剪贴工具"] {
            let dir = TempDirGuard::new("renamed_tarball")?;
            let artifact = fixture_copy(&dir, "archives/archive_dual_ok.tar.gz", "release.tar.gz")?;
            let info = signed_release_info(
                &fs::read(&artifact)?,
                "0.9.0",
                platform,
                "https://example.invalid/download/release.tar.gz",
            );
            let live = dir.path().join(name);
            fs::write(&live, b"OLD")?;
            let staged = verify_staged_file(
                &artifact,
                &info,
                &dir.path().join("updates"),
                TEST_PUBLIC_KEY_HEX,
                platform,
                &live,
            )?;
            let executable = staged.staged_path().join("clipboardx");
            assert_eq!(fs::read(&executable)?, b"COMPAT-UI-V2");
            assert_eq!(fs::read_dir(staged.staged_path())?.count(), 1);
            let backup = cbx_updater::apply_atomic_binary_replacement(&executable, &live)?;
            assert_eq!(fs::read(&backup)?, b"OLD");
            assert_eq!(fs::read(&live)?, b"COMPAT-UI-V2");
            assert!(!dir.path().join("clipboardx").exists());
        }
    }
    Ok(())
}

#[test]
fn archive_traversal_zip_counterexamples_never_escape_staging() -> TestResult {
    // Traversal-only ZIP has no safe executable: rejected and nothing extracted.
    let dir = TempDirGuard::new("zip_traversal_only")?;
    let bytes = fs::read(fixture_path("archives/archive_windows_traversal_only.zip"))?;
    let info = signed_release_info(
        &bytes,
        "0.9.0",
        "windows-x86_64",
        "https://example.invalid/download/traversal.zip",
    );
    let artifact = fixture_copy(
        &dir,
        "archives/archive_windows_traversal_only.zip",
        "evil.zip",
    )?;
    let staging = dir.path().join("updates");
    let current_exe = dir.path().join("clipboardx.exe");
    let err = verify_staged_file(
        &artifact,
        &info,
        &staging,
        TEST_PUBLIC_KEY_HEX,
        "windows-x86_64",
        &current_exe,
    )
    .err()
    .ok_or("traversal-only zip must be rejected")?;
    match err {
        UpdaterError::Install(detail) => assert!(
            detail
                .to_string()
                .contains("not found inside release archive"),
            "unexpected install error: {detail}"
        ),
        other => return Err(format!("expected Install error, got {other:?}").into()),
    }
    assert!(
        !dir.path().join("clipboardx.exe").exists(),
        "traversal entry must never escape staging directory"
    );
    assert!(
        !staging.join("clipboardx.exe").exists(),
        "no executable staged from traversal-only archive"
    );

    // Mixed traversal + valid entry: traversal entry is skipped, safe entry stages normally.
    let dir = TempDirGuard::new("zip_traversal_mixed")?;
    let bytes = fs::read(fixture_path(
        "archives/archive_windows_traversal_with_valid.zip",
    ))?;
    let info = signed_release_info(
        &bytes,
        "0.9.0",
        "windows-x86_64",
        "https://example.invalid/download/mixed.zip",
    );
    let artifact = fixture_copy(
        &dir,
        "archives/archive_windows_traversal_with_valid.zip",
        "mixed.zip",
    )?;
    let staging = dir.path().join("updates");
    let current_exe = dir.path().join("clipboardx.exe");
    let staged = verify_staged_file(
        &artifact,
        &info,
        &staging,
        TEST_PUBLIC_KEY_HEX,
        "windows-x86_64",
        &current_exe,
    )?;
    assert_eq!(fs::read(staged.staged_path())?, b"COMPAT-WINDOWS-EXE-V1");
    assert!(
        !dir.path().join("clipboardx.exe").exists(),
        "traversal entry must not write outside staging"
    );
    Ok(())
}

#[test]
fn archive_tar_traversal_symlink_and_entry_flood_gates_reject_cleanly() -> TestResult {
    let cases = [
        (
            "archives/archive_dual_traversal.tar.gz",
            "path traversal component detected",
        ),
        (
            "archives/archive_dual_symlink.tar.gz",
            "forbidden link or device entry",
        ),
        (
            "archives/archive_dual_entry_flood.tar.gz",
            "exceeds maximum permitted entry count",
        ),
    ];
    for (fixture, expected_substr) in cases {
        let dir = TempDirGuard::new("tar_gate")?;
        let bytes = fs::read(fixture_path(fixture))?;
        let info = signed_release_info(
            &bytes,
            "0.9.0",
            "linux-x86_64-tarball",
            "https://example.invalid/download/release.tar.gz",
        );
        let artifact = fixture_copy(&dir, fixture, "release.tar.gz")?;
        let staging = dir.path().join("updates");
        let current_exe = dir.path().join("clipboardx");
        let err = verify_staged_file(
            &artifact,
            &info,
            &staging,
            TEST_PUBLIC_KEY_HEX,
            "linux-x86_64-tarball",
            &current_exe,
        )
        .err()
        .ok_or_else(|| format!("{fixture} must be rejected"))?;
        match err {
            UpdaterError::Install(detail) => assert!(
                detail.to_string().contains(expected_substr),
                "fixture {fixture}: expected `{expected_substr}` in `{detail}`"
            ),
            other => {
                return Err(
                    format!("fixture {fixture}: expected Install error, got {other:?}").into(),
                );
            }
        }
        assert!(
            !staging
                .read_dir()
                .map(|mut it| it.any(|entry| {
                    entry
                        .ok()
                        .and_then(|e| e.file_name().to_str().map(str::to_owned))
                        .is_some_and(|name| name.starts_with("staged-dual-"))
                }))
                .unwrap_or(false),
            "fixture {fixture}: failed extraction must clean up staging directory"
        );
        assert!(!dir.path().join("clipboardx").exists());
    }

    // Static size gates remain pinned at the frozen 256 MiB contract.
    assert_eq!(MAX_UPDATE_ARCHIVE_BYTES, 256 * 1024 * 1024);
    assert_eq!(MAX_EXTRACTED_BINARY_BYTES, 256 * 1024 * 1024);
    Ok(())
}

fn arb_manifest() -> impl Strategy<Value = SignedUpdateManifest> {
    (
        "[0-9]\\.[0-9]\\.[0-9]",
        prop::sample::select(vec![UpdateChannel::Stable, UpdateChannel::Beta]),
        "[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z",
        "[ -~]{0,64}",
        prop::collection::btree_map(
            prop::sample::select(vec!["windows-x86_64", "linux-x86_64", "macos-aarch64"])
                .prop_map(str::to_owned),
            (
                "[ -~]{1,64}",
                "[0-9a-f]{64}",
                "[0-9a-f]{128}",
                1u64..10_000_000,
            )
                .prop_map(|(url, sha256_hex, signature_hex, size_bytes)| {
                    ManifestAsset {
                        url,
                        sha256_hex,
                        signature_hex,
                        size_bytes,
                    }
                }),
            0..3,
        ),
    )
        .prop_map(
            |(version, channel, published_at, notes, assets)| SignedUpdateManifest {
                schema_version: 2,
                version,
                channel,
                published_at,
                notes,
                assets,
                manifest_signature_hex: Some("ab".repeat(64)),
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(0xF1CE_u64),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn property_manifest_json_roundtrip_preserves_canonical_signing_bytes(
        manifest in arb_manifest(),
    ) {
        let json = match serde_json::to_string(&manifest) {
            Ok(json) => json,
            Err(err) => return Err(TestCaseError::fail(format!("serialize manifest: {err}"))),
        };
        let back: SignedUpdateManifest = match serde_json::from_str(&json) {
            Ok(value) => value,
            Err(err) => return Err(TestCaseError::fail(format!("deserialize manifest: {err}"))),
        };
        prop_assert_eq!(&back, &manifest);
        prop_assert_eq!(
            canonical_manifest_signing_bytes(&back),
            canonical_manifest_signing_bytes(&manifest)
        );

        // Any asset size mutation must change the canonical manifest bytes.
        if let Some((platform, asset)) = manifest.assets.iter().next() {
            let mut modified = manifest.clone();
            if let Some(target) = modified.assets.get_mut(platform) {
                target.size_bytes = asset.size_bytes.wrapping_add(1);
            }
            let base_bytes = canonical_manifest_signing_bytes(&manifest);
            let modified_bytes = canonical_manifest_signing_bytes(&modified);
            prop_assert_ne!(modified_bytes, base_bytes);
        }
    }
}
