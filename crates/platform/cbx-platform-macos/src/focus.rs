//! macOS external foreground window tracking, exact PID focus restoration, running desktop
//! application enumeration, Accessibility caret geometry, `CGWindowListCopyWindowInfo` fullscreen
//! detection, and auxiliary popup (`HoverPreview` / `TrayMenu`) coordination.

use std::sync::atomic::{AtomicI32, Ordering};

#[cfg(not(target_os = "macos"))]
use cbx_model::{ActiveWindowInfo, HoverPopupPlacement};
use cbx_model::{
    ForegroundWindowToken, PlatformError, ScreenRect, expand_visual_bounds_by_shadow_margin,
};
#[cfg(any(not(target_os = "macos"), test))]
use cbx_platform_shared::WindowFocusBackend;

const NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES: usize = 1 << 0;
const NS_WINDOW_COLLECTION_BEHAVIOR_MOVE_TO_ACTIVE_SPACE: usize = 1 << 1;
const NS_WINDOW_COLLECTION_BEHAVIOR_STATIONARY: usize = 1 << 4;
const NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY: usize = 1 << 8;

/// Collection behavior applied when auxiliary popups are visible across Spaces.
pub const POPUP_VISIBLE_COLLECTION_BEHAVIOR: usize = NS_WINDOW_COLLECTION_BEHAVIOR_STATIONARY
    | NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES
    | NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY;

/// Collection behavior applied when auxiliary popups hide so subsequent invocations move to the active Space.
pub const POPUP_HIDDEN_COLLECTION_BEHAVIOR: usize = NS_WINDOW_COLLECTION_BEHAVIOR_STATIONARY
    | NS_WINDOW_COLLECTION_BEHAVIOR_MOVE_TO_ACTIVE_SPACE
    | NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY;

/// Returns the mutually consistent AppKit `NSWindowCollectionBehavior` bitmask for popup visibility.
pub const fn popup_collection_behavior(visible: bool) -> usize {
    if visible {
        POPUP_VISIBLE_COLLECTION_BEHAVIOR
    } else {
        POPUP_HIDDEN_COLLECTION_BEHAVIOR
    }
}

/// Computes the outer physical window frame `(x, y, w, h)` for a macOS hover preview popup by
/// expanding the interactive `card_rect` outward by `phys_shadow_margin` on all four sides.
pub fn compute_hover_popup_outer_frame_phys(
    card_rect: ScreenRect,
    phys_shadow_margin: i32,
) -> (i32, i32, i32, i32) {
    let card_w = (card_rect.2 - card_rect.0).max(24);
    let card_h = (card_rect.3 - card_rect.1).max(24);
    expand_visual_bounds_by_shadow_margin(
        card_rect.0,
        card_rect.1,
        card_w,
        card_h,
        phys_shadow_margin,
    )
}

/// Returns whether macOS auxiliary popups (`HoverPreview`, `TrayMenu`, context menus, color loupe)
/// should enable AppKit's native WindowServer drop shadow.
///
/// Always `false`: `gpui-pre-macos` constructs `WindowKind::PopUp` with `NSWindowStyleMask::Titled`,
/// and enabling `setHasShadow: true` on a titled transparent window causes WindowServer /
/// `NSThemeFrame` to synthesize a 1px dark rim border around floating cards. All macOS popups use
/// GPUI-rendered custom shadows inside a clear outer margin instead.
pub const fn macos_popup_uses_native_window_shadow() -> bool {
    false
}

/// Resolves whether a macOS transient popup must set `NSWindowSharingNone`, honoring both
/// explicit caller exclusion (e.g. color loupe) and the global screen-capture protection switch.
pub const fn effective_macos_popup_capture_exclusion(
    explicit_exclude: bool,
    global_hide_from_capture: bool,
) -> bool {
    explicit_exclude || global_hide_from_capture
}

/// Selects the next pin-sticker handle to register from `(key_window, visible_windows)` while
/// avoiding clobbering already-registered stickers when multiple desktop stickers coexist.
pub fn select_next_pin_sticker_handle(
    key_window: Option<usize>,
    visible_windows_top_to_bottom: &[usize],
    existing_stickers: &[usize],
) -> Option<usize> {
    if let Some(key) = key_window
        && key != 0
        && !existing_stickers.contains(&key)
    {
        return Some(key);
    }
    if let Some(&fresh) = visible_windows_top_to_bottom
        .iter()
        .find(|&&h| h != 0 && !existing_stickers.contains(&h))
    {
        return Some(fresh);
    }
    visible_windows_top_to_bottom
        .iter()
        .copied()
        .find(|&h| h != 0)
}

/// Filters degenerate or whole-container Accessibility `AXBoundsForRange` rectangles so only
/// genuine text insertion carets are accepted.
pub fn is_valid_ax_caret_size(width_pts: f64, height_pts: f64) -> bool {
    width_pts.is_finite()
        && height_pts.is_finite()
        && height_pts > 0.0
        && height_pts <= 400.0
        && (0.0..=200.0).contains(&width_pts)
}

static COMPANION_UI_PID: AtomicI32 = AtomicI32::new(0);

#[cfg(any(target_os = "macos", test))]
fn current_companion_ui_pid() -> Option<i32> {
    let pid = COMPANION_UI_PID.load(Ordering::Acquire);
    (pid > 0).then_some(pid)
}

/// Returns `true` when `pid` matches either this process or its registered companion UI worker PID.
pub const fn is_clipboardx_family_pid(pid: i32, self_pid: i32, companion_pid: Option<i32>) -> bool {
    if pid <= 0 {
        return false;
    }
    pid == self_pid || matches!(companion_pid, Some(cp) if cp > 0 && pid == cp)
}

/// Pure gate deciding whether `target_pid` genuinely owns macOS keyboard routing prior to emitting
/// synthetic `Cmd+V` keystrokes, rejecting both this process and any active companion UI worker.
pub const fn is_macos_target_ready_for_paste_with_companion(
    own_holds_key: bool,
    frontmost_pid: Option<i32>,
    ax_focused_pid: Option<i32>,
    self_pid: i32,
    companion_pid: Option<i32>,
    target_pid: i32,
) -> bool {
    if target_pid <= 0
        || own_holds_key
        || is_clipboardx_family_pid(target_pid, self_pid, companion_pid)
    {
        return false;
    }
    if !matches!(frontmost_pid, Some(fp) if fp == target_pid) {
        return false;
    }
    if matches!(ax_focused_pid, Some(ap) if is_clipboardx_family_pid(ap, self_pid, companion_pid)) {
        return false;
    }
    true
}

