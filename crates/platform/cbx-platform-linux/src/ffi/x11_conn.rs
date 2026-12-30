//! Shared mutex-serialized X11 control connection (`X11Conn`) for synchronous display geometry,
//! EWMH window framing, foreground focus queries, physical keymap polling, and XTest key injection.

use std::collections::HashMap;
use std::ffi::{CString, c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};
use std::ptr::null_mut;
use std::sync::Mutex;

use cbx_domain::{ScreenRect, WindowRole};
use cbx_platform_shared::global_window_roles;
use cbx_platform_shared::{should_use_x11_own_window_bridge, x11_keymap_has_keycode};

use super::resolve_linux_monitor_work_areas;
use super::x11::{
    ANY_PROPERTY_TYPE, CLIENT_MESSAGE, CURRENT_TIME, NONE, PROP_MODE_REPLACE, X11Api, XA_ATOM,
    XA_CARDINAL, XA_WINDOW, XClientMessageData, XClientMessageEvent, XEvent, close_x11_display,
    has_display_env, i64_to_clong, load_x11_api, open_x11_display, u64_to_ulong, ulong_to_clong,
    ulong_to_u64, ulong_to_usize, usize_to_ulong,
};

const REVERT_TO_POINTER_ROOT: c_int = 1;
const SUBSTRUCTURE_NOTIFY_MASK: c_long = 1 << 19;
const SUBSTRUCTURE_REDIRECT_MASK: c_long = 1 << 20;

fn focus_in_target_tree(
    target: c_ulong,
    mut focus: c_ulong,
    root: c_ulong,
    mut parent: impl FnMut(c_ulong) -> Option<c_ulong>,
) -> bool {
    for _ in 0..32 {
        if focus <= 1 || focus == root {
            return false;
        }
        if focus == target {
            return true;
        }
        let Some(next) = parent(focus) else {
            return false;
        };
        focus = next;
    }
    false
}

static SHARED_X11_CONN: Mutex<Option<X11Conn>> = Mutex::new(None);

pub(crate) struct X11Conn {
    api: &'static X11Api,
    dpy: *mut c_void,
    atoms: HashMap<&'static str, c_ulong>,
    xtest_supported: Option<bool>,
}

// SAFETY: `X11Conn` is exclusively accessed while holding `SHARED_X11_CONN`'s `Mutex`.
unsafe impl Send for X11Conn {}

impl Drop for X11Conn {
    fn drop(&mut self) {
        if !self.dpy.is_null() {
            // SAFETY: Closes the X11 Display connection opened in `open_x11_display`.
            unsafe {
                close_x11_display(self.api, self.dpy);
            }
            self.dpy = null_mut();
        }
    }
}

pub(crate) fn with_x11<R>(f: impl FnOnce(&mut X11Conn) -> R) -> Option<R> {
    if !has_display_env() {
        return None;
    }
    let api = load_x11_api()?;
    let mut guard = SHARED_X11_CONN.lock().ok()?;
    if guard.is_none() {
        let dpy = open_x11_display(api);
        if dpy.is_null() {
            return None;
        }
        *guard = Some(X11Conn {
            api,
            dpy,
            atoms: HashMap::with_capacity(24),
            xtest_supported: None,
        });
    }
    guard.as_mut().map(f)
}

/// Runs `f` against the shared X11 connection only when ClipboardX's own GPUI windows live on X11
/// (`WAYLAND_DISPLAY` unset or empty), avoiding futile XWayland `_NET_CLIENT_LIST` roundtrips when
/// GPUI runs as a native Wayland `wl_surface` client.
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "Consumed by Linux display own-window queries")
)]
pub(crate) fn with_own_x11_window<R>(f: impl FnOnce(&mut X11Conn) -> R) -> Option<R> {
    let has_non_empty_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let probe = if has_non_empty_wayland {
        Some("wayland")
    } else {
        None
    };
    if !should_use_x11_own_window_bridge(probe) {
        return None;
    }
    with_x11(f)
}

