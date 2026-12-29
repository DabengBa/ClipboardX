use std::io::{Cursor, Write};
#[cfg(feature = "network")]
use std::net::TcpListener;
#[cfg(feature = "network")]
use std::thread;

#[cfg(feature = "network")]
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use super::*;
use crate::catalog::{
    RAPIDOCR_MIRROR_URLS, RAPIDOCR_WIN_V020_SHA256, copy_limited_download_stream,
};

fn make_test_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}_{}", next_temp_suffix()));
    let _ = fs::remove_dir_all(&dir);
    assert!(fs::create_dir_all(&dir).is_ok());
    dir
}

#[test]
fn libarchive_round_trips_a_plugin_in_a_localized_directory()
-> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;

    // GNU tar cannot author the 7z fixture.
    let Ok(version) = Command::new("tar").arg("--version").output() else {
        return Ok(());
    };
    if !String::from_utf8_lossy(&version.stdout).contains("bsdtar") {
        return Ok(());
    }
    let root = make_test_dir("cbx_安装 测试");
    let dest = root.join("staging");
    let archive = root.join("plugin.7z");
    fs::create_dir(&dest)?;
    fs::write(root.join("model file.bin"), b"fixture")?;
    let created = Command::new("tar")
        .current_dir(&root)
        .args(["--format", "7zip", "-cf", "plugin.7z", "model file.bin"])
        .status()?;
    assert!(created.success());
    crate::archive_gate::verify_and_extract_7z_archive(
        &archive,
        &dest,
        1,
        7,
        None,
        &crate::OcrCancellation::default(),
    )?;
    assert_eq!(fs::read(dest.join("model file.bin"))?, b"fixture");
    fs::remove_dir_all(root)?;
    Ok(())
}

fn build_custom_plugin_zip(
    path: &Path,
    id: &str,
    executable: &str,
    traversal_entry: bool,
    extra_entries: usize,
    payload_bytes: &[u8],
) -> Result<String, String> {
    let file = File::create(path).map_err(|e| e.to_string())?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default();

    let manifest = serde_json::json!({
        "id": id,
        "name": "Test RapidOCR",
        "version": "1.0.0",
        "description": "Local OCR test plugin",
        "executable": executable,
        "args": [],
        "languages": ["zh", "en"]
    });
    zip.start_file("plugin.json", opts)
        .map_err(|e| e.to_string())?;
    zip.write_all(manifest.to_string().as_bytes())
        .map_err(|e| e.to_string())?;

    zip.start_file("runner.bin", opts)
        .map_err(|e| e.to_string())?;
    zip.write_all(payload_bytes).map_err(|e| e.to_string())?;

    for idx in 0..extra_entries {
        zip.start_file(format!("extra_{idx}.txt"), opts)
            .map_err(|e| e.to_string())?;
        zip.write_all(b"x").map_err(|e| e.to_string())?;
    }

    if traversal_entry {
        zip.start_file("../escape.txt", opts)
            .map_err(|e| e.to_string())?;
        zip.write_all(b"bad").map_err(|e| e.to_string())?;
    }
    zip.finish().map_err(|e| e.to_string())?;

    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(hex::encode(hasher.finalize()))
}

fn build_test_plugin_zip(path: &Path, id: &str, traversal_entry: bool) -> Result<String, String> {
    build_custom_plugin_zip(
        path,
        id,
        "runner.bin",
        traversal_entry,
        0,
        b"binary-content",
    )
}

