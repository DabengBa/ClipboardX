#![forbid(unsafe_code)]
//! Typed client handle and consumer-scoped narrow capability handles the UI uses to reach the host.
//!
//! Full composition roots hold [`Host`], while individual views and sub-windows receive only the
//! narrow capability handle matching their least-privilege consumer role ([`QueryCapability`],
//! [`CommandCapability`], [`PreviewCapability`], [`VaultCapability`], [`SettingsCapability`],
//! or [`LifecycleCapability`]). Each capability stores only its narrow trait objects, never holds
//! a full `HostPorts` handle, supports direct construction from minimal test fakes, and provides
//! no upward escape back to [`Host`].
//!
//! # Compile-Time Least-Privilege Invariants
//!
//! ## 1. QueryCapability (read-only snapshots, queries, cold loads, and revocation checks)
//!
//! Positive example — legal read-only query actions compile cleanly:
//!
//! ```no_run
//! use cbx_client::QueryCapability;
//! use cbx_domain::{
//!     ClipItemId, FilterTab, QueryGeneration, QueryRequest, ViewFilterState, ViewInstanceId,
//! };
//!
//! fn drive_query(query: &QueryCapability) {
//!     let snap = query.history().render_snapshot();
//!     let _epochs = query.history().live_epochs();
//!     let _ = query.history().execute_query(QueryRequest {
//!         view_id: ViewInstanceId(1),
//!         query_gen: QueryGeneration(1),
//!         filter: ViewFilterState::default(),
//!         expected_dataset_epoch: Some(snap.dataset_epoch),
//!         expected_privacy_epoch: Some(snap.privacy_epoch),
//!         expected_vault_epoch: None,
//!     });
//!     let _ = query.history().load_cold_clip(ClipItemId(1));
//!     let _ = query.history().load_blob_png("blob-ref".to_owned());
//!     let _ = query.history().locate_clip_timeline_index(ClipItemId(1), FilterTab::All);
//! }
//! ```
//!
//! Negative example — `QueryCapability` cannot shut down the engine:
//!
//! ```compile_fail,E0599
//! use cbx_client::QueryCapability;
//!
//! fn try_shutdown_from_query(query: &QueryCapability) {
//!     query.history().shutdown();
//! }
//! ```
//!
//! Negative example — `QueryCapability` cannot delete history items:
//!
//! ```compile_fail,E0599
//! use cbx_client::QueryCapability;
//! use cbx_domain::ClipItemId;
//!
//! fn try_delete_history_from_query(query: &QueryCapability) {
//!     let _ = query.history().delete_items_batch(vec![ClipItemId(1)], None);
//! }
//! ```
//!
//! Negative example — `QueryCapability` cannot read decrypted vault secrets:
//!
//! ```compile_fail,E0599
//! use cbx_client::QueryCapability;
//! use cbx_domain::VaultEntryId;
//!
//! fn try_read_vault_secret_from_query(query: &QueryCapability) {
//!     let (dataset, vault, _) = query.history().live_epochs();
//!     let _ = query.history().load_vault_secret(VaultEntryId(1), (dataset, vault));
//! }
//! ```
//!
//! Negative example — `QueryCapability` cannot delete vault entries:
//!
//! ```compile_fail,E0599
//! use cbx_client::QueryCapability;
//! use cbx_domain::VaultEntryId;
//!
//! fn try_delete_vault_entry_from_query(query: &QueryCapability) {
//!     let _ = query.history().delete_vault_entry(VaultEntryId(1));
//! }
//! ```
//!
//! A history-only snapshot cannot expose vault metadata, even when unlocked.
//!
//! ```compile_fail,E0609
//! use cbx_client::QueryCapability;
//!
//! fn read_vault_rows(query: &QueryCapability) {
//!     let snapshot = query.history().render_snapshot();
//!     let _ = query.history().sanitize_stale_snapshot(&snapshot).vault_rows;
//! }
//! ```
//!
//! ```compile_fail,E0609
//! use cbx_client::QueryCapability;
//! use cbx_domain::{HistoryQueryOutcome, QueryRequest};
//!
//! fn read_vault_rows_from_query(query: &QueryCapability, request: QueryRequest) {
//!     if let HistoryQueryOutcome::Applied(snapshot) = query.history().execute_query(request) {
//!         let _ = snapshot.vault_rows.first().map(|row| (&row.username, &row.note, &row.login_url, row.has_totp));
//!     }
//! }
//! ```
//!
//! ```compile_fail,E0609
//! use cbx_client::QueryCapability;
//!
//! fn read_vault_rows_from_first_screen(query: &QueryCapability) {
//!     let _ = query.history().first_screen_projection().vault_rows;
//! }
//! ```
//!
//! ```compile_fail,E0599
//! use cbx_client::QueryCapability;
//!
//! fn obtain_vault_port(query: &QueryCapability) {
//!     let _ = query.history().vault_rows_for(&query.history().render_snapshot());
//! }
//! ```
//!
//! ```no_run
//! use cbx_client::{QueryCapability, VaultCapability};
//!
//! fn render_accounts(query: &QueryCapability, vault: &VaultCapability) {
//!     let projection = query.history().render_snapshot();
//!     let _ = vault.data().vault_rows_for(&projection);
//! }
//! ```
//!
//! ## 2. CommandCapability (plain history mutations and paste execution)
//!
//! Positive example — legal command and paste actions compile cleanly:
//!
//! ```no_run
//! use cbx_client::CommandCapability;
//! use cbx_domain::ClipItemId;
//!
//! fn drive_commands(cmd: &CommandCapability) {
//!     let _ = cmd.paste().execute_raw_text_paste("hello".to_owned());
//!     let _ = cmd.history().create_text_item("hello".to_owned(), String::new(), None);
//!     let _ = cmd.history().pin_item(ClipItemId(1));
//!     let _ = cmd.history().delete_items_batch(vec![ClipItemId(1)], None);
//! }
//! ```
//!
//! Negative example — `CommandCapability` cannot access vault unlock sessions:
//!
//! ```compile_fail,E0599
//! use cbx_client::CommandCapability;
//!
//! fn try_unlock_session_from_command(cmd: &CommandCapability) {
//!     let _ = cmd.session();
//! }
//! ```
//!
//! Negative example — `CommandCapability` cannot initialize or unlock the vault via history:
//!
//! ```compile_fail,E0599
//! use cbx_client::CommandCapability;
//!
//! fn try_init_vault_from_command(cmd: &CommandCapability) {
//!     let _ = cmd.history().init_vault_with_passphrase(b"passphrase", false);
//! }
//! ```
//!
//! Negative example — `CommandCapability` cannot shut down the engine:
//!
//! ```compile_fail,E0599
//! use cbx_client::CommandCapability;
//!
//! fn try_shutdown_from_command(cmd: &CommandCapability) {
//!     cmd.history().shutdown();
//! }
//! ```
//!
//! Negative example — `CommandCapability` cannot reach shell quit controls:
//!
//! ```compile_fail,E0599
//! use cbx_client::CommandCapability;
//!
//! fn try_shell_quit_from_command(cmd: &CommandCapability) {
//!     cmd.shell().shutdown_gracefully();
//! }
//! ```
//!
//! ## 3. PreviewCapability (config snapshots, zoom persistence, non-secret copy, and toasts)
//!
//! Positive example — legal preview actions compile cleanly:
//!
//! ```no_run
//! use cbx_client::PreviewCapability;
//! use cbx_domain::ClipboardPayload;
//!
//! fn drive_preview(preview: &PreviewCapability) {
//!     let _cfg = preview.config().snapshot_config();
//!     preview.config().persist_hover_zoom_steps(true, 2);
//!     let _ = preview.paste().execute_raw_text_copy_only("snippet".to_owned());
//!     let _ = preview.paste().write_clipboard_with_copy_cue(&ClipboardPayload::Text {
//!         plain: "copied".to_owned(),
//!     });
//!     preview.push_toast("copied".to_owned());
//! }
//! ```
//!
//! Negative example — `PreviewCapability` cannot shut down or request app quit:
//!
//! ```compile_fail,E0599
//! use cbx_client::PreviewCapability;
//!
//! fn try_shutdown_from_preview(preview: &PreviewCapability) {
//!     preview.shell().request_quit();
//! }
//! ```
//!
//! Negative example — `PreviewCapability` cannot access vault sessions or secrets:
//!
//! ```compile_fail,E0599
//! use cbx_client::PreviewCapability;
//!
//! fn try_read_vault_from_preview(preview: &PreviewCapability) {
//!     let _ = preview.vault();
//! }
//! ```
//!
//! Negative example — `PreviewCapability` cannot escalate back to a full [`Host`]:
//!
//! ```compile_fail,E0599
//! use cbx_client::{Host, PreviewCapability};
//!
//! fn try_escalate_to_full_host(preview: &PreviewCapability) -> Host {
//!     preview.into_host()
//! }
//! ```
//!
//! Negative example — `PreviewCapability` cannot mutate global configuration:
//!
//! ```compile_fail,E0599
//! use cbx_client::PreviewCapability;
//!
//! fn try_mutate_global_config_from_preview(preview: &PreviewCapability) {
//!     let _ = preview.config().update_config_with(&mut |cfg| {
//!         cfg.local.launch_at_startup = true;
//!     });
//! }
//! ```
//!
//! Negative example — `PreviewCapability` cannot change startup registration:
//!
//! ```compile_fail,E0599
//! use cbx_client::PreviewCapability;
//!
//! fn try_change_startup_from_preview(preview: &PreviewCapability) {
//!     let _ = preview.config().set_launch_at_startup(true);
//! }
//! ```
//!
//! Negative example — `PreviewCapability` cannot write confidential vault secrets:
//!
//! ```compile_fail,E0599
//! use cbx_client::PreviewCapability;
//!
//! fn try_write_secret_from_preview(preview: &PreviewCapability) {
//!     let _ = preview.paste().write_vault_secret_to_clipboard(
//!         cbx_domain::VaultEntryId(1), cbx_domain::VaultCopyField::Password,
//!         (cbx_domain::DatasetEpoch(1), cbx_domain::VaultEpoch(1)),
//!     );
//! }
//! ```
//!
//! ## 4. VaultCapability (vault unlock sessions and credential CRUD)
//!
//! Positive example — legal vault session and entry operations compile cleanly:
//!
//! ```no_run
//! use cbx_client::VaultCapability;
//! use cbx_domain::{DatasetEpoch, VaultEntryId, VaultEpoch};
//!
//! fn drive_vault(
//!     vault: &VaultCapability,
//!     id: VaultEntryId,
//!     accepted_epochs: (DatasetEpoch, VaultEpoch),
//! ) {
//!     let _auth = vault.session().auth_service();
//!     let _ = vault.data().load_vault_secret(id, accepted_epochs);
//!     let _ = vault.data().delete_vault_entry(id);
//!     let _ = vault.session().lock_vault_session();
//! }
//! ```
//!
//! Negative example — `VaultCapability` cannot delete plain clipboard history:
//!
//! ```compile_fail,E0599
//! use cbx_client::VaultCapability;
//! use cbx_domain::ClipItemId;
//!
//! fn try_delete_plain_history_from_vault(vault: &VaultCapability) {
//!     let _ = vault.data().delete_items_batch(vec![ClipItemId(1)], None);
//! }
//! ```
//!
//! Negative example — `VaultCapability` cannot shut down the engine or quit the app:
//!
//! ```compile_fail,E0599
//! use cbx_client::VaultCapability;
//!
//! fn try_shutdown_from_vault(vault: &VaultCapability) {
//!     vault.data().shutdown();
//! }
//! ```
//!
//! ## 5. SettingsCapability (preferences, hotkeys, sync, OCR, updates, storage, maintenance)
//!
//! Positive example — legal settings and maintenance operations compile cleanly:
//!
//! ```no_run
//! use cbx_client::SettingsCapability;
//!
//! fn drive_settings(settings: &SettingsCapability) {
//!     let _cfg = settings.config().snapshot_config();
//!     let _ = settings.hotkeys().last_hotkey_issue();
//!     let _ = settings.sync().webdav_sync_ui_snapshot();
//!     let _ = settings.ocr().list_ocr_plugins();
//!     let _ = settings.updates().update_status();
//!     let _ = settings.data().storage_breakdown();
//!     let _ = settings.vault_session().prepare_vault_passphrase_change();
//!     let _status = settings.maintenance().maintenance_status();
//!     let _ = settings.maintenance().prune_retention();
//! }
//! ```
//!
//! Negative example — `SettingsCapability` cannot read decrypted vault secrets via maintenance:
//!
//! ```compile_fail,E0599
//! use cbx_client::SettingsCapability;
//! use cbx_domain::{DatasetEpoch, VaultEntryId, VaultEpoch};
//!
//! fn try_read_vault_secret_from_settings_maintenance(
//!     settings: &SettingsCapability,
//!     accepted_epochs: (DatasetEpoch, VaultEpoch),
//! ) {
//!     let _ = settings.maintenance().load_vault_secret(VaultEntryId(1), accepted_epochs);
//! }
//! ```
//!
//! Negative example — `SettingsCapability` cannot read decrypted vault secrets via session:
//!
//! ```compile_fail,E0599
//! use cbx_client::SettingsCapability;
//! use cbx_domain::{DatasetEpoch, VaultEntryId, VaultEpoch};
//!
//! fn try_read_vault_secret_from_settings_session(
//!     settings: &SettingsCapability,
//!     accepted_epochs: (DatasetEpoch, VaultEpoch),
//! ) {
//!     let _ = settings.vault_session().load_vault_secret(VaultEntryId(1), accepted_epochs);
//! }
//! ```
//!
//! ## 6. LifecycleCapability (shell events, visibility hints, and shutdown/relaunch)
//!
//! Positive example — legal lifecycle operations compile cleanly:
//!
//! ```no_run
//! use cbx_client::LifecycleCapability;
//!
//! fn drive_lifecycle(lifecycle: &LifecycleCapability) {
//!     let _caps = lifecycle.shell().capabilities();
//!     lifecycle.engine().set_ui_visible(false);
//!     lifecycle.shell().shutdown_gracefully();
//!     lifecycle.engine().shutdown();
//! }
//! ```
//!
//! Negative example — `LifecycleCapability` cannot obtain a history query handle:
//!
//! ```compile_fail,E0599
//! use cbx_client::LifecycleCapability;
//!
//! fn try_get_history_from_lifecycle(lifecycle: &LifecycleCapability) {
//!     let _ = lifecycle.history();
//! }
//! ```
//!
//! Negative example — `LifecycleCapability` cannot read history snapshots through engine lifecycle:
//!
//! ```compile_fail,E0599
//! use cbx_client::LifecycleCapability;
//!
//! fn try_read_snapshot_from_lifecycle_engine(lifecycle: &LifecycleCapability) {
//!     let _ = lifecycle.engine().render_snapshot();
//! }
//! ```

