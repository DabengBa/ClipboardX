//! Magic-prefixed line-delimited JSON-RPC framing over anonymous parent/child stdio pipes
//! coordinating the zero-GPU thin background daemon and ephemeral GPUI UI worker process.

use std::fmt;
use std::ops::Deref;

use cbx_model::{
    ClipboardPayload, ClipboardWriteBatch, ForegroundWindowToken, SettingsTab, VaultCategory,
    VaultSecretDetail,
};
use cbx_platform::AutofillAction;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroizing;

/// Sensitive UTF-8 string wrapper that zeroes heap bytes on drop and redacts `Debug` formatting.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct ZeroizedString(Zeroizing<String>);

impl ZeroizedString {
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    pub fn from_zeroizing(value: Zeroizing<String>) -> Self {
        Self(value)
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl Deref for ZeroizedString {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.0.as_str()
    }
}

impl From<String> for ZeroizedString {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for ZeroizedString {
    fn from(value: &str) -> Self {
        Self::new(value.to_owned())
    }
}

impl fmt::Debug for ZeroizedString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"<redacted>\"")
    }
}

impl Serialize for ZeroizedString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.as_str())
    }
}

impl<'de> Deserialize<'de> for ZeroizedString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::new)
    }
}

/// Magic frame prefix ensuring stray C-library or GPU driver stdout noise is safely ignored.
pub const IPC_FRAME_PREFIX: &str = "CBX_IPC_V1:";

/// Messages sent from the resident thin daemon to the ephemeral UI worker via child `stdin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonToWorkerMsg {
    Ack {
        req_id: u64,
        ok: bool,
        error: Option<String>,
    },
    VaultDekReply {
        req_id: u64,
        dek_hex: Option<ZeroizedString>,
        #[serde(default)]
        remaining_ttl_ms: Option<u64>,
    },
    VaultLocked,
    ShowPanel,
    TogglePanel,
    TogglePanelReleased,
    ToggleCompact,
    AdvancePasteQueue,
    QueueClipCaptured {
        item_id: i64,
    },
    HotkeyIssue {
        message: Option<String>,
    },
    OpenSettings {
        tab: Option<SettingsTab>,
    },
    HistoryUpdated,
    PausedChanged {
        paused: bool,
    },
    IgnoreNextCopyChanged {
        armed: bool,
    },
    Shutdown,
}

/// Messages sent from the ephemeral UI worker to the resident thin daemon via child `stdout`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerToDaemonMsg {
    Ready,
    WriteClipboardBatch {
        req_id: u64,
        batch: ClipboardWriteBatch,
    },
    WriteClipboardPayload {
        req_id: u64,
        payload: ClipboardPayload,
    },
    WriteConfidentialText {
        req_id: u64,
        secret: ZeroizedString,
    },
    AutoPaste {
        target: Option<ForegroundWindowToken>,
        label: String,
    },
    VaultAutofill {
        target: Option<ForegroundWindowToken>,
        username: ZeroizedString,
        password: ZeroizedString,
        totp_code: Option<ZeroizedString>,
        auto_submit: bool,
        action_code: u8,
        restore_clipboard: bool,
    },
    CacheVaultDek {
        dek_hex: ZeroizedString,
    },
    QueryVaultDek {
        req_id: u64,
    },
    /// Renews the daemon vault DEK idle timeout strictly on explicit user vault interaction.
    TouchVaultActivity,
    LockVaultSession,
    ReloadConfig,
    SetPaused {
        paused: bool,
    },
    ArmIgnoreNextCopy,
    /// Synchronous FIFO flush barrier acknowledged only after the daemon has processed all
    /// preceding frames from this worker (including fire-and-forget paste/autofill/config ops).
    SyncBarrier {
        req_id: u64,
    },
    /// Synchronous zero-flicker handoff before an ephemeral UI worker exits after deep standby:
    /// the daemon shows the native standby capsule (when `show_native_capsule` is true) at the
    /// exact previous visual bounds before acknowledging so the worker can exit seamlessly.
    PrepareStandbyHandoff {
        req_id: u64,
        show_native_capsule: bool,
        capsule_bounds: Option<(i32, i32, i32, i32)>,
        is_dark: bool,
    },
    /// Updates the remaining sequential paste-queue badge displayed on the native standby capsule.
    PasteQueueChanged {
        remaining: usize,
    },
    /// Synchronizes continuous copy-capture sequential paste queue recording with the daemon.
    SetPasteQueueRecording {
        enabled: bool,
    },
    /// Synchronously asks the resident thin daemon to exit cleanly so an external self-updater
    /// can replace binaries and relaunch without single-instance lock or file-handle contention.
    QuitForUpdate {
        req_id: u64,
    },
    QuitDaemon,
    RelaunchDaemon,
}

