//! Standardized error types for QR encoding, client-side E2EE envelopes, WebDAV transport,
//! causal synchronization coordination, and on-demand LAN quick-drop sessions.

use std::fmt;

use cbx_domain::{ClipboardXError, StorageError, SyncCompletionStatus};

/// Error hierarchy produced by `cbx-sync` components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncError {
    /// Another process owns the data set's synchronization lease.
    Busy,
    /// No credentials were configured for a requested saved-session synchronization.
    CredentialsAbsent,
    /// Saved credentials exist or could exist but cannot be read safely.
    CredentialsUnreadable,

    /// Local SQLite history or CAS blob persistence failure.
    Storage(StorageError),
    /// Cryptographic KDF, AEAD sealing, or integrity check failure.
    Crypto(String),
    /// AEAD authentication tag mismatch (wrong passphrase, tampered ciphertext, or swapped AAD path).
    AuthenticationFailed(String),
    /// Passphrase validation or remote `key_check.cxs` verification failure.
    InvalidPassphrase(String),
    /// HTTP/WebDAV network, status code, or timeout error.
    Transport(String),
    /// HTTP 401/403 authentication or authorization rejection from WebDAV endpoint.
    Unauthorized(String),
    /// HTTP 429/503 server-side throttling with recommended backoff seconds (`Retry-After`).
    RateLimited {
        retry_after_secs: u64,
        message: String,
    },
    /// A WebDAV operation exceeded its timeout.
    RemoteTimeout,
    /// A Multi-Status response reports a failure for a resource or required property.
    RemotePartial {
        status: u16,
        property: bool,
        resource_index: usize,
    },
    /// A write may have reached the server, and read-back did not confirm it.
    RemoteWriteUnknown,
    /// QR Code capacity, encoding, or PNG rasterization error.
    QrEncode(String),
    /// LAN quick-drop socket binding or payload validation failure.
    LanDrop(String),
    /// Malformed configuration or remote repository metadata.
    InvalidConfig(String),
    /// Neither a complete collection nor a verified registry can establish peer discovery.
    RootDiscoveryUnavailable,
    /// A fresh repository scan could not reconcile local and remote synchronization state.
    ReconciliationRequired,
    /// Sync payload or commit plan exceeds the configured memory byte budget.
    PayloadBudgetExceeded {
        estimated_bytes: usize,
        max_bytes: usize,
    },
}

impl SyncError {
    pub const fn completion_status(&self) -> SyncCompletionStatus {
        match self {
            Self::ReconciliationRequired | Self::RootDiscoveryUnavailable => {
                SyncCompletionStatus::ReconciliationRequired
            }
            Self::Busy => SyncCompletionStatus::Busy,
            _ => SyncCompletionStatus::Failed,
        }
    }
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => write!(f, "another synchronization session owns the data set"),
            Self::CredentialsAbsent => {
                f.write_str(&cbx_config::t!("sync.credentials_save_for_remote"))
            }
            Self::CredentialsUnreadable => {
                f.write_str(&cbx_config::t!("sync.credentials_unreadable"))
            }
            Self::Storage(err) => write!(f, "sync storage error: {err}"),
            Self::Crypto(msg) => write!(f, "sync crypto error: {msg}"),
            Self::AuthenticationFailed(msg) => {
                write!(f, "sync E2EE authentication failed: {msg}")
            }
            Self::InvalidPassphrase(msg) => write!(f, "invalid sync E2EE passphrase: {msg}"),
            Self::Transport(msg) => write!(f, "sync transport error: {msg}"),
            Self::Unauthorized(msg) => write!(f, "sync endpoint unauthorized: {msg}"),
            Self::RateLimited {
                retry_after_secs,
                message,
            } => write!(
                f,
                "WebDAV rate limited (retry after {retry_after_secs}s): {message}"
            ),
            Self::RemoteTimeout => f.write_str("WebDAV request timed out"),
            Self::RemotePartial {
                status,
                property,
                resource_index,
            } => {
                let kind = if *property { "property" } else { "resource" };
                write!(
                    f,
                    "WebDAV listing incomplete: response #{resource_index}, {kind} HTTP {status}"
                )
            }
            Self::RemoteWriteUnknown => f.write_str("WebDAV write result is unknown"),
            Self::QrEncode(msg) => write!(f, "QR encoding error: {msg}"),
            Self::LanDrop(msg) => write!(f, "LAN quick-drop error: {msg}"),
            Self::InvalidConfig(msg) => write!(f, "invalid sync configuration: {msg}"),
            Self::RootDiscoveryUnavailable => f.write_str(
                "WebDAV peer discovery is incomplete; a complete directory or an atomic registry is required",
            ),
            Self::ReconciliationRequired => {
                write!(
                    f,
                    "remote sync repository changed again during reconciliation"
                )
            }
            Self::PayloadBudgetExceeded {
                estimated_bytes,
                max_bytes,
            } => write!(
                f,
                "sync payload exceeds memory budget ({estimated_bytes} bytes > {max_bytes} bytes)"
            ),
        }
    }
}

impl std::error::Error for SyncError {}

impl From<StorageError> for SyncError {
    fn from(err: StorageError) -> Self {
        Self::Storage(err)
    }
}

impl From<SyncError> for ClipboardXError {
    fn from(err: SyncError) -> Self {
        match err {
            SyncError::Busy | SyncError::CredentialsAbsent | SyncError::CredentialsUnreadable => {
                Self::config(err.to_string())
            }
            SyncError::Storage(s) => Self::Storage(s),
            SyncError::Crypto(msg) => Self::Storage(StorageError::crypto(msg)),
            SyncError::AuthenticationFailed(msg) => Self::Storage(StorageError::crypto(msg)),
            SyncError::InvalidPassphrase(msg) => Self::Storage(StorageError::crypto(msg)),
            SyncError::Transport(msg) => Self::Storage(StorageError::blob_io(msg)),
            SyncError::Unauthorized(msg) => Self::config(format!("WebDAV unauthorized: {msg}")),
            SyncError::RateLimited {
                retry_after_secs,
                message,
            } => Self::Storage(StorageError::blob_io(format!(
                "WebDAV rate limited (retry after {retry_after_secs}s): {message}"
            ))),
            SyncError::RemotePartial { .. }
            | SyncError::RemoteWriteUnknown
            | SyncError::RemoteTimeout => Self::Storage(StorageError::blob_io(err.to_string())),
            SyncError::QrEncode(msg) => Self::validation(msg),
            SyncError::LanDrop(msg) => Self::validation(msg),
            SyncError::InvalidConfig(msg) => Self::config(msg),
            SyncError::ReconciliationRequired | SyncError::RootDiscoveryUnavailable => {
                Self::config(err.to_string())
            }
            SyncError::PayloadBudgetExceeded {
                estimated_bytes,
                max_bytes,
            } => Self::Storage(StorageError::database(format!(
                "sync payload exceeds memory budget ({estimated_bytes} bytes > {max_bytes} bytes)"
            ))),
        }
    }
}