/// Pure gate deciding whether `target_pid` genuinely owns macOS keyboard routing prior to emitting
/// synthetic `Cmd+V` keystrokes.
///
/// Rejects false-positive readiness whenever ClipboardX's own `NonactivatingPanel` still holds
/// `[NSApp keyWindow]` (`own_holds_key == true`) or when Accessibility reports ClipboardX itself
/// (`ax_focused_pid == Some(self_pid)`) as the focused keyboard receiver.
pub const fn is_macos_target_ready_for_paste(
    own_holds_key: bool,
    frontmost_pid: Option<i32>,
    ax_focused_pid: Option<i32>,
    self_pid: i32,
    target_pid: i32,
) -> bool {
    is_macos_target_ready_for_paste_with_companion(
        own_holds_key,
        frontmost_pid,
        ax_focused_pid,
        self_pid,
        None,
        target_pid,
    )
}

/// Validates a macOS `restore_foreground_window` outcome so invalid PID tokens, exited target
/// processes, or refused AppKit activations fail fast with [`PlatformError::Window`] consistently
/// with Windows focus restoration instead of stalling downstream 180ms verification loops.
pub fn validate_macos_restore_outcome(
    token: ForegroundWindowToken,
    app_found: bool,
    activated: bool,
) -> Result<(), PlatformError> {
    let Ok(pid) = i32::try_from(token.0) else {
        return Err(PlatformError::Window(
            "invalid macOS target process token".to_owned(),
        ));
    };
    if pid <= 0 {
        return Err(PlatformError::Window(
            "invalid non-positive macOS target process token".to_owned(),
        ));
    }
    if !app_found {
        return Err(PlatformError::Window(
            "target macOS application no longer exists".to_owned(),
        ));
    }
    if !activated {
        return Err(PlatformError::Window(
            "NSRunningApplication activateWithOptions returned false".to_owned(),
        ));
    }
    Ok(())
}

/// macOS AppKit / Accessibility / CoreGraphics backend implementing [`WindowFocusBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct MacosWindowFocusBackend;

impl MacosWindowFocusBackend {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::collections::BTreeSet;
    use std::ffi::c_void;
    use std::ptr::null_mut;

    use cbx_model::{
        ActiveWindowInfo, ForegroundWindowToken, HoverPopupPlacement, PlatformError, ScreenRect,
        WindowRole, compute_hover_popup_layout, compute_transient_popup_origin,
        global_window_chrome, global_window_roles, main_window_interactive_box, point_in_rect,
        rect_covers_display,
    };
    use cbx_platform_shared::WindowFocusBackend;

    use super::{
        COMPANION_UI_PID, MacosWindowFocusBackend, POPUP_VISIBLE_COLLECTION_BEHAVIOR,
        compute_hover_popup_outer_frame_phys, current_companion_ui_pid, is_clipboardx_family_pid,
        is_macos_target_ready_for_paste_with_companion, is_valid_ax_caret_size,
        macos_popup_uses_native_window_shadow, popup_collection_behavior,
        validate_macos_restore_outcome,
    };
    use crate::ffi::appkit::{
        NS_APPLICATION_ACTIVATE_ALL_WINDOWS, NS_APPLICATION_ACTIVATE_IGNORING_OTHER_APPS,
        NS_APPLICATION_ACTIVATION_POLICY_REGULAR, NS_FLOATING_WINDOW_LEVEL, NS_WINDOW_SHARING_NONE,
        NS_WINDOW_SHARING_READ_ONLY, apply_transparent_custom_shadow_chrome,
        apply_window_sharing_type, capture_active_window_for_role, cursor_screen_pos_phys,
        expand_bounds_by_margin, inset_rect_by_margin, main_window_corner_radius_phys_at,
        main_window_resize_hit_slop_phys_at, main_window_visual_rect_phys,
        monitor_work_area_at_phys, order_panel_front_and_make_key, own_panel_holds_key,
        preserve_capture_protection_if_enabled, relinquish_all_own_key_windows,
        resolve_role_window, run_on_main_thread_sync, set_window_becomes_key_only_if_needed,
        set_window_frame_phys, shared_application, shared_workspace, snapshot_display_space,
        window_frame_rect_phys,
    };
    use crate::ffi::ax_cg::{
        AXUIElementCopyAttributeValue, AXUIElementCopyParameterizedAttributeValue,
        AXUIElementCreateApplication, AXUIElementCreateSystemWide, AXUIElementGetPid,
        CFArrayGetCount, CFArrayGetValueAtIndex, CFBooleanGetTypeID, CFDictionaryGetValue,
        CFGetTypeID, CGWindowListCopyWindowInfo, CfGuard, K_AX_VALUE_TYPE_CGPOINT,
        K_AX_VALUE_TYPE_CGRECT, K_AX_VALUE_TYPE_CGSIZE, K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
        K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY, ax_value_get_value, cf_boolean_get_value, cf_str,
        cfnumber_to_i32, cfstring_to_rust, cg_rect_make_with_dict, is_accessibility_trusted,
    };
    use crate::ffi::objc::{
        AutoreleasePool, CgPoint, CgRect, CgSize, cls, msg_bool0, msg_bool1_ptr, msg_bool1_usize,
        msg_i32_0, msg_isize0, msg_ptr0, msg_ptr1_i32, msg_ptr1_usize, msg_usize0, msg_void0,
        msg_void1_isize, msg_void1_ptr, msg_void1_usize, nsstring_to_rust_trimmed, sel,
    };

    fn frontmost_application_pid() -> Option<i32> {
        let _pool = AutoreleasePool::new();
        // SAFETY: Queries `[NSWorkspace sharedWorkspace].frontmostApplication.processIdentifier`.
        let pid = unsafe {
            let ws = shared_workspace();
            let app = msg_ptr0(ws, sel(c"frontmostApplication"));
            if app.is_null() {
                return None;
            }
            msg_i32_0(app, sel(c"processIdentifier"))
        };
        if pid > 0 { Some(pid) } else { None }
    }

