//! AppKit `NSApplication`, `NSWorkspace`, `NSWindow` role management, heterogeneous multi-display
//! `NSScreen` coordinate mapping, and `NSPasteboard` / `NSBitmapImageRep` FFI helpers.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::ffi::cocoa_display::{
    CocoaMultiDisplaySpace, CocoaScreenMetrics, cocoa_rect_to_top_left, sanitize_backing_scale,
    top_left_to_cocoa_origin,
};
use cbx_domain::{ScreenPoint, ScreenRect, SoundCue, WindowRole, select_work_area_for_point};
use cbx_platform_shared::{
    NativeWindowHandle, expand_visual_bounds_by_shadow_margin, global_window_chrome,
    global_window_roles, inset_visual_rect_by_shadow_margin,
};
use cbx_platform_shared::{sound_cue_wav_bytes, try_acquire_global_audio_cue_slot};

use super::ax_cg::{CGDisplayBounds, CGMainDisplayID};
use super::objc::{
    AutoreleasePool, CgPoint, CgRect, CgSize, cls, msg_bool0, msg_bool1_isize, msg_bool1_ptr,
    msg_f64_0, msg_init_rgba_bitmap_rep, msg_init_with_size, msg_isize0, msg_point0, msg_ptr0,
    msg_ptr1_ptr, msg_ptr1_usize, msg_rect0, msg_usize0, msg_void_set_frame, msg_void0,
    msg_void1_bool, msg_void1_isize, msg_void1_point, msg_void1_ptr, msg_void1_size,
    msg_void1_usize, rust_to_nsstring, sel, slice_to_nsdata,
};
pub(crate) use super::pasteboard::{
    MacosPasteboardReadResult, clear_general_pasteboard, convert_tiff_to_png_with_dims,
    general_pasteboard_change_count, query_general_pasteboard_access_behavior,
    read_general_pasteboard_types, read_pasteboard_raw, write_pasteboard_batch,
    write_pasteboard_payload,
};

#[repr(C)]
struct DispatchQueueOpaque {
    _private: [u8; 0],
}

#[cfg_attr(target_vendor = "apple", link(name = "AppKit", kind = "framework"))]
unsafe extern "C" {
    static NSApp: *mut c_void;
}

unsafe extern "C" {
    static _dispatch_main_q: DispatchQueueOpaque;
    fn dispatch_async_f(
        queue: *const DispatchQueueOpaque,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
    fn dispatch_time(when: u64, delta: i64) -> u64;
    fn dispatch_after_f(
        when: u64,
        queue: *const DispatchQueueOpaque,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
}

/// Returns `true` when the calling thread is AppKit's main thread.
pub(crate) fn is_main_thread() -> bool {
    // SAFETY: `+[NSThread isMainThread]` is thread-safe and callable from any thread.
    unsafe { msg_bool0(cls(c"NSThread"), sel(c"isMainThread")) }
}

/// Returns `true` when AppKit's main runloop is actively pumping (`[NSApp isRunning]`), without
/// lazily allocating `NSApplication` off the main thread.
pub(crate) fn is_appkit_main_runloop_active() -> bool {
    // SAFETY: Reads the global `NSApp` pointer directly without calling `+sharedApplication`,
    // querying `isRunning` only when `NSApp` has already been initialized on the main thread.
    unsafe { !NSApp.is_null() && msg_bool0(NSApp, sel(c"isRunning")) }
}

/// Schedules a non-reentrant callback on the macOS main GCD queue so AppKit modal tracking loops
/// execute after active GPUI `App` borrows have been released.
pub(crate) fn dispatch_main_async(context: *mut c_void, work: unsafe extern "C" fn(*mut c_void)) {
    // SAFETY: `_dispatch_main_q` is the process-lifetime libdispatch main queue singleton;
    // `dispatch_async_f` invokes `work(context)` asynchronously on the main thread.
    unsafe {
        dispatch_async_f(&raw const _dispatch_main_q, context, work);
    }
}

/// Budget for a background thread waiting on an AppKit main-thread handoff.
pub(crate) const MAIN_THREAD_SYNC_HANDOFF_TIMEOUT: Duration = Duration::from_millis(500);

/// Runs `f` inline on the main thread, or
/// asynchronously enqueues it onto `_dispatch_main_q` and waits up to `timeout`. Returns `None`
/// when the main thread did not complete the job within the budget, so a background paste/focus
/// worker can never deadlock forever behind a main thread that is joining it or blocked in a
/// modal loop.
pub(crate) fn run_on_main_thread_sync_bounded<R, F>(timeout: Duration, f: F) -> Option<R>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    if is_main_thread() {
        let _pool = AutoreleasePool::new();
        return Some(f());
    }
    run_main_thread_handoff_bounded(timeout, f, |token| {
        dispatch_main_async(token as *mut c_void, execute_main_thread_handoff_job);
    })
}

/// Core of [`run_on_main_thread_sync_bounded`] with the "post to the main queue" step injected so
/// the job-table lock discipline is testable without a live AppKit run loop.
///
/// The job is published in the table under a short-lived lock that is released BEFORE the main
/// thread can run the trampoline: the trampoline takes the same lock, so holding it while waiting
/// would stall the main thread for the whole budget and make every handoff time out.
fn run_main_thread_handoff_bounded<R, F>(
    timeout: Duration,
    f: F,
    post_to_main: impl FnOnce(usize),
) -> Option<R>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    let token = NEXT_MAIN_THREAD_HANDOFF_JOB_ID.fetch_add(1, Ordering::AcqRel);
    let result = super::objc_abi::run_main_queue_handoff_bounded(timeout, f, |job| {
        let mut jobs = main_thread_handoff_jobs()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        jobs.insert(token, job);
        drop(jobs);
        post_to_main(token);
    });
    // When the main thread never ran the job, reclaim the table entry here. When it is running
    // right now it removes the entry itself and this is a no-op.
    if let Ok(mut jobs) = main_thread_handoff_jobs().lock() {
        jobs.remove(&token);
    }
    result
}

/// Type-erased main-thread handoff job stored in the job table until the main queue runs it.
trait MainThreadHandoffExecutable: Send + Sync {
    fn execute_on_main_thread(&self);
}

impl<F, R> MainThreadHandoffExecutable for super::objc_abi::MainQueueHandoffJob<F, R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    fn execute_on_main_thread(&self) {
        self.execute_on_main(|op| {
            let _pool = AutoreleasePool::new();
            op()
        });
    }
}

