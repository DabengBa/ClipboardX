//! Counterexample and property-based resilience tests for the libei / EIS 1.0 wire session
//! covering `EINTR` retry during non-blocking event pumping and short-write frame-boundary
//! protection during key rollback.

use std::collections::VecDeque;
use std::io::{self, Cursor, Read, Write};

use cbx_platform_linux::{
    EIS_HEADER_BYTES, EVDEV_KEY_LEFTCTRL, EVDEV_KEY_V, EisKeyStep, EisKeyboardSession,
    encode_eis_frame, read_eis_frame,
};

const EI_HANDSHAKE_ID: u64 = 0;
const EI_HANDSHAKE_EVT_HANDSHAKE_VERSION: u32 = 0;
const EI_HANDSHAKE_EVT_INTERFACE_VERSION: u32 = 1;
const EI_HANDSHAKE_EVT_CONNECTION: u32 = 2;
const EI_CONNECTION_EVT_SEAT: u32 = 1;
const EI_SEAT_EVT_CAPABILITY: u32 = 2;
const EI_SEAT_EVT_DONE: u32 = 3;
const EI_SEAT_EVT_DEVICE: u32 = 4;
const EI_DEVICE_EVT_INTERFACE: u32 = 5;
const EI_DEVICE_EVT_DONE: u32 = 6;
const EI_DEVICE_EVT_RESUMED: u32 = 7;

fn build_padded_string(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let len = (s.len() + 1) as u32;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    out.push(0);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    out
}

fn push_frame(buf: &mut Vec<u8>, obj: u64, op: u32, payload: &[u8]) -> io::Result<()> {
    let raw = encode_eis_frame(obj, op, payload)?;
    buf.extend_from_slice(&raw);
    Ok(())
}

fn build_ready_server_stream() -> io::Result<Vec<u8>> {
    let mut s = Vec::new();
    push_frame(
        &mut s,
        EI_HANDSHAKE_ID,
        EI_HANDSHAKE_EVT_HANDSHAKE_VERSION,
        &1u32.to_le_bytes(),
    )?;
    let mut iface_v = build_padded_string("ei_keyboard");
    iface_v.extend_from_slice(&1u32.to_le_bytes());
    push_frame(
        &mut s,
        EI_HANDSHAKE_ID,
        EI_HANDSHAKE_EVT_INTERFACE_VERSION,
        &iface_v,
    )?;

    let mut conn = Vec::new();
    conn.extend_from_slice(&10u32.to_le_bytes());
    conn.extend_from_slice(&1u64.to_le_bytes());
    push_frame(&mut s, EI_HANDSHAKE_ID, EI_HANDSHAKE_EVT_CONNECTION, &conn)?;

    let mut seat = Vec::new();
    seat.extend_from_slice(&10u64.to_le_bytes());
    seat.extend_from_slice(&1u32.to_le_bytes());
    push_frame(&mut s, 1, EI_CONNECTION_EVT_SEAT, &seat)?;

    let mut cap = Vec::new();
    cap.extend_from_slice(&2u64.to_le_bytes());
    cap.extend_from_slice(&build_padded_string("ei_keyboard"));
    push_frame(&mut s, 10, EI_SEAT_EVT_CAPABILITY, &cap)?;
    push_frame(&mut s, 10, EI_SEAT_EVT_DONE, &[])?;

    let mut dev = Vec::new();
    dev.extend_from_slice(&20u64.to_le_bytes());
    dev.extend_from_slice(&1u32.to_le_bytes());
    push_frame(&mut s, 10, EI_SEAT_EVT_DEVICE, &dev)?;

    let mut kbd = Vec::new();
    kbd.extend_from_slice(&30u64.to_le_bytes());
    kbd.extend_from_slice(&build_padded_string("ei_keyboard"));
    kbd.extend_from_slice(&1u32.to_le_bytes());
    push_frame(&mut s, 20, EI_DEVICE_EVT_INTERFACE, &kbd)?;
    push_frame(&mut s, 20, EI_DEVICE_EVT_DONE, &[])?;
    push_frame(&mut s, 20, EI_DEVICE_EVT_RESUMED, &42u32.to_le_bytes())?;
    Ok(s)
}

/// Mock bidirectional stream injecting `EINTR` on non-blocking probe reads and optional
/// short-write or zero-byte failures on `write()`.
struct FaultInjectingEisStream {
    rx: VecDeque<u8>,
    tx: Vec<u8>,
    nonblocking: bool,
    inject_eintr_reads: usize,
    fail_on_write_call: Option<(usize, usize)>,
    write_calls: usize,
}

impl FaultInjectingEisStream {
    fn new(rx_bytes: Vec<u8>) -> Self {
        Self {
            rx: VecDeque::from(rx_bytes),
            tx: Vec::new(),
            nonblocking: false,
            inject_eintr_reads: 0,
            fail_on_write_call: None,
            write_calls: 0,
        }
    }
}

impl Read for FaultInjectingEisStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.nonblocking && self.inject_eintr_reads > 0 {
            self.inject_eintr_reads -= 1;
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "simulated EINTR",
            ));
        }
        if self.rx.is_empty() {
            return if self.nonblocking {
                Err(io::Error::new(io::ErrorKind::WouldBlock, "empty"))
            } else {
                Ok(0)
            };
        }
        let n = buf.len().min(self.rx.len());
        for slot in buf.iter_mut().take(n) {
            if let Some(b) = self.rx.pop_front() {
                *slot = b;
            }
        }
        Ok(n)
    }
}

