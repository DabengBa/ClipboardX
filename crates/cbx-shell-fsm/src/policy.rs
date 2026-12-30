//! Pure capability-driven desktop window shell policies, focus arbitration helpers,
//! and progressive standby memory reclamation schedules.

use std::time::Duration;

use cbx_domain::PlatformCapabilities;

/// Quiet standby duration (seconds) before light cache reclamation runs.
pub const IDLE_LIGHT_RECLAIM_SECS: u64 = 10;

/// Quiet standby duration (seconds) before deep GPU/window/SQLite reclamation runs.
pub const IDLE_DEEP_RECLAIM_SECS: u64 = 60;

/// Reverse-DNS desktop-entry identity emitted on native Wayland so compositors match
/// `dev.clipboardx.ClipboardX.desktop` and XDG Desktop Portal `app_id` uniformly.
pub use cbx_domain::WAYLAND_DESKTOP_APP_ID as MAIN_PANEL_WAYLAND_APP_ID;

/// Returns whether the hover preview popup uses a fixed maximum-size canvas with transparent
/// hit-test passthrough outside the card.
pub const fn uses_fixed_hover_popup_canvas_for(caps: &PlatformCapabilities) -> bool {
    caps.uses_fixed_hover_popup_canvas()
}

/// Returns whether the hover preview popup renders GPUI custom shadows inside a transparent outer
/// margin instead of enabling native compositor window shadows.
pub const fn uses_custom_hover_popup_shadow_for(caps: &PlatformCapabilities) -> bool {
    caps.uses_custom_hover_popup_shadow()
}

/// Resolves the logical transparent outer shadow margin reserved around the hover preview card.
pub const fn hover_popup_shadow_margin_for(caps: &PlatformCapabilities) -> f32 {
    if caps.uses_custom_hover_popup_shadow() {
        caps.custom_shadow_margin_logical
    } else {
        0.0
    }
}

/// Resolves the logical visual canvas `(width, height)` for a hover preview popup card according
/// to [`PlatformCapabilities::hover_popup_strategy`].
pub fn hover_popup_canvas_size_for(
    caps: &PlatformCapabilities,
    card_w: f32,
    card_h: f32,
    fixed_w: f32,
    fixed_h: f32,
) -> (f32, f32) {
    if caps.uses_fixed_hover_popup_canvas() {
        (fixed_w.max(card_w), fixed_h.max(card_h))
    } else {
        (card_w.max(24.0), card_h.max(24.0))
    }
}

/// Maps [`PlatformCapabilities`] to its primary shortcut modifier display label (`"Cmd"` or `"Ctrl"`).
pub const fn primary_shortcut_modifier_label_for(caps: &PlatformCapabilities) -> &'static str {
    if caps.primary_modifier_is_command {
        "Cmd"
    } else {
        "Ctrl"
    }
}

/// Maps [`PlatformCapabilities`] to its hotkey meta/super key token (`"Cmd"` or `"Win"`).
pub const fn platform_meta_key_label_for(caps: &PlatformCapabilities) -> &'static str {
    if caps.primary_modifier_is_command {
        "Cmd"
    } else {
        "Win"
    }
}

/// Returns `true` when the main window handle should be captured immediately after desktop setup.
pub const fn should_remember_window_on_launch_for(caps: &PlatformCapabilities) -> bool {
    caps.remember_window_on_launch
}

/// Only a confirmed foreground or a native non-activating presentation starts focused.
/// A missing window rectangle says nothing about asynchronous compositor activation.
pub fn panel_focus_on_open(
    caps: &PlatformCapabilities,
    mode: PanelFocusMode,
    passive_key_hook: bool,
    is_foreground: impl FnOnce() -> bool,
) -> bool {
    !passive_key_hook
        && ((mode == PanelFocusMode::PassiveOverlay && caps.supports_non_activating_panel_summon())
            || is_foreground())
}

/// Resolves the `app_id` for the main ClipboardX panel based on the active compositor name,
/// targeting native Wayland while leaving X11 (`WM_CLASS`), Windows, and macOS untouched.
pub fn resolve_main_panel_app_id(compositor_name: &str) -> Option<String> {
    (compositor_name == "Wayland").then(|| MAIN_PANEL_WAYLAND_APP_ID.to_owned())
}

/// Returns `true` when borderless transparent GPUI windows must request `WindowDecorations::Client`
/// throughout their lifetime on native Wayland.
///
/// Keeping `WindowDecorations::Client` permanently on Wayland guarantees two invariants:
/// 1. `is_transparent()` stays continuously `true` during `Window::new`, preventing redundant
///    Wgpu/Vulkan pipeline rebuilds.
/// 2. Compositors implementing `xdg-decoration-unstable-v1` (such as KDE KWin, Hyprland, and Sway)
///    never draw server-side titlebars or frames around ClipboardX's frameless surfaces.
pub fn uses_wayland_client_decorations(compositor_name: &str) -> bool {
    compositor_name == "Wayland"
}

