//! WebDAV synchronization, sync credentials and LAN quick-drop sessions.
use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use cbx_domain::{
    ClipboardXError, LanDropConfig, LanSharedClip, StorageError, SyncCompletionStatus,
    SyncRunReport, WebDavSyncStatusRecord,
};
use zeroize::Zeroizing;

use super::ModalDialogGuard;

/// Saved `(webdav_password, e2ee_master_passphrase)` pair.
pub type LoadedSyncCredentials = (Zeroizing<String>, Zeroizing<Vec<u8>>);

/// Live WebDAV sync state for the panel chrome, toolbox and the settings sync card.
#[derive(Debug, Clone)]
pub struct WebDavSyncUiSnapshot {
    pub enabled_and_configured: bool,
    pub is_syncing: bool,
    pub last_status: Option<WebDavSyncStatusRecord>,
}

/// Failed sync run reduced to what the UI shows and the status record keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRunFailure {
    /// Human-readable error.
    pub message: String,
    /// Server-requested `Retry-After` cooldown.
    pub rate_limit_secs: Option<u64>,
    pub completion_status: SyncCompletionStatus,
}

impl fmt::Display for SyncRunFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Connection and secrets for one manual WebDAV sync run.
pub struct WebDavSyncRequest {
    pub endpoint_url: String,
    pub username: String,
    pub password: Zeroizing<String>,
    pub remote_dir: String,
    pub e2ee_passphrase: Zeroizing<Vec<u8>>,
}

/// Blocking sync and credential operations, safe to run on a background thread.
pub trait SyncService: Send + Sync {
    /// Saved credentials, if any.
    fn load_credentials(&self) -> Result<Option<LoadedSyncCredentials>, StorageError>;
    /// Saves credentials to the OS secret store.
    fn save_credentials(&self, request: WebDavSyncRequest) -> Result<(), StorageError>;
    /// Removes saved credentials.
    fn clear_credentials(&self) -> Result<(), StorageError>;
    /// Checks that the server accepts the credentials and the remote directory exists.
    fn test_webdav_connection(
        &self,
        endpoint_url: String,
        username: String,
        password: Zeroizing<String>,
        remote_dir: String,
    ) -> Result<(), ClipboardXError>;
    /// Runs one bidirectional sync and refreshes the cached derived key.
    fn run_manual_webdav_sync(
        &self,
        request: WebDavSyncRequest,
    ) -> Result<SyncRunReport, SyncRunFailure>;
}

/// Running LAN quick-drop server. Dropping or stopping it closes the port.
pub trait LanDropSession: Send {
    /// Stops the server now.
    fn stop(&mut self);
    /// Whether the server still accepts connections.
    fn is_running(&self) -> bool;
    /// When the session closes on its own.
    fn expires_at(&self) -> Instant;
    /// Offers `clip` to the paired phone, or nothing.
    fn set_shared_clip(&self, clip: Option<LanSharedClip>);
    /// Pairing QR code as PNG.
    fn qr_png_bytes(&self) -> &[u8];
    /// Pairing URL encoded in the QR code.
    fn pairing_url(&self) -> &str;
    /// Listening TCP port.
    fn port(&self) -> u16;
    /// Session token embedded in the pairing URL.
    fn token(&self) -> &str;
}

/// WebDAV sync state, triggers and LAN quick-drop.
pub trait SyncPort {
    /// Current sync state for the UI.
    fn webdav_sync_ui_snapshot(&self) -> WebDavSyncUiSnapshot;
    /// Last persisted sync status.
    fn load_last_webdav_sync_status(&self) -> Option<WebDavSyncStatusRecord>;
    /// Saved credentials, if any.
    fn load_sync_credentials(&self) -> Result<Option<LoadedSyncCredentials>, StorageError>;
    /// Starts a background bidirectional sync; returns whether one started.
    fn trigger_manual_webdav_sync(&self, emit_toast: bool) -> bool;
    /// Reloads sync settings after the user changed them.
    fn notify_sync_config_changed(&self);
    /// Drops cached derived keys and remote listings after a credential change.
    fn invalidate_webdav_sync_caches(&self);
    /// Lets the sync scheduler run its summon-time check.
    fn notify_panel_summoned_for_sync(&self);
    /// Wakes configured periodic sync after a native recovery hint.
    fn notify_sync_recovery(&self);
    /// Whether a sync run is in progress.
    fn has_in_flight_sync(&self) -> bool;
    /// Keeps the panel open while a settings sync action runs.
    fn enter_sync_operation(&self) -> ModalDialogGuard;
    /// Handle for blocking sync and credential work.
    fn sync_service(&self) -> Arc<dyn SyncService>;
    /// Records the outcome of a run started through [`SyncService::run_manual_webdav_sync`].
    fn record_manual_webdav_sync_outcome(
        &self,
        result: Result<SyncRunReport, &SyncRunFailure>,
    ) -> WebDavSyncStatusRecord;
    /// Starts a LAN quick-drop session. Received items are stored and announced by the host;
    /// `on_received` runs after each stored item.
    fn start_lan_drop(
        &self,
        config: LanDropConfig,
        on_received: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn LanDropSession>, String>;
}
