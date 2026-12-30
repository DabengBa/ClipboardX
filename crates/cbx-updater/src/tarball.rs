//! Safe streaming `.tar.gz` extraction of the `clipboardx` executable for writable Linux
//! tarball installations.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};

use cbx_domain::UpdaterError;
use flate2::bufread::GzDecoder;

use crate::installer::{
    MAX_EXTRACTED_BINARY_BYTES, ensure_executable_permissions, next_temp_id, sanitize_tag,
};

const TAR_BLOCK_SIZE: usize = 512;
const MAX_END_BLOCKS: usize = 1024 * 1024 / TAR_BLOCK_SIZE;
const MAX_TAR_ENTRIES: usize = 256;
const MAX_TAR_METADATA_BYTES: usize = 64 * 1024;
const MAX_TOTAL_EXTRACTED_BYTES: u64 = MAX_EXTRACTED_BINARY_BYTES.saturating_mul(2);

/// Stages `binary_name` from a verified `.tar.gz` archive into a fresh `staged-tar-*` directory
/// under `staging_dir`, enforcing checksum, path-traversal, symlink, and extraction-bomb guards
/// before granting executable permissions. Returns `(staging_root, staged_binary)`.
pub(crate) fn stage_tarball_binary(
    artifact_path: &Path,
    staging_dir: &Path,
    version: &str,
    binary_name: &str,
) -> Result<(PathBuf, PathBuf), UpdaterError> {
    stage_tarball_binary_with_limit(
        artifact_path,
        staging_dir,
        version,
        binary_name,
        MAX_EXTRACTED_BINARY_BYTES,
    )
}

fn stage_tarball_binary_with_limit(
    artifact_path: &Path,
    staging_dir: &Path,
    version: &str,
    binary_name: &str,
    max_single_bytes: u64,
) -> Result<(PathBuf, PathBuf), UpdaterError> {
    if !is_gzip_archive(artifact_path)? {
        return Err(UpdaterError::install(
            "expected a .tar.gz release archive for tarball update".to_owned(),
        ));
    }

    fs::create_dir_all(staging_dir).map_err(|err| UpdaterError::install(err.to_string()))?;
    let (pid, seq) = next_temp_id();
    let staging_root =
        staging_dir.join(format!("staged-tar-{}-{pid}-{seq}", sanitize_tag(version)));
    fs::create_dir(&staging_root).map_err(|err| UpdaterError::install(err.to_string()))?;

    let binary_dest = staging_root.join(binary_name);
    let staged =
        extract_binary_from_tar_gz(artifact_path, binary_name, &binary_dest, max_single_bytes)
            .and_then(|()| ensure_executable_permissions(&binary_dest, None));
    if let Err(err) = staged {
        let _ = fs::remove_dir_all(&staging_root);
        return Err(err);
    }
    Ok((staging_root, binary_dest))
}

/// Returns `true` when `path` starts with the standard gzip two-byte header (`0x1f 0x8b`).
pub(crate) fn is_gzip_archive(path: &Path) -> Result<bool, UpdaterError> {
    let mut file = File::open(path).map_err(|err| UpdaterError::install(err.to_string()))?;
    let mut magic = [0u8; 2];
    let n = file
        .read(&mut magic)
        .map_err(|err| UpdaterError::install(err.to_string()))?;
    Ok(n == 2 && magic == [0x1f, 0x8b])
}