    fn query_ax_focused_application_pid() -> Option<i32> {
        if !is_accessibility_trusted() {
            return None;
        }
        let attr_app = cf_str("AXFocusedApplication")?;
        // SAFETY: Thread-safe system-wide Accessibility query inspecting `AXFocusedApplication`'s PID.
        unsafe {
            let sys = AXUIElementCreateSystemWide();
            let sys_guard = CfGuard::from_owned(sys.cast())?;
            let mut app_raw: *mut c_void = null_mut();
            if AXUIElementCopyAttributeValue(
                sys_guard.as_ptr().cast_mut(),
                attr_app.as_ptr(),
                &mut app_raw,
            ) != 0
            {
                return None;
            }
            let app_guard = CfGuard::from_owned(app_raw.cast())?;
            let mut pid: i32 = 0;
            if AXUIElementGetPid(app_guard.as_ptr(), &mut pid) == 0 && pid > 0 {
                Some(pid)
            } else {
                None
            }
        }
    }

    fn copy_focused_ax_window(pid: i32) -> Option<CfGuard> {
        if pid <= 0 || !is_accessibility_trusted() {
            return None;
        }
        let attr_focused_window = cf_str("AXFocusedWindow")?;
        // SAFETY: Creates an owned `AXUIElementRef` for `pid`, queries `AXFocusedWindow`, and wraps
        // both CoreFoundation references in `CfGuard` for deterministic `CFRelease`.
        unsafe {
            let app_ax = AXUIElementCreateApplication(pid);
            let app_guard = CfGuard::from_owned(app_ax.cast())?;
            let mut win_raw: *mut c_void = null_mut();
            if AXUIElementCopyAttributeValue(
                app_guard.as_ptr().cast_mut(),
                attr_focused_window.as_ptr(),
                &mut win_raw,
            ) != 0
            {
                return None;
            }
            CfGuard::from_owned(win_raw.cast())
        }
    }

    fn query_focused_window_title(pid: i32) -> Option<String> {
        let win_guard = copy_focused_ax_window(pid)?;
        let attr_title = cf_str("AXTitle")?;
        // SAFETY: Queries owned `AXTitle` on `win_guard` and immediately releases it via `CfGuard`.
        unsafe {
            let mut title_raw: *mut c_void = null_mut();
            if AXUIElementCopyAttributeValue(
                win_guard.as_ptr().cast_mut(),
                attr_title.as_ptr(),
                &mut title_raw,
            ) != 0
            {
                return None;
            }
            let title_guard = CfGuard::from_owned(title_raw.cast())?;
            cfstring_to_rust(title_guard.as_ptr())
        }
    }

    fn query_ax_window_fullscreen(pid: i32, display_frames_pts: &[ScreenRect]) -> bool {
        let Some(win_guard) = copy_focused_ax_window(pid) else {
            return false;
        };
        if let Some(attr_fs) = cf_str("AXFullScreen") {
            // SAFETY: Queries optional `AXFullScreen` boolean attribute on the focused window.
            let is_fs = unsafe {
                let mut fs_raw: *mut c_void = null_mut();
                if AXUIElementCopyAttributeValue(
                    win_guard.as_ptr().cast_mut(),
                    attr_fs.as_ptr(),
                    &mut fs_raw,
                ) == 0
                    && let Some(fs_guard) = CfGuard::from_owned(fs_raw.cast())
                    && CFGetTypeID(fs_guard.as_ptr()) == CFBooleanGetTypeID()
                {
                    cf_boolean_get_value(fs_guard.as_ptr())
                } else {
                    false
                }
            };
            if is_fs {
                return true;
            }
        }

        let (Some(attr_pos), Some(attr_size)) = (cf_str("AXPosition"), cf_str("AXSize")) else {
            return false;
        };
        // SAFETY: Reads `AXPosition` (`CGPoint`) and `AXSize` (`CGSize`) into stack structs.
        let rect_pts = unsafe {
            let mut pos_raw: *mut c_void = null_mut();
            let mut size_raw: *mut c_void = null_mut();
            if AXUIElementCopyAttributeValue(
                win_guard.as_ptr().cast_mut(),
                attr_pos.as_ptr(),
                &mut pos_raw,
            ) != 0
                || AXUIElementCopyAttributeValue(
                    win_guard.as_ptr().cast_mut(),
                    attr_size.as_ptr(),
                    &mut size_raw,
                ) != 0
            {
                return false;
            }
            let (Some(pos_guard), Some(size_guard)) = (
                CfGuard::from_owned(pos_raw.cast()),
                CfGuard::from_owned(size_raw.cast()),
            ) else {
                return false;
            };
            let mut pos = CgPoint::default();
            let mut size = CgSize::default();
            if !ax_value_get_value(
                pos_guard.as_ptr(),
                K_AX_VALUE_TYPE_CGPOINT,
                (&mut pos as *mut CgPoint).cast(),
            ) || !ax_value_get_value(
                size_guard.as_ptr(),
                K_AX_VALUE_TYPE_CGSIZE,
                (&mut size as *mut CgSize).cast(),
            ) {
                return false;
            }
            (
                pos.x.round() as i32,
                pos.y.round() as i32,
                (pos.x + size.width).round() as i32,
                (pos.y + size.height).round() as i32,
            )
        };

        display_frames_pts
            .iter()
            .any(|&frame| rect_covers_display(rect_pts, frame, 2))
    }

    fn query_cg_window_list_fullscreen(pid: i32, display_frames_pts: &[ScreenRect]) -> bool {
        if pid <= 0 || display_frames_pts.is_empty() {
            return false;
        }
        let (Some(key_pid), Some(key_layer), Some(key_bounds)) = (
            cf_str("kCGWindowOwnerPID"),
            cf_str("kCGWindowLayer"),
            cf_str("kCGWindowBounds"),
        ) else {
            return false;
        };

        let opts =
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS;
        // SAFETY: `CGWindowListCopyWindowInfo` returns an owned `CFArrayRef` of `CFDictionaryRef`s
        // wrapped in `CfGuard`; dictionary entries follow the Get Rule while `list_guard` lives.
        unsafe {
            let raw_list = CGWindowListCopyWindowInfo(opts, 0);
            let Some(list_guard) = CfGuard::from_owned(raw_list) else {
                return false;
            };
            let count = CFArrayGetCount(list_guard.as_ptr());
            for idx in 0..count {
                let dict = CFArrayGetValueAtIndex(list_guard.as_ptr(), idx);
                if dict.is_null() {
                    continue;
                }
                let owner_val = CFDictionaryGetValue(dict, key_pid.as_ptr());
                if cfnumber_to_i32(owner_val) != Some(pid) {
                    continue;
                }
                let layer_val = CFDictionaryGetValue(dict, key_layer.as_ptr());
                if cfnumber_to_i32(layer_val).unwrap_or(-1) != 0 {
                    continue;
                }
                let bounds_dict = CFDictionaryGetValue(dict, key_bounds.as_ptr());
                if bounds_dict.is_null() {
                    continue;
                }
                let mut cg_rect = CgRect::default();
                if !cg_rect_make_with_dict(bounds_dict, &mut cg_rect) {
                    continue;
                }
                let rect_pts = (
                    cg_rect.origin.x.round() as i32,
                    cg_rect.origin.y.round() as i32,
                    (cg_rect.origin.x + cg_rect.size.width).round() as i32,
                    (cg_rect.origin.y + cg_rect.size.height).round() as i32,
                );
                if display_frames_pts
                    .iter()
                    .any(|&frame| rect_covers_display(rect_pts, frame, 2))
                {
                    return true;
                }
            }
            false
        }
    }