/// Returns `true` when a blind-drag fallback (`BlindDragMoveDecision::StartNativeDrag`) must drive
/// GPUI's `Window::start_window_move()` instead of `WindowFrameBackend::begin_native_window_drag()`.
///
/// Native Wayland requires GPUI's `xdg_toplevel.move` with the compositor's `MousePress` serial,
/// whereas Windows, macOS, and X11 handle dragging through `begin_native_window_drag()`. Calling
/// `Window::start_window_move()` during a `MouseMoveEvent` (`LeftMouseDragged`) on macOS feeds a
/// non-`LeftMouseDown` event into `-[NSWindow performWindowDragWithEvent:]` (raising an AppKit
/// exception), and on X11 duplicates `_NET_WM_MOVERESIZE`.
pub const fn should_use_toolkit_window_move_for_blind_drag(caps: &PlatformCapabilities) -> bool {
    caps.uses_toolkit_window_move_for_blind_drag()
}

/// Combines main-window cursor coverage with companion hover-preview and external context-menu
/// popup hit-test flags so moving onto a companion popup never registers as leaving the panel.
pub const fn merge_panel_cursor_coverage(
    over_main: Option<bool>,
    over_preview: bool,
    over_context: bool,
) -> Option<bool> {
    match over_main {
        Some(main) => Some(main || over_preview || over_context),
        None if over_preview || over_context => Some(true),
        None => None,
    }
}

/// Returns `true` only when keyboard focus should be handed back from an active hover-preview
/// popup to the main panel while no external context menu is open or opening.
pub const fn should_restore_main_focus_from_hover_preview(
    in_capsule: bool,
    os_fg: bool,
    hover_preview_visible: bool,
    over_preview: bool,
    context_popup_active: bool,
    any_mouse_down: bool,
    cursor_over_main: Option<bool>,
) -> bool {
    !in_capsule
        && os_fg
        && hover_preview_visible
        && !over_preview
        && !context_popup_active
        && !any_mouse_down
        && matches!(cursor_over_main, Some(true))
}

/// Three-state keyboard authority and OS focus ownership mode for the floating ClipboardX panel.
///
/// Enforces the **Keyboard Ownership Completeness Axiom**: whenever `FullPanel` is visibly open,
/// keyboard ownership must belong to exactly one explicit authority—never leaving an unpinned
/// visible panel with its passive hook disarmed while OS foreground focus still lives in an
/// external application:
/// - [`PanelFocusMode::PassiveOverlay`]: Default state for every history summon (`Win+V`,
///   `Alt+/`, `Cmd+Shift+V`, mouse hold, capsule hover/click). ClipboardX never steals OS
///   foreground activation while routing panel navigation keys deterministically.
/// - [`PanelFocusMode::ActiveInput`]: Promoted when the user opens Settings, clicks the search bar
///   or an inline editor, presses `Ctrl/Cmd+F` / `F2` / `Ctrl/Cmd+E`, or types a search character,
///   requesting genuine OS foreground focus (`bring_main_window_to_front`) and native IME input.
/// - [`PanelFocusMode::PinnedBystander`]: Entered **exclusively** when the user has explicitly
///   pinned the panel (`window_pinned == true`) and subsequently clicks into or switches to an
///   external application window—keeping the pinned reference panel visibly afloat while yielding
///   unrestricted typing back to the external app until the user clicks the panel or re-summons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanelFocusMode {
    PassiveOverlay,
    ActiveInput,
    PinnedBystander,
}

/// Resolves the initial [`PanelFocusMode`] when summoning or expanding the main window.
pub const fn initial_panel_focus_mode(opening_settings: bool) -> PanelFocusMode {
    if opening_settings {
        PanelFocusMode::ActiveInput
    } else {
        PanelFocusMode::PassiveOverlay
    }
}

/// Grace period (milliseconds) after opening a passive overlay before outside clicks dismiss it.
pub const PASSIVE_OVERLAY_OUTSIDE_CLICK_GRACE_MS: u64 = 160;

/// Grace period (milliseconds) after opening a passive overlay before external foreground target
/// switching (`Alt+Tab` to a different external window) dismisses it.
pub const PASSIVE_OVERLAY_ANCHOR_SWITCH_GRACE_MS: u64 = 260;

