//! Pure-safe Emulated Input Server (`EIS` / `libei` 1.0) wire-protocol keyboard sender client.
//!
//! Implements 16-byte little-endian EIS frame encoding/decoding, sender handshake negotiation,
//! `ei_pingpong` keepalive responses, dynamic `ei_seat` capability discovery and binding for
//! `ei_keyboard`, `ei_device` emulation framing, and automatic LIFO modifier/key release with
//! `stop_emulating` teardown if an intermediate write fails. Contains zero `unsafe` code.

use std::io::{self, Read, Write};
#[cfg(not(target_os = "linux"))]
use std::sync::OnceLock;
#[cfg(not(target_os = "linux"))]
use std::time::Instant;

use cbx_model::SimulatedKey;
use cbx_platform_shared::PasteShortcut;

/// Fixed 16-byte EIS wire frame header size (`object_id: u64`, `msglen: u32`, `opcode: u32`).
pub const EIS_HEADER_BYTES: usize = 16;
const MAX_EIS_FRAME_BYTES: usize = 64 * 1024;
const MAX_SETUP_FRAMES: usize = 256;

const EI_HANDSHAKE_ID: u64 = 0;
const EI_HANDSHAKE_REQ_HANDSHAKE_VERSION: u32 = 0;
const EI_HANDSHAKE_REQ_FINISH: u32 = 1;
const EI_HANDSHAKE_REQ_CONTEXT_TYPE: u32 = 2;
const EI_HANDSHAKE_REQ_NAME: u32 = 3;
const EI_HANDSHAKE_REQ_INTERFACE_VERSION: u32 = 4;

const EI_HANDSHAKE_EVT_HANDSHAKE_VERSION: u32 = 0;
const EI_HANDSHAKE_EVT_INTERFACE_VERSION: u32 = 1;
const EI_HANDSHAKE_EVT_CONNECTION: u32 = 2;

const EI_CONTEXT_TYPE_SENDER: u32 = 1;

const EI_CONNECTION_REQ_DISCONNECT: u32 = 1;
const EI_CONNECTION_EVT_DISCONNECTED: u32 = 0;
const EI_CONNECTION_EVT_SEAT: u32 = 1;
const EI_CONNECTION_EVT_INVALID_OBJECT: u32 = 2;
const EI_CONNECTION_EVT_PING: u32 = 3;

const EI_PINGPONG_REQ_DONE: u32 = 0;

const EI_SEAT_REQ_BIND: u32 = 1;
const EI_SEAT_EVT_DESTROYED: u32 = 0;
const EI_SEAT_EVT_CAPABILITY: u32 = 2;
const EI_SEAT_EVT_DONE: u32 = 3;
const EI_SEAT_EVT_DEVICE: u32 = 4;

const EI_DEVICE_REQ_START_EMULATING: u32 = 1;
const EI_DEVICE_REQ_STOP_EMULATING: u32 = 2;
const EI_DEVICE_REQ_FRAME: u32 = 3;
const EI_DEVICE_EVT_DESTROYED: u32 = 0;
const EI_DEVICE_EVT_INTERFACE: u32 = 5;
const EI_DEVICE_EVT_DONE: u32 = 6;
const EI_DEVICE_EVT_RESUMED: u32 = 7;
const EI_DEVICE_EVT_PAUSED: u32 = 8;

const EI_KEYBOARD_REQ_KEY: u32 = 1;
const EI_KEYBOARD_EVT_DESTROYED: u32 = 0;
const EI_KEYBOARD_EVT_MODIFIERS: u32 = 2;

const EI_KEY_STATE_RELEASED: u32 = 0;
const EI_KEY_STATE_PRESSED: u32 = 1;

/// Linux `evdev` keycode for `KEY_TAB` (`15`).
pub const EVDEV_KEY_TAB: u32 = 15;
/// Linux `evdev` keycode for `KEY_ENTER` (`28`).
pub const EVDEV_KEY_ENTER: u32 = 28;
/// Linux `evdev` keycode for `KEY_LEFTCTRL` (`29`).
pub const EVDEV_KEY_LEFTCTRL: u32 = 29;
/// Linux `evdev` keycode for `KEY_LEFTSHIFT` (`42`).
pub const EVDEV_KEY_LEFTSHIFT: u32 = 42;
/// Linux `evdev` keycode for `KEY_V` (`47`).
pub const EVDEV_KEY_V: u32 = 47;

const SUPPORTED_INTERFACES: &[(&str, u32)] = &[
    ("ei_connection", 1),
    ("ei_callback", 1),
    ("ei_pingpong", 1),
    ("ei_seat", 1),
    ("ei_device", 1),
    ("ei_keyboard", 1),
];

/// Single key transition (`evdev` keycode + press/release state) emitted through `ei_keyboard.key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EisKeyStep {
    pub keycode: u32,
    pub pressed: bool,
}

impl EisKeyStep {
    pub const fn press(keycode: u32) -> Self {
        Self {
            keycode,
            pressed: true,
        }
    }

    pub const fn release(keycode: u32) -> Self {
        Self {
            keycode,
            pressed: false,
        }
    }
}

/// Builds the paired `evdev` press/release sequence for a Wayland paste chord.
pub fn eis_paste_steps(shortcut: PasteShortcut) -> Vec<EisKeyStep> {
    match shortcut {
        PasteShortcut::PrimaryV => vec![
            EisKeyStep::press(EVDEV_KEY_LEFTCTRL),
            EisKeyStep::press(EVDEV_KEY_V),
            EisKeyStep::release(EVDEV_KEY_V),
            EisKeyStep::release(EVDEV_KEY_LEFTCTRL),
        ],
        PasteShortcut::CtrlShiftV => vec![
            EisKeyStep::press(EVDEV_KEY_LEFTCTRL),
            EisKeyStep::press(EVDEV_KEY_LEFTSHIFT),
            EisKeyStep::press(EVDEV_KEY_V),
            EisKeyStep::release(EVDEV_KEY_V),
            EisKeyStep::release(EVDEV_KEY_LEFTSHIFT),
            EisKeyStep::release(EVDEV_KEY_LEFTCTRL),
        ],
    }
}

/// Builds the paired `evdev` press/release sequence for a single navigation key tap.
pub fn eis_key_tap_steps(key: SimulatedKey) -> Vec<EisKeyStep> {
    let code = match key {
        SimulatedKey::Tab => EVDEV_KEY_TAB,
        SimulatedKey::Enter => EVDEV_KEY_ENTER,
    };
    vec![EisKeyStep::press(code), EisKeyStep::release(code)]
}

/// Raw decoded 16-byte-headed EIS wire message frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EisFrame {
    pub object_id: u64,
    pub opcode: u32,
    pub payload: Vec<u8>,
}

