//! Linux X11 XDND v5 [`DragBackend`] implementation.
//!
//! Implements the complete X11 XDND source protocol: `XdndProxy` bidirectional validation,
//! `XdndAware` version negotiation (`v3..=v5`), `XdndTypeList` publication, `XdndSelection`
//! ownership, `XdndEnter` / `XdndPosition` / `XdndStatus` / `XdndLeave` / `XdndDrop` /
//! `XdndFinished` client messages, `SelectionRequest` serving (`TARGETS`, `text/uri-list`,
//! `UTF8_STRING`, `text/plain`), `Esc` / right-click cancellation, and [`ActiveNativeDragGuard`].

use std::time::Duration;

use cbx_platform_shared::{DragBackend, NativeDragData, NativeDragOutcome};

/// Maximum duration to keep serving `SelectionRequest` events after sending `XdndDrop` while
/// waiting for the target window's `XdndFinished` confirmation.
pub const XDND_DROP_FINISH_TIMEOUT: Duration = Duration::from_millis(2_500);

/// Safe single-shot X11 property write ceiling for XDND selection replies (below typical X server
/// `max_request_size` limits so oversized drags fail closed instead of triggering `BadLength`).
pub const MAX_XDND_SINGLE_PROP_BYTES: usize = 256 * 1024;

/// Returns `true` when `len` fits safely inside a single X11 `XChangeProperty` request and `c_int`.
pub fn is_xdnd_single_property_len_safe(len: usize) -> bool {
    len <= MAX_XDND_SINGLE_PROP_BYTES && i32::try_from(len).is_ok()
}

/// Packs signed root pointer coordinates `(x, y)` into the XDND `XdndPosition` `data.l[2]`
/// `(x << 16) | y` 32-bit word, clamping each axis to `0..=0xFFFF`.
pub fn pack_xdnd_position_xy(x: i32, y: i32) -> u32 {
    let clamped_x = x.clamp(0, 0xFFFF) as u32;
    let clamped_y = y.clamp(0, 0xFFFF) as u32;
    (clamped_x << 16) | clamped_y
}

/// Encodes `XdndEnter` `data.l[1]` flags combining the negotiated XDND version (`3..=5`) in bits
/// `24..31` and bit `0` (`1` when more than 3 MIME types are published via `XdndTypeList`).
pub const fn encode_xdnd_enter_flags(negotiated_version: i64, mime_count: usize) -> i64 {
    let clamped_ver = if negotiated_version < 3 {
        3
    } else if negotiated_version > 5 {
        5
    } else {
        negotiated_version
    };
    let has_more = if mime_count > 3 { 1 } else { 0 };
    ((clamped_ver & 0xFF) << 24) | has_more
}

/// Parses `XdndStatus` `data.l[1]` bit `0` indicating whether the target accepts the drop.
pub const fn parse_xdnd_status_accepts(flags_word: i64) -> bool {
    (flags_word & 1) != 0
}

/// Returns `true` when an `XdndStatus` or `XdndFinished` message's sender window (`data.l[0]`)
/// matches the currently active XDND target window or its validated `XdndProxy` window.
///
/// Rejects zero window IDs and stale replies from previously hovered windows after fast pointer
/// transitions across windows.
pub const fn xdnd_message_matches_target(
    msg_window: u64,
    active_target_window: u64,
    active_proxy_window: u64,
) -> bool {
    msg_window != 0 && (msg_window == active_target_window || msg_window == active_proxy_window)
}

/// Evaluates whether an `XdndFinished` reply confirms a completed drop under XDND v3..=v5.
///
/// Per XDND v5, `data.l[1]` bit `0` explicitly signals acceptance (`1`) or rejection (`0`), so a
/// v5 target clearing bit `0` must report cancellation even after `XdndDrop` was dispatched.
/// Earlier XDND v3/v4 targets leave `data.l[1]` unset and therefore confirm completion whenever
/// `drop_was_sent` is `true`.
pub const fn resolve_xdnd_finished_dropped(
    negotiated_version: i64,
    flags_word: i64,
    drop_was_sent: bool,
) -> bool {
    if !drop_was_sent {
        return false;
    }
    if negotiated_version >= 5 {
        (flags_word & 1) != 0
    } else {
        true
    }
}

