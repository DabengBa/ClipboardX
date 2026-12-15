//! Pure-safe EIS (`libei` 1.0) wire framing, payload codecs, and `evdev` paste step builders.

use std::io::{self, Read};

use cbx_model::SimulatedKey;
use cbx_platform_shared::PasteShortcut;

/// Fixed 16-byte EIS wire frame header size (`object_id: u64`, `msglen: u32`, `opcode: u32`).
pub const EIS_HEADER_BYTES: usize = 16;
pub(crate) const MAX_EIS_FRAME_BYTES: usize = 64 * 1024;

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

/// Builds the paired `evdev` press/release sequence for a Wayland paste chord using a dynamic
/// layout-resolved `'v'` `evdev` keycode.
pub fn eis_paste_steps_with_v_keycode(shortcut: PasteShortcut, v_keycode: u32) -> Vec<EisKeyStep> {
    let v_code = if v_keycode == 0 {
        EVDEV_KEY_V
    } else {
        v_keycode
    };
    match shortcut {
        PasteShortcut::PrimaryV => vec![
            EisKeyStep::press(EVDEV_KEY_LEFTCTRL),
            EisKeyStep::press(v_code),
            EisKeyStep::release(v_code),
            EisKeyStep::release(EVDEV_KEY_LEFTCTRL),
        ],
        PasteShortcut::CtrlShiftV => vec![
            EisKeyStep::press(EVDEV_KEY_LEFTCTRL),
            EisKeyStep::press(EVDEV_KEY_LEFTSHIFT),
            EisKeyStep::press(v_code),
            EisKeyStep::release(v_code),
            EisKeyStep::release(EVDEV_KEY_LEFTSHIFT),
            EisKeyStep::release(EVDEV_KEY_LEFTCTRL),
        ],
    }
}

