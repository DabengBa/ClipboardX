//! macOS AppKit `NSDraggingSession` native drag-out export (`DragBackend`).
//!
//! Registers an immortal process-lifetime `ClipboardXDragSource` Objective-C class implementing
//! `NSDraggingSource`, populates `NSPasteboardItem` / file `NSURL` writers inside `NSDraggingItem`,
//! synthesizes `NSLeftMouseDragged` events when async executors drain `[NSApp currentEvent]`,
//! and coordinates active-drag lifecycle flags via `mark_native_drag_started` / `mark_native_drag_finished`.

use cbx_platform_shared::NativeDragData;
#[cfg(not(target_os = "macos"))]
use cbx_platform_shared::{DragBackend, NativeDragBadgeVisual, NativeDragOutcome};

/// `NSDragOperationCopy` (`1`).
pub const NS_DRAG_OPERATION_COPY: usize = 1;
/// `NSDragOperationGeneric` (`4`).
pub const NS_DRAG_OPERATION_GENERIC: usize = 4;

/// Returns the permitted `NSDragOperation` mask for a drag session.
///
/// File and temporary image drags strictly advertise `NSDragOperationCopy` so Finder and drop
/// targets never move or delete the source file.
pub const fn source_operation_mask_for_payload(is_files: bool) -> usize {
    if is_files {
        NS_DRAG_OPERATION_COPY
    } else {
        NS_DRAG_OPERATION_COPY | NS_DRAG_OPERATION_GENERIC
    }
}

/// Returns `true` when `data` carries no usable text characters or file paths.
pub fn is_drag_payload_empty(data: &NativeDragData) -> bool {
    match data {
        NativeDragData::Text(text) => text.is_empty(),
        NativeDragData::Files(paths) => paths.iter().all(|p| p.as_os_str().is_empty()),
    }
}

/// Computes the clamped `dim × dim` dragging icon origin inside `contentView` centered on
/// `(view_x, view_y)`.
pub fn compute_local_drag_frame_origin_for_dim(view_x: f64, view_y: f64, dim: f64) -> (f64, f64) {
    let half = (dim * 0.5).max(0.0);
    let x = if view_x.is_finite() {
        (view_x - half).max(0.0)
    } else {
        0.0
    };
    let y = if view_y.is_finite() {
        (view_y - half).max(0.0)
    } else {
        0.0
    };
    (x, y)
}

/// Computes the clamped `32x32` dragging icon origin inside `contentView` around `(view_x, view_y)`.
pub fn compute_local_drag_frame_origin(view_x: f64, view_y: f64) -> (f64, f64) {
    compute_local_drag_frame_origin_for_dim(view_x, view_y, 32.0)
}

/// Candidate AppKit `NSWindow` metadata used to select the safe drag-out host window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacosDragWindowCandidate {
    pub handle: usize,
    pub is_visible: bool,
    pub is_main_panel_style: bool,
    pub is_reserved_aux_role: bool,
}

/// Selects the safest AppKit `NSWindow` handle to host `beginDraggingSessionWithItems:event:source:`.
///
/// Prefers an active non-auxiliary `keyWindow`, then the registered visible `WindowRole::Main`
/// panel (essential in non-activating hover-expand mode where the main panel is neither `keyWindow`
/// nor `mainWindow`), then `mainWindow`, and finally the first visible non-auxiliary panel window,
/// never picking `NSStatusBarWindow`, `HoverPreview`, or `TrayMenu` windows.
pub fn select_macos_drag_window_handle(
    key_window: Option<MacosDragWindowCandidate>,
    registered_main: Option<MacosDragWindowCandidate>,
    main_window: Option<MacosDragWindowCandidate>,
    all_windows: &[MacosDragWindowCandidate],
) -> Option<usize> {
    let eligible_panel = |c: MacosDragWindowCandidate| {
        c.handle != 0 && c.is_visible && !c.is_reserved_aux_role && c.is_main_panel_style
    };

    if let Some(key) = key_window
        && eligible_panel(key)
    {
        return Some(key.handle);
    }
    if let Some(reg_main) = registered_main
        && reg_main.handle != 0
        && reg_main.is_visible
        && !reg_main.is_reserved_aux_role
    {
        return Some(reg_main.handle);
    }
    if let Some(main) = main_window
        && eligible_panel(main)
    {
        return Some(main.handle);
    }
    all_windows
        .iter()
        .copied()
        .find(|&c| eligible_panel(c))
        .map(|c| c.handle)
}

