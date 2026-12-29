//! Standardized error hierarchy across storage, platform backends, OCR, archives, and self-updates.
//!
//! Every fallible payload variant carries an [`ErrorDetail`] with a stable machine-readable
//! [`ErrorCode`] and a human-readable message, so callers can branch on classification without
//! matching display text. Constructor helpers (`StorageError::database(msg)` and friends) build
//! the structured payload for the variant's default code.

use std::fmt;

use thiserror::Error;

/// Stable machine-readable classification for every ClipboardX error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    Config,
    Validation,
    Keyring,
    Database,
    CommitUncertain,
    Crypto,
    BlobIo,
    VaultKeyMismatch,
    NotFound,
    Conflict,
    Clipboard,
    AckUncertain,
    Hotkey,
    Tray,
    Window,
    InputSimulation,
    Unsupported,
    OcrUnavailable,
    OcrInference,
    OcrPluginInvalid,
    ArchiveInvalidFormat,
    ArchiveIo,
    UpdaterNetwork,
    UpdaterInstall,
    UpdaterVerificationFailed,
    VaultLocked,
    InvalidMasterPassword,
    VaultPassphraseTooShort,
    ElevatedTargetBlocked,
    SecureInputBlocked,
    AccessibilityPermissionDenied,
    ModifiersHeld,
    PasteKeyNotSent,
    PasteClipboardChanged,
    PasteConfidential,
    PasteTransferBusy,
    PasteSuperseded,
    ArchiveBadPassphrase,
}

impl ErrorCode {
    /// Returns a stable dotted string identifier suitable for logs, diagnostics and tests.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Validation => "validation",
            Self::Keyring => "storage.keyring",
            Self::Database => "storage.database",
            Self::CommitUncertain => "storage.commit_uncertain",
            Self::Crypto => "storage.crypto",
            Self::BlobIo => "storage.blob_io",
            Self::VaultKeyMismatch => "storage.vault_key_mismatch",
            Self::NotFound => "storage.not_found",
            Self::Conflict => "storage.conflict",
            Self::Clipboard => "platform.clipboard",
            Self::AckUncertain => "platform.ack_uncertain",
            Self::Hotkey => "platform.hotkey",
            Self::Tray => "platform.tray",
            Self::Window => "platform.window",
            Self::InputSimulation => "platform.input_simulation",
            Self::Unsupported => "platform.unsupported",
            Self::OcrUnavailable => "ocr.unavailable",
            Self::OcrInference => "ocr.inference",
            Self::OcrPluginInvalid => "ocr.plugin_invalid",
            Self::ArchiveInvalidFormat => "archive.invalid_format",
            Self::ArchiveIo => "archive.io",
            Self::UpdaterNetwork => "updater.network",
            Self::UpdaterInstall => "updater.install",
            Self::UpdaterVerificationFailed => "updater.verification_failed",
            Self::VaultLocked => "storage.vault_locked",
            Self::InvalidMasterPassword => "storage.invalid_master_password",
            Self::VaultPassphraseTooShort => "storage.vault_passphrase_too_short",
            Self::ElevatedTargetBlocked => "platform.elevated_target_blocked",
            Self::SecureInputBlocked => "platform.secure_input_blocked",
            Self::AccessibilityPermissionDenied => "platform.accessibility_permission_denied",
            Self::ModifiersHeld => "platform.modifiers_held",
            Self::PasteKeyNotSent => "platform.paste_key_not_sent",
            Self::PasteClipboardChanged => "platform.paste_clipboard_changed",
            Self::PasteConfidential => "platform.paste_confidential",
            Self::PasteTransferBusy => "platform.paste_transfer_busy",
            Self::PasteSuperseded => "platform.paste_superseded",
            Self::ArchiveBadPassphrase => "archive.bad_passphrase",
        }
    }
}

/// Structured payload for error variants that carry diagnostic detail.
///
/// `Display` prints only the human-readable message so existing log lines and UI mappings stay
/// byte-compatible; the classification is available through [`Self::code`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorDetail {
    code: ErrorCode,
    message: String,
}

impl ErrorDetail {
    /// Builds a detail payload from its classification and human-readable message.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Returns the stable classification code.
    pub const fn code(&self) -> ErrorCode {
        self.code
    }

