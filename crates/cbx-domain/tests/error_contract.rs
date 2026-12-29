//! Contract tests for the structured error payloads in `cbx-domain`: stable [`ErrorCode`]
//! classification, helper constructors, Display compatibility and `From` conversions.

use cbx_domain::{
    ArchiveError, ClipboardXError, ErrorCode, ErrorDetail, OcrError, PlatformError, StorageError,
    UpdaterError,
};

#[test]
fn error_detail_exposes_code_and_message_and_displays_message_only() {
    let detail = ErrorDetail::new(ErrorCode::Database, "boom");
    assert_eq!(detail.code(), ErrorCode::Database);
    assert_eq!(detail.message(), "boom");
    assert_eq!(detail.to_string(), "boom");
}

#[test]
fn error_codes_have_unique_non_empty_dotted_names() {
    let codes = [
        ErrorCode::Config,
        ErrorCode::Validation,
        ErrorCode::Keyring,
        ErrorCode::Database,
        ErrorCode::Crypto,
        ErrorCode::BlobIo,
        ErrorCode::VaultKeyMismatch,
        ErrorCode::NotFound,
        ErrorCode::Conflict,
        ErrorCode::Clipboard,
        ErrorCode::AckUncertain,
        ErrorCode::Hotkey,
        ErrorCode::Tray,
        ErrorCode::Window,
        ErrorCode::InputSimulation,
        ErrorCode::Unsupported,
        ErrorCode::OcrUnavailable,
        ErrorCode::OcrInference,
        ErrorCode::OcrPluginInvalid,
        ErrorCode::ArchiveInvalidFormat,
        ErrorCode::ArchiveIo,
        ErrorCode::UpdaterNetwork,
        ErrorCode::UpdaterInstall,
        ErrorCode::UpdaterVerificationFailed,
        ErrorCode::VaultLocked,
        ErrorCode::InvalidMasterPassword,
        ErrorCode::VaultPassphraseTooShort,
        ErrorCode::ElevatedTargetBlocked,
        ErrorCode::SecureInputBlocked,
        ErrorCode::AccessibilityPermissionDenied,
        ErrorCode::ModifiersHeld,
        ErrorCode::PasteKeyNotSent,
        ErrorCode::PasteClipboardChanged,
        ErrorCode::PasteConfidential,
        ErrorCode::PasteTransferBusy,
        ErrorCode::PasteSuperseded,
        ErrorCode::ArchiveBadPassphrase,
    ];
    let mut names = std::collections::BTreeSet::new();
    for code in codes {
        let name = code.as_str();
        assert!(!name.is_empty());
        assert!(names.insert(name), "duplicate ErrorCode name: {name}");
    }
}

#[test]
fn storage_error_helpers_classify_and_preserve_display_prefix() {
    let cases: Vec<(StorageError, ErrorCode, &str)> = vec![
        (
            StorageError::keyring("k"),
            ErrorCode::Keyring,
            "keyring access failed: k",
        ),
        (
            StorageError::database("d"),
            ErrorCode::Database,
            "database error: d",
        ),
        (
            StorageError::crypto("c"),
            ErrorCode::Crypto,
            "encryption/decryption failed or authentication tag mismatch: c",
        ),
        (
            StorageError::blob_io("b"),
            ErrorCode::BlobIo,
            "blob I/O error: b",
        ),
        (
            StorageError::vault_key_mismatch("v"),
            ErrorCode::VaultKeyMismatch,
            "vault database key mismatch: v",
        ),
        (
            StorageError::not_found("n"),
            ErrorCode::NotFound,
            "record not found: n",
        ),
        (
            StorageError::conflict("x"),
            ErrorCode::Conflict,
            "record conflict: x",
        ),
    ];
    for (err, code, display) in cases {
        assert_eq!(err.code(), code);
        assert_eq!(err.to_string(), display);
        let wrapped = ClipboardXError::from(err);
        assert_eq!(wrapped.code(), code);
    }
    assert_eq!(StorageError::VaultLocked.code(), ErrorCode::VaultLocked);
    assert_eq!(
        StorageError::InvalidMasterPassword.code(),
        ErrorCode::InvalidMasterPassword
    );
    assert_eq!(
        StorageError::VaultPassphraseTooShort.code(),
        ErrorCode::VaultPassphraseTooShort
    );
    assert_eq!(
        StorageError::VaultLocked.to_string(),
        "account vault is locked"
    );
}

