//! HKDF-SHA256 subkey derivation (retained for legacy `v0.7.x` history decryption migration),
//! keyless content-addressed plaintext/LZ77-compressed `BlobStore` (`blobs/<2-hex>/<sha256>.blob`),
//! lossless WebP image slimming, thumbnail generation, and strong password generation.

use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cbx_model::{BlobStorePort, StorageError};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::imageops::FilterType;
use image::{ImageDecoder, ImageEncoder, ImageFormat, ImageReader};
use rand::{Rng, RngExt};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::compress::{compress_lz77, decompress_lz77, is_likely_precompressed};

const LEGACY_BLOB_MAGIC_V1: &[u8; 4] = b"CXB1";
const LEGACY_BLOB_MAGIC_V2_COMPRESSED: &[u8; 4] = b"CXB2";
const PLAIN_COMPRESSED_MAGIC: &[u8; 4] = b"CXPZ";
const NONCE_LEN: usize = 24;
const THUMB_MAX_EDGE: u32 = 256;
const COMPRESS_MIN_BYTES: usize = 512;
const COMPRESS_MIN_SAVINGS_BYTES: usize = 16;
const IMAGE_SLIM_MIN_BYTES: usize = 256 * 1024;

static BLOB_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Derived subkeys expanded from a legacy 32-byte master key via HKDF-SHA256
/// for one-time decryption migration of `v0.7.x` encrypted history databases and `.enc` blobs.
pub struct CryptoKeys {
    pub db_key_hex: Zeroizing<String>,
    pub blob_key: Zeroizing<[u8; 32]>,
}

impl CryptoKeys {
    /// Expands distinct domain-separated subkeys from a 32-byte master key.
    pub fn derive_from_master(master_key: &[u8]) -> Result<Self, StorageError> {
        let hk = Hkdf::<Sha256>::new(Some(b"clipboardx.hkdf.salt.v1"), master_key);

        let mut db_raw = Zeroizing::new([0u8; 32]);
        hk.expand(b"clipboardx.db.key.v1", db_raw.as_mut())
            .map_err(|err| StorageError::Crypto(format!("HKDF db key expand failed: {err}")))?;

        let mut blob_key = Zeroizing::new([0u8; 32]);
        hk.expand(b"clipboardx.blob.key.v1", blob_key.as_mut())
            .map_err(|err| StorageError::Crypto(format!("HKDF blob key expand failed: {err}")))?;

        let db_key_hex = Zeroizing::new(hex::encode(*db_raw));
        Ok(Self {
            db_key_hex,
            blob_key,
        })
    }
}

/// Result of preparing an image payload for bounded GPU texture upload.
#[derive(Debug, Clone)]
pub struct BoundedPreviewImage {
    pub bytes: Vec<u8>,
    pub orig_w: u32,
    pub orig_h: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub was_resized: bool,
}

/// Decoded and downscaled BGRA8888 pixel buffer ready for direct GPUI `RenderImage` construction,
/// eliminating redundant fast-PNG re-encoding and background PNG re-decoding.
#[derive(Debug, Clone)]
pub struct BoundedBgraImage {
    pub bgra: Vec<u8>,
    pub orig_w: u32,
    pub orig_h: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub was_resized: bool,
}

/// Computes aspect-preserving target dimensions bounded by `max_edge` without ever upscaling.
pub fn compute_downscaled_dimensions(orig_w: u32, orig_h: u32, max_edge: u32) -> (u32, u32) {
    if orig_w == 0 || orig_h == 0 || max_edge == 0 {
        return (orig_w, orig_h);
    }
    let longest = orig_w.max(orig_h);
    if longest <= max_edge {
        return (orig_w, orig_h);
    }
    let scaled_w = ((u64::from(orig_w) * u64::from(max_edge) + u64::from(longest) / 2)
        / u64::from(longest))
    .clamp(1, u64::from(max_edge)) as u32;
    let scaled_h = ((u64::from(orig_h) * u64::from(max_edge) + u64::from(longest) / 2)
        / u64::from(longest))
    .clamp(1, u64::from(max_edge)) as u32;
    (scaled_w, scaled_h)
}

fn encode_fast_png(img: &image::DynamicImage) -> Result<Vec<u8>, StorageError> {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, PngFilterType::NoFilter);
    encoder
        .write_image(rgba.as_raw(), w, h, image::ExtendedColorType::Rgba8)
        .map_err(|err| StorageError::BlobIo(format!("encode fast png failed: {err}")))?;
    out.shrink_to_fit();
    Ok(out)
}

/// Decodes an encoded static image payload once, applies EXIF orientation, downscales its longest
/// side to at most `max_edge`, and converts pixels in place to tightly-sized BGRA8888 bytes for
/// direct `RenderImage` presentation with zero intermediate PNG re-encoding.
pub fn decode_image_to_bgra_for_gpu(bytes: &[u8], max_edge: u32) -> Option<BoundedBgraImage> {
    if bytes.is_empty() || max_edge == 0 {
        return None;
    }
    let mut decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let orientation = decoder.orientation().ok();
    let mut decoded = image::DynamicImage::from_decoder(decoder).ok()?;
    if let Some(orient) = orientation {
        decoded.apply_orientation(orient);
    }
    let orig_w = decoded.width();
    let orig_h = decoded.height();
    if orig_w == 0 || orig_h == 0 {
        return None;
    }
    let (target_w, target_h) = compute_downscaled_dimensions(orig_w, orig_h, max_edge);
    let was_resized = target_w < orig_w || target_h < orig_h;
    let resized = if was_resized {
        decoded.resize_exact(target_w, target_h, FilterType::Triangle)
    } else {
        decoded
    };
    let out_w = resized.width();
    let out_h = resized.height();
    let mut bgra = resized.into_rgba8().into_raw();
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    bgra.shrink_to_fit();
    Some(BoundedBgraImage {
        bgra,
        orig_w,
        orig_h,
        out_w,
        out_h,
        was_resized,
    })
}