/// Builds the paired `evdev` press/release sequence for a Wayland paste chord using QWERTY `KEY_V`.
pub fn eis_paste_steps(shortcut: PasteShortcut) -> Vec<EisKeyStep> {
    eis_paste_steps_with_v_keycode(shortcut, EVDEV_KEY_V)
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
pub(crate) struct EisPayloadBuilder {
    buf: Vec<u8>,
}

impl EisPayloadBuilder {
    pub(crate) fn new() -> Self {
        Self {
            buf: Vec::with_capacity(32),
        }
    }

    pub(crate) fn put_u32(&mut self, val: u32) {
        self.buf.extend_from_slice(&val.to_le_bytes());
    }

    pub(crate) fn put_u64(&mut self, val: u64) {
        self.buf.extend_from_slice(&val.to_le_bytes());
    }

    pub(crate) fn put_string(&mut self, text: &str) -> io::Result<()> {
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

    pub(crate) fn finish(self) -> Vec<u8> {
        self.buf
    }
}

pub(crate) struct EisPayloadCursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> EisPayloadCursor<'a> {
    pub(crate) const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    pub(crate) fn take_u32(&mut self) -> io::Result<u32> {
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

    pub(crate) fn take_u64(&mut self) -> io::Result<u64> {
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

    pub(crate) fn take_string(&mut self) -> io::Result<String> {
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

/// Reads an EIS frame from a Unix domain socket while capturing any `SCM_RIGHTS` file descriptor
/// attached to `ei_keyboard.keymap` (such as an XKB v1 memfd).
#[cfg(target_os = "linux")]
pub(crate) fn read_unix_eis_frame_with_fd(
    stream: &std::os::unix::net::UnixStream,
) -> io::Result<(EisFrame, Option<std::os::fd::OwnedFd>)> {
    use std::ffi::{c_int, c_void};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

    const SOL_SOCKET: c_int = 1;
    const SCM_RIGHTS: c_int = 1;
    const MSG_CMSG_CLOEXEC: c_int = 0x4000_0000;
    const EINTR: i32 = 4;

    #[repr(C)]
    struct IoVec {
        iov_base: *mut c_void,
        iov_len: usize,
    }

    #[repr(C)]
    struct MsgHdr {
        msg_name: *mut c_void,
        msg_namelen: u32,
        msg_iov: *mut IoVec,
        msg_iovlen: usize,
        msg_control: *mut c_void,
        msg_controllen: usize,
        msg_flags: c_int,
    }

    #[repr(C)]
    struct CMsgHdr {
        cmsg_len: usize,
        cmsg_level: c_int,
        cmsg_type: c_int,
    }

    unsafe extern "C" {
        fn recvmsg(sockfd: c_int, msg: *mut MsgHdr, flags: c_int) -> isize;
    }

    const fn cmsg_align(len: usize) -> usize {
        let align = std::mem::size_of::<usize>();
        (len + align - 1) & !(align - 1)
    }

    fn recv_exact_capturing_fd(
        fd: RawFd,
        buf: &mut [u8],
        captured: &mut Option<OwnedFd>,
    ) -> io::Result<()> {
        let mut offset = 0usize;
        while offset < buf.len() {
            let mut iov = IoVec {
                iov_base: buf[offset..].as_mut_ptr().cast::<c_void>(),
                iov_len: buf.len() - offset,
            };
            let mut cmsg_buf = [0usize; 16];
            let mut hdr = MsgHdr {
                msg_name: std::ptr::null_mut(),
                msg_namelen: 0,
                msg_iov: &raw mut iov,
                msg_iovlen: 1,
                msg_control: cmsg_buf.as_mut_ptr().cast::<c_void>(),
                msg_controllen: std::mem::size_of_val(&cmsg_buf),
                msg_flags: 0,
            };
            // SAFETY: Stack buffers `buf[offset..]` and `cmsg_buf` are valid for `recvmsg`.
            let n = unsafe { recvmsg(fd, &raw mut hdr, MSG_CMSG_CLOEXEC) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(EINTR) {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EIS server closed transport stream",
                ));
            }
            if hdr.msg_controllen > 0 {
                let mut pos = 0usize;
                let base = hdr.msg_control.cast::<u8>();
                while pos + std::mem::size_of::<CMsgHdr>() <= hdr.msg_controllen {
                    // SAFETY: Bounded inside `cmsg_buf` by `hdr.msg_controllen`.
                    let cmsg = unsafe { base.add(pos).cast::<CMsgHdr>().read_unaligned() };
                    if cmsg.cmsg_len < std::mem::size_of::<CMsgHdr>()
                        || pos + cmsg.cmsg_len > hdr.msg_controllen
                    {
                        break;
                    }
                    if cmsg.cmsg_level == SOL_SOCKET && cmsg.cmsg_type == SCM_RIGHTS {
                        let data_off = cmsg_align(std::mem::size_of::<CMsgHdr>());
                        let count =
                            cmsg.cmsg_len.saturating_sub(data_off) / std::mem::size_of::<RawFd>();
                        for i in 0..count {
                            // SAFETY: Reads kernel-provided `SCM_RIGHTS` fd and wraps it in `OwnedFd`.
                            let raw_fd = unsafe {
                                base.add(pos + data_off + i * std::mem::size_of::<RawFd>())
                                    .cast::<RawFd>()
                                    .read_unaligned()
                            };
                            if raw_fd >= 0 {
                                // SAFETY: Kernel transferred ownership of `raw_fd`.
                                let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                                if captured.is_none() {
                                    *captured = Some(owned);
                                }
                            }
                        }
                    }
                    let step = cmsg_align(cmsg.cmsg_len);
                    if step == 0 {
                        break;
                    }
                    pos += step;
                }
            }
            offset += n as usize;
        }
        Ok(())
    }

    let raw_fd = stream.as_raw_fd();
    let mut header = [0u8; EIS_HEADER_BYTES];
    let mut attached_fd = None;
    recv_exact_capturing_fd(raw_fd, &mut header, &mut attached_fd)?;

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
        recv_exact_capturing_fd(raw_fd, &mut payload, &mut attached_fd)?;
    }

    Ok((
        EisFrame {
            object_id,
            opcode,
            payload,
        },
        attached_fd,
    ))
}
