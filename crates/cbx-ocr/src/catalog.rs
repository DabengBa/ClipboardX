//! Signed OCR plugin catalog verification, bounded streaming downloads, and archive helpers.

use std::fs::{self, File};
use std::io::Read;
#[cfg(any(feature = "network", test))]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(feature = "network")]
use std::time::Duration;

use cbx_model::OcrError;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};
#[cfg(feature = "network")]
use ureq::tls::{RootCerts, TlsConfig};
#[cfg(feature = "network")]
use ureq::{Agent, Error as UreqError, Proxy};

use crate::plugin::{ChildCommandConfigurator, apply_default_background_flags};

/// Official Ed25519 verifying key (32-byte hex) for signed OCR plugin manifests.
pub const DEFAULT_OCR_MANIFEST_PUBLIC_KEY_HEX: &str =
    "ecc85dfdfcafe953e81df29f703af4a11143afeaefbc3a88b19664188bfb7079";

pub(crate) const RAPIDOCR_PLUGIN_ID: &str = "rapidocr.onnx";
pub(crate) const RAPIDOCR_RELEASE_VERSION: &str = "0.2.0";
#[cfg(any(feature = "network", test))]
pub(crate) const RAPIDOCR_WIN_V020_SHA256: &str =
    "7ad9b283d03436c6cd0296723188699299cb4e5cf9140b410c59543aa5793c40";
#[cfg(any(feature = "network", test))]
const RAPIDOCR_UPSTREAM_WIN_URL: &str =
    "https://github.com/hiroi-sora/RapidOCR-json/releases/download/v0.2.0/RapidOCR-json_v0.2.0.7z";
#[cfg(any(feature = "network", test))]
pub(crate) const RAPIDOCR_MIRROR_URLS: &[&str] = &[
    RAPIDOCR_UPSTREAM_WIN_URL,
    "https://gh-proxy.org/https://github.com/hiroi-sora/RapidOCR-json/releases/download/v0.2.0/RapidOCR-json_v0.2.0.7z",
    "https://ghfast.top/https://github.com/hiroi-sora/RapidOCR-json/releases/download/v0.2.0/RapidOCR-json_v0.2.0.7z",
];

#[cfg(feature = "network")]
pub(crate) const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const MAX_PLUGIN_MANIFEST_BYTES: u64 = 1024 * 1024;

#[cfg(any(feature = "network", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RapidOcrDownloadSource {
    pub url: String,
    pub expected_sha256: String,
}

/// Builds the deterministic canonical byte payload signed with Ed25519 for a remote OCR plugin asset.
pub fn canonical_ocr_plugin_signing_bytes(
    plugin_id: &str,
    version: &str,
    platform_key: &str,
    sha256_hex: &str,
) -> Vec<u8> {
    format!(
        "clipboardx-ocr-plugin-v1:{}:{}:{}:{}",
        plugin_id.trim(),
        version.trim(),
        platform_key.trim(),
        sha256_hex.trim().to_ascii_lowercase()
    )
    .into_bytes()
}

/// Verifies an Ed25519 detached signature over `message` for an OCR plugin manifest entry.
pub fn verify_ocr_manifest_ed25519_hex(
    verifying_key_hex: &str,
    message: &[u8],
    signature_hex: &str,
) -> Result<(), OcrError> {
    let key_bytes = hex::decode(verifying_key_hex.trim()).map_err(|_| {
        OcrError::PluginInvalid("invalid OCR manifest verifying key hex".to_owned())
    })?;
    let key_array: [u8; 32] = key_bytes.try_into().map_err(|_| {
        OcrError::PluginInvalid("OCR manifest verifying key must be 32 bytes".to_owned())
    })?;
    let verifying_key = VerifyingKey::from_bytes(&key_array).map_err(|_| {
        OcrError::PluginInvalid("malformed Ed25519 OCR manifest public key".to_owned())
    })?;

    let sig_bytes = hex::decode(signature_hex.trim())
        .map_err(|_| OcrError::PluginInvalid("invalid OCR manifest signature hex".to_owned()))?;
    let sig_array: [u8; 64] = sig_bytes.try_into().map_err(|_| {
        OcrError::PluginInvalid("OCR manifest Ed25519 signature must be 64 bytes".to_owned())
    })?;
    let signature = Signature::from_bytes(&sig_array);

    verifying_key.verify(message, &signature).map_err(|_| {
        OcrError::PluginInvalid("OCR plugin manifest Ed25519 signature mismatch".to_owned())
    })
}