#[test]
fn platform_ocr_archive_updater_helpers_classify() {
    assert_eq!(PlatformError::clipboard("c").code(), ErrorCode::Clipboard);
    assert_eq!(
        PlatformError::clipboard("c").to_string(),
        "clipboard operation failed: c"
    );
    assert_eq!(
        PlatformError::ack_uncertain("a").code(),
        ErrorCode::AckUncertain
    );
    assert_eq!(PlatformError::hotkey("h").code(), ErrorCode::Hotkey);
    assert_eq!(PlatformError::tray("t").code(), ErrorCode::Tray);
    assert_eq!(PlatformError::window("w").code(), ErrorCode::Window);
    assert_eq!(
        PlatformError::input_simulation("i").code(),
        ErrorCode::InputSimulation
    );
    assert_eq!(
        PlatformError::unsupported("u").code(),
        ErrorCode::Unsupported
    );
    assert_eq!(
        PlatformError::ElevatedTargetBlocked.code(),
        ErrorCode::ElevatedTargetBlocked
    );
    assert_eq!(
        PlatformError::SecureInputBlocked.code(),
        ErrorCode::SecureInputBlocked
    );
    assert_eq!(
        PlatformError::AccessibilityPermissionDenied.code(),
        ErrorCode::AccessibilityPermissionDenied
    );

    assert_eq!(OcrError::unavailable("u").code(), ErrorCode::OcrUnavailable);
    assert_eq!(OcrError::inference("i").code(), ErrorCode::OcrInference);
    assert_eq!(
        OcrError::plugin_invalid("p").code(),
        ErrorCode::OcrPluginInvalid
    );
    assert_eq!(
        OcrError::inference("i").to_string(),
        "OCR recognition failed: i"
    );

    assert_eq!(
        ArchiveError::invalid_format("f").code(),
        ErrorCode::ArchiveInvalidFormat
    );
    assert_eq!(ArchiveError::io("i").code(), ErrorCode::ArchiveIo);
    assert_eq!(
        ArchiveError::BadPassphrase.code(),
        ErrorCode::ArchiveBadPassphrase
    );

    assert_eq!(UpdaterError::network("n").code(), ErrorCode::UpdaterNetwork);
    assert_eq!(UpdaterError::install("i").code(), ErrorCode::UpdaterInstall);
    assert_eq!(
        UpdaterError::VerificationFailed.code(),
        ErrorCode::UpdaterVerificationFailed
    );
}

#[test]
fn top_level_helpers_and_conversions_preserve_classification() {
    let cfg = ClipboardXError::config("bad config");
    assert_eq!(cfg.code(), ErrorCode::Config);
    assert_eq!(cfg.to_string(), "configuration error: bad config");
    let val = ClipboardXError::validation("bad input");
    assert_eq!(val.code(), ErrorCode::Validation);
    assert_eq!(val.to_string(), "validation error: bad input");
    let from_platform = ClipboardXError::from(PlatformError::window("w"));
    assert_eq!(from_platform.code(), ErrorCode::Window);
    let from_ocr = ClipboardXError::from(OcrError::unavailable("u"));
    assert_eq!(from_ocr.code(), ErrorCode::OcrUnavailable);
    let from_archive = ClipboardXError::from(ArchiveError::io("i"));
    assert_eq!(from_archive.code(), ErrorCode::ArchiveIo);
    let from_updater = ClipboardXError::from(UpdaterError::network("n"));
    assert_eq!(from_updater.code(), ErrorCode::UpdaterNetwork);
}