use std::rc::Rc;
use std::sync::Arc;

use cbx_ipc::host::projection;
use cbx_ipc::host::{
    CapturePort, ConfigPort, DataPort, DesktopPort, EngineLifecyclePort, HistoryCommandPort,
    HistoryMaintenancePort, HistoryQueryPort, HistoryService, HostPorts, HotkeyPort, OcrPort,
    PastePort, PreviewConfigPort, PreviewCopyPort, ShellPort, SyncPort, ToastPort, UpdatePort,
    VaultDataPort, VaultSessionPort,
};

/// UI-thread full handle to the host, retained only by the top-level shell composition root.
#[derive(Clone)]
pub struct Host {
    ports: Rc<dyn HostPorts>,
}

impl Host {
    /// Wraps a host implementation.
    pub fn new(ports: Rc<dyn HostPorts>) -> Self {
        Self { ports }
    }

    /// Projects a read-only history query capability without mutations, vault secrets, or shutdown.
    pub fn query_capability(&self) -> QueryCapability {
        QueryCapability::new(projection::project_history_query(&*self.ports))
    }

    /// Projects a plain-history write and paste capability without vault unlock or quit access.
    pub fn command_capability(&self) -> CommandCapability {
        CommandCapability::new(
            projection::project_paste(Rc::clone(&self.ports)),
            projection::project_history_commands(&*self.ports),
        )
    }