    /// Returns the human-readable diagnostic message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ErrorDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Top-level standardized error type for ClipboardX.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ClipboardXError {
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),

    #[error("platform bridge error: {0}")]
    Platform(#[from] PlatformError),

    #[error("OCR error: {0}")]
    Ocr(#[from] OcrError),

    #[error("archive error: {0}")]
    Archive(#[from] ArchiveError),

    #[error("updater error: {0}")]
    Updater(#[from] UpdaterError),

    #[error("configuration error: {0}")]
    Config(ErrorDetail),

    #[error("validation error: {0}")]
    Validation(ErrorDetail),
}

impl ClipboardXError {
    /// Builds a configuration error with the [`ErrorCode::Config`] classification.
    pub fn config(message: impl Into<String>) -> Self {
        Self::Config(ErrorDetail::new(ErrorCode::Config, message))
    }

    /// Builds a validation error with the [`ErrorCode::Validation`] classification.
    pub fn validation(message: impl Into<String>) -> Self {
        Self::Validation(ErrorDetail::new(ErrorCode::Validation, message))
    }

    /// Returns the stable classification code of this error.
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Storage(err) => err.code(),
            Self::Platform(err) => err.code(),
            Self::Ocr(err) => err.code(),
            Self::Archive(err) => err.code(),
            Self::Updater(err) => err.code(),
            Self::Config(_) => ErrorCode::Config,
            Self::Validation(_) => ErrorCode::Validation,
        }
    }
}

/// Encrypted persistence, keyring, and vault errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StorageError {
    #[error("keyring access failed: {0}")]
    Keyring(ErrorDetail),

    #[error("database error: {0}")]
    Database(ErrorDetail),

    #[error("history query interrupted")]
    QueryInterrupted,

    #[error("database commit outcome uncertain: {0}")]
    CommitUncertain(ErrorDetail),

    #[error("encryption/decryption failed or authentication tag mismatch: {0}")]
    Crypto(ErrorDetail),

    #[error("blob I/O error: {0}")]
    BlobIo(ErrorDetail),

    #[error("account vault is locked")]
    VaultLocked,

    #[error("invalid master password")]
    InvalidMasterPassword,

    #[error("vault passphrase is shorter than the minimum length")]
    VaultPassphraseTooShort,

    #[error("vault database key mismatch: {0}")]
    VaultKeyMismatch(ErrorDetail),

    #[error("record not found: {0}")]
    NotFound(ErrorDetail),

    #[error("record conflict: {0}")]
    Conflict(ErrorDetail),
}

impl StorageError {
    /// Builds a [`StorageError::Keyring`] with its structured detail.
    pub fn keyring(message: impl Into<String>) -> Self {
        Self::Keyring(ErrorDetail::new(ErrorCode::Keyring, message))
    }
    /// Builds a [`StorageError::Database`] with its structured detail.
    pub fn database(message: impl Into<String>) -> Self {
        Self::Database(ErrorDetail::new(ErrorCode::Database, message))
    }
    /// Builds a [`StorageError::CommitUncertain`] when a transaction failed at commit and its
    /// durability outcome cannot be confirmed from the error alone.
    pub fn commit_uncertain(message: impl Into<String>) -> Self {
        Self::CommitUncertain(ErrorDetail::new(ErrorCode::CommitUncertain, message))
    }
    /// Builds a [`StorageError::Crypto`] with its structured detail.
    pub fn crypto(message: impl Into<String>) -> Self {
        Self::Crypto(ErrorDetail::new(ErrorCode::Crypto, message))
    }
    /// Builds a [`StorageError::BlobIo`] with its structured detail.
    pub fn blob_io(message: impl Into<String>) -> Self {
        Self::BlobIo(ErrorDetail::new(ErrorCode::BlobIo, message))
    }
    /// Builds a [`StorageError::VaultKeyMismatch`] with its structured detail.
    pub fn vault_key_mismatch(message: impl Into<String>) -> Self {
        Self::VaultKeyMismatch(ErrorDetail::new(ErrorCode::VaultKeyMismatch, message))
    }
    /// Builds a [`StorageError::NotFound`] with its structured detail.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(ErrorDetail::new(ErrorCode::NotFound, message))
    }
    /// Builds a [`StorageError::Conflict`] with its structured detail.
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(ErrorDetail::new(ErrorCode::Conflict, message))
    }
    /// Returns the stable classification code of this error.
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::Keyring(_) => ErrorCode::Keyring,
            Self::Database(_) | Self::QueryInterrupted => ErrorCode::Database,
            Self::CommitUncertain(_) => ErrorCode::CommitUncertain,
            Self::Crypto(_) => ErrorCode::Crypto,
            Self::BlobIo(_) => ErrorCode::BlobIo,
            Self::VaultLocked => ErrorCode::VaultLocked,
            Self::InvalidMasterPassword => ErrorCode::InvalidMasterPassword,
            Self::VaultPassphraseTooShort => ErrorCode::VaultPassphraseTooShort,
            Self::VaultKeyMismatch(_) => ErrorCode::VaultKeyMismatch,
            Self::NotFound(_) => ErrorCode::NotFound,
            Self::Conflict(_) => ErrorCode::Conflict,
        }
    }
}

