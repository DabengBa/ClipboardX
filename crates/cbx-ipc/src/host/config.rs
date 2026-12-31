//! Configuration reads, edits and window-geometry persistence.
use std::sync::Arc;

use cbx_domain::{AppConfig, AppPasteRule};

/// Narrow read-and-zoom configuration surface exposed to preview consumers without permitting
/// global preference mutations or startup-registration changes.
pub trait PreviewConfigPort {
    /// Current configuration (lock-free).
    fn snapshot_config(&self) -> Arc<AppConfig>;
    /// Remembers the hover-preview zoom level for images or text.
    fn persist_hover_zoom_steps(&self, is_image: bool, steps: i32);
}

/// Configuration snapshot and mutations. Edits are applied, persisted and broadcast by the host.
pub trait ConfigPort: PreviewConfigPort {
    /// Applies `mutator` and returns the stored result; callers use the generic
    /// `update_config` helper on `dyn ConfigPort`.
    fn update_config_with(&self, mutator: &mut dyn FnMut(&mut AppConfig)) -> AppConfig;
    /// Edits the per-application paste rules in place.
    fn mutate_app_paste_rules_with(&self, mutator: &mut dyn FnMut(&mut Vec<AppPasteRule>));
    /// Writes debounced configuration changes now.
    fn flush_pending_config(&self);
    /// Switches between the compact and full panel layouts.
    fn set_compact_mode(&self, compact: bool);
    /// Remembers the panel width for the slim or wide layout.
    fn persist_window_width(&self, is_slim: bool, width: Option<f32>);
    /// Remembers the panel height.
    fn persist_window_height(&self, height: Option<f32>);
    /// Remembers the panel origin.
    fn persist_window_placement(
        &self,
        origin: (i32, i32),
        capsule: Option<cbx_domain::SavedCapsule>,
    );
    /// Registers or removes the login item.
    fn set_launch_at_startup(&self, enabled: bool) -> Result<(), String>;
}

impl dyn ConfigPort + '_ {
    /// Applies `mutator` once and returns the stored configuration.
    pub fn update_config(&self, mutator: impl FnOnce(&mut AppConfig)) -> AppConfig {
        let mut mutator = Some(mutator);
        self.update_config_with(&mut |cfg| {
            if let Some(apply) = mutator.take() {
                apply(cfg);
            }
        })
    }

    /// Applies `mutator` once to the per-application paste rules.
    pub fn mutate_app_paste_rules(&self, mutator: impl FnOnce(&mut Vec<AppPasteRule>)) {
        let mut mutator = Some(mutator);
        self.mutate_app_paste_rules_with(&mut |rules| {
            if let Some(apply) = mutator.take() {
                apply(rules);
            }
        });
    }
}