type MainThreadHandoffAny = std::sync::Arc<dyn MainThreadHandoffExecutable>;
static MAIN_THREAD_HANDOFF_JOBS: std::sync::OnceLock<
    Mutex<std::collections::HashMap<usize, MainThreadHandoffAny>>,
> = std::sync::OnceLock::new();
static NEXT_MAIN_THREAD_HANDOFF_JOB_ID: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(1);

fn main_thread_handoff_jobs()
-> &'static Mutex<std::collections::HashMap<usize, MainThreadHandoffAny>> {
    MAIN_THREAD_HANDOFF_JOBS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

unsafe extern "C" fn execute_main_thread_handoff_job(raw_ctx: *mut c_void) {
    let token = raw_ctx as usize;
    let job = main_thread_handoff_jobs()
        .lock()
        .ok()
        .and_then(|mut jobs| jobs.remove(&token));
    let Some(job) = job else {
        return;
    };
    job.execute_on_main_thread();
}

pub(crate) const NS_NORMAL_WINDOW_LEVEL: isize = 0;
pub(crate) const NS_FLOATING_WINDOW_LEVEL: isize = 3;
pub(crate) const NS_APPLICATION_ACTIVATION_POLICY_REGULAR: isize = 0;
pub(crate) const NS_APPLICATION_ACTIVATE_ALL_WINDOWS: usize = 1 << 0;
pub(crate) const NS_APPLICATION_ACTIVATE_IGNORING_OTHER_APPS: usize = 1 << 1;

static OWN_PANEL_HOLDS_KEY: AtomicBool = AtomicBool::new(false);

/// Records whether any ClipboardX `NSPanel` / `NSWindow` currently holds AppKit `keyWindow` focus.
///
/// On macOS, a `NonactivatingPanel` (`WindowKind::PopUp`) can hold `[NSApp keyWindow]` keyboard
/// routing while `[NSWorkspace frontmostApplication]` still reports the underlying external editor
/// PID; tracking key-window ownership explicitly ensures synthetic `Cmd+V` paste never fires into
/// ClipboardX's own shrinking capsule panel.
pub(crate) fn set_own_panel_holds_key(holds_key: bool) {
    OWN_PANEL_HOLDS_KEY.store(holds_key, Ordering::Release);
}

pub(crate) fn own_panel_holds_key() -> bool {
    let _pool = AutoreleasePool::new();
    // SAFETY: Only query AppKit windows on the main thread. The paste worker reads the cache.
    let observed = unsafe {
        if is_main_thread() {
            let app = shared_application();
            let key = msg_ptr0(app, sel(c"keyWindow"));
            let holds = if key.is_null() {
                false
            } else {
                let is_key = msg_bool0(key, sel(c"isKeyWindow"));
                let is_vis = msg_bool0(key, sel(c"isVisible"));
                let style = msg_usize0(key, sel(c"styleMask"));
                let roles = global_window_roles();
                let key_addr = key as usize;
                let registered_role = roles.get(WindowRole::Main) == key_addr
                    || roles.get(WindowRole::HoverPreview) == key_addr
                    || roles.active_transient_popup() == key_addr;
                is_own_visible_panel_key_with_role(is_key, is_vis, style, registered_role)
            };
            Some(holds)
        } else {
            None
        }
    };
    resolve_panel_key_focus(&OWN_PANEL_HOLDS_KEY, observed)
}

const fn is_own_visible_panel_key_with_role(
    is_key: bool,
    is_visible: bool,
    style: usize,
    registered_role: bool,
) -> bool {
    is_key && is_visible && (registered_role || is_main_panel_style(style))
}

/// Raises `win` to the front of its assigned window level and grants AppKit `keyWindow` focus
/// without requiring process activation, preventing `makeKeyAndOrderFront:` from ordering a
/// nonactivating panel behind an overlapping frontmost external window.
pub(crate) unsafe fn order_panel_front_and_make_key(win: *mut c_void) {
    if win.is_null() {
        return;
    }
    // SAFETY: Caller verified `win` is a live ClipboardX `NSPanel` / `NSWindow`.
    unsafe {
        set_window_becomes_key_only_if_needed(win, false);
        msg_void0(win, sel(c"orderFrontRegardless"));
        msg_void0(win, sel(c"makeKeyWindow"));
    }
    set_own_panel_holds_key(true);
}

fn resolve_panel_key_focus(cache: &AtomicBool, observed: Option<bool>) -> bool {
    if let Some(holds_key) = observed {
        cache.store(holds_key, Ordering::Release);
        holds_key
    } else {
        cache.load(Ordering::Acquire)
    }
}

const NS_APPLICATION_ACTIVATION_POLICY_ACCESSORY: isize = 1;
pub(crate) const NS_WINDOW_SHARING_NONE: usize = 0;
pub(crate) const NS_WINDOW_SHARING_READ_ONLY: usize = 1;

pub(crate) unsafe fn shared_application() -> *mut c_void {
    // SAFETY: Queries `[NSApplication sharedApplication]`.
    unsafe { msg_ptr0(cls(c"NSApplication"), sel(c"sharedApplication")) }
}

pub(crate) unsafe fn shared_workspace() -> *mut c_void {
    // SAFETY: Queries `[NSWorkspace sharedWorkspace]`.
    unsafe { msg_ptr0(cls(c"NSWorkspace"), sel(c"sharedWorkspace")) }
}

/// Keeps ClipboardX in `NSApplicationActivationPolicyAccessory` (`1`) so it lives cleanly
/// in the macOS menu bar without leaving an unresponsive Dock icon when windows hide.
pub(crate) unsafe fn ensure_accessory_activation_policy() {
    // SAFETY: Queries and updates `NSApplication.activationPolicy` on the running app instance.
    unsafe {
        let app = shared_application();
        if !app.is_null()
            && msg_isize0(app, sel(c"activationPolicy"))
                != NS_APPLICATION_ACTIVATION_POLICY_ACCESSORY
        {
            let _ = msg_bool1_isize(
                app,
                sel(c"setActivationPolicy:"),
                NS_APPLICATION_ACTIVATION_POLICY_ACCESSORY,
            );
        }
    }
}