/// Isolated Linux X11 XDND v5 native drag-and-drop source backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxX11DragBackend;

impl LinuxX11DragBackend {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::ffi::{CString, c_int, c_long, c_uint, c_ulong, c_void};
    use std::time::{Duration, Instant};

    use cbx_platform_shared::{
        ActiveNativeDragGuard, NativeDragData, NativeDragOutcome, encode_uri_list, is_http_url,
        x11_keymap_has_keycode,
    };

    use super::{
        XDND_DROP_FINISH_TIMEOUT, encode_xdnd_enter_flags, pack_xdnd_position_xy,
        parse_xdnd_status_accepts, resolve_xdnd_finished_dropped, xdnd_message_matches_target,
    };
    use crate::ffi::x11::{
        ANY_PROPERTY_TYPE, BUTTON_PRESS, BUTTON_PRESS_MASK, BUTTON_RELEASE, BUTTON_RELEASE_MASK,
        BUTTON1_MASK, CLIENT_MESSAGE, CURRENT_TIME, GRAB_MODE_ASYNC, MOTION_NOTIFY, NONE,
        POINTER_MOTION_MASK, PROP_MODE_REPLACE, SELECTION_NOTIFY, SELECTION_REQUEST, X11Api,
        XA_ATOM, XA_WINDOW, XClientMessageData, XClientMessageEvent, XEvent, XSelectionEvent,
        XSelectionRequestEvent, clong_to_i64, clong_to_ulong, i64_to_clong, load_x11_api,
        open_x11_display, read_single_long_prop_raw, u32_to_clong, ulong_to_clong, ulong_to_u64,
    };

    const XK_ESCAPE: c_ulong = 0xFF1B;

