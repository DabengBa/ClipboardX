//! Characterization tests locking updater installer/lifecycle behavior ahead of any
//! future split of `cbx-updater/src/installer.rs` and `lifecycle.rs`. Additive tests only.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cbx_domain::{
    PlatformCapabilities, PlatformError, UpdateChannel, UpdateReleaseInfo, UpdaterError,
};
use cbx_platform_shared::SystemBackend;
use cbx_updater::{
    SignedUpdateManifest, StagedUpdate, UpdateApplyOutcome, UpdateStartupGuard,
    apply_atomic_binary_replacement, begin_startup_session, canonical_asset_signing_bytes,
    canonical_manifest_signing_bytes, cleanup_stale_backup, clear_staged_update_protection,
    handle_updater_cli_args, installer::is_windows_msi_artifact, mark_staged_update_protected,
    prune_stale_updates_dir, verify_ed25519_hex, verify_staged_file,
};
use ed25519_dalek::{Signer, SigningKey};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "cbx_updater_char_{label}_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = fs::create_dir_all(&path);
        Self { path }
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

struct TestSystem;

impl SystemBackend for TestSystem {
    fn detect_capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities::windows_desktop()
    }
    fn local_utc_offset_seconds(&self) -> i32 {
        0
    }
    fn trim_allocator_caches(&self) {}
    fn show_native_confirm_dialog(&self, _: &str, _: &str, _: &str) -> io::Result<bool> {
        Ok(false)
    }
    fn open_external_url(&self, _: &str) -> Result<(), PlatformError> {
        Ok(())
    }
    fn reveal_file_in_os(&self, _: &str) -> Result<(), PlatformError> {
        Ok(())
    }
}

fn signing_key() -> SigningKey {
    SigningKey::from_bytes(&[7u8; 32])
}

fn signed_info(artifact: &[u8], version: &str, platform_key: &str) -> (UpdateReleaseInfo, String) {
    let key = signing_key();
    let pub_hex = hex::encode(key.verifying_key().to_bytes());
    let sha = cbx_storage_sha256(artifact);
    let msg = canonical_asset_signing_bytes(version, platform_key, &sha);
    let sig = hex::encode(key.sign(&msg).to_bytes());
    (
        UpdateReleaseInfo {
            version: version.to_string(),
            published_at: "2026-12-22T00:00:00Z".to_string(),
            release_url: format!("https://example.invalid/releases/{version}"),
            notes: "- test".to_string(),
            download_url: format!("https://example.invalid/download/{version}"),
            sha256_hex: sha,
            signature_hex: sig,
        },
        pub_hex,
    )
}

fn cbx_storage_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

// ---------------------------------------------------------------------------
// verify_staged_file: signature -> hash -> staging
// ---------------------------------------------------------------------------

