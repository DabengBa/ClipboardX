//! Native X11 clipboard protocol workers (`XFixesSelectSelectionInput` event watcher, bounded
//! `XConvertSelection` + `INCR` reader, and resident `CLIPBOARD` selection owner) built atop the
//! deduplicated [`super::x11`] dynamic FFI table.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_int, c_long, c_uchar, c_ulong, c_void};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cbx_model::{
    CapturedNativeFormat, ClipboardEventHandler, ClipboardPayload, ClipboardSensitivity,
    ClipboardWatchMode, ClipboardWriteBatch, MAX_SINGLE_NATIVE_FORMAT_BYTES,
    MAX_TOTAL_NATIVE_BATCH_BYTES, OsKind, PlatformError,
};
use cbx_platform_shared::{
    CaptureGate, ClipboardBackend, ClipboardReadOutcome, ClipboardWatchSubscription,
    ForegroundWindowProbe, MAX_CLIP_TEXT_BYTES, NativeChangeProcessor, NativeClipboardProbe,
    NativeFormatBudgetCollector, RawClipboardData, SelfWriteSuppressor, X11_INCR_WRITE_CHUNK_BYTES,
    X11IncrReadAccumulator, X11IncrReadClock, X11IncrReadStep, X11IncrWriteTable,
    X11IncrWriteTransfer, classify_raw_clipboard_data, encode_gnome_copied_files_paths,
    encode_uri_list_paths, has_deferred_word_link_formats, is_forbidden_native_raw_format,
    is_linux_confidential_target_name, is_x11_selection_owner_torn,
    linux_x11_emitted_confidential_markers, normalize_html_for_clipboard_write,
    parse_uri_list_paths, select_advertised_mimes_in_priority_order, sleep_interruptible,
};

use super::x11::{
    EVENT_PROPERTY_NOTIFY, EVENT_SELECTION_CLEAR, PROP_MODE_REPLACE, PROPERTY_CHANGE_MASK,
    PROPERTY_DELETE, PROPERTY_NEW_VALUE, SELECTION_NOTIFY, SELECTION_REQUEST, X11Api, XA_ATOM,
    XA_STRING, XEvent, XFIXES_SET_SELECTION_OWNER_NOTIFY_MASK, XSelectionEvent, has_display_env,
    load_x11_api, open_x11_display, poll_readable, u64_to_ulong, ulong_to_u64, usize_to_ulong,
};

const SELECTION_TIMEOUT: Duration = Duration::from_millis(600);
const MAX_X11_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const X11_COALESCE_MS: u64 = 45;
const X11_FALLBACK_POLL_MS: u64 = 260;
const MAX_ACTIVE_INCR_TRANSFERS: usize = 8;
const INCR_TRANSFER_TIMEOUT: Duration = Duration::from_secs(5);

static SELF_SELECTION_OWNER_WINDOW: AtomicUsize = AtomicUsize::new(0);

pub(crate) const fn is_self_selection_owner(owner: usize, self_owner: usize) -> bool {
    self_owner != 0 && owner == self_owner
}

pub(crate) fn detect_watch_mode() -> ClipboardWatchMode {
    if !has_display_env() {
        return ClipboardWatchMode::Unavailable;
    }
    let Some(api) = load_x11_api() else {
        return ClipboardWatchMode::Unavailable;
    };
    let dpy = open_x11_display(api);
    if dpy.is_null() {
        return ClipboardWatchMode::Unavailable;
    }
    // SAFETY: `dpy` is an open Display handle returned by `open_x11_display` and closed immediately.
    unsafe {
        let _ = (api.close_display)(dpy);
    }
    ClipboardWatchMode::EventDriven
}

struct PropertyReadChunk {
    actual_type: c_ulong,
    actual_format: c_int,
    nitems: c_ulong,
    unit_size: usize,
    bytes: Vec<u8>,
    bytes_after: c_ulong,
    truncated_by_limit: bool,
}

struct X11ClipboardSession {
    api: &'static X11Api,
    dpy: *mut c_void,
    win: c_ulong,
}

impl X11ClipboardSession {
    fn open() -> Option<Self> {
        let api = load_x11_api()?;
        let dpy = open_x11_display(api);
        if dpy.is_null() {
            return None;
        }
        // SAFETY: `dpy` is a newly opened private Display connection; creates a hidden 1x1 window
        // subscribed to `PropertyChangeMask` for `XConvertSelection` and `INCR` transfers.
        unsafe {
            let root = (api.default_root_window)(dpy);
            let win = (api.create_simple_window)(dpy, root, -10, -10, 1, 1, 0, 0, 0);
            if win == 0 {
                let _ = (api.close_display)(dpy);
                return None;
            }
            let _ = (api.select_input)(dpy, win, PROPERTY_CHANGE_MASK);
            Some(Self { api, dpy, win })
        }
    }

    fn intern(&self, name: &str) -> Option<c_ulong> {
        let cstr = CString::new(name).ok()?;
        // SAFETY: `self.dpy` is a valid open Display and `cstr` is NUL-terminated.
        let atom = unsafe { (self.api.intern_atom)(self.dpy, cstr.as_ptr(), 0) };
        (atom != 0).then_some(atom)
    }

    fn wait_for_event_timeout(&self, timeout: Duration) -> Option<XEvent> {
        let deadline = Instant::now() + timeout;
        // SAFETY: Polls the X11 connection file descriptor so `XNextEvent` never blocks forever.
        unsafe {
            let fd = (self.api.connection_number)(self.dpy);
            loop {
                if (self.api.pending)(self.dpy) > 0 {
                    let mut ev = XEvent { pad: [0; 24] };
                    let _ = (self.api.next_event)(self.dpy, &mut ev);
                    return Some(ev);
                }
                let now = Instant::now();
                if now >= deadline {
                    return None;
                }
                let _ = (self.api.flush)(self.dpy);
                let rem_ms = deadline.saturating_duration_since(now).as_millis().min(100) as c_int;
                poll_readable(fd, rem_ms.max(1));
                if (self.api.pending)(self.dpy) > 0 {
                    let mut ev = XEvent { pad: [0; 24] };
                    let _ = (self.api.next_event)(self.dpy, &mut ev);
                    return Some(ev);
                }
            }
        }
    }

