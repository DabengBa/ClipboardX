//! In-process archive validation and bounded extraction into private staging directories.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use cbx_domain::OcrError;
use sevenz_rust2::{ArchiveReader, EntryDecision, Password};

use crate::OcrCancellation;

// The pinned package uses a 32 MiB dictionary. Allow decoder overhead separately.
const MAX_DICTIONARY: u64 = 32 * 1024 * 1024;
const DECODER_KIB: usize = 36 * 1024;

fn invalid(message: impl std::fmt::Display) -> OcrError {
    OcrError::plugin_invalid(format!("invalid plugin archive: {message}"))
}

fn is_windows_reserved_archive_segment(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn normalized_archive_relative_components(raw: &str) -> Result<Vec<String>, OcrError> {
    if raw.is_empty()
        || raw.len() > 4096
        || raw.starts_with(['/', '\\'])
        || raw
            .chars()
            .any(|c| c.is_control() || matches!(c, ':' | '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return Err(invalid("forbidden archive entry path"));
    }
    let mut components = Vec::new();
    for part in raw.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part.ends_with([' ', '.'])
            || is_windows_reserved_archive_segment(part)
            || components.len() >= 64
        {
            return Err(invalid("forbidden archive path segment"));
        }
        components.push(part.to_owned());
    }
    if components.is_empty() {
        return Err(invalid("empty archive path"));
    }
    Ok(components)
}

#[derive(Default)]
pub(crate) struct Manifest {
    paths: HashSet<String>,
    bytes: u64,
}

impl Manifest {
    pub(crate) fn check(
        &mut self,
        name: &str,
        directory: bool,
        mode: u32,
        size: u64,
        limit: u64,
    ) -> Result<(), OcrError> {
        let kind = mode & 0o170000;
        if (kind != 0 && kind != if directory { 0o040000 } else { 0o100000 })
            || (directory && size != 0)
            || (!directory && name.ends_with(['/', '\\']))
        {
            return Err(invalid("links, devices and special entries are forbidden"));
        }
        let key = normalized_archive_relative_components(name)?
            .join("/")
            .to_lowercase();
        if !self.paths.insert(key) {
            return Err(invalid("duplicate archive entry path"));
        }
        self.bytes = self
            .bytes
            .checked_add(size)
            .filter(|n| *n <= limit)
            .ok_or_else(|| invalid("declared size exceeds limit"))?;
        Ok(())
    }
}

fn copy_exact(
    input: &mut dyn Read,
    output: &mut dyn Write,
    declared: u64,
    remaining: &mut u64,
    cancel: &OcrCancellation,
) -> Result<(), OcrError> {
    let mut buffer = [0u8; 32768];
    let mut left = declared;
    loop {
        cancel.check()?;
        let n = input.read(&mut buffer).map_err(invalid)?;
        if n == 0 {
            return if left == 0 {
                Ok(())
            } else {
                Err(invalid("truncated entry"))
            };
        }
        if n as u64 > left || n as u64 > *remaining {
            return Err(invalid("actual size exceeds limit"));
        }
        output.write_all(&buffer[..n]).map_err(invalid)?;
        left -= n as u64;
        *remaining -= n as u64;
    }
}

pub(crate) struct StagingWriter<'a> {
    root: &'a Path,
    remaining: u64,
    cancel: &'a OcrCancellation,
}

impl<'a> StagingWriter<'a> {
    pub(crate) fn new(root: &'a Path, remaining: u64, cancel: &'a OcrCancellation) -> Self {
        Self {
            root,
            remaining,
            cancel,
        }
    }

    pub(crate) fn extract(
        &mut self,
        name: &str,
        directory: bool,
        size: u64,
        input: &mut dyn Read,
    ) -> Result<PathBuf, OcrError> {
        self.cancel.check()?;
        let mut path = self.root.to_owned();
        let parts = normalized_archive_relative_components(name)?;
        for (index, part) in parts.iter().enumerate() {
            path.push(part);
            if directory || index + 1 < parts.len() {
                match fs::create_dir(&path) {
                    Ok(()) => (),
                    Err(error)
                        if error.kind() == std::io::ErrorKind::AlreadyExists
                            && fs::symlink_metadata(&path).map_err(invalid)?.is_dir() => {}
                    Err(error) => return Err(invalid(error)),
                }
            }
        }
        if !directory {
            // Never materialize links or replace a previously extracted file.
            let mut file = File::create_new(&path).map_err(invalid)?;
            copy_exact(input, &mut file, size, &mut self.remaining, self.cancel)?;
        }
        Ok(path)
    }
}