fn extract_binary_from_tar_gz(
    archive_path: &Path,
    binary_name: &str,
    binary_dest: &Path,
    max_single_bytes: u64,
) -> Result<(), UpdaterError> {
    let file = File::open(archive_path).map_err(|err| UpdaterError::install(err.to_string()))?;
    let mut reader = GzDecoder::new(BufReader::new(file));

    let mut found = false;
    let mut total_extracted: u64 = 0;
    let mut entries_seen: usize = 0;
    let mut pending_long_name: Option<String> = None;
    let mut header = [0u8; TAR_BLOCK_SIZE];

    loop {
        if !read_tar_header_block(&mut reader, &mut header)? {
            return Err(UpdaterError::install("missing tar end marker".to_owned()));
        }
        if header.iter().all(|&b| b == 0) {
            if pending_long_name.is_some() {
                return Err(UpdaterError::install("missing named tar entry".to_owned()));
            }
            verify_archive_end(reader)?;
            break;
        }
        entries_seen = entries_seen.saturating_add(1);
        if entries_seen > MAX_TAR_ENTRIES {
            return Err(UpdaterError::install(
                "release tarball exceeds maximum permitted entry count".to_owned(),
            ));
        }

        verify_tar_header_checksum(&header)?;
        let size = parse_tar_octal(&header[124..136])?;
        let typeflag = header[156];
        let padded_size = round_up_tar_block(size)?;
        total_extracted = total_extracted.saturating_add(size);
        if total_extracted > MAX_TOTAL_EXTRACTED_BYTES {
            return Err(UpdaterError::install(
                "release tarball exceeds total extraction budget".to_owned(),
            ));
        }

        match typeflag {
            // GNU LongName (`L`) supplies the full path for the immediately following entry.
            b'L' => {
                let bytes = read_bounded_metadata(&mut reader, size, padded_size)?;
                let raw_name = trim_nul_bytes(&bytes);
                let name = std::str::from_utf8(raw_name).map_err(|_| {
                    UpdaterError::install("invalid UTF-8 filename in release tarball".to_owned())
                })?;
                pending_long_name = Some(name.to_owned());
                continue;
            }
            // PAX extended header (`x` / `g`) — extract optional `path=` record safely.
            b'x' | b'g' => {
                let bytes = read_bounded_metadata(&mut reader, size, padded_size)?;
                if typeflag == b'x'
                    && let Some(pax_path) = parse_pax_path_record(&bytes)
                {
                    pending_long_name = Some(pax_path);
                }
                continue;
            }
            // Explicit security reject for symlinks, hardlinks, FIFOs, and device nodes.
            b'1' | b'2' | b'3' | b'4' | b'6' => {
                return Err(UpdaterError::install(
                    "release tarball contains forbidden link or device entry".to_owned(),
                ));
            }
            // Directory entries are permitted only when their relative path is traversal-free.
            b'5' => {
                let entry_path = resolve_tar_entry_path(&header, pending_long_name.take())?;
                validate_safe_tar_path(&entry_path)?;
                discard_exact(&mut reader, padded_size)?;
                continue;
            }
            // Regular file (`0` or NUL).
            0 | b'0' => {}
            other => {
                return Err(UpdaterError::install(format!(
                    "release tarball contains unsupported entry type 0x{other:02x}"
                )));
            }
        }

        let entry_path = resolve_tar_entry_path(&header, pending_long_name.take())?;
        let leaf_name = validate_safe_tar_path(&entry_path)?;

        let dest_slot = if leaf_name == binary_name {
            if found {
                return Err(UpdaterError::install(format!(
                    "duplicate `{binary_name}` entry in release tarball"
                )));
            }
            found = true;
            Some(binary_dest)
        } else {
            None
        };

        if let Some(dest) = dest_slot {
            if size == 0 {
                return Err(UpdaterError::install(format!(
                    "release tarball entry `{leaf_name}` is empty"
                )));
            }
            if size > max_single_bytes {
                return Err(UpdaterError::install(format!(
                    "release tarball entry `{leaf_name}` exceeds maximum permitted size"
                )));
            }
            copy_exact_to_file(&mut reader, dest, size)?;
            let mut padding = [0; TAR_BLOCK_SIZE];
            let pad = (padded_size - size) as usize;
            reader
                .read_exact(&mut padding[..pad])
                .map_err(|err| UpdaterError::install(err.to_string()))?;
            if padding.iter().any(|&b| b != 0) {
                return Err(UpdaterError::install(
                    "invalid executable padding".to_owned(),
                ));
            }
        } else {
            discard_exact(&mut reader, padded_size)?;
        }
    }

    if !found {
        return Err(UpdaterError::install(format!(
            "release tarball is missing `{binary_name}`"
        )));
    }
    Ok(())
}

/// Consume aligned zero padding through the gzip checksum before publishing any file.
fn verify_archive_end<R: BufRead>(mut reader: GzDecoder<R>) -> Result<(), UpdaterError> {
    let mut block = [0; TAR_BLOCK_SIZE];
    let mut blocks = 1;
    while read_tar_header_block(&mut reader, &mut block)? {
        blocks += 1;
        if blocks > MAX_END_BLOCKS || block.iter().any(|&byte| byte != 0) {
            return Err(UpdaterError::install("invalid tar end padding".to_owned()));
        }
    }
    let mut source = reader.into_inner();
    let trailing = source
        .fill_buf()
        .map_err(|err| UpdaterError::install(err.to_string()))?;
    if blocks < 2 || !trailing.is_empty() {
        return Err(UpdaterError::install(
            "invalid release archive ending".to_owned(),
        ));
    }
    Ok(())
}

