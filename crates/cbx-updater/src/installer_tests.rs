use ed25519_dalek::{Signer, SigningKey};
use zip::write::SimpleFileOptions;

use super::*;

fn make_installer_test_dir(tag: &str) -> PathBuf {
    let (pid, seq) = next_temp_id();
    let dir = std::env::temp_dir().join(format!(
        "cbx-updater-{tag}-{pid}-{seq}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::create_dir_all(&dir);
    dir
}

#[test]
fn verifies_zip_release_rejects_bad_hash_and_replaces_atomically() {
    let root = make_installer_test_dir("zip-atomic");

    let zip_path = root.join("release.zip");
    {
        let file = File::create(&zip_path).ok();
        assert!(file.is_some());
        if let Some(f) = file {
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file("clipboardx-app.exe", SimpleFileOptions::default())
                .expect("local alias");
            zw.write_all(b"NOT THE RELEASE").expect("alias content");
            zw.start_file("ClipboardX.exe", SimpleFileOptions::default())
                .expect("release member");
            zw.write_all(b"NEW-BINARY-PAYLOAD-V2").expect("payload");
            zw.finish().expect("complete archive");
        }
    }

    let sha = compute_file_sha256(&zip_path).unwrap_or_default();
    let signing_key = SigningKey::from_bytes(&[23u8; 32]);
    let pub_hex = hex::encode(signing_key.verifying_key().to_bytes());
    let msg = canonical_asset_signing_bytes("0.2.0", "windows-x86_64", &sha);
    let sig_hex = hex::encode(signing_key.sign(&msg).to_bytes());

    let info = UpdateReleaseInfo {
        version: "0.2.0".to_owned(),
        published_at: "2026-12-03T00:00:00Z".to_owned(),
        release_url: "https://github.com/GXSZone/ClipboardX/releases/tag/v0.2.0".to_owned(),
        notes: "Test release".to_owned(),
        download_url: "https://example.com/release.zip".to_owned(),
        sha256_hex: sha,
        signature_hex: sig_hex,
    };

    let staging = root.join("staging");
    let staged = verify_staged_file(
        &zip_path,
        &info,
        &staging,
        &pub_hex,
        "windows-x86_64",
        Path::new("clipboardx-app.exe"),
    );
    assert!(staged.is_ok());

    if let Ok(staged_update) = staged {
        assert_eq!(staged_update.version(), "0.2.0");
        assert_eq!(
            staged_update.release_url(),
            "https://github.com/GXSZone/ClipboardX/releases/tag/v0.2.0"
        );
        let staged_bin = staged_update.staged_path().to_path_buf();
        let target_bin = root.join("clipboardx-app.exe");
        let _ = fs::write(&target_bin, b"OLD-BINARY-V1");

        let backup = apply_atomic_binary_replacement(&staged_bin, &target_bin);
        assert!(backup.is_ok());
        assert_eq!(
            fs::read(&target_bin).ok().as_deref(),
            Some(b"NEW-BINARY-PAYLOAD-V2".as_slice())
        );
        assert_eq!(
            backup
                .as_ref()
                .ok()
                .and_then(|p| fs::read(p).ok())
                .as_deref(),
            Some(b"OLD-BINARY-V1".as_slice())
        );

        cleanup_stale_backup(&target_bin);
        assert!(backup.as_ref().ok().is_some_and(|p| !p.exists()));
    }

    let bad_path = root.join("tampered.zip");
    let _ = fs::write(&bad_path, b"corrupted");
    let bad_res = verify_staged_file(
        &bad_path,
        &info,
        &staging,
        &pub_hex,
        "windows-x86_64",
        Path::new("clipboardx-app.exe"),
    );
    assert!(matches!(bad_res, Err(UpdaterError::VerificationFailed)));
    assert!(!bad_path.exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn opaque_staged_update_handles_raw_appimage_payload_and_locale() {
    let root = make_installer_test_dir("appimage");

    let appimage = root.join("ClipboardX-0.7.0.AppImage");
    let _ = fs::write(&appimage, b"ELF-APPIMAGE-PAYLOAD-V7");
    let sha = compute_file_sha256(&appimage).unwrap_or_default();
    let signing_key = SigningKey::from_bytes(&[41u8; 32]);
    let pub_hex = hex::encode(signing_key.verifying_key().to_bytes());
    let msg = canonical_asset_signing_bytes("0.7.0", "linux-x86_64", &sha);
    let sig_hex = hex::encode(signing_key.sign(&msg).to_bytes());

    let info = UpdateReleaseInfo {
        version: "0.7.0".to_owned(),
        published_at: "2026-12-04T00:00:00Z".to_owned(),
        release_url: "https://github.com/GXSZone/ClipboardX/releases/tag/v0.7.0".to_owned(),
        notes: "AppImage release".to_owned(),
        download_url: "https://example.com/ClipboardX.AppImage".to_owned(),
        sha256_hex: sha,
        signature_hex: sig_hex,
    };

    let staged = verify_staged_file(
        &appimage,
        &info,
        &root.join("staging"),
        &pub_hex,
        "linux-x86_64",
        Path::new("clipboardx-app"),
    );
    assert!(staged.is_ok());
    if let Ok(staged) = staged {
        let localized = staged.with_locale("zh-CN");
        assert_eq!(localized.version(), "0.7.0");
        assert_eq!(localized.locale(), Some("zh-CN"));
        assert_eq!(
            fs::read(localized.staged_path()).ok().as_deref(),
            Some(b"ELF-APPIMAGE-PAYLOAD-V7".as_slice())
        );
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn streaming_download_verifies_sha256_before_committing_and_enforces_size_bounds() {
    let root = make_installer_test_dir("download-limit");
    let part_path = unique_part_path(&root, "0.8.0");
    let verified_path = unique_verified_archive_path(&root, "0.8.0");
    let exact_bytes = [b'D'; 64];
    let exact_sha = hex::encode(Sha256::digest(exact_bytes));

    // 1. Declared Content-Length exceeding limit is rejected before writing any file.
    let mut cursor = std::io::Cursor::new([b'A'; 16]);
    let res = stream_download_and_verify_sha256_with_limit(
        &mut cursor,
        &part_path,
        &verified_path,
        &exact_sha,
        Some(65),
        64,
        |_, _| {},
    );
    assert!(matches!(res, Err(UpdaterError::Network(_))));
    assert!(!part_path.exists());
    assert!(!verified_path.exists());

    // 2. Streaming payload exceeding limit without Content-Length aborts and cleans up.
    let mut overflowing = std::io::Cursor::new([b'B'; 128]);
    let res = stream_download_and_verify_sha256_with_limit(
        &mut overflowing,
        &part_path,
        &verified_path,
        &exact_sha,
        None,
        64,
        |_, _| {},
    );
    assert!(matches!(res, Err(UpdaterError::Network(_))));
    assert!(!part_path.exists());
    assert!(!verified_path.exists());

    // 3. SHA-256 mismatch aborts before committing to verified_output_path and leaves zero files.
    let mut wrong_hash_stream = std::io::Cursor::new([b'E'; 64]);
    let res = stream_download_and_verify_sha256_with_limit(
        &mut wrong_hash_stream,
        &part_path,
        &verified_path,
        &exact_sha,
        Some(64),
        64,
        |_, _| {},
    );
    assert!(matches!(res, Err(UpdaterError::VerificationFailed)));
    assert!(!part_path.exists());
    assert!(!verified_path.exists());

    // 4. Matching SHA-256 within limit commits atomically to verified_output_path.
    let mut exact = std::io::Cursor::new(exact_bytes);
    let mut reported = 0u64;
    let res = stream_download_and_verify_sha256_with_limit(
        &mut exact,
        &part_path,
        &verified_path,
        &exact_sha,
        Some(64),
        64,
        |done, _| {
            reported = done;
        },
    );
    assert_eq!(res.ok(), Some(64));
    assert_eq!(reported, 64);
    assert!(!part_path.exists());
    assert_eq!(fs::read(&verified_path).ok().map(|v| v.len()), Some(64));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn zip_extraction_rejects_oversized_entry_and_removes_partial_output() {
    let root = make_installer_test_dir("zip-limit");
    let zip_path = root.join("oversized.zip");
    {
        let file = File::create(&zip_path).ok();
        assert!(file.is_some());
        if let Some(f) = file {
            let mut zw = zip::ZipWriter::new(f);
            let _ = zw.start_file("ClipboardX.exe", SimpleFileOptions::default());
            let _ = zw.write_all(&[b'Z'; 65]);
            let _ = zw.finish();
        }
    }

    let dest = root.join("extracted-clipboardx-app.exe");
    let rejected = extract_binary_from_zip(&zip_path, &dest, 64);
    assert!(matches!(rejected, Err(UpdaterError::Install(_))));
    assert!(!dest.exists());

    let allowed = extract_binary_from_zip(&zip_path, &dest, 65);
    assert!(allowed.is_ok());
    assert_eq!(fs::read(&dest).ok().map(|v| v.len()), Some(65));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn unique_temp_paths_include_pid_and_monotonic_sequence() {
    let root = Path::new("staging");
    let pid_marker = format!("-{}-", std::process::id());

    let part_a = unique_part_path(root, "0.8.0");
    let part_b = unique_part_path(root, "0.8.0");
    assert_ne!(part_a, part_b);
    assert!(part_a.to_string_lossy().contains(&pid_marker));
    assert!(part_b.to_string_lossy().contains(&pid_marker));

    let staged_a = unique_staged_binary_path(root, "0.8.0", "ClipboardX.msi");
    let staged_b = unique_staged_binary_path(root, "0.8.0", "ClipboardX.msi");
    assert_ne!(staged_a, staged_b);
    assert_eq!(staged_a.extension().and_then(|e| e.to_str()), Some("msi"));
    assert!(staged_a.to_string_lossy().contains(&pid_marker));

    let target = root.join("clipboardx-app.exe");
    let tmp_a = unique_temp_target_path(&target);
    let tmp_b = unique_temp_target_path(&target);
    assert_ne!(tmp_a, tmp_b);
    assert!(tmp_a.to_string_lossy().contains(&pid_marker));
    assert!(tmp_b.to_string_lossy().contains(&pid_marker));
}

#[test]
fn prune_stale_updates_dir_evicts_expired_staging_and_preserves_fresh_or_unrelated_entries() {
    let root = make_installer_test_dir("prune-staging");
    let part = unique_part_path(&root, "0.8.4");
    let verified = unique_verified_archive_path(&root, "0.8.4");
    let staged_file = unique_staged_binary_path(&root, "0.8.4", "clipboardx.exe");
    let staged_dir = root.join("staged-0.8.4-dir");
    let probe = root.join(".clipboardx-update-probe-1-0");
    let unrelated = root.join("keep-me.txt");

    assert!(fs::write(&part, b"partial").is_ok());
    assert!(fs::write(&verified, b"archive").is_ok());
    assert!(fs::write(&staged_file, b"binary").is_ok());
    assert!(fs::create_dir_all(&staged_dir).is_ok());
    assert!(fs::write(staged_dir.join("inner.bin"), b"inner").is_ok());
    assert!(fs::write(&probe, b"").is_ok());
    assert!(fs::write(&unrelated, b"user-note").is_ok());

    // Active download protection window: fresh entries must NOT be deleted.
    let now = SystemTime::now();
    assert_eq!(
        prune_stale_updates_dir_at(&root, Duration::from_secs(3600), now),
        0
    );
    assert!(part.exists());
    assert!(verified.exists());
    assert!(staged_file.exists());
    assert!(staged_dir.exists());
    assert!(probe.exists());
    assert!(unrelated.exists());

    // Once older than min_age, all 5 managed staging entries are pruned while unrelated files survive.
    let future = now + Duration::from_secs(3700);
    assert_eq!(
        prune_stale_updates_dir_at(&root, Duration::from_secs(3600), future),
        5
    );
    assert!(!part.exists());
    assert!(!verified.exists());
    assert!(!staged_file.exists());
    assert!(!staged_dir.exists());
    assert!(!probe.exists());
    assert!(unrelated.is_file());

    // Cold-startup zero-age sweep clears freshly written staging leftovers immediately.
    assert!(fs::write(&part, b"interrupted").is_ok());
    assert_eq!(prune_stale_updates_dir(&root, Duration::ZERO), 1);
    assert!(!part.exists());
    assert!(unrelated.is_file());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn counterexample_active_staged_update_survives_hourly_prune_beyond_one_hour() {
    let root = make_installer_test_dir("protected-staged");
    let active_staged = unique_staged_binary_path(&root, "0.8.22", "clipboardx.exe");
    let abandoned_staged = unique_staged_binary_path(&root, "0.8.20", "clipboardx.exe");
    assert!(fs::write(&active_staged, b"ready-to-restart-payload").is_ok());
    assert!(fs::write(&abandoned_staged, b"stale-abandoned-payload").is_ok());

    let staged_handle = StagedUpdate::from_executable_for_test(
        "0.8.22",
        "https://github.com/GXSZone/ClipboardX/releases/tag/v0.8.22",
        active_staged.clone(),
    );
    mark_staged_update_protected(&root, &staged_handle);

    // Even 2 hours later, periodic hourly prune must preserve the active staged installer
    // while still reaping unrelated abandoned staging entries.
    let future = SystemTime::now() + Duration::from_secs(7200);
    assert_eq!(
        prune_stale_updates_dir_at(&root, Duration::from_secs(3600), future),
        1
    );
    assert!(
        active_staged.is_file(),
        "active staged installer awaiting restart must survive hourly prune"
    );
    assert!(!abandoned_staged.exists());

    // Cold startup (Duration::ZERO) clears both the protection marker and leftover files.
    assert_eq!(prune_stale_updates_dir(&root, Duration::ZERO), 1);
    assert!(!active_staged.exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn counterexample_ensure_executable_permissions_strips_setuid_setgid_and_sticky_bits() {
    let root = make_installer_test_dir("perm_mask");
    let bin = root.join("clipboardx-bin");
    assert!(fs::write(&bin, b"binary").is_ok());
    assert!(ensure_executable_permissions(&bin, Some(0o6755)).is_ok());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let applied = fs::metadata(&bin)
            .map(|m| m.permissions().mode() & 0o7777)
            .ok();
        assert_eq!(applied, Some(0o0755));
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn failed_atomic_install_keeps_live_and_releases_only_its_own_snapshot() {
    let root = make_installer_test_dir("retry_snapshot");
    let target = root.join("clipboardx");
    let staged = root.join("clipboardx.new");
    let backup = backup_path_for(&target);
    fs::write(&target, b"confirmed").expect("live");
    fs::write(&staged, b"next").expect("staged");
    let failure = apply_atomic_binary_replacement_with_ops(
        &staged,
        &target,
        &backup,
        ensure_executable_permissions,
        snapshot_live_binary_to_backup,
        |_, _, _| Err(std::io::Error::other("install denied")),
        |_, _| panic!("must not replace a live executable on a failed atomic rename"),
    );
    assert!(failure.is_err());
    assert!(!backup.exists());
    assert_eq!(fs::read(&target).expect("original"), b"confirmed");
    apply_atomic_binary_replacement(&staged, &target).expect("retry");
    assert_eq!(fs::read(&backup).expect("snapshot"), b"confirmed");
    assert_eq!(fs::read(&target).expect("updated"), b"next");
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn counterexample_binary_replacement_prepares_permissions_first_and_reports_rollback_status() {
    let root = make_installer_test_dir("rollback_faults");
    let target = root.join("clipboardx");
    let staged = root.join("clipboardx.new");
    let backup = root.join("clipboardx.old");
    assert!(fs::write(&target, b"v1-live").is_ok());
    assert!(fs::write(&staged, b"v2-staged").is_ok());

    // Case 1: Permission setup fails BEFORE moving live binary -> live target untouched.
    let perm_err = apply_atomic_binary_replacement_with_ops(
        &staged,
        &target,
        &backup,
        |_, _| Err(UpdaterError::install("simulated chmod EPERM".to_owned())),
        |from, to| fs::rename(from, to),
        |from, to, _| fs::rename(from, to),
        |from, to| fs::rename(from, to),
    );
    assert!(perm_err.is_err());
    assert_eq!(fs::read(&target).ok().as_deref(), Some(&b"v1-live"[..]));
    assert!(!backup.exists());

    // Case 2: Install fails and rollback succeeds -> error states restored, live intact.
    let restored_err = apply_atomic_binary_replacement_with_ops(
        &staged,
        &target,
        &backup,
        |_, _| Ok(()),
        |from, to| fs::rename(from, to),
        |_, _, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "simulated install failure",
            ))
        },
        |from, to| fs::rename(from, to),
    );
    let restored_msg = restored_err
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(restored_msg.contains("restored previous executable"));
    assert_eq!(fs::read(&target).ok().as_deref(), Some(&b"v1-live"[..]));
    assert!(!backup.exists());

    // Case 3: Both install and rollback fail -> error reports rollback failure & backup path.
    let double_err = apply_atomic_binary_replacement_with_ops(
        &staged,
        &target,
        &backup,
        |_, _| Ok(()),
        |from, to| fs::rename(from, to),
        |_, _, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "simulated install failure",
            ))
        },
        |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "simulated rollback failure",
            ))
        },
    );
    let double_msg = double_err.err().map(|e| e.to_string()).unwrap_or_default();
    assert!(
        double_msg.contains("rollback from") && double_msg.contains("also failed"),
        "double failure must report rollback failure and backup location: {double_msg}"
    );
    assert!(!target.exists());
    assert_eq!(fs::read(&backup).ok().as_deref(), Some(&b"v1-live"[..]));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn property_binary_replacement_preserves_live_or_backup_across_all_fault_combinations() {
    for had_target in [false, true] {
        for fail_perm in [false, true] {
            for fail_install in [false, true] {
                for fail_rollback in [false, true] {
                    let root = make_installer_test_dir(&format!(
                        "prop_{had_target}_{fail_perm}_{fail_install}_{fail_rollback}"
                    ));
                    let target = root.join("clipboardx");
                    let staged = root.join("clipboardx.new");
                    let backup = root.join("clipboardx.old");
                    if had_target {
                        assert!(fs::write(&target, b"v1-old").is_ok());
                    }
                    assert!(fs::write(&staged, b"v2-new").is_ok());

                    let res = apply_atomic_binary_replacement_with_ops(
                        &staged,
                        &target,
                        &backup,
                        |_, _| {
                            if fail_perm {
                                Err(UpdaterError::install("chmod err".to_owned()))
                            } else {
                                Ok(())
                            }
                        },
                        |from, to| fs::rename(from, to),
                        |from, to, _| {
                            if fail_install {
                                Err(std::io::Error::other("install err"))
                            } else {
                                fs::rename(from, to)
                            }
                        },
                        |from, to| {
                            if fail_rollback {
                                Err(std::io::Error::other("rollback err"))
                            } else {
                                fs::rename(from, to)
                            }
                        },
                    );

                    if !fail_perm && !fail_install {
                        assert!(res.is_ok());
                        assert_eq!(fs::read(&target).ok().as_deref(), Some(&b"v2-new"[..]));
                    } else {
                        assert!(res.is_err());
                        if had_target {
                            // Either target still holds v1-old, or backup holds v1-old and error explicitly says so.
                            let live_ok = fs::read(&target).ok().as_deref() == Some(&b"v1-old"[..]);
                            let backup_ok =
                                fs::read(&backup).ok().as_deref() == Some(&b"v1-old"[..]);
                            assert!(live_ok || backup_ok);
                            if !live_ok {
                                let msg = res.err().map(|e| e.to_string()).unwrap_or_default();
                                assert!(msg.contains("also failed"));
                            }
                        }
                    }
                    let _ = fs::remove_dir_all(&root);
                }
            }
        }
    }
}

#[cfg(feature = "network")]
#[test]
fn cancellation_after_first_chunk_discards_owned_partial_staging() {
    let root = make_installer_test_dir("download-cancelled");
    let part = unique_part_path(&root, "9.0.0");
    let verified = unique_verified_archive_path(&root, "9.0.0");
    let unrelated = root.join("unrelated.fixture");
    fs::write(&unrelated, b"PRESERVE").expect("fixture sentinel");
    let payload = vec![b'A'; 48 * 1024];
    let digest = hex::encode(Sha256::digest(&payload));
    let continuing = std::cell::Cell::new(true);
    let mut reader = CancellableReader {
        reader: std::io::Cursor::new(payload),
        continue_download: || continuing.get(),
    };
    let result = stream_download_and_verify_sha256_with_limit(
        &mut reader,
        &part,
        &verified,
        &digest,
        None,
        MAX_UPDATE_ARCHIVE_BYTES,
        |read, _| {
            assert!(read > 0);
            assert!(part.exists());
            continuing.set(false);
        },
    );
    assert!(!continuing.get());
    assert!(matches!(result, Err(UpdaterError::Network(_))));
    assert!(!part.exists());
    assert!(!verified.exists());
    assert_eq!(fs::read(unrelated).expect("unrelated fixture"), b"PRESERVE");
    fs::remove_dir_all(root).expect("fixture cleanup");
}

#[test]
fn portable_zip_requires_one_nonempty_release_member() -> Result<(), Box<dyn std::error::Error>> {
    let root = make_installer_test_dir("zip-members");
    let archive = root.join("release.zip");
    let dest = root.join("output");
    for (names, content) in [
        (vec!["other.exe"], "binary"),
        (vec!["ClipboardX.exe", "nested/clipboardx.EXE"], "binary"),
        (vec!["ClipboardX.exe"], ""),
    ] {
        let mut zip = zip::ZipWriter::new(File::create(&archive)?);
        for name in names {
            zip.start_file(name, SimpleFileOptions::default())?;
            zip.write_all(content.as_bytes())?;
        }
        zip.finish()?;
        assert!(extract_binary_from_zip(&archive, &dest, 1024).is_err());
        assert!(!dest.exists());
    }
    fs::remove_dir_all(root)?;
    Ok(())
}
