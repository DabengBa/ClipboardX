//! Grouped per-page state containers for `SettingsView` so transient banners, inline forms,
//! IME composition checks, and sensitive password inputs share a single source of truth.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use cbx_domain::HotkeyCaptureSubscription;
use cbx_domain::WebDavSyncStatusRecord;
use gpui_kit::component::input::InputState;
use gpui_kit::{App, Entity, Task, Window};

use cbx_ipc::host::ModalDialogGuard;
use cbx_ipc::host::{HotkeySlot, StorageBreakdown};

use super::sync_card::SyncBusyAction;

fn clear_input_if_non_empty(input: &Entity<InputState>, window: &mut Window, cx: &mut App) {
    if !input.read(cx).value().is_empty() {
        input.update(cx, |state, cx| state.set_value("", window, cx));
    }
}

/// Inline form inputs and cached desktop app list owned by the Privacy & Filter page.
pub(super) struct PrivacyPageState {
    pub(super) blacklist_input: Entity<InputState>,
    pub(super) blacklist_adding: bool,
    pub(super) ignore_regex_input: Entity<InputState>,
    pub(super) ignore_regex_adding: bool,
    pub(super) ignore_regex_error: Option<String>,
    pub(super) ignore_title_input: Entity<InputState>,
    pub(super) ignore_title_adding: bool,
    pub(super) running_apps: Vec<String>,
}

impl PrivacyPageState {
    pub(super) fn clear_transient(&mut self) {
        self.blacklist_adding = false;
        self.ignore_regex_adding = false;
        self.ignore_regex_error = None;
        self.ignore_title_adding = false;
    }

    pub(super) fn has_open_inline_form(&self) -> bool {
        self.blacklist_adding || self.ignore_regex_adding || self.ignore_title_adding
    }
}

/// Active global hotkey capture session state owned by the Hotkeys page.
pub(super) struct HotkeyPageState {
    pub(super) recording_hotkey: Option<HotkeySlot>,
    pub(super) capture_guard: Option<Box<dyn HotkeyCaptureSubscription>>,
    pub(super) capture_epoch: u64,
    pub(super) error: Option<String>,
}

impl HotkeyPageState {
    pub(super) fn new() -> Self {
        Self {
            recording_hotkey: None,
            capture_guard: None,
            capture_epoch: 0,
            error: None,
        }
    }

    pub(super) fn stop_recording(&mut self) {
        self.recording_hotkey = None;
        self.capture_guard = None;
        self.capture_epoch = self.capture_epoch.wrapping_add(1);
    }

    pub(super) fn clear_transient(&mut self) {
        self.stop_recording();
        self.error = None;
    }
}

/// Passphrase rotation inputs and status owned by the Account Vault page.
pub(super) struct VaultPageState {
    pub(super) old_pass_input: Entity<InputState>,
    pub(super) new_pass_input: Entity<InputState>,
    pub(super) pass_changing: bool,
    pub(super) pass_submitting: bool,
    pub(super) pass_status: Option<(String, bool)>,
    pub(super) policy_op_gen: u64,
    pub(super) policy_op_in_flight: bool,
    pub(super) policy_op_task: Option<Task<()>>,
}

impl VaultPageState {
    pub(super) fn clear_transient(&mut self) {
        self.pass_changing = false;
        self.pass_status = None;
        self.policy_op_gen = self.policy_op_gen.wrapping_add(1);
        self.policy_op_in_flight = false;
        self.policy_op_task = None;
    }

    pub(super) fn clear_secrets(&self, window: &mut Window, cx: &mut App) {
        clear_input_if_non_empty(&self.old_pass_input, window, cx);
        clear_input_if_non_empty(&self.new_pass_input, window, cx);
    }
}

/// WebDAV and E2EE sync card inputs and in-flight operation state.
pub(super) struct SyncPageState {
    pub(super) endpoint_input: Entity<InputState>,
    pub(super) username_input: Entity<InputState>,
    pub(super) remote_dir_input: Entity<InputState>,
    pub(super) webdav_pass_input: Entity<InputState>,
    pub(super) e2ee_pass_input: Entity<InputState>,
    pub(super) in_progress: bool,
    pub(super) busy_action: Option<SyncBusyAction>,
    pub(super) activity_guard: Option<ModalDialogGuard>,
    pub(super) status: Option<(String, bool)>,
    pub(super) cached_last_status: Option<WebDavSyncStatusRecord>,
}

impl SyncPageState {
    pub(super) fn clear_transient(&mut self) {
        if !self.in_progress {
            self.status = None;
        }
    }

    pub(super) fn clear_secrets(&mut self, window: &mut Window, cx: &mut App) {
        clear_input_if_non_empty(&self.webdav_pass_input, window, cx);
        clear_input_if_non_empty(&self.e2ee_pass_input, window, cx);
    }