fn read_tar_header_block<R: Read>(
    reader: &mut R,
    buf: &mut [u8; TAR_BLOCK_SIZE],
) -> Result<bool, UpdaterError> {
    let mut filled = 0usize;
    while filled < TAR_BLOCK_SIZE {
        let n = reader.read(&mut buf[filled..]).map_err(|err| {
            UpdaterError::install(format!("failed to read release tarball: {err}"))
        })?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(UpdaterError::install(
                "truncated tar header in release archive".to_owned(),
            ));
        }
        filled += n;
    }
    Ok(true)
}

fn verify_tar_header_checksum(header: &[u8; TAR_BLOCK_SIZE]) -> Result<(), UpdaterError> {
    let expected = parse_tar_octal(&header[148..156])?;
    let mut unsigned_sum: u64 = 0;
    for (idx, &byte) in header.iter().enumerate() {
        let contribution = if (148..156).contains(&idx) {
            u64::from(b' ')
        } else {
            u64::from(byte)
        };
        unsigned_sum = unsigned_sum.saturating_add(contribution);
    }
    if unsigned_sum != expected {
        return Err(UpdaterError::install(
            "invalid tar header checksum in release archive".to_owned(),
        ));
    }
    Ok(())
}

fn parse_tar_octal(field: &[u8]) -> Result<u64, UpdaterError> {
    let trimmed = field
        .iter()
        .copied()
        .take_while(|&b| b != 0)
        .collect::<Vec<u8>>();
    let s = std::str::from_utf8(&trimmed)
        .map_err(|_| UpdaterError::install("non-UTF-8 numeric field in tar header".to_owned()))?
        .trim();
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8)
        .map_err(|_| UpdaterError::install(format!("invalid octal field `{s}` in tar header")))
}

fn round_up_tar_block(size: u64) -> Result<u64, UpdaterError> {
    let rem = size % (TAR_BLOCK_SIZE as u64);
    if rem == 0 {
        Ok(size)
    } else {
        size.checked_add((TAR_BLOCK_SIZE as u64) - rem)
            .ok_or_else(|| UpdaterError::install("tar entry size overflow".to_owned()))
    }
}

fn read_bounded_metadata<R: Read>(
    reader: &mut R,
    size: u64,
    padded_size: u64,
) -> Result<Vec<u8>, UpdaterError> {
    if size > MAX_TAR_METADATA_BYTES as u64 {
        return Err(UpdaterError::install(
            "tar metadata header exceeds maximum permitted size".to_owned(),
        ));
    }
    let mut out = vec![0u8; size as usize];
    reader
        .read_exact(&mut out)
        .map_err(|err| UpdaterError::install(format!("truncated tar metadata: {err}")))?;
    let pad = padded_size.saturating_sub(size);
    if pad > 0 {
        discard_exact(reader, pad)?;
    }
    Ok(out)
}

fn parse_pax_path_record(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    for line in text.lines() {
        let (_, rest) = line.split_once(' ')?;
        if let Some(path) = rest.strip_prefix("path=") {
            return Some(path.to_owned());
        }
    }
    None
}

fn trim_nul_bytes(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    &bytes[..end]
}

fn resolve_tar_entry_path(
    header: &[u8; TAR_BLOCK_SIZE],
    override_name: Option<String>,
) -> Result<String, UpdaterError> {
    if let Some(name) = override_name {
        return Ok(name);
    }
    let name_bytes = trim_nul_bytes(&header[0..100]);
    let name = std::str::from_utf8(name_bytes)
        .map_err(|_| UpdaterError::install("invalid UTF-8 tar entry name".to_owned()))?;
    let prefix_bytes = trim_nul_bytes(&header[345..500]);
    let prefix = std::str::from_utf8(prefix_bytes)
        .map_err(|_| UpdaterError::install("invalid UTF-8 tar entry prefix".to_owned()))?;
    if prefix.is_empty() {
        Ok(name.to_owned())
    } else {
        Ok(format!("{prefix}/{name}"))
    }
}

