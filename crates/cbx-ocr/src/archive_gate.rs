//! Pre-extraction manifest security gate for external `.7z` / `tar` OCR plugin archives.
//!
//! Enforces fail-closed inspection of archive entry counts, total uncompressed byte budgets,
//! path traversal (`..`, absolute roots, drive prefixes), and symbolic/hard/special links
//! (`CWE-59` / 7-Zip `CVE-2025-55188`) *before* any system extractor writes bytes to disk.

use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use cbx_domain::OcrError;

use crate::plugin::{ChildCommandConfigurator, apply_default_background_flags};

const SEVEN_ZIP_CANDIDATES: &[&str] = &[
    "7z",
    "7za",
    r"C:\Program Files\7-Zip\7z.exe",
    r"C:\Program Files (x86)\7-Zip\7z.exe",
];

fn is_windows_reserved_archive_segment(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

/// Normalizes and validates a relative archive entry path into safe single path components.
///
/// Rejects empty paths, absolute roots, Windows drive prefixes, control characters, `.` / `..`
/// traversal segments, segments with trailing spaces/dots (Win32-normalized aliases), Windows
/// reserved device names, and invalid Windows filename characters.
pub(crate) fn normalized_archive_relative_components(raw: &str) -> Result<Vec<String>, OcrError> {
    let trimmed = raw.trim_matches(|c| c == '\r' || c == '\n');
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_control)
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.contains(':')
    {
        return Err(OcrError::plugin_invalid(format!(
            "forbidden archive entry path in plugin package: {trimmed}"
        )));
    }

    let mut components = Vec::new();
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(OcrError::plugin_invalid(format!(
                "forbidden path traversal in plugin archive: {trimmed}"
            )));
        }
        if seg.ends_with(' ')
            || seg.ends_with('.')
            || seg
                .chars()
                .any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
            || is_windows_reserved_archive_segment(seg)
        {
            return Err(OcrError::plugin_invalid(format!(
                "forbidden archive path segment in plugin package: {trimmed}"
            )));
        }
        components.push(seg.to_owned());
    }

    if components.is_empty() {
        return Err(OcrError::plugin_invalid(
            "empty archive entry path in plugin package".to_owned(),
        ));
    }
    Ok(components)
}

/// Validates a relative archive entry path, rejecting empty paths, absolute roots, Windows drive
/// prefixes, control characters, traversal/alias segments, and reserved device names.
pub(crate) fn validate_archive_relative_path(raw: &str) -> Result<(), OcrError> {
    normalized_archive_relative_components(raw).map(|_| ())
}

#[derive(Default)]
struct SevenZipEntryRecord {
    path: Option<String>,
    size: u64,
    attributes: Option<String>,
    mode: Option<String>,
    symbolic_link: Option<String>,
}

impl SevenZipEntryRecord {
    fn is_populated(&self) -> bool {
        self.path.is_some()
            || self.attributes.is_some()
            || self.mode.is_some()
            || self.symbolic_link.is_some()
    }

    fn validate_and_accumulate(
        &self,
        entries: &mut usize,
        total_bytes: &mut u64,
        max_entries: usize,
        max_total_bytes: u64,
    ) -> Result<(), OcrError> {
        let Some(ref path) = self.path else {
            return Err(OcrError::plugin_invalid(
                "malformed 7z technical listing entry missing Path".to_owned(),
            ));
        };
        validate_archive_relative_path(path)?;

        if self
            .symbolic_link
            .as_deref()
            .is_some_and(|target| !target.trim().is_empty())
            || self
                .mode
                .as_deref()
                .is_some_and(|m| !m.trim().starts_with('-') && !m.trim().starts_with('d'))
            || self.attributes.as_deref().is_some_and(|attr| {
                let first_token = attr.split_whitespace().next().unwrap_or("");
                first_token.contains('L') || first_token.contains('l')
            })
        {
            return Err(OcrError::plugin_invalid(
                "symbolic links or reparse points are forbidden inside OCR plugin archives"
                    .to_owned(),
            ));
        }

        *entries = entries.saturating_add(1);
        if *entries > max_entries {
            return Err(OcrError::plugin_invalid(format!(
                "plugin archive entry count exceeds limit ({entries} > {max_entries})"
            )));
        }

        *total_bytes = total_bytes.saturating_add(self.size);
        if *total_bytes > max_total_bytes {
            return Err(OcrError::plugin_invalid(format!(
                "plugin archive uncompressed size exceeds limit ({total_bytes} > {max_total_bytes} bytes)"
            )));
        }
        Ok(())
    }
}