    fn request_selection_raw(
        &self,
        clipboard_atom: c_ulong,
        target_atom: c_ulong,
        prop_atom: c_ulong,
        incr_atom: c_ulong,
        max_bytes: usize,
        reject_oversized: bool,
    ) -> Option<(c_ulong, c_int, c_ulong, Vec<u8>)> {
        // SAFETY: Requests selection conversion into `prop_atom` on `self.win` and reads the reply
        // with bounded length and timeout, supporting both single-shot and `INCR` transfers.
        unsafe {
            let _ = (self.api.delete_property)(self.dpy, self.win, prop_atom);
            let _ = (self.api.convert_selection)(
                self.dpy,
                clipboard_atom,
                target_atom,
                prop_atom,
                self.win,
                0,
            );
            let _ = (self.api.flush)(self.dpy);

            let deadline = Instant::now() + SELECTION_TIMEOUT;
            loop {
                let rem = deadline.checked_duration_since(Instant::now())?;
                let ev = self.wait_for_event_timeout(rem)?;
                if ev.event_type == SELECTION_NOTIFY
                    && ev.sel_notify.selection == clipboard_atom
                    && ev.sel_notify.target == target_atom
                {
                    if ev.sel_notify.property == 0 {
                        return None;
                    }
                    break;
                }
            }

            let first = self.read_and_delete_property(prop_atom, max_bytes)?;
            if first.actual_type != incr_atom {
                if reject_oversized && first.truncated_by_limit {
                    return None;
                }
                return Some((
                    first.actual_type,
                    first.actual_format,
                    first.nitems,
                    first.bytes,
                ));
            }

            let mut acc = X11IncrReadAccumulator::new(max_bytes, reject_oversized);
            let incr_started = Instant::now();
            let mut incr_clock = X11IncrReadClock::default_transfer();
            loop {
                let rem = incr_clock.remaining_wait(incr_started.elapsed())?;
                let ev = self.wait_for_event_timeout(rem)?;
                if ev.event_type == EVENT_PROPERTY_NOTIFY
                    && ev.property.window == self.win
                    && ev.property.atom == prop_atom
                    && ev.property.state == PROPERTY_NEW_VALUE
                {
                    let chunk = self.read_and_delete_property(prop_atom, max_bytes)?;
                    let effective_after = if chunk.truncated_by_limit {
                        ulong_to_u64(chunk.bytes_after).max(1)
                    } else {
                        0
                    };
                    match acc.push_chunk(
                        ulong_to_u64(chunk.actual_type),
                        chunk.actual_format,
                        chunk.unit_size,
                        &chunk.bytes,
                        effective_after,
                    ) {
                        X11IncrReadStep::Continue => {
                            incr_clock.record_chunk_received(incr_started.elapsed());
                        }
                        X11IncrReadStep::Completed | X11IncrReadStep::Truncated => break,
                        X11IncrReadStep::OversizedRejected => return None,
                    }
                }
            }
            let (ty, fmt, total_items, bytes) = acc.finish()?;
            Some((u64_to_ulong(ty), fmt, usize_to_ulong(total_items), bytes))
        }
    }

    unsafe fn read_and_delete_property(
        &self,
        prop_atom: c_ulong,
        max_bytes: usize,
    ) -> Option<PropertyReadChunk> {
        let mut actual_type: c_ulong = 0;
        let mut actual_format: c_int = 0;
        let mut nitems: c_ulong = 0;
        let mut bytes_after: c_ulong = 0;
        let mut prop_ptr: *mut c_uchar = null_mut();
        let long_len = ((max_bytes / 4) + 16).min(i32::MAX as usize) as c_long;

        // SAFETY: Reads and deletes `prop_atom` on `self.win`; `prop_ptr` is freed via `XFree`.
        let rc = unsafe {
            (self.api.get_window_property)(
                self.dpy,
                self.win,
                prop_atom,
                0,
                long_len,
                1,
                0,
                &mut actual_type,
                &mut actual_format,
                &mut nitems,
                &mut bytes_after,
                &mut prop_ptr,
            )
        };
        if rc != 0 || prop_ptr.is_null() {
            if !prop_ptr.is_null() {
                // SAFETY: Frees Xlib buffer when `get_window_property` returned a non-null pointer.
                unsafe {
                    let _ = (self.api.free)(prop_ptr.cast::<c_void>());
                }
            }
            return None;
        }
        // Per X11 protocol, `XGetWindowProperty(..., delete = True)` leaves the property intact
        // whenever `bytes_after > 0`; delete it explicitly so oversized chunks never linger.
        if bytes_after > 0 {
            // SAFETY: Removes unread trailing bytes on our own window's property.
            unsafe {
                let _ = (self.api.delete_property)(self.dpy, self.win, prop_atom);
            }
        }
        let unit_size = match actual_format {
            8 => 1usize,
            16 => 2usize,
            32 => std::mem::size_of::<c_ulong>(),
            _ => 0usize,
        };
        let raw_byte_len = (nitems as usize).saturating_mul(unit_size);
        let truncated_by_limit = bytes_after > 0 || raw_byte_len > max_bytes;
        let byte_len = raw_byte_len.min(max_bytes);
        let effective_items = byte_len.checked_div(unit_size).map_or(0, usize_to_ulong);
        let bytes = if byte_len > 0 {
            // SAFETY: `prop_ptr` points to `nitems * unit_size` bytes allocated by Xlib.
            unsafe { std::slice::from_raw_parts(prop_ptr, byte_len).to_vec() }
        } else {
            Vec::new()
        };
        // SAFETY: Releases the property buffer allocated by `XGetWindowProperty`.
        unsafe {
            let _ = (self.api.free)(prop_ptr.cast::<c_void>());
        }
        Some(PropertyReadChunk {
            actual_type,
            actual_format,
            nitems: effective_items,
            unit_size,
            bytes,
            bytes_after,
            truncated_by_limit,
        })
    }