fn dictionary_bytes(method: &[u8], properties: &[u8]) -> Result<u64, OcrError> {
    match (method, properties) {
        ([0] | [3, 3, 1, 3], []) => Ok(0),
        ([3, 1, 1], [_, a, b, c, d]) => Ok(u32::from_le_bytes([*a, *b, *c, *d]) as u64),
        ([0x21], &[p]) if p < 40 => Ok((2 + u64::from(p & 1)) << (p / 2 + 11)),
        _ => Err(invalid("unsupported decoder or dictionary properties")),
    }
}

pub(crate) fn verify_and_extract_7z_archive(
    archive_path: &Path,
    root: &Path,
    max_entries: usize,
    limit: u64,
    cancel: &OcrCancellation,
) -> Result<(), OcrError> {
    cancel.check()?;
    let mut file = File::open(archive_path).map_err(invalid)?;
    // Do not let recovery mode guess a missing next header.
    let mut signature = [0; 32];
    file.read_exact(&mut signature).map_err(invalid)?;
    let mut offset = [0; 8];
    let mut size = [0; 8];
    offset.copy_from_slice(&signature[12..20]);
    size.copy_from_slice(&signature[20..28]);
    let size = u64::from_le_bytes(size);
    if size == 0
        || u64::from_le_bytes(offset)
            .checked_add(size)
            .and_then(|n| n.checked_add(32))
            != Some(file.metadata().map_err(invalid)?.len())
    {
        return Err(invalid("incomplete or trailing archive data"));
    }
    std::io::Seek::rewind(&mut file).map_err(invalid)?;
    let mut reader = ArchiveReader::new_with_memory_limit(file, Password::empty(), DECODER_KIB)
        .map_err(invalid)?;
    let archive = reader.archive();
    let count = archive.files.len();
    if count == 0 || count > max_entries {
        return Err(invalid("entry count exceeds limit or archive is empty"));
    }
    let mut total = 0u64;
    for block in &archive.blocks {
        let mut dictionary = 0u64;
        for coder in &block.coders {
            dictionary += dictionary_bytes(coder.encoder_method_id(), coder.properties())?;
            if dictionary > MAX_DICTIONARY {
                return Err(invalid("dictionary exceeds limit"));
            }
        }
        total = total
            .checked_add(block.get_unpack_size())
            .filter(|n| *n <= limit)
            .ok_or_else(|| invalid("block size exceeds limit"))?;
    }

    let mut manifest = Manifest::default();
    for (index, file) in archive.files.iter().enumerate() {
        let block_crc = archive
            .stream_map
            .file_block_index
            .get(index)
            .copied()
            .flatten()
            .and_then(|i| archive.blocks.get(i))
            .is_some_and(|b| b.has_crc);
        if file.has_stream && !file.has_crc && !block_crc {
            return Err(invalid("missing stream checksum"));
        }
        let attributes = file.windows_attributes;
        if file.is_anti_item
            || attributes & (0x400 | 0x40) != 0
            || (attributes & 0x10 != 0 && !file.is_directory)
            || (file.is_directory && file.has_stream)
            || (file.size != 0 && !file.has_stream)
        {
            return Err(invalid("invalid file type or reparse point"));
        }
        manifest.check(
            &file.name,
            file.is_directory,
            attributes >> 16,
            file.size,
            limit,
        )?;
    }
    if manifest.bytes != total {
        return Err(invalid("inconsistent block sizes"));
    }
    let mut writer = StagingWriter::new(root, limit, cancel);
    let mut failure = None;
    let mut extracted = 0;
    reader
        .for_each_entries_with_decision(|file, input| {
            if let Err(error) = writer.extract(&file.name, file.is_directory, file.size, input) {
                failure = Some(error);
                return Ok(EntryDecision::Stop);
            }
            extracted += 1;
            Ok(EntryDecision::Continue)
        })
        .map_err(invalid)?;
    if let Some(error) = failure {
        return Err(error);
    }
    if extracted != count || limit - writer.remaining != total {
        return Err(invalid("incomplete extraction"));
    }
    cancel.check()
}

#[cfg(test)]
mod tests;