    unsafe fn apply_transparent_popup_chrome_for_role(role: WindowRole) {
        let _pool = AutoreleasePool::new();
        // SAFETY: Applies clear background and disables native WindowServer drop shadow immediately
        // after role registration so no titled border rim flashes on the initial frame.
        unsafe {
            if let Some(win) = resolve_role_window(role) {
                debug_assert!(!macos_popup_uses_native_window_shadow());
                apply_transparent_custom_shadow_chrome(win);
            }
        }
    }

    fn main_window_visual_rect_inner() -> Option<ScreenRect> {
        let _pool = AutoreleasePool::new();
        // SAFETY: Queries validated main `NSWindow` visual rect inset by its custom shadow margin.
        unsafe {
            let win = resolve_role_window(WindowRole::Main)?;
            Some(main_window_visual_rect_phys(win))
        }
    }

    fn restore_main_focus_from_hover_preview_inner() {
        let _pool = AutoreleasePool::new();
        let roles = global_window_roles();
        // SAFETY: Returns key status to the main `NSWindow` only when hover preview currently holds it.
        unsafe {
            let app = shared_application();
            let key = msg_ptr0(app, sel(c"keyWindow"));
            let preview = roles.get(WindowRole::HoverPreview) as *mut c_void;
            if !preview.is_null()
                && key == preview
                && let Some(main) = resolve_role_window(WindowRole::Main)
                && msg_bool0(main, sel(c"isVisible"))
            {
                order_panel_front_and_make_key(main);
            }
        }
    }

    impl WindowFocusBackend for MacosWindowFocusBackend {
        fn query_active_window_info(&self) -> ActiveWindowInfo {
            let _pool = AutoreleasePool::new();
            // SAFETY: Reads `frontmostApplication` metadata from `NSWorkspace`.
            let (app_name, app_id, pid) = unsafe {
                let ws = shared_workspace();
                let app = msg_ptr0(ws, sel(c"frontmostApplication"));
                if app.is_null() {
                    return ActiveWindowInfo::default();
                }
                let app_name = nsstring_to_rust_trimmed(msg_ptr0(app, sel(c"localizedName")));
                let app_id = nsstring_to_rust_trimmed(msg_ptr0(app, sel(c"bundleIdentifier")));
                let pid = msg_i32_0(app, sel(c"processIdentifier"));
                (app_name, app_id, pid)
            };
            let window_title = query_focused_window_title(pid);
            ActiveWindowInfo {
                app_name,
                app_id,
                window_title,
            }
        }

        fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
            let self_pid = std::process::id() as i32;
            let pid = frontmost_application_pid()?;
            if is_clipboardx_family_pid(pid, self_pid, current_companion_ui_pid()) {
                None
            } else {
                Some(ForegroundWindowToken(pid as isize))
            }
        }

        fn restore_foreground_window(
            &self,
            token: ForegroundWindowToken,
        ) -> Result<(), PlatformError> {
            self.relinquish_own_window_focus();
            let Ok(pid) = i32::try_from(token.0) else {
                return validate_macos_restore_outcome(token, false, false);
            };
            if pid <= 0 {
                return validate_macos_restore_outcome(token, false, false);
            }
            let (app_found, activated) = run_on_main_thread_sync(move || {
                // SAFETY: Executes on the AppKit main thread inside an autorelease pool; yields
                // cooperative activation on macOS 14+ when available and activates `pid`.
                unsafe {
                    let target_app = msg_ptr1_i32(
                        cls(c"NSRunningApplication"),
                        sel(c"runningApplicationWithProcessIdentifier:"),
                        pid,
                    );
                    if target_app.is_null() {
                        (false, false)
                    } else {
                        let ns_app = shared_application();
                        if !ns_app.is_null() {
                            let yield_sel = sel(c"yieldActivationToApplication:");
                            if msg_bool1_ptr(ns_app, sel(c"respondsToSelector:"), yield_sel) {
                                msg_void1_ptr(ns_app, yield_sel, target_app);
                            }
                        }
                        let ok = msg_bool1_usize(
                            target_app,
                            sel(c"activateWithOptions:"),
                            NS_APPLICATION_ACTIVATE_ALL_WINDOWS
                                | NS_APPLICATION_ACTIVATE_IGNORING_OTHER_APPS,
                        );
                        (true, ok)
                    }
                }
            });
            validate_macos_restore_outcome(token, app_found, activated)
        }

        fn relinquish_own_window_focus(&self) {
            relinquish_all_own_key_windows();
        }

        fn is_foreground_window(&self, token: ForegroundWindowToken) -> bool {
            let Ok(target_pid) = i32::try_from(token.0) else {
                return false;
            };
            let self_pid = std::process::id() as i32;
            is_macos_target_ready_for_paste_with_companion(
                own_panel_holds_key(),
                frontmost_application_pid(),
                query_ax_focused_application_pid(),
                self_pid,
                current_companion_ui_pid(),
                target_pid,
            )
        }

        fn is_own_process_foreground(&self) -> bool {
            if own_panel_holds_key() {
                return true;
            }
            let self_pid = std::process::id() as i32;
            frontmost_application_pid().is_some_and(|pid| {
                is_clipboardx_family_pid(pid, self_pid, current_companion_ui_pid())
            })
        }

        fn set_companion_ui_pid(&self, pid: Option<u32>) {
            let stored = pid.and_then(|v| i32::try_from(v).ok()).unwrap_or(0);
            COMPANION_UI_PID.store(stored, std::sync::atomic::Ordering::Release);
        }