/// macOS AppKit `NSDraggingSession` backend implementing [`DragBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct MacosDragBackend;

impl MacosDragBackend {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    use cbx_model::{WindowRole, global_window_roles};
    use cbx_platform_shared::{
        DRAG_BADGE_BITMAP_DIM, DragBackend, NativeDragBadgeVisual, NativeDragData,
        NativeDragOutcome, is_http_url, mark_native_drag_finished, mark_native_drag_started,
        rasterize_drag_badge_rgba,
    };

    use super::{
        MacosDragBackend, MacosDragWindowCandidate, compute_local_drag_frame_origin,
        compute_local_drag_frame_origin_for_dim, is_drag_payload_empty,
        select_macos_drag_window_handle, source_operation_mask_for_payload,
    };
    use crate::ffi::appkit::{
        build_nsimage_from_premultiplied_rgba, is_main_panel_style, resolve_role_window,
        shared_application, shared_workspace,
    };
    use crate::ffi::ax_cg::is_left_mouse_button_down;
    use crate::ffi::objc::{
        AutoreleasePool, CgPoint, CgRect, CgSize, class_addMethod, cls, msg_bool0,
        msg_bool2_ptr_ptr, msg_convert_point, msg_f64_0, msg_isize0, msg_make_mouse_event,
        msg_point0, msg_ptr0, msg_ptr1_ptr, msg_ptr1_usize, msg_ptr3_ptr, msg_set_dragging_frame,
        msg_usize0, msg_void1_ptr, objc_allocateClassPair, objc_registerClassPair,
        rust_to_nsstring, sel,
    };

    const NS_EVENT_TYPE_LEFT_MOUSE_DOWN: usize = 1;
    const NS_EVENT_TYPE_LEFT_MOUSE_DRAGGED: usize = 6;

