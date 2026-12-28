//! Write receipts and conditional cleanup for the Windows confidential clipboard.

use std::sync::Mutex;
use std::time::Duration;

use windows::Win32::System::DataExchange::GetClipboardOwner;
use zeroize::Zeroizing;

use cbx_domain::{ClipboardWriteBatch, PlatformError};
use cbx_platform_shared::{ClipboardWriteReceipt, SelfWriteSuppressor};

use super::win_native::{
    clear_locked, encode_utf16le_nul_bytes, owned_confidential_format, sequence_number,
    write_clipboard_transaction,
};
use crate::ffi::win32_clip::{
    CF_UNICODETEXT_ID, ClipboardOpenGuard, read_clipboard_bytes_unlocked,
    set_clipboard_bytes_unlocked, write_confidential_markers_unlocked,
};

fn locked_receipt() -> Option<ClipboardWriteReceipt> {
    // SAFETY: This only queries the owner of the clipboard currently open on this thread.
    let owner = unsafe { GetClipboardOwner() }.ok()?;
    Some(ClipboardWriteReceipt {
        sequence: sequence_number()?,
        owner: owner.0 as usize as u64,
    })
}

pub(super) fn locked_write_matches(expected: ClipboardWriteReceipt) -> Result<bool, PlatformError> {
    let sequence = sequence_number().ok_or_else(|| {
        PlatformError::clipboard("clipboard sequence unavailable during cleanup".to_owned())
    })?;
    if sequence != expected.sequence {
        return Ok(false);
    }
    let current = locked_receipt().ok_or_else(|| {
        PlatformError::clipboard("clipboard owner unavailable during cleanup".to_owned())
    })?;
    Ok(current == expected)
}

pub(super) fn write_owned_confidential_text(
    secret: &str,
    expected: Option<u64>,
    suppressor: &SelfWriteSuppressor,
) -> Result<ClipboardWriteReceipt, PlatformError> {
    let utf16 = Zeroizing::new(encode_utf16le_nul_bytes(secret));
    let marker = owned_confidential_format();
    if marker == 0 {
        return Err(PlatformError::clipboard(
            "confidential clipboard ownership marker is unavailable".to_owned(),
        ));
    }
    static LAST_OWNERSHIP_MARKER: Mutex<u64> = Mutex::new(0);
    let write_marker = {
        let mut last = LAST_OWNERSHIP_MARKER.lock().map_err(|_| {
            PlatformError::clipboard("confidential clipboard write identifier unavailable")
        })?;
        *last = last.checked_add(1).ok_or_else(|| {
            PlatformError::clipboard("confidential clipboard write identifier exhausted")
        })?;
        last.to_le_bytes()
    };
    let guard = ClipboardOpenGuard::open().ok_or_else(|| {
        PlatformError::clipboard("OpenClipboard failed during confidential write".to_owned())
    })?;
    let before = sequence_number();
    if expected.is_some_and(|value| before != Some(value)) {
        return Err(PlatformError::clipboard(
            "clipboard changed or could not be verified before confidential write".to_owned(),
        ));
    }
    clear_locked()?;
    // SAFETY: The clipboard is locked and owned by this thread. Publish every privacy
    // marker before publishing the eagerly rendered secret text.
    unsafe {
        write_confidential_markers_unlocked()?;
        set_clipboard_bytes_unlocked(marker, &write_marker)?;
        set_clipboard_bytes_unlocked(CF_UNICODETEXT_ID, &utf16)?;
    }
    let Some(receipt) = locked_receipt() else {
        clear_locked()?;
        return Err(PlatformError::clipboard(
            "confidential clipboard write could not be verified and was cleared".to_owned(),
        ));
    };
    let timeout = Duration::from_secs(2);
    suppressor.suppress_sequence_range(before, Some(receipt.sequence), timeout);
    drop(guard);

    // Win32 can publish synthesized text formats on close and advance the sequence. Read
    // the final receipt only after proving that the owner and this write's marker still match.
    let Some(_guard) = ClipboardOpenGuard::open() else {
        return Err(abort_unverified_confidential_write(
            marker,
            &write_marker,
            receipt.owner,
            suppressor,
        ));
    };
    let current = receipt_for_marker(marker, &write_marker, receipt.owner).ok_or_else(|| {
        PlatformError::clipboard("clipboard changed before confidential write could be verified")
    })?;
    suppressor.suppress_sequence_range(Some(receipt.sequence), Some(current.sequence), timeout);
    Ok(current)
}

fn receipt_for_marker(format: u32, marker: &[u8; 8], owner: u64) -> Option<ClipboardWriteReceipt> {
    let current = locked_receipt().filter(|current| current.owner == owner)?;
    // SAFETY: Both callers hold the clipboard open, and the owner matches before the bounded read.
    let observed = unsafe { read_clipboard_bytes_unlocked(format, marker.len(), false) };
    (observed.as_deref() == Some(marker.as_slice())).then_some(current)
}

fn abort_unverified_confidential_write(
    format: u32,
    marker: &[u8; 8],
    owner: u64,
    suppressor: &SelfWriteSuppressor,
) -> PlatformError {
    // Retry within the normal bounded clipboard lock policy. A changed owner or marker
    // must never be cleared, even when the prior write has no confirmed sequence.
    let Some(_guard) = ClipboardOpenGuard::open() else {
        return PlatformError::clipboard(
            "could not verify or clear the confidential clipboard write. Clear the clipboard manually if the credential is still present",
        );
    };
    let Some(current) = receipt_for_marker(format, marker, owner) else {
        return PlatformError::clipboard(
            "clipboard changed before confidential write could be verified",
        );
    };
    if let Err(error) = clear_locked() {
        return PlatformError::clipboard(format!(
            "could not clear the unverified confidential clipboard write: {error}. Clear the clipboard manually if the credential is still present"
        ));
    }
    suppressor.suppress_sequence_range(
        Some(current.sequence),
        sequence_number(),
        Duration::from_secs(2),
    );
    PlatformError::clipboard("unverified confidential clipboard write was cleared")
}

pub(super) fn finish_confidential_write(
    receipt: ClipboardWriteReceipt,
    restore: Option<&ClipboardWriteBatch>,
    suppressor: &SelfWriteSuppressor,
) -> Result<bool, PlatformError> {
    if let Some(batch) = restore {
        return write_clipboard_transaction(
            &batch.primary,
            &batch.native_formats,
            &batch.staged_file_paths,
            batch.sensitivity,
            Some((receipt, suppressor)),
        );
    }
    let _guard = ClipboardOpenGuard::open().ok_or_else(|| {
        PlatformError::clipboard("OpenClipboard failed during confidential cleanup".to_owned())
    })?;
    if !locked_write_matches(receipt)? {
        return Ok(false);
    }
    clear_locked()?;
    suppressor.suppress_sequence_range(
        Some(receipt.sequence),
        sequence_number(),
        Duration::from_secs(2),
    );
    Ok(true)
}
