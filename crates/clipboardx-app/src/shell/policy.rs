//! Capability-driven desktop window shell policy for `clipboardx-app`.
//!
//! Centralizes all OS-dependent window shell decisions (custom shadow margins,
//! borderless resize / sticker drag dispatch, initial focus heuristics,
//! shortcut modifier display labels, screen-capture protection availability,
//! font bold weight compensation, and background worker window suppression)
//! behind pure semantic fields on [`PlatformCapabilities`].
//!
//! This is the **only** source file in `clipboardx-app` (aside from the crate-root
//! `#![cfg_attr(..., windows_subsystem = "windows")]` attribute in `main.rs`)
//! permitted to contain platform-specific process/window policy details.

use std::process::Command;
use std::sync::OnceLock;

use clipboardx_model::PlatformCapabilities;
use clipboardx_platform::{WindowResizeEdge, begin_native_window_resize, capabilities};
use gpui_kit::{ResizeEdge, Window, WindowBackgroundAppearance, WindowDecorations, WindowOptions};

/// Process-lifetime immutable subset of desktop capabilities cached on first access.
fn static_capabilities() -> &'static PlatformCapabilities {
    static CAPS: OnceLock<PlatformCapabilities> = OnceLock::new();
    CAPS.get_or_init(capabilities)
}

/// Returns `true` when the active runtime has a stable OS credential store capable of
/// caching a trusted passwordless vault DEK.
pub fn supports_trusted_vault_keyring() -> bool {
    static_capabilities().supports_trusted_vault_keyring()
}

/// Returns the outer transparent shadow expansion margin in logical pixels
/// (`52.0` on Windows transparent custom-shadow HWNDs; `0.0` on macOS/Linux).
pub fn window_shadow_margin() -> f32 {
    static_capabilities().custom_shadow_margin_logical
}

/// Returns whether the hover preview popup uses a fixed maximum-size canvas with transparent
/// hit-test passthrough outside the card (`true` on Windows; `false` on macOS/Linux).
pub fn uses_fixed_hover_popup_canvas() -> bool {
    uses_fixed_hover_popup_canvas_for(static_capabilities())
}

/// Pure policy helper for [`uses_fixed_hover_popup_canvas`].
pub const fn uses_fixed_hover_popup_canvas_for(caps: &PlatformCapabilities) -> bool {
    caps.uses_fixed_hover_popup_canvas()
}

/// Resolves the logical visual canvas `(width, height)` for a hover preview popup card according
/// to the active platform's [`PlatformCapabilities::hover_popup_strategy`].
pub fn hover_popup_canvas_size(card_w: f32, card_h: f32, fixed_w: f32, fixed_h: f32) -> (f32, f32) {
    hover_popup_canvas_size_for(static_capabilities(), card_w, card_h, fixed_w, fixed_h)
}

/// Pure policy helper for [`hover_popup_canvas_size`].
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

/// Returns whether bold UI headings should use `FontWeight::SEMIBOLD` (600) to compensate
/// for DirectWrite variable-font synthetic bold weight inflation.
pub fn prefer_semibold_for_ui_bold() -> bool {
    static_capabilities().prefer_semibold_for_ui_bold
}

/// Returns whether the OS supports excluding ClipboardX windows from screen capture / screen sharing.
pub fn capture_protection_supported() -> bool {
    static_capabilities().capture_protection_supported
}

/// Returns whether the platform's primary shortcut modifier key is Command (`Cmd`) rather than Control (`Ctrl`).
pub fn primary_modifier_is_command() -> bool {
    static_capabilities().primary_modifier_is_command
}

/// Returns the platform primary shortcut modifier label (`"Cmd"` when `primary_modifier_is_command`,
/// `"Ctrl"` otherwise).
pub fn primary_shortcut_modifier_label() -> &'static str {
    primary_shortcut_modifier_label_for(static_capabilities())
}

/// Pure helper mapping [`PlatformCapabilities`] to its primary shortcut modifier display label.
pub const fn primary_shortcut_modifier_label_for(caps: &PlatformCapabilities) -> &'static str {
    if caps.primary_modifier_is_command {
        "Cmd"
    } else {
        "Ctrl"
    }
}

/// Returns the platform meta/super modifier key token (`"Cmd"` when `primary_modifier_is_command`,
/// `"Win"` otherwise).
pub fn platform_meta_key_label() -> &'static str {
    platform_meta_key_label_for(static_capabilities())
}

/// Pure helper mapping [`PlatformCapabilities`] to its hotkey meta/super key token.
pub const fn platform_meta_key_label_for(caps: &PlatformCapabilities) -> &'static str {
    if caps.primary_modifier_is_command {
        "Cmd"
    } else {
        "Win"
    }
}