    static MACOS_DRAG_IS_FILES: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" fn dragging_source_operation_mask(
        _this: *mut c_void,
        _cmd: *mut c_void,
        _session: *mut c_void,
        _context: isize,
    ) -> usize {
        source_operation_mask_for_payload(MACOS_DRAG_IS_FILES.load(Ordering::Acquire))
    }

    unsafe extern "C" fn dragging_session_ended(
        _this: *mut c_void,
        _cmd: *mut c_void,
        _session: *mut c_void,
        _screen_point: CgPoint,
        _operation: usize,
    ) {
        mark_native_drag_finished();
    }

    fn drag_source_singleton() -> *mut c_void {
        static SINGLETON_ADDR: OnceLock<usize> = OnceLock::new();
        let addr = *SINGLETON_ADDR.get_or_init(|| {
            // SAFETY: Dynamically registers an `NSObject` subclass implementing `NSDraggingSource`
            // and allocates one immortal instance retained for the lifetime of the process.
            unsafe {
                let mut src_cls = cls(c"ClipboardXDragSource");
                if src_cls.is_null() {
                    let nsobject = cls(c"NSObject");
                    if nsobject.is_null() {
                        return 0;
                    }
                    let pair =
                        objc_allocateClassPair(nsobject, c"ClipboardXDragSource".as_ptr(), 0);
                    if pair.is_null() {
                        return 0;
                    }
                    let _ = class_addMethod(
                        pair,
                        sel(c"draggingSession:sourceOperationMaskForDraggingContext:"),
                        dragging_source_operation_mask as *const c_void,
                        c"Q@:@q".as_ptr(),
                    );
                    let _ = class_addMethod(
                        pair,
                        sel(c"draggingSession:endedAtPoint:operation:"),
                        dragging_session_ended as *const c_void,
                        c"v@:@{CGPoint=dd}Q".as_ptr(),
                    );
                    objc_registerClassPair(pair);
                    src_cls = pair;
                }
                let inst = msg_ptr0(msg_ptr0(src_cls, sel(c"alloc")), sel(c"init"));
                inst as usize
            }
        });
        addr as *mut c_void
    }

    unsafe fn synthesize_left_drag_event(window: *mut c_void, win_pt: CgPoint) -> *mut c_void {
        // SAFETY: Builds an autoreleased `NSEvent` of type `NSLeftMouseDragged` anchored at `win_pt`
        // when `[NSApp currentEvent]` has already drained on an async executor tick.
        unsafe {
            let nsevent_cls = cls(c"NSEvent");
            if nsevent_cls.is_null() {
                return null_mut();
            }
            let win_num = msg_isize0(window, sel(c"windowNumber"));
            let proc_info = msg_ptr0(cls(c"NSProcessInfo"), sel(c"processInfo"));
            let timestamp = if proc_info.is_null() {
                0.0
            } else {
                msg_f64_0(proc_info, sel(c"systemUptime"))
            };
            msg_make_mouse_event(
                nsevent_cls,
                NS_EVENT_TYPE_LEFT_MOUSE_DRAGGED,
                win_pt,
                timestamp,
                win_num,
            )
        }
    }

    unsafe fn inspect_drag_window_candidate(win: *mut c_void) -> Option<MacosDragWindowCandidate> {
        if win.is_null() {
            return None;
        }
        let raw = win as usize;
        let roles = global_window_roles();
        let is_pin_sticker = roles.role_of(raw) == Some(WindowRole::PinSticker);
        let is_reserved_aux_role =
            roles.is_reserved_for_other_role(raw, WindowRole::Main) && !is_pin_sticker;
        // SAFETY: Caller obtained this live `NSWindow*` from `NSApplication` inside an active
        // autorelease pool on the main thread.
        let (is_visible, style_mask) = unsafe {
            (
                msg_bool0(win, sel(c"isVisible")),
                msg_usize0(win, sel(c"styleMask")),
            )
        };
        Some(MacosDragWindowCandidate {
            handle: raw,
            is_visible,
            is_main_panel_style: is_main_panel_style(style_mask) || is_pin_sticker,
            is_reserved_aux_role,
        })
    }

    unsafe fn resolve_drag_window(app: *mut c_void) -> *mut c_void {
        // SAFETY: Inspects live AppKit windows and routes candidate selection through
        // `select_macos_drag_window_handle` so `NSStatusBarWindow` and auxiliary popups are never
        // picked in non-activating hover-expand mode.
        unsafe {
            let key = inspect_drag_window_candidate(msg_ptr0(app, sel(c"keyWindow")));
            let reg_main = resolve_role_window(WindowRole::Main)
                .and_then(|w| inspect_drag_window_candidate(w));
            let main = inspect_drag_window_candidate(msg_ptr0(app, sel(c"mainWindow")));
            let windows = msg_ptr0(app, sel(c"windows"));
            let count = msg_usize0(windows, sel(c"count"));
            let obj_at = sel(c"objectAtIndex:");
            let mut candidates = Vec::with_capacity(count);
            for i in 0..count {
                if let Some(c) = inspect_drag_window_candidate(msg_ptr1_usize(windows, obj_at, i)) {
                    candidates.push(c);
                }
            }
            select_macos_drag_window_handle(key, reg_main, main, &candidates)
                .map_or(null_mut(), |h| h as *mut c_void)
        }
    }

    impl DragBackend for MacosDragBackend {
        fn start_native_drag(&self, data: &NativeDragData) -> NativeDragOutcome {
            self.start_native_drag_with_badge(data, None)
        }

        fn start_native_drag_with_badge(
            &self,
            data: &NativeDragData,
            badge: Option<&NativeDragBadgeVisual>,
        ) -> NativeDragOutcome {
            if is_drag_payload_empty(data) || !is_left_mouse_button_down() {
                return NativeDragOutcome::Cancelled;
            }

            let _pool = AutoreleasePool::new();
            // SAFETY: Runs AppKit dragging APIs on the UI thread using validated ObjC classes and selectors.
            unsafe {
                let app = shared_application();
                if app.is_null() {
                    return NativeDragOutcome::Unsupported;
                }
                let window = resolve_drag_window(app);
                if window.is_null() {
                    return NativeDragOutcome::Unsupported;
                }
                let content_view = msg_ptr0(window, sel(c"contentView"));
                if content_view.is_null() {
                    return NativeDragOutcome::Unsupported;
                }

                let win_mouse_pt = msg_point0(window, sel(c"mouseLocationOutsideOfEventStream"));
                let target_win_num = msg_isize0(window, sel(c"windowNumber"));
                let mut event = msg_ptr0(app, sel(c"currentEvent"));
                let ev_type = if event.is_null() {
                    0
                } else {
                    msg_usize0(event, sel(c"type"))
                };
                let ev_same_window = !event.is_null()
                    && target_win_num > 0
                    && msg_isize0(event, sel(c"windowNumber")) == target_win_num;
                if event.is_null()
                    || !ev_same_window
                    || (ev_type != NS_EVENT_TYPE_LEFT_MOUSE_DOWN
                        && ev_type != NS_EVENT_TYPE_LEFT_MOUSE_DRAGGED)
                {
                    event = synthesize_left_drag_event(window, win_mouse_pt);
                }
                if event.is_null() {
                    return NativeDragOutcome::Cancelled;
                }

                let view_pt = msg_convert_point(
                    content_view,
                    sel(c"convertPoint:fromView:"),
                    win_mouse_pt,
                    null_mut(),
                );
                let badge_nsimage = badge.and_then(|b| {
                    let rgba = rasterize_drag_badge_rgba(b);
                    build_nsimage_from_premultiplied_rgba(
                        DRAG_BADGE_BITMAP_DIM,
                        DRAG_BADGE_BITMAP_DIM,
                        &rgba,
                    )
                });
                let drag_frame = if badge_nsimage.is_some() {
                    let dim_f = DRAG_BADGE_BITMAP_DIM as f64;
                    let (bx, by) =
                        compute_local_drag_frame_origin_for_dim(view_pt.x, view_pt.y, dim_f);
                    CgRect {
                        origin: CgPoint { x: bx, y: by },
                        size: CgSize {
                            width: dim_f,
                            height: dim_f,
                        },
                    }
                } else {
                    let (origin_x, origin_y) =
                        compute_local_drag_frame_origin(view_pt.x, view_pt.y);
                    CgRect {
                        origin: CgPoint {
                            x: origin_x,
                            y: origin_y,
                        },
                        size: CgSize {
                            width: 32.0,
                            height: 32.0,
                        },
                    }
                };

                let items = msg_ptr0(cls(c"NSMutableArray"), sel(c"array"));
                if items.is_null() {
                    return NativeDragOutcome::Unsupported;
                }

                let pb_item_cls = cls(c"NSPasteboardItem");
                let drag_item_cls = cls(c"NSDraggingItem");
                let url_cls = cls(c"NSURL");
                let ws = shared_workspace();
                let alloc_sel = sel(c"alloc");
                let init_sel = sel(c"init");
                let autorelease_sel = sel(c"autorelease");
                let set_str_sel = sel(c"setString:forType:");
                let init_writer_sel = sel(c"initWithPasteboardWriter:");
                let set_frame_sel = sel(c"setDraggingFrame:contents:");
                let add_obj_sel = sel(c"addObject:");
                let icon_for_file_sel = sel(c"iconForFile:");

                match data {
                    NativeDragData::Text(text) => {
                        MACOS_DRAG_IS_FILES.store(false, Ordering::Release);
                        let pb_item = msg_ptr0(
                            msg_ptr0(msg_ptr0(pb_item_cls, alloc_sel), init_sel),
                            autorelease_sel,
                        );
                        if pb_item.is_null() {
                            return NativeDragOutcome::Unsupported;
                        }
                        if let (Some(ns_text), Some(uti_text)) = (
                            rust_to_nsstring(text),
                            rust_to_nsstring("public.utf8-plain-text"),
                        ) {
                            let _ = msg_bool2_ptr_ptr(pb_item, set_str_sel, ns_text, uti_text);
                        }
                        let trimmed = text.trim();
                        if is_http_url(trimmed)
                            && let (Some(ns_url_str), Some(uti_url)) =
                                (rust_to_nsstring(trimmed), rust_to_nsstring("public.url"))
                        {
                            let _ = msg_bool2_ptr_ptr(pb_item, set_str_sel, ns_url_str, uti_url);
                        }
                        let drag_item = msg_ptr0(
                            msg_ptr1_ptr(
                                msg_ptr0(drag_item_cls, alloc_sel),
                                init_writer_sel,
                                pb_item.cast_const(),
                            ),
                            autorelease_sel,
                        );
                        if !drag_item.is_null() {
                            let contents = badge_nsimage.unwrap_or(null_mut());
                            msg_set_dragging_frame(drag_item, set_frame_sel, drag_frame, contents);
                            msg_void1_ptr(items, add_obj_sel, drag_item);
                        }
                    }
                    NativeDragData::Files(paths) => {
                        MACOS_DRAG_IS_FILES.store(true, Ordering::Release);
                        let file_url_sel = sel(c"fileURLWithPath:");
                        for path in paths {
                            let raw = path.as_os_str().to_string_lossy();
                            if raw.is_empty() {
                                continue;
                            }
                            let Some(ns_path) = rust_to_nsstring(&raw) else {
                                continue;
                            };
                            let ns_url = msg_ptr1_ptr(url_cls, file_url_sel, ns_path.cast_const());
                            if ns_url.is_null() {
                                continue;
                            }
                            let contents = badge_nsimage.unwrap_or_else(|| {
                                if cbx_model::is_network_unc_path(&raw)
                                    || raw.starts_with("/Volumes/")
                                {
                                    if let Some(uti) = rust_to_nsstring("public.data") {
                                        msg_ptr1_ptr(ws, sel(c"iconForFileType:"), uti.cast_const())
                                    } else {
                                        std::ptr::null_mut()
                                    }
                                } else {
                                    msg_ptr1_ptr(ws, icon_for_file_sel, ns_path.cast_const())
                                }
                            });
                            let drag_item = msg_ptr0(
                                msg_ptr1_ptr(
                                    msg_ptr0(drag_item_cls, alloc_sel),
                                    init_writer_sel,
                                    ns_url.cast_const(),
                                ),
                                autorelease_sel,
                            );
                            if !drag_item.is_null() {
                                msg_set_dragging_frame(
                                    drag_item,
                                    set_frame_sel,
                                    drag_frame,
                                    contents,
                                );
                                msg_void1_ptr(items, add_obj_sel, drag_item);
                            }
                        }
                    }
                }

                let item_count = msg_usize0(items, sel(c"count"));
                if item_count == 0 {
                    return NativeDragOutcome::Cancelled;
                }
                let source = drag_source_singleton();
                if source.is_null() {
                    return NativeDragOutcome::Unsupported;
                }

                mark_native_drag_started();
                let session = msg_ptr3_ptr(
                    content_view,
                    sel(c"beginDraggingSessionWithItems:event:source:"),
                    items,
                    event,
                    source,
                );
                if session.is_null() {
                    mark_native_drag_finished();
                    tracing::debug!(item_count, "macOS AppKit drag session failed to start");
                    NativeDragOutcome::Cancelled
                } else {
                    tracing::debug!(item_count, "macOS AppKit drag session started");
                    NativeDragOutcome::Dropped
                }
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl DragBackend for MacosDragBackend {
    fn start_native_drag(&self, data: &NativeDragData) -> NativeDragOutcome {
        self.start_native_drag_with_badge(data, None)
    }

    fn start_native_drag_with_badge(
        &self,
        data: &NativeDragData,
        _badge: Option<&NativeDragBadgeVisual>,
    ) -> NativeDragOutcome {
        if is_drag_payload_empty(data) {
            tracing::debug!("skipping empty macOS drag payload on non-macOS host");
            NativeDragOutcome::Cancelled
        } else {
            NativeDragOutcome::Unsupported
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn drag_operation_mask_payload_validation_and_frame_clamping_behave_accurately() {
        assert_eq!(
            source_operation_mask_for_payload(true),
            NS_DRAG_OPERATION_COPY
        );
        assert_eq!(
            source_operation_mask_for_payload(false),
            NS_DRAG_OPERATION_COPY | NS_DRAG_OPERATION_GENERIC
        );

        assert!(is_drag_payload_empty(&NativeDragData::Text(String::new())));
        assert!(!is_drag_payload_empty(&NativeDragData::Text(
            "hello".to_owned()
        )));
        assert!(is_drag_payload_empty(&NativeDragData::Files(vec![
            PathBuf::new()
        ])));
        assert!(!is_drag_payload_empty(&NativeDragData::Files(vec![
            PathBuf::from("/tmp/image.png")
        ])));

        assert_eq!(compute_local_drag_frame_origin(40.0, 50.0), (24.0, 34.0));
        assert_eq!(
            compute_local_drag_frame_origin_for_dim(40.0, 50.0, 28.0),
            (26.0, 36.0)
        );
        assert_eq!(compute_local_drag_frame_origin(4.0, -5.0), (0.0, 0.0));
        assert_eq!(compute_local_drag_frame_origin(f64::NAN, 20.0), (0.0, 4.0));
    }

    #[test]
    fn counterexample_macos_drag_window_skips_status_bar_and_hover_preview_in_passive_mode() {
        // Reproduces non-activating hover-expand mode: `keyWindow` and `mainWindow` are both nil,
        // and `[NSApp windows]` lists `NSStatusBarWindow` (handle 0x100, non-panel) and visible
        // `HoverPreview` (handle 0x200, auxiliary role) ahead of the main ClipboardX panel (0x300).
        let status_bar = MacosDragWindowCandidate {
            handle: 0x100,
            is_visible: true,
            is_main_panel_style: false,
            is_reserved_aux_role: false,
        };
        let hover_preview = MacosDragWindowCandidate {
            handle: 0x200,
            is_visible: true,
            is_main_panel_style: true,
            is_reserved_aux_role: true,
        };
        let main_panel = MacosDragWindowCandidate {
            handle: 0x300,
            is_visible: true,
            is_main_panel_style: true,
            is_reserved_aux_role: false,
        };
        let all = [status_bar, hover_preview, main_panel];

        // Registered main panel wins immediately even when keyWindow/mainWindow are nil.
        assert_eq!(
            select_macos_drag_window_handle(None, Some(main_panel), None, &all),
            Some(0x300)
        );
        // Even if main registration has not yet populated, fallback scan skips status bar and
        // hover preview to pick the visible main panel.
        assert_eq!(
            select_macos_drag_window_handle(None, None, None, &all),
            Some(0x300)
        );
        // Even if `NSStatusBarWindow` temporarily becomes `keyWindow` or a stale `registered_main`
        // slot collides with an auxiliary popup role, selection must skip them and pick the panel.
        assert_eq!(
            select_macos_drag_window_handle(Some(status_bar), Some(hover_preview), None, &all),
            Some(0x300)
        );
        // If only status bar and auxiliary popups are visible, returns None rather than dragging
        // from the 24x22 menu-bar status item window.
        assert_eq!(
            select_macos_drag_window_handle(
                Some(status_bar),
                Some(hover_preview),
                None,
                &[status_bar, hover_preview]
            ),
            None
        );
    }

    #[test]
    fn property_macos_drag_window_never_selects_hidden_aux_or_status_bar_windows() {
        let mut seed: u64 = 0xD2A6_CAFE_2026_1213;
        let mut next = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed
        };

        for _ in 0..256 {
            let mut candidates = Vec::new();
            for i in 1..=6usize {
                let bits = next();
                candidates.push(MacosDragWindowCandidate {
                    handle: i * 0x100,
                    is_visible: (bits & 1) != 0,
                    is_main_panel_style: (bits & 2) != 0,
                    is_reserved_aux_role: (bits & 4) != 0,
                });
            }
            let key = candidates.first().copied();
            let reg_main = candidates.get(1).copied();
            let main = candidates.get(2).copied();

            if let Some(chosen) = select_macos_drag_window_handle(key, reg_main, main, &candidates)
            {
                let meta = candidates.iter().find(|c| c.handle == chosen);
                assert!(meta.is_some());
                if let Some(c) = meta {
                    assert!(c.is_visible, "selected hidden window {c:?}");
                    assert!(!c.is_reserved_aux_role, "selected auxiliary popup {c:?}");
                    let is_explicit_reg_main = reg_main.is_some_and(|r| r.handle == chosen);
                    assert!(
                        c.is_main_panel_style || is_explicit_reg_main,
                        "selected non-panel status bar window {c:?}"
                    );
                }
            }
        }
    }
}