#[cfg(feature = "network")]
pub(crate) fn parse_and_verify_manifest_asset(
    raw: &[u8],
    target_key: &str,
    verifying_key_hex: Option<&str>,
    require_signature: bool,
    enforce_https_asset: bool,
) -> Result<(String, String), OcrError> {
    let manifest_json: serde_json::Value = serde_json::from_slice(raw)
        .map_err(|err| OcrError::PluginInvalid(format!("invalid rapidocr manifest JSON: {err}")))?;
    let plugin_id = manifest_json
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(RAPIDOCR_PLUGIN_ID);
    let version = manifest_json
        .get("version")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(RAPIDOCR_RELEASE_VERSION);

    let asset = manifest_json
        .get("platforms")
        .and_then(|p| p.get(target_key))
        .ok_or_else(|| {
            OcrError::PluginInvalid(format!("no rapidocr package for platform {target_key}"))
        })?;
    let url = asset
        .get("url")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| OcrError::PluginInvalid("manifest missing asset url".to_owned()))?;
    if enforce_https_asset {
        validate_https_url(url, "remote OCR plugin asset")?;
    }
    let sha256 = asset
        .get("sha256")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| OcrError::PluginInvalid("manifest missing asset sha256".to_owned()))?;
    validate_sha256_hex(sha256)?;

    let sig_opt = asset
        .get("signature_hex")
        .or_else(|| asset.get("signature"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty());

    if require_signature || sig_opt.is_some() {
        let signature_hex = sig_opt.ok_or_else(|| {
            OcrError::PluginInvalid("signed OCR manifest is missing asset signature_hex".to_owned())
        })?;
        let key_hex = verifying_key_hex.unwrap_or(DEFAULT_OCR_MANIFEST_PUBLIC_KEY_HEX);
        let msg = canonical_ocr_plugin_signing_bytes(plugin_id, version, target_key, sha256);
        verify_ocr_manifest_ed25519_hex(key_hex, &msg, signature_hex)?;
    }

    Ok((url.trim().to_owned(), sha256.trim().to_owned()))
}

#[cfg(any(feature = "network", test))]
pub(crate) fn validate_https_url<'a>(url: &'a str, context: &str) -> Result<&'a str, OcrError> {
    let trimmed = url.trim();
    if !trimmed.to_ascii_lowercase().starts_with("https://") {
        return Err(OcrError::PluginInvalid(format!(
            "{context} requires https:// URL"
        )));
    }
    Ok(trimmed)
}

#[cfg(any(feature = "network", test))]
pub(crate) fn validate_sha256_hex(expected_sha256: &str) -> Result<&str, OcrError> {
    let expected = expected_sha256.trim();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(OcrError::PluginInvalid(
            "remote plugin installation requires a valid 64-char SHA-256 checksum".to_owned(),
        ));
    }
    Ok(expected)
}

#[cfg(any(feature = "network", test))]
pub(crate) fn resolve_rapidocr_download_sources(
    custom_url: Option<&str>,
    custom_sha256: Option<&str>,
) -> Result<Vec<RapidOcrDownloadSource>, OcrError> {
    let mut sources = Vec::with_capacity(RAPIDOCR_MIRROR_URLS.len() + 1);

    if let Some(url) = custom_url.map(str::trim).filter(|s| !s.is_empty()) {
        let safe_url = validate_https_url(url, "CLIPBOARDX_RAPIDOCR_URL")?;
        let expected_sha256 = match custom_sha256.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sha) => validate_sha256_hex(sha)?.to_owned(),
            None => RAPIDOCR_WIN_V020_SHA256.to_owned(),
        };
        sources.push(RapidOcrDownloadSource {
            url: safe_url.to_owned(),
            expected_sha256,
        });
    }

    for url in RAPIDOCR_MIRROR_URLS {
        sources.push(RapidOcrDownloadSource {
            url: (*url).to_owned(),
            expected_sha256: RAPIDOCR_WIN_V020_SHA256.to_owned(),
        });
    }

    Ok(sources)
}