/// Returns `true` when the main window handle should be captured immediately after desktop
/// integration setup.
pub fn should_remember_window_on_launch() -> bool {
    should_remember_window_on_launch_for(static_capabilities())
}

/// Pure helper for [`should_remember_window_on_launch`].
pub const fn should_remember_window_on_launch_for(caps: &PlatformCapabilities) -> bool {
    caps.remember_window_on_launch
}

/// Initiates an interactive borderless window resize using the platform-preferred mechanism:
/// OS native resize messages when `native_window_resize` is supported, or GPUI toolkit resize otherwise.
pub fn start_borderless_window_resize(
    native_edge: WindowResizeEdge,
    gpui_edge: ResizeEdge,
    window: &mut Window,
) {
    if static_capabilities().native_window_resize {
        begin_native_window_resize(native_edge);
    } else {
        window.start_window_resize(gpui_edge);
    }
}

/// Initiates interactive dragging for a frameless pin sticker window when driven by GPUI
/// (`toolkit_window_move_for_stickers == true`).
pub fn start_sticker_window_drag(window: &mut Window) {
    if static_capabilities().toolkit_window_move_for_stickers {
        window.start_window_move();
    }
}

/// Evaluates whether the floating panel should be treated as focused immediately after opening.
///
/// On sessions without strict OS foreground tracking where native visual rect introspection is
/// unavailable (e.g. Wayland), we trust the freshly shown panel to avoid immediate false-positive auto-hide.
pub fn is_panel_initially_focused(os_fg: bool, has_visual_rect: bool) -> bool {
    is_panel_initially_focused_for(static_capabilities(), os_fg, has_visual_rect)
}

/// Pure policy helper for [`is_panel_initially_focused`].
pub const fn is_panel_initially_focused_for(
    caps: &PlatformCapabilities,
    os_fg: bool,
    has_visual_rect: bool,
) -> bool {
    os_fg || (!caps.strict_os_foreground_focus && !has_visual_rect)
}

/// Decides whether the shell focus poll tick needs to query GPUI window activation state.
pub fn needs_window_active_poll(
    hover_state_changed: bool,
    capsule_timer_pending: bool,
    os_fg: bool,
) -> bool {
    needs_window_active_poll_for(
        static_capabilities(),
        hover_state_changed,
        capsule_timer_pending,
        os_fg,
    )
}

/// Pure policy helper for [`needs_window_active_poll`].
pub const fn needs_window_active_poll_for(
    caps: &PlatformCapabilities,
    hover_state_changed: bool,
    capsule_timer_pending: bool,
    os_fg: bool,
) -> bool {
    !caps.strict_os_foreground_focus || hover_state_changed || capsule_timer_pending || !os_fg
}

/// Resolves whether the main floating workspace is considered focused across OS and toolkit signals.
///
/// Platforms with `strict_os_foreground_focus == true` rely strictly on OS foreground window state;
/// other sessions combine OS foreground state with GPUI main/hover-preview window activation flags.
pub fn resolve_panel_focus(os_fg: bool, main_active: bool, preview_active: bool) -> bool {
    resolve_panel_focus_for(static_capabilities(), os_fg, main_active, preview_active)
}

/// Pure policy helper for [`resolve_panel_focus`].
pub const fn resolve_panel_focus_for(
    caps: &PlatformCapabilities,
    os_fg: bool,
    main_active: bool,
    preview_active: bool,
) -> bool {
    if caps.strict_os_foreground_focus {
        os_fg
    } else {
        os_fg || main_active || preview_active
    }
}

/// Returns whether the focus arbiter should query GPUI's hover-preview window activation state.
pub fn should_poll_hover_preview_activation() -> bool {
    should_poll_hover_preview_activation_for(static_capabilities())
}

/// Pure policy helper for [`should_poll_hover_preview_activation`].
pub const fn should_poll_hover_preview_activation_for(caps: &PlatformCapabilities) -> bool {
    !caps.strict_os_foreground_focus
}

/// Returns whether the platform relies strictly on OS foreground process state for focus checks
/// (e.g. Windows where GPUI's cached `window.is_window_active()` can stay `true` if a popup was
/// opened behind `ForegroundLock` and never received `WM_ACTIVATE(WA_INACTIVE)`).
pub fn uses_strict_os_foreground_focus() -> bool {
    static_capabilities().strict_os_foreground_focus
}

/// Desktop-entry identity emitted on native Wayland so compositors match `clipboardx.desktop`
/// and user window rules before the main panel maps.
pub const MAIN_PANEL_WAYLAND_APP_ID: &str = "clipboardx";

/// Resolves the `WindowOptions::app_id` for the main ClipboardX panel based on the active GPUI
/// compositor backend, leaving X11 (`WM_CLASS`), Windows, and macOS untouched.
pub fn resolve_main_panel_app_id(compositor_name: &str) -> Option<String> {
    (compositor_name == "Wayland").then(|| MAIN_PANEL_WAYLAND_APP_ID.to_owned())
}

