//! Ephemeral UI worker client side of the anonymous stdio pipe RPC channel.
//!
//! Sends clipboard writes, confidential scrubs, auto-paste commands, vault session handoffs,
//! and config reloads to the resident thin daemon while receiving live push events (`ShowPanel`,
//! `TogglePanel`, `OpenSettings`, `HistoryUpdated`, `Shutdown`) on a dedicated reader thread.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use cbx_model::{
    ClipboardPayload, ClipboardWriteBatch, ForegroundWindowToken, PlatformError, SettingsTab,
    VaultSecretDetail,
};
use cbx_platform::AutofillAction;
use zeroize::{Zeroize, Zeroizing};

use super::ipc::{
    DaemonToWorkerMsg, WorkerToDaemonMsg, ZeroizedString, decode_dek_hex, decode_ipc_frame,
    encode_autofill_action, encode_dek_hex, encode_ipc_frame,
};

const RPC_ACK_TIMEOUT: Duration = Duration::from_millis(2_000);

/// Push notifications received from the parent thin daemon over `stdin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerPushEvent {
    ShowPanel,
    TogglePanel,
    TogglePanelReleased,
    ToggleCompact,
    AdvancePasteQueue,
    QueueClipCaptured(i64),
    HotkeyIssue(Option<String>),
    OpenSettings(Option<SettingsTab>),
    HistoryUpdated,
    PausedChanged(bool),
    IgnoreNextCopyChanged(bool),
    VaultLocked,
    Shutdown,
    ParentDisconnected,
}

enum PendingReply {
    Ack(Result<(), PlatformError>),
    VaultDek(Option<(Zeroizing<[u8; 32]>, Option<u64>)>),
}

#[derive(Default)]
struct PendingState {
    disconnected: bool,
    waiters: HashMap<u64, SyncSender<PendingReply>>,
}

/// Thread-safe RPC client owned by an ephemeral `--ui-worker` process.
pub struct WorkerIpcClient {
    writer: Mutex<Box<dyn Write + Send>>,
    next_req_id: AtomicU64,
    pending: Arc<Mutex<PendingState>>,
}

impl WorkerIpcClient {
    /// Connects to parent daemon `stdin`/`stdout` pipes and starts the background reader thread
    /// dispatching push events through `on_push`.
    pub fn connect(on_push: Arc<dyn Fn(WorkerPushEvent) + Send + Sync + 'static>) -> Arc<Self> {
        let reader = BufReader::new(io::stdin());
        Self::connect_streams(reader, io::stdout(), on_push)
    }