#[test]
fn characterization_verify_staged_file_checks_signature_then_hash_then_stages() -> TestResult {
    let dir = TempDirGuard::new("verify");
    let staging = dir.path().join("updates");
    let current_exe = dir.path().join("clipboardx");
    let artifact = dir.path().join("release.bin");
    fs::write(&current_exe, b"live")?;
    let payload = b"verified-updater-payload-bytes";
    fs::write(&artifact, payload)?;
    let (info, pub_hex) = signed_info(payload, "0.9.0", "linux-x86_64");

    // Tampered signature is rejected before hashing; artifact stays untouched.
    let mut bad_sig = info.clone();
    bad_sig.signature_hex = "00".repeat(64);
    let res = verify_staged_file(
        &artifact,
        &bad_sig,
        &staging,
        &pub_hex,
        "linux-x86_64",
        &current_exe,
    );
    assert!(matches!(res, Err(UpdaterError::VerificationFailed)));
    assert!(
        artifact.exists(),
        "signature failure must not delete the artifact"
    );
    assert!(!staging.exists(), "nothing is staged on signature failure");

    // Valid signature but mismatched SHA-256 is rejected and the artifact is deleted.
    let mut bad_hash = info.clone();
    bad_hash.sha256_hex = "11".repeat(32);
    let msg = canonical_asset_signing_bytes(&info.version, "linux-x86_64", &bad_hash.sha256_hex);
    bad_hash.signature_hex = hex::encode(signing_key().sign(&msg).to_bytes());
    let res = verify_staged_file(
        &artifact,
        &bad_hash,
        &staging,
        &pub_hex,
        "linux-x86_64",
        &current_exe,
    );
    assert!(matches!(res, Err(UpdaterError::VerificationFailed)));
    assert!(
        !artifact.exists(),
        "hash mismatch deletes the untrusted artifact"
    );
    assert!(!staging.exists());

    // Restore artifact and verify success stages an executable and records protection.
    fs::write(&artifact, payload)?;
    let staged = verify_staged_file(
        &artifact,
        &info,
        &staging,
        &pub_hex,
        "linux-x86_64",
        &current_exe,
    )?;
    assert_eq!(staged.version(), "0.9.0");
    assert_eq!(staged.release_url(), info.release_url);
    let staged_path = staged.staged_path().to_path_buf();
    assert!(staged_path.is_file());
    assert_eq!(fs::read(&staged_path)?, payload);
    assert!(staged_path.starts_with(&staging));
    // Active protection marker is written under staging_dir and pins the top-level entry.
    let marker = staging.join(".active-staged-update.json");
    assert!(marker.is_file(), "staging marks the update protected");
    let marker_text = fs::read_to_string(&marker)?;
    assert!(marker_text.contains("entries"));
    clear_staged_update_protection(&staging);
    assert!(!marker.exists());
    Ok(())
}