/// Downscales an encoded image payload (PNG/JPEG/WebP/GIF/BMP) into a fast PNG bounded by
/// `max_edge` on its longest side so GPU texture atlases never allocate unbounded 4K/8K surfaces.
///
/// PNG inputs that already fit within `max_edge` pass through with zero pixel decoding.
pub fn downscale_image_for_gpu_budget(bytes: &[u8], max_edge: u32) -> Option<BoundedPreviewImage> {
    if bytes.is_empty() || max_edge == 0 {
        return None;
    }
    let is_png = bytes.starts_with(b"\x89PNG\r\n\x1A\n");
    if let Ok(reader) = ImageReader::new(Cursor::new(bytes)).with_guessed_format()
        && let Ok((orig_w, orig_h)) = reader.into_dimensions()
        && orig_w > 0
        && orig_h > 0
    {
        if is_png && orig_w <= max_edge && orig_h <= max_edge {
            return Some(BoundedPreviewImage {
                bytes: bytes.to_vec(),
                orig_w,
                orig_h,
                out_w: orig_w,
                out_h: orig_h,
                was_resized: false,
            });
        }
        let (target_w, target_h) = compute_downscaled_dimensions(orig_w, orig_h, max_edge);
        let decoded = image::load_from_memory(bytes).ok()?;
        let resized = if target_w < orig_w || target_h < orig_h {
            decoded.resize_exact(target_w, target_h, FilterType::Triangle)
        } else {
            decoded
        };
        let out_w = resized.width();
        let out_h = resized.height();
        let encoded = encode_fast_png(&resized).ok()?;
        return Some(BoundedPreviewImage {
            bytes: encoded,
            orig_w,
            orig_h,
            out_w,
            out_h,
            was_resized: out_w < orig_w || out_h < orig_h,
        });
    }

    let decoded = image::load_from_memory(bytes).ok()?;
    let orig_w = decoded.width();
    let orig_h = decoded.height();
    let (target_w, target_h) = compute_downscaled_dimensions(orig_w, orig_h, max_edge);
    let resized = if target_w < orig_w || target_h < orig_h {
        decoded.resize_exact(target_w, target_h, FilterType::Triangle)
    } else {
        decoded
    };
    let out_w = resized.width();
    let out_h = resized.height();
    let encoded = encode_fast_png(&resized).ok()?;
    Some(BoundedPreviewImage {
        bytes: encoded,
        orig_w,
        orig_h,
        out_w,
        out_h,
        was_resized: out_w < orig_w || out_h < orig_h,
    })
}

/// Computes lowercase hex-encoded SHA-256 digest of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Keyless content-addressed plaintext/LZ77-compressed blob store (`blobs/<2-hex>/<sha256>.blob`).
///
/// Uncompressed payloads (such as PNG/WebP images or short texts) are stored directly as raw bytes
/// on disk; larger compressible payloads use the `CXPZ` keyless LZ77 header. Every read verifies
/// the restored plaintext against its SHA-256 content-address hash.
#[derive(Clone, Debug)]
pub struct BlobStore {
    root_dir: PathBuf,
}

impl BlobStore {
    pub fn new(root_dir: PathBuf) -> Result<Self, StorageError> {
        fs::create_dir_all(&root_dir)
            .map_err(|err| StorageError::BlobIo(format!("create blob root failed: {err}")))?;
        Ok(Self { root_dir })
    }

    /// Writes content by its SHA-256 hash, returning the lowercase hex digest.
    ///
    /// Payloads larger than 512 bytes that are not already in a compressed binary format
    /// (such as PNG/JPEG/WebP/ZIP) are transparently compressed with keyless LZ77 under
    /// the `CXPZ` header whenever compression saves at least 16 bytes.
    pub fn put_bytes(&self, plaintext: &[u8]) -> Result<String, StorageError> {
        let should_try_compress =
            plaintext.len() > COMPRESS_MIN_BYTES && !is_likely_precompressed(plaintext);
        if should_try_compress
            && let Some(compressed) = compress_lz77(plaintext)
            && PLAIN_COMPRESSED_MAGIC
                .len()
                .saturating_add(compressed.len())
                .saturating_add(COMPRESS_MIN_SAVINGS_BYTES)
                < plaintext.len()
        {
            let mut framed = Vec::with_capacity(PLAIN_COMPRESSED_MAGIC.len() + compressed.len());
            framed.extend_from_slice(PLAIN_COMPRESSED_MAGIC);
            framed.extend_from_slice(&compressed);
            return self.write_blob_atomic(plaintext, &framed);
        }
        self.write_blob_atomic(plaintext, plaintext)
    }

    /// Stores raw plaintext bytes without LZ77 compression.
    pub fn put_uncompressed_bytes(&self, plaintext: &[u8]) -> Result<String, StorageError> {
        self.write_blob_atomic(plaintext, plaintext)
    }