    pub(super) fn inputs(&self) -> [&Entity<InputState>; 5] {
        [
            &self.endpoint_input,
            &self.username_input,
            &self.remote_dir_input,
            &self.webdav_pass_input,
            &self.e2ee_pass_input,
        ]
    }
}

/// Disk usage cache, retention feedback, archive passphrase input, and Ditto migration state.
pub(super) struct StoragePageState {
    pub(super) cbx_pass_input: Entity<InputState>,
    pub(super) retention_action_status: Option<(String, bool)>,
    pub(super) status: Option<(String, bool)>,
    pub(super) cached_total_count: u64,
    pub(super) cached_usage: StorageBreakdown,
    pub(super) cached_ditto_path: Option<PathBuf>,
    pub(super) ditto_importing: bool,
    pub(super) ditto_cancel_flag: Option<Arc<AtomicBool>>,
}

impl StoragePageState {
    pub(super) fn clear_transient(&mut self) {
        self.retention_action_status = None;
        self.status = None;
    }

    pub(super) fn clear_secrets(&self, window: &mut Window, cx: &mut App) {
        clear_input_if_non_empty(&self.cbx_pass_input, window, cx);
    }
}

/// Custom hex color inputs and validation error state owned by the Appearance & Theme page.
pub(super) struct AppearancePageState {
    pub(super) surface_hex_input: Entity<InputState>,
    pub(super) accent_hex_input: Entity<InputState>,
    pub(super) custom_color_error: Option<String>,
}

impl AppearancePageState {
    pub(super) fn clear_transient(&mut self) {
        self.custom_color_error = None;
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::rc::Rc;

    use cbx_domain::SettingsTab;
    use gpui_kit::{AppContext, VisualTestContext, px, size};

    use super::*;
    use crate::SettingsView;
    use cbx_host::runtime::AppRuntime;

    #[gpui_kit::test]
    fn counterexample_tab_switch_clears_color_error_and_never_prefills_sync_secrets(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = cbx_ui_core::test_support::acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = cbx_host::test_support::IsolatedTestDir::new("settings_state");
        let root = dir.path();
        let paths = cbx_config::AppPaths::from_root_with_meta(
            root.clone(),
            root.clone(),
            cbx_config::DataDirSource::Portable,
        );
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_paths(paths) else {
            return;
        };
        assert!(
            runtime
                .sync_credentials_store()
                .save(
                    "fixture-remote",
                    "webdav-secret-123",
                    b"e2ee-passphrase-123"
                )
                .is_ok()
        );

        let view_slot: Rc<RefCell<Option<Entity<SettingsView>>>> = Rc::new(RefCell::new(None));
        let view_capture = Rc::clone(&view_slot);
        let rt = runtime.clone();
        let handle = cx.open_window(size(px(860.0), px(640.0)), move |window, cx| {
            let view = cx.new(|cx| {
                SettingsView::new(
                    crate::ports::test_ports_from_host(&cbx_client::Host::new(rt.clone())),
                    Rc::new(|_, _| {}),
                    window,
                    cx,
                )
            });
            *view_capture.borrow_mut() = Some(view.clone());
            cbx_ui_primitives::BorderlessWindowRoot::new(view, window, cx)
        });
        let mut vcx = VisualTestContext::from_window(handle.into(), cx);
        let Some(view) = view_slot.borrow().clone() else {
            return;
        };

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let v = view.read(cx);
            assert!(v.sync.webdav_pass_input.read(cx).value().is_empty());
            assert!(v.sync.e2ee_pass_input.read(cx).value().is_empty());
            let ids: HashSet<_> = v.all_inputs().into_iter().map(Entity::entity_id).collect();
            assert_eq!(ids.len(), 15);
            assert!(ids.contains(&v.privacy.ignore_title_input.entity_id()));
        });

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.appearance.custom_color_error = Some("bad hex".to_owned());
                v.select_tab(SettingsTab::StorageBackup, cx);
                assert!(
                    v.appearance.custom_color_error.is_none(),
                    "switching tabs must clear appearance.custom_color_error"
                );
            });
            let _ = window.draw(cx);
            let v = view.read(cx);
            assert!(v.sync.webdav_pass_input.read(cx).value().is_empty());
            assert!(v.sync.e2ee_pass_input.read(cx).value().is_empty());
        });

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.storage
                    .cbx_pass_input
                    .update(cx, |st, cx| st.set_value("archive-pw", window, cx));
                v.select_tab(SettingsTab::GeneralPaste, cx);
            });
            let _ = window.draw(cx);
            let v = view.read(cx);
            assert!(v.sync.webdav_pass_input.read(cx).value().is_empty());
            assert!(v.sync.e2ee_pass_input.read(cx).value().is_empty());
            assert!(v.storage.cbx_pass_input.read(cx).value().is_empty());
        });

        let _ = std::fs::remove_dir_all(&root);
    }
}
