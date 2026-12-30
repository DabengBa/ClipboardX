//! Shared cross-view request and hover-preview target contracts decoupling
//! `history`, `vault`, `settings`, and `shell`.

use cbx_domain::{ClipItemId, VaultEntryId};

/// Target item kind for the slim-mode external hover preview popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoverPreviewTarget {
    Clip(ClipItemId),
    Vault(VaultEntryId),
}

/// Request payload emitted when hovering or keyboard-navigating rows in slim mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HoverPreviewRequest {
    pub row_index: usize,
    pub target: HoverPreviewTarget,
    /// Logical vertical center of the row inside the main panel's visual shell.
    pub row_visual_center_y: f32,
    /// Whether triggered by keyboard navigation (`Up` / `Down`) for zero-debounce display.
    pub immediate: bool,
}

/// Window action requested by the history panel view to the shell controller.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PanelRequest {
    HideWindow,
    AfterPaste,
    OpenSettings,
    OpenSettingsAbout,
    OpenSettingsReleaseNotes,
    ToggleCompact,
    ToggleWindowPin,
    PinToScreen(ClipItemId),
    HoverPreview(Option<HoverPreviewRequest>),
    AdvancePasteQueue,
    OpenExternalContextMenu {
        request_id: u64,
        row_index: usize,
        row_top_logical_y: f32,
    },
    CloseExternalContextMenu,
    StartScreenColorPick,
    /// An IME composition opened (`true`) or ended (`false`) in one of the panel's text inputs.
    ImeComposition(bool),
}