    fn write_blob_atomic(
        &self,
        plaintext_for_hash: &[u8],
        on_disk_bytes: &[u8],
    ) -> Result<String, StorageError> {
        let hash = sha256_hex(plaintext_for_hash);
        let path = self.blob_path(&hash)?;
        if path.exists() {
            return Ok(hash);
        }

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| StorageError::BlobIo(format!("create shard dir failed: {err}")))?;
        }

        // Write atomically via a unique temp file in the same directory to prevent torn blobs
        // and cross-thread sharing violations when two callers store the same content hash.
        let seq = BLOB_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = path.with_file_name(format!("{hash}.{}.{seq}.tmp", std::process::id()));
        let write_res = (|| -> std::io::Result<()> {
            let mut file = File::create(&tmp_path)?;
            file.write_all(on_disk_bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(StorageError::BlobIo(format!(
                "write temp blob failed: {err}"
            )));
        }

        if path.exists() {
            let _ = fs::remove_file(&tmp_path);
            return Ok(hash);
        }

        if let Err(err) = fs::rename(&tmp_path, &path) {
            let _ = fs::remove_file(&tmp_path);
            if path.exists() {
                return Ok(hash);
            }
            return Err(StorageError::BlobIo(format!("rename blob failed: {err}")));
        }

        Ok(hash)
    }

    /// Reads and SHA-256-verifies a plaintext or `CXPZ` keyless-compressed blob by hash.
    pub fn get_bytes(&self, hash: &str) -> Result<Vec<u8>, StorageError> {
        let path = self.blob_path(hash)?;
        let raw = fs::read(&path)
            .map_err(|err| StorageError::BlobIo(format!("read blob {hash} failed: {err}")))?;

        // Fast collision-free check: any raw uncompressed payload (even one starting with `CXPZ`)
        // matches its exact SHA-256 content address directly.
        if sha256_hex(&raw) == hash {
            return Ok(raw);
        }

        if let Some(compressed_body) = raw.strip_prefix(PLAIN_COMPRESSED_MAGIC) {
            let plaintext = decompress_lz77(compressed_body).map_err(|err| {
                StorageError::BlobIo(format!("compressed blob decompression failed: {err}"))
            })?;
            if sha256_hex(&plaintext) == hash {
                return Ok(plaintext);
            }
        }

        Err(StorageError::BlobIo(format!(
            "blob {hash} content digest mismatch"
        )))
    }

    /// Decrypts all legacy `v0.7.x` `<2-hex>/<sha256>.enc` (`CXB1`/`CXB2`) blobs under `root_dir`
    /// into verified `.blob` files without deleting `.enc` originals yet, keeping migration crash-safe.
    pub fn stage_legacy_encrypted_blobs_to_plaintext(
        &self,
        legacy_key: &[u8; 32],
    ) -> Result<usize, StorageError> {
        let mut converted = 0usize;
        let Ok(shards) = fs::read_dir(&self.root_dir) else {
            return Ok(0);
        };
        for shard_entry in shards {
            let shard_entry = shard_entry.map_err(|err| {
                StorageError::BlobIo(format!("read blob shard dir failed: {err}"))
            })?;
            let shard_path = shard_entry.path();
            if !shard_path.is_dir() {
                continue;
            }
            for file_entry in fs::read_dir(&shard_path).map_err(|err| {
                StorageError::BlobIo(format!("list blob shard entries failed: {err}"))
            })? {
                let file_entry = file_entry.map_err(|err| {
                    StorageError::BlobIo(format!("read blob shard file entry failed: {err}"))
                })?;
                let file_path = file_entry.path();
                if file_path.extension().and_then(|e| e.to_str()) != Some("enc") {
                    continue;
                }
                let Some(hash) = file_path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                    continue;
                }
                if self.blob_path(hash)?.exists() && self.get_bytes(hash).is_ok() {
                    continue;
                }
                let enc_raw = fs::read(&file_path).map_err(|err| {
                    StorageError::BlobIo(format!("read legacy encrypted blob {hash} failed: {err}"))
                })?;
                let plaintext = decrypt_legacy_cxb_bytes(&enc_raw, hash, legacy_key)?;
                let written_hash = self.put_bytes(&plaintext)?;
                if written_hash != hash {
                    return Err(StorageError::Crypto(format!(
                        "legacy blob {hash} re-hash mismatch ({written_hash})"
                    )));
                }
                converted += 1;
            }
        }
        Ok(converted)
    }

    /// Removes legacy `.enc` blob files whose corresponding `.blob` plaintext counterpart
    /// has already been staged and verified on disk.
    pub fn cleanup_migrated_legacy_enc_files(&self) {
        let Ok(shards) = fs::read_dir(&self.root_dir) else {
            return;
        };
        for shard_entry in shards.flatten() {
            let shard_path = shard_entry.path();
            if !shard_path.is_dir() {
                continue;
            }
            let Ok(files) = fs::read_dir(&shard_path) else {
                continue;
            };
            for file_entry in files.flatten() {
                let file_path = file_entry.path();
                if file_path.extension().and_then(|e| e.to_str()) != Some("enc") {
                    continue;
                }
                if let Some(hash) = file_path.file_stem().and_then(|s| s.to_str())
                    && self.blob_path(hash).is_ok_and(|p| p.is_file())
                {
                    let _ = fs::remove_file(&file_path);
                }
            }
        }
    }

    /// Slims oversized PNG images (> 256 KB) into lossless WebP when doing so reduces size
    /// by at least 10%, keeping the original bytes otherwise.
    pub fn optimize_image_bytes(png_bytes: &[u8]) -> (Vec<u8>, &'static str) {
        if png_bytes.len() < IMAGE_SLIM_MIN_BYTES || !png_bytes.starts_with(b"\x89PNG\r\n\x1A\n") {
            return (png_bytes.to_vec(), "PNG");
        }
        let Ok(decoded) = image::load_from_memory(png_bytes) else {
            return (png_bytes.to_vec(), "PNG");
        };
        let mut webp_buf = Cursor::new(Vec::new());
        if decoded.write_to(&mut webp_buf, ImageFormat::WebP).is_ok() {
            let webp_bytes = webp_buf.into_inner();
            if !webp_bytes.is_empty() && webp_bytes.len() * 10 < png_bytes.len() * 9 {
                return (webp_bytes, "WEBP");
            }
        }
        (png_bytes.to_vec(), "PNG")
    }

    /// Stores an image payload after optional lossless WebP slimming for large PNGs.
    /// Returns `(blob_hash, stored_plain_byte_size, format_tag)`.
    pub fn put_optimized_image(
        &self,
        png_bytes: &[u8],
    ) -> Result<(String, u64, &'static str), StorageError> {
        let (optimized, format_tag) = Self::optimize_image_bytes(png_bytes);
        let stored_len = optimized.len() as u64;
        let hash = self.put_bytes(&optimized)?;
        Ok((hash, stored_len, format_tag))
    }

    /// Stores the lossless optimized image payload and its `THUMB_MAX_EDGE` PNG thumbnail while
    /// decoding the source image at most once, avoiding dual full-frame RGBA spikes on 4K captures.
    pub fn put_optimized_image_with_thumbnail(
        &self,
        png_bytes: &[u8],
    ) -> Result<(String, u64, &'static str, Option<String>), StorageError> {
        let can_slim =
            png_bytes.len() >= IMAGE_SLIM_MIN_BYTES && png_bytes.starts_with(b"\x89PNG\r\n\x1A\n");
        let decoded = image::load_from_memory(png_bytes).ok();

        let (blob_ref, stored_len, format_tag) = if can_slim && let Some(ref img) = decoded {
            let mut webp_buf = Cursor::new(Vec::new());
            if img.write_to(&mut webp_buf, ImageFormat::WebP).is_ok() {
                let webp_bytes = webp_buf.into_inner();
                if !webp_bytes.is_empty() && webp_bytes.len() * 10 < png_bytes.len() * 9 {
                    let len = webp_bytes.len() as u64;
                    let hash = self.put_bytes(&webp_bytes)?;
                    (hash, len, "WEBP")
                } else {
                    let hash = self.put_bytes(png_bytes)?;
                    (hash, png_bytes.len() as u64, "PNG")
                }
            } else {
                let hash = self.put_bytes(png_bytes)?;
                (hash, png_bytes.len() as u64, "PNG")
            }
        } else {
            let hash = self.put_bytes(png_bytes)?;
            (hash, png_bytes.len() as u64, "PNG")
        };

        let thumb_ref = decoded.and_then(|img| {
            let (tw, th) = compute_downscaled_dimensions(img.width(), img.height(), THUMB_MAX_EDGE);
            let thumb = if tw < img.width() || th < img.height() {
                img.resize_exact(tw, th, FilterType::Triangle)
            } else {
                img
            };
            let encoded = encode_fast_png(&thumb).ok()?;
            self.put_bytes(&encoded).ok()
        });

        Ok((blob_ref, stored_len, format_tag, thumb_ref))
    }

    /// Reads an image blob and guarantees PNG output bytes.
    /// Already-PNG blobs pass through with zero re-encoding; lossless WebP-slimmed blobs
    /// are decoded and losslessly re-encoded back to PNG so downstream PNG consumers
    /// (clipboard write-back, OCR, native `.png` drag export) receive valid PNG bytes.
    pub fn get_image_png_bytes(&self, hash: &str) -> Result<Vec<u8>, StorageError> {
        let raw = self.get_bytes(hash)?;
        if raw.starts_with(b"\x89PNG\r\n\x1A\n") {
            return Ok(raw);
        }
        let decoded = image::load_from_memory(&raw).map_err(|err| {
            StorageError::BlobIo(format!("decode slimmed image blob {hash} failed: {err}"))
        })?;
        let mut out = Cursor::new(Vec::new());
        decoded
            .write_to(&mut out, ImageFormat::Png)
            .map_err(|err| {
                StorageError::BlobIo(format!("re-encode image blob to PNG failed: {err}"))
            })?;
        Ok(out.into_inner())
    }

    /// Generates and stores a fast PNG thumbnail (max edge 256px) for image payloads.
    pub fn put_image_thumbnail(&self, png_bytes: &[u8]) -> Result<String, StorageError> {
        let decoded = image::load_from_memory(png_bytes)
            .map_err(|err| StorageError::BlobIo(format!("decode image for thumb failed: {err}")))?;
        let (tw, th) =
            compute_downscaled_dimensions(decoded.width(), decoded.height(), THUMB_MAX_EDGE);
        let thumb = if tw < decoded.width() || th < decoded.height() {
            decoded.resize_exact(tw, th, FilterType::Triangle)
        } else {
            decoded
        };
        let encoded = encode_fast_png(&thumb)?;
        self.put_bytes(&encoded)
    }

    /// Deletes a blob file (and any leftover legacy `.enc` file) if present on disk.
    pub fn remove_if_exists(&self, hash: &str) -> Result<(), StorageError> {
        let path = self.blob_path(hash)?;
        if path.exists() {
            fs::remove_file(&path)
                .map_err(|err| StorageError::BlobIo(format!("remove blob failed: {err}")))?;
        }
        let legacy_path = self.legacy_enc_blob_path(hash)?;
        if legacy_path.exists() {
            let _ = fs::remove_file(&legacy_path);
        }
        Ok(())
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Returns the on-disk byte size of a specific CAS blob if present.
    pub fn blob_file_len(&self, hash: &str) -> u64 {
        self.blob_path(hash)
            .ok()
            .and_then(|p| fs::metadata(p).ok().map(|m| m.len()))
            .unwrap_or(0)
    }

    fn blob_path(&self, hash: &str) -> Result<PathBuf, StorageError> {
        if hash.len() < 4 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StorageError::BlobIo("malformed content hash".to_owned()));
        }
        Ok(self.root_dir.join(&hash[..2]).join(format!("{hash}.blob")))
    }

    fn legacy_enc_blob_path(&self, hash: &str) -> Result<PathBuf, StorageError> {
        if hash.len() < 4 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StorageError::BlobIo("malformed content hash".to_owned()));
        }
        Ok(self.root_dir.join(&hash[..2]).join(format!("{hash}.enc")))
    }
}