    fn read_target_names(
        &self,
        clipboard_atom: c_ulong,
        targets_atom: c_ulong,
        prop_atom: c_ulong,
        incr_atom: c_ulong,
    ) -> Vec<String> {
        let Some((_, actual_format, nitems, raw)) = self.request_selection_raw(
            clipboard_atom,
            targets_atom,
            prop_atom,
            incr_atom,
            65_536,
            false,
        ) else {
            return Vec::new();
        };
        if actual_format != 32 || nitems == 0 {
            return Vec::new();
        }
        let atom_size = std::mem::size_of::<c_ulong>();
        let count = (nitems as usize).min(raw.len() / atom_size).min(256);
        let mut names = Vec::with_capacity(count);
        for idx in 0..count {
            let mut atom_bytes = [0u8; std::mem::size_of::<c_ulong>()];
            atom_bytes.copy_from_slice(&raw[idx * atom_size..(idx + 1) * atom_size]);
            let atom = c_ulong::from_ne_bytes(atom_bytes);
            if atom == 0 {
                continue;
            }
            // SAFETY: `XGetAtomName` returns a heap C string freed immediately via `XFree`.
            unsafe {
                let name_ptr = (self.api.get_atom_name)(self.dpy, atom);
                if !name_ptr.is_null() {
                    let s = CStr::from_ptr(name_ptr).to_string_lossy().into_owned();
                    let _ = (self.api.free)(name_ptr.cast::<c_void>());
                    if !s.is_empty() {
                        names.push(s);
                    }
                }
            }
        }
        names
    }
}

impl Drop for X11ClipboardSession {
    fn drop(&mut self) {
        // SAFETY: Destroys the session window and closes the private X11 Display connection.
        unsafe {
            if self.win != 0 {
                let _ = (self.api.destroy_window)(self.dpy, self.win);
            }
            if !self.dpy.is_null() {
                let _ = (self.api.close_display)(self.dpy);
            }
        }
    }
}

pub(crate) fn has_confidential_marker() -> bool {
    let Some(sess) = X11ClipboardSession::open() else {
        return false;
    };
    let (Some(clip_atom), Some(targets_atom), Some(prop_atom), Some(incr_atom)) = (
        sess.intern("CLIPBOARD"),
        sess.intern("TARGETS"),
        sess.intern("CBX_SEL_DATA"),
        sess.intern("INCR"),
    ) else {
        return false;
    };
    // SAFETY: Queries whether any client currently owns `CLIPBOARD`.
    let owner = unsafe { (sess.api.get_selection_owner)(sess.dpy, clip_atom) };
    if owner == 0 {
        return false;
    }
    let formats = sess.read_target_names(clip_atom, targets_atom, prop_atom, incr_atom);
    formats.iter().any(|f| is_linux_confidential_target_name(f))
}