/// Native OS windowing, clipboard, hotkey, tray, and synthetic input errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PlatformError {
    #[error("clipboard operation failed: {0}")]
    Clipboard(ErrorDetail),

    #[error("IPC command acknowledgement uncertain (command may have executed): {0}")]
    AckUncertain(ErrorDetail),

    #[error("global hotkey registration failed: {0}")]
    Hotkey(ErrorDetail),

    #[error("system tray initialization failed: {0}")]
    Tray(ErrorDetail),

    #[error("window control or focus restoration failed: {0}")]
    Window(ErrorDetail),

    #[error("input simulation failed: {0}")]
    InputSimulation(ErrorDetail),

    #[error("target window is elevated (UAC); copied to clipboard without simulated paste")]
    ElevatedTargetBlocked,

    #[error("macOS Secure Event Input is active; copied to clipboard without simulated paste")]
    SecureInputBlocked,

    #[error("OS Accessibility permission denied; copied to clipboard without simulated paste")]
    AccessibilityPermissionDenied,

    #[error("paste cancelled while modifier keys are still held; copied to clipboard")]
    ModifiersHeld,

    #[error("the system did not accept the paste key")]
    PasteKeyNotSent,

    #[error("clipboard ownership changed before paste")]
    PasteClipboardChanged,

    #[error("ordinary paste blocked for confidential clipboard contents")]
    PasteConfidential,

    #[error("another clipboard transfer is in progress")]
    PasteTransferBusy,

    #[error("paste superseded by a newer input action")]
    PasteSuperseded,

    #[error("operation unsupported in current desktop session: {0}")]
    Unsupported(ErrorDetail),
}

impl PlatformError {
    /// Builds a [`PlatformError::Clipboard`] with its structured detail.
    pub fn clipboard(message: impl Into<String>) -> Self {
        Self::Clipboard(ErrorDetail::new(ErrorCode::Clipboard, message))
    }
    /// Builds a [`PlatformError::AckUncertain`] with its structured detail.
    pub fn ack_uncertain(message: impl Into<String>) -> Self {
        Self::AckUncertain(ErrorDetail::new(ErrorCode::AckUncertain, message))
    }
    /// Builds a [`PlatformError::Hotkey`] with its structured detail.
    pub fn hotkey(message: impl Into<String>) -> Self {
        Self::Hotkey(ErrorDetail::new(ErrorCode::Hotkey, message))
    }
    /// Builds a [`PlatformError::Tray`] with its structured detail.
    pub fn tray(message: impl Into<String>) -> Self {
        Self::Tray(ErrorDetail::new(ErrorCode::Tray, message))
    }
    /// Builds a [`PlatformError::Window`] with its structured detail.
    pub fn window(message: impl Into<String>) -> Self {
        Self::Window(ErrorDetail::new(ErrorCode::Window, message))
    }
    /// Builds a [`PlatformError::InputSimulation`] with its structured detail.
    pub fn input_simulation(message: impl Into<String>) -> Self {
        Self::InputSimulation(ErrorDetail::new(ErrorCode::InputSimulation, message))
    }
    /// Builds a [`PlatformError::Unsupported`] with its structured detail.
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::Unsupported(ErrorDetail::new(ErrorCode::Unsupported, message))
    }
    /// Returns the stable classification code of this error.
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::Clipboard(_) => ErrorCode::Clipboard,
            Self::AckUncertain(_) => ErrorCode::AckUncertain,
            Self::Hotkey(_) => ErrorCode::Hotkey,
            Self::Tray(_) => ErrorCode::Tray,
            Self::Window(_) => ErrorCode::Window,
            Self::InputSimulation(_) => ErrorCode::InputSimulation,
            Self::ElevatedTargetBlocked => ErrorCode::ElevatedTargetBlocked,
            Self::SecureInputBlocked => ErrorCode::SecureInputBlocked,
            Self::AccessibilityPermissionDenied => ErrorCode::AccessibilityPermissionDenied,
            Self::ModifiersHeld => ErrorCode::ModifiersHeld,
            Self::PasteKeyNotSent => ErrorCode::PasteKeyNotSent,
            Self::PasteClipboardChanged => ErrorCode::PasteClipboardChanged,
            Self::PasteConfidential => ErrorCode::PasteConfidential,
            Self::PasteTransferBusy => ErrorCode::PasteTransferBusy,
            Self::PasteSuperseded => ErrorCode::PasteSuperseded,
            Self::Unsupported(_) => ErrorCode::Unsupported,
        }
    }
}