    /// Connects over arbitrary bidirectional byte streams, enabling deterministic in-process
    /// protocol verification alongside production stdio pipes.
    pub(crate) fn connect_streams<R, W>(
        mut reader: R,
        writer: W,
        on_push: Arc<dyn Fn(WorkerPushEvent) + Send + Sync + 'static>,
    ) -> Arc<Self>
    where
        R: BufRead + Send + 'static,
        W: Write + Send + 'static,
    {
        let pending: Arc<Mutex<PendingState>> = Arc::new(Mutex::new(PendingState::default()));
        let pending_reader = Arc::clone(&pending);

        let _ = thread::Builder::new()
            .name("clipboardx-worker-ipc-rx".to_owned())
            .spawn(move || {
                let mut line = String::new();
                loop {
                    line.zeroize();
                    match reader.read_line(&mut line) {
                        Ok(0) => {
                            line.zeroize();
                            on_push(WorkerPushEvent::ParentDisconnected);
                            if let Ok(mut state) = pending_reader.lock() {
                                state.disconnected = true;
                                state.waiters.clear();
                            }
                            break;
                        }
                        Ok(_) => {
                            let decoded_msg = decode_ipc_frame::<DaemonToWorkerMsg>(&line);
                            line.zeroize();
                            let Some(msg) = decoded_msg else {
                                continue;
                            };
                            match msg {
                                DaemonToWorkerMsg::Ack { req_id, ok, error } => {
                                    let reply = if ok {
                                        Ok(())
                                    } else {
                                        Err(PlatformError::Clipboard(error.unwrap_or_else(|| {
                                            "daemon clipboard operation failed".to_owned()
                                        })))
                                    };
                                    if let Ok(mut state) = pending_reader.lock()
                                        && let Some(tx) = state.waiters.remove(&req_id)
                                    {
                                        let _ = tx.send(PendingReply::Ack(reply));
                                    }
                                }
                                DaemonToWorkerMsg::VaultDekReply {
                                    req_id,
                                    dek_hex,
                                    remaining_ttl_ms,
                                } => {
                                    let decoded = dek_hex
                                        .as_deref()
                                        .and_then(decode_dek_hex)
                                        .map(|dek| (dek, remaining_ttl_ms));
                                    if let Ok(mut state) = pending_reader.lock()
                                        && let Some(tx) = state.waiters.remove(&req_id)
                                    {
                                        let _ = tx.send(PendingReply::VaultDek(decoded));
                                    }
                                }
                                DaemonToWorkerMsg::VaultLocked => {
                                    on_push(WorkerPushEvent::VaultLocked);
                                }
                                DaemonToWorkerMsg::ShowPanel => {
                                    on_push(WorkerPushEvent::ShowPanel);
                                }
                                DaemonToWorkerMsg::TogglePanel => {
                                    on_push(WorkerPushEvent::TogglePanel);
                                }
                                DaemonToWorkerMsg::TogglePanelReleased => {
                                    on_push(WorkerPushEvent::TogglePanelReleased);
                                }
                                DaemonToWorkerMsg::ToggleCompact => {
                                    on_push(WorkerPushEvent::ToggleCompact);
                                }
                                DaemonToWorkerMsg::AdvancePasteQueue => {
                                    on_push(WorkerPushEvent::AdvancePasteQueue);
                                }
                                DaemonToWorkerMsg::QueueClipCaptured { item_id } => {
                                    on_push(WorkerPushEvent::QueueClipCaptured(item_id));
                                }
                                DaemonToWorkerMsg::HotkeyIssue { message } => {
                                    on_push(WorkerPushEvent::HotkeyIssue(message));
                                }
                                DaemonToWorkerMsg::OpenSettings { tab } => {
                                    on_push(WorkerPushEvent::OpenSettings(tab));
                                }
                                DaemonToWorkerMsg::HistoryUpdated => {
                                    on_push(WorkerPushEvent::HistoryUpdated);
                                }
                                DaemonToWorkerMsg::PausedChanged { paused } => {
                                    on_push(WorkerPushEvent::PausedChanged(paused));
                                }
                                DaemonToWorkerMsg::IgnoreNextCopyChanged { armed } => {
                                    on_push(WorkerPushEvent::IgnoreNextCopyChanged(armed));
                                }
                                DaemonToWorkerMsg::Shutdown => {
                                    on_push(WorkerPushEvent::Shutdown);
                                    if let Ok(mut state) = pending_reader.lock() {
                                        state.disconnected = true;
                                        state.waiters.clear();
                                    }
                                    break;
                                }
                            }
                        }
                        Err(_) => {
                            line.zeroize();
                            on_push(WorkerPushEvent::ParentDisconnected);
                            if let Ok(mut state) = pending_reader.lock() {
                                state.disconnected = true;
                                state.waiters.clear();
                            }
                            break;
                        }
                    }
                }
            });

        Arc::new(Self {
            writer: Mutex::new(Box::new(writer)),
            next_req_id: AtomicU64::new(1),
            pending,
        })
    }

    fn send_msg(&self, msg: &WorkerToDaemonMsg) -> Result<(), PlatformError> {
        let frame = encode_ipc_frame(msg)
            .map_err(|err| PlatformError::Clipboard(format!("encode IPC frame failed: {err}")))?;
        let mut out = self
            .writer
            .lock()
            .map_err(|_| PlatformError::Clipboard("worker IPC writer lock poisoned".to_owned()))?;
        out.write_all(frame.as_bytes())
            .and_then(|()| out.flush())
            .map_err(|err| PlatformError::Clipboard(format!("write worker IPC failed: {err}")))
    }