pub(crate) fn probe_x11_transaction(
    check_confidential: bool,
    collect_native_raw: bool,
    source_app_name: Option<&str>,
    source_app_id: Option<&str>,
) -> NativeClipboardProbe {
    let Some(sess) = X11ClipboardSession::open() else {
        return NativeClipboardProbe::Busy("X11 Display unavailable".to_owned());
    };
    let (Some(clip_atom), Some(targets_atom), Some(prop_atom), Some(incr_atom)) = (
        sess.intern("CLIPBOARD"),
        sess.intern("TARGETS"),
        sess.intern("CBX_SEL_DATA"),
        sess.intern("INCR"),
    ) else {
        return NativeClipboardProbe::Busy("X11 atom interning failed".to_owned());
    };

    // SAFETY: Queries whether any client currently owns `CLIPBOARD`.
    let owner = unsafe { (sess.api.get_selection_owner)(sess.dpy, clip_atom) };
    if owner == 0 {
        return NativeClipboardProbe::Ready {
            formats: Vec::new(),
            native_formats: Vec::new(),
            os_confidential: false,
            outcome: ClipboardReadOutcome::Empty,
        };
    }

    let formats = sess.read_target_names(clip_atom, targets_atom, prop_atom, incr_atom);
    let os_confidential = formats.iter().any(|f| is_linux_confidential_target_name(f));
    if check_confidential && os_confidential {
        return NativeClipboardProbe::ConfidentialBlocked;
    }

    let read_mime = |mime: &str, limit: usize, reject_oversized: bool| -> Option<Vec<u8>> {
        let atom = sess.intern(mime)?;
        // Isolate each target's reply in its own property atom so an aborted oversized `INCR`
        // stream cannot cross-contaminate a subsequent target read in the same transaction.
        let (_, fmt, _, bytes) =
            sess.request_selection_raw(clip_atom, atom, atom, incr_atom, limit, reject_oversized)?;
        (fmt == 8 && !bytes.is_empty()).then_some(bytes)
    };
    let read_first_advertised =
        |candidates: &[&str], limit: usize, reject_oversized: bool| -> Option<Vec<u8>> {
            for target in select_advertised_mimes_in_priority_order(&formats, candidates) {
                if let Some(bytes) = read_mime(target, limit, reject_oversized) {
                    return Some(bytes);
                }
            }
            None
        };

    let files = read_first_advertised(&["text/uri-list"], MAX_CLIP_TEXT_BYTES, true)
        .map(|b| parse_uri_list_paths(&String::from_utf8_lossy(&b)))
        .unwrap_or_default();

    let plain_bytes = if formats.is_empty() {
        read_mime("UTF8_STRING", MAX_CLIP_TEXT_BYTES, false)
            .or_else(|| read_mime("text/plain", MAX_CLIP_TEXT_BYTES, false))
            .or_else(|| read_mime("STRING", MAX_CLIP_TEXT_BYTES, false))
    } else {
        read_first_advertised(
            &[
                "UTF8_STRING",
                "text/plain;charset=utf-8",
                "text/plain",
                "STRING",
            ],
            MAX_CLIP_TEXT_BYTES,
            false,
        )
    };
    let plain_text = plain_bytes.map(|mut b| {
        if b.len() >= MAX_CLIP_TEXT_BYTES {
            cbx_platform_shared::trim_utf8_bytes_to_char_boundary(&mut b);
        }
        String::from_utf8_lossy(&b).into_owned()
    });

    let html = read_first_advertised(&["text/html"], MAX_CLIP_TEXT_BYTES, true).map(|mut b| {
        if b.len() >= MAX_CLIP_TEXT_BYTES {
            cbx_platform_shared::trim_utf8_bytes_to_char_boundary(&mut b);
        }
        String::from_utf8_lossy(&b).into_owned()
    });

    let rtf = read_first_advertised(&["text/rtf", "application/rtf"], MAX_CLIP_TEXT_BYTES, true)
        .map(|mut b| {
            if b.len() >= MAX_CLIP_TEXT_BYTES {
                cbx_platform_shared::trim_utf8_bytes_to_char_boundary(&mut b);
            }
            String::from_utf8_lossy(&b).into_owned()
        });

    let native_png = read_first_advertised(&["image/png"], MAX_X11_IMAGE_BYTES, true);
    let has_image = native_png.is_some();

    let deferred_word_link = has_deferred_word_link_formats(&formats);
    let mut native_collector = NativeFormatBudgetCollector::new(OsKind::Linux);
    if collect_native_raw && !deferred_word_link {
        for target in &formats {
            if !native_collector.can_accept_name(target) {
                continue;
            }
            let limit = native_collector
                .remaining_budget_bytes()
                .min(MAX_SINGLE_NATIVE_FORMAT_BYTES);
            if limit == 0 {
                break;
            }
            if let Some(bytes) = read_mime(target, limit, true) {
                let _ = native_collector.try_push(target.clone(), bytes);
            }
        }
    }
    let captured_native_formats = native_collector.finish();

    // SAFETY: Re-checks selection owner after reading all targets so a concurrent external
    // selection claim never yields a torn cross-application multi-format snapshot.
    let owner_after = unsafe { (sess.api.get_selection_owner)(sess.dpy, clip_atom) };
    if is_x11_selection_owner_torn(ulong_to_u64(owner), ulong_to_u64(owner_after)) {
        return NativeClipboardProbe::Busy(
            "X11 clipboard selection owner changed during read".to_owned(),
        );
    }

    let raw = RawClipboardData {
        formats: formats.clone(),
        files,
        atomic_text: None,
        plain_text,
        html,
        rtf,
        has_image,
        native_png,
        deferred_word_link_object: deferred_word_link,
        native_formats: captured_native_formats.clone(),
    };
    let outcome =
        classify_raw_clipboard_data(raw, source_app_name, source_app_id, || None, || None);
    let ready_native_formats = if matches!(outcome, ClipboardReadOutcome::Captured(..)) {
        captured_native_formats
    } else {
        Vec::new()
    };

    NativeClipboardProbe::Ready {
        formats,
        native_formats: ready_native_formats,
        os_confidential,
        outcome,
    }
}

pub(crate) fn read_snapshot() -> Result<Option<ClipboardPayload>, PlatformError> {
    match probe_x11_transaction(false, false, None, None) {
        NativeClipboardProbe::Ready {
            outcome: ClipboardReadOutcome::Captured(payload, _),
            ..
        } => Ok(Some(payload)),
        NativeClipboardProbe::Ready { .. } | NativeClipboardProbe::ConfidentialBlocked => Ok(None),
        NativeClipboardProbe::Busy(err) => Err(PlatformError::Clipboard(err)),
    }
}

pub(crate) fn read_batch_snapshot() -> Result<Option<ClipboardWriteBatch>, PlatformError> {
    match probe_x11_transaction(false, true, None, None) {
        NativeClipboardProbe::Ready {
            formats,
            native_formats,
            os_confidential,
            outcome: ClipboardReadOutcome::Captured(payload, _),
        } => {
            let mut batch = ClipboardWriteBatch::with_native_formats(payload, native_formats);
            let is_confidential = os_confidential
                || formats
                    .iter()
                    .any(|fmt| cbx_platform_shared::is_linux_confidential_target_name(fmt));
            if is_confidential {
                batch.sensitivity = cbx_model::ClipboardSensitivity::Confidential;
            }
            Ok(Some(batch))
        }
        NativeClipboardProbe::Ready { .. } | NativeClipboardProbe::ConfidentialBlocked => Ok(None),
        NativeClipboardProbe::Busy(err) => Err(PlatformError::Clipboard(err)),
    }
}

enum OwnerCommand {
    Claim(
        BTreeMap<String, Vec<u8>>,
        mpsc::SyncSender<Result<(), String>>,
    ),
    Clear(mpsc::SyncSender<Result<(), String>>),
}

fn selection_owner_sender() -> Result<&'static Mutex<mpsc::Sender<OwnerCommand>>, PlatformError> {
    static OWNER_TX: OnceLock<Option<Mutex<mpsc::Sender<OwnerCommand>>>> = OnceLock::new();
    OWNER_TX
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<OwnerCommand>();
            thread::Builder::new()
                .name("cbx-x11-selection-owner".to_owned())
                .spawn(move || run_selection_owner_loop(rx))
                .ok()?;
            Some(Mutex::new(tx))
        })
        .as_ref()
        .ok_or_else(|| PlatformError::Clipboard("spawn X11 selection owner failed".to_owned()))
}

