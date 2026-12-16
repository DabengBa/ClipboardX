//! Cross-platform macOS `.app` bundle layout, `Info.plist`, `codesign`, and `TeamIdentifier` verification.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use cbx_model::UpdaterError;
use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::installer::MAX_EXTRACTED_BINARY_BYTES;

/// Canonical macOS application bundle filename inside release archives and stage directories.
pub const APP_NAME: &str = "ClipboardX.app";

/// Canonical ClipboardX macOS bundle identifier enforced across self-updates.
pub const BUNDLE_ID: &str = "dev.clipboardx.app";

const STAGE_PREFIX: &str = ".clipboardx-update-";
const MAX_INFO_PLIST_BYTES: u64 = 1024 * 1024;
const MAX_BUNDLE_ARCHIVE_ENTRIES: usize = 4096;

pub(crate) fn install_error(error: impl std::fmt::Display) -> UpdaterError {
    UpdaterError::Install(error.to_string())
}

/// Detects whether an executable or bundle path is running inside a read-only
/// macOS Gatekeeper App Translocation randomized mount (`/AppTranslocation/`).
pub fn is_app_translocated(path: &Path) -> bool {
    if path_has_app_translocation_segment(path) {
        return true;
    }
    fs::canonicalize(path).is_ok_and(|canonical| path_has_app_translocation_segment(&canonical))
}

fn path_has_app_translocation_segment(path: &Path) -> bool {
    path.components().any(|comp| {
        comp.as_os_str()
            .to_str()
            .is_some_and(|seg| seg.eq_ignore_ascii_case("AppTranslocation"))
    }) || path.to_string_lossy().contains("/AppTranslocation/")
}