/// Audits `7z l -slt` technical listing output prior to disk extraction.
pub(crate) fn audit_7z_slt_manifest(
    slt_output: &str,
    max_entries: usize,
    max_total_bytes: u64,
) -> Result<(), OcrError> {
    let mut in_entries = false;
    let mut current = SevenZipEntryRecord::default();
    let mut entries = 0usize;
    let mut total_bytes = 0u64;

    for raw_line in slt_output.lines() {
        let line = raw_line.trim_end_matches('\r');
        if !in_entries {
            if line.trim() == "----------" {
                in_entries = true;
            }
            continue;
        }

        if line.trim().is_empty() {
            if current.is_populated() {
                current.validate_and_accumulate(
                    &mut entries,
                    &mut total_bytes,
                    max_entries,
                    max_total_bytes,
                )?;
                current = SevenZipEntryRecord::default();
            }
            continue;
        }

        if let Some((key, val)) = line.split_once(" = ") {
            match key.trim() {
                "Path" => {
                    if current.path.is_some() {
                        return Err(OcrError::plugin_invalid(
                            "duplicate Path field in 7z technical listing entry".to_owned(),
                        ));
                    }
                    current.path = Some(val.to_owned());
                }
                "Size" => {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        current.size = trimmed.parse::<u64>().map_err(|_| {
                            OcrError::plugin_invalid(format!(
                                "invalid entry size in 7z manifest: {trimmed}"
                            ))
                        })?;
                    }
                }
                "Attributes" => current.attributes = Some(val.to_owned()),
                "Mode" => current.mode = Some(val.to_owned()),
                "Symbolic Link" => current.symbolic_link = Some(val.to_owned()),
                _ => {}
            }
        }
    }

    if current.is_populated() {
        current.validate_and_accumulate(
            &mut entries,
            &mut total_bytes,
            max_entries,
            max_total_bytes,
        )?;
    }

    if entries == 0 {
        return Err(OcrError::plugin_invalid(
            "plugin 7z archive manifest contains zero valid entries".to_owned(),
        ));
    }
    Ok(())
}

fn nth_whitespace_token_spans(line: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in line.char_indices() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                spans.push((s, idx));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(s) = start {
        spans.push((s, line.len()));
    }
    spans
}

fn looks_like_iso_date(token: &str) -> bool {
    let b = token.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

/// Audits `tar -tvf` (both libarchive `bsdtar` and GNU `tar`) verbose listing output before
/// extracting any bytes onto disk.
pub(crate) fn audit_tar_verbose_manifest(
    tvf_output: &str,
    max_entries: usize,
    max_total_bytes: u64,
) -> Result<(), OcrError> {
    let mut entries = 0usize;
    let mut total_bytes = 0u64;

    for raw_line in tvf_output.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let spans = nth_whitespace_token_spans(line);
        let Some(&(m_start, m_end)) = spans.first() else {
            continue;
        };
        let mode = &line[m_start..m_end];
        let kind = mode.as_bytes().first().copied().unwrap_or(b'?');
        if kind != b'-' && kind != b'd' {
            return Err(OcrError::plugin_invalid(
                "symbolic links or special files are forbidden inside OCR plugin archives"
                    .to_owned(),
            ));
        }
        if line.contains(" -> ") || line.contains(" link to ") {
            return Err(OcrError::plugin_invalid(
                "symbolic or hard links are forbidden inside OCR plugin archives".to_owned(),
            ));
        }

        // Format A (GNU tar): `-rw-r--r-- owner/group SIZE YYYY-MM-DD HH:MM[:SS] PATH`
        // Format B (bsdtar):  `-rw-r--r-- NLINK UID GID SIZE MON DD [HH:MM|YYYY] PATH`
        let (entry_size, path_start) = if spans.len() >= 6
            && looks_like_iso_date(&line[spans[3].0..spans[3].1])
            && let Ok(sz) = line[spans[2].0..spans[2].1].parse::<u64>()
        {
            let after_time = spans[4].1;
            let p_start = line[after_time..]
                .find(|c: char| !c.is_whitespace())
                .map(|off| after_time + off)
                .unwrap_or(line.len());
            (sz, p_start)
        } else if spans.len() >= 9
            && line[spans[1].0..spans[1].1].parse::<u64>().is_ok()
            && let Ok(sz) = line[spans[4].0..spans[4].1].parse::<u64>()
        {
            let after_time = spans[7].1;
            let p_start = line[after_time..]
                .find(|c: char| !c.is_whitespace())
                .map(|off| after_time + off)
                .unwrap_or(line.len());
            (sz, p_start)
        } else {
            return Err(OcrError::plugin_invalid(format!(
                "unrecognized tar verbose manifest line: {line}"
            )));
        };

        let entry_path = &line[path_start..];
        validate_archive_relative_path(entry_path)?;

        entries = entries.saturating_add(1);
        if entries > max_entries {
            return Err(OcrError::plugin_invalid(format!(
                "plugin archive entry count exceeds limit ({entries} > {max_entries})"
            )));
        }

        total_bytes = total_bytes.saturating_add(entry_size);
        if total_bytes > max_total_bytes {
            return Err(OcrError::plugin_invalid(format!(
                "plugin archive uncompressed size exceeds limit ({total_bytes} > {max_total_bytes} bytes)"
            )));
        }
    }

    if entries == 0 {
        return Err(OcrError::plugin_invalid(
            "plugin archive manifest contains zero valid entries".to_owned(),
        ));
    }
    Ok(())
}

