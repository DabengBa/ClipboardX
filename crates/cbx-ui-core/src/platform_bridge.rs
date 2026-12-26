//! Zero-`target_os` desktop capability facade bridging [`cbx_platform::PlatformBundle`],
//! [`cbx_shell_fsm::policy`], and GPUI window shell interactions.

use std::num::NonZeroUsize;
use std::process::Command;
use std::sync::{Arc, OnceLock};

use cbx_domain::{
    AppConfig, PlatformCapabilities, WindowBlurBehavior, WindowDecoration, WindowLayer,
    WindowResizeEdge, WindowRole,
};
pub use cbx_platform::{PlatformBundle, global_platform_bundle};
use cbx_platform_shared::{NativeWindowHandle, wayland_window_app_id};
use cbx_shell_fsm::{
    hover_popup_canvas_size_for, is_panel_initially_focused_for, platform_meta_key_label_for,
    primary_shortcut_modifier_label_for, should_remember_window_on_launch_for,
    should_use_toolkit_window_move_for_blind_drag, uses_custom_hover_popup_shadow_for,
    uses_fixed_hover_popup_canvas_for, uses_wayland_client_decorations,
};
use cbx_ui_primitives::{BorderlessWindowRoot, ui_weight_bold_for};
use gpui_kit::{
    AnyView, App, AppContext, Corners, Entity, FontWeight, ResizeEdge, Window,
    WindowBackgroundAppearance, WindowBounds, WindowDecorations, WindowKind, WindowOptions, px,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Resolves the [`PlatformBundle`] for a runtime or isolated test harness.
pub fn resolve_runtime_platform_bundle(isolated: bool) -> Arc<PlatformBundle> {
    if isolated {
        Arc::new(PlatformBundle::detect())
    } else {
        Arc::clone(global_platform_bundle())
    }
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

/// Resolves runtime focus-loss behavior with Wayland graceful degradation.
pub fn effective_blur_behavior(cfg: &AppConfig) -> WindowBlurBehavior {
    cfg.effective_blur_behavior(static_capabilities())
}

/// Returns `true` when the active runtime has a stable OS credential store for trusted vault unlock.
pub fn supports_trusted_vault_keyring() -> bool {
    static_capabilities().supports_trusted_vault_keyring()
}

/// Returns the outer transparent shadow expansion margin in logical pixels around custom-shadow windows.
pub fn window_shadow_margin() -> f32 {
    WindowRole::Main.shadow_margin(static_capabilities())
}

/// Returns the outer transparent shadow margin for the hover preview popup window.
pub fn hover_popup_shadow_margin() -> f32 {
    WindowRole::HoverPreview.shadow_margin(static_capabilities())
}

/// Returns whether the hover preview popup uses a fixed maximum-size canvas.
pub fn uses_fixed_hover_popup_canvas() -> bool {
    uses_fixed_hover_popup_canvas_for(static_capabilities())
}

/// Returns whether the hover preview popup renders GPUI custom shadows inside its outer margin.
pub fn uses_custom_hover_popup_shadow() -> bool {
    uses_custom_hover_popup_shadow_for(static_capabilities())
}

/// Resolves the logical visual canvas `(width, height)` for a hover preview popup card.
pub fn hover_popup_canvas_size(card_w: f32, card_h: f32, fixed_w: f32, fixed_h: f32) -> (f32, f32) {
    hover_popup_canvas_size_for(static_capabilities(), card_w, card_h, fixed_w, fixed_h)
}

/// Returns whether bold UI headings should use `FontWeight::SEMIBOLD` (600).
pub fn prefer_semibold_for_ui_bold() -> bool {
    static_capabilities().prefer_semibold_for_ui_bold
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

/// Returns `true` when the GPUI application should initialize in headless accessory windowing mode.
pub fn should_remember_window_on_launch() -> bool {
    should_remember_window_on_launch_for(static_capabilities())
}

/// Returns `true` when blind-drag fallback should invoke GPUI's `Window::start_window_move()`.
pub fn uses_toolkit_window_move_for_blind_drag() -> bool {
    should_use_toolkit_window_move_for_blind_drag(static_capabilities())
}

/// Evaluates whether the floating panel should be treated as focused immediately after opening.
pub fn is_panel_initially_focused(os_fg: bool, has_visual_rect: bool) -> bool {
    is_panel_initially_focused_for(static_capabilities(), os_fg, has_visual_rect)
}

/// Returns whether the platform relies strictly on OS foreground process state for focus checks.
pub fn uses_strict_os_foreground_focus() -> bool {
    static_capabilities().strict_os_foreground_focus
}

/// Configures a short-lived background helper child process via [`SystemBackend`] without `target_os`.
pub fn configure_background_child_command(cmd: &mut Command) {
    global_platform_bundle()
        .system
        .configure_background_child_command(cmd);
}

/// Returns the heading font weight appropriate for the active OS rasterizer.
pub fn ui_weight_bold() -> FontWeight {
    ui_weight_bold_for(prefer_semibold_for_ui_bold())
}

/// Extracts the OS-native window/view handle directly from a live GPUI [`Window`] via
/// `raw-window-handle` (`0.6`) with zero unsafe code, zero `#[cfg(target_os)]`, and zero
/// heuristic window-tree enumeration.
///
/// Headless virtual test windows (`TestAppContext`) carry no native handle and return `None`.
pub fn extract_native_window_handle(window: &Window) -> Option<NativeWindowHandle> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(NativeWindowHandle::Win32Hwnd(win32.hwnd)),
        RawWindowHandle::AppKit(appkit) => NonZeroUsize::new(appkit.ns_view.as_ptr() as usize)
            .map(NativeWindowHandle::AppKitNsView),
        RawWindowHandle::Xcb(xcb) => Some(NativeWindowHandle::X11Window(xcb.window)),
        RawWindowHandle::Xlib(xlib) => xlib_window_handle(xlib.window),
        RawWindowHandle::Wayland(wl) => {
            NonZeroUsize::new(wl.surface.as_ptr() as usize).map(NativeWindowHandle::WaylandSurface)
        }
        _ => None,
    }
}

fn xlib_window_handle(xid: impl TryInto<u32>) -> Option<NativeWindowHandle> {
    NativeWindowHandle::from_x11_window(xid.try_into().ok()?)
}

/// Extracts `window`'s [`NativeWindowHandle`] and binds it explicitly to `role` on `window_frame`.
pub fn bind_gpui_frame_window_role(
    platform: &PlatformBundle,
    role: WindowRole,
    window: &Window,
) -> Option<NativeWindowHandle> {
    let handle = extract_native_window_handle(window)?;
    platform.window_frame.bind_window_role(role, handle);
    Some(handle)
}

/// Extracts `window`'s [`NativeWindowHandle`] and binds it explicitly to popup `role` on `window_focus`.
pub fn bind_gpui_popup_window_role(
    platform: &PlatformBundle,
    role: WindowRole,
    window: &Window,
) -> Option<NativeWindowHandle> {
    let handle = extract_native_window_handle(window)?;
    platform.window_focus.bind_popup_window_role(role, handle);
    Some(handle)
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

/// Converts a shell role's presentation policy into options for GPUI window creation.
pub fn window_options_for_role(
    role: WindowRole,
    bounds: WindowBounds,
    active_input: bool,
    compositor_name: &str,
) -> WindowOptions {
    window_options_for(
        role,
        bounds,
        active_input,
        compositor_name,
        static_capabilities(),
    )
}

fn window_options_for(
    role: WindowRole,
    bounds: WindowBounds,
    active_input: bool,
    compositor_name: &str,
    caps: &PlatformCapabilities,
) -> WindowOptions {
    let spec = role.spec(
        caps,
        uses_wayland_client_decorations(compositor_name),
        active_input,
    );
    WindowOptions {
        window_bounds: Some(bounds),
        app_id: wayland_window_app_id(compositor_name, role),
        focus: spec.activate,
        show: true,
        kind: match spec.layer {
            WindowLayer::Popup => WindowKind::PopUp,
            WindowLayer::ManagedFloating => WindowKind::Floating,
        },
        is_movable: spec.movable,
        is_resizable: spec.resizable,
        is_minimizable: false,
        titlebar: None,
        window_background: WindowBackgroundAppearance::Transparent,
        window_decorations: match spec.decoration {
            WindowDecoration::Borderless => None,
            WindowDecoration::ClientDrawn => Some(WindowDecorations::Client),
        },
        ..Default::default()
    }
}

/// Mounts `view` inside ClipboardX's unified [`BorderlessWindowRoot`] with zero client inset and
/// compositor corner radii, bypassing `gpui-component`'s `WindowBorder` 20px Linux CSD inset.
pub fn mount_borderless_window_root(
    view: impl Into<AnyView>,
    corner_radius_logical: f32,
    window: &mut Window,
    cx: &mut App,
) -> Entity<BorderlessWindowRoot> {
    let clamped_radius = corner_radius_logical.max(0.0);
    window.set_client_inset(px(0.0));
    window.set_client_corner_radii(Corners::all(px(clamped_radius)));
    cx.new(|cx| BorderlessWindowRoot::new(view, window, cx).corner_radius(clamped_radius))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xlib_window_handles_accept_both_abi_widths_without_truncating() {
        let expected = NativeWindowHandle::from_x11_window(u32::MAX);
        assert_eq!(xlib_window_handle(u32::MAX), expected);
        assert_eq!(xlib_window_handle(u64::from(u32::MAX)), expected);
        assert_eq!(xlib_window_handle(0_u32), None);
        assert_eq!(xlib_window_handle(u64::from(u32::MAX) + 1), None);
    }

    #[test]
    fn counterexample_window_roles_keep_layer_focus_and_chrome_across_sessions() {
        let bounds = WindowBounds::Windowed(gpui_kit::Bounds::new(
            gpui_kit::point(px(100.0), px(100.0)),
            gpui_kit::size(px(400.0), px(280.0)),
        ));
        for (compositor, caps, main_kind, main_focus) in [
            (
                "",
                PlatformCapabilities::windows_desktop(),
                WindowKind::PopUp,
                false,
            ),
            (
                "",
                PlatformCapabilities::macos_cocoa(false),
                WindowKind::PopUp,
                false,
            ),
            (
                "X11",
                PlatformCapabilities::linux_x11(),
                WindowKind::Floating,
                true,
            ),
            (
                "Wayland",
                PlatformCapabilities::linux_wayland(
                    false,
                    cbx_domain::ClipboardWatchMode::EventDriven,
                ),
                WindowKind::PopUp,
                true,
            ),
        ] {
            for (role, focus, movable, resizable) in [
                (WindowRole::Main, main_focus, true, true),
                (WindowRole::HoverPreview, false, false, false),
                (WindowRole::TrayMenu, true, false, false),
                (WindowRole::ContextPopup, false, false, false),
                (WindowRole::ColorLoupe, true, false, false),
                (WindowRole::PinSticker, true, true, false),
                (WindowRole::FreezeCurtain, false, false, false),
            ] {
                let options = window_options_for(role, bounds, false, compositor, &caps);
                let wayland = compositor == "Wayland";
                assert_eq!(options.window_bounds, Some(bounds));
                assert_eq!(
                    options.app_id.as_deref(),
                    wayland.then_some(cbx_domain::WAYLAND_DESKTOP_APP_ID)
                );
                assert_eq!(
                    options.window_decorations,
                    wayland.then_some(WindowDecorations::Client)
                );
                assert_eq!(
                    options.window_background,
                    WindowBackgroundAppearance::Transparent
                );
                assert!(options.titlebar.is_none());
                let kind = if role == WindowRole::Main {
                    &main_kind
                } else {
                    &WindowKind::PopUp
                };
                assert_eq!(&options.kind, kind);
                assert_eq!(options.focus, focus);
                assert_eq!(options.is_movable, movable);
                assert_eq!(options.is_resizable, resizable);
                assert!(!options.is_minimizable);
            }
            assert!(window_options_for(WindowRole::Main, bounds, true, compositor, &caps).focus);
            assert!(
                window_options_for(WindowRole::ContextPopup, bounds, true, compositor, &caps).focus
            );
            assert!(
                !window_options_for(WindowRole::HoverPreview, bounds, true, compositor, &caps)
                    .focus
            );
        }
    }

    #[cfg_attr(
        not(debug_assertions),
        ignore = "GPUI debug selectors stripped in release"
    )]
    #[gpui_kit::test]
    fn counterexample_borderless_window_root_keeps_zero_client_inset_without_window_border(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::prelude::*;
        use gpui_kit::{Context, Render, VisualTestContext, div, size};

        struct ProbeSurface;
        impl Render for ProbeSurface {
            fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
                div()
                    .debug_selector(|| "borderless-probe-surface".to_owned())
                    .size_full()
            }
        }

        cx.update(cbx_ui_primitives::init_gpui_kit_with_fonts);
        let handle = cx.open_window(size(px(420.0), px(300.0)), move |window, cx| {
            let view = cx.new(|_| ProbeSurface);
            BorderlessWindowRoot::new(view, window, cx).corner_radius(14.0)
        });
        let mut vcx = VisualTestContext::from_window(handle.into(), cx);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(window.client_inset(), Some(px(0.0)));
        });
        let probe_bounds = vcx
            .debug_bounds("borderless-probe-surface")
            .expect("probe surface must render inside BorderlessWindowRoot");
        assert_eq!(probe_bounds.origin.x, px(0.0));
        assert_eq!(probe_bounds.origin.y, px(0.0));
        assert_eq!(probe_bounds.size.width, px(420.0));
        assert_eq!(probe_bounds.size.height, px(300.0));
    }
}