impl Write for FaultInjectingEisStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_calls += 1;
        if let Some((target_call, partial_bytes)) = self.fail_on_write_call
            && self.write_calls == target_call
        {
            if partial_bytes > 0 {
                let take = partial_bytes.min(buf.len());
                self.tx.extend_from_slice(&buf[..take]);
                self.fail_on_write_call = Some((target_call + 1, 0));
                return Ok(take);
            }
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "simulated pipe break",
            ));
        }
        self.tx.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn counterexample_eis_nonblocking_pump_retries_eintr_instead_of_dropping_session() -> io::Result<()>
{
    let mut rx = build_ready_server_stream()?;
    push_frame(&mut rx, 20, EI_DEVICE_EVT_RESUMED, &77u32.to_le_bytes())?;

    let mut stream = FaultInjectingEisStream::new(rx);
    stream.inject_eintr_reads = 2;
    let mut session = EisKeyboardSession::connect_and_bind(stream)?;
    session.pump_pending_events_with_mode_switch(|st, nb| {
        st.nonblocking = nb;
        Ok(())
    })?;

    assert_eq!(session.last_serial(), 77);
    let finished = session.into_inner();
    assert!(!finished.nonblocking, "blocking mode must be restored");
    assert_eq!(
        finished.inject_eintr_reads, 0,
        "both simulated EINTR probes must be retried and consumed"
    );
    Ok(())
}

#[test]
fn counterexample_eis_short_write_never_appends_corrupted_rollback_frames() -> io::Result<()> {
    let base_session = EisKeyboardSession::connect_and_bind(FaultInjectingEisStream::new(
        build_ready_server_stream()?,
    ))?;
    let establish_writes = base_session.into_inner().write_calls;

    let steps = [
        EisKeyStep::press(EVDEV_KEY_LEFTCTRL),
        EisKeyStep::press(EVDEV_KEY_V),
        EisKeyStep::release(EVDEV_KEY_V),
        EisKeyStep::release(EVDEV_KEY_LEFTCTRL),
    ];

    // Zero-byte failure on step 2 preserves frame boundaries, so rollback emits valid release +
    // stop_emulating frames without desynchronizing the wire stream.
    let mut s_clean = FaultInjectingEisStream::new(build_ready_server_stream()?);
    s_clean.fail_on_write_call = Some((establish_writes + 3, 0));
    let mut sess_clean = EisKeyboardSession::connect_and_bind(s_clean)?;
    assert!(sess_clean.send_key_steps(&steps).is_err());
    let clean_tx = sess_clean.into_inner().tx;
    let mut cursor = Cursor::new(clean_tx.as_slice());
    let mut frame_count = 0usize;
    while (cursor.position() as usize) < clean_tx.len() {
        let _frame = read_eis_frame(&mut cursor)?;
        frame_count += 1;
    }
    assert!(frame_count >= 5);

    // Partial 7-byte short write on step 2 tears the wire frame boundary, so rollback must NOT
    // append extra release/stop bytes onto the torn stub.
    let mut s_torn = FaultInjectingEisStream::new(build_ready_server_stream()?);
    s_torn.fail_on_write_call = Some((establish_writes + 3, 7));
    let mut sess_torn = EisKeyboardSession::connect_and_bind(s_torn)?;
    assert!(sess_torn.send_key_steps(&steps).is_err());
    let torn_tx = sess_torn.into_inner().tx;
    let mut torn_cursor = Cursor::new(torn_tx.as_slice());
    while (torn_cursor.position() as usize) + EIS_HEADER_BYTES <= torn_tx.len() {
        let start = torn_cursor.position();
        if read_eis_frame(&mut torn_cursor).is_err() {
            torn_cursor.set_position(start);
            break;
        }
    }
    let trailing_bytes = torn_tx.len() - torn_cursor.position() as usize;
    assert_eq!(
        trailing_bytes, 7,
        "partial short write must not append rollback frames onto a torn wire boundary"
    );
    Ok(())
}

#[test]
fn property_eis_partial_write_never_appends_extra_bytes_across_all_cut_offsets() -> io::Result<()> {
    let base_session = EisKeyboardSession::connect_and_bind(FaultInjectingEisStream::new(
        build_ready_server_stream()?,
    ))?;
    let establish_writes = base_session.into_inner().write_calls;
    let steps = [
        EisKeyStep::press(EVDEV_KEY_LEFTCTRL),
        EisKeyStep::press(EVDEV_KEY_V),
    ];

    for cut in 1usize..=51 {
        let mut s = FaultInjectingEisStream::new(build_ready_server_stream()?);
        s.fail_on_write_call = Some((establish_writes + 3, cut));
        let mut sess = EisKeyboardSession::connect_and_bind(s)?;
        assert!(sess.send_key_steps(&steps).is_err());
        let tx = sess.into_inner().tx;
        let mut cur = Cursor::new(tx.as_slice());
        while (cur.position() as usize) + EIS_HEADER_BYTES <= tx.len() {
            let start = cur.position();
            if read_eis_frame(&mut cur).is_err() {
                cur.set_position(start);
                break;
            }
        }
        let remainder = tx.len() - cur.position() as usize;
        // Bundle layout is 24-byte `ei_keyboard.key` + 28-byte `ei_device.frame` = 52 bytes.
        // Cutting at `cut < 24` leaves `cut` unparsed stub bytes; cutting at `24 <= cut <= 51`
        // leaves `cut - 24` bytes of the torn `ei_device.frame` — never any appended rollback frame.
        let expected_remainder = if cut < 24 { cut } else { cut - 24 };
        assert_eq!(
            remainder, expected_remainder,
            "unexpected rollback bytes appended after partial write cut={cut}"
        );
    }
    Ok(())
}