/// Builds `7z` technical listing arguments enforcing UTF-8 console output (`-sccUTF-8`)
/// so localized Windows ANSI/OEM code pages never corrupt archive paths.
pub(crate) fn build_7z_list_args(archive_path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("l"),
        OsString::from("-slt"),
        OsString::from("-bd"),
        OsString::from("-sccUTF-8"),
        archive_path.as_os_str().to_os_string(),
    ]
}

/// Extracts and strictly UTF-8 validates the entry section (starting at the `----------`
/// delimiter) of `7z l -slt` stdout while ignoring non-UTF-8 host archive paths that legacy
/// `7z` builds may echo in the pre-delimiter summary banner.
pub(crate) fn decode_7z_manifest_entries_utf8(raw_stdout: &[u8]) -> Result<String, OcrError> {
    const DELIM: &[u8] = b"----------";
    let mut line_start = 0usize;
    let mut delim_start: Option<usize> = None;

    while line_start < raw_stdout.len() {
        let rel_end = raw_stdout[line_start..]
            .iter()
            .position(|&b| b == b'\n')
            .unwrap_or(raw_stdout.len() - line_start);
        let line_end = line_start + rel_end;
        let line = raw_stdout[line_start..line_end]
            .strip_suffix(b"\r")
            .unwrap_or(&raw_stdout[line_start..line_end]);
        let trimmed = trim_ascii_bytes(line);
        if trimmed == DELIM {
            delim_start = Some(line_start);
            break;
        }
        line_start = if line_end < raw_stdout.len() {
            line_end + 1
        } else {
            raw_stdout.len()
        };
    }

    let Some(start) = delim_start else {
        return Err(OcrError::plugin_invalid(
            "7z manifest missing technical entry separator".to_owned(),
        ));
    };

    let entries_str = std::str::from_utf8(&raw_stdout[start..]).map_err(|_| {
        OcrError::plugin_invalid("7z manifest contains non-UTF-8 entry paths".to_owned())
    })?;
    Ok(entries_str.to_owned())
}

fn trim_ascii_bytes(mut slice: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = slice.split_first() {
        if first.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = slice.split_last() {
        if last.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    slice
}

const ARCHIVE_TOOL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ARCHIVE_LIST_STDOUT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug)]
enum ArchiveToolError {
    Missing,
    Failed(OcrError),
}

impl From<ArchiveToolError> for OcrError {
    fn from(error: ArchiveToolError) -> Self {
        match error {
            ArchiveToolError::Missing => Self::plugin_invalid(
                "required archive tool is missing; install 7-Zip or libarchive tar".to_owned(),
            ),
            ArchiveToolError::Failed(error) => error,
        }
    }
}