    fn request_ack(
        &self,
        build: impl FnOnce(u64) -> WorkerToDaemonMsg,
    ) -> Result<(), PlatformError> {
        let req_id = self.next_req_id.fetch_add(1, Ordering::AcqRel);
        let (tx, rx) = mpsc::sync_channel::<PendingReply>(1);
        {
            let mut state = self.pending.lock().map_err(|_| {
                PlatformError::Clipboard("worker IPC pending lock poisoned".to_owned())
            })?;
            if state.disconnected {
                return Err(PlatformError::Clipboard(
                    "parent daemon IPC channel disconnected".to_owned(),
                ));
            }
            state.waiters.insert(req_id, tx);
        }
        let msg = build(req_id);
        if let Err(err) = self.send_msg(&msg) {
            if let Ok(mut state) = self.pending.lock() {
                state.waiters.remove(&req_id);
            }
            return Err(err);
        }
        match rx.recv_timeout(RPC_ACK_TIMEOUT) {
            Ok(PendingReply::Ack(res)) => res,
            Ok(PendingReply::VaultDek(_)) => Err(PlatformError::Clipboard(
                "unexpected IPC reply type".to_owned(),
            )),
            Err(_) => {
                if let Ok(mut state) = self.pending.lock() {
                    state.waiters.remove(&req_id);
                }
                Err(PlatformError::Clipboard(
                    "timed out waiting for daemon clipboard acknowledgement".to_owned(),
                ))
            }
        }
    }

    pub fn send_ready(&self) {
        let _ = self.send_msg(&WorkerToDaemonMsg::Ready);
    }

    pub fn write_clipboard_batch(&self, batch: &ClipboardWriteBatch) -> Result<(), PlatformError> {
        self.request_ack(|req_id| WorkerToDaemonMsg::WriteClipboardBatch {
            req_id,
            batch: batch.clone(),
        })
    }

    pub fn write_clipboard_payload(&self, payload: &ClipboardPayload) -> Result<(), PlatformError> {
        self.request_ack(|req_id| WorkerToDaemonMsg::WriteClipboardPayload {
            req_id,
            payload: payload.clone(),
        })
    }

    pub fn write_confidential_text(&self, secret: &str) -> Result<(), PlatformError> {
        self.request_ack(|req_id| WorkerToDaemonMsg::WriteConfidentialText {
            req_id,
            secret: ZeroizedString::from(secret),
        })
    }

    pub fn auto_paste(&self, target: Option<ForegroundWindowToken>, label: &str) {
        let _ = self.send_msg(&WorkerToDaemonMsg::AutoPaste {
            target,
            label: label.to_owned(),
        });
    }

    pub fn vault_autofill(
        &self,
        target: Option<ForegroundWindowToken>,
        secret: &VaultSecretDetail,
        action: AutofillAction,
        restore_clipboard: bool,
    ) {
        let totp_code = (!secret.totp_secret.is_empty())
            .then(|| ZeroizedString::from(secret.totp_secret.as_str()));
        let _ = self.send_msg(&WorkerToDaemonMsg::VaultAutofill {
            target,
            username: ZeroizedString::from(secret.username.as_str()),
            password: ZeroizedString::from(secret.password.as_str()),
            totp_code,
            auto_submit: secret.auto_submit,
            action_code: encode_autofill_action(action),
            restore_clipboard,
        });
    }

    pub fn cache_vault_dek(&self, dek: &[u8; 32]) {
        let hex = encode_dek_hex(dek);
        let _ = self.send_msg(&WorkerToDaemonMsg::CacheVaultDek {
            dek_hex: ZeroizedString::from_zeroizing(hex),
        });
    }

