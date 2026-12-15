//! Cross-subsystem events, port traits, tray actions, and release metadata contracts.

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{CapturedClipboardEvent, OcrError, StorageError, UpdateChannel, UpdaterError};

/// Opaque handle representing a previously focused external OS window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ForegroundWindowToken(pub isize);

/// Global hotkey events dispatched from OS hotkey listeners and low-level hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyEventKind {
    TogglePanelPressed,
    TogglePanelReleased,
    ToggleCompactPressed,
    TogglePausePressed,
    AdvancePasteQueuePressed,
}

/// Control keys used by the account vault autofill sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SimulatedKey {
    Tab,
    Enter,
}

/// Actions triggered from the system tray icon, native Linux tray menu, or custom GPUI tray menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowOrHide,
    OpenMenu { x: i32, y: i32 },
    TogglePause,
    IgnoreNextCopy,
    OpenSettings,
    Quit,
}

/// Alias matching cross-crate tray menu action naming.
pub type TrayMenuAction = TrayAction;

/// Localized label snapshot for OS-native tray menus (Linux KSNI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeTrayLabels {
    pub show_hide: String,
    pub pause_toggle: String,
    pub ignore_next_copy: String,
    pub settings: String,
    pub quit: String,
}

/// Signal sent by a secondary ClipboardX process to wake or toggle the running primary instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SingleInstanceWakeup {
    Wake,
    Toggle,
}

/// OS secret storage port supporting both real OS keyrings, `0o600` local key files, and test doubles.
pub trait SecretStore: Send + Sync {
    fn get_or_create_master_key(&self) -> Result<Zeroizing<Vec<u8>>, StorageError>;
    fn save_vault_trusted_dek(&self, dek: &[u8]) -> Result<(), StorageError>;
    fn load_vault_trusted_dek(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError>;
    fn clear_vault_trusted_dek(&self) -> Result<(), StorageError>;
}

/// Content-addressed encrypted blob storage port consumed by history repositories and engines.
pub trait BlobStorePort: Send + Sync {
    fn put_bytes(&self, plaintext: &[u8]) -> Result<String, StorageError>;
    fn put_uncompressed_bytes(&self, plaintext: &[u8]) -> Result<String, StorageError>;
    fn get_bytes(&self, hash: &str) -> Result<Vec<u8>, StorageError>;
    fn put_optimized_image(
        &self,
        png_bytes: &[u8],
    ) -> Result<(String, u64, &'static str), StorageError>;
    /// Stores the optimized lossless image payload and its thumbnail in a single decode pass
    /// whenever supported by the backend, halving peak memory during large screenshot capture.
    fn put_optimized_image_with_thumbnail(
        &self,
        png_bytes: &[u8],
    ) -> Result<(String, u64, &'static str, Option<String>), StorageError> {
        let (blob_ref, stored_size, format_tag) = self.put_optimized_image(png_bytes)?;
        let thumb_ref = self.put_image_thumbnail(png_bytes).ok();
        Ok((blob_ref, stored_size, format_tag, thumb_ref))
    }
    fn get_image_png_bytes(&self, hash: &str) -> Result<Vec<u8>, StorageError>;
    fn put_image_thumbnail(&self, png_bytes: &[u8]) -> Result<String, StorageError>;
    fn remove_if_exists(&self, hash: &str) -> Result<(), StorageError>;
    fn blob_file_len(&self, hash: &str) -> u64;
}

/// Recognized text payload returned by an OCR provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrOutput {
    pub full_text: String,
    pub provider_id: String,
}

/// Pluggable OCR backend port (WinRT / macOS Vision / external JSON-RPC sidecar).
pub trait OcrProvider: Send + Sync {
    fn id(&self) -> &str;
    fn display_name(&self) -> &str;
    fn is_available(&self) -> bool;
    fn recognize_png(
        &self,
        png_bytes: &[u8],
        lang_hint: Option<&str>,
    ) -> Result<OcrOutput, OcrError>;
}

/// Metadata for an available signed release update.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UpdateReleaseInfo {
    pub version: String,
    pub published_at: String,
    pub release_url: String,
    pub notes: String,
    pub download_url: String,
    pub sha256_hex: String,
    pub signature_hex: String,
}

impl UpdateReleaseInfo {
    /// Returns the short `YYYY-MM-DD` date slice when `published_at` is an ISO-8601 timestamp.
    pub fn published_date(&self) -> &str {
        let trimmed = self.published_at.trim();
        if let Some((date_part, _)) = trimmed.split_once('T') {
            date_part
        } else {
            trimmed
        }
    }

    /// Parses human-readable changelog bullet points from `notes`, stripping Markdown list markers
    /// and bold asterisks while skipping headings and `Full Changelog:` trailers.
    pub fn note_items(&self) -> Vec<String> {
        let mut items = Vec::new();
        for raw in self.notes.lines() {
            let line = raw.trim();
            if line.is_empty()
                || line.starts_with('#')
                || line.starts_with("**Full Changelog**")
                || line.starts_with("Full Changelog:")
            {
                continue;
            }
            let stripped = line
                .strip_prefix("• ")
                .or_else(|| line.strip_prefix("- "))
                .or_else(|| line.strip_prefix("* "))
                .or_else(|| line.strip_prefix("•"))
                .unwrap_or(line)
                .replace("**", "");
            let cleaned = stripped.trim();
            if !cleaned.is_empty() {
                items.push(cleaned.to_owned());
            }
        }
        items
    }

    /// Returns the first meaningful changelog line for compact single-line banner summaries.
    pub fn headline_note(&self) -> Option<String> {
        self.note_items().into_iter().next()
    }
}

/// Background updater client port.
pub trait UpdateClient: Send + Sync {
    fn check_latest(
        &self,
        channel: UpdateChannel,
    ) -> Result<Option<UpdateReleaseInfo>, UpdaterError>;
}

/// Callback invoked when the clipboard monitor captures a valid non-confidential item.
pub type ClipboardEventHandler = Box<dyn Fn(CapturedClipboardEvent) + Send + Sync>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_date_and_changelog_bullets() {
        let info = UpdateReleaseInfo {
            version: "0.3.2".to_owned(),
            published_at: "2026-12-03T08:48:00Z".to_owned(),
            release_url: "https://github.com/GXSZone/ClipboardX/releases/tag/v0.3.2".to_owned(),
            notes: "### ✨ 新功能\n• **收藏升级**：全面替换为收藏与星标\n- 第二条说明\n**Full Changelog**: https://example.com".to_owned(),
            download_url: "https://example.com/app.zip".to_owned(),
            sha256_hex: "aa".repeat(32),
            signature_hex: "bb".repeat(64),
        };

        assert_eq!(info.published_date(), "2026-12-03");
        let items = info.note_items();
        assert_eq!(
            items,
            vec![
                "收藏升级：全面替换为收藏与星标".to_owned(),
                "第二条说明".to_owned(),
            ]
        );
        assert_eq!(
            info.headline_note().as_deref(),
            Some("收藏升级：全面替换为收藏与星标")
        );
    }
}