fn update_size_hints_minimum(hints: &mut [c_long; 18], min_w: i32, min_h: i32) -> bool {
    // ICCCM WM_SIZE_HINTS: PMinSize flag and physical minimum width/height.
    const P_MIN_SIZE: c_long = 1 << 4;
    let width = i64_to_clong(i64::from(min_w.max(1)));
    let height = i64_to_clong(i64::from(min_h.max(1)));
    if hints[0] & P_MIN_SIZE != 0 && hints[5] == width && hints[6] == height {
        return false;
    }
    hints[0] |= P_MIN_SIZE;
    hints[5] = width;
    hints[6] = height;
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PanelState {
    pub(crate) hidden: bool,
    pub(crate) skipped: bool,
}

impl PanelState {
    fn read(atoms: &[u64], hidden: c_ulong, taskbar: c_ulong, pager: c_ulong) -> Self {
        let has = |atom| atom != NONE && atoms.contains(&ulong_to_u64(atom));
        Self {
            hidden: has(hidden),
            skipped: has(taskbar) && has(pager),
        }
    }
}

impl X11Conn {
    pub(crate) fn root(&self) -> c_ulong {
        // SAFETY: `self.dpy` is an active X11 Display connection.
        unsafe { (self.api.default_root_window)(self.dpy) }
    }

    pub(crate) fn atom(&mut self, name: &'static str) -> c_ulong {
        if let Some(&cached) = self.atoms.get(name) {
            return cached;
        }
        let Ok(cstr) = CString::new(name) else {
            return NONE;
        };
        // SAFETY: `self.dpy` is valid and `cstr` is NUL-terminated.
        let id = unsafe { (self.api.intern_atom)(self.dpy, cstr.as_ptr(), 0) };
        if id != NONE {
            self.atoms.insert(name, id);
        }
        id
    }

    pub(crate) fn read_u64_prop(&self, win: c_ulong, prop: c_ulong, req_type: c_ulong) -> Vec<u64> {
        const MAX_PROP_LONGS: c_long = 65_536; // 256 KiB ceiling in 32-bit X11 property words
        let mut long_length: c_long = 4096;
        loop {
            let mut actual_type: c_ulong = 0;
            let mut actual_format: c_int = 0;
            let mut nitems: c_ulong = 0;
            let mut bytes_after: c_ulong = 0;
            let mut data: *mut c_uchar = null_mut();
            // SAFETY: Queries format-32 X11 property items and frees the Xlib buffer immediately.
            let status = unsafe {
                (self.api.get_window_property)(
                    self.dpy,
                    win,
                    prop,
                    0,
                    long_length,
                    0,
                    req_type,
                    &mut actual_type,
                    &mut actual_format,
                    &mut nitems,
                    &mut bytes_after,
                    &mut data,
                )
            };
            if status != 0 || data.is_null() {
                return Vec::new();
            }
            if bytes_after > 0 && long_length < MAX_PROP_LONGS {
                // SAFETY: Releases partial buffer before re-querying exact bounded property size.
                unsafe {
                    let _ = (self.api.free)(data.cast());
                }
                let extra_longs = i64_to_clong(
                    i64::try_from(ulong_to_u64(bytes_after).div_ceil(4))
                        .unwrap_or(i64::from(MAX_PROP_LONGS as i32)),
                );
                long_length = long_length.saturating_add(extra_longs).min(MAX_PROP_LONGS);
                continue;
            }
            let mut out = Vec::new();
            if actual_format == 32 && nitems > 0 {
                let count = ulong_to_usize(nitems);
                out.reserve(count);
                let step = std::mem::size_of::<c_ulong>();
                for i in 0..count {
                    // SAFETY: Format-32 values are stored as packed `c_ulong` words by Xlib.
                    let val =
                        unsafe { std::ptr::read_unaligned(data.add(i * step).cast::<c_ulong>()) };
                    out.push(ulong_to_u64(val));
                }
            }
            // SAFETY: Releases the property buffer allocated by `XGetWindowProperty`.
            unsafe {
                let _ = (self.api.free)(data.cast());
            }
            return out;
        }
    }

    pub(crate) fn read_bytes_prop(&self, win: c_ulong, prop: c_ulong) -> Vec<u8> {
        const MAX_PROP_LONGS: c_long = 65_536; // 256 KiB ceiling in 32-bit X11 property words
        let mut long_length: c_long = 1024;
        loop {
            let mut actual_type: c_ulong = 0;
            let mut actual_format: c_int = 0;
            let mut nitems: c_ulong = 0;
            let mut bytes_after: c_ulong = 0;
            let mut data: *mut c_uchar = null_mut();
            // SAFETY: Queries format-8 X11 property bytes and frees the Xlib buffer immediately.
            let status = unsafe {
                (self.api.get_window_property)(
                    self.dpy,
                    win,
                    prop,
                    0,
                    long_length,
                    0,
                    ANY_PROPERTY_TYPE,
                    &mut actual_type,
                    &mut actual_format,
                    &mut nitems,
                    &mut bytes_after,
                    &mut data,
                )
            };
            if status != 0 || data.is_null() {
                return Vec::new();
            }
            if bytes_after > 0 && long_length < MAX_PROP_LONGS {
                // SAFETY: Releases partial buffer before re-querying exact bounded property size.
                unsafe {
                    let _ = (self.api.free)(data.cast());
                }
                let extra_longs = i64_to_clong(
                    i64::try_from(ulong_to_u64(bytes_after).div_ceil(4))
                        .unwrap_or(i64::from(MAX_PROP_LONGS as i32)),
                );
                long_length = long_length.saturating_add(extra_longs).min(MAX_PROP_LONGS);
                continue;
            }
            let out = if actual_format == 8 && nitems > 0 {
                // SAFETY: `actual_format == 8` guarantees `nitems` readable bytes.
                unsafe { std::slice::from_raw_parts(data, ulong_to_usize(nitems)) }.to_vec()
            } else {
                Vec::new()
            };
            // SAFETY: Releases the property buffer allocated by `XGetWindowProperty`.
            unsafe {
                let _ = (self.api.free)(data.cast());
            }
            return out;
        }
    }

    pub(crate) fn active_window(&mut self) -> Option<c_ulong> {
        self.ewmh_active_window()
            .or_else(|| self.input_focus_window())
    }

    pub(crate) fn ewmh_active_window(&mut self) -> Option<c_ulong> {
        let atom = self.atom("_NET_ACTIVE_WINDOW");
        self.read_u64_prop(self.root(), atom, XA_WINDOW)
            .first()
            .copied()
            .filter(|&win| win != 0)
            .map(u64_to_ulong)
    }

    /// Returns the current X11 keyboard input focus window (`XGetInputFocus`).
    ///
    /// Supplements `_NET_ACTIVE_WINDOW` for bare X11 sessions without an EWMH WM and for
    /// transient override-redirect popups owned by this process.
    pub(crate) fn input_focus_window(&self) -> Option<c_ulong> {
        let mut focus_win: c_ulong = 0;
        let mut revert: c_int = 0;
        // SAFETY: Queries the X server's current keyboard focus window on `self.dpy`.
        unsafe {
            let _ = (self.api.get_input_focus)(self.dpy, &mut focus_win, &mut revert);
        }
        if focus_win > 1 { Some(focus_win) } else { None }
    }

    /// EWMH may still name a destroyed window. Require a live keyboard focus in its subtree.
    pub(crate) fn keyboard_target_matches(&mut self, target: c_ulong) -> bool {
        let root = self.root();
        if target <= 1 || target == root || self.active_window() != Some(target) {
            return false;
        }
        let Some(focus) = self.input_focus_window() else {
            return false;
        };
        focus_in_target_tree(target, focus, root, |child| {
            let mut tree_root = 0;
            let mut parent = 0;
            let mut children = null_mut();
            let mut count = 0;
            // SAFETY: All outputs are writable and belong to this synchronous Xlib call.
            let ok = unsafe {
                (self.api.query_tree)(
                    self.dpy,
                    child,
                    &mut tree_root,
                    &mut parent,
                    &mut children,
                    &mut count,
                )
            };
            if !children.is_null() {
                // SAFETY: XQueryTree returns a caller-owned Xlib array, freed exactly once.
                unsafe {
                    (self.api.free)(children.cast());
                }
            }
            (ok != 0 && tree_root == root).then_some(parent)
        }) && self.input_focus_window() == Some(focus)
    }

    pub(crate) fn window_pid(&mut self, win: c_ulong) -> Option<u32> {
        let atom = self.atom("_NET_WM_PID");
        self.read_u64_prop(win, atom, XA_CARDINAL)
            .first()
            .and_then(|&v| u32::try_from(v).ok())
            .filter(|&pid| pid > 0)
    }

    pub(crate) fn read_window_title(&mut self, win: c_ulong) -> Option<String> {
        let net_wm_name = self.atom("_NET_WM_NAME");
        let bytes = self.read_bytes_prop(win, net_wm_name);
        if !bytes.is_empty() {
            let text = String::from_utf8_lossy(&bytes);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        let wm_name = self.atom("WM_NAME");
        let fallback = self.read_bytes_prop(win, wm_name);
        if !fallback.is_empty() {
            let text = String::from_utf8_lossy(&fallback);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        None
    }

    fn net_wm_state(&mut self, win: c_ulong) -> Vec<u64> {
        let wm_state = self.atom("_NET_WM_STATE");
        if wm_state == NONE {
            Vec::new()
        } else {
            self.read_u64_prop(win, wm_state, XA_ATOM)
        }
    }

    pub(crate) fn window_has_net_wm_state(
        &mut self,
        win: c_ulong,
        state_name: &'static str,
    ) -> bool {
        let atom = self.atom(state_name);
        atom != NONE && self.net_wm_state(win).contains(&ulong_to_u64(atom))
    }

    pub(crate) fn panel_state(&mut self, win: c_ulong) -> PanelState {
        PanelState::read(
            &self.net_wm_state(win),
            self.atom("_NET_WM_STATE_HIDDEN"),
            self.atom("_NET_WM_STATE_SKIP_TASKBAR"),
            self.atom("_NET_WM_STATE_SKIP_PAGER"),
        )
    }

    pub(crate) fn window_rect(&self, win: c_ulong) -> Option<ScreenRect> {
        let mut geom_root: c_ulong = 0;
        let mut x: c_int = 0;
        let mut y: c_int = 0;
        let mut w: c_uint = 0;
        let mut h: c_uint = 0;
        let mut border: c_uint = 0;
        let mut depth: c_uint = 0;
        // SAFETY: Queries window width and height on `self.dpy`.
        let ok = unsafe {
            (self.api.get_geometry)(
                self.dpy,
                win,
                &mut geom_root,
                &mut x,
                &mut y,
                &mut w,
                &mut h,
                &mut border,
                &mut depth,
            )
        };
        if ok == 0 || w == 0 || h == 0 {
            return None;
        }
        let (root_x, root_y) = self.window_origin(win)?;
        Some((
            root_x,
            root_y,
            root_x.saturating_add(w as i32),
            root_y.saturating_add(h as i32),
        ))
    }

    fn window_origin(&self, win: c_ulong) -> Option<(i32, i32)> {
        let mut root_x: c_int = 0;
        let mut root_y: c_int = 0;
        let mut child: c_ulong = 0;
        // SAFETY: Translates `(0, 0)` of `win` into root-window screen coordinates.
        let tr = unsafe {
            (self.api.translate_coordinates)(
                self.dpy,
                win,
                self.root(),
                0,
                0,
                &mut root_x,
                &mut root_y,
                &mut child,
            )
        };
        (tr != 0).then_some((root_x, root_y))
    }

    fn query_pointer_state(&self) -> Option<(i32, i32, c_uint)> {
        let mut qr_root: c_ulong = 0;
        let mut qr_child: c_ulong = 0;
        let mut rx: c_int = 0;
        let mut ry: c_int = 0;
        let mut wx: c_int = 0;
        let mut wy: c_int = 0;
        let mut mask: c_uint = 0;
        // SAFETY: Queries global pointer coordinates and button/modifier bitmask on the root window.
        let ok = unsafe {
            (self.api.query_pointer)(
                self.dpy,
                self.root(),
                &mut qr_root,
                &mut qr_child,
                &mut rx,
                &mut ry,
                &mut wx,
                &mut wy,
                &mut mask,
            )
        };
        if ok != 0 { Some((rx, ry, mask)) } else { None }
    }

    pub(crate) fn query_pointer_root(&self) -> Option<(i32, i32)> {
        self.query_pointer_state().map(|(rx, ry, _)| (rx, ry))
    }

    pub(crate) fn query_pointer_mask(&self) -> Option<c_uint> {
        self.query_pointer_state().map(|(_, _, mask)| mask)
    }

    pub(crate) fn ungrab_pointer(&self) {
        // SAFETY: Releases any active toolkit button grab before requesting `_NET_WM_MOVERESIZE`.
        unsafe {
            let _ = (self.api.ungrab_pointer)(self.dpy, CURRENT_TIME);
        }
    }

    pub(crate) fn send_root_client_msg(
        &self,
        target_win: c_ulong,
        msg_type: c_ulong,
        data: [c_long; 5],
    ) {
        let mut ev = XEvent {
            client: XClientMessageEvent {
                event_type: CLIENT_MESSAGE,
                _serial: 0,
                _send_event: 1,
                _display: self.dpy,
                _window: target_win,
                message_type: msg_type,
                _format: 32,
                data: XClientMessageData { l: data },
            },
        };
        // SAFETY: Dispatches a 32-bit EWMH `ClientMessage` to the root window.
        unsafe {
            let _ = (self.api.send_event)(
                self.dpy,
                self.root(),
                0,
                SUBSTRUCTURE_REDIRECT_MASK | SUBSTRUCTURE_NOTIFY_MASK,
                &mut ev,
            );
            let _ = (self.api.flush)(self.dpy);
        }
    }

    pub(crate) fn set_window_above(&mut self, win: c_ulong, above: bool) {
        let wm_state = self.atom("_NET_WM_STATE");
        let state_above = self.atom("_NET_WM_STATE_ABOVE");
        let action: c_long = if above { 1 } else { 0 };
        self.send_root_client_msg(
            win,
            wm_state,
            [action, ulong_to_clong(state_above), 0, 1, 0],
        );
    }

    pub(crate) fn set_window_skip_taskbar_and_pager(&mut self, win: c_ulong) {
        let wm_state = self.atom("_NET_WM_STATE");
        let skip_taskbar = self.atom("_NET_WM_STATE_SKIP_TASKBAR");
        let skip_pager = self.atom("_NET_WM_STATE_SKIP_PAGER");
        self.send_root_client_msg(
            win,
            wm_state,
            [
                1,
                ulong_to_clong(skip_taskbar),
                ulong_to_clong(skip_pager),
                2,
                0,
            ],
        );
    }

    /// Pre-populates `_NET_WM_STATE` directly via `XChangeProperty` before mapping or remapping
    /// `win` so EWMH window managers apply `SKIP_TASKBAR`, `SKIP_PAGER`, and optional `ABOVE`
    /// atomically on first frame without flashing a taskbar entry.
    fn pre_map_net_wm_state(&mut self, win: c_ulong, above: bool) {
        let wm_state = self.atom("_NET_WM_STATE");
        let skip_taskbar = self.atom("_NET_WM_STATE_SKIP_TASKBAR");
        let skip_pager = self.atom("_NET_WM_STATE_SKIP_PAGER");
        let state_above = self.atom("_NET_WM_STATE_ABOVE");
        if wm_state == NONE || skip_taskbar == NONE || skip_pager == NONE {
            return;
        }
        let mut atoms = [0 as c_long; 3];
        atoms[0] = ulong_to_clong(skip_taskbar);
        atoms[1] = ulong_to_clong(skip_pager);
        let count = if above && state_above != NONE {
            atoms[2] = ulong_to_clong(state_above);
            3
        } else {
            2
        };
        // SAFETY: `atoms[..count]` holds valid `c_long` atom identifiers for `format = 32`.
        unsafe {
            let _ = (self.api.change_property)(
                self.dpy,
                win,
                wm_state,
                XA_ATOM,
                32,
                PROP_MODE_REPLACE,
                atoms.as_ptr().cast::<c_uchar>(),
                count,
            );
            let _ = (self.api.flush)(self.dpy);
        }
    }

    /// Updates the current stage's minimum while retaining the renderer's maximum and WM hints.
    pub(crate) fn set_window_minimum_size(&mut self, win: c_ulong, min_w: i32, min_h: i32) {
        let wm_normal_hints = self.atom("WM_NORMAL_HINTS");
        let wm_size_hints = self.atom("WM_SIZE_HINTS");
        if wm_normal_hints == NONE || wm_size_hints == NONE {
            return;
        }
        let mut hints = [0 as c_long; 18];
        let properties = self.read_u64_prop(win, wm_normal_hints, wm_size_hints);
        for (hint, property) in hints.iter_mut().zip(properties) {
            *hint = i64_to_clong(i64::from(property as i32));
        }
        if !update_size_hints_minimum(&mut hints, min_w, min_h) {
            return;
        }
        // SAFETY: Xlib consumes 18 valid native long slots for this format-32 property.
        unsafe {
            let _ = (self.api.change_property)(
                self.dpy,
                win,
                wm_normal_hints,
                wm_size_hints,
                32,
                PROP_MODE_REPLACE,
                hints.as_ptr().cast::<c_uchar>(),
                18,
            );
            let _ = (self.api.flush)(self.dpy);
        }
    }

    /// Writes `_MOTIF_WM_HINTS` with `MWM_HINTS_DECORATIONS` set and `decorations = 0` so
    /// WM-managed floating windows drop server titlebars and borders without triggering CSD insets.
    pub(crate) fn set_window_borderless_motif_hints(&mut self, win: c_ulong, hints: [u32; 5]) {
        let motif_atom = self.atom("_MOTIF_WM_HINTS");
        if motif_atom == NONE {
            return;
        }
        // Xlib `format = 32` expects an array of `c_long` elements regardless of pointer width.
        let raw: [c_long; 5] = hints.map(|v| i64_to_clong(i64::from(v)));
        // SAFETY: `raw` holds 5 valid `c_long` values for `format = 32` `XChangeProperty`.
        unsafe {
            let _ = (self.api.change_property)(
                self.dpy,
                win,
                motif_atom,
                motif_atom,
                32,
                PROP_MODE_REPLACE,
                raw.as_ptr().cast::<c_uchar>(),
                5,
            );
            let _ = (self.api.flush)(self.dpy);
        }
    }

    /// Marks a WM-managed panel as `_NET_WM_WINDOW_TYPE_UTILITY` so stacking and tiling window
    /// managers keep it floating while supporting `_NET_ACTIVE_WINDOW` and `_NET_WM_MOVERESIZE`.
    pub(crate) fn set_window_type_utility(&mut self, win: c_ulong) {
        let type_atom = self.atom("_NET_WM_WINDOW_TYPE");
        let utility_atom = self.atom("_NET_WM_WINDOW_TYPE_UTILITY");
        if type_atom == NONE || utility_atom == NONE {
            return;
        }
        let raw: [c_long; 1] = [ulong_to_clong(utility_atom)];
        // SAFETY: `raw` holds 1 valid `c_long` atom for `format = 32` `XChangeProperty`.
        unsafe {
            let _ = (self.api.change_property)(
                self.dpy,
                win,
                type_atom,
                XA_ATOM,
                32,
                PROP_MODE_REPLACE,
                raw.as_ptr().cast::<c_uchar>(),
                1,
            );
            let _ = (self.api.flush)(self.dpy);
        }
    }

    /// Applies frameless floating chrome to a WM-managed X11 panel window.
    pub(crate) fn apply_borderless_floating_chrome(&mut self, win: c_ulong, motif_hints: [u32; 5]) {
        self.set_window_borderless_motif_hints(win, motif_hints);
        self.set_window_type_utility(win);
        if !self.window_has_net_wm_state(win, "_NET_WM_STATE_HIDDEN") {
            self.pre_map_net_wm_state(win, false);
        }
        self.set_window_skip_taskbar_and_pager(win);
    }

    pub(crate) fn show_panel(
        &mut self,
        win: c_ulong,
        hints: [u32; 5],
        above: Option<bool>,
        activate: bool,
    ) {
        let state = self.panel_state(win);
        // A minimized client retains its decorations and manager-owned state.
        // Avoid a redundant reconfigure ahead of the keyboard focus request.
        if !state.hidden {
            self.set_window_borderless_motif_hints(win, hints);
            self.pre_map_net_wm_state(win, above.unwrap_or(false));
        }
        if activate {
            self.activate_window(win);
        } else {
            self.map_raised(win);
        }
        if !state.hidden || !state.skipped {
            self.set_window_skip_taskbar_and_pager(win);
        }
        if let Some(above) = above {
            self.set_window_above(win, above);
        }
    }

    pub(crate) fn activate_window(&mut self, win: c_ulong) {
        // SAFETY: Maps `win` back to NormalState before dispatching `_NET_ACTIVE_WINDOW` so
        // EWMH window managers do not ignore activation on a resident unmapped window.
        unsafe {
            let _ = (self.api.map_raised)(self.dpy, win);
        }
        let active_atom = self.atom("_NET_ACTIVE_WINDOW");
        // EWMH source indication `2` (pager/utility) bypasses focus-stealing suppression in
        // Mutter/KWin when restoring focus on explicit user summon or paste-back.
        self.send_root_client_msg(win, active_atom, [2, ulong_to_clong(CURRENT_TIME), 0, 0, 0]);
        // SAFETY: Raises and requests X11 keyboard input focus for `win`.
        unsafe {
            let _ = (self.api.raise_window)(self.dpy, win);
            let _ = (self.api.set_input_focus)(self.dpy, win, REVERT_TO_POINTER_ROOT, CURRENT_TIME);
            let _ = (self.api.flush)(self.dpy);
        }
    }

    pub(crate) fn move_window(&self, win: c_ulong, x: i32, y: i32) {
        // SAFETY: Moves `win` without changing its dimensions or focus state.
        unsafe {
            let _ = (self.api.move_window)(self.dpy, win, x, y);
            let _ = (self.api.flush)(self.dpy);
        }
    }

    pub(crate) fn move_resize_window(&self, win: c_ulong, x: i32, y: i32, w: i32, h: i32) {
        // SAFETY: Atomically updates `win` position and non-zero size on `self.dpy`.
        unsafe {
            let _ = (self.api.move_resize_window)(
                self.dpy,
                win,
                x,
                y,
                w.max(24) as c_uint,
                h.max(24) as c_uint,
            );
            let _ = (self.api.flush)(self.dpy);
        }
    }

    pub(crate) fn map_raised(&self, win: c_ulong) {
        // SAFETY: Maps and raises `win` on `self.dpy`.
        unsafe {
            let _ = (self.api.map_raised)(self.dpy, win);
            let _ = (self.api.flush)(self.dpy);
        }
    }

    pub(crate) fn unmap_window(&self, win: c_ulong) {
        // SAFETY: Unmaps `win` while preserving its backing surface.
        unsafe {
            let _ = (self.api.unmap_window)(self.dpy, win);
            let _ = (self.api.flush)(self.dpy);
        }
    }

    pub(crate) fn flush(&self) {
        // SAFETY: Flushes pending Xlib output buffer on `self.dpy`.
        unsafe {
            let _ = (self.api.flush)(self.dpy);
        }
    }

    pub(crate) fn sync(&self) {
        // SAFETY: Flushes and synchronizes all pending X11 requests on `self.dpy`.
        unsafe {
            let _ = (self.api.sync)(self.dpy, 0);
        }
    }

    fn query_xrandr_crtc_rects(&self) -> Option<Vec<ScreenRect>> {
        let get_res = self.api.xrr_get_screen_resources_current?;
        let free_res = self.api.xrr_free_screen_resources?;
        let get_crtc = self.api.xrr_get_crtc_info?;
        let free_crtc = self.api.xrr_free_crtc_info?;

        // SAFETY: Queries current XRandR screen resources without forcing hardware reprobe.
        let res_ptr = unsafe { get_res(self.dpy, self.root()) };
        if res_ptr.is_null() {
            return None;
        }
        // SAFETY: `res_ptr` is non-null and points to a valid `XrrScreenResources` struct.
        let (ncrtc, crtcs_ptr) = unsafe { ((*res_ptr).ncrtc, (*res_ptr).crtcs) };
        let mut rects = Vec::new();
        if ncrtc > 0 && !crtcs_ptr.is_null() {
            // SAFETY: `crtcs_ptr` holds `ncrtc` XIDs owned by `res_ptr`.
            let crtc_ids = unsafe { std::slice::from_raw_parts(crtcs_ptr, ncrtc as usize) };
            for &crtc_id in crtc_ids {
                // SAFETY: Queries CRTC geometry for `crtc_id` against `res_ptr`.
                let info_ptr = unsafe { get_crtc(self.dpy, res_ptr, crtc_id) };
                if info_ptr.is_null() {
                    continue;
                }
                // SAFETY: `info_ptr` is non-null until `free_crtc` is called below.
                let info = unsafe { &*info_ptr };
                if info.mode != NONE && info.noutput > 0 && info.width > 0 && info.height > 0 {
                    let w = i32::try_from(info.width).unwrap_or(i32::MAX);
                    let h = i32::try_from(info.height).unwrap_or(i32::MAX);
                    rects.push((
                        info.x,
                        info.y,
                        info.x.saturating_add(w),
                        info.y.saturating_add(h),
                    ));
                }
                // SAFETY: Balances `XRRGetCrtcInfo` with `XRRFreeCrtcInfo`.
                unsafe {
                    free_crtc(info_ptr);
                }
            }
        }
        // SAFETY: Balances `XRRGetScreenResourcesCurrent` with `XRRFreeScreenResources`.
        unsafe {
            free_res(res_ptr);
        }
        if rects.is_empty() { None } else { Some(rects) }
    }

    fn query_xrandr_monitor_rects(&self) -> Option<Vec<ScreenRect>> {
        let (get_mons, free_mons) = (self.api.xrr_get_monitors?, self.api.xrr_free_monitors?);
        let mut nmon: c_int = 0;
        // SAFETY: Enumerates active XRandR monitors and frees the buffer immediately.
        let ptr = unsafe { get_mons(self.dpy, self.root(), 1, &mut nmon) };
        if ptr.is_null() || nmon <= 0 {
            if !ptr.is_null() {
                // SAFETY: Frees non-null buffer returned by `XRRGetMonitors`.
                unsafe {
                    free_mons(ptr);
                }
            }
            return None;
        }
        // SAFETY: `ptr` holds `nmon` initialized `XrrMonitorInfo` items.
        let slice = unsafe { std::slice::from_raw_parts(ptr, nmon as usize) };
        let mut rects = Vec::with_capacity(slice.len());
        for mon in slice {
            if mon.width > 0 && mon.height > 0 {
                rects.push((
                    mon.x,
                    mon.y,
                    mon.x.saturating_add(mon.width),
                    mon.y.saturating_add(mon.height),
                ));
            }
        }
        // SAFETY: Balances `XRRGetMonitors` with `XRRFreeMonitors`.
        unsafe {
            free_mons(ptr);
        }
        if rects.is_empty() { None } else { Some(rects) }
    }

    pub(crate) fn query_xrandr_displays(&self) -> Option<Vec<ScreenRect>> {
        self.query_xrandr_crtc_rects()
            .or_else(|| self.query_xrandr_monitor_rects())
    }

    pub(crate) fn default_screen_dimensions(&self) -> Option<(i32, i32)> {
        // SAFETY: Queries default X11 screen dimensions in pixels.
        let (w, h) = unsafe {
            let scr = (self.api.default_screen)(self.dpy);
            (
                (self.api.display_width)(self.dpy, scr),
                (self.api.display_height)(self.dpy, scr),
            )
        };
        if w > 0 && h > 0 { Some((w, h)) } else { None }
    }

    pub(crate) fn query_all_monitor_work_areas(&mut self) -> Vec<ScreenRect> {
        let net_workarea_atom = self.atom("_NET_WORKAREA");
        let workarea_raw = self.read_u64_prop(self.root(), net_workarea_atom, XA_CARDINAL);
        let monitors = self.query_xrandr_displays();
        resolve_linux_monitor_work_areas(
            monitors.as_deref(),
            &workarea_raw,
            self.default_screen_dimensions(),
        )
    }

    pub(crate) fn resolve_main_window(&mut self) -> Option<c_ulong> {
        // A successful translation validates the window against this root without
        // a second round trip for dimensions that the caller will discard.
        self.resolve_main_with(Self::window_origin)
            .map(|(win, _)| win)
    }

    pub(crate) fn resolve_main_geometry(&mut self) -> Option<(c_ulong, ScreenRect)> {
        self.resolve_main_with(Self::window_rect)
    }

    fn resolve_main_with<T>(&self, query: fn(&Self, c_ulong) -> Option<T>) -> Option<(c_ulong, T)> {
        let roles = global_window_roles();
        let raw = roles.main_handle_lock_free();
        if raw == 0 {
            return None;
        }
        let win = usize_to_ulong(raw);
        if let Some(value) = query(self, win) {
            Some((win, value))
        } else {
            let _ = roles.unbind_role(WindowRole::Main, Some(raw));
            None
        }
    }

    pub(crate) fn resolve_role_window(&mut self, role: WindowRole) -> Option<c_ulong> {
        if role == WindowRole::Main {
            return self.resolve_main_window();
        }
        let roles = global_window_roles();
        let raw = if role.is_transient_popup() {
            roles.active_transient_popup()
        } else {
            roles.get(role)
        };
        if raw == 0 {
            return None;
        }
        let bound = roles.role_of(raw)?;
        if bound != role && !(bound.is_transient_popup() && role.is_transient_popup()) {
            return None;
        }
        let win = usize_to_ulong(raw);
        if self.window_rect(win).is_some() {
            Some(win)
        } else {
            super::unbind_popup_role(bound, Some(raw));
            None
        }
    }

    pub(crate) fn read_keymap(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        // SAFETY: `XQueryKeymap` populates 32 bytes representing active physical keycodes.
        unsafe {
            let _ = (self.api.query_keymap)(self.dpy, out.as_mut_ptr().cast::<c_char>());
        }
        out
    }

    pub(crate) fn keysym_to_keycode(&self, keysym: c_ulong) -> u8 {
        // SAFETY: Translates an X11 KeySym into a hardware keycode (`0` if unmapped).
        unsafe { (self.api.keysym_to_keycode)(self.dpy, keysym) }
    }

    pub(crate) fn keymap_is_any_sym_down(&self, keymap: &[u8; 32], syms: &[u64]) -> bool {
        syms.iter().any(|&sym| {
            let kc = self.keysym_to_keycode(u64_to_ulong(sym));
            x11_keymap_has_keycode(keymap, kc)
        })
    }

    pub(crate) fn xtest_supported(&mut self) -> bool {
        if let Some(cached) = self.xtest_supported {
            return cached;
        }
        // SAFETY: The shared connection stays locked and open throughout the query.
        let supported = unsafe { super::x11::query_xtest(self.api, self.dpy) };
        self.xtest_supported = Some(supported);
        supported
    }

    pub(crate) fn xtest_fake_key(&self, keycode: u8, is_press: bool) -> bool {
        // SAFETY: The shared connection stays locked and open throughout the request.
        unsafe { super::x11::send_xtest_key(self.api, self.dpy, keycode, is_press) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_flags_require_both_skip_atoms_in_the_same_snapshot() {
        for mask in 0..8 {
            let atoms: Vec<_> = [1, 2, 4].into_iter().filter(|a| mask & a != 0).collect();
            let state = PanelState::read(&atoms, 1, 2, 4);
            assert_eq!(state.hidden, mask & 1 != 0);
            assert_eq!(state.skipped, mask & 6 == 6);
        }
        let missing = PanelState::read(&[0, 2, 2], NONE, 2, NONE);
        assert!(!missing.hidden && !missing.skipped);
    }

    #[test]
    fn changes_only_the_stage_minimum_and_skips_an_identical_update() {
        let mut hints = [0 as c_long; 18];
        hints[0] = (1 << 5) | (1 << 8);
        hints[7] = 4096;
        hints[8] = 8192;
        hints[15] = 64;
        let mut expected = hints;

        assert!(update_size_hints_minimum(&mut hints, 38, 58));
        expected[0] |= 1 << 4;
        expected[5] = 38;
        expected[6] = 58;
        assert_eq!(hints, expected);
        assert!(!update_size_hints_minimum(&mut hints, 38, 58));

        assert!(update_size_hints_minimum(&mut hints, 390, 660));
        expected[5] = 390;
        expected[6] = 660;
        assert_eq!(hints, expected);
        assert!(update_size_hints_minimum(&mut hints, 57, 87));
        expected[5] = 57;
        expected[6] = 87;
        assert_eq!(hints, expected);
    }
}

#[cfg(test)]
mod keyboard_focus_tests {
    use super::focus_in_target_tree;

    #[test]
    fn keyboard_focus_requires_target_or_descendant_and_rejects_stale_hints() {
        let parent = |w| match w {
            11 => Some(10),
            12 => Some(11),
            20 => Some(2),
            _ => None,
        };
        for focus in [10, 11, 12] {
            assert!(focus_in_target_tree(10, focus, 2, parent));
        }
        for focus in [0, 1, 2, 20, 30] {
            assert!(!focus_in_target_tree(10, focus, 2, parent));
        }
        assert!(!focus_in_target_tree(10, 20, 2, Some));
    }
}