#[cfg(any(feature = "network", test))]
pub(crate) fn verify_downloaded_rapidocr_archive(
    archive_path: &Path,
    expected_sha256: &str,
) -> Result<(), OcrError> {
    if let Err(err) = verify_file_sha256(archive_path, expected_sha256) {
        let _ = fs::remove_file(archive_path);
        return Err(err);
    }
    if !(is_7z_archive(archive_path)? || is_zip_archive(archive_path)?) {
        let _ = fs::remove_file(archive_path);
        return Err(OcrError::PluginInvalid(
            "unexpected non-archive response after download".to_owned(),
        ));
    }
    Ok(())
}

pub(crate) fn read_file_with_limit(path: &Path, max_bytes: u64) -> Result<Vec<u8>, OcrError> {
    let file = File::open(path)
        .map_err(|err| OcrError::PluginInvalid(format!("open file failed: {err}")))?;
    let mut raw = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|err| OcrError::PluginInvalid(format!("read file failed: {err}")))?;
    if raw.len() as u64 > max_bytes {
        return Err(OcrError::PluginInvalid(format!(
            "file exceeds maximum size ({max_bytes} bytes)"
        )));
    }
    Ok(raw)
}

/// Streams `path` through SHA-256 and returns the lowercase hexadecimal digest.
pub fn compute_file_sha256_hex(path: &Path) -> Result<String, OcrError> {
    let mut file = File::open(path)
        .map_err(|err| OcrError::PluginInvalid(format!("open file for sha256 failed: {err}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf).map_err(|err| {
            OcrError::PluginInvalid(format!("read file for sha256 failed: {err}"))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub(crate) fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), OcrError> {
    let actual = compute_file_sha256_hex(path)?;
    if !actual.eq_ignore_ascii_case(expected_hex.trim()) {
        return Err(OcrError::PluginInvalid(format!(
            "SHA-256 mismatch: expected {}, got {actual}",
            expected_hex.trim()
        )));
    }
    Ok(())
}

pub(crate) fn validate_plugin_id(id: &str) -> Result<(), OcrError> {
    let valid = !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    if !valid {
        return Err(OcrError::PluginInvalid(format!("invalid plugin id: {id}")));
    }
    Ok(())
}

#[cfg(feature = "network")]
pub(crate) fn build_http_agent(
    connect_timeout: Duration,
    total_timeout: Duration,
    user_agent: Option<&str>,
    https_only: bool,
) -> Agent {
    let tls_config = TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    let proxy = if https_only {
        Proxy::try_from_env()
    } else {
        None
    };
    let mut builder = Agent::config_builder()
        .https_only(https_only)
        .timeout_connect(Some(connect_timeout))
        .timeout_global(Some(total_timeout))
        .tls_config(tls_config)
        .proxy(proxy);
    if let Some(ua) = user_agent {
        builder = builder.user_agent(ua);
    }
    builder.build().into()
}

#[cfg(any(feature = "network", test))]
pub(crate) fn copy_limited_download_stream<R: Read>(
    reader: &mut R,
    content_length: Option<u64>,
    dest: &Path,
    max_bytes: u64,
    expected_sha256: Option<&str>,
    on_progress: &mut impl FnMut(u64, Option<u64>, &'static str),
) -> Result<u64, String> {
    if let Some(total) = content_length
        && total > max_bytes
    {
        let _ = fs::remove_file(dest);
        return Err(format!(
            "download exceeds maximum size limit ({total} > {max_bytes} bytes)"
        ));
    }

    let mut out = File::create(dest).map_err(|err| format!("create temp archive: {err}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    let mut downloaded = 0u64;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(err) => {
                drop(out);
                let _ = fs::remove_file(dest);
                return Err(format!("read download stream failed: {err}"));
            }
        };
        if n == 0 {
            break;
        }
        let next_total = downloaded.saturating_add(n as u64);
        if next_total > max_bytes {
            drop(out);
            let _ = fs::remove_file(dest);
            return Err(format!(
                "download stream exceeds maximum size limit ({max_bytes} bytes)"
            ));
        }
        hasher.update(&buf[..n]);
        if let Err(err) = out.write_all(&buf[..n]) {
            drop(out);
            let _ = fs::remove_file(dest);
            return Err(format!("write temp archive: {err}"));
        }
        downloaded = next_total;
        on_progress(downloaded, content_length, "downloading");
    }
    if let Err(err) = out.flush() {
        drop(out);
        let _ = fs::remove_file(dest);
        return Err(format!("flush temp archive: {err}"));
    }
    drop(out);

    if let Some(expected) = expected_sha256 {
        let actual = hex::encode(hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            let _ = fs::remove_file(dest);
            return Err(format!(
                "streaming SHA-256 mismatch: expected {}, got {actual}",
                expected.trim()
            ));
        }
    }

    Ok(downloaded)
}

#[cfg(feature = "network")]
pub(crate) fn stream_download_to_file(
    agent: &Agent,
    url: &str,
    dest: &Path,
    expected_sha256: &str,
    on_progress: &mut impl FnMut(u64, Option<u64>, &'static str),
) -> Result<u64, String> {
    let mut resp = agent.get(url).call().map_err(|err| match err {
        UreqError::StatusCode(code) => format!("HTTP {code} from {url}"),
        other => format!("request {url} failed: {other}"),
    })?;
    let total_bytes = resp.body().content_length();
    let mut reader = resp.body_mut().as_reader();
    copy_limited_download_stream(
        &mut reader,
        total_bytes,
        dest,
        MAX_DOWNLOAD_BYTES,
        Some(expected_sha256),
        on_progress,
    )
}

fn read_magic_header(path: &Path) -> Result<[u8; 6], OcrError> {
    let mut f = File::open(path)
        .map_err(|err| OcrError::PluginInvalid(format!("open archive header failed: {err}")))?;
    let mut header = [0u8; 6];
    let n = f
        .read(&mut header)
        .map_err(|err| OcrError::PluginInvalid(format!("read archive header failed: {err}")))?;
    if n < 4 {
        return Ok([0u8; 6]);
    }
    Ok(header)
}

pub(crate) fn is_7z_archive(path: &Path) -> Result<bool, OcrError> {
    Ok(read_magic_header(path)? == [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C])
}

#[cfg(any(feature = "network", test))]
pub(crate) fn is_zip_archive(path: &Path) -> Result<bool, OcrError> {
    let h = read_magic_header(path)?;
    Ok(h[0] == b'P' && h[1] == b'K')
}

/// Extracts a `.7z` archive using built-in `tar` (libarchive) or `7z` if available.
pub(crate) fn extract_7z_via_system_tool(
    archive_path: &Path,
    dest_dir: &Path,
    configurator: Option<&ChildCommandConfigurator>,
) -> Result<(), OcrError> {
    let mut tar_cmd = Command::new("tar");
    tar_cmd
        .arg("-xf")
        .arg(archive_path)
        .arg("-C")
        .arg(dest_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    apply_default_background_flags(&mut tar_cmd, configurator);

    if let Ok(output) = tar_cmd.output()
        && output.status.success()
    {
        return Ok(());
    }

    let candidates: &[&str] = &[
        "7z",
        "7za",
        r"C:\Program Files\7-Zip\7z.exe",
        r"C:\Program Files (x86)\7-Zip\7z.exe",
    ];
    for bin in candidates {
        let mut cmd = Command::new(bin);
        cmd.arg("x")
            .arg("-y")
            .arg(format!("-o{}", dest_dir.display()))
            .arg(archive_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        apply_default_background_flags(&mut cmd, configurator);
        if let Ok(status) = cmd.status()
            && status.success()
        {
            return Ok(());
        }
    }

    Err(OcrError::PluginInvalid(
        "failed to extract .7z archive: ensure tar or 7-Zip is available".to_owned(),
    ))
}

pub(crate) fn find_file_recursive(
    dir: &Path,
    file_name: &str,
    max_depth: usize,
) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(file_name))
        {
            return Some(path);
        } else if path.is_dir() && max_depth > 0 {
            subdirs.push(path);
        }
    }
    for sub in subdirs {
        if let Some(found) = find_file_recursive(&sub, file_name, max_depth - 1) {
            return Some(found);
        }
    }
    None
}
