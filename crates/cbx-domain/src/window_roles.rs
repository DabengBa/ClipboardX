//! Portable window roles and their shell presentation policies.

use crate::PlatformCapabilities;

/// Outer logical margin for the loupe and sticker cards.
pub const OVERLAY_CARD_SHADOW_MARGIN: f32 = 10.0;

/// Overlay layer requested when creating a shell window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowLayer {
    Popup,
    ManagedFloating,
}

/// Decoration ownership required to keep shell windows borderless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowDecoration {
    Borderless,
    ClientDrawn,
}

/// Creation policy for a shell window. Sizes and shadow margins are in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowSpec {
    pub layer: WindowLayer,
    pub decoration: WindowDecoration,
    pub activate: bool,
    pub movable: bool,
    pub resizable: bool,
    pub shadow_margin: f32,
}

impl WindowSpec {
    /// Converts a logical length to device pixels using the target display's scale.
    ///
    /// Callers apply the user's UI size preference when measuring content.
    pub fn physical_length(logical_length: f32, display_scale: f32) -> i32 {
        (logical_length * display_scale).round() as i32
    }
}

/// Reverse-DNS desktop-entry identity emitted on native Wayland so compositors match
/// `dev.clipboardx.ClipboardX.desktop` and XDG Desktop Portal `app_id` uniformly.
pub const WAYLAND_DESKTOP_APP_ID: &str = "dev.clipboardx.ClipboardX";

/// Explicit native and GPUI window identity roles owned by ClipboardX across all platforms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowRole {
    Main,
    HoverPreview,
    TrayMenu,
    ContextPopup,
    ColorLoupe,
    PinSticker,
    FreezeCurtain,
}

impl WindowRole {
    /// Resolves toolkit creation and presentation policy for this role.
    pub fn spec(
        self,
        caps: &PlatformCapabilities,
        client_decorations: bool,
        active_input: bool,
    ) -> WindowSpec {
        let layer = if self == Self::Main && caps.uses_floating_main_panel_window() {
            WindowLayer::ManagedFloating
        } else {
            WindowLayer::Popup
        };
        let decoration = if client_decorations {
            WindowDecoration::ClientDrawn
        } else {
            WindowDecoration::Borderless
        };
        let activate = match self {
            Self::Main => active_input || !caps.supports_non_activating_panel_summon(),
            Self::ContextPopup => active_input,
            Self::TrayMenu | Self::ColorLoupe | Self::PinSticker => true,
            Self::HoverPreview | Self::FreezeCurtain => false,
        };
        WindowSpec {
            layer,
            decoration,
            activate,
            movable: matches!(self, Self::Main | Self::PinSticker),
            resizable: self == Self::Main,
            shadow_margin: self.shadow_margin(caps),
        }
    }

    /// Returns the logical margin reserved around the visible content of this window.
    pub const fn shadow_margin(self, caps: &PlatformCapabilities) -> f32 {
        match self {
            Self::Main | Self::ContextPopup | Self::TrayMenu => caps.custom_shadow_margin_logical,
            Self::HoverPreview if caps.uses_custom_hover_popup_shadow() => {
                caps.custom_shadow_margin_logical
            }
            Self::ColorLoupe | Self::PinSticker => OVERLAY_CARD_SHADOW_MARGIN,
            Self::HoverPreview | Self::FreezeCurtain => 0.0,
        }
    }

    /// Returns `true` when this role occupies the mutually exclusive transient popup chrome slot
    /// (custom tray menu, external row context menu, or screen color-loupe magnifier).
    pub const fn is_transient_popup(self) -> bool {
        matches!(self, Self::TrayMenu | Self::ContextPopup | Self::ColorLoupe)
    }
}