fn run_selection_owner_loop(rx: mpsc::Receiver<OwnerCommand>) {
    let Some(sess) = X11ClipboardSession::open() else {
        while let Ok(cmd) = rx.recv() {
            let reply = match cmd {
                OwnerCommand::Claim(_, r) | OwnerCommand::Clear(r) => r,
            };
            let _ = reply.send(Err("X11 Display unavailable".to_owned()));
        }
        return;
    };
    let Some(clip_atom) = sess.intern("CLIPBOARD") else {
        return;
    };
    let Some(targets_atom) = sess.intern("TARGETS") else {
        return;
    };
    let incr_atom = sess.intern("INCR");
    SELF_SELECTION_OWNER_WINDOW.store(sess.win as usize, Ordering::Release);

    let mut active_map: BTreeMap<c_ulong, Vec<u8>> = BTreeMap::new();
    let mut active_incr: X11IncrWriteTable<c_ulong, c_ulong, Instant> =
        X11IncrWriteTable::new(sess.win, MAX_ACTIVE_INCR_TRANSFERS);
    // SAFETY: Event loop servicing `OwnerCommand` updates, `SelectionRequest` messages, and
    // ICCCM `INCR` chunk continuations driven by requestor `PropertyDelete` notifications.
    unsafe {
        let unsubscribe_requestors = |windows: Vec<c_ulong>| {
            if windows.is_empty() {
                return;
            }
            for win in windows {
                let _ = (sess.api.select_input)(sess.dpy, win, 0);
            }
            let _ = (sess.api.flush)(sess.dpy);
        };

        let fd = (sess.api.connection_number)(sess.dpy);
        loop {
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    OwnerCommand::Claim(string_targets, reply) => {
                        active_map.clear();
                        unsubscribe_requestors(active_incr.clear_all());
                        for (mime, data) in string_targets {
                            if let Some(atom) = sess.intern(&mime) {
                                active_map.insert(atom, data);
                            }
                        }
                        let _ = (sess.api.set_selection_owner)(sess.dpy, clip_atom, sess.win, 0);
                        let _ = (sess.api.flush)(sess.dpy);
                        let _ = reply.send(Ok(()));
                    }
                    OwnerCommand::Clear(reply) => {
                        active_map.clear();
                        unsubscribe_requestors(active_incr.clear_all());
                        let _ = (sess.api.set_selection_owner)(sess.dpy, clip_atom, 0, 0);
                        let _ = (sess.api.flush)(sess.dpy);
                        let _ = reply.send(Ok(()));
                    }
                }
            }

            while (sess.api.pending)(sess.dpy) > 0 {
                let mut ev = XEvent { pad: [0; 24] };
                let _ = (sess.api.next_event)(sess.dpy, &mut ev);
                if ev.event_type == EVENT_SELECTION_CLEAR && ev.sel_notify.selection == clip_atom {
                    active_map.clear();
                    unsubscribe_requestors(active_incr.clear_all());
                } else if ev.event_type == EVENT_PROPERTY_NOTIFY
                    && ev.property.state == PROPERTY_DELETE
                {
                    let req_win = ev.property.window;
                    let prop_atom = ev.property.atom;
                    let unsub_win = active_incr.on_property_delete(
                        req_win,
                        prop_atom,
                        Instant::now(),
                        |prop_type, chunk| {
                            let _ = (sess.api.change_property)(
                                sess.dpy,
                                req_win,
                                prop_atom,
                                prop_type,
                                8,
                                PROP_MODE_REPLACE,
                                chunk.as_ptr(),
                                chunk.len().min(i32::MAX as usize) as c_int,
                            );
                            let _ = (sess.api.flush)(sess.dpy);
                        },
                    );
                    if let Some(win) = unsub_win {
                        unsubscribe_requestors(vec![win]);
                    }
                } else if ev.event_type == SELECTION_REQUEST {
                    let req = ev.sel_req;
                    if req.requestor == 0 {
                        continue;
                    }
                    let out_prop = if req.property != 0 {
                        req.property
                    } else {
                        req.target
                    };
                    let mut granted_prop = 0;
                    let mut started_incr = false;

                    if req.selection == clip_atom && out_prop != 0 {
                        if req.target == targets_atom {
                            let mut atoms: Vec<c_ulong> = Vec::with_capacity(active_map.len() + 1);
                            atoms.push(targets_atom);
                            atoms.extend(active_map.keys().copied());
                            let _ = (sess.api.change_property)(
                                sess.dpy,
                                req.requestor,
                                out_prop,
                                XA_ATOM,
                                32,
                                PROP_MODE_REPLACE,
                                atoms.as_ptr().cast::<c_uchar>(),
                                atoms.len() as c_int,
                            );
                            granted_prop = out_prop;
                        } else if let Some(bytes) = active_map.get(&req.target) {
                            let prop_type = if req.target == XA_STRING {
                                XA_STRING
                            } else {
                                req.target
                            };
                            if let Some(incr) = incr_atom
                                && X11IncrWriteTransfer::needs_incr(
                                    bytes.len(),
                                    X11_INCR_WRITE_CHUNK_BYTES,
                                )
                            {
                                let effects = active_incr.begin_transfer(
                                    req.requestor,
                                    out_prop,
                                    prop_type,
                                    X11IncrWriteTransfer::new(
                                        bytes.clone(),
                                        X11_INCR_WRITE_CHUNK_BYTES,
                                    ),
                                    Instant::now(),
                                );
                                for old_win in effects.unsubscribe_windows {
                                    let _ = (sess.api.select_input)(sess.dpy, old_win, 0);
                                }
                                if let Some(sub_win) = effects.subscribe_window {
                                    // Subscribe on this private Display before advertising the
                                    // `INCR` property so the initial `PropertyDelete` is never
                                    // missed.
                                    let _ = (sess.api.select_input)(
                                        sess.dpy,
                                        sub_win,
                                        PROPERTY_CHANGE_MASK,
                                    );
                                }
                                let total_hint: c_ulong = bytes.len() as c_ulong;
                                let _ = (sess.api.change_property)(
                                    sess.dpy,
                                    req.requestor,
                                    out_prop,
                                    incr,
                                    32,
                                    PROP_MODE_REPLACE,
                                    (&total_hint as *const c_ulong).cast::<c_uchar>(),
                                    1,
                                );
                                granted_prop = out_prop;
                                started_incr = true;
                            } else {
                                let _ = (sess.api.change_property)(
                                    sess.dpy,
                                    req.requestor,
                                    out_prop,
                                    prop_type,
                                    8,
                                    PROP_MODE_REPLACE,
                                    bytes.as_ptr(),
                                    bytes.len().min(i32::MAX as usize) as c_int,
                                );
                                granted_prop = out_prop;
                            }
                        }
                    }

                    if !started_incr
                        && out_prop != 0
                        && let Some(unsub_win) =
                            active_incr.cancel_transfer(req.requestor, out_prop)
                    {
                        unsubscribe_requestors(vec![unsub_win]);
                    }

                    let mut notify = XEvent {
                        sel_notify: XSelectionEvent {
                            event_type: SELECTION_NOTIFY,
                            _serial: 0,
                            _send_event: 1,
                            _display: sess.dpy,
                            _requestor: req.requestor,
                            selection: req.selection,
                            target: req.target,
                            property: granted_prop,
                            _time: req.time,
                        },
                    };
                    let _ = (sess.api.send_event)(sess.dpy, req.requestor, 0, 0, &mut notify);
                    let _ = (sess.api.flush)(sess.dpy);
                }
            }

            if !active_incr.is_empty() {
                let now = Instant::now();
                let expired = active_incr
                    .evict_expired(|last| now.duration_since(last) >= INCR_TRANSFER_TIMEOUT);
                unsubscribe_requestors(expired);
            }

            poll_readable(fd, 45);
        }
    }
}

