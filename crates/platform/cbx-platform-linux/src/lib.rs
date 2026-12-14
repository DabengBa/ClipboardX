#![allow(unsafe_code)]

//! Unified Linux platform crate (`cbx-platform-linux`) organizing common, X11, and Wayland
//! desktop backends over a single deduplicated `dlopen` X11 FFI and pure-Rust `zbus` D-Bus layer.

pub(crate) mod ffi;

pub mod common;
pub mod wayland;
pub mod x11;

pub use cbx_platform_shared::{
    parse_net_workarea_quads, parse_wm_class_bytes, x11_moveresize_direction,
};
pub use common::desktop::{
    LinuxDesktopBackend, TrayDispatchGenerationGuard, TrayMenuEntrySpec, build_tray_menu_specs,
    decode_brand_tray_icon_argb32, rgba_to_argb32_network_order,
};
pub use common::display::{LinuxDisplayBackend, resolve_linux_monitor_work_areas};
pub use common::system::{
    DrmGpuDevice, DrmRuntimeStatus, ExistingGpuEnv, GpuVendorClass, LinuxSystemBackend,
    PCI_VENDOR_AMD, PCI_VENDOR_INTEL, PCI_VENDOR_NVIDIA, VulkanIcdEntry, VulkanImplicitLayerEntry,
    arch_hint_matches_target, build_kdialog_confirm_args, build_xdg_open_path_arg,
    build_zenity_confirm_args, classify_linux_capabilities,
    classify_linux_capabilities_with_portal, classify_linux_capabilities_with_portals,
    classify_vulkan_artifact_vendor, detect_gpu_env_overrides_at, encode_dbus_file_uri,
    has_dbus_session_bus_with, infer_vulkan_arch_hint, is_linux_wayland_env,
    is_portal_global_shortcuts_supported, is_portal_remote_desktop_supported,
    is_pure_suspended_idle_gpu, is_secret_collection_unlocked,
    is_wgpu_renderer_explicitly_requested, linux_secret_store_policy, parse_drm_hex_id,
    parse_drm_runtime_status, parse_portal_global_shortcuts_version_reply,
    parse_secret_collection_unlocked_reply, plan_linux_gpu_affinity_overrides, scan_drm_gpus_in,
    scan_vulkan_icds_in, scan_vulkan_implicit_layers_in, vulkan_search_dirs_from_env,
};
pub use wayland::clipboard::{
    LinuxWaylandClipboardBackend, WaylandWatchEventState, build_wl_copy_args,
    classify_wayland_watch_probe, classify_wayland_watch_probe_with_stream,
    parse_wayland_watch_event_state, should_probe_wayland_watch_event,
    wl_copy_help_supports_sensitive,
};
pub use wayland::input_drag::{
    EIS_HEADER_BYTES, EVDEV_KEY_ENTER, EVDEV_KEY_LEFTCTRL, EVDEV_KEY_LEFTSHIFT, EVDEV_KEY_TAB,
    EVDEV_KEY_V, EisFrame, EisKeyStep, EisKeyboardSession, LinuxWaylandDragBackend,
    LinuxWaylandInputBackend, PORTAL_APP_ID, PORTAL_HOST_REGISTRY_IFACE,
    PORTAL_REGISTER_RETRY_DELAYS_AFTER_WRITE, PORTAL_REGISTER_RETRY_DELAYS_EXISTING,
    PORTAL_SHORTCUT_ID_COMPACT, PORTAL_SHORTCUT_ID_PAUSE, PORTAL_SHORTCUT_ID_TOGGLE,
    PortalRegisterOutcome, default_portal_restore_token_path, desktop_entry_search_paths_from_env,
    eis_key_tap_steps, eis_paste_steps, encode_eis_frame, ensure_portal_desktop_entry_in,
    evaluate_portal_bound_shortcuts, format_desktop_entry_exec_arg,
    is_portal_registry_already_registered, is_private_portal_token_mode,
    is_retryable_portal_registry_error, is_valid_portal_app_id, map_portal_shortcut_signal,
    portal_registry_retry_delays, read_eis_frame, read_portal_restore_token_at,
    render_portal_desktop_entry, resolve_portal_restore_token_path_from_env,
    resolve_user_desktop_entry_path_from_env, run_portal_register_with_retry,
    sanitize_dbus_sender_token, should_retry_portal_session_once, to_xdg_portal_preferred_trigger,
    write_portal_restore_token_at,
};
pub use wayland::window::{LinuxWaylandWindowFocusBackend, LinuxWaylandWindowFrameBackend};
pub use x11::clipboard::LinuxX11ClipboardBackend;
pub use x11::drag::{
    LinuxX11DragBackend, XDND_DROP_FINISH_TIMEOUT, encode_xdnd_enter_flags, pack_xdnd_position_xy,
    parse_xdnd_status_accepts, resolve_xdnd_finished_dropped, xdnd_message_matches_target,
};
pub use x11::focus::{
    LinuxX11WindowFocusBackend, compute_x11_transient_popup_outer_frame, resolve_x11_app_identity,
    validate_x11_restore_token,
};
pub use x11::input::{
    EVDEV_FALLBACK_V_KEYCODE, HotkeyDispatchGenerationGuard, LinuxX11InputBackend,
    execute_x11_paste_sequence_with, plan_x11_paste_sequence, resolve_v_keycode,
};
pub use x11::window::{LinuxX11WindowFrameBackend, outer_to_visual_rect, visual_to_outer_frame};

/// Platform global allocator for Linux GUI binaries (`mimalloc::MiMalloc` when `gui-allocator`
/// is enabled, falling back to `std::alloc::System` for thin headless daemons).
#[cfg(all(target_os = "linux", feature = "gui-allocator"))]
pub type PlatformAllocator = mimalloc::MiMalloc;

#[cfg(not(all(target_os = "linux", feature = "gui-allocator")))]
pub type PlatformAllocator = std::alloc::System;

/// Constructs the Linux [`PlatformAllocator`] instance.
#[cfg(all(target_os = "linux", feature = "gui-allocator"))]
pub const fn platform_allocator() -> PlatformAllocator {
    mimalloc::MiMalloc
}

/// Constructs the Linux [`PlatformAllocator`] instance.
#[cfg(not(all(target_os = "linux", feature = "gui-allocator")))]
pub const fn platform_allocator() -> PlatformAllocator {
    std::alloc::System
}