/// Decides whether the visible main window should remain in the OS floating-topmost layer
/// (`NSFloatingWindowLevel` / `HWND_TOPMOST`).
///
/// - Yields topmost status (`false`) while a native OS modal confirm/file dialog is active so the
///   modal dialog is never occluded behind the panel.
/// - While viewing Settings (`on_settings == true`), uses normal window level unless the user
///   explicitly pinned the window, allowing external reference apps (such as browsers) to rise
///   above Settings freely.
/// - While viewing the transient History / Vault quick-paste panel or docked mini-capsule
///   (`on_settings == false`), stays topmost (`true`) regardless of whether blur behavior is
///   `DockRightCapsule` or `AutoHide`, preventing overlapping foreground or pinned external
///   windows from occluding hotkey-summoned panels.
pub const fn resolve_visible_panel_topmost(
    on_settings: bool,
    has_modal_dialog: bool,
    window_pinned: bool,
) -> bool {
    if has_modal_dialog {
        return false;
    }
    if on_settings {
        return window_pinned;
    }
    true
}

/// Grace period (milliseconds) suppressing transient blur-dismissal ticks while asynchronous OS
/// foreground activation settles after promoting from [`PanelFocusMode::PassiveOverlay`] to
/// [`PanelFocusMode::ActiveInput`].
pub const ACTIVE_INPUT_PROMOTION_BLUR_SUPPRESS_MS: u64 = 260;

/// Trigger source requesting keyboard focus transfer inside the history panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchFocusTrigger {
    /// User explicitly left-clicked inside the search input bar.
    ExplicitPointerClick,
    /// User explicitly pressed `Ctrl+F` (or `Cmd+F` on macOS).
    ExplicitShortcut,
    /// A printable character routed through the summon-key repeat guard.
    TypedCharacter,
    /// Panel initialized, summoned via global hotkey, expanded from capsule, or returned from Settings.
    PanelSummonOrRestore,
    /// Global summon hotkey was physically released.
    HotkeyPhysicalRelease,
    /// An inline dialog, modal overlay, or editor surface was closed.
    SubmodalDismissed,
}

/// Decides whether the search text input is allowed to claim keyboard focus for `trigger`.
///
/// A late summon-key release may block repeated characters but never a deliberate
/// search command. Automatic visibility changes always keep focus on the panel root.
pub const fn should_focus_search_input(trigger: SearchFocusTrigger, allow_typing: bool) -> bool {
    match trigger {
        SearchFocusTrigger::ExplicitPointerClick | SearchFocusTrigger::ExplicitShortcut => true,
        SearchFocusTrigger::TypedCharacter => allow_typing,
        SearchFocusTrigger::PanelSummonOrRestore
        | SearchFocusTrigger::HotkeyPhysicalRelease
        | SearchFocusTrigger::SubmodalDismissed => false,
    }
}

/// Inputs deciding whether a capsule hover-expanded panel has been explicitly locked open by the
/// user or remains eligible for pointer-leave auto-collapse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoverExpandLockState {
    pub hover_expanded: bool,
    pub search_focused: bool,
    pub editing_inline: bool,
    pub on_settings: bool,
    pub window_pinned: bool,
}

/// Returns `true` when a hover-expanded panel should exit temporary hover-expand mode and promote
/// into a user-locked focused panel.
///
/// Passive OS foreground notifications (for example after dismissing an owned popup window) must
/// never clear `hover_expanded`; promotion occurs strictly when the user focuses the search input,
/// opens an inline form or modal, navigates to Settings, or pins the window.
pub const fn should_promote_hover_expanded_to_focused(state: HoverExpandLockState) -> bool {
    state.hover_expanded
        && (state.search_focused
            || state.editing_inline
            || state.on_settings
            || state.window_pinned)
}

/// Progressive memory reclamation tiers while resting quietly in capsule or tray standby.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum IdleReclaimTier {
    /// Active panel or quiet standby for less than [`IDLE_LIGHT_RECLAIM_SECS`].
    #[default]
    Active,
    /// Quiet for at least [`IDLE_LIGHT_RECLAIM_SECS`]: lazy settings view, parsed preview cache,
    /// and editor buffers cleared.
    LightReclaimed,
    /// Quiet for at least [`IDLE_DEEP_RECLAIM_SECS`]: hidden hover preview window destroyed,
    /// GPU thumbnail textures dropped, SQLite caches shrunk, and freed allocator pages returned.
    DeepReclaimed,
}

/// Evaluates whether a quiet standby duration crosses into the next memory reclamation tier.
pub fn next_idle_reclaim_tier(
    current: IdleReclaimTier,
    idle_elapsed: Duration,
) -> Option<IdleReclaimTier> {
    match current {
        IdleReclaimTier::Active if idle_elapsed >= Duration::from_secs(IDLE_LIGHT_RECLAIM_SECS) => {
            Some(IdleReclaimTier::LightReclaimed)
        }
        IdleReclaimTier::LightReclaimed
            if idle_elapsed >= Duration::from_secs(IDLE_DEEP_RECLAIM_SECS) =>
        {
            Some(IdleReclaimTier::DeepReclaimed)
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