/// Encodes an EIS message frame (`object_id`, total `msglen`, `opcode`, and 4-byte-aligned payload).
pub fn encode_eis_frame(object_id: u64, opcode: u32, payload: &[u8]) -> io::Result<Vec<u8>> {
    if !payload.len().is_multiple_of(4) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "EIS frame payload must be padded to a 4-byte boundary",
        ));
    }
    let total_len = EIS_HEADER_BYTES
        .checked_add(payload.len())
        .filter(|&len| len <= MAX_EIS_FRAME_BYTES)
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "EIS frame exceeds size limit")
        })?;
    let msglen_u32 = u32::try_from(total_len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "EIS msglen overflow"))?;

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&object_id.to_le_bytes());
    out.extend_from_slice(&msglen_u32.to_le_bytes());
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Reads and validates one complete 16-byte-headed EIS message frame from `reader`.
pub fn read_eis_frame<R: Read>(reader: &mut R) -> io::Result<EisFrame> {
    let mut header = [0u8; EIS_HEADER_BYTES];
    reader.read_exact(&mut header)?;

    let object_id = u64::from_le_bytes([
        header[0], header[1], header[2], header[3], header[4], header[5], header[6], header[7],
    ]);
    let msglen = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    let opcode = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);

    if !(EIS_HEADER_BYTES..=MAX_EIS_FRAME_BYTES).contains(&msglen) || !msglen.is_multiple_of(4) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid EIS frame length {msglen}"),
        ));
    }

    let payload_len = msglen - EIS_HEADER_BYTES;
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader.read_exact(&mut payload)?;
    }
    Ok(EisFrame {
        object_id,
        opcode,
        payload,
    })
}

#[derive(Default)]
struct EisPayloadBuilder {
    buf: Vec<u8>,
}

impl EisPayloadBuilder {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(32),
        }
    }

    fn put_u32(&mut self, val: u32) {
        self.buf.extend_from_slice(&val.to_le_bytes());
    }

    fn put_u64(&mut self, val: u64) {
        self.buf.extend_from_slice(&val.to_le_bytes());
    }

    fn put_string(&mut self, text: &str) -> io::Result<()> {
        let clean: Vec<u8> = text.bytes().filter(|&b| b != 0).collect();
        let with_nul = clean
            .len()
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "EIS string overflow"))?;
        let len_u32 = u32::try_from(with_nul)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "EIS string too long"))?;
        self.put_u32(len_u32);
        self.buf.extend_from_slice(&clean);
        self.buf.push(0);
        let pad = (4 - (with_nul % 4)) % 4;
        for _ in 0..pad {
            self.buf.push(0);
        }
        Ok(())
    }

    fn finish(self) -> Vec<u8> {
        self.buf
    }
}

struct EisPayloadCursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> EisPayloadCursor<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn take_u32(&mut self) -> io::Result<u32> {
        let end = self
            .offset
            .checked_add(4)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "EIS u32 cursor overflow"))?;
        if end > self.bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated EIS u32 argument",
            ));
        }
        let val = u32::from_le_bytes([
            self.bytes[self.offset],
            self.bytes[self.offset + 1],
            self.bytes[self.offset + 2],
            self.bytes[self.offset + 3],
        ]);
        self.offset = end;
        Ok(val)
    }

    fn take_u64(&mut self) -> io::Result<u64> {
        let end = self
            .offset
            .checked_add(8)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "EIS u64 cursor overflow"))?;
        if end > self.bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated EIS u64 argument",
            ));
        }
        let val = u64::from_le_bytes([
            self.bytes[self.offset],
            self.bytes[self.offset + 1],
            self.bytes[self.offset + 2],
            self.bytes[self.offset + 3],
            self.bytes[self.offset + 4],
            self.bytes[self.offset + 5],
            self.bytes[self.offset + 6],
            self.bytes[self.offset + 7],
        ]);
        self.offset = end;
        Ok(val)
    }

    fn take_string(&mut self) -> io::Result<String> {
        let raw_len = self.take_u32()? as usize;
        if raw_len == 0 {
            return Ok(String::new());
        }
        let pad = (4 - (raw_len % 4)) % 4;
        let padded = raw_len.checked_add(pad).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "EIS string padding overflow")
        })?;
        let end = self.offset.checked_add(padded).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "EIS string cursor overflow")
        })?;
        if end > self.bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated EIS string argument",
            ));
        }
        let str_slice = &self.bytes[self.offset..self.offset + raw_len];
        self.offset = end;
        let trimmed_nul = str_slice.strip_suffix(&[0]).unwrap_or(str_slice);
        Ok(String::from_utf8_lossy(trimmed_nul).into_owned())
    }
}

fn now_monotonic_micros() -> u64 {
    #[cfg(target_os = "linux")]
    {
        super::libc_ext::monotonic_clock_micros()
    }
    #[cfg(not(target_os = "linux"))]
    {
        static MONOTONIC_EPOCH: OnceLock<Instant> = OnceLock::new();
        let epoch = *MONOTONIC_EPOCH.get_or_init(Instant::now);
        u64::try_from(epoch.elapsed().as_micros()).unwrap_or(u64::MAX)
    }
}

/// Negotiated pure-safe `EIS` sender session bound to an emulated `ei_keyboard` device.
pub struct EisKeyboardSession<S: Read + Write> {
    stream: S,
    connection_id: u64,
    seat_id: u64,
    device_id: u64,
    keyboard_id: u64,
    last_serial: u32,
    emulate_sequence: u32,
    last_frame_timestamp_us: u64,
    device_resumed: bool,
}