/// Normalizes a filesystem path by resolving symbolic links when the path exists on disk,
/// stripping the Windows `\\?\` verbatim drive prefix so paths remain directly comparable.
pub fn normalize_bundle_path(path: &Path) -> PathBuf {
    let resolved = if path.exists() {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else if let Some(parent) = path.parent()
        && let Some(name) = path.file_name()
        && parent.exists()
    {
        fs::canonicalize(parent)
            .map(|p| p.join(name))
            .unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    strip_windows_verbatim_drive(resolved)
}

#[cfg(windows)]
fn strip_windows_verbatim_drive(path: PathBuf) -> PathBuf {
    if let Some(raw) = path.to_str()
        && let Some(stripped) = raw.strip_prefix(r"\\?\")
        && !stripped.starts_with(r"UNC\")
    {
        return PathBuf::from(stripped);
    }
    path
}

#[cfg(not(windows))]
fn strip_windows_verbatim_drive(path: PathBuf) -> PathBuf {
    path
}

/// Resolves the enclosing `*.app` bundle path from an executable inside `Contents/MacOS/<bin>`.
pub fn installed_bundle(current_exe: &Path) -> Result<PathBuf, UpdaterError> {
    let executable = if current_exe.exists() {
        strip_windows_verbatim_drive(fs::canonicalize(current_exe).map_err(install_error)?)
    } else {
        normalize_bundle_path(current_exe)
    };
    let macos_dir = executable
        .parent()
        .filter(|dir| dir.file_name().and_then(|n| n.to_str()) == Some("MacOS"))
        .ok_or_else(|| install_error("macOS updates require an installed .app bundle"))?;
    let contents_dir = macos_dir
        .parent()
        .filter(|dir| dir.file_name().and_then(|n| n.to_str()) == Some("Contents"))
        .ok_or_else(|| install_error("macOS updates require an installed .app bundle"))?;
    let bundle = contents_dir
        .parent()
        .filter(|dir| dir.extension().and_then(|ext| ext.to_str()) == Some("app"))
        .ok_or_else(|| install_error("macOS updates require an installed .app bundle"))?;
    Ok(bundle.to_path_buf())
}

/// Computes the deterministic per-installation staging prefix for `installed`.
pub fn stage_prefix(installed: &Path) -> String {
    let normalized = normalize_bundle_path(installed);
    let digest = Sha256::digest(normalized.as_os_str().as_encoded_bytes());
    format!("{STAGE_PREFIX}{}-", hex::encode(&digest[..12]))
}

/// Detects whether an active update reference target name is a valid sibling stage directory name.
pub fn is_valid_active_target_name(installed: &Path, target: &Path) -> bool {
    let mut normal_count = 0usize;
    for comp in target.components() {
        match comp {
            std::path::Component::Normal(_) => normal_count += 1,
            _ => return false,
        }
    }
    normal_count == 1
        && target
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(&stage_prefix(installed)))
}

/// Returns `true` when `path` exists on disk as a real directory (not a symbolic link).
pub fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// Validates that `staged` points to `<parent>/.clipboardx-update-<hash>-<id>/ClipboardX.app`
/// as a real sibling directory beside `installed`.
pub fn validate_stage_path(installed: &Path, staged: &Path) -> Result<(), UpdaterError> {
    let normalized_installed = normalize_bundle_path(installed);
    let normalized_staged = normalize_bundle_path(staged);
    let prefix = stage_prefix(&normalized_installed);
    let stage = normalized_staged.parent().filter(|dir| {
        dir.parent() == normalized_installed.parent()
            && dir
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
    });
    if staged.file_name().is_none_or(|name| name != APP_NAME)
        || stage.is_none_or(|dir| !is_real_directory(dir))
        || !is_real_directory(staged)
    {
        return Err(install_error("invalid macOS update staging path"));
    }
    Ok(())
}

/// Extracts a string value for `key` from an XML `Info.plist` document without invoking OS tools.
pub fn parse_plist_xml_string(xml: &str, key: &str) -> Option<String> {
    let needle = format!("<key>{key}</key>");
    let mut search_from = 0usize;
    while let Some(rel_idx) = xml[search_from..].find(&needle) {
        let after_key = &xml[search_from + rel_idx + needle.len()..];
        let trimmed = after_key.trim_start();
        if let Some(after_open) = trimmed.strip_prefix("<string>")
            && let Some(end_idx) = after_open.find("</string>")
        {
            return Some(unescape_xml_entities(after_open[..end_idx].trim()));
        }
        search_from += rel_idx + needle.len();
    }
    None
}

fn unescape_xml_entities(raw: &str) -> String {
    raw.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Reads a string key from `Contents/Info.plist`, parsing XML plists natively in pure Rust and
/// falling back to `/usr/bin/plutil` when encountering binary `bplist` files on macOS.
pub fn plist_value(info_plist: &Path, key: &str) -> Result<String, UpdaterError> {
    let file = File::open(info_plist).map_err(install_error)?;
    let mut raw = Vec::new();
    file.take(MAX_INFO_PLIST_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(install_error)?;
    if raw.len() as u64 > MAX_INFO_PLIST_BYTES {
        return Err(install_error("Info.plist exceeds maximum allowed size"));
    }

    if !raw.starts_with(b"bplist")
        && let Ok(xml) = std::str::from_utf8(&raw)
        && let Some(val) = parse_plist_xml_string(xml, key)
    {
        return Ok(val);
    }

    if Path::new("/usr/bin/plutil").is_file() {
        let value = run_tool(
            Command::new("/usr/bin/plutil")
                .args(["-extract", key, "raw", "-o", "-"])
                .arg(info_plist),
        )?;
        return Ok(String::from_utf8_lossy(&value).trim().to_owned());
    }

    Err(install_error(format!(
        "missing or unreadable key `{key}` in {}",
        info_plist.display()
    )))
}

/// Verifies bundle directory structure, `CFBundleIdentifier`, and `CFBundleShortVersionString`
/// without invoking external code-signing tools.
pub fn verify_bundle_metadata(bundle: &Path, version: &str) -> Result<(), UpdaterError> {
    if !is_real_directory(bundle) {
        return Err(install_error(
            "update does not contain a ClipboardX app bundle",
        ));
    }
    let info = bundle.join("Contents").join("Info.plist");
    let id = plist_value(&info, "CFBundleIdentifier")?;
    let actual = plist_value(&info, "CFBundleShortVersionString")?;
    if id != BUNDLE_ID
        || actual.trim_start_matches(['v', 'V']) != version.trim_start_matches(['v', 'V'])
    {
        return Err(install_error(
            "macOS update bundle identifier or version does not match",
        ));
    }
    Ok(())
}

/// Parses `TeamIdentifier=<ID>` from `codesign -dv --verbose=2` diagnostic output.
/// Returns `None` for ad-hoc signatures (`TeamIdentifier=not set`) or missing identifiers.
pub fn parse_codesign_team_identifier(codesign_output: &str) -> Option<String> {
    for raw_line in codesign_output.lines() {
        if let Some(rest) = raw_line.trim().strip_prefix("TeamIdentifier=") {
            let team = rest.trim();
            if team.is_empty() || team.eq_ignore_ascii_case("not set") {
                return None;
            }
            return Some(team.to_owned());
        }
    }
    None
}

/// Enforces `TeamIdentifier` continuity across updates: if the currently installed application
/// carries an Apple Developer `TeamIdentifier`, the replacement bundle must carry the exact same
/// `TeamIdentifier` (blocking ad-hoc downgrades and cross-team substitution).
pub fn verify_team_identifier_consistency(
    installed_team: Option<&str>,
    staged_team: Option<&str>,
) -> Result<(), UpdaterError> {
    let normalized_installed = installed_team
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("not set"));
    let normalized_staged = staged_team
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("not set"));

    if let Some(expected_team) = normalized_installed
        && normalized_staged != Some(expected_team)
    {
        return Err(UpdaterError::VerificationFailed);
    }
    Ok(())
}

/// Queries the Apple Developer `TeamIdentifier` of `bundle` via `/usr/bin/codesign -dv --verbose=2`.
pub fn query_codesign_team_identifier(bundle: &Path) -> Result<Option<String>, UpdaterError> {
    let output = Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=2"])
        .arg(bundle)
        .output()
        .map_err(install_error)?;
    if !output.status.success() {
        return Err(install_error(format!(
            "/usr/bin/codesign metadata query failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if let Some(team) = parse_codesign_team_identifier(&stderr) {
        return Ok(Some(team));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_codesign_team_identifier(&stdout))
}

/// Verifies `Info.plist` metadata and runs `/usr/bin/codesign --verify --deep --strict` on `bundle`.
pub fn verify_bundle(bundle: &Path, version: &str) -> Result<(), UpdaterError> {
    verify_bundle_metadata(bundle, version)?;
    run_tool(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(bundle),
    )?;
    Ok(())
}

/// Verifies `staged` against `version` and enforces `TeamIdentifier` consistency against `installed`.
///
/// Fail-closed: if `codesign -dv` fails on either `installed` or `staged`, verification fails
/// instead of silently skipping the `TeamIdentifier` downgrade check. Legitimate ad-hoc bundles
/// exit 0 with `TeamIdentifier=not set` and resolve cleanly to `Ok(None)`.
pub fn verify_staged_bundle_for_install(
    installed: &Path,
    staged: &Path,
    version: &str,
) -> Result<(), UpdaterError> {
    verify_bundle(staged, version)?;
    let installed_team = query_codesign_team_identifier(installed)?;
    let staged_team = query_codesign_team_identifier(staged)?;
    verify_team_identifier_consistency(installed_team.as_deref(), staged_team.as_deref())
}

/// Audits an extracted bundle directory tree (including outputs from `/usr/bin/ditto`) against
/// entry-count bombs, total byte ceilings, and symbolic links escaping `stage_dir`.
pub fn audit_extracted_bundle_tree(
    stage_dir: &Path,
    max_entries: usize,
    max_total_bytes: u64,
) -> Result<(), UpdaterError> {
    let canonical_root = fs::canonicalize(stage_dir).map_err(install_error)?;
    let mut stack = vec![stage_dir.to_path_buf()];
    let mut entries = 0usize;
    let mut total_bytes = 0u64;

    while let Some(dir) = stack.pop() {
        for entry_res in fs::read_dir(&dir).map_err(install_error)? {
            let entry = entry_res.map_err(install_error)?;
            entries = entries.saturating_add(1);
            if entries > max_entries {
                return Err(install_error(format!(
                    "extracted bundle exceeds entry limit ({entries} > {max_entries})"
                )));
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(install_error)?;
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).map_err(install_error)?;
                if target.is_absolute() {
                    return Err(install_error(
                        "absolute symbolic links are forbidden inside macOS update bundle",
                    ));
                }
                let parent = path.parent().unwrap_or(stage_dir);
                let resolved = fs::canonicalize(parent.join(&target)).map_err(|_| {
                    install_error("dangling or escaping symbolic link inside macOS update bundle")
                })?;
                if !resolved.starts_with(&canonical_root) {
                    return Err(install_error(
                        "symbolic link escapes macOS update staging directory",
                    ));
                }
            } else if meta.is_dir() {
                stack.push(path);
            } else {
                total_bytes = total_bytes.saturating_add(meta.len());
                if total_bytes > max_total_bytes {
                    return Err(install_error(format!(
                        "extracted bundle exceeds size limit ({total_bytes} > {max_total_bytes})"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Extracts a verified `.app` bundle ZIP archive into `stage_dir`, using `/usr/bin/ditto` when
/// available on macOS to preserve extended metadata, or bounded `ZipArchive` extraction otherwise.
pub(crate) fn extract_bundle_archive(archive: &Path, stage_dir: &Path) -> Result<(), UpdaterError> {
    let max_total_bytes = MAX_EXTRACTED_BINARY_BYTES.saturating_mul(2);
    if Path::new("/usr/bin/ditto").is_file() {
        run_tool(
            Command::new("/usr/bin/ditto")
                .args(["-x", "-k"])
                .arg(archive)
                .arg(stage_dir),
        )?;
        audit_extracted_bundle_tree(stage_dir, MAX_BUNDLE_ARCHIVE_ENTRIES, max_total_bytes)?;
        return Ok(());
    }

    extract_bundle_zip_fallback(
        archive,
        stage_dir,
        MAX_BUNDLE_ARCHIVE_ENTRIES,
        max_total_bytes,
    )
}

fn extract_bundle_zip_fallback(
    archive: &Path,
    stage_dir: &Path,
    max_entries: usize,
    max_total_bytes: u64,
) -> Result<(), UpdaterError> {
    let file = File::open(archive).map_err(install_error)?;
    let mut zip = ZipArchive::new(file).map_err(install_error)?;
    if zip.len() > max_entries {
        return Err(install_error(format!(
            "bundle archive entry count exceeds limit ({} > {max_entries})",
            zip.len()
        )));
    }

    let mut total_written = 0u64;
    for idx in 0..zip.len() {
        let entry = zip.by_index(idx).map_err(install_error)?;
        if entry.is_symlink() {
            return Err(install_error(
                "symbolic links are forbidden in fallback bundle extraction",
            ));
        }
        let Some(rel_path) = entry.enclosed_name() else {
            return Err(install_error("forbidden path traversal in bundle archive"));
        };
        let dest = stage_dir.join(&rel_path);
        if entry.is_dir() {
            fs::create_dir_all(&dest).map_err(install_error)?;
        } else {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(install_error)?;
            }
            let unix_mode = entry.unix_mode();
            let mut out = File::create(&dest).map_err(install_error)?;
            let remaining = max_total_bytes.saturating_sub(total_written);
            let mut limited = entry.take(remaining.saturating_add(1));
            let copied = io::copy(&mut limited, &mut out).map_err(install_error)?;
            total_written = total_written.saturating_add(copied);
            if total_written > max_total_bytes {
                drop(out);
                return Err(install_error("extracted bundle exceeds maximum size limit"));
            }
            drop(out);
            #[cfg(unix)]
            if let Some(mode) = unix_mode {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(mode & 0o777));
            }
            #[cfg(not(unix))]
            let _ = unix_mode;
        }
    }
    Ok(())
}

fn run_tool(command: &mut Command) -> Result<Vec<u8>, UpdaterError> {
    let output = command.output().map_err(install_error)?;
    if !output.status.success() {
        return Err(install_error(format!(
            "{} failed: {}",
            command.get_program().to_string_lossy(),
            String::from_utf8_lossy(&output.stderr).trim(),
        )));
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;

    fn make_verify_test_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "cbx-macos-verify-{tag}-{}-{nanos}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        assert!(fs::create_dir_all(&dir).is_ok());
        dir
    }

    #[test]
    fn detects_app_translocation_and_resolves_enclosing_bundle() {
        assert!(is_app_translocated(Path::new(
            "/private/var/folders/xx/abc/T/AppTranslocation/1234-5678/d/ClipboardX.app/Contents/MacOS/ClipboardX"
        )));
        assert!(!is_app_translocated(Path::new(
            "/Applications/ClipboardX.app/Contents/MacOS/ClipboardX"
        )));

        let resolved = installed_bundle(Path::new(
            "/Applications/ClipboardX.app/Contents/MacOS/ClipboardX",
        ));
        assert_eq!(
            resolved.ok(),
            Some(PathBuf::from("/Applications/ClipboardX.app"))
        );

        assert!(installed_bundle(Path::new("/usr/local/bin/clipboardx")).is_err());
    }

    #[test]
    fn parses_xml_info_plist_and_verifies_bundle_metadata() {
        let root = make_verify_test_dir("plist");
        let bundle = root.join(APP_NAME);
        let contents = bundle.join("Contents");
        assert!(fs::create_dir_all(contents.join("MacOS")).is_ok());
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.clipboardx.app</string>
<key>CFBundleShortVersionString</key><string>v1.4.2</string>
</dict></plist>"#;
        assert!(fs::write(contents.join("Info.plist"), xml).is_ok());

        assert!(verify_bundle_metadata(&bundle, "1.4.2").is_ok());
        assert!(verify_bundle_metadata(&bundle, "v1.4.2").is_ok());
        assert!(verify_bundle_metadata(&bundle, "1.4.3").is_err());

        let wrong_id = xml.replace("dev.clipboardx.app", "com.evil.other");
        assert!(fs::write(contents.join("Info.plist"), wrong_id).is_ok());
        assert!(verify_bundle_metadata(&bundle, "1.4.2").is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn enforces_codesign_team_identifier_continuity_gate() {
        let signed_stderr = "Executable=/Applications/ClipboardX.app/Contents/MacOS/ClipboardX\nIdentifier=dev.clipboardx.app\nTeamIdentifier=ABCDE12345\n";
        let adhoc_stderr =
            "Identifier=dev.clipboardx.app\nSignature=adhoc\nTeamIdentifier=not set\n";

        assert_eq!(
            parse_codesign_team_identifier(signed_stderr).as_deref(),
            Some("ABCDE12345")
        );
        assert_eq!(parse_codesign_team_identifier(adhoc_stderr), None);

        // Matching developer TeamIdentifier passes.
        assert!(verify_team_identifier_consistency(Some("ABCDE12345"), Some("ABCDE12345")).is_ok());

        // Cross-team replacement or downgrade from signed to ad-hoc is strictly blocked.
        assert!(matches!(
            verify_team_identifier_consistency(Some("ABCDE12345"), Some("ZZZZZ99999")),
            Err(UpdaterError::VerificationFailed)
        ));
        assert!(matches!(
            verify_team_identifier_consistency(Some("ABCDE12345"), None),
            Err(UpdaterError::VerificationFailed)
        ));
        assert!(matches!(
            verify_team_identifier_consistency(Some("ABCDE12345"), Some("not set")),
            Err(UpdaterError::VerificationFailed)
        ));

        // Local ad-hoc installations accept ad-hoc or upgraded developer-signed bundles.
        assert!(verify_team_identifier_consistency(None, None).is_ok());
        assert!(verify_team_identifier_consistency(None, Some("ABCDE12345")).is_ok());
    }

    #[test]
    fn validates_stage_paths_active_names_and_fallback_zip_extraction() {
        let root = make_verify_test_dir("stage");
        let installed = root.join("ClipboardX.app");
        assert!(fs::create_dir_all(&installed).is_ok());

        let stage_dir_name = format!("{}100-200", stage_prefix(&installed));
        assert!(is_valid_active_target_name(
            &installed,
            Path::new(&stage_dir_name)
        ));
        assert!(!is_valid_active_target_name(
            &installed,
            Path::new("../escape")
        ));
        assert!(!is_valid_active_target_name(
            &installed,
            Path::new("unrelated")
        ));

        let stage_dir = root.join(&stage_dir_name);
        assert!(fs::create_dir_all(&stage_dir).is_ok());
        let zip_path = root.join("bundle.zip");
        if let Ok(f) = File::create(&zip_path) {
            let mut zw = ZipWriter::new(f);
            let opts = SimpleFileOptions::default();
            assert!(
                zw.start_file("ClipboardX.app/Contents/Info.plist", opts)
                    .is_ok()
            );
            assert!(
                zw.write_all(
                    b"<plist><dict><key>CFBundleIdentifier</key><string>dev.clipboardx.app</string><key>CFBundleShortVersionString</key><string>2.0.0</string></dict></plist>"
                )
                .is_ok()
            );
            assert!(zw.finish().is_ok());
        }

        assert!(extract_bundle_zip_fallback(&zip_path, &stage_dir, 64, 1024 * 1024).is_ok());
        let staged_app = stage_dir.join(APP_NAME);
        assert!(validate_stage_path(&installed, &staged_app).is_ok());
        assert!(verify_bundle_metadata(&staged_app, "2.0.0").is_ok());
        assert!(validate_stage_path(&installed, &root.join("other/ClipboardX.app")).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn counterexample_audit_extracted_bundle_tree_rejects_oversized_and_entry_flood() {
        let root = std::env::temp_dir().join(format!(
            "cbx_bundle_audit_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = fs::remove_dir_all(&root);
        assert!(fs::create_dir_all(root.join("ClipboardX.app/Contents")).is_ok());
        assert!(fs::write(root.join("ClipboardX.app/Contents/bin"), vec![0u8; 512]).is_ok());

        assert!(audit_extracted_bundle_tree(&root, 16, 1024).is_ok());
        assert!(audit_extracted_bundle_tree(&root, 16, 100).is_err());
        assert!(audit_extracted_bundle_tree(&root, 1, 1024).is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