    /// Projects a preview-only capability restricted to config snapshots, hover zoom persistence,
    /// non-secret clipboard copy, and feedback toasts.
    pub fn preview_capability(&self) -> PreviewCapability {
        PreviewCapability::new(
            projection::project_preview_config(Rc::clone(&self.ports)),
            projection::project_preview_copy(Rc::clone(&self.ports)),
            projection::project_toast(Rc::clone(&self.ports)),
        )
    }

    /// Projects a vault capability scoped to unlock sessions and vault entry CRUD without plain
    /// history deletion or application shutdown.
    pub fn vault_capability(&self) -> VaultCapability {
        VaultCapability::new(
            projection::project_vault_session(Rc::clone(&self.ports)),
            projection::project_vault_data(&*self.ports),
        )
    }

    /// Projects a settings capability scoped to preferences, hotkeys, sync, OCR, updates, storage
    /// maintenance, and vault policy without vault secret decryption.
    pub fn settings_capability(&self) -> SettingsCapability {
        SettingsCapability::new(SettingsPorts {
            config: projection::project_config(Rc::clone(&self.ports)),
            hotkeys: projection::project_hotkeys(Rc::clone(&self.ports)),
            sync: projection::project_sync(Rc::clone(&self.ports)),
            ocr: projection::project_ocr(Rc::clone(&self.ports)),
            updates: projection::project_updates(Rc::clone(&self.ports)),
            data: projection::project_data(Rc::clone(&self.ports)),
            vault_session: projection::project_vault_session(Rc::clone(&self.ports)),
            maintenance: projection::project_history_maintenance(&*self.ports),
        })
    }