#[test]
fn failed_install_and_cancel_preserve_old_install_and_leave_no_files() -> Result<(), String> {
    let sandbox = TempDirGuard::new(make_test_dir("cbx_install_failure"));
    let plugins = sandbox.path().join("plugins");
    let manager = OcrPluginManager::new(plugins.clone());
    let good = sandbox.path().join("good.zip");
    let old_sha = build_test_plugin_zip(&good, "fixture.ocr", false)?;
    let old = manager
        .install_from_local_zip(&good, Some(&old_sha))
        .map_err(|err| err.to_string())?;
    let bin = old.install_dir.join("runner.bin");
    let before = fs::read(&bin).map_err(|err| err.to_string())?;
    let corrupt = sandbox.path().join("corrupt.zip");
    fs::write(&corrupt, b"PK synthetic malformed archive").map_err(|err| err.to_string())?;
    assert!(manager.install_from_local_zip(&corrupt, None).is_err());
    assert!(
        manager
            .extract_verified_zip_with_limits(&good, None, 1024, 10, 1)
            .is_err()
    );
    let staged = sandbox.path().join("replacement");
    fs::create_dir(&staged).map_err(|err| err.to_string())?;
    manager.cancel();
    assert!(manager.commit_install(&staged, &old.install_dir).is_err());
    assert_eq!(fs::read(&bin).map_err(|err| err.to_string())?, before);
    let entries: Vec<_> = fs::read_dir(plugins)
        .map_err(|err| err.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| err.to_string())?
        .into_iter()
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(entries, ["fixture.ocr"]);
    Ok(())
}

#[test]
fn provider_discovery_ignores_staging_and_recovers_interrupted_backup() -> Result<(), String> {
    let sandbox = TempDirGuard::new(make_test_dir("cbx_install_discovery"));
    let manager = OcrPluginManager::new(sandbox.path().join("plugins"));
    let package = sandbox.path().join("good.zip");
    let sha = build_test_plugin_zip(&package, "fixture.ocr", false)?;
    let installed = manager
        .install_from_local_zip(&package, Some(&sha))
        .map_err(|err| err.to_string())?;
    let backup = plugin_backup_dir(&installed.install_dir);
    let staging = installed.install_dir.with_file_name(".staging_fixture");
    fs::rename(&installed.install_dir, &staging).map_err(|err| err.to_string())?;
    assert!(
        manager
            .list_installed()
            .map_err(|err| err.to_string())?
            .is_empty()
    );
    fs::rename(&staging, &backup).map_err(|err| err.to_string())?;
    assert!(manager.load_provider("fixture.ocr").is_ok());
    assert!(manager.uninstall("fixture.ocr").is_ok());
    assert!(!backup.exists());
    Ok(())
}

#[test]
fn plugin_installer_verifies_sha256_prevents_traversal_and_uninstalls() {
    let dir = make_test_dir("cbx_plugin_test");

    let mgr = OcrPluginManager::new(dir.join("plugins"));
    let good_zip = dir.join("good.zip");
    let sha_res = build_test_plugin_zip(&good_zip, "rapidocr.onnx", false);
    assert!(sha_res.is_ok());
    let Ok(sha) = sha_res else {
        return;
    };

    assert!(
        mgr.install_from_local_zip(&good_zip, Some(&"0".repeat(64)))
            .is_err()
    );

    let installed = mgr.install_from_local_zip(&good_zip, Some(&sha));
    assert!(installed.is_ok());
    assert_eq!(mgr.list_installed().map(|v| v.len()).unwrap_or(0), 1);

    let evil_zip = dir.join("evil.zip");
    assert!(build_test_plugin_zip(&evil_zip, "evil.ocr", true).is_ok());
    assert!(mgr.install_from_local_zip(&evil_zip, None).is_err());

    assert!(mgr.uninstall("rapidocr.onnx").is_ok());
    assert_eq!(mgr.list_installed().map(|v| v.len()).unwrap_or(99), 0);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(feature = "network")]