#[test]
fn characterization_verify_staged_file_rejects_msi_magic_in_executable_slot() -> TestResult {
    let dir = TempDirGuard::new("msi");
    let staging = dir.path().join("updates");
    let current_exe = dir.path().join("clipboardx");
    fs::write(&current_exe, b"live")?;
    // MSI OLE2 header disguised as a plain binary on a non-Windows platform key.
    let mut payload = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    payload.extend_from_slice(b"not-a-real-msi");
    let artifact = dir.path().join("disguised.bin");
    fs::write(&artifact, &payload)?;
    let (info, pub_hex) = signed_info(&payload, "0.9.1", "linux-x86_64");
    let staged = verify_staged_file(
        &artifact,
        &info,
        &staging,
        &pub_hex,
        "linux-x86_64",
        &current_exe,
    )?;
    // Staging succeeds as a regular executable payload; MSI refusal happens at apply time.
    assert!(staged.staged_path().is_file());
    let target = dir.path().join("target-app");
    fs::write(&target, b"old-target")?;
    let res = apply_atomic_binary_replacement(staged.staged_path(), &target);
    assert!(matches!(res, Err(UpdaterError::Install(_))));
    assert_eq!(
        fs::read(&target)?,
        b"old-target",
        "live target must stay untouched"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// apply_atomic_binary_replacement
// ---------------------------------------------------------------------------

#[test]
fn replacement_rejects_staging_at_live_or_rollback_paths() -> TestResult {
    let dir = TempDirGuard::new("staged_identity");
    let target = dir.path().join("clipboardx");
    let backup = dir.path().join("clipboardx.old");
    fs::write(&target, b"live")?;
    assert!(apply_atomic_binary_replacement(&target, &target).is_err());
    assert!(!backup.exists());
    fs::write(&backup, b"recoverable")?;
    assert!(apply_atomic_binary_replacement(&backup, &target).is_err());
    assert_eq!(fs::read(&target)?, b"live");
    assert_eq!(fs::read(&backup)?, b"recoverable");
    Ok(())
}

#[test]
fn unconfirmed_upgrade_retains_the_last_known_good_binary_until_ready() -> TestResult {
    let dir = TempDirGuard::new("unconfirmed");
    let target = dir.path().join("clipboardx");
    let staged = dir.path().join("clipboardx.new");
    fs::write(&target, b"confirmed")?;
    fs::write(&staged, b"pending")?;
    let backup = apply_atomic_binary_replacement(&staged, &target)?;
    fs::write(&staged, b"next")?;
    assert!(apply_atomic_binary_replacement(&staged, &target).is_err());
    assert_eq!(fs::read(&backup)?, b"confirmed");
    assert_eq!(fs::read(&target)?, b"pending");
    assert_eq!(fs::read(&staged)?, b"next");
    cleanup_stale_backup(&target);
    apply_atomic_binary_replacement(&staged, &target)?;
    assert_eq!(fs::read(&target)?, b"next");
    assert_eq!(fs::read(&backup)?, b"pending");
    Ok(())
}

#[test]
fn missing_live_binary_does_not_discard_the_only_recovery_copy() -> TestResult {
    let dir = TempDirGuard::new("missing_live");
    let target = dir.path().join("clipboardx");
    let backup = dir.path().join("clipboardx.old");
    let staged = dir.path().join("clipboardx.new");
    fs::write(&backup, b"recoverable")?;
    fs::write(&staged, b"next")?;
    cleanup_stale_backup(&target);
    assert_eq!(fs::read(&backup)?, b"recoverable");
    assert!(apply_atomic_binary_replacement(&staged, &target).is_err());
    assert_eq!(fs::read(&backup)?, b"recoverable");
    assert!(!target.exists());
    Ok(())
}

#[test]
fn characterization_atomic_binary_replacement_swaps_and_keeps_backup_then_cleanup() -> TestResult {
    let dir = TempDirGuard::new("replace");
    let target = dir.path().join("clipboardx");
    let staged = dir.path().join("clipboardx.new");
    fs::write(&target, b"v1-old")?;
    fs::write(&staged, b"v2-new")?;
    let backup = apply_atomic_binary_replacement(&staged, &target)?;
    assert_eq!(backup, dir.path().join("clipboardx.old"));
    assert_eq!(fs::read(&target)?, b"v2-new");
    assert_eq!(fs::read(&backup)?, b"v1-old");
    assert!(!staged.exists(), "staged file is consumed by rename");
    // Stale backup cleanup removes only the backup; live target untouched.
    cleanup_stale_backup(&target);
    assert!(!backup.exists());
    assert_eq!(fs::read(&target)?, b"v2-new");
    cleanup_stale_backup(&target);
    assert_eq!(fs::read(&target)?, b"v2-new");
    Ok(())
}

#[test]
fn characterization_atomic_binary_replacement_rejects_empty_staged_and_missing_target_without_backup()
-> TestResult {
    let dir = TempDirGuard::new("replace_edges");
    let target = dir.path().join("clipboardx");
    let staged = dir.path().join("empty.new");
    fs::write(&staged, b"")?;
    fs::write(&target, b"v1")?;
    let res = apply_atomic_binary_replacement(&staged, &target);
    assert!(matches!(res, Err(UpdaterError::Install(_))));
    assert_eq!(fs::read(&target)?, b"v1");
    assert!(!dir.path().join("clipboardx.old").exists());

    // Fresh install: no prior target -> no backup created, target becomes staged content.
    let fresh_target = dir.path().join("fresh-app");
    let fresh_staged = dir.path().join("fresh.new");
    fs::write(&fresh_staged, b"fresh-v1")?;
    let backup = apply_atomic_binary_replacement(&fresh_staged, &fresh_target)?;
    assert_eq!(fs::read(&fresh_target)?, b"fresh-v1");
    assert!(!backup.exists());

    // MSI target is allowed to receive an MSI-magic staged file (installer package path).
    let msi_target = dir.path().join("clipboardx-installer.msi");
    let msi_staged = dir.path().join("pkg.new");
    let mut msi_bytes = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    msi_bytes.extend_from_slice(b"payload");
    fs::write(&msi_staged, &msi_bytes)?;
    fs::write(&msi_target, b"old-msi")?;
    let msi_backup = apply_atomic_binary_replacement(&msi_staged, &msi_target)?;
    assert_eq!(fs::read(&msi_target)?, msi_bytes);
    assert_eq!(fs::read(&msi_backup)?, b"old-msi");
    Ok(())
}

// ---------------------------------------------------------------------------
// staging protection and stale pruning
// ---------------------------------------------------------------------------

#[test]
fn characterization_prune_stale_updates_respects_age_and_protection_markers() -> TestResult {
    let dir = TempDirGuard::new("prune");
    let updates = dir.path().join("updates");
    fs::create_dir_all(&updates)?;
    let staged_artifact = updates.join("verified-release-0.9.0.bin");
    let stale_part = updates.join(".unverified-release-0.8.0.part");
    let fresh_part = updates.join(".unverified-release-0.9.1.part");
    let unrelated = updates.join("user-notes.txt");
    fs::write(&staged_artifact, b"artifact")?;
    fs::write(&stale_part, b"stale")?;
    fs::write(&fresh_part, b"fresh")?;
    fs::write(&unrelated, b"keep me")?;

    // Zero min_age wipes all managed staging entries regardless of protection, but never unrelated files.
    let removed = prune_stale_updates_dir(&updates, Duration::ZERO);
    assert_eq!(
        removed, 3,
        "all managed staging entries are removed at cold start"
    );
    assert!(!staged_artifact.exists());
    assert!(!stale_part.exists());
    assert!(!fresh_part.exists());
    assert!(unrelated.exists(), "unrelated user files are never touched");

    // Non-zero min_age only removes expired entries.
    fs::write(&stale_part, b"stale")?;
    fs::write(&fresh_part, b"fresh")?;
    let old = SystemTime::now() - Duration::from_secs(48 * 3600);
    let file = fs::OpenOptions::new().write(true).open(&stale_part)?;
    file.set_modified(old)?;
    drop(file);
    let removed = prune_stale_updates_dir(&updates, Duration::from_secs(3600));
    assert_eq!(removed, 1);
    assert!(!stale_part.exists());
    assert!(fresh_part.exists());

    // A protected staging entry survives even when old.
    let file = fs::OpenOptions::new().write(true).open(&fresh_part)?;
    file.set_modified(old)?;
    drop(file);
    let res = verify_staged_file(
        &fresh_part,
        &{
            let (info, _) = signed_info(b"fresh", "0.9.1", "linux-x86_64");
            info
        },
        &updates,
        &{
            let (_, pub_hex) = signed_info(b"fresh", "0.9.1", "linux-x86_64");
            pub_hex
        },
        "linux-x86_64",
        &dir.path().join("clipboardx"),
    );
    assert!(
        res.is_ok(),
        "protected staging via verify_staged_file must succeed: {res:?}"
    );
    // Protection marker is only honoured for non-zero min_age; age the protected entry and prune.
    let protected_stage = res?;
    let protected_staged = protected_stage.staged_path();
    let file = fs::OpenOptions::new().write(true).open(protected_staged)?;
    file.set_modified(old)?;
    drop(file);
    // The aged source `.part` is pruned, but the protected staged copy survives.
    let removed = prune_stale_updates_dir(&updates, Duration::from_secs(3600));
    assert_eq!(removed, 1, "only the aged source part is pruned");
    assert!(
        protected_staged.exists(),
        "protected staged entry is spared"
    );
    clear_staged_update_protection(&updates);
    let removed = prune_stale_updates_dir(&updates, Duration::from_secs(3600));
    assert_eq!(
        removed, 1,
        "after clearing protection the old entry is pruned"
    );
    assert!(!protected_staged.exists());
    assert!(unrelated.exists());
    Ok(())
}

#[test]
fn dropping_last_stage_handle_reclaims_its_payload_and_marker() -> TestResult {
    let dir = TempDirGuard::new("stage_cleanup");
    let staging = dir.path().join("updates");
    let artifact = dir.path().join("fixture.bin");
    let payload = b"V02-SYNTHETIC-UPDATE";
    fs::write(&artifact, payload)?;
    let (info, pub_hex) = signed_info(payload, "0.9.1", "linux-x86_64");
    let staged = verify_staged_file(
        &artifact,
        &info,
        &staging,
        &pub_hex,
        "linux-x86_64",
        &dir.path().join("clipboardx"),
    )?;
    let staged_path = staged.staged_path().to_owned();
    let retained = staged.clone();
    drop(staged);
    assert!(staged_path.exists());
    assert!(staging.join(".active-staged-update.json").exists());
    drop(retained);
    assert!(!staged_path.exists());
    assert!(!staging.join(".active-staged-update.json").exists());
    assert_eq!(fs::read(artifact)?, payload);
    Ok(())
}

#[test]
fn characterization_protection_marker_accumulates_entries_and_clear_removes_it() -> TestResult {
    let dir = TempDirGuard::new("protect");
    let updates = dir.path().join("updates");
    let artifact = updates.join("verified-release-0.9.2.bin");
    let current = dir.path().join("clipboardx");
    fs::write(&current, b"live")?;
    let payload = b"payload-092";
    fs::create_dir_all(&updates)?;
    fs::write(&artifact, payload)?;
    let (info, pub_hex) = signed_info(payload, "0.9.2", "linux-x86_64");
    let staged: StagedUpdate = verify_staged_file(
        &artifact,
        &info,
        &updates,
        &pub_hex,
        "linux-x86_64",
        &current,
    )?;
    mark_staged_update_protected(&updates, &staged);
    let marker = updates.join(".active-staged-update.json");
    let first = fs::read_to_string(&marker)?;
    mark_staged_update_protected(&updates, &staged);
    let second = fs::read_to_string(&marker)?;
    assert_eq!(first, second, "duplicate protection is idempotent");
    let entry_name = staged
        .staged_path()
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    assert!(
        entry_name.starts_with("staged-0.9.2-"),
        "staged binary name: {entry_name}"
    );
    assert!(
        first.contains(&entry_name),
        "marker pins the staged top-level entry: {first}"
    );
    clear_staged_update_protection(&updates);
    assert!(!marker.exists());
    // Clearing twice is harmless.
    clear_staged_update_protection(&updates);
    Ok(())
}

#[test]
fn characterization_msi_artifact_detection_by_extension_url_and_ole2_magic() -> TestResult {
    let dir = TempDirGuard::new("msi_detect");
    let exe_like = dir.path().join("clipboardx.bin");
    fs::write(&exe_like, b"plain binary")?;
    assert!(!is_windows_msi_artifact(
        &exe_like,
        "https://example.invalid/clipboardx.exe"
    ));
    assert!(is_windows_msi_artifact(
        &exe_like,
        "https://example.invalid/download/file.MSI?sig=1"
    ));
    let msi_name = dir.path().join("setup.Msi");
    fs::write(&msi_name, b"whatever")?;
    assert!(is_windows_msi_artifact(
        &msi_name,
        "https://example.invalid/blob"
    ));
    let magic = dir.path().join("blob.dat");
    fs::write(
        &magic,
        [0xD0u8, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0x00],
    )?;
    assert!(is_windows_msi_artifact(
        &magic,
        "https://example.invalid/blob"
    ));
    Ok(())
}

// ---------------------------------------------------------------------------
// startup session guard
// ---------------------------------------------------------------------------

#[test]
fn characterization_startup_guard_ready_is_final_and_cleanup_only_runs_once() -> TestResult {
    let dir = TempDirGuard::new("guard_ready");
    let data = dir.path().join("data");
    fs::create_dir_all(&data)?;
    let mut guard: UpdateStartupGuard = begin_startup_session(&data);
    assert!(guard.holds_session_lock());
    assert!(!guard.should_abort_startup());
    assert!(!guard.has_pending_backup_cleanup());
    assert!(guard.take_recovery_notice().is_none());
    guard.confirm_startup_ready();
    // Finalized guard ignores later failure reporting and double-ready.
    guard.confirm_startup_ready();
    guard.mark_startup_failed("late failure ignored");
    assert!(guard.holds_session_lock());
    drop(guard);
    Ok(())
}

#[test]
fn characterization_startup_guard_reports_failure_before_data_and_releases_lock_on_drop()
-> TestResult {
    let dir = TempDirGuard::new("guard_fail");
    let data = dir.path().join("data");
    fs::create_dir_all(&data)?;
    let mut guard = begin_startup_session(&data);
    guard.mark_opening_data()?;
    guard.mark_startup_failed("simulated early failure");
    // A second startup session can acquire the lock only after the first guard is dropped.
    drop(guard);
    let mut second = begin_startup_session(&data);
    assert!(second.holds_session_lock());
    second.release_session_lock();
    assert!(!second.holds_session_lock());
    drop(second);
    Ok(())
}

#[test]
fn characterization_updater_cli_ignores_normal_launch_args() {
    let system = TestSystem;
    let normal = vec!["clipboardx".to_string(), "--minimized".to_string()];
    assert!(handle_updater_cli_args(&normal, &system).is_none());
    let empty: Vec<String> = Vec::new();
    assert!(handle_updater_cli_args(&empty, &system).is_none());
}

// ---------------------------------------------------------------------------
// manifest canonical signing bytes (pure helpers used by verify paths)
// ---------------------------------------------------------------------------

#[test]
fn characterization_canonical_manifest_bytes_bind_every_field_and_verify_roundtrip() -> TestResult {
    let mut assets = std::collections::BTreeMap::new();
    assets.insert(
        "linux-x86_64".to_string(),
        cbx_updater::ManifestAsset {
            url: "https://example.invalid/download/clipboardx.tar.gz".to_string(),
            sha256_hex: "aa".repeat(32),
            signature_hex: "bb".repeat(64),
            size_bytes: 1234,
        },
    );
    let manifest = SignedUpdateManifest {
        schema_version: 1,
        version: "0.9.0".to_string(),
        channel: UpdateChannel::Stable,
        published_at: "2026-12-22T00:00:00Z".to_string(),
        notes: "notes".to_string(),
        assets,
        manifest_signature_hex: None,
    };
    let bytes = canonical_manifest_signing_bytes(&manifest);
    assert!(bytes.starts_with(b"clipboardx-release-manifest-v2\0"));
    let sig = hex::encode(signing_key().sign(&bytes).to_bytes());
    let pub_hex = hex::encode(signing_key().verifying_key().to_bytes());
    verify_ed25519_hex(&pub_hex, &bytes, &sig)?;
    // Mutating any bound metadata field changes the canonical bytes.
    let mut tampered = manifest.clone();
    tampered.version = "0.9.1".to_string();
    assert_ne!(bytes, canonical_manifest_signing_bytes(&tampered));
    let mut tampered = manifest.clone();
    tampered.notes = "other".to_string();
    assert_ne!(bytes, canonical_manifest_signing_bytes(&tampered));
    let mut tampered = manifest;
    if let Some(asset) = tampered.assets.get_mut("linux-x86_64") {
        asset.size_bytes += 1;
    }
    assert_ne!(bytes, canonical_manifest_signing_bytes(&tampered));
    Ok(())
}

// ---------------------------------------------------------------------------
// apply outcomes helpers
// ---------------------------------------------------------------------------

#[test]
fn characterization_update_apply_outcome_exit_flags() {
    assert!(!UpdateApplyOutcome::NoStagedUpdateReady.should_exit_current_process());
    assert!(UpdateApplyOutcome::HandoffToHelper.should_exit_current_process());
    assert!(
        UpdateApplyOutcome::SwappedPendingExitRelaunch {
            relaunch_target: PathBuf::from("/tmp/clipboardx")
        }
        .should_exit_current_process()
    );
    assert!(
        !UpdateApplyOutcome::OpenedExternalDownload {
            release_url: "https://example.invalid/releases".to_string()
        }
        .should_exit_current_process()
    );
}