    struct XdndSessionCleanup<'a> {
        api: &'a X11Api,
        dpy: *mut c_void,
        src_win: c_ulong,
        pointer_grabbed: bool,
    }

    impl Drop for XdndSessionCleanup<'_> {
        fn drop(&mut self) {
            // SAFETY: Releases pointer grab, temporary source window, and private Display.
            unsafe {
                if self.pointer_grabbed {
                    let _ = (self.api.ungrab_pointer)(self.dpy, CURRENT_TIME);
                }
                if self.src_win != NONE {
                    let _ = (self.api.destroy_window)(self.dpy, self.src_win);
                }
                if !self.dpy.is_null() {
                    let _ = (self.api.close_display)(self.dpy);
                }
            }
        }
    }

    fn intern_atom(api: &X11Api, dpy: *mut c_void, name: &str) -> c_ulong {
        let Ok(cstr) = CString::new(name) else {
            return NONE;
        };
        // SAFETY: `dpy` is an active X11 Display and `cstr` is NUL-terminated.
        unsafe { (api.intern_atom)(dpy, cstr.as_ptr(), 0) }
    }

    fn xdnd_aware_version(
        api: &X11Api,
        dpy: *mut c_void,
        win: c_ulong,
        aware_atom: c_ulong,
    ) -> Option<c_long> {
        let min_ver = i64_to_clong(3);
        read_single_long_prop_raw(api, dpy, win, aware_atom, ANY_PROPERTY_TYPE)
            .filter(|&v| v >= min_ver)
    }

    fn resolve_xdnd_proxy(
        api: &X11Api,
        dpy: *mut c_void,
        win: c_ulong,
        proxy_atom: c_ulong,
    ) -> Option<c_ulong> {
        let proxy = clong_to_ulong(read_single_long_prop_raw(
            api, dpy, win, proxy_atom, XA_WINDOW,
        )?);
        if proxy == NONE {
            return None;
        }
        let check = clong_to_ulong(read_single_long_prop_raw(
            api, dpy, proxy, proxy_atom, XA_WINDOW,
        )?);
        (check == proxy).then_some(proxy)
    }

    #[derive(Clone, Copy)]
    struct ActiveXdndTarget {
        dispatch_win: c_ulong,
        target_win: c_ulong,
        version: c_long,
    }

    fn find_xdnd_target(
        api: &X11Api,
        dpy: *mut c_void,
        root: c_ulong,
        root_x: c_int,
        root_y: c_int,
        aware_atom: c_ulong,
        proxy_atom: c_ulong,
    ) -> Option<ActiveXdndTarget> {
        let max_ver = i64_to_clong(5);
        let mut cur = root;
        let mut best: Option<ActiveXdndTarget> = None;
        for _ in 0..16 {
            let mut dst_x = 0;
            let mut dst_y = 0;
            let mut child: c_ulong = 0;
            // SAFETY: Walks down the X11 window hierarchy beneath `(root_x, root_y)`.
            let ok = unsafe {
                (api.translate_coordinates)(
                    dpy, root, cur, root_x, root_y, &mut dst_x, &mut dst_y, &mut child,
                )
            };
            if ok == 0 || child == NONE {
                break;
            }
            let dispatch_win = resolve_xdnd_proxy(api, dpy, child, proxy_atom).unwrap_or(child);
            if let Some(ver) = xdnd_aware_version(api, dpy, dispatch_win, aware_atom) {
                best = Some(ActiveXdndTarget {
                    dispatch_win,
                    target_win: child,
                    version: ver.min(max_ver),
                });
            }
            cur = child;
        }
        best
    }

    fn is_keycode_pressed(api: &X11Api, dpy: *mut c_void, keycode: u8) -> bool {
        if keycode == 0 {
            return false;
        }
        let mut keymap = [0u8; 32];
        // SAFETY: `XQueryKeymap` writes 32 key-state bytes into `keymap`.
        unsafe {
            let _ = (api.query_keymap)(dpy, keymap.as_mut_ptr().cast());
        }
        x11_keymap_has_keycode(&keymap, keycode)
    }

    fn send_client_msg(
        api: &X11Api,
        dpy: *mut c_void,
        target: c_ulong,
        msg_type: c_ulong,
        data: [c_long; 5],
    ) {
        let mut ev = XEvent {
            client: XClientMessageEvent {
                event_type: CLIENT_MESSAGE,
                _serial: 0,
                _send_event: 1,
                _display: dpy,
                _window: target,
                message_type: msg_type,
                _format: 32,
                data: XClientMessageData { l: data },
            },
        };
        // SAFETY: Sends a fully initialized 32-bit XDND `ClientMessage` to `target`.
        unsafe {
            let _ = (api.send_event)(dpy, target, 0, 0, &mut ev);
            let _ = (api.flush)(dpy);
        }
    }

    pub(super) fn start_xdnd_drag(data: &NativeDragData) -> NativeDragOutcome {
        let (payload_bytes, uri_list_bytes, is_files) = match data {
            NativeDragData::Text(text) => {
                if text.is_empty() {
                    return NativeDragOutcome::Cancelled;
                }
                let trimmed = text.trim();
                let url_uri = is_http_url(trimmed).then(|| format!("{trimmed}\r\n").into_bytes());
                (text.as_bytes().to_vec(), url_uri, false)
            }
            NativeDragData::Files(paths) => {
                if paths.iter().all(|p| p.as_os_str().is_empty()) {
                    return NativeDragOutcome::Cancelled;
                }
                let encoded = encode_uri_list(paths);
                (encoded.clone(), Some(encoded), true)
            }
        };

        let Some(api) = load_x11_api() else {
            return NativeDragOutcome::Unsupported;
        };

        let dpy = open_x11_display(api);
        if dpy.is_null() {
            return NativeDragOutcome::Unsupported;
        }
        let mut cleanup = XdndSessionCleanup {
            api,
            dpy,
            src_win: NONE,
            pointer_grabbed: false,
        };

        // SAFETY: Operates exclusively on the private `Display*` returned by `open_x11_display`
        // (with process-wide Xlib thread locking already initialized); `cleanup` tears down on exit.
        unsafe {
            let root = (api.default_root_window)(dpy);
            let mut qr_root: c_ulong = 0;
            let mut qr_child: c_ulong = 0;
            let mut rx = 0;
            let mut ry = 0;
            let mut wx = 0;
            let mut wy = 0;
            let mut mask: c_uint = 0;
            let ptr_ok = (api.query_pointer)(
                dpy,
                root,
                &mut qr_root,
                &mut qr_child,
                &mut rx,
                &mut ry,
                &mut wx,
                &mut wy,
                &mut mask,
            );
            if ptr_ok == 0 || (mask & BUTTON1_MASK) == 0 {
                return NativeDragOutcome::Cancelled;
            }

            let _drag_flag_guard = ActiveNativeDragGuard::enter();

            let xdnd_aware = intern_atom(api, dpy, "XdndAware");
            let xdnd_proxy = intern_atom(api, dpy, "XdndProxy");
            let xdnd_selection = intern_atom(api, dpy, "XdndSelection");
            let xdnd_enter = intern_atom(api, dpy, "XdndEnter");
            let xdnd_type_list = intern_atom(api, dpy, "XdndTypeList");
            let xdnd_position = intern_atom(api, dpy, "XdndPosition");
            let xdnd_status = intern_atom(api, dpy, "XdndStatus");
            let xdnd_leave = intern_atom(api, dpy, "XdndLeave");
            let xdnd_drop = intern_atom(api, dpy, "XdndDrop");
            let xdnd_finished = intern_atom(api, dpy, "XdndFinished");
            let xdnd_action_copy = intern_atom(api, dpy, "XdndActionCopy");
            let targets_atom = intern_atom(api, dpy, "TARGETS");
            let uri_list_atom = intern_atom(api, dpy, "text/uri-list");

            let mime_atoms: Vec<c_ulong> = if is_files {
                vec![uri_list_atom]
            } else {
                let mut atoms = vec![
                    intern_atom(api, dpy, "UTF8_STRING"),
                    intern_atom(api, dpy, "text/plain;charset=utf-8"),
                    intern_atom(api, dpy, "text/plain;charset=UTF-8"),
                    intern_atom(api, dpy, "text/plain"),
                    intern_atom(api, dpy, "STRING"),
                ];
                if uri_list_bytes.is_some() {
                    atoms.push(uri_list_atom);
                }
                atoms
            };

            let src_win = (api.create_simple_window)(dpy, root, -10, -10, 1, 1, 0, 0, 0);
            if src_win == NONE {
                return NativeDragOutcome::Unsupported;
            }
            cleanup.src_win = src_win;

            let _ = (api.change_property)(
                dpy,
                src_win,
                xdnd_type_list,
                XA_ATOM,
                32,
                PROP_MODE_REPLACE,
                mime_atoms.as_ptr().cast(),
                mime_atoms.len() as c_int,
            );
            let _ = (api.set_selection_owner)(dpy, xdnd_selection, src_win, CURRENT_TIME);
            let grab_status = (api.grab_pointer)(
                dpy,
                root,
                0,
                (BUTTON_PRESS_MASK | BUTTON_RELEASE_MASK | POINTER_MOTION_MASK) as c_uint,
                GRAB_MODE_ASYNC,
                GRAB_MODE_ASYNC,
                NONE,
                NONE,
                CURRENT_TIME,
            );
            if grab_status != 0 {
                return NativeDragOutcome::Cancelled;
            }
            cleanup.pointer_grabbed = true;

            let esc_keycode = (api.keysym_to_keycode)(dpy, XK_ESCAPE);
            let mut current_target: Option<ActiveXdndTarget> = None;
            let mut target_accepts = false;
            let mut drop_sent_at: Option<Instant> = None;
            let mut last_event_time: c_ulong = CURRENT_TIME;
            let mut outcome = NativeDragOutcome::Cancelled;
            let loop_started = Instant::now();

            let update_target_and_position =
                |mx: c_int,
                 my: c_int,
                 event_time: c_ulong,
                 current_target: &mut Option<ActiveXdndTarget>,
                 target_accepts: &mut bool| {
                    let next_target =
                        find_xdnd_target(api, dpy, root, mx, my, xdnd_aware, xdnd_proxy);
                    if next_target.map(|t| t.dispatch_win) != current_target.map(|t| t.dispatch_win)
                    {
                        if let Some(prev) = *current_target {
                            send_client_msg(
                                api,
                                dpy,
                                prev.dispatch_win,
                                xdnd_leave,
                                [ulong_to_clong(src_win), 0, 0, 0, 0],
                            );
                        }
                        *current_target = next_target;
                        *target_accepts = false;
                        if let Some(new_t) = *current_target {
                            let flags = i64_to_clong(encode_xdnd_enter_flags(
                                clong_to_i64(new_t.version),
                                mime_atoms.len(),
                            ));
                            send_client_msg(
                                api,
                                dpy,
                                new_t.dispatch_win,
                                xdnd_enter,
                                [
                                    ulong_to_clong(src_win),
                                    flags,
                                    ulong_to_clong(mime_atoms.first().copied().unwrap_or(0)),
                                    ulong_to_clong(mime_atoms.get(1).copied().unwrap_or(0)),
                                    ulong_to_clong(mime_atoms.get(2).copied().unwrap_or(0)),
                                ],
                            );
                        }
                    }
                    if let Some(active) = *current_target {
                        let packed_xy = u32_to_clong(pack_xdnd_position_xy(mx, my));
                        send_client_msg(
                            api,
                            dpy,
                            active.dispatch_win,
                            xdnd_position,
                            [
                                ulong_to_clong(src_win),
                                0,
                                packed_xy,
                                ulong_to_clong(event_time),
                                ulong_to_clong(xdnd_action_copy),
                            ],
                        );
                    }
                };

            update_target_and_position(
                rx,
                ry,
                CURRENT_TIME,
                &mut current_target,
                &mut target_accepts,
            );

            let mut selection_transfer_served = false;
            let mut handle_selection_request = |req: XSelectionRequestEvent| {
                let prop = if req.property == NONE {
                    req.target
                } else {
                    req.property
                };
                let mut reply_prop = NONE;
                if req.target == targets_atom {
                    let mut supported = vec![targets_atom];
                    supported.extend_from_slice(&mime_atoms);
                    if let Ok(len) = c_int::try_from(supported.len()) {
                        let _ = (api.change_property)(
                            dpy,
                            req.requestor,
                            prop,
                            XA_ATOM,
                            32,
                            PROP_MODE_REPLACE,
                            supported.as_ptr().cast(),
                            len,
                        );
                        reply_prop = prop;
                    }
                } else if req.target == uri_list_atom
                    && let Some(uri_bytes) = uri_list_bytes.as_ref()
                {
                    if super::is_xdnd_single_property_len_safe(uri_bytes.len())
                        && let Ok(len) = c_int::try_from(uri_bytes.len())
                    {
                        let _ = (api.change_property)(
                            dpy,
                            req.requestor,
                            prop,
                            req.target,
                            8,
                            PROP_MODE_REPLACE,
                            uri_bytes.as_ptr(),
                            len,
                        );
                        reply_prop = prop;
                        selection_transfer_served = true;
                    }
                } else if mime_atoms.contains(&req.target)
                    && super::is_xdnd_single_property_len_safe(payload_bytes.len())
                    && let Ok(len) = c_int::try_from(payload_bytes.len())
                {
                    let _ = (api.change_property)(
                        dpy,
                        req.requestor,
                        prop,
                        req.target,
                        8,
                        PROP_MODE_REPLACE,
                        payload_bytes.as_ptr(),
                        len,
                    );
                    reply_prop = prop;
                    selection_transfer_served = true;
                }
                let mut notify = XEvent {
                    sel_notify: XSelectionEvent {
                        event_type: SELECTION_NOTIFY,
                        _serial: 0,
                        _send_event: 1,
                        _display: dpy,
                        _requestor: req.requestor,
                        selection: req.selection,
                        target: req.target,
                        property: reply_prop,
                        _time: req.time,
                    },
                };
                let _ = (api.send_event)(dpy, req.requestor, 0, 0, &mut notify);
                let _ = (api.flush)(dpy);
            };

            loop {
                if loop_started.elapsed() > Duration::from_secs(60) {
                    break;
                }
                if let Some(sent_at) = drop_sent_at
                    && sent_at.elapsed() > XDND_DROP_FINISH_TIMEOUT
                {
                    if selection_transfer_served {
                        outcome = NativeDragOutcome::Dropped;
                    }
                    break;
                }

                if (api.pending)(dpy) == 0 {
                    if drop_sent_at.is_none() {
                        if is_keycode_pressed(api, dpy, esc_keycode) {
                            if let Some(active) = current_target {
                                send_client_msg(
                                    api,
                                    dpy,
                                    active.dispatch_win,
                                    xdnd_leave,
                                    [ulong_to_clong(src_win), 0, 0, 0, 0],
                                );
                            }
                            outcome = NativeDragOutcome::Cancelled;
                            break;
                        }
                        let mut pmask: c_uint = 0;
                        let ok = (api.query_pointer)(
                            dpy,
                            root,
                            &mut qr_root,
                            &mut qr_child,
                            &mut rx,
                            &mut ry,
                            &mut wx,
                            &mut wy,
                            &mut pmask,
                        );
                        if ok != 0 && (pmask & BUTTON1_MASK) == 0 {
                            let _ = (api.ungrab_pointer)(dpy, CURRENT_TIME);
                            cleanup.pointer_grabbed = false;
                            if let Some(active) = current_target {
                                if target_accepts {
                                    send_client_msg(
                                        api,
                                        dpy,
                                        active.dispatch_win,
                                        xdnd_drop,
                                        [
                                            ulong_to_clong(src_win),
                                            0,
                                            ulong_to_clong(last_event_time),
                                            0,
                                            0,
                                        ],
                                    );
                                    drop_sent_at = Some(Instant::now());
                                    outcome = NativeDragOutcome::Dropped;
                                } else {
                                    send_client_msg(
                                        api,
                                        dpy,
                                        active.dispatch_win,
                                        xdnd_leave,
                                        [ulong_to_clong(src_win), 0, 0, 0, 0],
                                    );
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(4));
                    continue;
                }

                let mut ev = XEvent { pad: [0; 24] };
                let _ = (api.next_event)(dpy, &mut ev);
                match ev.event_type {
                    MOTION_NOTIFY if drop_sent_at.is_none() => {
                        last_event_time = ev.motion.time;
                        update_target_and_position(
                            ev.motion.x_root,
                            ev.motion.y_root,
                            ev.motion.time,
                            &mut current_target,
                            &mut target_accepts,
                        );
                    }
                    BUTTON_PRESS if drop_sent_at.is_none() && ev.button.button == 3 => {
                        if let Some(active) = current_target {
                            send_client_msg(
                                api,
                                dpy,
                                active.dispatch_win,
                                xdnd_leave,
                                [ulong_to_clong(src_win), 0, 0, 0, 0],
                            );
                        }
                        outcome = NativeDragOutcome::Cancelled;
                        break;
                    }
                    BUTTON_RELEASE if drop_sent_at.is_none() && ev.button.button == 1 => {
                        let drop_ts = if ev.button.time != NONE {
                            ev.button.time
                        } else {
                            last_event_time
                        };
                        let _ = (api.ungrab_pointer)(dpy, CURRENT_TIME);
                        cleanup.pointer_grabbed = false;
                        if let Some(active) = current_target {
                            if target_accepts {
                                send_client_msg(
                                    api,
                                    dpy,
                                    active.dispatch_win,
                                    xdnd_drop,
                                    [ulong_to_clong(src_win), 0, ulong_to_clong(drop_ts), 0, 0],
                                );
                                drop_sent_at = Some(Instant::now());
                            } else {
                                send_client_msg(
                                    api,
                                    dpy,
                                    active.dispatch_win,
                                    xdnd_leave,
                                    [ulong_to_clong(src_win), 0, 0, 0, 0],
                                );
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                    CLIENT_MESSAGE => {
                        let msg_win = ulong_to_u64(clong_to_ulong(ev.client.data.l[0]));
                        if ev.client.message_type == xdnd_status {
                            if drop_sent_at.is_none()
                                && let Some(active) = current_target
                                && xdnd_message_matches_target(
                                    msg_win,
                                    ulong_to_u64(active.target_win),
                                    ulong_to_u64(active.dispatch_win),
                                )
                            {
                                target_accepts =
                                    parse_xdnd_status_accepts(clong_to_i64(ev.client.data.l[1]));
                            }
                        } else if ev.client.message_type == xdnd_finished
                            && drop_sent_at.is_some()
                            && let Some(active) = current_target
                            && xdnd_message_matches_target(
                                msg_win,
                                ulong_to_u64(active.target_win),
                                ulong_to_u64(active.dispatch_win),
                            )
                        {
                            outcome = if resolve_xdnd_finished_dropped(
                                clong_to_i64(active.version),
                                clong_to_i64(ev.client.data.l[1]),
                                true,
                            ) {
                                NativeDragOutcome::Dropped
                            } else {
                                NativeDragOutcome::Cancelled
                            };
                            break;
                        }
                    }
                    SELECTION_REQUEST => {
                        handle_selection_request(ev.sel_req);
                    }
                    _ => {}
                }
            }

            tracing::debug!(is_files, ?outcome, "Linux X11 XDND drag finished");
            outcome
        }
    }
}

impl DragBackend for LinuxX11DragBackend {
    fn start_native_drag(&self, data: &NativeDragData) -> NativeDragOutcome {
        #[cfg(target_os = "linux")]
        {
            imp::start_xdnd_drag(data)
        }
        #[cfg(not(target_os = "linux"))]
        {
            match data {
                NativeDragData::Text(text) if text.is_empty() => NativeDragOutcome::Cancelled,
                NativeDragData::Files(paths) if paths.iter().all(|p| p.as_os_str().is_empty()) => {
                    NativeDragOutcome::Cancelled
                }
                _ => NativeDragOutcome::Unsupported,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn xdnd_position_packing_clamps_negative_and_overflow_coordinates() {
        assert_eq!(pack_xdnd_position_xy(1920, 1080), (1920u32 << 16) | 1080);
        assert_eq!(pack_xdnd_position_xy(0, 0), 0);
        assert_eq!(pack_xdnd_position_xy(-120, -45), 0);
        assert_eq!(pack_xdnd_position_xy(-1, 512), 512);
        assert_eq!(pack_xdnd_position_xy(800, -5), 800u32 << 16);
        assert_eq!(pack_xdnd_position_xy(70_000, 99_999), 0xFFFF_FFFF);
        assert_eq!(pack_xdnd_position_xy(0x1_0001, 42), (0xFFFF << 16) | 42);
    }

    #[test]
    fn xdnd_enter_status_finished_and_timeout_invariants_match_xdnd_v5_protocol() {
        assert_eq!(XDND_DROP_FINISH_TIMEOUT, Duration::from_millis(2_500));

        assert_eq!(encode_xdnd_enter_flags(5, 1), 5 << 24);
        assert_eq!(encode_xdnd_enter_flags(5, 5), (5 << 24) | 1);
        assert_eq!(encode_xdnd_enter_flags(9, 2), 5 << 24);
        assert_eq!(encode_xdnd_enter_flags(1, 4), (3 << 24) | 1);

        assert!(parse_xdnd_status_accepts(0b01));
        assert!(!parse_xdnd_status_accepts(0b10));
        assert!(resolve_xdnd_finished_dropped(5, 1, true));
        assert!(!resolve_xdnd_finished_dropped(5, 0, true));
        assert!(resolve_xdnd_finished_dropped(4, 0, true));
        assert!(resolve_xdnd_finished_dropped(3, 0, true));
        assert!(!resolve_xdnd_finished_dropped(5, 1, false));
        assert!(!resolve_xdnd_finished_dropped(4, 1, false));

        let backend = LinuxX11DragBackend::new();
        assert_eq!(
            backend.start_native_drag(&NativeDragData::Text(String::new())),
            NativeDragOutcome::Cancelled
        );
        assert_eq!(
            backend.start_native_drag(&NativeDragData::Files(Vec::new())),
            NativeDragOutcome::Cancelled
        );
        assert_eq!(
            backend.start_native_drag(&NativeDragData::Files(vec![PathBuf::new()])),
            NativeDragOutcome::Cancelled
        );
    }

    #[test]
    fn counterexample_xdnd_v5_rejection_and_stale_window_replies_are_handled_strictly() {
        // Under XDND v5, `XdndFinished` with bit 0 cleared (`flags_word == 0`) explicitly signals
        // the target rejected the drop even after `XdndDrop` was dispatched.
        assert!(!resolve_xdnd_finished_dropped(5, 0, true));
        assert!(!resolve_xdnd_finished_dropped(5, 0b10, true));
        assert!(resolve_xdnd_finished_dropped(5, 0b01, true));
        // Under XDND v3/v4, bit 0 is undefined and `drop_was_sent == true` confirms completion.
        assert!(resolve_xdnd_finished_dropped(4, 0, true));
        assert!(resolve_xdnd_finished_dropped(3, 0, true));

        // Stale `XdndStatus`/`XdndFinished` from previously hovered window `0x1001` must be
        // ignored once pointer moved to target `0x2002` (with proxy `0x2003`).
        assert!(!xdnd_message_matches_target(0x1001, 0x2002, 0x2003));
        assert!(!xdnd_message_matches_target(0, 0, 0x2003));
        assert!(xdnd_message_matches_target(0x2002, 0x2002, 0x2003));
        assert!(xdnd_message_matches_target(0x2003, 0x2002, 0x2003));
    }

    #[test]
    fn property_xdnd_finished_and_target_window_matching_invariants_hold() {
        for ver in 3_i64..=6 {
            for flags in [0_i64, 1, 2, 3, -2, -1] {
                for drop_sent in [false, true] {
                    let expected = if !drop_sent {
                        false
                    } else if ver >= 5 {
                        (flags & 1) != 0
                    } else {
                        true
                    };
                    assert_eq!(
                        resolve_xdnd_finished_dropped(ver, flags, drop_sent),
                        expected,
                        "mismatch for ver={ver}, flags={flags}, drop_sent={drop_sent}"
                    );
                }
            }
        }

        let mut seed: u64 = 0xD4A9_2026_1213_0004;
        for _ in 0..256 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let target = (seed & 0xFFFF) | 1;
            let proxy = ((seed >> 16) & 0xFFFF) | 1;
            let other = target.wrapping_add(proxy).wrapping_add(7) | 1;
            assert!(xdnd_message_matches_target(target, target, proxy));
            assert!(xdnd_message_matches_target(proxy, target, proxy));
            assert!(!xdnd_message_matches_target(0, target, proxy));
            if other != target && other != proxy {
                assert!(!xdnd_message_matches_target(other, target, proxy));
            }
        }
    }

    #[test]
    fn counterexample_xdnd_single_property_limit_rejects_oversized_payloads_before_bad_length() {
        assert!(is_xdnd_single_property_len_safe(0));
        assert!(is_xdnd_single_property_len_safe(MAX_XDND_SINGLE_PROP_BYTES));
        assert!(!is_xdnd_single_property_len_safe(
            MAX_XDND_SINGLE_PROP_BYTES + 1
        ));
        assert!(!is_xdnd_single_property_len_safe(usize::MAX));
    }
}
