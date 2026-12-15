//! Zero-`target_os` desktop capability facade bridging [`cbx_platform::PlatformBundle`],
//! [`cbx_shell_fsm::policy`], and GPUI window shell interactions.

use std::process::Command;
use std::sync::{Arc, OnceLock};

use cbx_model::{
    AppConfig, AppWindowRole, PlatformCapabilities, WindowBlurBehavior, WindowResizeEdge,
    wayland_window_app_id,
};
pub use cbx_platform::PlatformBundle;
use cbx_shell_fsm::{
    hover_popup_canvas_size_for, hover_popup_shadow_margin_for, is_panel_initially_focused_for,
    needs_window_active_poll_for, platform_meta_key_label_for, primary_shortcut_modifier_label_for,
    resolve_main_panel_app_id, resolve_panel_focus_for, should_poll_hover_preview_activation_for,
    should_remember_window_on_launch_for, should_restore_server_decorations_after_open,
    should_use_toolkit_window_move_for_blind_drag, uses_custom_hover_popup_shadow_for,
    uses_fixed_hover_popup_canvas_for, uses_wayland_initial_client_decorations,
};
use cbx_ui_primitives::ui_weight_bold_for;
use gpui_kit::{
    FontWeight, ResizeEdge, Window, WindowBackgroundAppearance, WindowDecorations, WindowKind,
    WindowOptions,
};

/// Returns a process-lifetime shared [`PlatformBundle`] for read-only OS queries and window actions.
pub fn global_platform_bundle() -> &'static Arc<PlatformBundle> {
    static BUNDLE: OnceLock<Arc<PlatformBundle>> = OnceLock::new();
    BUNDLE.get_or_init(|| Arc::new(PlatformBundle::detect()))
}

/// Process-lifetime immutable subset of desktop capabilities cached on first access.
pub fn static_capabilities() -> &'static PlatformCapabilities {
    static CAPS: OnceLock<PlatformCapabilities> = OnceLock::new();
    CAPS.get_or_init(|| global_platform_bundle().capabilities())
}

/// Queries live desktop capabilities (including dynamic accessibility trust status).
pub fn live_capabilities() -> PlatformCapabilities {
    global_platform_bundle().capabilities()
}

/// Returns `true` when the active desktop session supports client-driven screen-edge capsule docking.
pub fn supports_edge_capsule_docking() -> bool {
    static_capabilities().edge_capsule_docking
}

/// Resolves the runtime focus-loss behavior, degrading `DockRightCapsule` to `AutoHide` on
/// Wayland sessions that cannot dock floating capsules to screen edges.
pub fn effective_blur_behavior(cfg: &AppConfig) -> WindowBlurBehavior {
    cfg.effective_blur_behavior(static_capabilities())
}

/// Returns `true` when the active runtime has a stable OS credential store capable of
/// caching a trusted passwordless vault DEK.
pub fn supports_trusted_vault_keyring() -> bool {
    static_capabilities().supports_trusted_vault_keyring()
}

/// Returns the outer transparent shadow expansion margin in logical pixels around custom-shadow
/// main/menu windows (`14.0` on Windows and macOS; `0.0` on Linux).
pub fn window_shadow_margin() -> f32 {
    static_capabilities().custom_shadow_margin_logical
}

/// Returns the outer transparent shadow margin for the hover preview popup window (`14.0` on
/// custom-shadow platforms such as Windows and macOS; `0.0` on `FitToCardNativeShadow` platforms).
pub fn hover_popup_shadow_margin() -> f32 {
    hover_popup_shadow_margin_for(static_capabilities())
}

/// Returns whether the hover preview popup uses a fixed maximum-size canvas with transparent
/// hit-test passthrough outside the card.
pub fn uses_fixed_hover_popup_canvas() -> bool {
    uses_fixed_hover_popup_canvas_for(static_capabilities())
}

/// Returns whether the hover preview popup renders GPUI custom shadows inside its outer margin.
pub fn uses_custom_hover_popup_shadow() -> bool {
    uses_custom_hover_popup_shadow_for(static_capabilities())
}

/// Resolves the logical visual canvas `(width, height)` for a hover preview popup card according
/// to the active platform's `hover_popup_strategy`.
pub fn hover_popup_canvas_size(card_w: f32, card_h: f32, fixed_w: f32, fixed_h: f32) -> (f32, f32) {
    hover_popup_canvas_size_for(static_capabilities(), card_w, card_h, fixed_w, fixed_h)
}

