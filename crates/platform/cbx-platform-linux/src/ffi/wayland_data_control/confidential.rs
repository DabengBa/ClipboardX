//! Disposable data-control sources for confidential clipboard selections.

use super::linux_imp::{SourceCommand, WlWireClient, libc_write_wake, run_source_server};
use super::pipe_io::create_nonblocking_pipe;
use cbx_domain::PlatformError;
use cbx_platform_shared::{
    CONFIDENTIAL_CLIPBOARD_TTL, ClipboardWriteReceipt, LINUX_KDE_PASSWORD_MANAGER_HINT_TARGET,
    LINUX_KDE_PASSWORD_MANAGER_HINT_VALUE, OWNED_CONFIDENTIAL_CLIPBOARD_FORMAT,
};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use zeroize::Zeroizing;

struct ConfidentialSource {
    receipt: ClipboardWriteReceipt,
    wake_write: Option<OwnedFd>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for ConfidentialSource {
    fn drop(&mut self) {
        // Closing the private wake pipe stops the worker and disconnects only its own
        // data source. No set_selection(null) is sent to the compositor.
        drop(self.wake_write.take());
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::warn!("confidential Wayland data source stopped unexpectedly");
        }
    }
}

static CONFIDENTIAL_SOURCE: Mutex<Option<ConfidentialSource>> = Mutex::new(None);
static NEXT_CONFIDENTIAL_SOURCE: AtomicU64 = AtomicU64::new(1);

pub(crate) fn write_owned_confidential_text(
    secret: &str,
) -> Result<ClipboardWriteReceipt, PlatformError> {
    // Linux guarantees atomic writes up to PIPE_BUF for a nonblocking pipe. Do not
    // queue confidential bytes on the independent asynchronous pipe writer.
    if secret.len() > 4096 {
        return Err(PlatformError::clipboard(
            "credential exceeds the Wayland confidential transfer limit".to_owned(),
        ));
    }
    let mut active = CONFIDENTIAL_SOURCE.lock().map_err(|_| {
        PlatformError::clipboard("Wayland confidential source tracker unavailable".to_owned())
    })?;
    let (wake_read, wake_write) = create_nonblocking_pipe().map_err(|err| {
        PlatformError::clipboard(format!(
            "Wayland confidential source wakeup unavailable: {err}"
        ))
    })?;
    let (tx, rx) = mpsc::channel();
    let worker = thread::Builder::new()
        .name("cbx-wl-confidential-source".to_owned())
        .spawn(move || {
            run_source_server(
                rx,
                wake_read,
                || WlWireClient::connect_and_bind().ok(),
                Some(CONFIDENTIAL_CLIPBOARD_TTL),
            )
        })
        .map_err(|err| {
            PlatformError::clipboard(format!("Wayland confidential source unavailable: {err}"))
        })?;
    let receipt = ClipboardWriteReceipt {
        sequence: NEXT_CONFIDENTIAL_SOURCE.fetch_add(1, Ordering::Relaxed),
        owner: 0,
    };
    let entries = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"]
        .into_iter()
        .map(|mime| (mime.to_owned(), Zeroizing::new(secret.as_bytes().to_vec())))
        .chain(std::iter::once((
            LINUX_KDE_PASSWORD_MANAGER_HINT_TARGET.to_owned(),
            Zeroizing::new(LINUX_KDE_PASSWORD_MANAGER_HINT_VALUE.to_vec()),
        )))
        .chain(std::iter::once((
            OWNED_CONFIDENTIAL_CLIPBOARD_FORMAT.to_owned(),
            Zeroizing::new(vec![1]),
        )))
        .collect();
    let (reply_tx, reply_rx) = mpsc::channel();
    let source = ConfidentialSource {
        receipt,
        wake_write: Some(wake_write),
        worker: Some(worker),
    };
    tx.send(SourceCommand::Set {
        entries,
        reply: reply_tx,
    })
    .map_err(|_| PlatformError::clipboard("Wayland confidential source unavailable".to_owned()))?;
    if let Some(wake_write) = &source.wake_write {
        libc_write_wake(wake_write.as_raw_fd());
    }
    // Keep the command sender alive until the write reply has been received.
    reply_rx
        .recv_timeout(Duration::from_secs(2))
        .map_err(|_| {
            PlatformError::clipboard("Wayland confidential write was not confirmed".to_owned())
        })??;
    *active = Some(source);
    Ok(receipt)
}

pub(crate) fn finish_confidential_write(
    receipt: ClipboardWriteReceipt,
) -> Result<bool, PlatformError> {
    let mut active = CONFIDENTIAL_SOURCE.lock().map_err(|_| {
        PlatformError::clipboard("Wayland confidential source tracker unavailable".to_owned())
    })?;
    if active
        .as_ref()
        .is_some_and(|source| source.receipt == receipt)
    {
        drop(active.take());
        return Ok(true);
    }
    Ok(false)
}