fn validate_safe_tar_path(raw: &str) -> Result<String, UpdaterError> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') {
        return Err(UpdaterError::install(format!(
            "unsafe path `{raw}` in release tarball"
        )));
    }
    let mut last_normal: Option<String> = None;
    for comp in Path::new(raw).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    UpdaterError::install("non-UTF-8 path component in release tarball".to_owned())
                })?;
                last_normal = Some(s.to_owned());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(UpdaterError::install(format!(
                    "path traversal component detected in release tarball entry `{raw}`"
                )));
            }
        }
    }
    last_normal.ok_or_else(|| {
        UpdaterError::install(format!("empty normalized path `{raw}` in release tarball"))
    })
}

fn copy_exact_to_file<R: Read>(reader: &mut R, dest: &Path, size: u64) -> Result<(), UpdaterError> {
    let mut out = File::create_new(dest).map_err(|err| UpdaterError::install(err.to_string()))?;
    let mut remaining = size;
    let mut buf = [0u8; 32 * 1024];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = reader
            .read(&mut buf[..want])
            .map_err(|err| UpdaterError::install(format!("failed to decompress tarball: {err}")))?;
        if n == 0 {
            let _ = fs::remove_file(dest);
            return Err(UpdaterError::install(
                "unexpected EOF while extracting release tarball".to_owned(),
            ));
        }
        out.write_all(&buf[..n])
            .map_err(|err| UpdaterError::install(err.to_string()))?;
        remaining -= n as u64;
    }
    out.sync_all()
        .map_err(|err| UpdaterError::install(err.to_string()))?;
    Ok(())
}