pub(crate) unsafe fn is_nswindow_live(ptr: *mut c_void) -> bool {
    if ptr.is_null() {
        return false;
    }
    // SAFETY: Verifies `ptr` is still present in `[NSApp windows]` before messaging it.
    unsafe {
        let app = shared_application();
        let windows = msg_ptr0(app, sel(c"windows"));
        let count = msg_usize0(windows, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        for i in 0..count {
            if msg_ptr1_usize(windows, obj_at, i) == ptr {
                return true;
            }
        }
        false
    }
}

pub(crate) unsafe fn apply_window_sharing_type(win: *mut c_void, sharing_type: usize) {
    if win.is_null() {
        return;
    }
    // SAFETY: Caller verified `win` is a live `NSWindow*`; `setSharingType:` accepts `NSWindowSharingType`.
    unsafe {
        msg_void1_usize(win, sel(c"setSharingType:"), sharing_type);
    }
}

pub(crate) unsafe fn preserve_capture_protection_if_enabled(win: *mut c_void) {
    if global_window_chrome().desired_capture_protection() {
        // SAFETY: Caller verified `win` is a live `NSWindow*`.
        unsafe {
            apply_window_sharing_type(win, NS_WINDOW_SHARING_NONE);
        }
    }
}

/// Applies screen-capture protection (`NSWindowSharingNone` vs `NSWindowSharingReadOnly`) to
/// every live registered ClipboardX window (main panel, hover preview, tray/context popups,
/// pin stickers, freeze curtain).
pub(crate) unsafe fn apply_capture_protection_to_all_windows(
    enabled: bool,
    sharing_type: usize,
) -> bool {
    global_window_chrome().set_desired_capture_protection(enabled);
    let _pool = AutoreleasePool::new();
    let roles = global_window_roles();
    roles.prune_pin_stickers(|h| {
        // SAFETY: Validates cached sticker `NSWindow*` against `[NSApp windows]`.
        unsafe { is_nswindow_live(h as *mut c_void) }
    });
    let mut targets: Vec<*mut c_void> = roles
        .all_registered_handles()
        .into_iter()
        .map(|h| h as *mut c_void)
        .collect();
    // SAFETY: Resolves the fallback main window inside an active
    // autorelease pool before updating `sharingType` on every live `NSWindow*`.
    unsafe {
        if let Some(main_win) = resolve_role_window(WindowRole::Main)
            && !targets.contains(&main_win)
        {
            targets.insert(0, main_win);
        }
        let app = shared_application();
        if !app.is_null() {
            let main_win = msg_ptr0(app, sel(c"mainWindow"));
            if !main_win.is_null()
                && !roles.is_reserved_for_other_role(main_win as usize, WindowRole::Main)
                && !targets.contains(&main_win)
            {
                targets.push(main_win);
            }
        }
        let mut any_applied = false;
        for win in targets {
            if is_nswindow_live(win) {
                apply_window_sharing_type(win, sharing_type);
                any_applied = true;
            }
        }
        any_applied
    }
}

/// Applies floating transparent chrome, multi-Space visibility, and screen-capture protection
/// idempotently across every live registered pin-sticker window.
pub(crate) unsafe fn configure_all_live_pin_stickers(visible_collection_behavior: usize) {
    let roles = global_window_roles();
    roles.prune_pin_stickers(|h| {
        // SAFETY: Validates cached sticker `NSWindow*` against `[NSApp windows]`.
        unsafe { is_nswindow_live(h as *mut c_void) }
    });
    // SAFETY: Iterates only validated live pin-sticker `NSWindow*` handles on the main thread.
    unsafe {
        for raw in roles.pin_stickers() {
            let win = raw as *mut c_void;
            if !is_nswindow_live(win) {
                continue;
            }
            apply_transparent_custom_shadow_chrome(win);
            msg_void1_isize(win, sel(c"setLevel:"), NS_FLOATING_WINDOW_LEVEL);
            msg_void1_usize(
                win,
                sel(c"setCollectionBehavior:"),
                visible_collection_behavior,
            );
            preserve_capture_protection_if_enabled(win);
        }
    }
}

// GPUI creates the ClipboardX main window as a nonactivating NSPanel.
const NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL: usize = 1 << 7;

pub(crate) const fn is_main_panel_style(style: usize) -> bool {
    style & NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL != 0
}

static VIEW_TO_WINDOW_MAP: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

unsafe fn view_tree_contains(root_view: *mut c_void, target_view: *mut c_void, depth: u8) -> bool {
    if root_view.is_null() || target_view.is_null() {
        return false;
    }
    if root_view == target_view {
        return true;
    }
    if depth >= 6 {
        return false;
    }
    // SAFETY: `root_view` is a live `NSView*` obtained from a live `[NSApp windows]` entry.
    unsafe {
        let subviews = msg_ptr0(root_view, sel(c"subviews"));
        if subviews.is_null() {
            return false;
        }
        let count = msg_usize0(subviews, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        for i in 0..count {
            let child = msg_ptr1_usize(subviews, obj_at, i);
            if view_tree_contains(child, target_view, depth + 1) {
                return true;
            }
        }
        false
    }
}

unsafe fn find_live_nswindow_for_nsview(ns_view: *mut c_void) -> Option<*mut c_void> {
    if ns_view.is_null() || !is_appkit_main_runloop_active() {
        return None;
    }
    // SAFETY: Iterates only live `[NSApp windows]` entries and matches `ns_view` by pointer
    // address equality without sending Objective-C messages directly to `ns_view`.
    unsafe {
        let app = shared_application();
        if app.is_null() {
            return None;
        }
        let windows = msg_ptr0(app, sel(c"windows"));
        if windows.is_null() {
            return None;
        }
        let count = msg_usize0(windows, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        let content_sel = sel(c"contentView");
        for i in (0..count).rev() {
            let win = msg_ptr1_usize(windows, obj_at, i);
            if win.is_null() {
                continue;
            }
            if win == ns_view {
                return Some(win);
            }
            let content = msg_ptr0(win, content_sel);
            if view_tree_contains(content, ns_view, 0) {
                return Some(win);
            }
        }
        None
    }
}

/// Deterministically binds an explicit `NativeWindowHandle::AppKitNsView` to `role`, resolving its
/// owning `NSWindow*` via `[NSApp windows]` and recording the view-to-window mapping so CAS unbind
/// never dereferences post-close `NSView*` pointers.
pub(crate) fn bind_role_handle(
    role: WindowRole,
    handle: NativeWindowHandle,
) -> Option<*mut c_void> {
    let NativeWindowHandle::AppKitNsView(nz) = handle else {
        return None;
    };
    let view_addr = nz.get();
    let _pool = AutoreleasePool::new();
    // SAFETY: `find_live_nswindow_for_nsview` only messages live `[NSApp windows]` objects.
    let live_win = unsafe { find_live_nswindow_for_nsview(view_addr as *mut c_void) };
    let reg_token = live_win.map_or(view_addr, |w| w as usize);
    if let Ok(mut map) = VIEW_TO_WINDOW_MAP.lock() {
        map.retain(|&(v, _)| v != view_addr);
        if map.len() >= 64 {
            map.remove(0);
        }
        map.push((view_addr, reg_token));
    }
    let roles = global_window_roles();
    if role == WindowRole::PinSticker && live_win.is_some() {
        roles.register_with_liveness(role, reg_token, |h| {
            // SAFETY: Validates cached sticker `NSWindow*` against `[NSApp windows]`.
            unsafe { is_nswindow_live(h as *mut c_void) }
        });
    } else {
        roles.register(role, reg_token);
    }
    if let Some(win) = live_win {
        // SAFETY: `win` was resolved from `[NSApp windows]` inside an active autorelease pool.
        unsafe {
            preserve_capture_protection_if_enabled(win);
        }
    }
    live_win
}

/// Conditionally unbinds `role` using pure integer lookup (zero Objective-C messaging on `expected`).
pub(crate) fn unbind_role_handle(role: WindowRole, expected: Option<NativeWindowHandle>) -> bool {
    let exp_token = match expected {
        None => None,
        Some(NativeWindowHandle::AppKitNsView(nz)) => {
            let v = nz.get();
            let mapped = VIEW_TO_WINDOW_MAP
                .lock()
                .ok()
                .and_then(|mut map| {
                    map.iter()
                        .position(|&(k, _)| k == v)
                        .map(|idx| map.swap_remove(idx).1)
                })
                .unwrap_or(v);
            Some(mapped)
        }
        Some(_) => return false,
    };
    global_window_roles().unbind_role(role, exp_token)
}

pub(crate) unsafe fn resolve_role_window(role: WindowRole) -> Option<*mut c_void> {
    let roles = global_window_roles();
    let raw = if role.is_transient_popup() {
        roles.active_transient_popup()
    } else {
        roles.get(role)
    };
    if raw == 0 {
        return None;
    }
    let ptr = raw as *mut c_void;
    // SAFETY: Verifies `ptr` is still live inside `[NSApp windows]` before returning it.
    if unsafe { is_nswindow_live(ptr) } {
        Some(ptr)
    } else {
        if is_appkit_main_runloop_active() {
            roles.unregister_handle(raw);
        }
        None
    }
}

fn primary_display_height_pts() -> f64 {
    // SAFETY: `CGMainDisplayID` and `CGDisplayBounds` are read-only CoreGraphics queries.
    let bounds = unsafe { CGDisplayBounds(CGMainDisplayID()) };
    if bounds.size.height > 1.0 {
        bounds.size.height
    } else {
        1080.0
    }
}

/// Snapshots `(primary_height_pts, CocoaMultiDisplaySpace)` across all active `NSScreen` displays
/// on the AppKit main thread, with a short 250ms cache to avoid per-call NSScreen enumeration.
pub(crate) fn snapshot_display_space() -> (f64, CocoaMultiDisplaySpace) {
    static CACHE: Mutex<Option<(Instant, f64, CocoaMultiDisplaySpace)>> = Mutex::new(None);
    if let Ok(guard) = CACHE.lock()
        && let Some((at, primary_h, space)) = guard.as_ref()
        && at.elapsed() < Duration::from_millis(250)
    {
        return (*primary_h, space.clone());
    }
    let fresh = if is_appkit_main_runloop_active() {
        match run_on_main_thread_sync_bounded(
            MAIN_THREAD_SYNC_HANDOFF_TIMEOUT,
            snapshot_display_space_on_main_thread,
        ) {
            Some(space) => space,
            None => {
                // Main thread did not service the handoff within budget (e.g. blocked joining a
                // background worker or in a modal loop). Never call NSScreen off the main thread:
                // prefer the last cached snapshot, else a CoreGraphics primary-display fallback.
                if let Ok(guard) = CACHE.lock()
                    && let Some((_, primary_h, space)) = guard.as_ref()
                {
                    return (*primary_h, space.clone());
                }
                tracing::warn!(
                    "macOS main-thread display snapshot timed out; using CoreGraphics fallback"
                );
                let primary_h = primary_display_height_pts();
                (primary_h, CocoaMultiDisplaySpace::default())
            }
        }
    } else {
        // Headless tests and early startup have no pumping AppKit main runloop; dispatch_sync
        // would deadlock behind the test harness waiting for this thread.
        snapshot_display_space_on_main_thread()
    };
    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some((Instant::now(), fresh.0, fresh.1.clone()));
    }
    fresh
}

fn snapshot_display_space_on_main_thread() -> (f64, CocoaMultiDisplaySpace) {
    let _pool = AutoreleasePool::new();
    let mut primary_h = primary_display_height_pts();
    let mut raw_screens = Vec::new();

    // SAFETY: Enumerates `[NSScreen screens]` and reads `frame`, `visibleFrame`, and
    // `backingScaleFactor` for each screen within an active autorelease pool.
    unsafe {
        let screens = msg_ptr0(cls(c"NSScreen"), sel(c"screens"));
        let count = msg_usize0(screens, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        let frame_sel = sel(c"frame");
        let vis_sel = sel(c"visibleFrame");
        let scale_sel = sel(c"backingScaleFactor");

        if count > 0 {
            let first = msg_ptr1_usize(screens, obj_at, 0);
            if !first.is_null() {
                let first_frame = msg_rect0(first, frame_sel);
                if first_frame.size.height > 1.0 {
                    primary_h = first_frame.size.height;
                }
            }
        }

        for i in 0..count {
            let scr = msg_ptr1_usize(screens, obj_at, i);
            if scr.is_null() {
                continue;
            }
            let frame = msg_rect0(scr, frame_sel);
            if frame.size.width <= 1.0 || frame.size.height <= 1.0 {
                continue;
            }
            let vf = msg_rect0(scr, vis_sel);
            let visible = if vf.size.width > 1.0 && vf.size.height > 1.0 {
                vf
            } else {
                frame
            };
            let backing_scale = sanitize_backing_scale(msg_f64_0(scr, scale_sel));
            raw_screens.push(CocoaScreenMetrics::from_cocoa_frames(
                primary_h,
                (
                    frame.origin.x,
                    frame.origin.y,
                    frame.size.width,
                    frame.size.height,
                ),
                (
                    visible.origin.x,
                    visible.origin.y,
                    visible.size.width,
                    visible.size.height,
                ),
                backing_scale,
            ));
        }
    }

    (primary_h, CocoaMultiDisplaySpace::new(&raw_screens))
}

fn cocoa_frame_to_phys_rect(frame: CgRect) -> ScreenRect {
    let (primary_h, space) = snapshot_display_space();
    let rect_pts = cocoa_rect_to_top_left(
        primary_h,
        frame.origin.x,
        frame.origin.y,
        frame.size.width,
        frame.size.height,
    );
    space.rect_pts_to_phys(rect_pts).unwrap_or(rect_pts)
}

fn phys_rect_to_cocoa(phys_x: i32, phys_y: i32, phys_w: i32, phys_h: i32) -> CgRect {
    let (primary_h, space) = snapshot_display_space();
    let safe_w = phys_w.max(24);
    let safe_h = phys_h.max(24);
    if let Some((cx, cy, cw, ch)) =
        space.rect_phys_to_cocoa_frame(primary_h, phys_x, phys_y, safe_w, safe_h)
    {
        return CgRect {
            origin: CgPoint { x: cx, y: cy },
            size: CgSize {
                width: cw.max(24.0),
                height: ch.max(24.0),
            },
        };
    }

    let (cx, cy) = top_left_to_cocoa_origin(primary_h, phys_x, phys_y, safe_h);
    CgRect {
        origin: CgPoint { x: cx, y: cy },
        size: CgSize {
            width: f64::from(safe_w),
            height: f64::from(safe_h),
        },
    }
}

/// Configures `NSPanel.becomesKeyOnlyIfNeeded` when supported so passive capsule and overlay clicks
/// never steal `[NSApp keyWindow]` from the underlying target editor.
pub(crate) unsafe fn set_window_becomes_key_only_if_needed(win: *mut c_void, enabled: bool) {
    if win.is_null() {
        return;
    }
    // SAFETY: Guards `setBecomesKeyOnlyIfNeeded:` behind `respondsToSelector:` so regular
    // non-`NSPanel` windows ignore the call safely.
    unsafe {
        let s = sel(c"setBecomesKeyOnlyIfNeeded:");
        if msg_bool1_ptr(win, sel(c"respondsToSelector:"), s) {
            msg_void1_bool(win, s, enabled);
        }
    }
}

/// Synchronously relinquishes AppKit `keyWindow` status across all ClipboardX panels and
/// deactivates `NSApp` so synthetic `Cmd+V` keystrokes land cleanly in the external paste target.
///
/// Always marshals onto the AppKit main thread when called from background paste/autofill workers.
pub(crate) fn relinquish_all_own_key_windows() {
    let done = run_on_main_thread_sync_bounded(MAIN_THREAD_SYNC_HANDOFF_TIMEOUT, || {
        // SAFETY: Guaranteed to execute on the macOS main thread inside an autorelease pool;
        // restores `becomesKeyOnlyIfNeeded = true` on the main panel, resigns any active
        // `keyWindow`, and deactivates `NSApp`.
        unsafe {
            if let Some(main_win) = resolve_role_window(WindowRole::Main) {
                set_window_becomes_key_only_if_needed(main_win, true);
                if msg_bool0(main_win, sel(c"isKeyWindow")) {
                    msg_void0(main_win, sel(c"resignKeyWindow"));
                }
            }
            let app = shared_application();
            if !app.is_null() {
                let key = msg_ptr0(app, sel(c"keyWindow"));
                if !key.is_null() {
                    msg_void0(key, sel(c"resignKeyWindow"));
                }
                if msg_bool0(app, sel(c"isActive")) {
                    msg_void0(app, sel(c"deactivate"));
                }
            }
        }
        set_own_panel_holds_key(false);
    });
    if done.is_none() {
        tracing::warn!(
            "timed out relinquishing macOS key windows on the main thread; continuing without blocking"
        );
    }
}

/// Configures an AppKit `NSWindow` for GPUI-rendered custom drop shadows by enforcing zero-alpha
/// `[NSColor clearColor]` background (overriding GPUI's `0.0001` alpha workaround so transparent
/// outer shadow margins pass through mouse clicks naturally), clearing any residual layer clipping,
/// and disabling WindowServer's native drop shadow (`setHasShadow: false`) so `NSWindowStyleMask::Titled`
/// never draws a 1px dark rim border around borderless floating cards.
pub(crate) unsafe fn apply_transparent_custom_shadow_chrome(win: *mut c_void) {
    if win.is_null() {
        return;
    }
    // SAFETY: Caller verified `win` is a live `NSWindow*` inside an active autorelease pool.
    unsafe {
        msg_void1_bool(win, sel(c"setOpaque:"), false);
        let clear = msg_ptr0(cls(c"NSColor"), sel(c"clearColor"));
        if !clear.is_null() {
            msg_void1_ptr(win, sel(c"setBackgroundColor:"), clear);
        }
        let content_view = msg_ptr0(win, sel(c"contentView"));
        if !content_view.is_null() {
            let layer = msg_ptr0(content_view, sel(c"layer"));
            if !layer.is_null() {
                msg_void1_bool(layer, sel(c"setMasksToBounds:"), false);
            }
        }
        msg_void1_bool(win, sel(c"setHasShadow:"), false);
    }
}

/// Applies `[win setContentMinSize:]` in AppKit logical points to enforce stage-aware minimum
/// resize tracking dimensions including both sides of the custom shadow margin.
pub(crate) unsafe fn apply_window_min_content_size_pts(
    win: *mut c_void,
    min_logical_w: f64,
    min_logical_h: f64,
    shadow_margin_pt: f64,
) {
    if win.is_null() {
        return;
    }
    let pad = shadow_margin_pt.max(0.0) * 2.0;
    let size = CgSize {
        width: (min_logical_w.max(24.0) + pad).max(24.0),
        height: (min_logical_h.max(24.0) + pad).max(24.0),
    };
    // SAFETY: Caller verified `win` is a live `NSWindow*`; `setContentMinSize:` accepts `NSSize`.
    unsafe {
        msg_void1_size(win, sel(c"setContentMinSize:"), size);
    }
}

pub(crate) unsafe fn nswindow_dpi(win: *mut c_void) -> u32 {
    if win.is_null() {
        return 96;
    }
    // SAFETY: Caller verified `win` is a live `NSWindow*`.
    let scale = sanitize_backing_scale(unsafe { msg_f64_0(win, sel(c"backingScaleFactor")) });
    (scale * 96.0).round().clamp(48.0, 768.0) as u32
}

fn dpi_at_phys_point(space: &CocoaMultiDisplaySpace, phys_x: i32, phys_y: i32) -> u32 {
    let scale = space.scale_for_point_phys(phys_x, phys_y);
    (scale * 96.0).round().clamp(48.0, 768.0) as u32
}

pub(crate) fn inset_rect_by_margin(rect: ScreenRect, margin: i32) -> ScreenRect {
    inset_visual_rect_by_shadow_margin(rect, margin)
}

pub(crate) fn expand_bounds_by_margin(
    vis_x: i32,
    vis_y: i32,
    vis_w: i32,
    vis_h: i32,
    margin: i32,
) -> (i32, i32, i32, i32) {
    expand_visual_bounds_by_shadow_margin(vis_x, vis_y, vis_w, vis_h, margin)
}

pub(crate) unsafe fn window_frame_rect_phys(win: *mut c_void) -> ScreenRect {
    // SAFETY: Caller verified `win` is a live `NSWindow*`.
    let frame = unsafe { msg_rect0(win, sel(c"frame")) };
    cocoa_frame_to_phys_rect(frame)
}

/// Synchronously renders layer-backed GPUI content subviews inside the active `CATransaction`
/// so Metal `presentsWithTransaction` commits the newly sized drawable atomically with the frame.
unsafe fn display_window_content_layers_sync(win: *mut c_void) {
    if win.is_null() {
        return;
    }
    // SAFETY: Caller verified `win` is a live `NSWindow*` on the main thread inside an autorelease
    // pool. Only subviews implementing `displayLayer:` (GPUI's backing `NSView`) are redrawn.
    unsafe {
        let content_view = msg_ptr0(win, sel(c"contentView"));
        if content_view.is_null() {
            return;
        }
        msg_void0(content_view, sel(c"layoutSubtreeIfNeeded"));
        let subviews = msg_ptr0(content_view, sel(c"subviews"));
        if subviews.is_null() {
            return;
        }
        let count = msg_usize0(subviews, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        let responds_sel = sel(c"respondsToSelector:");
        let display_layer_sel = sel(c"displayLayer:");
        let layer_sel = sel(c"layer");
        let set_needs_display_sel = sel(c"setNeedsDisplay");
        let display_if_needed_sel = sel(c"displayIfNeeded");
        for i in 0..count {
            let subview = msg_ptr1_usize(subviews, obj_at, i);
            if subview.is_null() || !msg_bool1_ptr(subview, responds_sel, display_layer_sel) {
                continue;
            }
            let layer = msg_ptr0(subview, layer_sel);
            if !layer.is_null() {
                msg_void0(layer, set_needs_display_sel);
                msg_void0(layer, display_if_needed_sel);
            }
        }
    }
}

/// Applies `target` to `win` inside a zero-animation CoreAnimation transaction.
///
/// Pure translations use `setFrameOrigin:` without forcing a redundant Metal redraw. Size changes
/// disable implicit CoreAnimation actions, apply `setFrame:display:NO animate:NO`, and synchronously
/// trigger the GPUI backing layer's `displayLayer:` (`presentsWithTransaction = YES`) before
/// committing the transaction so WindowServer presents the new bounds and drawable atomically.
pub(crate) unsafe fn apply_cocoa_frame_in_ca_transaction(win: *mut c_void, target: CgRect) {
    if win.is_null() {
        return;
    }
    // SAFETY: Caller verified `win` is a live `NSWindow*` on the main thread with no GPUI `App`
    // borrow held, so `setFrameSize:` and `displayLayer:` callbacks are reentrancy-safe.
    unsafe {
        let old = msg_rect0(win, sel(c"frame"));
        let size_changed = (old.size.width - target.size.width).abs() > 0.01
            || (old.size.height - target.size.height).abs() > 0.01;
        if !size_changed {
            let origin_changed = (old.origin.x - target.origin.x).abs() > 0.01
                || (old.origin.y - target.origin.y).abs() > 0.01;
            if origin_changed {
                msg_void1_point(win, sel(c"setFrameOrigin:"), target.origin);
            }
            return;
        }
        let ca_tx = cls(c"CATransaction");
        if ca_tx.is_null() {
            msg_void_set_frame(win, target, true, false);
            return;
        }
        msg_void0(ca_tx, sel(c"begin"));
        msg_void1_bool(ca_tx, sel(c"setDisableActions:"), true);
        msg_void_set_frame(win, target, false, false);
        display_window_content_layers_sync(win);
        msg_void0(ca_tx, sel(c"commit"));
    }
}

/// Flushes any pending CoreAnimation transaction on the main thread so committed frame and Metal
/// drawable updates reach WindowServer immediately.
pub(crate) fn flush_ca_transaction() {
    let _pool = AutoreleasePool::new();
    // SAFETY: Guards `[CATransaction flush]` behind `NSThread.isMainThread`.
    unsafe {
        if !msg_bool0(cls(c"NSThread"), sel(c"isMainThread")) {
            return;
        }
        let ca_tx = cls(c"CATransaction");
        if !ca_tx.is_null() {
            msg_void0(ca_tx, sel(c"flush"));
        }
    }
}

pub(crate) unsafe fn set_window_frame_phys(win: *mut c_void, x: i32, y: i32, w: i32, h: i32) {
    let rect = phys_rect_to_cocoa(x, y, w, h);
    // SAFETY: Caller verified `win` is a live `NSWindow*` outside active GPUI borrows.
    unsafe {
        apply_cocoa_frame_in_ca_transaction(win, rect);
    }
}

pub(crate) unsafe fn main_window_visual_rect_phys(win: *mut c_void) -> ScreenRect {
    // SAFETY: Caller verified `win` is a live `NSWindow*`.
    let outer = unsafe { window_frame_rect_phys(win) };
    let (_, space) = snapshot_display_space();
    let cx = outer.0.saturating_add((outer.2 - outer.0) / 2);
    let cy = outer.1.saturating_add((outer.3 - outer.1) / 2);
    let dpi = dpi_at_phys_point(&space, cx, cy);
    let margin = global_window_chrome().main_shadow_margin_phys(dpi);
    inset_rect_by_margin(outer, margin)
}

pub(crate) fn main_window_corner_radius_phys_at(phys_x: i32, phys_y: i32) -> i32 {
    let (_, space) = snapshot_display_space();
    let dpi = dpi_at_phys_point(&space, phys_x, phys_y);
    global_window_chrome().main_corner_radius_phys(dpi)
}

pub(crate) fn main_window_resize_hit_slop_phys_at(phys_x: i32, phys_y: i32) -> i32 {
    let (_, space) = snapshot_display_space();
    let dpi = dpi_at_phys_point(&space, phys_x, phys_y);
    global_window_chrome().main_resize_hit_slop_phys(dpi)
}

pub(crate) unsafe fn set_main_window_visual_bounds_phys(
    win: *mut c_void,
    vis_x: i32,
    vis_y: i32,
    vis_w: i32,
    vis_h: i32,
) {
    let (_, space) = snapshot_display_space();
    let cx = vis_x.saturating_add(vis_w.max(24) / 2);
    let cy = vis_y.saturating_add(vis_h.max(24) / 2);
    let dpi = dpi_at_phys_point(&space, cx, cy);
    let margin = global_window_chrome().main_shadow_margin_phys(dpi);
    let (ox, oy, ow, oh) = expand_bounds_by_margin(vis_x, vis_y, vis_w, vis_h, margin);
    // SAFETY: Caller verified `win` is a live `NSWindow*`.
    unsafe {
        set_window_frame_phys(win, ox, oy, ow, oh);
    }
}

pub(crate) fn cursor_screen_pos_phys() -> Option<ScreenPoint> {
    let _pool = AutoreleasePool::new();
    let (primary_h, space) = snapshot_display_space();
    // SAFETY: `[NSEvent mouseLocation]` is a read-only class property returning global Cocoa coordinates.
    let loc = unsafe { msg_point0(cls(c"NSEvent"), sel(c"mouseLocation")) };
    let top_left_y = primary_h - loc.y;
    Some(
        space
            .point_pts_to_phys(loc.x, top_left_y)
            .unwrap_or((loc.x.round() as i32, top_left_y.round() as i32)),
    )
}

pub(crate) fn monitor_work_area_at_phys(phys_x: i32, phys_y: i32) -> Option<ScreenRect> {
    let (_, space) = snapshot_display_space();
    space.work_area_at_phys(phys_x, phys_y).or_else(|| {
        let areas = space.all_work_areas_phys();
        select_work_area_for_point(&areas, phys_x, phys_y)
    })
}

unsafe fn resolve_live_main_nswindow_readonly() -> Option<*mut c_void> {
    if !super::objc::is_main_thread() {
        return None;
    }
    let cached = global_window_roles().get(WindowRole::Main) as *mut c_void;
    // SAFETY: The registered pointer is compared against live AppKit windows on the main thread.
    unsafe { is_nswindow_live(cached) }.then_some(cached)
}

pub(crate) fn main_window_center_phys(
    primary_h: f64,
    space: &CocoaMultiDisplaySpace,
) -> Option<ScreenPoint> {
    let _pool = AutoreleasePool::new();
    // SAFETY: Reads `frame` on a validated live main `NSWindow*`.
    let frame = unsafe {
        let win = resolve_live_main_nswindow_readonly()?;
        msg_rect0(win, sel(c"frame"))
    };
    let rect_pts = cocoa_rect_to_top_left(
        primary_h,
        frame.origin.x,
        frame.origin.y,
        frame.size.width,
        frame.size.height,
    );
    let (l, t, r, b) = space.rect_pts_to_phys(rect_pts).unwrap_or(rect_pts);
    Some((l + (r - l) / 2, t + (b - t) / 2))
}

/// Installs a 2x monochrome template without a PNG encode/decode round trip.
pub(crate) fn install_status_template(tray: &tray_icon::TrayIcon, pixels: &[u8]) -> bool {
    let Some(item) = tray.ns_status_item() else {
        return false;
    };
    let _pool = AutoreleasePool::new();
    let raw = std::ptr::from_ref(&*item).cast_mut().cast::<c_void>();
    // SAFETY: The main-thread tray owns a retained NSStatusItem. AppKit copies the
    // pixels into its bitmap and the button retains the image past the pool drain.
    unsafe {
        let button = msg_ptr0(raw, sel(c"button"));
        if button.is_null() {
            return false;
        }
        let Some(image) = build_nsimage_from_premultiplied_rgba(44, 44, pixels) else {
            return false;
        };
        msg_void1_size(
            image,
            sel(c"setSize:"),
            CgSize {
                width: 22.0,
                height: 22.0,
            },
        );
        msg_void1_bool(image, sel(c"setTemplate:"), true);
        msg_void1_ptr(button, sel(c"setImage:"), image);
        // NSImageLeft matches the tray button's standard title alignment.
        msg_void1_isize(button, sel(c"setImagePosition:"), 2);
        let installed = msg_ptr0(button, sel(c"image"));
        !installed.is_null() && msg_bool0(installed, sel(c"isTemplate"))
    }
}

/// Constructs an autoreleased `NSImage` backed by an AppKit-owned `NSBitmapImageRep` populated
/// from top-down premultiplied 32-bit RGBA pixels.
///
/// # Safety
/// Must be called within an active Objective-C [`AutoreleasePool`] on an AppKit-capable thread.
pub(crate) unsafe fn build_nsimage_from_premultiplied_rgba(
    width: usize,
    height: usize,
    rgba_pixels: &[u8],
) -> Option<*mut c_void> {
    let expected_len = width.checked_mul(height)?.checked_mul(4)?;
    if width == 0 || height == 0 || rgba_pixels.len() != expected_len {
        return None;
    }
    let w_isize = isize::try_from(width).ok()?;
    let h_isize = isize::try_from(height).ok()?;
    let row_bytes = isize::try_from(width.checked_mul(4)?).ok()?;

    // SAFETY: Allocates an `NSBitmapImageRep` with AppKit-owned pixel planes (`planes = NULL`),
    // copies `expected_len` premultiplied RGBA bytes into `[rep bitmapData]`, and attaches the
    // representation to an autoreleased `NSImage` of matching point dimensions.
    unsafe {
        let color_space = rust_to_nsstring("NSCalibratedRGBColorSpace")?;
        let alloc_sel = sel(c"alloc");
        let autorelease_sel = sel(c"autorelease");
        let raw_rep = msg_init_rgba_bitmap_rep(
            msg_ptr0(cls(c"NSBitmapImageRep"), alloc_sel),
            w_isize,
            h_isize,
            row_bytes,
            color_space,
        );
        let rep = msg_ptr0(raw_rep, autorelease_sel);
        if rep.is_null() {
            return None;
        }
        let dst = msg_ptr0(rep, sel(c"bitmapData")).cast::<u8>();
        if dst.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(rgba_pixels.as_ptr(), dst, expected_len);

        let size = CgSize {
            width: width as f64,
            height: height as f64,
        };
        let raw_img = msg_init_with_size(
            msg_ptr0(cls(c"NSImage"), alloc_sel),
            sel(c"initWithSize:"),
            size,
        );
        let img = msg_ptr0(raw_img, autorelease_sel);
        if img.is_null() {
            return None;
        }
        msg_void1_ptr(img, sel(c"addRepresentation:"), rep);
        Some(img)
    }
}

unsafe extern "C" fn release_ns_sound_after_playback(context: *mut c_void) {
    if context.is_null() {
        return;
    }
    // SAFETY: context is the +1 retained NSSound created by play_sound_cue_on_main_thread_owned.
    unsafe {
        msg_void0(context, sel(c"release"));
    }
}

fn play_sound_cue_on_main_thread(cue: SoundCue) {
    let _pool = AutoreleasePool::new();
    let wav = sound_cue_wav_bytes(cue);
    // SAFETY: Creates an owned NSSound on the AppKit main thread from valid in-memory RIFF/WAVE
    // bytes. It is retained until playback duration, then released on the main queue; failed init
    // or play releases immediately and is retried on subsequent calls.
    unsafe {
        let Some(data) = slice_to_nsdata(wav) else {
            return;
        };
        let raw = msg_ptr0(cls(c"NSSound"), sel(c"alloc"));
        if raw.is_null() {
            return;
        }
        let sound = msg_ptr1_ptr(raw, sel(c"initWithData:"), data.cast_const());
        if sound.is_null() {
            msg_void0(raw, sel(c"release"));
            return;
        }
        if msg_bool0(sound, sel(c"isPlaying")) {
            msg_void0(sound, sel(c"stop"));
        }
        if !msg_bool0(sound, sel(c"play")) {
            msg_void0(sound, sel(c"release"));
            return;
        }
        let duration = msg_f64_0(sound, sel(c"duration"));
        let delay_secs = if duration.is_finite() {
            duration.clamp(0.05, 10.0) + 0.25
        } else {
            0.5
        };
        let delay_ns = (delay_secs * 1_000_000_000.0) as i64;
        let when = dispatch_time(0, delay_ns);
        let queue = &raw const _dispatch_main_q;
        dispatch_after_f(when, queue, sound, release_ns_sound_after_playback);
    }
}

unsafe extern "C" fn play_sound_cue_trampoline(ctx: *mut c_void) {
    let cue = match ctx as usize {
        1 => SoundCue::CopyCaptured,
        _ => SoundCue::PasteDispatched,
    };
    play_sound_cue_on_main_thread(cue);
}

/// Plays a cached in-memory RIFF/WAVE cue via AppKit `NSSound`, marshalling onto the AppKit main
/// thread whenever called from background clipboard watcher or paste worker threads.
pub(crate) fn play_sound_cue_appkit(cue: SoundCue) {
    if !try_acquire_global_audio_cue_slot() {
        return;
    }
    if is_main_thread() {
        play_sound_cue_on_main_thread(cue);
    } else {
        let tag: usize = match cue {
            SoundCue::CopyCaptured => 1,
            SoundCue::PasteDispatched => 2,
        };
        dispatch_main_async(tag as *mut c_void, play_sound_cue_trampoline);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::{
        AtomicBool, NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL, is_main_panel_style,
        is_own_visible_panel_key_with_role, resolve_panel_key_focus,
    };

    #[test]
    fn ordinary_status_window_cannot_be_captured_as_the_main_panel() {
        let borderless_style = 0;
        assert!(!is_main_panel_style(borderless_style));
        assert!(is_main_panel_style(
            NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL
        ));
    }

    #[test]
    fn native_key_focus_overrides_stale_cache_after_external_focus_change() {
        let cached = AtomicBool::new(true);

        // A nonactivating panel can receive keystrokes while an external editor is foreground.
        assert!(resolve_panel_key_focus(&cached, Some(true)));
        assert!(resolve_panel_key_focus(&cached, None));

        // After AppKit reports key loss, the old true value must not keep the panel open.
        assert!(!resolve_panel_key_focus(&cached, Some(false)));
        assert!(!resolve_panel_key_focus(&cached, None));
    }

    #[test]
    fn counterexample_hidden_or_status_bar_window_never_counts_as_holding_panel_key() {
        assert!(!is_own_visible_panel_key_with_role(
            true,
            false,
            NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL,
            true
        ));
        assert!(!is_own_visible_panel_key_with_role(true, true, 0, false));
        assert!(is_own_visible_panel_key_with_role(
            true,
            true,
            NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL,
            false
        ));
        // Registered role windows (e.g. HoverPreview or TrayMenu) count even without nonactivating style.
        assert!(is_own_visible_panel_key_with_role(true, true, 0, true));
    }

    #[test]
    fn property_panel_key_focus_cache_synchronizes_all_observations() {
        for initial in [false, true] {
            for observed in [None, Some(false), Some(true)] {
                let cache = AtomicBool::new(initial);
                let out = resolve_panel_key_focus(&cache, observed);
                let expected = observed.unwrap_or(initial);
                assert_eq!(out, expected);
                assert_eq!(cache.load(Ordering::Acquire), expected);
            }
        }
    }
}

#[cfg(test)]
#[path = "appkit_handoff_tests.rs"]
mod handoff_tests;
