//! Narrow capability port bundles for [`crate::AppWorkspaceView`] and [`crate::ShellController`].
//!
//! Neither bundle exposes `AppRuntime`, `Host`, or `HostPorts`; concrete host binding happens once
//! at the composition root (`startup.rs` / `smoke.rs`).

use std::rc::Rc;
use std::sync::Arc;

use cbx_client::{LifecycleCapability, QueryCapability};
use cbx_ipc::host::{
    CapturePort, ConfigPort, DataPort, DesktopPort, EngineLifecyclePort, HistoryQueryPort,
    PastePort, PreviewCopyPort, ShellControlPort, ShellPort, SyncPort,
};
use cbx_platform::PlatformBundle;
use cbx_ui_history::HistoryPanelPorts;
use cbx_ui_settings::SettingsViewPorts;

use crate::host_adapters::ShellViewPorts;

/// Least-privilege capability bundle injected into [`crate::AppWorkspaceView`].
#[derive(Clone)]
pub struct WorkspacePorts {
    pub config: Rc<dyn ConfigPort>,
    pub capture: Rc<dyn CapturePort>,
    pub paste: Rc<dyn PastePort>,
    pub sync: Rc<dyn SyncPort>,
    pub query: QueryCapability,
    pub lifecycle: LifecycleCapability,
    pub desktop: Arc<dyn DesktopPort>,
    pub history: Rc<dyn Fn() -> HistoryPanelPorts>,
    pub settings: Rc<dyn Fn() -> SettingsViewPorts>,
}

impl WorkspacePorts {
    pub fn config(&self) -> &dyn ConfigPort {
        &*self.config
    }

    pub fn capture(&self) -> &dyn CapturePort {
        &*self.capture
    }

    pub fn paste(&self) -> &dyn PastePort {
        &*self.paste
    }

    pub fn sync(&self) -> &dyn SyncPort {
        &*self.sync
    }

    pub fn query(&self) -> Arc<dyn HistoryQueryPort> {
        self.query.history()
    }

    pub fn shell(&self) -> &dyn ShellPort {
        self.lifecycle.shell()
    }

    pub fn engine(&self) -> Arc<dyn EngineLifecyclePort> {
        self.lifecycle.engine()
    }

    pub fn desktop(&self) -> Arc<dyn DesktopPort> {
        Arc::clone(&self.desktop)
    }
}

/// Narrow capability bundle injected into [`crate::ShellController`].
pub(crate) struct ShellControllerPorts {
    pub(crate) control: Rc<dyn ShellControlPort>,
    pub(crate) config: Rc<dyn ConfigPort>,
    pub(crate) capture: Rc<dyn CapturePort>,
    pub(crate) paste: Rc<dyn PastePort>,
    pub(crate) copy: Rc<dyn PreviewCopyPort>,
    pub(crate) sync: Rc<dyn SyncPort>,
    pub(crate) data: Rc<dyn DataPort>,
    pub(crate) query: QueryCapability,
    pub(crate) lifecycle: LifecycleCapability,
    pub(crate) desktop: Arc<dyn DesktopPort>,
    pub(crate) platform: Arc<PlatformBundle>,
    pub(crate) workspace: WorkspacePorts,
    pub(crate) view_ports: Rc<ShellViewPorts>,
}

impl ShellControllerPorts {
    pub(crate) fn config(&self) -> &dyn ConfigPort {
        &*self.config
    }

    pub(crate) fn capture(&self) -> &dyn CapturePort {
        &*self.capture
    }

    pub(crate) fn paste(&self) -> &dyn PastePort {
        &*self.paste
    }

    pub(crate) fn sync(&self) -> &dyn SyncPort {
        &*self.sync
    }

    pub(crate) fn data(&self) -> &dyn DataPort {
        &*self.data
    }

    pub(crate) fn shell(&self) -> &dyn ShellPort {
        self.lifecycle.shell()
    }

    pub(crate) fn engine(&self) -> Arc<dyn EngineLifecyclePort> {
        self.lifecycle.engine()
    }

    pub(crate) fn query(&self) -> Arc<dyn HistoryQueryPort> {
        self.query.history()
    }

    pub(crate) fn desktop(&self) -> Arc<dyn DesktopPort> {
        Arc::clone(&self.desktop)
    }
}