fn discard_exact<R: Read>(reader: &mut R, mut remaining: u64) -> Result<(), UpdaterError> {
    let mut buf = [0u8; 16 * 1024];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = reader.read(&mut buf[..want]).map_err(|err| {
            UpdaterError::install(format!("failed to read release tarball: {err}"))
        })?;
        if n == 0 {
            return Err(UpdaterError::install(
                "unexpected EOF while skipping release tarball padding".to_owned(),
            ));
        }
        remaining -= n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use flate2::Compression;
    use flate2::write::GzEncoder;

    use super::*;

    fn make_tar_test_dir(tag: &str) -> PathBuf {
        let (pid, seq) = next_temp_id();
        let dir = std::env::temp_dir().join(format!(
            "cbx-tar-{tag}-{pid}-{seq}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn append_tar_entry(out: &mut Vec<u8>, name: &str, typeflag: u8, payload: &[u8]) {
        let mut header = [0u8; TAR_BLOCK_SIZE];
        let name_bytes = name.as_bytes();
        let len = name_bytes.len().min(100);
        header[..len].copy_from_slice(&name_bytes[..len]);
        header[100..108].copy_from_slice(b"0000755\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_oct = format!("{:011o}\0", payload.len());
        header[124..136].copy_from_slice(size_oct.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = typeflag;
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");

        let sum: u64 = header.iter().map(|&b| u64::from(b)).sum();
        let cksum = format!("{sum:06o}\0 ");
        header[148..156].copy_from_slice(cksum.as_bytes());

        out.extend_from_slice(&header);
        out.extend_from_slice(payload);
        let rem = payload.len() % TAR_BLOCK_SIZE;
        if rem != 0 {
            out.resize(out.len() + (TAR_BLOCK_SIZE - rem), 0);
        }
    }

    pub(crate) fn build_test_tar_gz(path: &Path, entries: &[(&str, u8, &[u8])]) {
        let mut raw_tar = Vec::new();
        for &(name, typeflag, payload) in entries {
            append_tar_entry(&mut raw_tar, name, typeflag, payload);
        }
        raw_tar.resize(raw_tar.len() + TAR_BLOCK_SIZE * 2, 0);

        let file = File::create(path).unwrap_or_else(|e| panic!("create tar.gz failed: {e}"));
        let mut enc = GzEncoder::new(file, Compression::fast());
        assert!(enc.write_all(&raw_tar).is_ok());
        assert!(enc.finish().is_ok());
    }

    #[test]
    fn tarball_requires_complete_single_stream_before_staging() -> std::io::Result<()> {
        let root = make_tar_test_dir("stream");
        let staging = root.join("updates");
        let path = root.join("release.tar.gz");
        let mut raw = Vec::new();
        append_tar_entry(&mut raw, "clipboardx", b'0', b"ELF");
        let encode = |padding| -> std::io::Result<Vec<u8>> {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(&raw)?;
            encoder.write_all(&vec![0; padding])?;
            encoder.finish()
        };
        let valid = encode(2 * TAR_BLOCK_SIZE)?;
        let mut bad_padding = raw.clone();
        bad_padding[TAR_BLOCK_SIZE + 3] = 1;
        bad_padding.resize(raw.len() + 2 * TAR_BLOCK_SIZE, 0);
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&bad_padding)?;
        let mut corrupt = valid.clone();
        let footer = corrupt.len() - 8;
        corrupt[footer] ^= 1;
        for (label, data) in [
            ("file padding", encoder.finish()?),
            ("footer", valid[..footer].to_vec()),
            ("checksum", corrupt),
            ("trailing", [valid.as_slice(), b"extra"].concat()),
            ("multiple", valid.repeat(2)),
            ("missing end", encode(0)?),
            ("short end", encode(TAR_BLOCK_SIZE)?),
            ("partial block", encode(2 * TAR_BLOCK_SIZE + 1)?),
            ("excess padding", encode(1024 * 1024 + TAR_BLOCK_SIZE)?),
        ] {
            fs::write(&path, data)?;
            let result = stage_tarball_binary(&path, &staging, "1.0.0", "clipboardx");
            assert!(result.is_err(), "{label}");
            assert!(fs::read_dir(&staging)?.next().is_none(), "{label}");
        }
        fs::write(&path, encode(18 * TAR_BLOCK_SIZE)?)?;
        assert!(stage_tarball_binary(&path, &staging, "1.0.0", "clipboardx").is_ok());
        fs::remove_dir_all(root)
    }

    #[test]
    fn counterexample_tarball_extracts_the_binary_and_rejects_missing_or_unsafe_entries() {
        let root = make_tar_test_dir("extract-guard");
        let staging = root.join("updates");

        // 1. A valid archive stages the executable; unrelated entries are skipped.
        let valid_tar = root.join("valid.tar.gz");
        build_test_tar_gz(
            &valid_tar,
            &[("README", b'0', b"notes"), ("clipboardx", b'0', b"ELF-V2")],
        );
        let staged = stage_tarball_binary(&valid_tar, &staging, "0.9.0", "clipboardx");
        assert!(staged.is_ok(), "valid tarball must stage: {staged:?}");
        if let Ok((stage_root, binary)) = staged {
            assert_eq!(
                fs::read(&binary).ok().as_deref(),
                Some(b"ELF-V2".as_slice())
            );
            assert!(
                stage_root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("staged-tar-"))
            );
        }

        // 2. Missing executable is rejected cleanly.
        let partial_tar = root.join("partial.tar.gz");
        build_test_tar_gz(&partial_tar, &[("other", b'0', b"X")]);
        assert!(stage_tarball_binary(&partial_tar, &staging, "0.9.0", "clipboardx").is_err());

        // 3. Symlink entry is rejected before touching disk.
        let symlink_tar = root.join("symlink.tar.gz");
        build_test_tar_gz(&symlink_tar, &[("clipboardx", b'2', b"")]);
        assert!(stage_tarball_binary(&symlink_tar, &staging, "0.9.0", "clipboardx").is_err());

        // 4. Path traversal (`../clipboardx`) is rejected.
        let traversal_tar = root.join("traversal.tar.gz");
        build_test_tar_gz(&traversal_tar, &[("../clipboardx", b'0', b"EVIL")]);
        assert!(stage_tarball_binary(&traversal_tar, &staging, "0.9.0", "clipboardx").is_err());

        // 5. Duplicate executable entries are rejected.
        let dup_tar = root.join("dup.tar.gz");
        build_test_tar_gz(
            &dup_tar,
            &[("clipboardx", b'0', b"A"), ("bin/clipboardx", b'0', b"B")],
        );
        assert!(stage_tarball_binary(&dup_tar, &staging, "0.9.0", "clipboardx").is_err());

        // 6. Extraction bomb exceeding the single-binary cap is rejected.
        let bomb_tar = root.join("bomb.tar.gz");
        build_test_tar_gz(&bomb_tar, &[("clipboardx", b'0', &[0x41u8; 4096])]);
        assert!(
            stage_tarball_binary_with_limit(&bomb_tar, &staging, "0.9.0", "clipboardx", 1024)
                .is_err()
        );

        let _ = fs::remove_dir_all(&root);
    }
}
