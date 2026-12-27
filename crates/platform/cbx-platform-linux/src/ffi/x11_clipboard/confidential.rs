//! Disposable X11 owners for confidential clipboard selections.

use super::*;
use cbx_platform_shared::{ClipboardWriteReceipt, OWNED_CONFIDENTIAL_CLIPBOARD_FORMAT};
use std::sync::atomic::AtomicU64;

struct ConfidentialSelection {
    receipt: ClipboardWriteReceipt,
    commands: Option<mpsc::Sender<OwnerCommand>>,
    owner: Option<JoinHandle<()>>,
}

impl Drop for ConfidentialSelection {
    fn drop(&mut self) {
        // Closing the owner connection releases its own window only.
        drop(self.commands.take());
        if let Some(owner) = self.owner.take()
            && owner.join().is_err()
        {
            tracing::warn!("confidential X11 selection owner stopped unexpectedly");
        }
    }
}

static CONFIDENTIAL_SELECTION: Mutex<Option<ConfidentialSelection>> = Mutex::new(None);
static NEXT_CONFIDENTIAL_SELECTION: AtomicU64 = AtomicU64::new(1);

pub(crate) fn write_owned_confidential_text(
    secret: &str,
) -> Result<ClipboardWriteReceipt, PlatformError> {
    if X11IncrWriteTransfer::needs_incr(secret.len(), X11_INCR_WRITE_CHUNK_BYTES) {
        return Err(PlatformError::clipboard(
            "credential exceeds the X11 confidential transfer limit".to_owned(),
        ));
    }
    let mut selection = CONFIDENTIAL_SELECTION.lock().map_err(|_| {
        PlatformError::clipboard("X11 confidential selection tracker unavailable".to_owned())
    })?;
    let (tx, rx) = mpsc::channel();
    let worker = thread::Builder::new()
        .name("cbx-x11-confidential-owner".to_owned())
        .spawn(move || run_selection_owner_loop(rx, true))
        .map_err(|err| {
            PlatformError::clipboard(format!(
                "X11 confidential selection owner unavailable: {err}"
            ))
        })?;
    let receipt = ClipboardWriteReceipt {
        sequence: NEXT_CONFIDENTIAL_SELECTION.fetch_add(1, Ordering::Relaxed),
        owner: 0,
    };
    let lease = ConfidentialSelection {
        receipt,
        commands: Some(tx.clone()),
        owner: Some(worker),
    };
    let mut targets = BTreeMap::from([
        (
            "UTF8_STRING".to_owned(),
            Zeroizing::new(secret.as_bytes().to_vec()),
        ),
        (
            "text/plain;charset=utf-8".to_owned(),
            Zeroizing::new(secret.as_bytes().to_vec()),
        ),
        (
            "text/plain".to_owned(),
            Zeroizing::new(secret.as_bytes().to_vec()),
        ),
    ]);
    for marker in linux_x11_emitted_confidential_markers() {
        targets.insert(
            marker.format_name.to_owned(),
            Zeroizing::new(marker.payload.to_vec()),
        );
    }
    targets.insert(
        OWNED_CONFIDENTIAL_CLIPBOARD_FORMAT.to_owned(),
        Zeroizing::new(vec![1]),
    );
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    let sent = tx.send(OwnerCommand::Claim(targets, reply_tx)).is_ok();
    drop(tx);
    if !sent {
        return Err(PlatformError::clipboard(
            "X11 confidential selection owner unavailable".to_owned(),
        ));
    }
    reply_rx
        .recv_timeout(Duration::from_secs(2))
        .map_err(|_| {
            PlatformError::clipboard("X11 confidential selection was not confirmed".to_owned())
        })?
        .map_err(PlatformError::clipboard)?;
    *selection = Some(lease);
    Ok(receipt)
}

pub(crate) fn finish_confidential_write(
    receipt: ClipboardWriteReceipt,
) -> Result<bool, PlatformError> {
    let mut selection = CONFIDENTIAL_SELECTION.lock().map_err(|_| {
        PlatformError::clipboard("X11 confidential selection tracker unavailable".to_owned())
    })?;
    if selection
        .as_ref()
        .is_some_and(|lease| lease.receipt == receipt)
    {
        drop(selection.take());
        return Ok(true);
    }
    Ok(false)
}