fn build_x11_claim_target_map(
    payload: &ClipboardPayload,
    native_formats: &[CapturedNativeFormat],
    staged_file_paths: &[String],
    sensitivity: ClipboardSensitivity,
) -> BTreeMap<String, Vec<u8>> {
    let mut map = BTreeMap::new();
    match payload {
        ClipboardPayload::Text { plain } => {
            let b = plain.as_bytes().to_vec();
            map.insert("UTF8_STRING".to_owned(), b.clone());
            map.insert("text/plain;charset=utf-8".to_owned(), b.clone());
            map.insert("text/plain".to_owned(), b.clone());
            map.insert("STRING".to_owned(), b);
        }
        ClipboardPayload::RichText { plain, html, rtf } => {
            let b = plain.as_bytes().to_vec();
            map.insert("UTF8_STRING".to_owned(), b.clone());
            map.insert("text/plain;charset=utf-8".to_owned(), b.clone());
            map.insert("text/plain".to_owned(), b);
            if let Some(h) = html {
                let clean = normalize_html_for_clipboard_write(h);
                if !clean.is_empty() {
                    map.insert("text/html".to_owned(), clean.into_bytes());
                }
            }
            if let Some(r) = rtf
                && !r.is_empty()
            {
                let rb = r.as_bytes().to_vec();
                map.insert("text/rtf".to_owned(), rb.clone());
                map.insert("application/rtf".to_owned(), rb);
            }
        }
        ClipboardPayload::Image { png_bytes, .. } => {
            map.insert("image/png".to_owned(), png_bytes.clone());
            if !staged_file_paths.is_empty() {
                let uri_list = encode_uri_list_paths(staged_file_paths);
                if !uri_list.is_empty() {
                    let gnome_copied = encode_gnome_copied_files_paths(staged_file_paths);
                    map.insert("text/uri-list".to_owned(), uri_list.into_bytes());
                    if !gnome_copied.is_empty() {
                        map.insert("x-special/gnome-copied-files".to_owned(), gnome_copied);
                    }
                }
            }
        }
        ClipboardPayload::Files { paths } => {
            let uri_list = encode_uri_list_paths(paths);
            let gnome_copied = encode_gnome_copied_files_paths(paths);
            let joined = paths.join("\n").into_bytes();
            map.insert("text/uri-list".to_owned(), uri_list.into_bytes());
            if !gnome_copied.is_empty() {
                map.insert("x-special/gnome-copied-files".to_owned(), gnome_copied);
            }
            map.insert("UTF8_STRING".to_owned(), joined.clone());
            map.insert("text/plain;charset=utf-8".to_owned(), joined);
        }
    }

    let mut seen_targets: Vec<&str> = Vec::new();
    let mut total_written: usize = 0;
    for nf in native_formats {
        if nf.os_kind != OsKind::Linux {
            continue;
        }
        let trimmed = nf.format_name.trim();
        if trimmed.is_empty()
            || nf.bytes.is_empty()
            || nf.bytes.len() > MAX_SINGLE_NATIVE_FORMAT_BYTES
            || is_forbidden_native_raw_format(trimmed)
            || seen_targets
                .iter()
                .any(|prev| prev.eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        let Some(next_total) = total_written.checked_add(nf.bytes.len()) else {
            continue;
        };
        if next_total > MAX_TOTAL_NATIVE_BATCH_BYTES {
            continue;
        }
        map.insert(trimmed.to_owned(), nf.bytes.clone());
        seen_targets.push(trimmed);
        total_written = next_total;
    }

    if sensitivity.is_confidential() {
        for marker in linux_x11_emitted_confidential_markers() {
            map.insert(marker.format_name.to_owned(), marker.payload.to_vec());
        }
    }

    map
}

fn write_x11_claim_transaction(
    payload: &ClipboardPayload,
    native_formats: &[CapturedNativeFormat],
    staged_file_paths: &[String],
    sensitivity: ClipboardSensitivity,
) -> Result<(), PlatformError> {
    let map = build_x11_claim_target_map(payload, native_formats, staged_file_paths, sensitivity);

    let sender_lock = selection_owner_sender()?;
    let tx = sender_lock
        .lock()
        .map_err(|_| PlatformError::Clipboard("X11 owner channel poisoned".to_owned()))?
        .clone();
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    tx.send(OwnerCommand::Claim(map, reply_tx))
        .map_err(|err| PlatformError::Clipboard(format!("send X11 claim failed: {err}")))?;
    reply_rx
        .recv_timeout(Duration::from_secs(2))
        .map_err(|err| PlatformError::Clipboard(format!("X11 claim timeout: {err}")))?
        .map_err(PlatformError::Clipboard)
}

pub(crate) fn write_payload(payload: &ClipboardPayload) -> Result<(), PlatformError> {
    write_x11_claim_transaction(payload, &[], &[], ClipboardSensitivity::Standard)
}

pub(crate) fn write_batch(batch: &ClipboardWriteBatch) -> Result<(), PlatformError> {
    write_x11_claim_transaction(
        &batch.primary,
        &batch.native_formats,
        &batch.staged_file_paths,
        batch.sensitivity,
    )
}

pub(crate) fn clear_clipboard() -> Result<(), PlatformError> {
    let sender_lock = selection_owner_sender()?;
    let tx = sender_lock
        .lock()
        .map_err(|_| PlatformError::Clipboard("X11 owner channel poisoned".to_owned()))?
        .clone();
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    tx.send(OwnerCommand::Clear(reply_tx))
        .map_err(|err| PlatformError::Clipboard(format!("send X11 clear failed: {err}")))?;
    reply_rx
        .recv_timeout(Duration::from_secs(2))
        .map_err(|err| PlatformError::Clipboard(format!("X11 clear timeout: {err}")))?
        .map_err(PlatformError::Clipboard)
}

struct X11WatcherSubscription {
    stop_flag: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl ClipboardWatchSubscription for X11WatcherSubscription {
    fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Ok(mut slot) = self.worker.lock()
            && let Some(handle) = slot.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for X11WatcherSubscription {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) fn start_native_watcher(
    backend: Arc<dyn ClipboardBackend>,
    gate: CaptureGate,
    suppressor: SelfWriteSuppressor,
    foreground_probe: ForegroundWindowProbe,
    on_event: ClipboardEventHandler,
) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
    if detect_watch_mode() == ClipboardWatchMode::Unavailable {
        return Err(PlatformError::Unsupported(
            "X11 DISPLAY is unavailable for clipboard watching".to_owned(),
        ));
    }

    let processor =
        NativeChangeProcessor::new(backend, gate, suppressor, foreground_probe, on_event);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop_flag);

    let handle = thread::Builder::new()
        .name("cbx-x11-clipboard-watcher".to_owned())
        .spawn(move || {
            let Some(sess) = X11ClipboardSession::open() else {
                return;
            };
            let Some(clip_atom) = sess.intern("CLIPBOARD") else {
                return;
            };

            // SAFETY: Subscribes to `XFixesSetSelectionOwnerNotifyMask` on the root window when
            // `libXfixes.so.3` and the server-side XFIXES extension are present.
            let xfixes_event_base = unsafe {
                if let (Some(query_fn), Some(select_fn)) = (
                    sess.api.xfixes_query_extension,
                    sess.api.xfixes_select_selection_input,
                ) {
                    let mut ev_base: c_int = 0;
                    let mut err_base: c_int = 0;
                    if query_fn(sess.dpy, &mut ev_base, &mut err_base) != 0 {
                        let root = (sess.api.default_root_window)(sess.dpy);
                        select_fn(
                            sess.dpy,
                            root,
                            clip_atom,
                            XFIXES_SET_SELECTION_OWNER_NOTIFY_MASK,
                        );
                        let _ = (sess.api.flush)(sess.dpy);
                        Some(ev_base)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };

            if let Some(ev_base) = xfixes_event_base {
                // SAFETY: Polls X11 connection FD with 120ms wakeup slices for responsive shutdown.
                unsafe {
                    let fd = (sess.api.connection_number)(sess.dpy);
                    while !worker_stop.load(Ordering::Acquire) {
                        if (sess.api.pending)(sess.dpy) == 0 {
                            poll_readable(fd, 120);
                        }
                        if worker_stop.load(Ordering::Acquire) {
                            break;
                        }
                        let mut changed = false;
                        while (sess.api.pending)(sess.dpy) > 0 {
                            let mut ev = XEvent { pad: [0; 24] };
                            let _ = (sess.api.next_event)(sess.dpy, &mut ev);
                            if ev.event_type == ev_base {
                                changed = true;
                            }
                        }
                        if changed {
                            if !sleep_interruptible(&worker_stop, X11_COALESCE_MS) {
                                break;
                            }
                            while (sess.api.pending)(sess.dpy) > 0 {
                                let mut ev = XEvent { pad: [0; 24] };
                                let _ = (sess.api.next_event)(sess.dpy, &mut ev);
                            }
                            let owner = (sess.api.get_selection_owner)(sess.dpy, clip_atom);
                            if !is_self_selection_owner(
                                owner as usize,
                                SELF_SELECTION_OWNER_WINDOW.load(Ordering::Acquire),
                            ) {
                                processor.process_change(
                                    X11_COALESCE_MS,
                                    |check_conf, app_name, app_id| {
                                        probe_x11_transaction(check_conf, true, app_name, app_id)
                                    },
                                );
                            }
                        }
                    }
                }
            } else {
                // SAFETY: Fallback owner polling when `libXfixes.so.3` is absent on minimal systems.
                unsafe {
                    let mut last_owner = (sess.api.get_selection_owner)(sess.dpy, clip_atom);
                    while !worker_stop.load(Ordering::Acquire) {
                        if !sleep_interruptible(&worker_stop, X11_FALLBACK_POLL_MS) {
                            break;
                        }
                        let owner = (sess.api.get_selection_owner)(sess.dpy, clip_atom);
                        if owner != last_owner {
                            last_owner = owner;
                            if owner != 0
                                && !is_self_selection_owner(
                                    owner as usize,
                                    SELF_SELECTION_OWNER_WINDOW.load(Ordering::Acquire),
                                )
                            {
                                processor.process_change(0, |check_conf, app_name, app_id| {
                                    probe_x11_transaction(check_conf, true, app_name, app_id)
                                });
                            }
                        }
                    }
                }
            }
        })
        .map_err(|err| {
            PlatformError::Clipboard(format!("spawn X11 clipboard watcher failed: {err}"))
        })?;

    Ok(Box::new(X11WatcherSubscription {
        stop_flag,
        worker: Mutex::new(Some(handle)),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_claim_target_map_populates_dual_channel_image_and_staged_file_uris() {
        let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x01, 0x02];
        let payload = ClipboardPayload::Image {
            png_bytes: png_bytes.clone(),
            width: 16,
            height: 16,
        };

        // Without staged paths, only `image/png` is advertised.
        let image_only =
            build_x11_claim_target_map(&payload, &[], &[], ClipboardSensitivity::Standard);
        assert_eq!(image_only.len(), 1);
        assert_eq!(image_only.get("image/png"), Some(&png_bytes));
        assert!(!image_only.contains_key("text/uri-list"));
        assert!(!image_only.contains_key("x-special/gnome-copied-files"));

        // Blank staged paths must not emit empty URI targets.
        let blank_staged = build_x11_claim_target_map(
            &payload,
            &[],
            &["   ".to_owned()],
            ClipboardSensitivity::Standard,
        );
        assert_eq!(blank_staged.len(), 1);
        assert_eq!(blank_staged.get("image/png"), Some(&png_bytes));

        // With staged file path and a Linux native raw format, all targets coexist in one claim map.
        let staged = vec!["/tmp/cbx_staging/clip image 01.png".to_owned()];
        let custom_native = vec![
            CapturedNativeFormat {
                os_kind: OsKind::Linux,
                format_name: "application/x-cbx-meta".to_owned(),
                bytes: vec![0xAA, 0xBB],
            },
            CapturedNativeFormat {
                os_kind: OsKind::Windows,
                format_name: "Biff12".to_owned(),
                bytes: vec![0xCC],
            },
        ];
        let dual_map = build_x11_claim_target_map(
            &payload,
            &custom_native,
            &staged,
            ClipboardSensitivity::Standard,
        );
        assert_eq!(dual_map.get("image/png"), Some(&png_bytes));
        assert_eq!(
            dual_map.get("text/uri-list"),
            Some(&b"file:///tmp/cbx_staging/clip%20image%2001.png\r\n".to_vec())
        );
        assert_eq!(
            dual_map.get("x-special/gnome-copied-files"),
            Some(&b"copy\nfile:///tmp/cbx_staging/clip%20image%2001.png".to_vec())
        );
        assert_eq!(
            dual_map.get("application/x-cbx-meta"),
            Some(&vec![0xAA, 0xBB])
        );
        assert!(!dual_map.contains_key("Biff12"));
        assert!(!dual_map.contains_key("x-kde-passwordManagerHint"));

        // Multi-file `Files` claims must emit LF-only `x-special/gnome-copied-files` without CR.
        let files_payload = ClipboardPayload::Files {
            paths: vec![
                "/tmp/dir/first file.png".to_owned(),
                "/tmp/dir/second.txt".to_owned(),
            ],
        };
        let files_map =
            build_x11_claim_target_map(&files_payload, &[], &[], ClipboardSensitivity::Standard);
        assert_eq!(
            files_map.get("x-special/gnome-copied-files"),
            Some(&b"copy\nfile:///tmp/dir/first%20file.png\nfile:///tmp/dir/second.txt".to_vec())
        );

        // Confidential text claims must atomically include `x-kde-passwordManagerHint = "secret"`.
        let secret_payload = ClipboardPayload::Text {
            plain: "vault-secret-123".to_owned(),
        };
        let std_text =
            build_x11_claim_target_map(&secret_payload, &[], &[], ClipboardSensitivity::Standard);
        assert!(!std_text.contains_key("x-kde-passwordManagerHint"));
        let conf_text = build_x11_claim_target_map(
            &secret_payload,
            &[],
            &[],
            ClipboardSensitivity::Confidential,
        );
        assert_eq!(
            conf_text.get("UTF8_STRING"),
            Some(&b"vault-secret-123".to_vec())
        );
        assert_eq!(
            conf_text.get("x-kde-passwordManagerHint"),
            Some(&b"secret".to_vec())
        );
        assert!(
            conf_text
                .keys()
                .any(|k| is_linux_confidential_target_name(k))
        );

        // Self-owner filter ignores our own Selection owner window while never suppressing
        // uninitialized (`0`) or external owner handles.
        assert!(!is_self_selection_owner(0, 0));
        assert!(!is_self_selection_owner(0x420001, 0));
        assert!(is_self_selection_owner(0x420001, 0x420001));
        assert!(!is_self_selection_owner(0x420002, 0x420001));
    }
}
