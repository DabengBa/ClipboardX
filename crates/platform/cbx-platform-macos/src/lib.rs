#![allow(unsafe_code)]

//! macOS consolidated platform crate uniting the 8 orthogonal capability fault domains
//! (`clipboard`, `desktop`, `display`, `drag`, `focus`, `input`, `system`, `window`) over a
//! deduplicated Objective-C, AppKit, CoreFoundation, CoreGraphics, Accessibility, Carbon, and
//! Security FFI layer.

#[cfg(target_os = "macos")]
pub(crate) mod ffi;

pub mod clipboard;
pub mod desktop;
pub mod display;
pub mod drag;
pub mod focus;
pub mod input;
pub mod system;
pub mod window;

pub use clipboard::{
    MACOS_NATIVE_PNG_UTI, MICROSOFT_WORD_LINK_SOURCE_TYPE, MICROSOFT_WORD_OBJECT_LINK_TYPE,
    MacosClipboardBackend, has_any_confidential_pasteboard_type,
    has_deferred_word_link_object_types,
};
pub use desktop::{
    MacosDesktopBackend, decode_brand_tray_icon_rgba, map_macos_tray_click,
    resolve_macos_tray_menu_anchor,
};
pub use display::{
    MacosDisplayBackend, cocoa_mouse_location_to_top_left_pts, resolve_scale_factor_in_space,
    resolve_work_area_in_space,
};
pub use drag::{
    MacosDragBackend, MacosDragWindowCandidate, NS_DRAG_OPERATION_COPY, NS_DRAG_OPERATION_GENERIC,
    compute_local_drag_frame_origin, compute_local_drag_frame_origin_for_dim,
    is_drag_payload_empty, select_macos_drag_window_handle, source_operation_mask_for_payload,
};
pub use focus::{
    MacosWindowFocusBackend, POPUP_HIDDEN_COLLECTION_BEHAVIOR, POPUP_VISIBLE_COLLECTION_BEHAVIOR,
    compute_hover_popup_outer_frame_phys, is_macos_target_ready_for_paste, is_valid_ax_caret_size,
    macos_popup_uses_native_window_shadow, popup_collection_behavior,
};
pub use input::{
    ACCESSIBILITY_PROMPT_COOLDOWN, K_CG_EVENT_FILTER_MASK_PERMIT_LOCAL_KEYBOARD_EVENTS,
    K_CG_EVENT_FILTER_MASK_PERMIT_LOCAL_MOUSE_EVENTS,
    K_CG_EVENT_FILTER_MASK_PERMIT_SYSTEM_DEFINED_EVENTS, K_CG_EVENT_FLAG_DEVICE_LEFT_COMMAND,
    K_CG_EVENT_FLAG_MASK_ALTERNATE, K_CG_EVENT_FLAG_MASK_COMMAND, K_CG_EVENT_FLAG_MASK_CONTROL,
    K_CG_EVENT_FLAG_MASK_SHIFT, K_CG_EVENT_SUPPRESSION_STATE_REMOTE_MOUSE_DRAG,
    K_CG_EVENT_SUPPRESSION_STATE_SUPPRESSION_INTERVAL, MacosInputBackend, modifiers_match_cg_flags,
    paste_command_event_flags, paste_event_flags_for_shortcut, paste_local_events_filter_mask,
    should_emit_accessibility_prompt, simulated_key_to_macos_keycode,
};
pub use system::{
    DARWIN_RENAME_SWAP, DARWIN_RTLD_DEFAULT_ADDR, MacosMemoryTrimPlan, MacosMemoryTrimScope,
    MacosNativeOcrProvider, MacosSystemBackend, NS_PASTEBOARD_ACCESS_BEHAVIOR_ALWAYS_ALLOW,
    NS_PASTEBOARD_ACCESS_BEHAVIOR_ALWAYS_DENY, NS_PASTEBOARD_ACCESS_BEHAVIOR_ASK,
    NS_PASTEBOARD_ACCESS_BEHAVIOR_DEFAULT, classify_macos_pasteboard_access_behavior,
    classify_macos_secret_store_policy, plan_macos_memory_trim, should_fallback_from_renamex_np,
};

/// Platform global allocator on macOS (`std::alloc::System` / Apple `libsystem_malloc`).
///
/// Using Apple's native malloc zones shares a single unified allocator with AppKit, Metal,
/// CoreGraphics, and SQLite, avoids `mimalloc` `os_tag = 100` (`IOAccelerator`) arena retention,
/// and returns large freed image buffers directly to XNU via `vm_deallocate`.
pub type PlatformAllocator = std::alloc::System;

/// Constructs the macOS [`PlatformAllocator`] instance.
pub const fn platform_allocator() -> PlatformAllocator {
    std::alloc::System
}
pub use window::{
    MAIN_WINDOW_HIDDEN_COLLECTION_BEHAVIOR, MAIN_WINDOW_VISIBLE_COLLECTION_BEHAVIOR,
    MacosWindowDragStrategy, MacosWindowFrameBackend, NS_EVENT_TYPE_LEFT_MOUSE_DOWN,
    NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES,
    NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY,
    NS_WINDOW_COLLECTION_BEHAVIOR_MOVE_TO_ACTIVE_SPACE, NS_WINDOW_COLLECTION_BEHAVIOR_STATIONARY,
    NS_WINDOW_SHARING_NONE, NS_WINDOW_SHARING_READ_ONLY, RESIZE_TRACKING_POLL_INTERVAL_SECS,
    compute_cocoa_drag_frame, is_primary_mouse_button_held, logical_corner_radius,
    main_window_collection_behavior, select_macos_window_drag_strategy,
    sharing_type_for_capture_protection,
};