    /// Projects a lifecycle capability scoped to shell lifecycle events and engine shutdown
    /// without history reading or credential access.
    pub fn lifecycle_capability(&self) -> LifecycleCapability {
        LifecycleCapability::new(
            projection::project_shell(Rc::clone(&self.ports)),
            projection::project_engine_lifecycle(&*self.ports),
        )
    }

    /// Projects a standalone capture port handle for composition roots.
    pub fn capture_port(&self) -> Rc<dyn CapturePort> {
        projection::project_capture(Rc::clone(&self.ports))
    }

    /// Projects a standalone configuration port handle for composition roots.
    pub fn config_port(&self) -> Rc<dyn ConfigPort> {
        projection::project_config(Rc::clone(&self.ports))
    }

    /// Projects a standalone paste port handle for composition roots.
    pub fn paste_port(&self) -> Rc<dyn PastePort> {
        projection::project_paste(Rc::clone(&self.ports))
    }

    /// Projects a standalone sync port handle for composition roots.
    pub fn sync_port(&self) -> Rc<dyn SyncPort> {
        projection::project_sync(Rc::clone(&self.ports))
    }

    /// Projects a standalone OCR port handle for composition roots.
    pub fn ocr_port(&self) -> Rc<dyn OcrPort> {
        projection::project_ocr(Rc::clone(&self.ports))
    }