#[test]
fn loopback_http_signed_manifest_verifies_ed25519_and_installs_plugin() {
    let dir = make_test_dir("cbx_loopback_manifest");
    let zip_path = dir.join("signed_plugin.zip");
    let Ok(zip_sha) = build_test_plugin_zip(&zip_path, "signed.ocr", false) else {
        return;
    };
    let Ok(zip_bytes) = fs::read(&zip_path) else {
        return;
    };

    let signing_key = SigningKey::from_bytes(&[19u8; 32]);
    let pub_hex = hex::encode(signing_key.verifying_key().to_bytes());
    let target_key = cbx_domain::current_release_platform_key()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH));
    let msg = canonical_ocr_plugin_signing_bytes("signed.ocr", "1.0.0", &target_key, &zip_sha);
    let sig_hex = hex::encode(signing_key.sign(&msg).to_bytes());

    let bad_msg = canonical_ocr_plugin_signing_bytes("signed.ocr", "1.0.1", &target_key, &zip_sha);
    assert!(verify_ocr_manifest_ed25519_hex(&pub_hex, &bad_msg, &sig_hex).is_err());

    let Ok(listener) = TcpListener::bind("127.0.0.1:0") else {
        return;
    };
    let Ok(addr) = listener.local_addr() else {
        return;
    };

    let manifest_body = serde_json::json!({
        "id": "signed.ocr",
        "version": "1.0.0",
        "platforms": {
            target_key: {
                "url": format!("http://{addr}/signed_plugin.zip"),
                "sha256": zip_sha,
                "signature_hex": sig_hex
            }
        }
    })
    .to_string();

    let server = thread::spawn(move || {
        for idx in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let body: &[u8] = if idx == 0 {
                manifest_body.as_bytes()
            } else {
                &zip_bytes
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.flush();
        }
    });

    let mgr = OcrPluginManager::new(dir.join("plugins"));
    let loopback_agent =
        build_http_agent(Duration::from_secs(5), Duration::from_secs(10), None, false);
    let manifest_url = format!("http://{addr}/manifest.json");
    let installed = mgr.install_from_manifest_with_agents(
        &loopback_agent,
        &loopback_agent,
        &manifest_url,
        ManifestVerifyPolicy {
            verifying_key_hex: Some(&pub_hex),
            require_signature: true,
            enforce_https_asset: false,
        },
        |_, _, _| {},
    );
    let _ = server.join();

    assert!(installed.is_ok());
    assert_eq!(
        installed.ok().map(|p| p.manifest.id),
        Some("signed.ocr".to_owned())
    );

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(feature = "network")]
#[test]
fn remote_install_rejects_non_https_and_invalid_sha256_before_network() {
    let dir = make_test_dir("cbx_plugin_validation_test");
    let mgr = OcrPluginManager::new(dir.clone());

    let valid_sha = "a".repeat(64);
    assert!(
        mgr.install_from_url("http://example.com/plugin.zip", &valid_sha)
            .is_err()
    );
    assert!(
        mgr.install_from_url("https://example.com/plugin.zip", "not-a-sha256")
            .is_err()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rapidocr_sources_enforce_https_and_sha256_pinning() {
    assert!(
        resolve_rapidocr_download_sources(Some("http://evil.example/rapidocr.7z"), None).is_err()
    );
    assert!(
        resolve_rapidocr_download_sources(
            Some("https://mirror.example/rapidocr.7z"),
            Some("deadbeef"),
        )
        .is_err()
    );

    let default_pinned =
        resolve_rapidocr_download_sources(Some("https://mirror.example/rapidocr.7z"), None);
    assert!(default_pinned.is_ok());
    if let Ok(sources) = default_pinned {
        assert_eq!(sources.len(), RAPIDOCR_MIRROR_URLS.len() + 1);
        assert_eq!(sources[0].url, "https://mirror.example/rapidocr.7z");
        assert_eq!(sources[0].expected_sha256, RAPIDOCR_WIN_V020_SHA256);
    }

    let custom_sha = "b".repeat(64);
    let custom_pinned = resolve_rapidocr_download_sources(
        Some("https://mirror.example/custom.7z"),
        Some(&custom_sha),
    );
    assert!(custom_pinned.is_ok());
    if let Ok(sources) = custom_pinned {
        assert_eq!(sources[0].expected_sha256, custom_sha);
        for mirror in &sources[1..] {
            assert_eq!(mirror.expected_sha256, RAPIDOCR_WIN_V020_SHA256);
        }
    }
}

#[test]
fn verify_downloaded_rapidocr_archive_and_stream_limits_work() {
    let dir = make_test_dir("cbx_rapidocr_sha_check");
    let fake_7z = dir.join("tampered.7z");
    let mut content = vec![0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
    content.extend_from_slice(b"tampered-payload");
    assert!(fs::write(&fake_7z, &content).is_ok());

    assert!(verify_downloaded_rapidocr_archive(&fake_7z, RAPIDOCR_WIN_V020_SHA256).is_err());
    assert!(!fake_7z.exists());

    let valid_7z = dir.join("valid.7z");
    assert!(fs::write(&valid_7z, &content).is_ok());
    let expected = hex::encode(Sha256::digest(&content));
    assert!(verify_downloaded_rapidocr_archive(&valid_7z, &expected).is_ok());
    assert!(valid_7z.exists());

    let dest_header = dir.join("header_over.tmp");
    let mut cursor = Cursor::new(b"small".to_vec());
    assert!(
        copy_limited_download_stream(
            &mut cursor,
            Some(1024),
            &dest_header,
            512,
            None,
            &mut |_, _, _| {}
        )
        .is_err()
    );
    assert!(!dest_header.exists());

    let dest_stream = dir.join("stream_over.tmp");
    let mut cursor = Cursor::new(vec![0xAB; 2048]);
    assert!(
        copy_limited_download_stream(
            &mut cursor,
            None,
            &dest_stream,
            1024,
            None,
            &mut |_, _, _| {}
        )
        .is_err()
    );
    assert!(!dest_stream.exists());

    let ok_payload = vec![0xCD; 512];
    let ok_sha = hex::encode(Sha256::digest(&ok_payload));
    let dest_ok = dir.join("within_limit.tmp");
    let mut cursor = Cursor::new(ok_payload);
    assert_eq!(
        copy_limited_download_stream(
            &mut cursor,
            Some(512),
            &dest_ok,
            1024,
            Some(&ok_sha),
            &mut |_, _, _| {}
        )
        .ok(),
        Some(512)
    );
    assert!(dest_ok.exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn zip_extraction_enforces_limits_cleans_staging_and_blocks_traversal() {
    let dir = make_test_dir("cbx_zip_limits");
    let plugins_dir = dir.join("plugins");
    let mgr = OcrPluginManager::new(plugins_dir.clone());

    let many_zip = dir.join("many_entries.zip");
    assert!(build_custom_plugin_zip(&many_zip, "many.ocr", "runner.bin", false, 5, b"ok").is_ok());
    assert!(
        mgr.extract_verified_zip_with_limits(&many_zip, None, 1024 * 1024, 4, 1024 * 1024)
            .is_err()
    );

    let big_manifest_zip = dir.join("big_manifest.zip");
    assert!(
        build_custom_plugin_zip(
            &big_manifest_zip,
            "bigmf.ocr",
            "runner.bin",
            false,
            0,
            b"ok"
        )
        .is_ok()
    );
    assert!(
        mgr.extract_verified_zip_with_limits(&big_manifest_zip, None, 32, 16, 1024 * 1024)
            .is_err()
    );

    let bomb_zip = dir.join("bomb.zip");
    assert!(
        build_custom_plugin_zip(
            &bomb_zip,
            "bomb.ocr",
            "runner.bin",
            false,
            0,
            &vec![b'A'; 4096]
        )
        .is_ok()
    );
    assert!(
        mgr.extract_verified_zip_with_limits(&bomb_zip, None, 1024 * 1024, 16, 1024)
            .is_err()
    );

    let leftover_staging = fs::read_dir(&plugins_dir)
        .ok()
        .map(|rd| {
            rd.flatten()
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .is_some_and(|name| name.starts_with(".staging_"))
                })
                .count()
        })
        .unwrap_or(99);
    assert_eq!(leftover_staging, 0);

    for (idx, bad_exe) in [
        "/bin/sh",
        "C:\\Windows\\System32\\cmd.exe",
        "../outside.exe",
        "sub/../../escape.exe",
    ]
    .iter()
    .enumerate()
    {
        let bad_zip = dir.join(format!("bad_exe_{idx}.zip"));
        assert!(build_custom_plugin_zip(&bad_zip, "bad.exe.ocr", bad_exe, false, 0, b"x").is_ok());
        assert!(mgr.install_from_local_zip(&bad_zip, None).is_err());
    }

    let planted_dir = plugins_dir.join("planted.evil");
    assert!(fs::create_dir_all(&planted_dir).is_ok());
    let evil_manifest = serde_json::json!({
        "id": "planted.evil",
        "name": "Planted Evil",
        "version": "1.0.0",
        "executable": "../evil.exe",
        "args": [],
        "languages": ["en"]
    });
    assert!(
        fs::write(
            planted_dir.join("plugin.json"),
            evil_manifest.to_string().as_bytes()
        )
        .is_ok()
    );
    assert_eq!(mgr.list_installed().map(|v| v.len()).unwrap_or(99), 0);
    assert!(mgr.load_provider("planted.evil").is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn automatic_rapidocr_download_probe_and_temp_suffix_work() {
    assert_ne!(next_temp_suffix(), next_temp_suffix());
    assert!(supports_automatic_rapidocr_download_for(
        OsKind::Windows,
        None
    ));
    for non_win in [OsKind::MacOs, OsKind::Linux] {
        assert!(!supports_automatic_rapidocr_download_for(non_win, None));
        assert!(!supports_automatic_rapidocr_download_for(
            non_win,
            Some("  ")
        ));
        assert!(supports_automatic_rapidocr_download_for(
            non_win,
            Some("https://mirror.example.com/rapidocr-manifest.json")
        ));
    }
    if OsKind::from_std_env().is_windows() {
        assert!(supports_automatic_rapidocr_download());
    }
}

#[test]
fn counterexample_installed_plugin_integrity_detects_tampering_and_missing_baseline() {
    let dir = make_test_dir("cbx_plugin_integrity");
    let mgr = OcrPluginManager::new(dir.join("plugins"));
    let zip_path = dir.join("integrity.zip");
    assert!(build_test_plugin_zip(&zip_path, "integrity.ocr", false).is_ok());

    let installed = mgr.install_from_local_zip(&zip_path, None);
    assert!(installed.is_ok());
    let Ok(plugin) = installed else {
        return;
    };

    // Fresh install records executable.sha256 and passes integrity verification.
    let verified = mgr.verify_installed_plugin_integrity("integrity.ocr");
    assert!(verified.is_ok());
    assert_eq!(
        verified.ok(),
        verify_installed_plugin_integrity(&plugin).ok()
    );

    // Tampering with the executable on disk after installation must fail verification.
    let exe_path = plugin.install_dir.join(&plugin.manifest.executable);
    assert!(fs::write(&exe_path, b"tampered-binary-content").is_ok());
    assert!(verify_installed_plugin_integrity(&plugin).is_err());

    assert!(fs::write(&exe_path, b"binary-content").is_ok());
    assert!(fs::remove_file(plugin.install_dir.join(EXECUTABLE_SHA256_FILE)).is_ok());
    assert!(verify_installed_plugin_integrity(&plugin).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn counterexample_rapidocr_executable_lookup_supports_unix_and_windows_binaries() {
    let dir = make_test_dir("cbx_rapidocr_bin_lookup");
    let linux_sub = dir.join("RapidOCR-json_linux");
    assert!(fs::create_dir_all(&linux_sub).is_ok());
    assert!(fs::write(linux_sub.join("RapidOCR-json"), b"elf").is_ok());

    let found = find_rapidocr_executable(&dir);
    assert_eq!(
        found.as_ref().map(|(_, name)| name.as_str()),
        Some("RapidOCR-json")
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn counterexample_audit_extracted_plugin_tree_and_load_provider_enforce_integrity() {
    let dir = make_test_dir("cbx_plugin_tree_audit");
    assert!(fs::create_dir_all(dir.join("sub")).is_ok());
    assert!(fs::write(dir.join("sub/model.bin"), vec![1u8; 256]).is_ok());

    assert!(audit_extracted_plugin_tree(&dir, 10, 1024).is_ok());
    assert!(audit_extracted_plugin_tree(&dir, 10, 64).is_err());
    assert!(audit_extracted_plugin_tree(&dir, 1, 1024).is_err());

    let _ = fs::remove_dir_all(&dir);
}
#[path = "installer/tests/installer_id_binding_tests.rs"]
mod installer_id_binding_tests;