/// Authenticates and decrypts a legacy `v0.7.x` `CXB1`/`CXB2` XChaCha20-Poly1305 encrypted blob.
pub fn decrypt_legacy_cxb_bytes(
    raw: &[u8],
    expected_hash: &str,
    legacy_key: &[u8; 32],
) -> Result<Vec<u8>, StorageError> {
    let header_len = LEGACY_BLOB_MAGIC_V1.len() + NONCE_LEN;
    if raw.len() <= header_len {
        return Err(StorageError::Crypto(
            "invalid legacy encrypted blob header".to_owned(),
        ));
    }
    let magic = &raw[..LEGACY_BLOB_MAGIC_V1.len()];
    let is_compressed = if magic == LEGACY_BLOB_MAGIC_V1 {
        false
    } else if magic == LEGACY_BLOB_MAGIC_V2_COMPRESSED {
        true
    } else {
        return Err(StorageError::Crypto(
            "invalid legacy encrypted blob magic".to_owned(),
        ));
    };

    let nonce = XNonce::try_from(&raw[LEGACY_BLOB_MAGIC_V1.len()..header_len])
        .map_err(|_| StorageError::Crypto("invalid legacy blob nonce length".to_owned()))?;
    let ciphertext = &raw[header_len..];

    let cipher = XChaCha20Poly1305::new(legacy_key.into());
    let decrypted = cipher
        .decrypt(
            &nonce,
            Payload {
                msg: ciphertext,
                aad: expected_hash.as_bytes(),
            },
        )
        .map_err(|err| StorageError::Crypto(format!("legacy blob decrypt failed: {err}")))?;

    let plaintext = if is_compressed {
        decompress_lz77(&decrypted).map_err(|err| {
            StorageError::Crypto(format!(
                "compressed legacy blob integrity check failed: {err}"
            ))
        })?
    } else {
        decrypted
    };

    if sha256_hex(&plaintext) != expected_hash {
        return Err(StorageError::Crypto(
            "legacy blob content digest mismatch".to_owned(),
        ));
    }

    Ok(plaintext)
}