/// Encodes an IPC message into a single newline-terminated magic-prefixed zeroizing frame.
pub fn encode_ipc_frame<T: Serialize>(msg: &T) -> Result<Zeroizing<String>, serde_json::Error> {
    let json = Zeroizing::new(serde_json::to_string(msg)?);
    let mut frame = Zeroizing::new(String::with_capacity(
        IPC_FRAME_PREFIX.len() + json.len() + 1,
    ));
    frame.push_str(IPC_FRAME_PREFIX);
    frame.push_str(&json);
    frame.push('\n');
    Ok(frame)
}

/// Decodes a line from an IPC pipe, returning `None` for non-framed noise lines.
pub fn decode_ipc_frame<T: for<'de> Deserialize<'de>>(line: &str) -> Option<T> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let payload = trimmed.strip_prefix(IPC_FRAME_PREFIX)?;
    serde_json::from_str(payload).ok()
}

/// Encodes a 32-byte vault DEK into a zeroizing 64-character lowercase hex string.
pub fn encode_dek_hex(dek: &[u8; 32]) -> Zeroizing<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = Zeroizing::new(String::with_capacity(64));
    for &b in dek {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decodes a 64-character hex string into a zeroizing 32-byte vault DEK.
pub fn decode_dek_hex(raw: &str) -> Option<Zeroizing<[u8; 32]>> {
    let bytes = raw.trim().as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut dek = Zeroizing::new([0u8; 32]);
    let hex_val = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    for (idx, chunk) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = hex_val(chunk[0])?;
        let lo = hex_val(chunk[1])?;
        dek[idx] = (hi << 4) | lo;
    }
    Some(dek)
}

/// Encodes an [`AutofillAction`] variant into a compact wire opcode.
pub const fn encode_autofill_action(action: AutofillAction) -> u8 {
    match action {
        AutofillAction::FullSequence => 0,
        AutofillAction::UsernameOnly => 1,
        AutofillAction::PasswordOnly => 2,
    }
}

/// Decodes a wire opcode back into [`AutofillAction`].
pub const fn decode_autofill_action(code: u8) -> AutofillAction {
    match code {
        1 => AutofillAction::UsernameOnly,
        2 => AutofillAction::PasswordOnly,
        _ => AutofillAction::FullSequence,
    }
}