    pub fn query_vault_dek(&self) -> Option<(Zeroizing<[u8; 32]>, Option<u64>)> {
        let req_id = self.next_req_id.fetch_add(1, Ordering::AcqRel);
        let (tx, rx) = mpsc::sync_channel::<PendingReply>(1);
        {
            let mut state = self.pending.lock().ok()?;
            if state.disconnected {
                return None;
            }
            state.waiters.insert(req_id, tx);
        }
        if self
            .send_msg(&WorkerToDaemonMsg::QueryVaultDek { req_id })
            .is_err()
        {
            if let Ok(mut state) = self.pending.lock() {
                state.waiters.remove(&req_id);
            }
            return None;
        }
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(PendingReply::VaultDek(dek)) => dek,
            _ => {
                if let Ok(mut state) = self.pending.lock() {
                    state.waiters.remove(&req_id);
                }
                None
            }
        }
    }

    pub fn touch_vault_activity(&self) {
        let _ = self.send_msg(&WorkerToDaemonMsg::TouchVaultActivity);
    }

    pub fn lock_vault_session(&self) {
        let _ = self.send_msg(&WorkerToDaemonMsg::LockVaultSession);
    }

    pub fn reload_config(&self) {
        let _ = self.send_msg(&WorkerToDaemonMsg::ReloadConfig);
    }

    pub fn set_paused(&self, paused: bool) {
        let _ = self.send_msg(&WorkerToDaemonMsg::SetPaused { paused });
    }

    pub fn arm_ignore_next_copy(&self) {
        let _ = self.send_msg(&WorkerToDaemonMsg::ArmIgnoreNextCopy);
    }

    /// Blocks until the parent daemon acknowledges that all previously written FIFO frames
    /// (`AutoPaste`, `VaultAutofill`, `ReloadConfig`, `CacheVaultDek`, etc.) have been received
    /// and processed, preventing tail-frame truncation right before ephemeral worker exit.
    pub fn sync_barrier(&self) -> Result<(), PlatformError> {
        self.request_ack(|req_id| WorkerToDaemonMsg::SyncBarrier { req_id })
    }

    /// Requests the resident thin daemon to take over standby duties (displaying the native
    /// zero-GPU mini-capsule at `capsule_bounds` when docked) and waits for confirmation so
    /// the ephemeral UI worker can exit with zero visual flicker.
    pub fn prepare_standby_handoff(
        &self,
        show_native_capsule: bool,
        capsule_bounds: Option<(i32, i32, i32, i32)>,
        is_dark: bool,
    ) -> Result<(), PlatformError> {
        self.request_ack(|req_id| WorkerToDaemonMsg::PrepareStandbyHandoff {
            req_id,
            show_native_capsule,
            capsule_bounds,
            is_dark,
        })
    }

    /// Pushes the active sequential paste-queue badge count to the resident daemon's native capsule.
    pub fn notify_paste_queue_changed(&self, remaining: usize) {
        let _ = self.send_msg(&WorkerToDaemonMsg::PasteQueueChanged { remaining });
    }

    /// Synchronizes continuous sequential paste-queue copy-capture recording with the resident daemon.
    pub fn set_paste_queue_recording(&self, enabled: bool) {
        let _ = self.send_msg(&WorkerToDaemonMsg::SetPasteQueueRecording { enabled });
    }

    /// Requests the resident thin daemon to exit immediately after flushing state so a staged
    /// update installer can replace binaries without lock contention.
    pub fn quit_for_update(&self) -> Result<(), PlatformError> {
        self.request_ack(|req_id| WorkerToDaemonMsg::QuitForUpdate { req_id })
    }

    pub fn quit_daemon(&self) {
        let _ = self.send_msg(&WorkerToDaemonMsg::QuitDaemon);
    }

    pub fn relaunch_daemon(&self) {
        let _ = self.send_msg(&WorkerToDaemonMsg::RelaunchDaemon);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::sync::mpsc::{self, Receiver, Sender};

    struct ChannelWriter {
        tx: Sender<Vec<u8>>,
    }

    impl Write for ChannelWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.tx
                .send(buf.to_vec())
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "channel closed"))?;
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct ChannelReader {
        rx: Receiver<Vec<u8>>,
        buf: Vec<u8>,
        offset: usize,
    }

    impl ChannelReader {
        fn new(rx: Receiver<Vec<u8>>) -> Self {
            Self {
                rx,
                buf: Vec::new(),
                offset: 0,
            }
        }
    }

    impl Read for ChannelReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.offset >= self.buf.len() {
                match self.rx.recv() {
                    Ok(next) => {
                        self.buf = next;
                        self.offset = 0;
                    }
                    Err(_) => return Ok(0),
                }
            }
            let avail = &self.buf[self.offset..];
            let n = avail.len().min(out.len());
            out[..n].copy_from_slice(&avail[..n]);
            self.offset += n;
            Ok(n)
        }
    }

    #[test]
    fn sync_barrier_guarantees_fifo_delivery_of_preceding_tail_frames_before_exit() {
        let (w2d_tx, w2d_rx) = mpsc::channel::<Vec<u8>>();
        let (d2w_tx, d2w_rx) = mpsc::channel::<Vec<u8>>();
        let observed_events = Arc::new(Mutex::new(Vec::<WorkerPushEvent>::new()));
        let observed_cb = Arc::clone(&observed_events);

        let daemon_received = Arc::new(Mutex::new(Vec::<String>::new()));
        let daemon_log = Arc::clone(&daemon_received);
        let daemon_thread = thread::spawn(move || {
            let mut reader = BufReader::new(ChannelReader::new(w2d_rx));
            let mut writer = ChannelWriter { tx: d2w_tx };
            let mut line = String::new();
            // Inject stray Vulkan/Mesa driver noise before real replies.
            let _ = writer.write_all(b"MESA-INTEL: warning: simulated stdout noise\n");
            let _ = writer.write_all(b"CBX_IPC_V1:{truncated-json\n");
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let Some(msg) = decode_ipc_frame::<WorkerToDaemonMsg>(&line) else {
                            continue;
                        };
                        match msg {
                            WorkerToDaemonMsg::AutoPaste { label, .. } => {
                                if let Ok(mut log) = daemon_log.lock() {
                                    log.push(format!("auto_paste:{label}"));
                                }
                            }
                            WorkerToDaemonMsg::ReloadConfig => {
                                if let Ok(mut log) = daemon_log.lock() {
                                    log.push("reload_config".to_owned());
                                }
                            }
                            WorkerToDaemonMsg::CacheVaultDek { .. } => {
                                if let Ok(mut log) = daemon_log.lock() {
                                    log.push("cache_dek".to_owned());
                                }
                            }
                            WorkerToDaemonMsg::SyncBarrier { req_id } => {
                                if let Ok(mut log) = daemon_log.lock() {
                                    log.push(format!("barrier:{req_id}"));
                                }
                                let ack = encode_ipc_frame(&DaemonToWorkerMsg::Ack {
                                    req_id,
                                    ok: true,
                                    error: None,
                                })
                                .unwrap_or_default();
                                let _ = writer.write_all(ack.as_bytes());
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        let client = WorkerIpcClient::connect_streams(
            BufReader::new(ChannelReader::new(d2w_rx)),
            ChannelWriter { tx: w2d_tx },
            Arc::new(move |ev| {
                if let Ok(mut list) = observed_cb.lock() {
                    list.push(ev);
                }
            }),
        );

        client.cache_vault_dek(&[0x5A; 32]);
        client.reload_config();
        client.auto_paste(Some(ForegroundWindowToken(77)), "paste-clip");
        assert!(client.sync_barrier().is_ok());
        drop(client);
        let _ = daemon_thread.join();

        let seq = daemon_received
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        assert_eq!(
            seq,
            vec![
                "cache_dek".to_owned(),
                "reload_config".to_owned(),
                "auto_paste:paste-clip".to_owned(),
                "barrier:1".to_owned(),
            ]
        );
    }

    #[test]
    fn parent_disconnect_unblocks_in_flight_sync_barrier_without_deadlock() {
        let (w2d_tx, _w2d_rx) = mpsc::channel::<Vec<u8>>();
        let (d2w_tx, d2w_rx) = mpsc::channel::<Vec<u8>>();
        let disconnected = Arc::new(Mutex::new(false));
        let disconnected_cb = Arc::clone(&disconnected);

        let client = WorkerIpcClient::connect_streams(
            BufReader::new(ChannelReader::new(d2w_rx)),
            ChannelWriter { tx: w2d_tx },
            Arc::new(move |ev| {
                if ev == WorkerPushEvent::ParentDisconnected
                    && let Ok(mut flag) = disconnected_cb.lock()
                {
                    *flag = true;
                }
            }),
        );
        // Simulate abrupt daemon exit closing worker stdin while a barrier is awaited.
        drop(d2w_tx);
        let res = client.sync_barrier();
        assert!(res.is_err());
        assert!(disconnected.lock().map(|g| *g).unwrap_or(false));
    }

    #[test]
    fn counterexample_worker_ipc_carries_vault_remaining_ttl_touch_and_lock_push() {
        let (w2d_tx, w2d_rx) = mpsc::channel::<Vec<u8>>();
        let (d2w_tx, d2w_rx) = mpsc::channel::<Vec<u8>>();
        let pushed_locks = Arc::new(Mutex::new(0usize));
        let pushed_locks_cb = Arc::clone(&pushed_locks);
        let saw_touch = Arc::new(Mutex::new(false));
        let saw_touch_daemon = Arc::clone(&saw_touch);

        let daemon_thread = thread::spawn(move || {
            let mut reader = BufReader::new(ChannelReader::new(w2d_rx));
            let mut writer = ChannelWriter { tx: d2w_tx };
            let mut line = String::new();
            loop {
                line.zeroize();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let Some(msg) = decode_ipc_frame::<WorkerToDaemonMsg>(&line) else {
                            continue;
                        };
                        match msg {
                            WorkerToDaemonMsg::QueryVaultDek { req_id } => {
                                let reply = encode_ipc_frame(&DaemonToWorkerMsg::VaultDekReply {
                                    req_id,
                                    dek_hex: Some(ZeroizedString::from_zeroizing(encode_dek_hex(
                                        &[0x33; 32],
                                    ))),
                                    remaining_ttl_ms: Some(12_500),
                                })
                                .unwrap_or_default();
                                let _ = writer.write_all(reply.as_bytes());
                            }
                            WorkerToDaemonMsg::TouchVaultActivity => {
                                if let Ok(mut flag) = saw_touch_daemon.lock() {
                                    *flag = true;
                                }
                                let push = encode_ipc_frame(&DaemonToWorkerMsg::VaultLocked)
                                    .unwrap_or_default();
                                let _ = writer.write_all(push.as_bytes());
                            }
                            WorkerToDaemonMsg::SyncBarrier { req_id } => {
                                let ack = encode_ipc_frame(&DaemonToWorkerMsg::Ack {
                                    req_id,
                                    ok: true,
                                    error: None,
                                })
                                .unwrap_or_default();
                                let _ = writer.write_all(ack.as_bytes());
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        let client = WorkerIpcClient::connect_streams(
            BufReader::new(ChannelReader::new(d2w_rx)),
            ChannelWriter { tx: w2d_tx },
            Arc::new(move |ev| {
                if ev == WorkerPushEvent::VaultLocked
                    && let Ok(mut n) = pushed_locks_cb.lock()
                {
                    *n += 1;
                }
            }),
        );

        let handoff = client.query_vault_dek();
        assert_eq!(handoff.as_ref().map(|(d, _)| **d), Some([0x33; 32]));
        assert_eq!(handoff.as_ref().and_then(|(_, rem)| *rem), Some(12_500));

        client.touch_vault_activity();
        assert!(client.sync_barrier().is_ok());
        drop(client);
        let _ = daemon_thread.join();

        assert!(saw_touch.lock().map(|g| *g).unwrap_or(false));
        assert_eq!(pushed_locks.lock().map(|g| *g).unwrap_or(0), 1);
    }
}