/// Returns whether bold UI headings should use `FontWeight::SEMIBOLD` (600) to compensate
/// for DirectWrite variable-font synthetic bold weight inflation.
pub fn prefer_semibold_for_ui_bold() -> bool {
    static_capabilities().prefer_semibold_for_ui_bold
}

/// Returns the heading font weight appropriate for the active OS rasterizer.
pub fn ui_weight_bold() -> FontWeight {
    ui_weight_bold_for(prefer_semibold_for_ui_bold())
}

/// Returns whether the OS supports excluding ClipboardX windows from screen capture.
pub fn capture_protection_supported() -> bool {
    static_capabilities().capture_protection_supported
}

/// Returns whether the platform's primary shortcut modifier key is Command (`Cmd`).
pub fn primary_modifier_is_command() -> bool {
    static_capabilities().primary_modifier_is_command
}

/// Returns the platform primary shortcut modifier label (`"Cmd"` or `"Ctrl"`).
pub fn primary_shortcut_modifier_label() -> &'static str {
    primary_shortcut_modifier_label_for(static_capabilities())
}

/// Returns the platform meta/super modifier key token (`"Cmd"` or `"Win"`).
pub fn platform_meta_key_label() -> &'static str {
    platform_meta_key_label_for(static_capabilities())
}

/// Resolves the GPUI [`WindowKind`] for the main floating panel.
///
/// Linux X11 uses WM-managed [`WindowKind::Floating`] (paired with Motif borderless hints and
/// EWMH utility/skip-taskbar states) so window managers natively track `_NET_ACTIVE_WINDOW`,
/// drive 8-edge `_NET_WM_MOVERESIZE`, and keep IME and fullscreen stacking intact. Windows,
/// macOS, and Wayland keep [`WindowKind::PopUp`].
pub fn main_panel_window_kind_for(caps: &PlatformCapabilities) -> WindowKind {
    if caps.uses_floating_main_panel_window() {
        WindowKind::Floating
    } else {
        WindowKind::PopUp
    }
}

/// Returns the GPUI [`WindowKind`] for the active platform's main floating panel.
pub fn main_panel_window_kind() -> WindowKind {
    main_panel_window_kind_for(static_capabilities())
}

/// Returns `true` when the main window handle should be captured immediately after setup.
pub fn should_remember_window_on_launch() -> bool {
    should_remember_window_on_launch_for(static_capabilities())
}

/// Initiates an interactive borderless window resize using the platform-preferred mechanism.
pub fn start_borderless_window_resize(
    native_edge: WindowResizeEdge,
    gpui_edge: ResizeEdge,
    window: &mut Window,
) {
    if static_capabilities().native_window_resize {
        global_platform_bundle()
            .window_frame
            .begin_native_window_resize(native_edge);
    } else {
        window.start_window_resize(gpui_edge);
    }
}

/// Initiates interactive dragging for a frameless pin sticker window when driven by GPUI.
pub fn start_sticker_window_drag(window: &mut Window) {
    if static_capabilities().toolkit_window_move_for_stickers {
        window.start_window_move();
    }
}

/// Returns `true` when blind-drag native fallback should invoke GPUI's `Window::start_window_move()`
/// (native Wayland) rather than `WindowFrameBackend::begin_native_window_drag()` (Win/macOS/X11).
pub fn uses_toolkit_window_move_for_blind_drag() -> bool {
    should_use_toolkit_window_move_for_blind_drag(static_capabilities())
}