        fn list_running_desktop_apps(&self) -> Vec<String> {
            let _pool = AutoreleasePool::new();
            let mut names = BTreeSet::new();
            // SAFETY: Enumerates regular desktop applications from
            // `[NSWorkspace sharedWorkspace].runningApplications`.
            unsafe {
                let ws = shared_workspace();
                let apps = msg_ptr0(ws, sel(c"runningApplications"));
                let count = msg_usize0(apps, sel(c"count"));
                let obj_at = sel(c"objectAtIndex:");
                let policy_sel = sel(c"activationPolicy");
                let name_sel = sel(c"localizedName");
                for i in 0..count {
                    let app = msg_ptr1_usize(apps, obj_at, i);
                    if app.is_null() {
                        continue;
                    }
                    if msg_isize0(app, policy_sel) == NS_APPLICATION_ACTIVATION_POLICY_REGULAR
                        && let Some(name) = nsstring_to_rust_trimmed(msg_ptr0(app, name_sel))
                        && !name.eq_ignore_ascii_case("ClipboardX")
                    {
                        names.insert(name);
                    }
                }
            }
            names.into_iter().collect()
        }

        fn foreground_caret_screen_rect(&self) -> Option<ScreenRect> {
            if !is_accessibility_trusted() {
                return None;
            }
            let attr_focused = cf_str("AXFocusedUIElement")?;
            let attr_range = cf_str("AXSelectedTextRange")?;
            let attr_bounds = cf_str("AXBoundsForRange")?;

            // SAFETY: Queries the system-wide focused AX element's caret bounds; every returned
            // CoreFoundation object is owned and released via `CfGuard`.
            let rect = unsafe {
                let sys = AXUIElementCreateSystemWide();
                let sys_guard = CfGuard::from_owned(sys.cast())?;

                let mut focused: *mut c_void = null_mut();
                if AXUIElementCopyAttributeValue(
                    sys_guard.as_ptr().cast_mut(),
                    attr_focused.as_ptr(),
                    &mut focused,
                ) != 0
                {
                    return None;
                }
                let focused_guard = CfGuard::from_owned(focused.cast())?;

                let mut range_val: *mut c_void = null_mut();
                if AXUIElementCopyAttributeValue(
                    focused_guard.as_ptr().cast_mut(),
                    attr_range.as_ptr(),
                    &mut range_val,
                ) != 0
                {
                    return None;
                }
                let range_guard = CfGuard::from_owned(range_val.cast())?;

                let mut bounds_val: *mut c_void = null_mut();
                if AXUIElementCopyParameterizedAttributeValue(
                    focused_guard.as_ptr().cast_mut(),
                    attr_bounds.as_ptr(),
                    range_guard.as_ptr(),
                    &mut bounds_val,
                ) != 0
                {
                    return None;
                }
                let bounds_guard = CfGuard::from_owned(bounds_val.cast())?;

                let mut rect = CgRect::default();
                if !ax_value_get_value(
                    bounds_guard.as_ptr(),
                    K_AX_VALUE_TYPE_CGRECT,
                    (&mut rect as *mut CgRect).cast(),
                ) {
                    return None;
                }
                rect
            };

            if !is_valid_ax_caret_size(rect.size.width, rect.size.height) {
                return None;
            }
            let (_, space) = snapshot_display_space();
            space
                .top_left_float_rect_to_phys(
                    rect.origin.x,
                    rect.origin.y,
                    rect.size.width.max(1.0),
                    rect.size.height,
                )
                .or_else(|| {
                    let l = rect.origin.x.round() as i32;
                    let t = rect.origin.y.round() as i32;
                    let w = rect.size.width.max(1.0).round() as i32;
                    let h = rect.size.height.max(1.0).round() as i32;
                    Some((l, t, l + w, t + h))
                })
        }

        fn is_fullscreen_app_active(&self) -> bool {
            let self_pid = std::process::id() as i32;
            let Some(pid) = frontmost_application_pid() else {
                return false;
            };
            if is_clipboardx_family_pid(pid, self_pid, current_companion_ui_pid()) {
                return false;
            }
            let (_, space) = snapshot_display_space();
            let frames_pts = space.all_frames_pts();
            query_ax_window_fullscreen(pid, &frames_pts)
                || query_cg_window_list_fullscreen(pid, &frames_pts)
        }

        fn register_hover_preview_window(&self) {
            capture_active_window_for_role(WindowRole::HoverPreview);
            // SAFETY: Runs on the main thread during GPUI window creation; clears native shadow
            // without changing window frame or triggering resize callbacks.
            unsafe {
                apply_transparent_popup_chrome_for_role(WindowRole::HoverPreview);
            }
        }

        fn reset_hover_preview_window(&self) {
            global_window_roles().unregister(WindowRole::HoverPreview);
            global_window_chrome().set_hover_card_rect_phys(None);
        }

        fn register_tray_popup_window(&self) {
            capture_active_window_for_role(WindowRole::TrayMenu);
            // SAFETY: Runs on the main thread during GPUI window creation; clears native shadow
            // without changing window frame or triggering resize callbacks.
            unsafe {
                apply_transparent_popup_chrome_for_role(WindowRole::TrayMenu);
            }
        }

        fn reset_tray_popup_window(&self) {
            global_window_roles().unregister(WindowRole::TrayMenu);
            global_window_chrome().set_tray_shadow_margin_phys(0);
            global_window_chrome().set_transient_popup_hit_rects_phys(None);
        }

        fn configure_transient_popup_window(
            &self,
            phys_anchor_x: i32,
            phys_anchor_y: i32,
            phys_visual_w: i32,
            phys_visual_h: i32,
            phys_shadow_margin: i32,
        ) {
            global_window_chrome().set_tray_shadow_margin_phys(phys_shadow_margin);
            global_window_chrome().set_transient_popup_hit_rects_phys(None);
            let _pool = AutoreleasePool::new();
            let Some(work) =
                monitor_work_area_at_phys(phys_anchor_x, phys_anchor_y).or_else(|| {
                    let (cx, cy) = cursor_screen_pos_phys()?;
                    monitor_work_area_at_phys(cx, cy)
                })
            else {
                return;
            };
            let (x, y) = compute_transient_popup_origin(
                phys_anchor_x,
                phys_anchor_y,
                phys_visual_w,
                phys_visual_h,
                work,
                phys_shadow_margin.max(8),
            );
            // SAFETY: Positions the registered tray/context menu `NSWindow` floating beside the
            // anchor with transparent GPUI-rendered shadows and native shadow disabled.
            unsafe {
                if let Some(win) = resolve_role_window(WindowRole::TrayMenu) {
                    msg_void1_isize(win, sel(c"setLevel:"), NS_FLOATING_WINDOW_LEVEL + 1);
                    msg_void1_usize(
                        win,
                        sel(c"setCollectionBehavior:"),
                        POPUP_VISIBLE_COLLECTION_BEHAVIOR,
                    );
                    apply_transparent_custom_shadow_chrome(win);
                    preserve_capture_protection_if_enabled(win);
                    let (ox, oy, ow, oh) = expand_bounds_by_margin(
                        x,
                        y,
                        phys_visual_w,
                        phys_visual_h,
                        phys_shadow_margin,
                    );
                    set_window_frame_phys(win, ox, oy, ow, oh);
                    order_panel_front_and_make_key(win);
                }
            }
        }