/// Writes a byte-authentic legacy `v0.7.x` `CXB1`/`CXB2` XChaCha20-Poly1305 `.enc` blob
/// for migration fixtures and cross-version decryption tests.
pub fn write_legacy_encrypted_blob_fixture(
    root_dir: &Path,
    legacy_key: &[u8; 32],
    plaintext: &[u8],
    allow_compress: bool,
) -> Result<String, StorageError> {
    let hash = sha256_hex(plaintext);
    let shard_dir = root_dir.join(&hash[..2]);
    fs::create_dir_all(&shard_dir)
        .map_err(|err| StorageError::BlobIo(format!("create fixture shard dir failed: {err}")))?;
    let enc_path = shard_dir.join(format!("{hash}.enc"));

    let (encoded, magic): (Vec<u8>, &[u8; 4]) = if allow_compress
        && plaintext.len() > COMPRESS_MIN_BYTES
        && !is_likely_precompressed(plaintext)
        && let Some(compressed) = compress_lz77(plaintext)
        && compressed.len().saturating_add(COMPRESS_MIN_SAVINGS_BYTES) < plaintext.len()
    {
        (compressed, LEGACY_BLOB_MAGIC_V2_COMPRESSED)
    } else {
        (plaintext.to_vec(), LEGACY_BLOB_MAGIC_V1)
    };

    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce_bytes);
    let cipher = XChaCha20Poly1305::new(legacy_key.into());
    let nonce = XNonce::from(nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: &encoded,
                aad: hash.as_bytes(),
            },
        )
        .map_err(|err| {
            StorageError::Crypto(format!("encrypt legacy blob fixture failed: {err}"))
        })?;

    let mut out = Vec::with_capacity(magic.len() + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(magic);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    fs::write(&enc_path, out)
        .map_err(|err| StorageError::BlobIo(format!("write legacy blob fixture failed: {err}")))?;
    Ok(hash)
}

impl BlobStorePort for BlobStore {
    fn put_bytes(&self, plaintext: &[u8]) -> Result<String, StorageError> {
        Self::put_bytes(self, plaintext)
    }

    fn put_uncompressed_bytes(&self, plaintext: &[u8]) -> Result<String, StorageError> {
        Self::put_uncompressed_bytes(self, plaintext)
    }