/// Evaluates whether the floating panel should be treated as focused immediately after opening.
pub fn is_panel_initially_focused(os_fg: bool, has_visual_rect: bool) -> bool {
    is_panel_initially_focused_for(static_capabilities(), os_fg, has_visual_rect)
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

/// Resolves whether the main floating workspace is considered focused across OS and toolkit signals.
pub fn resolve_panel_focus(os_fg: bool, main_active: bool, preview_active: bool) -> bool {
    resolve_panel_focus_for(static_capabilities(), os_fg, main_active, preview_active)
}

/// Returns whether the focus arbiter should query GPUI's hover-preview window activation state.
pub fn should_poll_hover_preview_activation() -> bool {
    should_poll_hover_preview_activation_for(static_capabilities())
}

/// Returns whether the platform relies strictly on OS foreground process state for focus checks.
pub fn uses_strict_os_foreground_focus() -> bool {
    static_capabilities().strict_os_foreground_focus
}

/// Resolves the `WindowOptions::app_id` for a specific [`AppWindowRole`] on native Wayland,
/// returning `None` on X11, Windows, and macOS so `WM_CLASS` / native classes stay untouched.
pub fn resolve_window_role_app_id(compositor_name: &str, role: AppWindowRole) -> Option<String> {
    if role == AppWindowRole::MainPanel {
        resolve_main_panel_app_id(compositor_name)
    } else {
        wayland_window_app_id(compositor_name, role)
    }
}

/// Resolves initial `WindowOptions::window_decorations` for borderless transparent GPUI windows.
///
/// On native Wayland, `gpui-pre`'s `Window::new` initializes `WaylandWindowState` with
/// `decorations = Client, background = Opaque` (building transparent Wgpu pipelines once) and then
/// calls `request_decorations(options.window_decorations.unwrap_or(Server))` before
/// `set_background_appearance(options.window_background)`. Requesting `Client` initially on
/// Wayland keeps `is_transparent()` continuously `true` (avoiding two redundant Vulkan pipeline
/// rebuilds), while leaving `None` on X11, Windows, and macOS avoids activating `gpui-component`'s
/// 20px Linux CSD `WindowBorder` inset.
pub fn resolve_initial_borderless_decorations(compositor_name: &str) -> Option<WindowDecorations> {
    uses_wayland_initial_client_decorations(compositor_name).then_some(WindowDecorations::Client)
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
/// `WindowBackgroundAppearance::Transparent`, keeping `is_transparent()` true (zero pipeline
/// rebuilds) while keeping `gpui_kit::base::Root` on the frameless zero-inset passthrough path.
pub fn restore_borderless_window_decorations(window: &Window, compositor_name: &str) {
    if should_restore_server_decorations_after_open(compositor_name) {
        window.request_decorations(WindowDecorations::Server);
    }
}

/// Configures a short-lived background helper child process via [`SystemBackend`] without `target_os`.
pub fn configure_background_child_command(cmd: &mut Command) {
    global_platform_bundle()
        .system
        .configure_background_child_command(cmd);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_margin_and_runtime_policy_match_capabilities_contract() {
        let caps = live_capabilities();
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
    fn window_role_app_ids_target_wayland_compositor_distinctly() {
        assert_eq!(
            resolve_window_role_app_id("Wayland", AppWindowRole::MainPanel),
            Some(cbx_model::WAYLAND_DESKTOP_APP_ID.to_owned())
        );
        assert_eq!(
            resolve_window_role_app_id("Wayland", AppWindowRole::PinSticker),
            Some(cbx_model::WAYLAND_DESKTOP_APP_ID.to_owned())
        );
        assert_eq!(
            resolve_window_role_app_id("X11", AppWindowRole::MainPanel),
            None
        );
    }

    #[test]
    fn borderless_chrome_avoids_wayland_opaque_bounce_without_affecting_other_backends() {
        assert_eq!(
            resolve_initial_borderless_decorations("Wayland"),
            Some(WindowDecorations::Client)
        );
        for other in ["X11", "headless", ""] {
            assert_eq!(resolve_initial_borderless_decorations(other), None);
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
            main_panel_window_kind_for(&PlatformCapabilities::linux_x11()),
            WindowKind::Floating
        );
        assert_eq!(
            main_panel_window_kind_for(&PlatformCapabilities::windows_desktop()),
            WindowKind::PopUp
        );
        assert_eq!(
            main_panel_window_kind_for(&PlatformCapabilities::macos_cocoa(false)),
            WindowKind::PopUp
        );
        assert_eq!(
            main_panel_window_kind_for(&PlatformCapabilities::linux_wayland(
                false,
                cbx_model::ClipboardWatchMode::EventDriven,
            )),
            WindowKind::PopUp
        );
        assert_eq!(
            x11_opts.window_background,
            WindowBackgroundAppearance::Transparent
        );
        assert!(x11_opts.titlebar.is_none());
    }
}