        fn place_transient_popup_exact(
            &self,
            phys_vis_x: i32,
            phys_vis_y: i32,
            phys_vis_w: i32,
            phys_vis_h: i32,
            phys_shadow_margin: i32,
            activate: bool,
            exclude_from_capture: bool,
        ) -> bool {
            global_window_chrome().set_tray_shadow_margin_phys(phys_shadow_margin);
            let _pool = AutoreleasePool::new();
            // SAFETY: Positions the registered transient popup (`ExternalContextPopupView` or
            // `ColorLoupePopupView`) at exact visual coordinates expanded by `phys_shadow_margin`,
            // disables native WindowServer shadows to prevent titled rim borders, and applies
            // optional `NSWindowSharingNone` screen-capture exclusion.
            unsafe {
                let Some(win) = resolve_role_window(WindowRole::TrayMenu) else {
                    return false;
                };
                msg_void1_isize(win, sel(c"setLevel:"), NS_FLOATING_WINDOW_LEVEL + 1);
                msg_void1_usize(
                    win,
                    sel(c"setCollectionBehavior:"),
                    POPUP_VISIBLE_COLLECTION_BEHAVIOR,
                );
                apply_transparent_custom_shadow_chrome(win);
                let effective_exclude = super::effective_macos_popup_capture_exclusion(
                    exclude_from_capture,
                    global_window_chrome().desired_capture_protection(),
                );
                let sharing = if effective_exclude {
                    NS_WINDOW_SHARING_NONE
                } else {
                    NS_WINDOW_SHARING_READ_ONLY
                };
                apply_window_sharing_type(win, sharing);
                let (ox, oy, ow, oh) = expand_bounds_by_margin(
                    phys_vis_x,
                    phys_vis_y,
                    phys_vis_w,
                    phys_vis_h,
                    phys_shadow_margin,
                );
                set_window_frame_phys(win, ox, oy, ow, oh);
                if activate {
                    order_panel_front_and_make_key(win);
                } else {
                    set_window_becomes_key_only_if_needed(win, true);
                    msg_void0(win, sel(c"orderFrontRegardless"));
                }
                exclude_from_capture
            }
        }

        fn position_hover_preview_popup(&self, placement: HoverPopupPlacement) -> bool {
            let Some(main_rect) = main_window_visual_rect_inner() else {
                return true;
            };
            let main_center = (
                main_rect.0 + (main_rect.2 - main_rect.0) / 2,
                main_rect.1 + (main_rect.3 - main_rect.1) / 2,
            );
            let work = monitor_work_area_at_phys(main_center.0, main_center.1)
                .unwrap_or((0, 0, 1920, 1080));
            let (_, on_left, card_rect) = compute_hover_popup_layout(main_rect, work, placement);
            global_window_chrome().set_hover_card_rect_phys(Some(card_rect));

            let (ox, oy, ow, oh) =
                compute_hover_popup_outer_frame_phys(card_rect, placement.phys_shadow_margin);

            let _pool = AutoreleasePool::new();
            // SAFETY: Sizes the hover preview `NSWindow` around `card_rect` expanded by its
            // transparent custom-shadow margin, disables native WindowServer shadows to eliminate
            // titled border rims, and orders the popup front without stealing main-panel focus.
            unsafe {
                if let Some(win) = resolve_role_window(WindowRole::HoverPreview) {
                    msg_void1_isize(win, sel(c"setLevel:"), NS_FLOATING_WINDOW_LEVEL + 1);
                    msg_void1_usize(
                        win,
                        sel(c"setCollectionBehavior:"),
                        popup_collection_behavior(true),
                    );
                    apply_transparent_custom_shadow_chrome(win);
                    preserve_capture_protection_if_enabled(win);
                    set_window_frame_phys(win, ox, oy, ow, oh);
                    msg_void0(win, sel(c"orderFrontRegardless"));
                }
            }
            on_left
        }

        fn hide_hover_preview_popup(&self) {
            restore_main_focus_from_hover_preview_inner();
            global_window_chrome().set_hover_card_rect_phys(None);
            let _pool = AutoreleasePool::new();
            // SAFETY: Switches cached hover preview `NSWindow` to hidden-state MoveToActiveSpace
            // behavior and orders it out without destroying its backing surface.
            unsafe {
                if let Some(win) = resolve_role_window(WindowRole::HoverPreview) {
                    msg_void1_usize(
                        win,
                        sel(c"setCollectionBehavior:"),
                        popup_collection_behavior(false),
                    );
                    msg_void1_ptr(win, sel(c"orderOut:"), null_mut());
                }
            }
        }

        fn activate_hover_preview_popup(&self) {
            if !self.is_own_process_foreground() {
                return;
            }
            let _pool = AutoreleasePool::new();
            // SAFETY: Makes the visible hover preview `NSWindow` key in-place for text selection.
            unsafe {
                if let Some(win) = resolve_role_window(WindowRole::HoverPreview)
                    && msg_bool0(win, sel(c"isVisible"))
                {
                    order_panel_front_and_make_key(win);
                }
            }
        }

        fn restore_main_window_focus_from_hover_preview(&self) {
            restore_main_focus_from_hover_preview_inner();
        }

        fn is_cursor_over_main_window(&self) -> Option<bool> {
            let (cx, cy) = cursor_screen_pos_phys()?;
            let _pool = AutoreleasePool::new();
            // SAFETY: Checks main `NSWindow` visibility and tests cursor against its interactive
            // rounded box (visual card bounds plus any active full-panel outward resize hit-slop).
            unsafe {
                let win = resolve_role_window(WindowRole::Main)?;
                if !msg_bool0(win, sel(c"isVisible")) {
                    return Some(false);
                }
                let visual_rect = main_window_visual_rect_phys(win);
                let (l, t, r, b) = visual_rect;
                let center_x = l + (r - l) / 2;
                let center_y = t + (b - t) / 2;
                let radius = main_window_corner_radius_phys_at(center_x, center_y);
                let slop = main_window_resize_hit_slop_phys_at(center_x, center_y);
                Some(
                    main_window_interactive_box(visual_rect, radius, slop)
                        .contains_point(cx, cy, true),
                )
            }
        }