/// Initial `WindowOptions::window_decorations` for borderless transparent GPUI windows.
///
/// On native Wayland, `gpui-pre`'s `Window::new` creates `WaylandWindowState` with
/// `decorations = Client, background = Opaque` (building transparent Wgpu pipelines once),
/// then invokes `request_decorations(options.window_decorations.unwrap_or(Server))` before
/// `set_background_appearance(options.window_background)`. Leaving `window_decorations` as
/// `None` bounces `is_transparent()` through `true -> false -> true`, triggering two redundant
/// full WGSL/Vulkan pipeline and swapchain rebuilds on every window open.
///
/// Requesting `Client` initially keeps `is_transparent()` continuously `true` across both
/// calls; [`restore_borderless_window_decorations`] then restores `Server` inside the
/// `open_window` builder after `background_appearance` is already `Transparent` (zero rebuilds,
/// while keeping `gpui_kit::base::Root` free of `gpui-component`'s 20px Linux CSD border).
pub fn resolve_initial_borderless_decorations(compositor_name: &str) -> Option<WindowDecorations> {
    (compositor_name == "Wayland").then_some(WindowDecorations::Client)
}

/// Returns `true` when `window.request_decorations(WindowDecorations::Server)` should run inside
/// the `open_window` builder after `background_appearance` is already `Transparent`.
pub fn should_restore_server_decorations_after_open(compositor_name: &str) -> bool {
    compositor_name == "Wayland"
}

/// Applies shared borderless transparent chrome options (`titlebar = None`,
/// `WindowBackgroundAppearance::Transparent`, and Wayland initial `WindowDecorations::Client`).
pub fn apply_borderless_window_chrome(
    mut options: WindowOptions,
    compositor_name: &str,
) -> WindowOptions {
    options.titlebar = None;
    options.window_background = WindowBackgroundAppearance::Transparent;
    options.window_decorations = resolve_initial_borderless_decorations(compositor_name);
    options
}

/// Restores `WindowDecorations::Server` on native Wayland once `Window::new` has already applied
/// `WindowBackgroundAppearance::Transparent`, keeping `is_transparent()` true (no pipeline
/// rebuild) while keeping `gpui_kit::base::Root` on the frameless passthrough path.
pub fn restore_borderless_window_decorations(window: &Window, compositor_name: &str) {
    if should_restore_server_decorations_after_open(compositor_name) {
        window.request_decorations(WindowDecorations::Server);
    }
}

/// Configures a short-lived background helper child process (such as `--native-ocr-worker`)
/// so it never flashes a visible console window on Windows.
pub fn configure_background_child_command(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}

#[cfg(test)]
mod tests {
    use clipboardx_model::ClipboardWatchMode;

    use super::*;

    #[test]
    fn shortcut_labels_and_launch_policies_follow_semantic_capabilities() {
        let win = PlatformCapabilities::windows_desktop();
        let mac = PlatformCapabilities::macos_cocoa(true);
        let linux_x11 = PlatformCapabilities::linux_x11();
        let linux_wayland =
            PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::Unavailable);

        assert_eq!(primary_shortcut_modifier_label_for(&mac), "Cmd");
        assert_eq!(primary_shortcut_modifier_label_for(&win), "Ctrl");
        assert_eq!(primary_shortcut_modifier_label_for(&linux_x11), "Ctrl");
        assert_eq!(primary_shortcut_modifier_label_for(&linux_wayland), "Ctrl");

        assert_eq!(platform_meta_key_label_for(&mac), "Cmd");
        assert_eq!(platform_meta_key_label_for(&win), "Win");
        assert_eq!(platform_meta_key_label_for(&linux_x11), "Win");

        assert!(should_remember_window_on_launch_for(&mac));
        assert!(!should_remember_window_on_launch_for(&win));
        assert!(!should_remember_window_on_launch_for(&linux_x11));

        assert!(win.capture_protection_supported);
        assert!(mac.capture_protection_supported);
        assert!(!linux_x11.capture_protection_supported);
        assert!(!linux_wayland.capture_protection_supported);

        assert!(!win.uses_native_tray_menu);
        assert!(!mac.uses_native_tray_menu);
        assert!(linux_x11.uses_native_tray_menu);
        assert!(linux_wayland.uses_native_tray_menu);

        assert!(win.prefer_semibold_for_ui_bold);
        assert!(!mac.prefer_semibold_for_ui_bold);
        assert!(!linux_x11.prefer_semibold_for_ui_bold);

        assert!(uses_fixed_hover_popup_canvas_for(&win));
        assert!(!uses_fixed_hover_popup_canvas_for(&mac));
        assert!(!uses_fixed_hover_popup_canvas_for(&linux_x11));
        assert!(!uses_fixed_hover_popup_canvas_for(&linux_wayland));

