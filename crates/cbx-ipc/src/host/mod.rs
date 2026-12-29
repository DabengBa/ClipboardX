//! Typed host contract consumed by the UI: one narrow port trait per capability plus the data
//! types that cross the boundary. Calls are in-process; nothing here is serialized.
//!
//! - Reads return the latest published state without waiting on the host.
//! - Commands report their outcome through the return value or a later event.
pub mod capture;
pub mod config;
pub mod controller;
pub mod data;
pub mod desktop;
pub mod events;
pub mod history;
pub mod hotkey;
pub mod modal;
pub mod ocr;
pub mod paste;
pub mod projection;
pub mod shell;
pub mod sync;
pub mod update;
pub mod vault;
pub use capture::CapturePort;
pub use config::{ConfigPort, PreviewConfigPort};
pub use controller::{HotkeyTriggerDecision, ShellControlPort};
pub use data::{DataPort, StorageBreakdown};
pub use desktop::DesktopPort;
pub use events::UiEvent;
pub use history::{
    EngineLifecyclePort, HistoryCommandPort, HistoryMaintenancePort, HistoryMaintenanceStatus,
    HistoryQueryPort, HistoryService, VaultDataPort,
};
pub use hotkey::{HotkeyPort, HotkeySlot};
pub use modal::ModalDialogGuard;
pub use ocr::{OcrDownloadStatus, OcrPluginInstaller, OcrPort};
pub use paste::{PasteHandoff, PastePort, PreviewCopyPort, QueuePasteGuard};
pub use shell::{ShellPort, ToastPort};
pub use sync::{
    LanDropSession, LoadedSyncCredentials, SyncPort, SyncRunFailure, SyncService,
    WebDavSyncRequest, WebDavSyncUiSnapshot,
};
pub use update::{UpdatePort, UpdateStatus};
pub use vault::{VaultAsyncAuthOutcome, VaultAuthService, VaultSessionPort};

use std::sync::Arc;

/// Every port the UI uses, served by one host implementation.
pub trait HostPorts {
    fn updates(&self) -> &dyn UpdatePort;
    fn ocr(&self) -> &dyn OcrPort;
    fn config(&self) -> &dyn ConfigPort;
    fn capture(&self) -> &dyn CapturePort;
    fn paste(&self) -> &dyn PastePort;
    fn sync(&self) -> &dyn SyncPort;
    fn hotkeys(&self) -> &dyn HotkeyPort;
    fn data(&self) -> &dyn DataPort;
    fn vault(&self) -> &dyn VaultSessionPort;
    fn shell(&self) -> &dyn ShellPort;
    /// Background-safe history service.
    fn history(&self) -> Arc<dyn HistoryService>;
    /// Background-safe desktop integration.
    fn desktop(&self) -> Arc<dyn DesktopPort>;
}