impl<S: Read + Write> EisKeyboardSession<S> {
    /// Performs the EIS sender handshake over `stream`, binds the seat's `ei_keyboard` capability,
    /// and waits until the compositor marks the virtual keyboard device `resumed`.
    pub fn connect_and_bind(mut stream: S) -> io::Result<Self> {
        let first = read_eis_frame(&mut stream)?;
        if first.object_id != EI_HANDSHAKE_ID || first.opcode != EI_HANDSHAKE_EVT_HANDSHAKE_VERSION
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected initial ei_handshake.handshake_version event",
            ));
        }
        let mut first_cur = EisPayloadCursor::new(&first.payload);
        let server_handshake_ver = first_cur.take_u32()?;
        let negotiated_ver = server_handshake_ver.min(1);
        if negotiated_ver == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "EIS server reported handshake version 0",
            ));
        }

        Self::write_u32_frame(
            &mut stream,
            EI_HANDSHAKE_ID,
            EI_HANDSHAKE_REQ_HANDSHAKE_VERSION,
            negotiated_ver,
        )?;
        Self::write_u32_frame(
            &mut stream,
            EI_HANDSHAKE_ID,
            EI_HANDSHAKE_REQ_CONTEXT_TYPE,
            EI_CONTEXT_TYPE_SENDER,
        )?;
        {
            let mut b = EisPayloadBuilder::new();
            b.put_string("ClipboardX")?;
            let raw = encode_eis_frame(EI_HANDSHAKE_ID, EI_HANDSHAKE_REQ_NAME, &b.finish())?;
            stream.write_all(&raw)?;
        }
        for &(iface, ver) in SUPPORTED_INTERFACES {
            let mut b = EisPayloadBuilder::new();
            b.put_string(iface)?;
            b.put_u32(ver);
            let raw = encode_eis_frame(
                EI_HANDSHAKE_ID,
                EI_HANDSHAKE_REQ_INTERFACE_VERSION,
                &b.finish(),
            )?;
            stream.write_all(&raw)?;
        }
        let finish_raw = encode_eis_frame(EI_HANDSHAKE_ID, EI_HANDSHAKE_REQ_FINISH, &[])?;
        stream.write_all(&finish_raw)?;
        stream.flush()?;

        let mut connection_id: Option<u64> = None;
        let mut last_serial: u32 = 0;
        let mut seat_id: Option<u64> = None;
        let mut keyboard_cap_mask: u64 = 0;
        let mut seat_bound = false;
        let mut device_id: Option<u64> = None;
        let mut keyboard_id: Option<u64> = None;
        let mut device_done = false;
        let mut device_resumed = false;

        for _ in 0..MAX_SETUP_FRAMES {
            let frame = read_eis_frame(&mut stream)?;
            if connection_id.is_none() {
                if frame.object_id == EI_HANDSHAKE_ID {
                    match frame.opcode {
                        EI_HANDSHAKE_EVT_INTERFACE_VERSION => continue,
                        EI_HANDSHAKE_EVT_CONNECTION => {
                            let mut cur = EisPayloadCursor::new(&frame.payload);
                            last_serial = cur.take_u32()?;
                            let cid = cur.take_u64()?;
                            if cid == 0 {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "EIS server assigned invalid connection_id 0",
                                ));
                            }
                            connection_id = Some(cid);
                            continue;
                        }
                        _ => continue,
                    }
                }
                continue;
            }

            let cid = connection_id.unwrap_or(0);
            if frame.object_id == cid {
                match frame.opcode {
                    EI_CONNECTION_EVT_DISCONNECTED => {
                        let mut cur = EisPayloadCursor::new(&frame.payload);
                        let _ = cur.take_u32();
                        let reason = cur.take_u32().unwrap_or(0);
                        let explanation = cur.take_string().unwrap_or_default();
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("EIS server disconnected (reason {reason}): {explanation}"),
                        ));
                    }
                    EI_CONNECTION_EVT_SEAT => {
                        let mut cur = EisPayloadCursor::new(&frame.payload);
                        let sid = cur.take_u64()?;
                        let _ver = cur.take_u32()?;
                        if seat_id.is_none() {
                            seat_id = Some(sid);
                        }
                    }
                    EI_CONNECTION_EVT_INVALID_OBJECT => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "EIS server reported invalid object during setup",
                        ));
                    }
                    EI_CONNECTION_EVT_PING => {
                        let mut cur = EisPayloadCursor::new(&frame.payload);
                        let ping_id = cur.take_u64()?;
                        let _ver = cur.take_u32()?;
                        Self::write_u64_frame(&mut stream, ping_id, EI_PINGPONG_REQ_DONE, 0)?;
                        stream.flush()?;
                    }
                    _ => {}
                }
                continue;
            }

            if Some(frame.object_id) == seat_id {
                match frame.opcode {
                    EI_SEAT_EVT_DESTROYED => {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "EIS seat destroyed before keyboard device was ready",
                        ));
                    }
                    EI_SEAT_EVT_CAPABILITY => {
                        let mut cur = EisPayloadCursor::new(&frame.payload);
                        let mask = cur.take_u64()?;
                        let iface = cur.take_string()?;
                        if iface == "ei_keyboard" {
                            keyboard_cap_mask |= mask;
                        }
                    }
                    EI_SEAT_EVT_DONE => {
                        if !seat_bound {
                            if keyboard_cap_mask == 0 {
                                return Err(io::Error::new(
                                    io::ErrorKind::Unsupported,
                                    "EIS seat does not advertise ei_keyboard capability",
                                ));
                            }
                            Self::write_u64_frame(
                                &mut stream,
                                frame.object_id,
                                EI_SEAT_REQ_BIND,
                                keyboard_cap_mask,
                            )?;
                            stream.flush()?;
                            seat_bound = true;
                        }
                    }
                    EI_SEAT_EVT_DEVICE => {
                        let mut cur = EisPayloadCursor::new(&frame.payload);
                        let did = cur.take_u64()?;
                        let _ver = cur.take_u32()?;
                        if device_id.is_none() {
                            device_id = Some(did);
                        }
                    }
                    _ => {}
                }
                continue;
            }

            if Some(frame.object_id) == device_id {
                match frame.opcode {
                    EI_DEVICE_EVT_DESTROYED => {
                        device_id = None;
                        keyboard_id = None;
                        device_done = false;
                        device_resumed = false;
                    }
                    EI_DEVICE_EVT_INTERFACE => {
                        let mut cur = EisPayloadCursor::new(&frame.payload);
                        let obj_id = cur.take_u64()?;
                        let iface = cur.take_string()?;
                        let _ver = cur.take_u32()?;
                        if iface == "ei_keyboard" {
                            keyboard_id = Some(obj_id);
                        }
                    }
                    EI_DEVICE_EVT_DONE => {
                        device_done = true;
                    }
                    EI_DEVICE_EVT_RESUMED => {
                        let mut cur = EisPayloadCursor::new(&frame.payload);
                        last_serial = cur.take_u32()?;
                        device_resumed = true;
                    }
                    EI_DEVICE_EVT_PAUSED => {
                        let mut cur = EisPayloadCursor::new(&frame.payload);
                        last_serial = cur.take_u32()?;
                        device_resumed = false;
                    }
                    _ => {}
                }

                if device_done
                    && device_resumed
                    && let (Some(sid), Some(did), Some(kid)) = (seat_id, device_id, keyboard_id)
                {
                    return Ok(Self {
                        stream,
                        connection_id: cid,
                        seat_id: sid,
                        device_id: did,
                        keyboard_id: kid,
                        last_serial,
                        emulate_sequence: 0,
                        last_frame_timestamp_us: 0,
                        device_resumed: true,
                    });
                }
                continue;
            }

            if Some(frame.object_id) == keyboard_id {
                match frame.opcode {
                    EI_KEYBOARD_EVT_DESTROYED => {
                        keyboard_id = None;
                    }
                    EI_KEYBOARD_EVT_MODIFIERS => {
                        let mut cur = EisPayloadCursor::new(&frame.payload);
                        if let Ok(serial) = cur.take_u32() {
                            last_serial = serial;
                        }
                    }
                    _ => {}
                }
            }
        }

        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "EIS setup exceeded frame budget without resuming an ei_keyboard device",
        ))
    }

    /// Drains any pending server frames until the underlying stream reports `WouldBlock`/`TimedOut`,
    /// replying to `ei_connection.ping`, tracking updated `last_serial` across `resumed`/`paused`
    /// and `modifiers` events, and failing closed on disconnect, destruction, EOF, or paused state.
    pub fn pump_pending_events(&mut self) -> io::Result<()> {
        self.pump_pending_events_with_mode_switch(|_, _| Ok(()))
    }

    /// Drains pending server frames while probing the first byte in non-blocking mode and
    /// switching back to blocking mode (bounded by socket read timeout) to finish reading any
    /// partial frame and write `ei_pingpong.done` replies without corrupting stream framing.
    pub fn pump_pending_events_with_mode_switch(
        &mut self,
        mut set_nonblocking: impl FnMut(&mut S, bool) -> io::Result<()>,
    ) -> io::Result<()> {
        const MAX_PUMP_FRAMES: usize = 64;
        set_nonblocking(&mut self.stream, true)?;
        let res = (|| {
            for _ in 0..MAX_PUMP_FRAMES {
                let Some(frame) = Self::try_read_nonblocking_frame_with_switch(
                    &mut self.stream,
                    &mut set_nonblocking,
                )?
                else {
                    break;
                };
                self.handle_pumped_frame(frame)?;
                set_nonblocking(&mut self.stream, true)?;
            }
            if !self.device_resumed {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "EIS keyboard device is paused",
                ));
            }
            Ok(())
        })();
        let restore_res = set_nonblocking(&mut self.stream, false);
        res.and(restore_res)
    }

    fn handle_pumped_frame(&mut self, frame: EisFrame) -> io::Result<()> {
        if frame.object_id == self.connection_id {
            match frame.opcode {
                EI_CONNECTION_EVT_DISCONNECTED | EI_CONNECTION_EVT_INVALID_OBJECT => {
                    self.device_resumed = false;
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "EIS server closed or invalidated cached connection",
                    ));
                }
                EI_CONNECTION_EVT_PING => {
                    let mut cur = EisPayloadCursor::new(&frame.payload);
                    let ping_id = cur.take_u64()?;
                    let _ver = cur.take_u32()?;
                    Self::write_u64_frame(&mut self.stream, ping_id, EI_PINGPONG_REQ_DONE, 0)?;
                    self.stream.flush()?;
                }
                _ => {}
            }
        } else if frame.object_id == self.seat_id {
            if frame.opcode == EI_SEAT_EVT_DESTROYED {
                self.device_resumed = false;
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "EIS seat destroyed",
                ));
            }
        } else if frame.object_id == self.device_id {
            match frame.opcode {
                EI_DEVICE_EVT_DESTROYED => {
                    self.device_resumed = false;
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "EIS keyboard device destroyed",
                    ));
                }
                EI_DEVICE_EVT_RESUMED => {
                    let mut cur = EisPayloadCursor::new(&frame.payload);
                    self.last_serial = cur.take_u32()?;
                    self.device_resumed = true;
                }
                EI_DEVICE_EVT_PAUSED => {
                    let mut cur = EisPayloadCursor::new(&frame.payload);
                    self.last_serial = cur.take_u32()?;
                    self.device_resumed = false;
                }
                _ => {}
            }
        } else if frame.object_id == self.keyboard_id {
            match frame.opcode {
                EI_KEYBOARD_EVT_DESTROYED => {
                    self.device_resumed = false;
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "EIS keyboard interface destroyed",
                    ));
                }
                EI_KEYBOARD_EVT_MODIFIERS => {
                    let mut cur = EisPayloadCursor::new(&frame.payload);
                    if let Ok(serial) = cur.take_u32() {
                        self.last_serial = serial;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn try_read_nonblocking_frame_with_switch(
        reader: &mut S,
        set_nonblocking: &mut impl FnMut(&mut S, bool) -> io::Result<()>,
    ) -> io::Result<Option<EisFrame>> {
        let mut header = [0u8; EIS_HEADER_BYTES];
        loop {
            match reader.read(&mut header[..1]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "EIS server closed transport stream",
                    ));
                }
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        }
        // First byte arrived: switch to timeout-bounded blocking mode so a split header/payload
        // never triggers a spurious `WouldBlock` that desynchronizes the wire stream.
        set_nonblocking(reader, false)?;
        reader.read_exact(&mut header[1..])?;
        let object_id = u64::from_le_bytes([
            header[0], header[1], header[2], header[3], header[4], header[5], header[6], header[7],
        ]);
        let msglen = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
        let opcode = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
        if !(EIS_HEADER_BYTES..=MAX_EIS_FRAME_BYTES).contains(&msglen) || !msglen.is_multiple_of(4)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid EIS frame length {msglen}"),
            ));
        }
        let payload_len = msglen - EIS_HEADER_BYTES;
        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            reader.read_exact(&mut payload)?;
        }
        Ok(Some(EisFrame {
            object_id,
            opcode,
            payload,
        }))
    }

    /// Emits an emulated key sequence bracketed by `start_emulating` and `stop_emulating`.
    ///
    /// Each `(ei_keyboard.key, ei_device.frame)` pair is bundled into a single `write_all` call
    /// with a monotonic `CLOCK_MONOTONIC` microsecond timestamp so rollback releases always land
    /// in a distinct frame and never violate libei's single-key-per-frame protocol rule.
    pub fn send_key_steps(&mut self, steps: &[EisKeyStep]) -> io::Result<()> {
        if steps.is_empty() {
            return Ok(());
        }
        self.emulate_sequence = self.emulate_sequence.wrapping_add(1).max(1);
        self.write_start_emulating(self.emulate_sequence)?;
        if let Err(err) = self.stream.flush() {
            let _ = self.write_stop_emulating();
            let _ = self.stream.flush();
            return Err(err);
        }

        let mut held_keys: Vec<u32> = Vec::with_capacity(steps.len());
        for &step in steps {
            if let Err((write_err, wrote_partial)) = self.write_key_step_bundle_tracked(step) {
                if !wrote_partial {
                    self.rollback_held_keys_and_stop(&held_keys);
                }
                return Err(write_err);
            }
            if step.pressed && !held_keys.contains(&step.keycode) {
                held_keys.push(step.keycode);
            }
            if let Err(flush_err) = self.stream.flush() {
                self.rollback_held_keys_and_stop(&held_keys);
                return Err(flush_err);
            }
            if !step.pressed
                && let Some(pos) = held_keys.iter().rposition(|&k| k == step.keycode)
            {
                held_keys.remove(pos);
            }
        }

        for &lingering in held_keys.iter().rev() {
            let res = self
                .write_key_step_bundle_tracked(EisKeyStep::release(lingering))
                .and_then(|()| self.stream.flush().map_err(|e| (e, false)));
            if let Err((err, wrote_partial)) = res {
                if !wrote_partial {
                    let _ = self.write_stop_emulating();
                    let _ = self.stream.flush();
                }
                return Err(err);
            }
        }

        self.write_stop_emulating()?;
        self.stream.flush()
    }

    /// Sends a graceful `ei_connection.disconnect` request before dropping the transport stream.
    pub fn disconnect(&mut self) -> io::Result<()> {
        let raw = encode_eis_frame(self.connection_id, EI_CONNECTION_REQ_DISCONNECT, &[])?;
        self.stream.write_all(&raw)?;
        self.stream.flush()
    }

    pub const fn seat_id(&self) -> u64 {
        self.seat_id
    }

    pub const fn device_id(&self) -> u64 {
        self.device_id
    }

    pub const fn keyboard_id(&self) -> u64 {
        self.keyboard_id
    }

    pub const fn last_serial(&self) -> u32 {
        self.last_serial
    }

    pub const fn is_resumed(&self) -> bool {
        self.device_resumed
    }

    pub fn into_inner(self) -> S {
        self.stream
    }

    fn next_monotonic_timestamp_us(&mut self) -> u64 {
        let sampled = now_monotonic_micros();
        let ts = sampled.max(self.last_frame_timestamp_us);
        self.last_frame_timestamp_us = ts;
        ts
    }

    fn encode_key_step_bundle(&mut self, step: EisKeyStep) -> io::Result<Vec<u8>> {
        let mut key_payload = EisPayloadBuilder::new();
        key_payload.put_u32(step.keycode);
        let state = if step.pressed {
            EI_KEY_STATE_PRESSED
        } else {
            EI_KEY_STATE_RELEASED
        };
        key_payload.put_u32(state);
        let key_frame =
            encode_eis_frame(self.keyboard_id, EI_KEYBOARD_REQ_KEY, &key_payload.finish())?;
        let mut frame_payload = EisPayloadBuilder::new();
        frame_payload.put_u32(self.last_serial);
        frame_payload.put_u64(self.next_monotonic_timestamp_us());
        let dev_frame =
            encode_eis_frame(self.device_id, EI_DEVICE_REQ_FRAME, &frame_payload.finish())?;
        let mut bundle = Vec::with_capacity(key_frame.len() + dev_frame.len());
        bundle.extend_from_slice(&key_frame);
        bundle.extend_from_slice(&dev_frame);
        Ok(bundle)
    }

    fn write_key_step_bundle_tracked(&mut self, step: EisKeyStep) -> Result<(), (io::Error, bool)> {
        let bundle = self.encode_key_step_bundle(step).map_err(|e| (e, false))?;
        let (mut slice, mut wrote_any) = (bundle.as_slice(), false);
        while !slice.is_empty() {
            match self.stream.write(slice) {
                Ok(0) => {
                    return Err((
                        io::Error::new(io::ErrorKind::WriteZero, "EIS short write"),
                        wrote_any,
                    ));
                }
                Ok(n) => {
                    wrote_any = true;
                    slice = &slice[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err((e, wrote_any)),
            }
        }
        Ok(())
    }

    fn rollback_held_keys_and_stop(&mut self, held_keys: &[u32]) {
        for &held_code in held_keys.iter().rev() {
            if let Err((_, true)) =
                self.write_key_step_bundle_tracked(EisKeyStep::release(held_code))
            {
                return;
            }
        }
        let _ = self.write_stop_emulating();
        let _ = self.stream.flush();
    }

    fn write_start_emulating(&mut self, sequence: u32) -> io::Result<()> {
        let mut b = EisPayloadBuilder::new();
        b.put_u32(self.last_serial);
        b.put_u32(sequence);
        let raw = encode_eis_frame(self.device_id, EI_DEVICE_REQ_START_EMULATING, &b.finish())?;
        self.stream.write_all(&raw)
    }

    fn write_stop_emulating(&mut self) -> io::Result<()> {
        Self::write_u32_frame(
            &mut self.stream,
            self.device_id,
            EI_DEVICE_REQ_STOP_EMULATING,
            self.last_serial,
        )
    }

    fn write_u32_frame(stream: &mut S, object_id: u64, opcode: u32, val: u32) -> io::Result<()> {
        let mut b = EisPayloadBuilder::new();
        b.put_u32(val);
        let raw = encode_eis_frame(object_id, opcode, &b.finish())?;
        stream.write_all(&raw)
    }

    fn write_u64_frame(stream: &mut S, object_id: u64, opcode: u32, val: u64) -> io::Result<()> {
        let mut b = EisPayloadBuilder::new();
        b.put_u64(val);
        let raw = encode_eis_frame(object_id, opcode, &b.finish())?;
        stream.write_all(&raw)
    }
}

#[cfg(unix)]
impl EisKeyboardSession<std::os::unix::net::UnixStream> {
    /// Temporarily switches the underlying `UnixStream` to non-blocking mode to probe for queued
    /// server events, restoring timeout-bounded blocking mode while completing any partial frame.
    pub fn pump_unix_pending_events(&mut self) -> io::Result<()> {
        self.pump_pending_events_with_mode_switch(|stream, nonblocking| {
            stream.set_nonblocking(nonblocking)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    const TEST_CONN_ID: u64 = 0xFF00_0000_0000_0001;
    const TEST_PING_ID: u64 = 0xFF00_0000_0000_0002;
    const TEST_SEAT_ID: u64 = 0xFF00_0000_0000_0003;
    const TEST_DEV_ID: u64 = 0xFF00_0000_0000_0004;
    const TEST_KBD_ID: u64 = 0xFF00_0000_0000_0005;
    const TEST_KBD_CAP_MASK: u64 = 0x0002;

    struct MemoryDuplexStream {
        rx: Cursor<Vec<u8>>,
        tx: Vec<u8>,
        fail_once_on_write_call: Option<usize>,
        write_calls: usize,
        fail_once_on_flush_call: Option<usize>,
        flush_calls: usize,
        would_block_at_eof: bool,
        nonblocking: bool,
        block_after_first_byte_when_nonblocking: bool,
    }

    impl MemoryDuplexStream {
        fn new(server_script: Vec<u8>, fail_once_on_flush_call: Option<usize>) -> Self {
            Self {
                rx: Cursor::new(server_script),
                tx: Vec::new(),
                fail_once_on_write_call: None,
                write_calls: 0,
                fail_once_on_flush_call,
                flush_calls: 0,
                would_block_at_eof: false,
                nonblocking: false,
                block_after_first_byte_when_nonblocking: false,
            }
        }

        fn new_nonblocking_tail(server_script: Vec<u8>) -> Self {
            Self {
                would_block_at_eof: true,
                ..Self::new(server_script, None)
            }
        }
    }

    impl Read for MemoryDuplexStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.nonblocking && self.block_after_first_byte_when_nonblocking && buf.len() > 1 {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "split frame requires blocking mode",
                ));
            }
            let n = self.rx.read(buf)?;
            if n == 0 && self.would_block_at_eof {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "no queued frames",
                ));
            }
            Ok(n)
        }
    }

    impl Write for MemoryDuplexStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.write_calls += 1;
            if self.fail_once_on_write_call == Some(self.write_calls) {
                self.fail_once_on_write_call = None;
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "injected transient write error",
                ));
            }
            self.tx.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flush_calls += 1;
            if self.fail_once_on_flush_call == Some(self.flush_calls) {
                self.fail_once_on_flush_call = None;
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "injected transient flush error",
                ));
            }
            Ok(())
        }
    }

    fn append_server_frame(out: &mut Vec<u8>, obj: u64, opcode: u32, payload: &[u8]) {
        if let Ok(raw) = encode_eis_frame(obj, opcode, payload) {
            out.extend_from_slice(&raw);
        }
    }

    fn push_u64_u32(out: &mut Vec<u8>, obj: u64, op: u32, a: u64, b: u32) {
        let mut p = EisPayloadBuilder::new();
        p.put_u64(a);
        p.put_u32(b);
        append_server_frame(out, obj, op, &p.finish());
    }

    fn build_standard_server_handshake_script() -> Vec<u8> {
        let mut script = Vec::new();
        append_server_frame(&mut script, EI_HANDSHAKE_ID, 0, &1u32.to_le_bytes());
        let mut b = EisPayloadBuilder::new();
        let _ = b.put_string("ei_keyboard");
        b.put_u32(1);
        append_server_frame(&mut script, EI_HANDSHAKE_ID, 1, &b.finish());
        let mut conn_b = EisPayloadBuilder::new();
        conn_b.put_u32(10);
        conn_b.put_u64(TEST_CONN_ID);
        append_server_frame(&mut script, EI_HANDSHAKE_ID, 2, &conn_b.finish());
        push_u64_u32(
            &mut script,
            TEST_CONN_ID,
            EI_CONNECTION_EVT_PING,
            TEST_PING_ID,
            1,
        );
        push_u64_u32(
            &mut script,
            TEST_CONN_ID,
            EI_CONNECTION_EVT_SEAT,
            TEST_SEAT_ID,
            1,
        );
        for (mask, name) in [(0x1u64, "ei_pointer"), (TEST_KBD_CAP_MASK, "ei_keyboard")] {
            let mut cb = EisPayloadBuilder::new();
            cb.put_u64(mask);
            let _ = cb.put_string(name);
            append_server_frame(
                &mut script,
                TEST_SEAT_ID,
                EI_SEAT_EVT_CAPABILITY,
                &cb.finish(),
            );
        }
        append_server_frame(&mut script, TEST_SEAT_ID, EI_SEAT_EVT_DONE, &[]);
        push_u64_u32(
            &mut script,
            TEST_SEAT_ID,
            EI_SEAT_EVT_DEVICE,
            TEST_DEV_ID,
            1,
        );
        let mut kb = EisPayloadBuilder::new();
        kb.put_u64(TEST_KBD_ID);
        let _ = kb.put_string("ei_keyboard");
        kb.put_u32(1);
        append_server_frame(
            &mut script,
            TEST_DEV_ID,
            EI_DEVICE_EVT_INTERFACE,
            &kb.finish(),
        );
        append_server_frame(&mut script, TEST_DEV_ID, EI_DEVICE_EVT_DONE, &[]);
        append_server_frame(
            &mut script,
            TEST_DEV_ID,
            EI_DEVICE_EVT_RESUMED,
            &42u32.to_le_bytes(),
        );
        script
    }

    fn decode_all_frames(raw: &[u8]) -> io::Result<Vec<EisFrame>> {
        let mut cur = Cursor::new(raw);
        let mut frames = Vec::new();
        while (cur.position() as usize) < raw.len() {
            frames.push(read_eis_frame(&mut cur)?);
        }
        Ok(frames)
    }

    #[test]
    fn eis_handshake_pingpong_seat_bind_and_ctrl_shift_v_paste_roundtrip() -> io::Result<()> {
        let duplex = MemoryDuplexStream::new(build_standard_server_handshake_script(), None);
        let mut session = EisKeyboardSession::connect_and_bind(duplex)?;
        assert_eq!(session.seat_id(), TEST_SEAT_ID);
        assert_eq!(session.device_id(), TEST_DEV_ID);
        assert_eq!(session.keyboard_id(), TEST_KBD_ID);

        session.send_key_steps(&eis_paste_steps(PasteShortcut::CtrlShiftV))?;
        session.disconnect()?;

        let written = session.into_inner().tx;
        let frames = decode_all_frames(&written)?;

        // Verify ping keepalive reply and seat keyboard capability binding were sent.
        assert!(
            frames
                .iter()
                .any(|f| { f.object_id == TEST_PING_ID && f.opcode == EI_PINGPONG_REQ_DONE })
        );
        assert!(frames.iter().any(|f| {
            f.object_id == TEST_SEAT_ID
                && f.opcode == EI_SEAT_REQ_BIND
                && f.payload == TEST_KBD_CAP_MASK.to_le_bytes()
        }));

        // Extract all `ei_keyboard.key` events in wire order.
        let mut key_ops: Vec<(u32, u32)> = Vec::new();
        for f in &frames {
            if f.object_id == TEST_KBD_ID && f.opcode == EI_KEYBOARD_REQ_KEY {
                let mut c = EisPayloadCursor::new(&f.payload);
                key_ops.push((c.take_u32()?, c.take_u32()?));
            }
        }
        assert_eq!(
            key_ops,
            vec![
                (EVDEV_KEY_LEFTCTRL, EI_KEY_STATE_PRESSED),
                (EVDEV_KEY_LEFTSHIFT, EI_KEY_STATE_PRESSED),
                (EVDEV_KEY_V, EI_KEY_STATE_PRESSED),
                (EVDEV_KEY_V, EI_KEY_STATE_RELEASED),
                (EVDEV_KEY_LEFTSHIFT, EI_KEY_STATE_RELEASED),
                (EVDEV_KEY_LEFTCTRL, EI_KEY_STATE_RELEASED),
            ]
        );
        assert!(
            frames.iter().any(|f| {
                f.object_id == TEST_DEV_ID && f.opcode == EI_DEVICE_REQ_STOP_EMULATING
            })
        );
        assert!(
            frames.iter().any(|f| {
                f.object_id == TEST_CONN_ID && f.opcode == EI_CONNECTION_REQ_DISCONNECT
            })
        );
        Ok(())
    }

    #[test]
    fn eis_midstream_write_failure_releases_held_modifiers_in_lifo_order_and_stops_emulating()
    -> io::Result<()> {
        // Flush call #1 = handshake finish, #2 = pingpong, #3 = seat.bind,
        // #4 = start_emulating, #5 = Ctrl down, #6 = Shift down, #7 = V down (inject error here!).
        let duplex = MemoryDuplexStream::new(build_standard_server_handshake_script(), Some(7));
        let mut session = EisKeyboardSession::connect_and_bind(duplex)?;

        let err = session.send_key_steps(&eis_paste_steps(PasteShortcut::CtrlShiftV));
        assert!(err.is_err());

        let frames = decode_all_frames(&session.into_inner().tx)?;
        let mut key_ops: Vec<(u32, u32)> = Vec::new();
        for f in &frames {
            if f.object_id == TEST_KBD_ID && f.opcode == EI_KEYBOARD_REQ_KEY {
                let mut c = EisPayloadCursor::new(&f.payload);
                key_ops.push((c.take_u32()?, c.take_u32()?));
            }
        }

        // Ctrl down, Shift down, failed V down attempt, followed by automatic LIFO release of
        // Shift -> Ctrl so modifiers never stay stuck in the Wayland compositor.
        let tail_len = key_ops.len();
        assert!(tail_len >= 4);
        assert_eq!(
            &key_ops[tail_len - 2..],
            &[
                (EVDEV_KEY_LEFTSHIFT, EI_KEY_STATE_RELEASED),
                (EVDEV_KEY_LEFTCTRL, EI_KEY_STATE_RELEASED),
            ]
        );
        assert_eq!(
            frames.last().map(|f| (f.object_id, f.opcode)),
            Some((TEST_DEV_ID, EI_DEVICE_REQ_STOP_EMULATING))
        );
        Ok(())
    }

    #[test]
    fn counterexample_eis_flush_failure_releases_already_written_current_press_key()
    -> io::Result<()> {
        // Flush #7 fails right after `V down` was already written into the transport stream.
        // Rollback must release V -> Shift -> Ctrl in strict LIFO order so V is never left stuck.
        let duplex = MemoryDuplexStream::new(build_standard_server_handshake_script(), Some(7));
        let mut session = EisKeyboardSession::connect_and_bind(duplex)?;
        assert!(
            session
                .send_key_steps(&eis_paste_steps(PasteShortcut::CtrlShiftV))
                .is_err()
        );

        let frames = decode_all_frames(&session.into_inner().tx)?;
        let mut key_ops: Vec<(u32, u32)> = Vec::new();
        for f in &frames {
            if f.object_id == TEST_KBD_ID && f.opcode == EI_KEYBOARD_REQ_KEY {
                let mut c = EisPayloadCursor::new(&f.payload);
                key_ops.push((c.take_u32()?, c.take_u32()?));
            }
        }
        assert_eq!(
            key_ops,
            vec![
                (EVDEV_KEY_LEFTCTRL, EI_KEY_STATE_PRESSED),
                (EVDEV_KEY_LEFTSHIFT, EI_KEY_STATE_PRESSED),
                (EVDEV_KEY_V, EI_KEY_STATE_PRESSED),
                (EVDEV_KEY_V, EI_KEY_STATE_RELEASED),
                (EVDEV_KEY_LEFTSHIFT, EI_KEY_STATE_RELEASED),
                (EVDEV_KEY_LEFTCTRL, EI_KEY_STATE_RELEASED),
            ]
        );

        // Even a failure on the very first press (`Ctrl down`, flush #5) must release Ctrl.
        let duplex_first =
            MemoryDuplexStream::new(build_standard_server_handshake_script(), Some(5));
        let mut session_first = EisKeyboardSession::connect_and_bind(duplex_first)?;
        assert!(
            session_first
                .send_key_steps(&eis_paste_steps(PasteShortcut::PrimaryV))
                .is_err()
        );
        let frames_first = decode_all_frames(&session_first.into_inner().tx)?;
        let mut first_ops: Vec<(u32, u32)> = Vec::new();
        for f in &frames_first {
            if f.object_id == TEST_KBD_ID && f.opcode == EI_KEYBOARD_REQ_KEY {
                let mut c = EisPayloadCursor::new(&f.payload);
                first_ops.push((c.take_u32()?, c.take_u32()?));
            }
        }
        assert_eq!(
            first_ops,
            vec![
                (EVDEV_KEY_LEFTCTRL, EI_KEY_STATE_PRESSED),
                (EVDEV_KEY_LEFTCTRL, EI_KEY_STATE_RELEASED),
            ]
        );
        Ok(())
    }

    #[test]
    fn counterexample_eis_pump_pending_events_replies_ping_tracks_serial_and_rejects_paused_or_eof()
    -> io::Result<()> {
        const SECOND_PING_ID: u64 = 0xFF00_0000_0000_0099;

        let mut script = build_standard_server_handshake_script();
        // Server sends ping + paused(77) + resumed(88) while session sits cached between pastes.
        {
            let mut b = EisPayloadBuilder::new();
            b.put_u64(SECOND_PING_ID);
            b.put_u32(1);
            append_server_frame(
                &mut script,
                TEST_CONN_ID,
                EI_CONNECTION_EVT_PING,
                &b.finish(),
            );
            append_server_frame(
                &mut script,
                TEST_DEV_ID,
                EI_DEVICE_EVT_PAUSED,
                &77u32.to_le_bytes(),
            );
            append_server_frame(
                &mut script,
                TEST_DEV_ID,
                EI_DEVICE_EVT_RESUMED,
                &88u32.to_le_bytes(),
            );
        }

        let mut session =
            EisKeyboardSession::connect_and_bind(MemoryDuplexStream::new_nonblocking_tail(script))?;
        assert_eq!(session.last_serial(), 42);
        session.pump_pending_events()?;
        assert_eq!(session.last_serial(), 88);
        assert!(session.is_resumed());
        session.send_key_steps(&eis_key_tap_steps(SimulatedKey::Tab))?;

        let frames = decode_all_frames(&session.into_inner().tx)?;
        assert!(
            frames
                .iter()
                .any(|f| f.object_id == SECOND_PING_ID && f.opcode == EI_PINGPONG_REQ_DONE)
        );
        let start_serial = frames
            .iter()
            .find(|f| f.object_id == TEST_DEV_ID && f.opcode == EI_DEVICE_REQ_START_EMULATING)
            .and_then(|f| EisPayloadCursor::new(&f.payload).take_u32().ok());
        assert_eq!(start_serial, Some(88));

        // Paused device without subsequent resumed must fail closed so caller reconnects.
        let mut paused_script = build_standard_server_handshake_script();
        append_server_frame(
            &mut paused_script,
            TEST_DEV_ID,
            EI_DEVICE_EVT_PAUSED,
            &99u32.to_le_bytes(),
        );
        let mut paused_session = EisKeyboardSession::connect_and_bind(
            MemoryDuplexStream::new_nonblocking_tail(paused_script),
        )?;
        let paused_err = paused_session.pump_pending_events();
        assert_eq!(
            paused_err.err().map(|e| e.kind()),
            Some(io::ErrorKind::BrokenPipe)
        );
        assert!(!paused_session.is_resumed());

        // Server closing the socket (EOF) must fail closed instead of pretending no events arrived.
        let mut eof_session = EisKeyboardSession::connect_and_bind(MemoryDuplexStream::new(
            build_standard_server_handshake_script(),
            None,
        ))?;
        let eof_err = eof_session.pump_pending_events();
        assert_eq!(
            eof_err.err().map(|e| e.kind()),
            Some(io::ErrorKind::ConnectionReset)
        );
        Ok(())
    }

    #[test]
    fn property_eis_flush_failure_at_any_step_leaves_zero_stuck_keys_in_wire_stream()
    -> io::Result<()> {
        let sequences = [
            eis_paste_steps(PasteShortcut::PrimaryV),
            eis_paste_steps(PasteShortcut::CtrlShiftV),
            eis_key_tap_steps(SimulatedKey::Tab),
            eis_key_tap_steps(SimulatedKey::Enter),
        ];

        for seq in &sequences {
            // Flush #4 is start_emulating; #5..(5 + seq.len()) cover every press and release step.
            for fail_call in 4..=(5 + seq.len()) {
                let duplex = MemoryDuplexStream::new(
                    build_standard_server_handshake_script(),
                    Some(fail_call),
                );
                let mut session = EisKeyboardSession::connect_and_bind(duplex)?;
                assert!(
                    session.send_key_steps(seq).is_err(),
                    "expected error at fail_call={fail_call}"
                );

                let frames = decode_all_frames(&session.into_inner().tx)?;
                assert_eq!(
                    frames.last().map(|f| (f.object_id, f.opcode)),
                    Some((TEST_DEV_ID, EI_DEVICE_REQ_STOP_EMULATING)),
                    "missing STOP_EMULATING at fail_call={fail_call}"
                );

                let mut pressed = std::collections::BTreeSet::new();
                for f in &frames {
                    if f.object_id == TEST_KBD_ID && f.opcode == EI_KEYBOARD_REQ_KEY {
                        let mut c = EisPayloadCursor::new(&f.payload);
                        let code = c.take_u32()?;
                        let state = c.take_u32()?;
                        if state == EI_KEY_STATE_PRESSED {
                            pressed.insert(code);
                        } else {
                            pressed.remove(&code);
                        }
                    }
                }
                assert!(
                    pressed.is_empty(),
                    "keys stayed pressed after failure at fail_call={fail_call}: {pressed:?}"
                );
                assert_eis_frame_protocol_invariants(&frames)?;
            }
        }
        Ok(())
    }

    fn assert_eis_frame_protocol_invariants(frames: &[EisFrame]) -> io::Result<()> {
        let mut keys_in_current_frame = std::collections::BTreeSet::new();
        let mut prev_ts = 0u64;
        for f in frames {
            if f.object_id == TEST_KBD_ID && f.opcode == EI_KEYBOARD_REQ_KEY {
                let mut c = EisPayloadCursor::new(&f.payload);
                let code = c.take_u32()?;
                assert!(
                    keys_in_current_frame.insert(code),
                    "libei violation: duplicate keycode {code} emitted within a single ei_device.frame"
                );
            } else if f.object_id == TEST_DEV_ID && f.opcode == EI_DEVICE_REQ_FRAME {
                let mut c = EisPayloadCursor::new(&f.payload);
                let _serial = c.take_u32()?;
                let ts = c.take_u64()?;
                assert!(
                    ts >= prev_ts,
                    "non-monotonic EIS frame timestamp: {ts} < {prev_ts}"
                );
                prev_ts = ts;
                keys_in_current_frame.clear();
            }
        }
        assert!(
            keys_in_current_frame.is_empty(),
            "uncommitted ei_keyboard.key requests remained without closing ei_device.frame: {keys_in_current_frame:?}"
        );
        Ok(())
    }

    #[test]
    fn counterexample_eis_write_fault_and_split_nonblocking_read_obey_libei_protocol()
    -> io::Result<()> {
        // 1. Failing any write during key injection must never split `(key, frame)` across
        //    rollback or emit the same keycode twice inside one `ei_device.frame`.
        let steps = eis_paste_steps(PasteShortcut::PrimaryV);
        for step_write_fault in 1..=(steps.len() + 2) {
            let mut session = EisKeyboardSession::connect_and_bind(MemoryDuplexStream::new(
                build_standard_server_handshake_script(),
                None,
            ))?;
            session.stream.write_calls = 0;
            session.stream.fail_once_on_write_call = Some(step_write_fault);
            assert!(
                session.send_key_steps(&steps).is_err(),
                "expected write fault at call {step_write_fault}"
            );
            let frames = decode_all_frames(&session.into_inner().tx)?;
            assert_eis_frame_protocol_invariants(&frames)?;
        }

        // 2. When a queued server frame arrives split across reads, probing the first byte in
        //    non-blocking mode and switching to blocking mode for the remainder must succeed and
        //    always restore blocking mode on return.
        let mut script = build_standard_server_handshake_script();
        append_server_frame(
            &mut script,
            TEST_DEV_ID,
            EI_DEVICE_EVT_RESUMED,
            &105u32.to_le_bytes(),
        );
        let mut stream = MemoryDuplexStream::new_nonblocking_tail(script);
        stream.block_after_first_byte_when_nonblocking = true;
        let mut session = EisKeyboardSession::connect_and_bind(stream)?;
        session.pump_pending_events_with_mode_switch(|s, nb| {
            s.nonblocking = nb;
            Ok(())
        })?;
        assert_eq!(session.last_serial(), 105);
        assert!(!session.into_inner().nonblocking);
        Ok(())
    }
}