fn run_archive_tool_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout: usize,
    cancellation: &crate::OcrCancellation,
) -> Result<(ExitStatus, Vec<u8>), ArchiveToolError> {
    cancellation.check().map_err(ArchiveToolError::Failed)?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ArchiveToolError::Missing
        } else {
            ArchiveToolError::Failed(OcrError::plugin_invalid(format!(
                "spawn archive tool failed: {err}"
            )))
        }
    })?;
    let stdout = child.stdout.take();
    let (tx, rx) = mpsc::sync_channel::<Result<Vec<u8>, String>>(1);
    let reader = thread::Builder::new()
        .name("cbx-ocr-archive-stdout".to_owned())
        .spawn(move || {
            let mut buf = Vec::new();
            if let Some(out) = stdout {
                match out
                    .take(max_stdout.saturating_add(1) as u64)
                    .read_to_end(&mut buf)
                {
                    Ok(_) if buf.len() <= max_stdout => {}
                    Ok(_) => {
                        let _ = tx.send(Err("archive tool stdout exceeded byte limit".to_owned()));
                        return;
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err.to_string()));
                        return;
                    }
                }
            }
            let _ = tx.send(Ok(buf));
        });
    let reader = match reader {
        Ok(reader) => reader,
        Err(err) => {
            crate::process::terminate_owned_child(&mut child);
            return Err(ArchiveToolError::Failed(OcrError::plugin_invalid(format!(
                "start archive collector failed: {err}"
            ))));
        }
    };

    let deadline = Instant::now() + timeout;
    let mut output = None;
    let mut reaped = None;
    let result = loop {
        if let Err(err) = cancellation.check() {
            break Err(err);
        }
        if Instant::now() >= deadline {
            break Err(OcrError::plugin_invalid(
                "archive tool timed out during listing/extraction".to_owned(),
            ));
        }
        if output.is_none() {
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(Ok(bytes)) => output = Some(bytes),
                Ok(Err(err)) => break Err(OcrError::plugin_invalid(err)),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break Err(OcrError::plugin_invalid(
                        "archive output collector disconnected".to_owned(),
                    ));
                }
            }
        } else {
            match child.try_wait() {
                Ok(Some(status)) => reaped = Some(status),
                Ok(None) => {}
                Err(err) => {
                    break Err(OcrError::plugin_invalid(format!(
                        "wait for archive tool failed: {err}"
                    )));
                }
            }
            if reaped.is_none() {
                thread::sleep(Duration::from_millis(10));
            }
        }
        if let Some(status) = reaped
            && let Some(bytes) = output.take()
        {
            break Ok((status, bytes));
        }
    };
    if result.is_err() {
        crate::process::terminate_owned_child(&mut child);
    }
    // Trusted tools should release the pipe after termination. Observe completion without
    // waiting indefinitely on a descriptor inherited by an unrelated process.
    if reader.is_finished() || rx.recv_timeout(Duration::from_millis(50)).is_ok() {
        let _ = reader.join();
    }
    result.map_err(ArchiveToolError::Failed)
}