    /// Projects a standalone update port handle for composition roots.
    pub fn update_port(&self) -> Rc<dyn UpdatePort> {
        projection::project_updates(Rc::clone(&self.ports))
    }

    /// Projects a standalone data port handle for composition roots.
    pub fn data_port(&self) -> Rc<dyn DataPort> {
        projection::project_data(Rc::clone(&self.ports))
    }

    /// Projects a standalone shell port handle for composition roots.
    pub fn shell_port(&self) -> Rc<dyn ShellPort> {
        projection::project_shell(Rc::clone(&self.ports))
    }

    /// Update checks and installation.
    pub fn updates(&self) -> &dyn UpdatePort {
        self.ports.updates()
    }
    /// OCR engines and plugins.
    pub fn ocr(&self) -> &dyn OcrPort {
        self.ports.ocr()
    }
    /// Configuration.
    pub fn config(&self) -> &dyn ConfigPort {
        self.ports.config()
    }
    /// Capture pause and foreground target.
    pub fn capture(&self) -> &dyn CapturePort {
        self.ports.capture()
    }
    /// Paste, copy and the paste queue.
    pub fn paste(&self) -> &dyn PastePort {
        self.ports.paste()
    }
    /// WebDAV sync and LAN quick-drop.
    pub fn sync(&self) -> &dyn SyncPort {
        self.ports.sync()
    }
    /// Global shortcuts.
    pub fn hotkeys(&self) -> &dyn HotkeyPort {
        self.ports.hotkeys()
    }
    /// Data directory, storage usage and diagnostics.
    pub fn data(&self) -> &dyn DataPort {
        self.ports.data()
    }
    /// Vault unlock session.
    pub fn vault(&self) -> &dyn VaultSessionPort {
        self.ports.vault()
    }
    /// UI events, toasts, modal state and lifecycle.
    pub fn shell(&self) -> &dyn ShellPort {
        self.ports.shell()
    }
    /// Background-safe history service.
    pub fn history(&self) -> Arc<dyn HistoryService> {
        self.ports.history()
    }
    /// Background-safe desktop integration.
    pub fn desktop(&self) -> Arc<dyn DesktopPort> {
        self.ports.desktop()
    }
}

/// Read-only history query capability scoped to snapshots, queries, cold loads, and revocation
/// checks without mutation, vault secret, or shutdown authority.
#[derive(Clone)]
pub struct QueryCapability {
    history: Arc<dyn HistoryQueryPort>,
}

impl QueryCapability {
    /// Builds a query capability directly from a minimal [`HistoryQueryPort`] implementation.
    pub fn new(history: Arc<dyn HistoryQueryPort>) -> Self {
        Self { history }
    }

    pub fn history(&self) -> Arc<dyn HistoryQueryPort> {
        Arc::clone(&self.history)
    }
}