/// Builds a transient [`VaultSecretDetail`] for daemon-side serial autofill execution.
pub fn build_transient_autofill_secret(
    username: ZeroizedString,
    password: ZeroizedString,
    totp_secret: Option<ZeroizedString>,
    auto_submit: bool,
) -> VaultSecretDetail {
    VaultSecretDetail {
        id: cbx_model::VaultEntryId(0),
        title: String::new(),
        username: username.as_str().to_owned(),
        password: password.as_str().to_owned(),
        login_url: String::new(),
        category: VaultCategory::Common,
        totp_secret: totp_secret.map_or_else(String::new, |s| s.as_str().to_owned()),
        note: String::new(),
        auto_submit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_codec_roundtrips_messages_and_ignores_driver_stdout_noise() {
        let msg = WorkerToDaemonMsg::WriteConfidentialText {
            req_id: 42,
            secret: ZeroizedString::from("top-secret"),
        };
        assert!(!format!("{msg:?}").contains("top-secret"));
        let encoded = encode_ipc_frame(&msg).unwrap_or_default();
        assert!(encoded.starts_with(IPC_FRAME_PREFIX));
        assert!(encoded.ends_with('\n'));
        assert_eq!(decode_ipc_frame::<WorkerToDaemonMsg>(&encoded), Some(msg));

        let handoff = WorkerToDaemonMsg::PrepareStandbyHandoff {
            req_id: 99,
            show_native_capsule: true,
            capsule_bounds: Some((1872, 520, 38, 58)),
            is_dark: true,
        };
        let encoded_handoff = encode_ipc_frame(&handoff).unwrap_or_default();
        assert_eq!(
            decode_ipc_frame::<WorkerToDaemonMsg>(&encoded_handoff),
            Some(handoff)
        );

        let queue_msg = WorkerToDaemonMsg::PasteQueueChanged { remaining: 5 };
        let encoded_queue = encode_ipc_frame(&queue_msg).unwrap_or_default();
        assert_eq!(
            decode_ipc_frame::<WorkerToDaemonMsg>(&encoded_queue),
            Some(queue_msg)
        );

        let rec_msg = WorkerToDaemonMsg::SetPasteQueueRecording { enabled: true };
        let encoded_rec = encode_ipc_frame(&rec_msg).unwrap_or_default();
        assert_eq!(
            decode_ipc_frame::<WorkerToDaemonMsg>(&encoded_rec),
            Some(rec_msg)
        );

        for daemon_msg in [
            DaemonToWorkerMsg::ToggleCompact,
            DaemonToWorkerMsg::TogglePanelReleased,
            DaemonToWorkerMsg::AdvancePasteQueue,
            DaemonToWorkerMsg::QueueClipCaptured { item_id: 42 },
            DaemonToWorkerMsg::HotkeyIssue {
                message: Some("Alt+V (in use)".to_owned()),
            },
            DaemonToWorkerMsg::HotkeyIssue { message: None },
        ] {
            let encoded = encode_ipc_frame(&daemon_msg).unwrap_or_default();
            assert_eq!(
                decode_ipc_frame::<DaemonToWorkerMsg>(&encoded),
                Some(daemon_msg)
            );
        }

        // Stray Vulkan/Mesa driver lines without the magic prefix are safely dropped.
        assert_eq!(
            decode_ipc_frame::<WorkerToDaemonMsg>("MESA-INTEL: warning: something\n"),
            None
        );
        assert_eq!(
            decode_ipc_frame::<DaemonToWorkerMsg>("CBX_IPC_V1:{invalid json}\n"),
            None
        );
    }

    #[test]
    fn autofill_action_opcodes_roundtrip_all_variants() {
        for action in [
            AutofillAction::FullSequence,
            AutofillAction::UsernameOnly,
            AutofillAction::PasswordOnly,
        ] {
            assert_eq!(
                decode_autofill_action(encode_autofill_action(action)),
                action
            );
        }
    }

    #[test]
    fn property_dek_hex_roundtrips_all_byte_patterns_and_rejects_malformed_inputs() {
        for seed in 0u8..=255 {
            let mut raw = [0u8; 32];
            for (idx, slot) in raw.iter_mut().enumerate() {
                *slot = seed.wrapping_mul(37).wrapping_add(idx as u8);
            }
            let hex = encode_dek_hex(&raw);
            assert_eq!(hex.len(), 64);
            let decoded = decode_dek_hex(&hex);
            assert_eq!(decoded.as_deref(), Some(&raw));
        }

        for bad in [
            "",
            "abcd",
            &"zz".repeat(32),
            &"00".repeat(31),
            &"00".repeat(33),
        ] {
            assert!(decode_dek_hex(bad).is_none());
        }
    }
}
