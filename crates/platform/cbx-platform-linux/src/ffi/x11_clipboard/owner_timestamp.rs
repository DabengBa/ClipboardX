//! X11 server timestamp acquisition for selection requests.

use super::super::x11::PROP_MODE_APPEND;
use super::*;

/// Acquires a valid X11 server timestamp by performing a zero-length `PropModeAppend` property
/// change on `sess.win` (ICCCM section 2.1), preserving any concurrent X11 events inside
/// `deferred_events` so in-flight `SelectionRequest` or `PropertyDelete` notifications are never
/// dropped.
pub(super) unsafe fn acquire_server_timestamp(
    sess: &X11ClipboardSession,
    stamp_prop_atom: c_ulong,
    deferred_events: &mut VecDeque<XEvent>,
) -> c_ulong {
    if stamp_prop_atom == 0 {
        return 0;
    }
    let dummy: u8 = 0;
    // SAFETY: Caller guarantees `sess.dpy` and `sess.win` are valid on the owner loop thread.
    unsafe {
        let _ = (sess.api.change_property)(
            sess.dpy,
            sess.win,
            stamp_prop_atom,
            XA_INTEGER,
            8,
            PROP_MODE_APPEND,
            &dummy as *const u8,
            0,
        );
        let _ = (sess.api.flush)(sess.dpy);
        let fd = (sess.api.connection_number)(sess.dpy);
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            while (sess.api.pending)(sess.dpy) > 0 {
                let mut ev = XEvent { pad: [0; 24] };
                let _ = (sess.api.next_event)(sess.dpy, &mut ev);
                if ev.event_type == EVENT_PROPERTY_NOTIFY
                    && ev.property.window == sess.win
                    && ev.property.atom == stamp_prop_atom
                {
                    return ev.property.time;
                }
                deferred_events.push_back(ev);
            }
            let now = Instant::now();
            if now >= deadline {
                return 0;
            }
            let rem_ms = deadline.saturating_duration_since(now).as_millis().min(50) as c_int;
            poll_readable(fd, rem_ms.max(1));
        }
    }
}