/// Plain-history write and paste capability without vault session unlock or shutdown authority.
#[derive(Clone)]
pub struct CommandCapability {
    paste: Rc<dyn PastePort>,
    history: Arc<dyn HistoryCommandPort>,
}

impl CommandCapability {
    /// Builds a command capability directly from narrow paste and history-command ports.
    pub fn new(paste: Rc<dyn PastePort>, history: Arc<dyn HistoryCommandPort>) -> Self {
        Self { paste, history }
    }

    pub fn paste(&self) -> &dyn PastePort {
        &*self.paste
    }

    pub fn history(&self) -> Arc<dyn HistoryCommandPort> {
        Arc::clone(&self.history)
    }
}

/// Least-privilege capability for preview surfaces: read config snapshots, persist hover zoom,
/// copy non-secret snippets to the clipboard, and emit preview feedback toasts.
#[derive(Clone)]
pub struct PreviewCapability {
    config: Rc<dyn PreviewConfigPort>,
    paste: Rc<dyn PreviewCopyPort>,
    toast: Rc<dyn ToastPort>,
}

impl PreviewCapability {
    /// Builds a preview capability directly from minimal preview ports with zero `HostPorts`.
    pub fn new(
        config: Rc<dyn PreviewConfigPort>,
        paste: Rc<dyn PreviewCopyPort>,
        toast: Rc<dyn ToastPort>,
    ) -> Self {
        Self {
            config,
            paste,
            toast,
        }
    }

    pub fn config(&self) -> &dyn PreviewConfigPort {
        &*self.config
    }

    pub fn paste(&self) -> &dyn PreviewCopyPort {
        &*self.paste
    }

    pub fn push_toast(&self, message: String) {
        self.toast.push_toast(message);
    }
}

/// Vault-scoped capability for unlock/lock sessions and credential CRUD without plain history
/// deletion or application shutdown.
#[derive(Clone)]
pub struct VaultCapability {
    session: Rc<dyn VaultSessionPort>,
    data: Arc<dyn VaultDataPort>,
}

impl VaultCapability {
    /// Builds a vault capability directly from narrow vault session and data ports.
    pub fn new(session: Rc<dyn VaultSessionPort>, data: Arc<dyn VaultDataPort>) -> Self {
        Self { session, data }
    }

    pub fn session(&self) -> &dyn VaultSessionPort {
        &*self.session
    }

    pub fn data(&self) -> Arc<dyn VaultDataPort> {
        Arc::clone(&self.data)
    }
}

/// Narrow port bundle required to construct a [`SettingsCapability`] without a full `Host`.
pub struct SettingsPorts {
    pub config: Rc<dyn ConfigPort>,
    pub hotkeys: Rc<dyn HotkeyPort>,
    pub sync: Rc<dyn SyncPort>,
    pub ocr: Rc<dyn OcrPort>,
    pub updates: Rc<dyn UpdatePort>,
    pub data: Rc<dyn DataPort>,
    pub vault_session: Rc<dyn VaultSessionPort>,
    pub maintenance: Arc<dyn HistoryMaintenancePort>,
}

/// Settings-scoped capability exposing configuration, hotkeys, sync, OCR, updates, storage data,
/// vault policy session controls, and maintenance operations without vault secret decryption.
#[derive(Clone)]
pub struct SettingsCapability {
    config: Rc<dyn ConfigPort>,
    hotkeys: Rc<dyn HotkeyPort>,
    sync: Rc<dyn SyncPort>,
    ocr: Rc<dyn OcrPort>,
    updates: Rc<dyn UpdatePort>,
    data: Rc<dyn DataPort>,
    vault_session: Rc<dyn VaultSessionPort>,
    maintenance: Arc<dyn HistoryMaintenancePort>,
}

impl SettingsCapability {
    /// Builds a settings capability directly from narrow settings ports.
    pub fn new(ports: SettingsPorts) -> Self {
        Self {
            config: ports.config,
            hotkeys: ports.hotkeys,
            sync: ports.sync,
            ocr: ports.ocr,
            updates: ports.updates,
            data: ports.data,
            vault_session: ports.vault_session,
            maintenance: ports.maintenance,
        }
    }

    pub fn config(&self) -> &dyn ConfigPort {
        &*self.config
    }

    pub fn hotkeys(&self) -> &dyn HotkeyPort {
        &*self.hotkeys
    }

    pub fn sync(&self) -> &dyn SyncPort {
        &*self.sync
    }

    pub fn ocr(&self) -> &dyn OcrPort {
        &*self.ocr
    }