/// Audits external archive metadata before allowing extraction into private staging.
pub(crate) fn verify_and_extract_7z_archive(
    archive_path: &Path,
    dest_dir: &Path,
    max_entries: usize,
    max_total_bytes: u64,
    configurator: Option<&ChildCommandConfigurator>,
    cancellation: &crate::OcrCancellation,
) -> Result<(), OcrError> {
    let list_args = build_7z_list_args(archive_path);
    let tools = SEVEN_ZIP_CANDIDATES
        .iter()
        .copied()
        .map(|tool| (tool, false))
        .chain(std::iter::once(("tar", true)));
    let mut found_tool = false;
    for (tool, is_tar) in tools {
        let mut list = Command::new(tool);
        if is_tar {
            list.arg("-tvf").arg(archive_path);
        } else {
            list.args(&list_args);
        }
        list.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        apply_default_background_flags(&mut list, configurator);

        let (status, stdout) = match run_archive_tool_with_timeout(
            &mut list,
            ARCHIVE_TOOL_TIMEOUT,
            MAX_ARCHIVE_LIST_STDOUT_BYTES,
            cancellation,
        ) {
            Ok(output) => output,
            Err(ArchiveToolError::Missing) => continue,
            Err(err) => return Err(err.into()),
        };
        found_tool = true;
        if !status.success() {
            continue;
        }

        let mut extract = Command::new(tool);
        if is_tar {
            let manifest = String::from_utf8(stdout).map_err(|_| {
                OcrError::plugin_invalid("tar manifest contains non-UTF-8 entry paths".to_owned())
            })?;
            audit_tar_verbose_manifest(&manifest, max_entries, max_total_bytes)?;
            extract
                .args(["--no-same-owner", "--no-same-permissions", "-xf"])
                .arg(archive_path)
                .arg("-C")
                .arg(dest_dir);
        } else {
            let manifest = decode_7z_manifest_entries_utf8(&stdout)?;
            audit_7z_slt_manifest(&manifest, max_entries, max_total_bytes)?;
            extract
                .args(["x", "-y", "-bd", "-snl"])
                .arg(format!("-o{}", dest_dir.display()))
                .arg(archive_path);
        }
        extract
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        apply_default_background_flags(&mut extract, configurator);
        let (status, _) = run_archive_tool_with_timeout(
            &mut extract,
            ARCHIVE_TOOL_TIMEOUT,
            MAX_ARCHIVE_LIST_STDOUT_BYTES,
            cancellation,
        )?;
        return if status.success() {
            Ok(())
        } else {
            Err(OcrError::plugin_invalid(
                "archive extraction failed after manifest audit".to_owned(),
            ))
        };
    }
    if found_tool {
        Err(OcrError::plugin_invalid("installed archive tools could not read the .7z archive; check that it is valid and supported".to_owned()))
    } else {
        Err(ArchiveToolError::Missing.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_archive_tool_has_distinct_diagnostic() {
        let nonexistent = std::env::temp_dir().join(format!(
            "cbx-nonexistent-tool-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        ));
        let error = run_archive_tool_with_timeout(
            &mut Command::new(nonexistent),
            Duration::from_secs(1),
            4096,
            &crate::OcrCancellation::default(),
        );
        assert!(matches!(error, Err(ArchiveToolError::Missing)));
        assert!(
            OcrError::from(ArchiveToolError::Missing)
                .to_string()
                .contains("required archive tool is missing")
        );
    }

    #[test]
    fn counterexample_7z_slt_manifest_blocks_cve_2025_55188_symlinks_traversal_and_bombs() {
        let valid_slt = "\
7-Zip 25.01 (x64)
Listing archive: RapidOCR.7z

----------
Path = RapidOCR-json_v0.2.0
Size = 0
Attributes = D....

Path = RapidOCR-json_v0.2.0/RapidOCR-json.exe
Size = 4096
Attributes = ....A
";
        assert!(audit_7z_slt_manifest(valid_slt, 16, 10_000).is_ok());

        // CVE-2025-55188 intra-archive directory symlink vector (`Symbolic Link` or `L` attribute or `l` mode).
        let symlink_slt = "\
----------
Path = RapidOCR-json_v0.2.0/models
Size = 18
Attributes = .L..D
Symbolic Link = ../../.ssh
";
        assert!(audit_7z_slt_manifest(symlink_slt, 16, 10_000).is_err());

        let unix_mode_symlink = "\
----------
Path = RapidOCR-json_v0.2.0/run
Size = 12
Mode = lrwxrwxrwx
";
        assert!(audit_7z_slt_manifest(unix_mode_symlink, 16, 10_000).is_err());

        let traversal_slt = "\
----------
Path = RapidOCR-json_v0.2.0/../../evil.dll
Size = 128
Attributes = ....A
";
        assert!(audit_7z_slt_manifest(traversal_slt, 16, 10_000).is_err());

        // Size bomb rejected before writing a single byte to disk.
        assert!(audit_7z_slt_manifest(valid_slt, 16, 1024).is_err());
        // Entry flood rejected before extraction.
        assert!(audit_7z_slt_manifest(valid_slt, 1, 10_000).is_err());
        // Empty / unparseable output fails closed.
        assert!(audit_7z_slt_manifest("no separator here", 16, 10_000).is_err());
    }

    #[test]
    fn counterexample_tar_verbose_manifest_supports_gnu_and_bsdtar_and_blocks_links_and_traversal()
    {
        let gnu_valid = "\
drwxr-xr-x 0/0               0 2026-01-15 12:00 RapidOCR-json/
-rwxr-xr-x root/wheel     2048 2026-01-15 12:00 RapidOCR-json/RapidOCR-json
-rw-r--r-- 1000/1000      1024 2026-01-15 12:00 RapidOCR-json/model file v4.onnx
";
        assert!(audit_tar_verbose_manifest(gnu_valid, 16, 10_000).is_ok());

        let bsdtar_valid = "\
drwxr-xr-x  0 501    20          0 Jan 15 12:00 RapidOCR-json/
-rwxr-xr-x  0 root   wheel    2048 Jan 15  2026 RapidOCR-json/RapidOCR-json
-rw-r--r--@ 0 user   staff    1024 Jan  5 09:30 RapidOCR-json/model file v4.onnx
";
        assert!(audit_tar_verbose_manifest(bsdtar_valid, 16, 10_000).is_ok());

        let symlink_line =
            "lrwxrwxrwx  0 501    20          0 Jan 15 12:00 RapidOCR-json/escape -> /etc/passwd\n";
        assert!(audit_tar_verbose_manifest(symlink_line, 16, 10_000).is_err());

        let hardlink_line =
            "hrw-r--r-- 0/0 0 2026-01-15 12:00 RapidOCR-json/hard link to /etc/shadow\n";
        assert!(audit_tar_verbose_manifest(hardlink_line, 16, 10_000).is_err());

        let traversal_line = "-rw-r--r-- 0/0 12 2026-01-15 12:00 ../outside.txt\n";
        assert!(audit_tar_verbose_manifest(traversal_line, 16, 10_000).is_err());

        assert!(audit_tar_verbose_manifest(bsdtar_valid, 16, 2000).is_err());
        assert!(audit_tar_verbose_manifest(bsdtar_valid, 2, 10_000).is_err());
        assert!(audit_tar_verbose_manifest("", 16, 10_000).is_err());
    }

    #[test]
    fn counterexample_7z_list_command_enforces_utf8_and_tolerates_non_utf8_host_header_only() {
        let args = build_7z_list_args(Path::new("rapidocr.7z"));
        assert!(
            args.iter().any(|arg| arg == "-sccUTF-8"),
            "7z list command must enforce -sccUTF-8 console encoding: {args:?}"
        );
        assert_eq!(args.first().map(OsString::as_os_str), Some("l".as_ref()));
        assert_eq!(
            args.last().map(OsString::as_os_str),
            Some("rapidocr.7z".as_ref())
        );

        // Counterexample: localized Windows GBK host archive path echoed in the pre-delimiter
        // summary banner (`0xD5 0xC5 0xC8 0xFD`) while all archive entry paths are valid UTF-8.
        let mut gbk_banner_stdout = Vec::new();
        gbk_banner_stdout.extend_from_slice(b"7-Zip 25.01 (x64)\r\nListing archive: C:\\Users\\");
        gbk_banner_stdout.extend_from_slice(&[0xD5, 0xC5, 0xC8, 0xFD]);
        gbk_banner_stdout.extend_from_slice(
            b"\\Downloads\\RapidOCR.7z\r\n\r\n----------\r\nPath = RapidOCR-json/RapidOCR-json.exe\r\nSize = 4096\r\nAttributes = ....A\r\n",
        );
        let decoded = decode_7z_manifest_entries_utf8(&gbk_banner_stdout);
        assert!(
            decoded.is_ok(),
            "non-UTF-8 host banner must not fail valid UTF-8 entries"
        );
        if let Ok(manifest) = decoded {
            assert!(audit_7z_slt_manifest(&manifest, 16, 10_000).is_ok());
        }

        // Fail-closed: non-UTF-8 bytes inside the entry section itself must still be rejected.
        let mut corrupt_entry_stdout = Vec::new();
        corrupt_entry_stdout.extend_from_slice(b"----------\nPath = RapidOCR/");
        corrupt_entry_stdout.extend_from_slice(&[0xFF, 0xFE]);
        corrupt_entry_stdout.extend_from_slice(b".bin\nSize = 128\n");
        assert!(decode_7z_manifest_entries_utf8(&corrupt_entry_stdout).is_err());

        // Missing delimiter fails closed even with ASCII text.
        assert!(decode_7z_manifest_entries_utf8(b"Listing archive: test.7z\n").is_err());
    }

    #[test]
    fn property_7z_manifest_decoder_enforces_strict_utf8_on_all_entry_bytes() {
        let mut state: u64 = 0x5EED_727A_CAFE_BABEu64;
        let mut next_byte = || -> u8 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 24) as u8
        };

        for case in 0..64u32 {
            // Arbitrary raw bytes (including invalid UTF-8) in the host header before delimiter.
            let header_len = usize::from(next_byte() % 48);
            let mut raw = Vec::with_capacity(header_len + 128);
            for _ in 0..header_len {
                let b = next_byte();
                // Avoid accidental newlines containing exact `----------`.
                raw.push(if b == b'-' { b'_' } else { b });
            }
            let eol: &[u8] = if case % 2 == 0 { b"\r\n" } else { b"\n" };
            raw.extend_from_slice(eol);
            raw.extend_from_slice(b"----------");
            raw.extend_from_slice(eol);

            let entry_text = format!(
                "Path = plugin_dir/file_{case}.onnx\nSize = {}\nAttributes = ....A\n",
                100 + u64::from(case)
            );
            let mut valid_buf = raw.clone();
            valid_buf.extend_from_slice(entry_text.as_bytes());
            let decoded = decode_7z_manifest_entries_utf8(&valid_buf);
            assert!(decoded.is_ok(), "case {case} valid UTF-8 entries failed");
            if let Ok(text) = decoded {
                assert!(audit_7z_slt_manifest(&text, 16, 10_000).is_ok());
            }

            // Injecting an invalid UTF-8 byte anywhere after the delimiter must fail closed.
            let mut poisoned_buf = valid_buf;
            let insert_pos = raw.len() + (usize::from(next_byte()) % entry_text.len());
            poisoned_buf.insert(insert_pos, 0xFF);
            assert!(
                decode_7z_manifest_entries_utf8(&poisoned_buf).is_err(),
                "case {case} poisoned entry bytes unexpectedly passed"
            );
        }
    }
}
#[cfg(test)]
mod archive_path_validation_tests {
    use super::*;

    #[test]
    fn counterexample_archive_path_rejects_windows_trailing_space_and_reserved_segments() {
        for bad in [
            ".. \\evil.txt",
            "safe/.. /evil.txt",
            "dir/.../file.txt",
            "sub/file. ",
            "CON",
            "dir/com1.txt",
        ] {
            assert!(
                validate_archive_relative_path(bad).is_err(),
                "archive path {bad:?} must be rejected"
            );
        }
        assert!(validate_archive_relative_path("safe/dir/file.txt").is_ok());
    }

    #[test]
    fn counterexample_7z_manifest_rejects_duplicate_path_field() {
        let slt = "----------\nPath = ../../evil\nPath = safe\nSize = 1\n";
        assert!(audit_7z_slt_manifest(slt, 10, 1024).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn counterexample_archive_tool_timeout_kills_process_group_and_reaps_reader() {
        let pid_file = std::env::temp_dir().join(format!(
            "cbx_ocr_archive_tree_{}_{}.pid",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let script = format!(
            "sleep 30 & echo $! > {}; wait",
            pid_file.to_string_lossy().replace('\'', "'\\''")
        );
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]).stdout(Stdio::piped());
        let started = Instant::now();
        let result = run_archive_tool_with_timeout(
            &mut cmd,
            Duration::from_millis(250),
            4096,
            &crate::OcrCancellation::default(),
        );
        let elapsed = started.elapsed();
        assert!(result.is_err(), "timed-out archive tool must fail");
        assert!(
            elapsed < Duration::from_secs(5),
            "timeout handling must not block on the grandchild-held pipe (took {elapsed:?})"
        );
        let pid_text = std::fs::read_to_string(&pid_file).unwrap_or_default();
        let _ = std::fs::remove_file(&pid_file);
        let grandchild_pid: u32 = pid_text.trim().parse().unwrap_or(0);
        assert!(grandchild_pid > 0, "grandchild pid must have been recorded");
        let proc_stat = format!("/proc/{grandchild_pid}/stat");
        let is_alive = || {
            std::fs::read_to_string(&proc_stat)
                .ok()
                .and_then(|s| {
                    s.rsplit(')')
                        .next()
                        .and_then(|rest| rest.split_whitespace().next())
                        .map(str::to_owned)
                })
                .is_some_and(|state| state != "Z" && state != "X")
        };
        let mut alive = is_alive();
        for _ in 0..50 {
            if !alive {
                break;
            }
            thread::sleep(Duration::from_millis(20));
            alive = is_alive();
        }
        if alive {
            // Best-effort cleanup so a failing run does not leave a 30s orphan behind.
            let _ = Command::new("kill")
                .args(["-KILL", &grandchild_pid.to_string()])
                .status();
        }
        assert!(
            !alive,
            "archive tool timeout must kill grandchildren holding stdout (pid {grandchild_pid} survived)"
        );
    }
}