        fn is_cursor_over_hover_preview(&self) -> Option<bool> {
            let (cx, cy) = cursor_screen_pos_phys()?;
            if let Some(rect) = global_window_chrome().hover_card_rect_phys() {
                return Some(point_in_rect(rect, cx, cy));
            }
            let _pool = AutoreleasePool::new();
            // SAFETY: Queries validated hover preview `NSWindow` frame when cached card rect is absent.
            unsafe {
                let win = resolve_role_window(WindowRole::HoverPreview)?;
                if !msg_bool0(win, sel(c"isVisible")) {
                    return Some(false);
                }
                let rect = window_frame_rect_phys(win);
                Some(point_in_rect(rect, cx, cy))
            }
        }

        fn is_cursor_over_tray_menu(&self) -> Option<bool> {
            let (cx, cy) = cursor_screen_pos_phys()?;
            let _pool = AutoreleasePool::new();
            // SAFETY: Queries validated tray/context menu `NSWindow` visibility and inner visual bounds.
            unsafe {
                let win = resolve_role_window(WindowRole::TrayMenu)?;
                if !msg_bool0(win, sel(c"isVisible")) {
                    return Some(false);
                }
                if let Some(hit) =
                    global_window_chrome().is_point_in_transient_popup_hit_rects(cx, cy)
                {
                    return Some(hit);
                }
                let outer = window_frame_rect_phys(win);
                let margin = global_window_chrome().tray_shadow_margin_phys();
                let inner = inset_rect_by_margin(outer, margin);
                Some(point_in_rect(inner, cx, cy))
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl WindowFocusBackend for MacosWindowFocusBackend {
    fn query_active_window_info(&self) -> ActiveWindowInfo {
        ActiveWindowInfo::default()
    }

    fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
        None
    }

    fn restore_foreground_window(
        &self,
        _token: ForegroundWindowToken,
    ) -> Result<(), PlatformError> {
        Ok(())
    }

    fn is_foreground_window(&self, _token: ForegroundWindowToken) -> bool {
        false
    }

    fn is_own_process_foreground(&self) -> bool {
        false
    }

    fn set_companion_ui_pid(&self, pid: Option<u32>) {
        let stored = pid.and_then(|v| i32::try_from(v).ok()).unwrap_or(0);
        COMPANION_UI_PID.store(stored, Ordering::Release);
    }

    fn list_running_desktop_apps(&self) -> Vec<String> {
        Vec::new()
    }

    fn foreground_caret_screen_rect(&self) -> Option<ScreenRect> {
        None
    }

    fn register_hover_preview_window(&self) {}

    fn reset_hover_preview_window(&self) {
        cbx_model::global_window_roles().unregister(cbx_model::WindowRole::HoverPreview);
        cbx_model::global_window_chrome().set_hover_card_rect_phys(None);
    }

    fn register_tray_popup_window(&self) {}

    fn reset_tray_popup_window(&self) {
        cbx_model::global_window_roles().unregister(cbx_model::WindowRole::TrayMenu);
        cbx_model::global_window_chrome().set_tray_shadow_margin_phys(0);
        cbx_model::global_window_chrome().set_transient_popup_hit_rects_phys(None);
    }

    fn configure_transient_popup_window(
        &self,
        _phys_anchor_x: i32,
        _phys_anchor_y: i32,
        _phys_visual_w: i32,
        _phys_visual_h: i32,
        phys_shadow_margin: i32,
    ) {
        cbx_model::global_window_chrome().set_tray_shadow_margin_phys(phys_shadow_margin);
    }

    fn position_hover_preview_popup(&self, _placement: HoverPopupPlacement) -> bool {
        true
    }

    fn hide_hover_preview_popup(&self) {
        cbx_model::global_window_chrome().set_hover_card_rect_phys(None);
    }

    fn activate_hover_preview_popup(&self) {}

    fn restore_main_window_focus_from_hover_preview(&self) {}

    fn is_cursor_over_main_window(&self) -> Option<bool> {
        None
    }

    fn is_cursor_over_hover_preview(&self) -> Option<bool> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caret_bounds_validator_rejects_degenerate_and_oversized_boxes() {
        assert!(is_valid_ax_caret_size(2.0, 18.0));
        assert!(is_valid_ax_caret_size(0.0, 16.0));
        assert!(!is_valid_ax_caret_size(2.0, 0.0));
        assert!(!is_valid_ax_caret_size(-1.0, 18.0));
        assert!(!is_valid_ax_caret_size(250.0, 18.0));
        assert!(!is_valid_ax_caret_size(2.0, 500.0));
        assert!(!is_valid_ax_caret_size(f64::NAN, 18.0));
    }

    #[test]
    fn popup_collection_behavior_and_custom_shadow_outer_frame_remain_consistent() {
        let vis = popup_collection_behavior(true);
        let hid = popup_collection_behavior(false);
        assert_ne!(vis, hid);
        assert_eq!(vis & NS_WINDOW_COLLECTION_BEHAVIOR_MOVE_TO_ACTIVE_SPACE, 0);
        assert_eq!(hid & NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES, 0);
        assert!(!macos_popup_uses_native_window_shadow());
        assert_eq!(
            compute_hover_popup_outer_frame_phys((200, 120, 480, 320), 28),
            (172, 92, 336, 256)
        );
    }

    #[test]
    fn counterexample_nonactivating_panel_holding_key_window_blocks_premature_cmd_v_paste() {
        let self_pid = 9001;
        let editor_pid = 4242;

        // Exact macOS capsule click failure scenario: `NSWorkspace.frontmostApplication` still
        // reports `editor_pid`, while ClipboardX's shrinking `NSPanel` holds `[NSApp keyWindow]`
        // or Accessibility keyboard focus.
        assert!(!is_macos_target_ready_for_paste(
            true,
            Some(editor_pid),
            Some(editor_pid),
            self_pid,
            editor_pid,
        ));
        assert!(!is_macos_target_ready_for_paste(
            false,
            Some(editor_pid),
            Some(self_pid),
            self_pid,
            editor_pid,
        ));

        // Once `relinquish_own_window_focus` resigns keyWindow and Accessibility focus leaves
        // `self_pid`, paste emission proceeds cleanly.
        assert!(is_macos_target_ready_for_paste(
            false,
            Some(editor_pid),
            Some(editor_pid),
            self_pid,
            editor_pid,
        ));
        assert!(is_macos_target_ready_for_paste(
            false,
            Some(editor_pid),
            None,
            self_pid,
            editor_pid,
        ));
    }

    #[test]
    fn counterexample_macos_hover_preview_disables_native_shadow_and_expands_frame() {
        // Reproduces the macOS titled-popup 1px black rim border bug: enabling native WindowServer
        // shadows on GPUI's `NSWindowStyleMask::Titled` PopUp produced a visible dark outline.
        assert!(!macos_popup_uses_native_window_shadow());
        let card = (320, 180, 620, 420);
        let (ox, oy, ow, oh) = compute_hover_popup_outer_frame_phys(card, 28);
        assert_eq!((ox, oy, ow, oh), (292, 152, 356, 296));
    }

    #[test]
    fn property_hover_popup_outer_frame_insets_symmetrically_back_to_card_rect() {
        for margin in [0_i32, 14, 21, 28, 42] {
            for (l, t, w, h) in [
                (-1600, 80, 320, 220),
                (0, 0, 240, 160),
                (960, 420, 440, 520),
                (2560, -240, 300, 260),
            ] {
                let card = (l, t, l + w, t + h);
                let (ox, oy, ow, oh) = compute_hover_popup_outer_frame_phys(card, margin);
                let inset = cbx_model::inset_visual_rect_by_shadow_margin(
                    (ox, oy, ox + ow, oy + oh),
                    margin,
                );
                assert_eq!(inset, card);
            }
        }
    }

    #[test]
    fn counterexample_macos_restore_fails_fast_and_tray_reset_clears_shadow_margin() {
        assert!(matches!(
            validate_macos_restore_outcome(ForegroundWindowToken(0), true, true),
            Err(PlatformError::Window(_))
        ));
        assert!(matches!(
            validate_macos_restore_outcome(ForegroundWindowToken(-42), true, true),
            Err(PlatformError::Window(_))
        ));
        assert!(matches!(
            validate_macos_restore_outcome(ForegroundWindowToken(1234), false, false),
            Err(PlatformError::Window(_))
        ));
        assert!(matches!(
            validate_macos_restore_outcome(ForegroundWindowToken(1234), true, false),
            Err(PlatformError::Window(_))
        ));
        assert_eq!(
            validate_macos_restore_outcome(ForegroundWindowToken(1234), true, true),
            Ok(())
        );

        let backend = MacosWindowFocusBackend::new();
        cbx_model::global_window_chrome().set_tray_shadow_margin_phys(28);
        assert_eq!(
            cbx_model::global_window_chrome().tray_shadow_margin_phys(),
            28
        );
        backend.reset_tray_popup_window();
        assert_eq!(
            cbx_model::global_window_chrome().tray_shadow_margin_phys(),
            0
        );
    }

    #[test]
    fn property_macos_restore_outcome_only_succeeds_for_positive_found_and_activated_pid() {
        for raw_pid in [-1_isize, 0, 1, 42, 99_999] {
            for app_found in [false, true] {
                for activated in [false, true] {
                    let res = validate_macos_restore_outcome(
                        ForegroundWindowToken(raw_pid),
                        app_found,
                        activated,
                    );
                    let expected_ok = raw_pid > 0 && app_found && activated;
                    assert_eq!(res.is_ok(), expected_ok);
                    if !expected_ok {
                        assert!(matches!(res, Err(PlatformError::Window(_))));
                    }
                }
            }
        }
    }

    #[test]
    fn counterexample_companion_ui_worker_pid_is_treated_as_own_process_for_paste_readiness() {
        let daemon_pid = 1001;
        let ui_worker_pid = 1002;
        let editor_pid = 2000;

        let backend = MacosWindowFocusBackend::new();
        backend.set_companion_ui_pid(Some(ui_worker_pid as u32));
        assert_eq!(current_companion_ui_pid(), Some(ui_worker_pid));
        backend.set_companion_ui_pid(None);
        assert_eq!(current_companion_ui_pid(), None);

        assert!(is_clipboardx_family_pid(
            ui_worker_pid,
            daemon_pid,
            Some(ui_worker_pid)
        ));
        assert!(!is_clipboardx_family_pid(
            editor_pid,
            daemon_pid,
            Some(ui_worker_pid)
        ));

        // Never paste into the spawned ephemeral UI worker or while AX focus stays on it.
        assert!(!is_macos_target_ready_for_paste_with_companion(
            false,
            Some(ui_worker_pid),
            Some(ui_worker_pid),
            daemon_pid,
            Some(ui_worker_pid),
            ui_worker_pid,
        ));
        assert!(!is_macos_target_ready_for_paste_with_companion(
            false,
            Some(editor_pid),
            Some(ui_worker_pid),
            daemon_pid,
            Some(ui_worker_pid),
            editor_pid,
        ));
        assert!(is_macos_target_ready_for_paste_with_companion(
            false,
            Some(editor_pid),
            Some(editor_pid),
            daemon_pid,
            Some(ui_worker_pid),
            editor_pid,
        ));
    }

    #[test]
    fn counterexample_second_pin_sticker_is_selected_even_when_first_sticker_is_still_key() {
        let existing = [0x1001];
        // Older sticker 0x1001 still reports as keyWindow while newly opened 0x2002 is visible.
        let picked = select_next_pin_sticker_handle(Some(0x1001), &[0x2002, 0x1001], &existing);
        assert_eq!(picked, Some(0x2002));
        assert!(effective_macos_popup_capture_exclusion(false, true));
        assert!(!effective_macos_popup_capture_exclusion(false, false));
    }

    #[test]
    fn property_pin_sticker_selection_prefers_unregistered_handles_and_never_returns_zero() {
        for key in [None, Some(0), Some(0x10), Some(0x20), Some(0x30)] {
            for existing in [&[][..], &[0x10][..], &[0x10, 0x20][..]] {
                let visible = [0x30, 0x20, 0x10, 0];
                let picked = select_next_pin_sticker_handle(key, &visible, existing);
                assert_ne!(picked, Some(0));
                if let Some(k) = key
                    && k != 0
                    && !existing.contains(&k)
                {
                    assert_eq!(picked, Some(k));
                } else {
                    assert_eq!(picked, Some(0x30));
                }
            }
        }
    }
}