    pub fn updates(&self) -> &dyn UpdatePort {
        &*self.updates
    }

    pub fn data(&self) -> &dyn DataPort {
        &*self.data
    }

    pub fn vault_session(&self) -> &dyn VaultSessionPort {
        &*self.vault_session
    }

    pub fn maintenance(&self) -> Arc<dyn HistoryMaintenancePort> {
        Arc::clone(&self.maintenance)
    }
}

/// Lifecycle-scoped capability exposing shell events and engine lifecycle controls without
/// history reads, mutations, or vault access.
#[derive(Clone)]
pub struct LifecycleCapability {
    shell: Rc<dyn ShellPort>,
    engine: Arc<dyn EngineLifecyclePort>,
}

impl LifecycleCapability {
    /// Builds a lifecycle capability directly from narrow shell and engine-lifecycle ports.
    pub fn new(shell: Rc<dyn ShellPort>, engine: Arc<dyn EngineLifecyclePort>) -> Self {
        Self { shell, engine }
    }

    pub fn shell(&self) -> &dyn ShellPort {
        &*self.shell
    }

    pub fn engine(&self) -> Arc<dyn EngineLifecyclePort> {
        Arc::clone(&self.engine)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    use cbx_domain::{
        AppConfig, ClipItem, ClipItemId, ClipKind, ClipSummary, ClipboardPayload, ClipboardXError,
        FilterTab, HistoryProjection, HistoryQueryOutcome as QueryOutcome, PlatformError,
        QueryGeneration, QueryRequest, SmartSubtype, ViewFilterState, ViewInstanceId,
    };
    use cbx_ipc::host::{HistoryQueryPort, PreviewConfigPort, PreviewCopyPort, ToastPort};

    use super::{PreviewCapability, QueryCapability};

    struct MinimalPreviewFake {
        cfg: Arc<AppConfig>,
        zoom_writes: RefCell<Vec<(bool, i32)>>,
        raw_copies: RefCell<Vec<String>>,
        payload_copies: RefCell<Vec<ClipboardPayload>>,
        toasts: RefCell<Vec<String>>,
    }

    impl MinimalPreviewFake {
        fn new() -> Self {
            Self {
                cfg: Arc::new(AppConfig::default()),
                zoom_writes: RefCell::new(Vec::new()),
                raw_copies: RefCell::new(Vec::new()),
                payload_copies: RefCell::new(Vec::new()),
                toasts: RefCell::new(Vec::new()),
            }
        }
    }

    impl PreviewConfigPort for MinimalPreviewFake {
        fn snapshot_config(&self) -> Arc<AppConfig> {
            Arc::clone(&self.cfg)
        }

        fn persist_hover_zoom_steps(&self, is_image: bool, steps: i32) {
            self.zoom_writes.borrow_mut().push((is_image, steps));
        }
    }

    impl PreviewCopyPort for MinimalPreviewFake {
        fn execute_raw_text_copy_only(&self, plain: String) -> Result<(), PlatformError> {
            self.raw_copies.borrow_mut().push(plain);
            Ok(())
        }

        fn write_clipboard_with_copy_cue(
            &self,
            payload: &ClipboardPayload,
        ) -> Result<(), PlatformError> {
            self.payload_copies.borrow_mut().push(payload.clone());
            Ok(())
        }
    }

    impl ToastPort for MinimalPreviewFake {
        fn push_toast(&self, message: String) {
            self.toasts.borrow_mut().push(message);
        }
    }

    struct MinimalQueryFake {
        snapshot: Arc<HistoryProjection>,
        filters: Mutex<Vec<ViewFilterState>>,
        queries: Mutex<Vec<u64>>,
    }

    impl MinimalQueryFake {
        fn new() -> Self {
            Self {
                snapshot: Arc::new(HistoryProjection::default()),
                filters: Mutex::new(Vec::new()),
                queries: Mutex::new(Vec::new()),
            }
        }
    }

    impl HistoryQueryPort for MinimalQueryFake {
        fn render_snapshot(&self) -> Arc<HistoryProjection> {
            Arc::clone(&self.snapshot)
        }

        fn execute_query(&self, request: QueryRequest) -> QueryOutcome {
            if let Ok(mut guard) = self.queries.lock() {
                guard.push(request.query_gen.0);
            }
            QueryOutcome::Applied(Arc::clone(&self.snapshot))
        }

        fn set_filter(&self, filter: ViewFilterState) -> Result<(), ClipboardXError> {
            if let Ok(mut guard) = self.filters.lock() {
                guard.push(filter);
            }
            Ok(())
        }

        fn load_cold_clip(&self, id: ClipItemId) -> Result<ClipItem, ClipboardXError> {
            Ok(ClipItem {
                summary: ClipSummary {
                    id,
                    content_hash: "h".to_owned(),
                    kind: ClipKind::Text,
                    subtype: SmartSubtype::Plain,
                    detected_lang: None,
                    preview_text: "cold-preview".to_owned(),
                    ocr_text: String::new(),
                    alias: String::new(),
                    thumb_ref: None,
                    meta_json: "{}".to_owned(),
                    source_app_name: None,
                    is_favorite: false,
                    pin_order: None,
                    group_id: None,
                    use_count: 1,
                    byte_size: 12,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                    sync_uuid: String::new(),
                    derived_text: None,
                    has_native_formats: false,
                    tags: Vec::new(),
                    match_snippet: None,
                },
                full_text: "cold-preview".to_owned(),
                formats: Vec::new(),
            })
        }

        fn load_preview_source(
            &self,
            _id: cbx_domain::ClipItemId,
            _hash: String,
        ) -> Result<Option<Vec<u8>>, cbx_domain::ClipboardXError> {
            Ok(None)
        }
        fn load_blob_png(&self, _blob_ref: String) -> Result<Vec<u8>, ClipboardXError> {
            Ok(vec![0x89, b'P', b'N', b'G'])
        }

        fn locate_clip_timeline_index(
            &self,
            _id: ClipItemId,
            _tab: FilterTab,
        ) -> Result<Option<usize>, ClipboardXError> {
            Ok(Some(0))
        }

        fn query_unprotected_ids_for_filter(
            &self,
            _filter: ViewFilterState,
        ) -> Result<Vec<ClipItemId>, ClipboardXError> {
            Ok(vec![ClipItemId(7)])
        }
    }

    #[test]
    fn preview_capability_operates_with_minimal_fake_and_zero_host_ports() {
        let fake = Rc::new(MinimalPreviewFake::new());
        let preview = PreviewCapability::new(
            Rc::clone(&fake) as Rc<dyn PreviewConfigPort>,
            Rc::clone(&fake) as Rc<dyn PreviewCopyPort>,
            Rc::clone(&fake) as Rc<dyn ToastPort>,
        );

        let _cfg = preview.config().snapshot_config();
        preview.config().persist_hover_zoom_steps(true, 3);
        let copy_res = preview
            .paste()
            .execute_raw_text_copy_only("snippet".to_owned());
        assert!(copy_res.is_ok());
        let cue_res = preview
            .paste()
            .write_clipboard_with_copy_cue(&ClipboardPayload::Text {
                plain: "payload".to_owned(),
            });
        assert!(cue_res.is_ok());
        preview.push_toast("copied".to_owned());

        assert_eq!(*fake.zoom_writes.borrow(), vec![(true, 3)]);
        assert_eq!(*fake.raw_copies.borrow(), vec!["snippet".to_owned()]);
        assert_eq!(fake.payload_copies.borrow().len(), 1);
        assert_eq!(*fake.toasts.borrow(), vec!["copied".to_owned()]);
    }

    #[test]
    fn query_capability_operates_with_minimal_fake_and_zero_host_ports() {
        let fake = Arc::new(MinimalQueryFake::new());
        let query = QueryCapability::new(Arc::clone(&fake) as Arc<dyn HistoryQueryPort>);

        let snap = query.history().render_snapshot();
        let outcome = query.history().execute_query(QueryRequest {
            view_id: ViewInstanceId(1),
            query_gen: QueryGeneration(9),
            filter: ViewFilterState::default(),
            expected_dataset_epoch: Some(snap.dataset_epoch),
            expected_privacy_epoch: Some(snap.privacy_epoch),
            expected_vault_epoch: None,
        });
        assert!(matches!(outcome, QueryOutcome::Applied(_)));
        let cold = query.history().load_cold_clip(ClipItemId(7));
        assert!(cold.is_ok());
        let png = query.history().load_blob_png("ref-7".to_owned());
        assert_eq!(png.ok(), Some(vec![0x89, b'P', b'N', b'G']));
        let idx = query
            .history()
            .locate_clip_timeline_index(ClipItemId(7), FilterTab::All);
        assert_eq!(idx.ok(), Some(Some(0)));
        assert_eq!(fake.queries.lock().map(|g| g.clone()).ok(), Some(vec![9]));
    }
}