/// Native or sidecar OCR recognition and plugin installation errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OcrError {
    #[error("OCR provider unavailable: {0}")]
    Unavailable(ErrorDetail),

    #[error("OCR recognition failed: {0}")]
    Inference(ErrorDetail),

    #[error("invalid OCR plugin manifest or checksum mismatch: {0}")]
    PluginInvalid(ErrorDetail),
}

impl OcrError {
    /// Builds an [`OcrError::Unavailable`] with its structured detail.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::Unavailable(ErrorDetail::new(ErrorCode::OcrUnavailable, message))
    }
    /// Builds an [`OcrError::Inference`] with its structured detail.
    pub fn inference(message: impl Into<String>) -> Self {
        Self::Inference(ErrorDetail::new(ErrorCode::OcrInference, message))
    }
    /// Builds an [`OcrError::PluginInvalid`] with its structured detail.
    pub fn plugin_invalid(message: impl Into<String>) -> Self {
        Self::PluginInvalid(ErrorDetail::new(ErrorCode::OcrPluginInvalid, message))
    }
    /// Returns the stable classification code of this error.
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::Unavailable(_) => ErrorCode::OcrUnavailable,
            Self::Inference(_) => ErrorCode::OcrInference,
            Self::PluginInvalid(_) => ErrorCode::OcrPluginInvalid,
        }
    }
}

/// Encrypted `.cbx` backup archive import/export errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ArchiveError {
    #[error("invalid archive format: {0}")]
    InvalidFormat(ErrorDetail),

    #[error("incorrect passphrase or corrupted archive payload")]
    BadPassphrase,

    #[error("archive I/O error: {0}")]
    Io(ErrorDetail),
}

impl ArchiveError {
    /// Builds an [`ArchiveError::InvalidFormat`] with its structured detail.
    pub fn invalid_format(message: impl Into<String>) -> Self {
        Self::InvalidFormat(ErrorDetail::new(ErrorCode::ArchiveInvalidFormat, message))
    }
    /// Builds an [`ArchiveError::Io`] with its structured detail.
    pub fn io(message: impl Into<String>) -> Self {
        Self::Io(ErrorDetail::new(ErrorCode::ArchiveIo, message))
    }
    /// Returns the stable classification code of this error.
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::InvalidFormat(_) => ErrorCode::ArchiveInvalidFormat,
            Self::BadPassphrase => ErrorCode::ArchiveBadPassphrase,
            Self::Io(_) => ErrorCode::ArchiveIo,
        }
    }
}

/// Signed release check, verification, and atomic installation errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum UpdaterError {
    #[error("update request failed: {0}")]
    Network(ErrorDetail),

    #[error("signature or SHA-256 verification failed")]
    VerificationFailed,

    #[error("failed to apply update: {0}")]
    Install(ErrorDetail),
}

impl UpdaterError {
    /// Builds an [`UpdaterError::Network`] with its structured detail.
    pub fn network(message: impl Into<String>) -> Self {
        Self::Network(ErrorDetail::new(ErrorCode::UpdaterNetwork, message))
    }
    /// Builds an [`UpdaterError::Install`] with its structured detail.
    pub fn install(message: impl Into<String>) -> Self {
        Self::Install(ErrorDetail::new(ErrorCode::UpdaterInstall, message))
    }
    /// Returns the stable classification code of this error.
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::Network(_) => ErrorCode::UpdaterNetwork,
            Self::VerificationFailed => ErrorCode::UpdaterVerificationFailed,
            Self::Install(_) => ErrorCode::UpdaterInstall,
        }
    }
}

/// Convenient result alias using [`ClipboardXError`].
pub type Result<T> = std::result::Result<T, ClipboardXError>;