    fn get_bytes(&self, hash: &str) -> Result<Vec<u8>, StorageError> {
        Self::get_bytes(self, hash)
    }

    fn put_optimized_image(
        &self,
        png_bytes: &[u8],
    ) -> Result<(String, u64, &'static str), StorageError> {
        Self::put_optimized_image(self, png_bytes)
    }

    fn put_optimized_image_with_thumbnail(
        &self,
        png_bytes: &[u8],
    ) -> Result<(String, u64, &'static str, Option<String>), StorageError> {
        Self::put_optimized_image_with_thumbnail(self, png_bytes)
    }

    fn get_image_png_bytes(&self, hash: &str) -> Result<Vec<u8>, StorageError> {
        Self::get_image_png_bytes(self, hash)
    }

    fn put_image_thumbnail(&self, png_bytes: &[u8]) -> Result<String, StorageError> {
        Self::put_image_thumbnail(self, png_bytes)
    }

    fn remove_if_exists(&self, hash: &str) -> Result<(), StorageError> {
        Self::remove_if_exists(self, hash)
    }

    fn blob_file_len(&self, hash: &str) -> u64 {
        Self::blob_file_len(self, hash)
    }
}

/// Generates a random password containing uppercase, lowercase, digit, and symbol characters.
pub fn generate_strong_password(length: usize) -> String {
    const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
    const LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
    const DIGIT: &[u8] = b"23456789";
    const SYMBOL: &[u8] = b"!@#$%^&*-_+=?";
    const ALL: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%^&*-_+=?";

    let target_len = length.max(12);
    let mut rng = rand::rng();
    let mut chars = Vec::with_capacity(target_len);
    chars.push(UPPER[rng.random_range(0..UPPER.len())] as char);
    chars.push(LOWER[rng.random_range(0..LOWER.len())] as char);
    chars.push(DIGIT[rng.random_range(0..DIGIT.len())] as char);
    chars.push(SYMBOL[rng.random_range(0..SYMBOL.len())] as char);
    while chars.len() < target_len {
        chars.push(ALL[rng.random_range(0..ALL.len())] as char);
    }
    for i in (1..chars.len()).rev() {
        let j = rng.random_range(0..=i);
        chars.swap(i, j);
    }
    chars.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use proptest::collection::vec as prop_vec;
    use proptest::prelude::any;
    use proptest::test_runner::{Config, TestCaseError, TestRunner};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> std::io::Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "cbx_blob_test_{name}_{}_{}",
                std::process::id(),
                rand::random::<u64>()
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

    #[test]
    fn plaintext_blob_roundtrip_compression_magic_collision_safety_and_tamper_detection()
    -> TestResult {
        let dir = TempDirGuard::new("blob_plain")?;
        let store = BlobStore::new(dir.path().to_path_buf())?;

        // 1. Short raw payload stays readable directly on disk as `.blob`.
        let plain = b"open-plaintext-clipboard-payload-12345";
        let hash = store.put_bytes(plain)?;
        assert_eq!(store.get_bytes(&hash)?, plain);
        let blob_path = dir.path().join(&hash[..2]).join(format!("{hash}.blob"));
        assert_eq!(fs::read(&blob_path)?, plain);

        // 2. Payload beginning literally with `CXPZ` never collides with compressed magic.
        let literal_magic_payload = b"CXPZ-user-copied-literal-prefix-bytes";
        let magic_hash = store.put_uncompressed_bytes(literal_magic_payload)?;
        assert_eq!(store.get_bytes(&magic_hash)?, literal_magic_payload);

        // 3. Large repetitive payload compresses losslessly under `CXPZ`.
        let large_text = "repetitive-markdown-line-for-keyless-lz77\n".repeat(64);
        let large_hash = store.put_bytes(large_text.as_bytes())?;
        let large_path = dir
            .path()
            .join(&large_hash[..2])
            .join(format!("{large_hash}.blob"));
        let on_disk = fs::read(&large_path)?;
        assert!(on_disk.starts_with(PLAIN_COMPRESSED_MAGIC));
        assert!(on_disk.len() < large_text.len());
        assert_eq!(store.get_bytes(&large_hash)?, large_text.as_bytes());

        // 4. Corrupting on-disk bytes fails SHA-256 verification.
        let mut corrupted = fs::read(&blob_path)?;
        corrupted[0] ^= 0xFF;
        fs::write(&blob_path, corrupted)?;
        assert!(store.get_bytes(&hash).is_err());

        Ok(())
    }

    #[test]
    fn concurrent_put_same_payload_is_idempotent_without_sharing_violation() -> TestResult {
        let dir = TempDirGuard::new("concurrent_put")?;
        let store = Arc::new(BlobStore::new(dir.path().to_path_buf())?);

        const THREADS: usize = 16;
        for round in 0..12usize {
            let payload: Arc<Vec<u8>> = Arc::new(if round % 2 == 0 {
                format!("short-concurrent-payload-round-{round}").into_bytes()
            } else {
                format!("compressible-concurrent-payload-round-{round}-")
                    .repeat(64)
                    .into_bytes()
            });
            let expected_hash = sha256_hex(&payload);
            let barrier = Arc::new(Barrier::new(THREADS));
            let mut handles = Vec::with_capacity(THREADS);

            for _ in 0..THREADS {
                let s = Arc::clone(&store);
                let p = Arc::clone(&payload);
                let b = Arc::clone(&barrier);
                handles.push(std::thread::spawn(
                    move || -> Result<String, StorageError> {
                        b.wait();
                        s.put_bytes(&p)
                    },
                ));
            }

            for handle in handles {
                let actual_hash = handle
                    .join()
                    .map_err(|_| std::io::Error::other("worker thread panicked"))??;
                assert_eq!(actual_hash, expected_hash);
            }

            let loaded = store.get_bytes(&expected_hash)?;
            assert_eq!(loaded, *payload);

            let shard_dir = dir.path().join(&expected_hash[..2]);
            for entry in fs::read_dir(&shard_dir)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                assert!(
                    !name.ends_with(".tmp"),
                    "unexpected leftover temp file in blob shard: {name}"
                );
            }
        }

        Ok(())
    }

    #[test]
    fn blob_port_image_slimming_thumbnail_and_strong_password_generation() -> TestResult {
        let dir = TempDirGuard::new("image_and_port")?;
        let port: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().to_path_buf())?);

        // Oversized PNG (> 256 KB) slims via lossless WebP when savings >= 10% and re-encodes to PNG.
        let mut img = image::RgbaImage::new(512, 512);
        for y in 0..512u32 {
            for x in 0..512u32 {
                let r = ((x.wrapping_mul(7) ^ y.wrapping_mul(13)) & 0xFF) as u8;
                let g = ((x + y * 3) & 0xFF) as u8;
                let b = ((x ^ (y >> 1)) & 0xFF) as u8;
                img.put_pixel(x, y, image::Rgba([r, g, b, 255]));
            }
        }
        let mut png_cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img).write_to(&mut png_cursor, ImageFormat::Png)?;
        let png_bytes = png_cursor.into_inner();
        assert!(png_bytes.len() > IMAGE_SLIM_MIN_BYTES);

        let (img_hash, stored_len, fmt_tag) = port.put_optimized_image(&png_bytes)?;
        assert!(matches!(fmt_tag, "WEBP" | "PNG"));
        assert!(port.blob_file_len(&img_hash) > 0);
        assert_eq!(port.get_bytes(&img_hash)?.len() as u64, stored_len);

        let guaranteed_png = port.get_image_png_bytes(&img_hash)?;
        assert!(guaranteed_png.starts_with(b"\x89PNG\r\n\x1A\n"));
        let decoded = image::load_from_memory(&guaranteed_png)?;
        assert_eq!((decoded.width(), decoded.height()), (512, 512));

        let thumb_hash = port.put_image_thumbnail(&png_bytes)?;
        let thumb_png = port.get_image_png_bytes(&thumb_hash)?;
        let thumb_img = image::load_from_memory(&thumb_png)?;
        assert!(thumb_img.width() <= THUMB_MAX_EDGE && thumb_img.height() <= THUMB_MAX_EDGE);

        port.remove_if_exists(&img_hash)?;
        assert_eq!(port.blob_file_len(&img_hash), 0);

        let pwd = generate_strong_password(16);
        assert_eq!(pwd.len(), 16);
        assert!(pwd.chars().any(|c| c.is_ascii_uppercase()));
        assert!(pwd.chars().any(|c| c.is_ascii_lowercase()));
        assert!(pwd.chars().any(|c| c.is_ascii_digit()));

        Ok(())
    }

    #[test]
    fn proptest_legacy_cxb_blob_decryption_migrates_losslessly_and_rejects_tamper() -> TestResult {
        let dir = TempDirGuard::new("proptest_legacy_cxb")?;
        let keys = CryptoKeys::derive_from_master(&[0xA5u8; 32])?;
        let store = BlobStore::new(dir.path().to_path_buf())?;

        let mut config = Config::with_cases(48);
        config.failure_persistence = None;
        let mut runner = TestRunner::new(config);

        let strategy = (prop_vec(any::<u8>(), 0..2048), any::<usize>(), 1u8..=255u8);
        runner
            .run(&strategy, |(plaintext, tamper_seed, bit_mask)| {
                let hash = write_legacy_encrypted_blob_fixture(
                    dir.path(),
                    &keys.blob_key,
                    &plaintext,
                    true,
                )
                .map_err(|err| TestCaseError::fail(format!("write legacy fixture: {err}")))?;
                let enc_path = dir.path().join(&hash[..2]).join(format!("{hash}.enc"));
                let on_disk = fs::read(&enc_path)
                    .map_err(|err| TestCaseError::fail(format!("read encrypted blob: {err}")))?;

                // Tampered legacy ciphertext must be rejected before staging any `.blob` file.
                let tamper_idx = tamper_seed % on_disk.len();
                let mut tampered = on_disk.clone();
                tampered[tamper_idx] ^= bit_mask;
                if decrypt_legacy_cxb_bytes(&tampered, &hash, &keys.blob_key).is_ok() {
                    let _ = fs::remove_file(&enc_path);
                    return Err(TestCaseError::fail(
                        "expected tampered legacy blob to fail AEAD authentication",
                    ));
                }

                // Authentic legacy `.enc` stages cleanly into verified `.blob` and cleans up `.enc`.
                store
                    .stage_legacy_encrypted_blobs_to_plaintext(&keys.blob_key)
                    .map_err(|err| TestCaseError::fail(format!("stage legacy blobs: {err}")))?;
                let restored = store
                    .get_bytes(&hash)
                    .map_err(|err| TestCaseError::fail(format!("get migrated blob: {err}")))?;
                store.cleanup_migrated_legacy_enc_files();

                let enc_still_exists = enc_path.exists();
                let _ = store.remove_if_exists(&hash);

                if restored != plaintext {
                    return Err(TestCaseError::fail("migrated plaintext mismatch"));
                }
                if enc_still_exists {
                    return Err(TestCaseError::fail(
                        "legacy .enc file should be removed after cleanup",
                    ));
                }

                Ok(())
            })
            .map_err(|err| std::io::Error::other(err.to_string()))?;

        Ok(())
    }

    #[test]
    fn property_compute_downscaled_dimensions_bounds_both_axes_and_never_upscales() {
        for &max_edge in &[64_u32, 256, 1024, 2048] {
            for &(w, h) in &[
                (1, 1),
                (32, 32),
                (256, 256),
                (1920, 1080),
                (3840, 2160),
                (7680, 4320),
                (100, 6000),
                (6000, 100),
                (1280, 720),
            ] {
                let (ow, oh) = compute_downscaled_dimensions(w, h, max_edge);
                assert!(ow >= 1 && oh >= 1);
                assert!(ow <= max_edge && oh <= max_edge);
                assert!(ow <= w && oh <= h);
                if w <= max_edge && h <= max_edge {
                    assert_eq!((ow, oh), (w, h));
                } else {
                    assert_eq!(ow.max(oh), max_edge);
                }
            }
        }
    }

    #[test]
    fn counterexample_downscale_image_for_gpu_budget_bounds_large_png_and_passthroughs_small()
    -> TestResult {
        let dir = TempDirGuard::new("downscale_gpu_budget")?;
        let store = BlobStore::new(dir.path().to_path_buf())?;

        // Build a 1600x900 PNG and verify thumb/preview downscaling + single-decode ingest.
        let large_img =
            image::DynamicImage::ImageRgba8(image::RgbaImage::from_fn(1600, 900, |x, y| {
                image::Rgba([(x % 256) as u8, (y % 256) as u8, ((x ^ y) % 256) as u8, 255])
            }));
        let large_png = encode_fast_png(&large_img)?;

        let thumb = downscale_image_for_gpu_budget(&large_png, 256)
            .ok_or("expected thumb downscale result")?;
        assert!(thumb.was_resized);
        assert_eq!((thumb.orig_w, thumb.orig_h), (1600, 900));
        assert!(thumb.out_w <= 256 && thumb.out_h <= 256);
        assert_eq!(thumb.out_w.max(thumb.out_h), 256);

        let preview = downscale_image_for_gpu_budget(&large_png, 1024)
            .ok_or("expected preview downscale result")?;
        assert!(preview.was_resized);
        assert_eq!((preview.orig_w, preview.orig_h), (1600, 900));
        assert!(preview.out_w <= 1024 && preview.out_h <= 1024);

        // Small PNG must pass through untouched without re-encoding.
        let small_img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            120,
            80,
            image::Rgba([1, 2, 3, 255]),
        ));
        let small_png = encode_fast_png(&small_img)?;
        let passthrough =
            downscale_image_for_gpu_budget(&small_png, 256).ok_or("expected passthrough result")?;
        assert!(!passthrough.was_resized);
        assert_eq!(passthrough.bytes, small_png);

        // Single-decode ingest stores lossless full payload plus bounded thumbnail.
        let (blob_hash, stored_size, _tag, thumb_hash) =
            store.put_optimized_image_with_thumbnail(&large_png)?;
        assert!(stored_size > 0);
        let restored = store.get_image_png_bytes(&blob_hash)?;
        let restored_decoded = image::load_from_memory(&restored)?;
        assert_eq!(
            (restored_decoded.width(), restored_decoded.height()),
            (1600, 900)
        );

        let thumb_ref = thumb_hash.ok_or("expected generated thumbnail ref")?;
        let thumb_bytes = store.get_bytes(&thumb_ref)?;
        let thumb_decoded = image::load_from_memory(&thumb_bytes)?;
        assert!(
            thumb_decoded.width() <= THUMB_MAX_EDGE && thumb_decoded.height() <= THUMB_MAX_EDGE
        );
        Ok(())
    }

    #[test]
    fn decode_image_to_bgra_for_gpu_downscales_swaps_rb_and_avoids_overcapacity() -> TestResult {
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            400,
            200,
            image::Rgba([0x12, 0x34, 0x56, 0xFF]),
        ));
        let png = encode_fast_png(&img)?;

        let bounded =
            decode_image_to_bgra_for_gpu(&png, 100).ok_or("expected bounded BGRA output")?;
        assert!(bounded.was_resized);
        assert_eq!((bounded.orig_w, bounded.orig_h), (400, 200));
        assert_eq!((bounded.out_w, bounded.out_h), (100, 50));
        assert_eq!(bounded.bgra.len(), 100 * 50 * 4);
        assert_eq!(bounded.bgra.capacity(), bounded.bgra.len());
        // RGBA [0x12, 0x34, 0x56, 0xFF] must become BGRA [0x56, 0x34, 0x12, 0xFF].
        assert_eq!(&bounded.bgra[0..4], &[0x56, 0x34, 0x12, 0xFF]);

        let passthrough =
            decode_image_to_bgra_for_gpu(&png, 800).ok_or("expected unresized BGRA output")?;
        assert!(!passthrough.was_resized);
        assert_eq!((passthrough.out_w, passthrough.out_h), (400, 200));
        assert_eq!(&passthrough.bgra[0..4], &[0x56, 0x34, 0x12, 0xFF]);
        Ok(())
    }
}