        assert_eq!(
            hover_popup_canvas_size_for(&win, 260.0, 146.0, 340.0, 560.0),
            (340.0, 560.0)
        );
        assert_eq!(
            hover_popup_canvas_size_for(&mac, 260.0, 146.0, 340.0, 560.0),
            (260.0, 146.0)
        );
        assert_eq!(
            hover_popup_canvas_size_for(&linux_x11, 260.0, 146.0, 340.0, 560.0),
            (260.0, 146.0)
        );
    }

    #[test]
    fn focus_policies_follow_strict_os_foreground_focus_capability() {
        let strict = PlatformCapabilities::windows_desktop();
        let merged_mac = PlatformCapabilities::macos_cocoa(true);
        let merged_linux = PlatformCapabilities::linux_x11();

        assert!(!is_panel_initially_focused_for(&strict, false, false));
        assert!(is_panel_initially_focused_for(&merged_linux, false, false));
        assert!(!is_panel_initially_focused_for(&merged_linux, false, true));

        assert!(!needs_window_active_poll_for(&strict, false, false, true));
        assert!(needs_window_active_poll_for(&strict, false, false, false));
        assert!(needs_window_active_poll_for(
            &merged_mac,
            false,
            false,
            true
        ));

        assert!(!resolve_panel_focus_for(&strict, false, true, true));
        assert!(resolve_panel_focus_for(&strict, true, false, false));
        assert!(resolve_panel_focus_for(&merged_linux, false, true, false));
        assert!(resolve_panel_focus_for(&merged_mac, false, false, true));

        assert!(!should_poll_hover_preview_activation_for(&strict));
        assert!(should_poll_hover_preview_activation_for(&merged_mac));
        assert!(should_poll_hover_preview_activation_for(&merged_linux));
    }

    #[test]
    fn custom_capability_toggles_drive_policy_independently_of_os_family() {
        let mut synthetic = PlatformCapabilities::linux_x11();
        synthetic.strict_os_foreground_focus = true;
        synthetic.primary_modifier_is_command = true;
        synthetic.remember_window_on_launch = true;

        assert_eq!(primary_shortcut_modifier_label_for(&synthetic), "Cmd");
        assert_eq!(platform_meta_key_label_for(&synthetic), "Cmd");
        assert!(should_remember_window_on_launch_for(&synthetic));
        assert!(!resolve_panel_focus_for(&synthetic, false, true, true));
        assert!(!should_poll_hover_preview_activation_for(&synthetic));
    }

    #[test]
    fn shadow_margin_and_runtime_policy_match_capabilities_contract() {
        let caps = capabilities();
        assert_eq!(window_shadow_margin(), caps.custom_shadow_margin_logical);
        assert_eq!(
            capture_protection_supported(),
            caps.capture_protection_supported
        );
        assert_eq!(
            primary_modifier_is_command(),
            caps.primary_modifier_is_command
        );
    }

    #[test]
    fn main_panel_app_id_only_targets_native_wayland_compositor() {
        assert_eq!(
            resolve_main_panel_app_id("Wayland"),
            Some("clipboardx".to_owned())
        );
        assert_eq!(resolve_main_panel_app_id("X11"), None);
        assert_eq!(resolve_main_panel_app_id("headless"), None);
        assert_eq!(resolve_main_panel_app_id(""), None);
    }

    #[test]
    fn borderless_chrome_avoids_wayland_opaque_bounce_without_affecting_other_backends() {
        assert_eq!(
            resolve_initial_borderless_decorations("Wayland"),
            Some(WindowDecorations::Client)
        );
        assert!(should_restore_server_decorations_after_open("Wayland"));

        for other in ["X11", "headless", ""] {
            assert_eq!(resolve_initial_borderless_decorations(other), None);
            assert!(!should_restore_server_decorations_after_open(other));
        }

        let wayland_opts = apply_borderless_window_chrome(
            WindowOptions {
                kind: gpui_kit::WindowKind::PopUp,
                ..Default::default()
            },
            "Wayland",
        );
        assert_eq!(
            wayland_opts.window_decorations,
            Some(WindowDecorations::Client)
        );
        assert_eq!(
            wayland_opts.window_background,
            WindowBackgroundAppearance::Transparent
        );
        assert!(wayland_opts.titlebar.is_none());
        assert_eq!(wayland_opts.kind, gpui_kit::WindowKind::PopUp);

        let x11_opts = apply_borderless_window_chrome(WindowOptions::default(), "X11");
        assert_eq!(x11_opts.window_decorations, None);
        assert_eq!(
            x11_opts.window_background,
            WindowBackgroundAppearance::Transparent
        );
        assert!(x11_opts.titlebar.is_none());
    }
}
