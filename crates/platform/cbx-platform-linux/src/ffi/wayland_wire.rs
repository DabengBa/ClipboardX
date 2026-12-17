//! Pure-safe Wayland data-control wire protocol constants, frame/payload codecs, global
//! negotiation, and atomic multi-MIME source builders (zero `unsafe` code, zero `libwayland`).

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;

use cbx_model::{
    ClipboardPayload, ClipboardWriteBatch, MAX_SINGLE_NATIVE_FORMAT_BYTES,
    MAX_TOTAL_NATIVE_BATCH_BYTES, OsKind,
};
use cbx_platform_shared::{
    LINUX_KDE_PASSWORD_MANAGER_HINT_TARGET, LINUX_KDE_PASSWORD_MANAGER_HINT_VALUE,
    encode_gnome_copied_files_paths, encode_uri_list_paths, is_forbidden_native_raw_format,
    normalize_html_for_clipboard_write,
};

/// Upper inclusive bound for Wayland client-allocated object IDs (`0x0000_0002..=0xFEFF_FFFF`);
/// IDs `>= 0xFF00_0000` are reserved for server-allocated objects (`zwlr_data_control_offer_v1`).
pub const WL_MAX_CLIENT_OBJECT_ID: u32 = 0xFEFF_FFFF;

/// Advances a Wayland client object ID strictly within `[2, WL_MAX_CLIENT_OBJECT_ID]` without
/// wrapping into `0`, `wl_display (1)`, or the server-allocated ID namespace.
pub const fn next_wayland_client_object_id(current: u32) -> u32 {
    if current < 2 || current >= WL_MAX_CLIENT_OBJECT_ID {
        2
    } else {
        current + 1
    }
}

/// Disposition for an incoming Wayland `data_source.send(mime, fd)` event.
///
/// Every `send` event carries an `SCM_RIGHTS` file descriptor in the kernel socket control
/// stream; stale sources MUST still pop and close their descriptor so subsequent sends for a
/// newer (potentially confidential) clipboard source never inherit a previous peer's pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaylandSourceSendDisposition {
    /// Active source matched: write requested MIME bytes to the popped peer pipe FD.
    WriteActive,
    /// Stale or destroyed source: pop and close the peer pipe FD without writing anything.
    DiscardStale,
    /// No FD was available in the control queue.
    NoDescriptor,
}

/// Classifies how the native Wayland source server must handle a `DC_SOURCE_EVT_SEND` frame.
pub const fn classify_wayland_source_send(
    frame_object_id: u32,
    active_source_id: u32,
    has_fd: bool,
) -> WaylandSourceSendDisposition {
    if !has_fd {
        WaylandSourceSendDisposition::NoDescriptor
    } else if active_source_id != 0 && frame_object_id == active_source_id {
        WaylandSourceSendDisposition::WriteActive
    } else {
        WaylandSourceSendDisposition::DiscardStale
    }
}

/// Returns `true` when an incoming wire frame on the source server connection is a
/// `data_source.send(mime, fd)` event carrying an `SCM_RIGHTS` file descriptor that MUST be
/// popped from `received_fds` to keep the kernel control-message queue 1:1 with wire frames.
pub fn is_wayland_source_server_send_frame(
    frame_object_id: u32,
    frame_opcode: u16,
    known_source_id: bool,
    fixed_non_source_ids: &[u32],
) -> bool {
    if frame_opcode != DC_SOURCE_EVT_SEND {
        return false;
    }
    known_source_id
        || ((2..=WL_MAX_CLIENT_OBJECT_ID).contains(&frame_object_id)
            && !fixed_non_source_ids.contains(&frame_object_id))
}

/// Standardized Wayland data-control protocol global name (Wayland 1.24+ / KDE Plasma 6.3+).
pub const EXT_DATA_CONTROL_MANAGER_IFACE: &str = "ext_data_control_manager_v1";
/// wlroots data-control protocol global name (Sway, Hyprland, Niri, River, COSMIC, KDE <6.3).
pub const WLR_DATA_CONTROL_MANAGER_IFACE: &str = "zwlr_data_control_manager_v1";
/// Core Wayland seat interface required to obtain a per-seat data-control device.
pub const WL_SEAT_IFACE: &str = "wl_seat";

/// Fixed 8-byte Wayland wire message header size (`object_id: u32`, `(size << 16) | opcode: u32`).
pub const WL_HEADER_BYTES: usize = 8;
const MAX_WL_MESSAGE_BYTES: usize = 64 * 1024;

#[cfg(target_os = "linux")]
pub(crate) const WL_DISPLAY_ID: u32 = 1;
#[cfg(target_os = "linux")]
pub(crate) const WL_DISPLAY_REQ_SYNC: u16 = 0;
#[cfg(target_os = "linux")]
pub(crate) const WL_DISPLAY_REQ_GET_REGISTRY: u16 = 1;
#[cfg(target_os = "linux")]
pub(crate) const WL_DISPLAY_EVT_ERROR: u16 = 0;
#[cfg(target_os = "linux")]
pub(crate) const WL_DISPLAY_EVT_DELETE_ID: u16 = 1;
#[cfg(target_os = "linux")]
pub(crate) const WL_CALLBACK_EVT_DONE: u16 = 0;
#[cfg(target_os = "linux")]
pub(crate) const WL_REGISTRY_REQ_BIND: u16 = 0;
#[cfg(target_os = "linux")]
pub(crate) const WL_REGISTRY_EVT_GLOBAL: u16 = 0;

// Both `ext_data_control_manager_v1` and `zwlr_data_control_manager_v1` share identical opcodes.
#[cfg(target_os = "linux")]
pub(crate) const DC_MANAGER_REQ_CREATE_DATA_SOURCE: u16 = 0;
#[cfg(target_os = "linux")]
pub(crate) const DC_MANAGER_REQ_GET_DATA_DEVICE: u16 = 1;
#[cfg(target_os = "linux")]
pub(crate) const DC_MANAGER_REQ_DESTROY: u16 = 2;

#[cfg(target_os = "linux")]
pub(crate) const DC_DEVICE_REQ_SET_SELECTION: u16 = 0;
#[cfg(target_os = "linux")]
pub(crate) const DC_DEVICE_REQ_DESTROY: u16 = 1;
#[cfg(target_os = "linux")]
pub(crate) const DC_DEVICE_EVT_DATA_OFFER: u16 = 0;
#[cfg(target_os = "linux")]
pub(crate) const DC_DEVICE_EVT_SELECTION: u16 = 1;
#[cfg(target_os = "linux")]
pub(crate) const DC_DEVICE_EVT_FINISHED: u16 = 2;
#[cfg(target_os = "linux")]
pub(crate) const DC_DEVICE_EVT_PRIMARY_SELECTION: u16 = 3;

#[cfg(target_os = "linux")]
pub(crate) const DC_OFFER_REQ_RECEIVE: u16 = 0;
#[cfg(target_os = "linux")]
pub(crate) const DC_OFFER_REQ_DESTROY: u16 = 1;
#[cfg(target_os = "linux")]
pub(crate) const DC_OFFER_EVT_OFFER: u16 = 0;

#[cfg(target_os = "linux")]
pub(crate) const DC_SOURCE_REQ_OFFER: u16 = 0;
#[cfg(target_os = "linux")]
pub(crate) const DC_SOURCE_REQ_DESTROY: u16 = 1;
pub(crate) const DC_SOURCE_EVT_SEND: u16 = 0;
#[cfg(target_os = "linux")]
pub(crate) const DC_SOURCE_EVT_CANCELLED: u16 = 1;

/// Data-control protocol variant advertised by the active Wayland compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataControlProtocolKind {
    ExtV1,
    WlrV1,
}

impl DataControlProtocolKind {
    pub const fn interface_name(self) -> &'static str {
        match self {
            Self::ExtV1 => EXT_DATA_CONTROL_MANAGER_IFACE,
            Self::WlrV1 => WLR_DATA_CONTROL_MANAGER_IFACE,
        }
    }
}

/// Advertised Wayland global entry collected during `wl_registry` discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WlGlobal {
    pub name: u32,
    pub interface: String,
    pub version: u32,
}

/// Selected data-control manager and seat globals for binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedDataControlGlobals {
    pub protocol: DataControlProtocolKind,
    pub manager_name: u32,
    pub manager_version: u32,
    pub seat_name: u32,
    pub seat_version: u32,
}

/// Result of probing native Wayland data-control availability on the compositor socket.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeDataControlAvailability {
    Available(DataControlProtocolKind),
    CompositorRestricted,
    NoWaylandSocket,
}

/// Resolves the Wayland compositor Unix domain socket path from `WAYLAND_DISPLAY` and
/// `XDG_RUNTIME_DIR` following the standard Wayland client connection algorithm.
pub fn resolve_wayland_socket_path(
    wayland_display: Option<&str>,
    xdg_runtime_dir: Option<&str>,
) -> Option<PathBuf> {
    let display = wayland_display.map(str::trim).filter(|s| !s.is_empty())?;
    if display.starts_with('/') {
        return Some(PathBuf::from(display));
    }
    let runtime = xdg_runtime_dir.map(str::trim).filter(|s| !s.is_empty())?;
    Some(PathBuf::from(runtime).join(display))
}

/// Selects the highest-priority data-control manager (`ext_data_control_manager_v1` over
/// `zwlr_data_control_manager_v1`) together with the first `wl_seat` global.
pub fn select_data_control_globals(globals: &[WlGlobal]) -> Option<SelectedDataControlGlobals> {
    let seat = globals.iter().find(|g| g.interface == WL_SEAT_IFACE)?;
    let ext = globals
        .iter()
        .find(|g| g.interface == EXT_DATA_CONTROL_MANAGER_IFACE);
    let wlr = globals
        .iter()
        .find(|g| g.interface == WLR_DATA_CONTROL_MANAGER_IFACE);

    let (protocol, manager) = if let Some(ext_g) = ext {
        (DataControlProtocolKind::ExtV1, ext_g)
    } else {
        (DataControlProtocolKind::WlrV1, wlr?)
    };

    Some(SelectedDataControlGlobals {
        protocol,
        manager_name: manager.name,
        manager_version: manager.version.clamp(1, 2),
        seat_name: seat.name,
        seat_version: seat.version.clamp(1, 1),
    })
}

/// Decoded raw Wayland wire message frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WlFrame {
    pub object_id: u32,
    pub opcode: u16,
    pub payload: Vec<u8>,
}

/// Encodes a Wayland wire message with 8-byte header (`object_id`, `(size << 16) | opcode`).
pub fn encode_wl_frame(object_id: u32, opcode: u16, payload: &[u8]) -> io::Result<Vec<u8>> {
    if !payload.len().is_multiple_of(4) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Wayland wire payload must be 4-byte aligned",
        ));
    }
    let total_len = WL_HEADER_BYTES
        .checked_add(payload.len())
        .filter(|&len| len <= MAX_WL_MESSAGE_BYTES && len <= u16::MAX as usize)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Wayland wire message exceeds maximum frame size",
            )
        })?;
    let size_and_opcode = ((total_len as u32) << 16) | u32::from(opcode);
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&object_id.to_ne_bytes());
    out.extend_from_slice(&size_and_opcode.to_ne_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Decodes a single Wayland wire frame from the prefix of `buf`, returning `(frame, bytes_consumed)`
/// or `Ok(None)` when more bytes are required.
pub fn try_decode_wl_frame(buf: &[u8]) -> io::Result<Option<(WlFrame, usize)>> {
    if buf.len() < WL_HEADER_BYTES {
        return Ok(None);
    }
    let object_id = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let word1 = u32::from_ne_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let total_len = (word1 >> 16) as usize;
    let opcode = (word1 & 0xFFFF) as u16;
    if !(WL_HEADER_BYTES..=MAX_WL_MESSAGE_BYTES).contains(&total_len)
        || !total_len.is_multiple_of(4)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid Wayland frame length {total_len}"),
        ));
    }
    if buf.len() < total_len {
        return Ok(None);
    }
    Ok(Some((
        WlFrame {
            object_id,
            opcode,
            payload: buf[WL_HEADER_BYTES..total_len].to_vec(),
        },
        total_len,
    )))
}

#[derive(Default)]
pub(crate) struct WlPayloadBuilder {
    buf: Vec<u8>,
}

impl WlPayloadBuilder {
    pub(crate) fn new() -> Self {
        Self {
            buf: Vec::with_capacity(32),
        }
    }

    pub(crate) fn put_u32(&mut self, val: u32) {
        self.buf.extend_from_slice(&val.to_ne_bytes());
    }

    pub(crate) fn put_string(&mut self, text: &str) -> io::Result<()> {
        let len_with_nul = text
            .len()
            .checked_add(1)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "Wayland string too long")
            })?;
        self.put_u32(len_with_nul);
        self.buf.extend_from_slice(text.as_bytes());
        self.buf.push(0);
        let pad = (4 - (self.buf.len() % 4)) % 4;
        self.buf.resize(self.buf.len() + pad, 0);
        Ok(())
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.buf
    }
}

pub(crate) struct WlPayloadCursor<'a> {
    slice: &'a [u8],
    offset: usize,
}

impl<'a> WlPayloadCursor<'a> {
    pub(crate) const fn new(slice: &'a [u8]) -> Self {
        Self { slice, offset: 0 }
    }

    pub(crate) fn take_u32(&mut self) -> io::Result<u32> {
        let end = self.offset.checked_add(4).ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "Wayland payload overflow")
        })?;
        let chunk = self
            .slice
            .get(self.offset..end)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated Wayland u32"))?;
        self.offset = end;
        Ok(u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
    }

    pub(crate) fn take_string(&mut self) -> io::Result<String> {
        let len_with_nul = self.take_u32()? as usize;
        if len_with_nul == 0 {
            return Ok(String::new());
        }
        let padded = (len_with_nul + 3) & !3;
        let end = self.offset.checked_add(padded).ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "Wayland string overflow")
        })?;
        let raw = self.slice.get(self.offset..end).ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "truncated Wayland string")
        })?;
        self.offset = end;
        let content_len = len_with_nul.saturating_sub(1);
        Ok(String::from_utf8_lossy(&raw[..content_len]).into_owned())
    }
}

/// Builds the complete ordered MIME -> bytes table to offer atomically on a single Wayland
/// data-control source, including `x-kde-passwordManagerHint` when `confidential` is `true`.
pub fn build_wayland_source_mime_entries(
    payload: &ClipboardPayload,
    confidential: bool,
) -> Vec<(String, Vec<u8>)> {
    let mut entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(6);
    match payload {
        ClipboardPayload::Text { plain } => {
            let bytes = plain.as_bytes().to_vec();
            entries.push(("text/plain;charset=utf-8".to_owned(), bytes.clone()));
            entries.push(("text/plain".to_owned(), bytes.clone()));
            entries.push(("UTF8_STRING".to_owned(), bytes));
        }
        ClipboardPayload::RichText { plain, html, rtf } => {
            if let Some(h) = html {
                let clean = normalize_html_for_clipboard_write(h);
                if !clean.is_empty() {
                    entries.push(("text/html".to_owned(), clean.into_bytes()));
                }
            }
            if let Some(r) = rtf
                && !r.is_empty()
            {
                entries.push(("text/rtf".to_owned(), r.as_bytes().to_vec()));
            }
            let bytes = plain.as_bytes().to_vec();
            entries.push(("text/plain;charset=utf-8".to_owned(), bytes.clone()));
            entries.push(("text/plain".to_owned(), bytes.clone()));
            entries.push(("UTF8_STRING".to_owned(), bytes));
        }
        ClipboardPayload::Image { png_bytes, .. } => {
            entries.push(("image/png".to_owned(), png_bytes.clone()));
        }
        ClipboardPayload::Files { paths } => {
            let uri_list = encode_uri_list_paths(paths);
            entries.push(("text/uri-list".to_owned(), uri_list.into_bytes()));
        }
    }
    if confidential {
        entries.push((
            LINUX_KDE_PASSWORD_MANAGER_HINT_TARGET.to_owned(),
            LINUX_KDE_PASSWORD_MANAGER_HINT_VALUE.to_vec(),
        ));
    }
    entries
}

/// Builds the full ordered MIME -> bytes table for a multi-format [`ClipboardWriteBatch`],
/// combining canonical payload representations, optional staged image file URIs, safe Linux
/// native formats within size budgets, and `x-kde-passwordManagerHint` for confidential writes.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn build_wayland_source_batch_mime_entries(
    batch: &ClipboardWriteBatch,
) -> Vec<(String, Vec<u8>)> {
    let mut entries =
        build_wayland_source_mime_entries(&batch.primary, batch.sensitivity.is_confidential());
    let mut seen: Vec<String> = entries.iter().map(|(m, _)| m.clone()).collect();

    if !batch.staged_file_paths.is_empty() && !seen.iter().any(|m| m == "text/uri-list") {
        let uri_list = encode_uri_list_paths(&batch.staged_file_paths);
        if !uri_list.is_empty() {
            entries.push(("text/uri-list".to_owned(), uri_list.into_bytes()));
            seen.push("text/uri-list".to_owned());
        }
        let gnome_files = encode_gnome_copied_files_paths(&batch.staged_file_paths);
        if !gnome_files.is_empty() && !seen.iter().any(|m| m == "x-special/gnome-copied-files") {
            entries.push(("x-special/gnome-copied-files".to_owned(), gnome_files));
            seen.push("x-special/gnome-copied-files".to_owned());
        }
    }

    let mut total_native_bytes = 0usize;
    for nf in &batch.native_formats {
        if nf.os_kind != OsKind::Linux {
            continue;
        }
        let mime = nf.format_name.trim();
        if mime.is_empty()
            || nf.bytes.is_empty()
            || nf.bytes.len() > MAX_SINGLE_NATIVE_FORMAT_BYTES
            || is_forbidden_native_raw_format(mime)
            || seen.iter().any(|prev| prev.eq_ignore_ascii_case(mime))
        {
            continue;
        }
        let Some(next_total) = total_native_bytes.checked_add(nf.bytes.len()) else {
            continue;
        };
        if next_total > MAX_TOTAL_NATIVE_BATCH_BYTES {
            continue;
        }
        total_native_bytes = next_total;
        seen.push(mime.to_owned());
        entries.push((mime.to_owned(), nf.bytes.clone()));
    }
    entries
}

/// Converts a list of `(mime, bytes)` pairs into an O(1) lookup map while preserving offer order.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn index_mime_entries(
    entries: Vec<(String, Vec<u8>)>,
) -> (Vec<String>, HashMap<String, Vec<u8>>) {
    let mut order = Vec::with_capacity(entries.len());
    let mut map = HashMap::with_capacity(entries.len());
    for (mime, bytes) in entries {
        if !map.contains_key(&mime) {
            order.push(mime.clone());
        }
        map.insert(mime, bytes);
    }
    (order, map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn property_wayland_wire_frame_and_string_codec_roundtrip_all_alignments() {
        for text in [
            "",
            "a",
            "ab",
            "abc",
            "abcd",
            "text/plain;charset=utf-8",
            "x-kde-passwordManagerHint",
        ] {
            let mut builder = WlPayloadBuilder::new();
            builder.put_u32(42);
            assert!(builder.put_string(text).is_ok());
            builder.put_u32(99);
            let payload = builder.finish();
            assert!(payload.len().is_multiple_of(4));

            let encoded = encode_wl_frame(7, 3, &payload);
            assert!(encoded.is_ok());
            if let Ok(raw) = encoded {
                let decoded = try_decode_wl_frame(&raw);
                assert!(decoded.is_ok());
                if let Ok(Some((frame, consumed))) = decoded {
                    assert_eq!(consumed, raw.len());
                    assert_eq!(frame.object_id, 7);
                    assert_eq!(frame.opcode, 3);
                    let mut cur = WlPayloadCursor::new(&frame.payload);
                    assert_eq!(cur.take_u32().ok(), Some(42));
                    assert_eq!(cur.take_string().ok().as_deref(), Some(text));
                    assert_eq!(cur.take_u32().ok(), Some(99));
                }
            }
        }
    }

    #[test]
    fn counterexample_select_data_control_globals_prefers_ext_v1_and_rejects_missing_protocol() {
        let both = vec![
            WlGlobal {
                name: 10,
                interface: WL_SEAT_IFACE.to_owned(),
                version: 7,
            },
            WlGlobal {
                name: 20,
                interface: WLR_DATA_CONTROL_MANAGER_IFACE.to_owned(),
                version: 2,
            },
            WlGlobal {
                name: 30,
                interface: EXT_DATA_CONTROL_MANAGER_IFACE.to_owned(),
                version: 1,
            },
        ];
        let picked = select_data_control_globals(&both);
        assert_eq!(
            picked,
            Some(SelectedDataControlGlobals {
                protocol: DataControlProtocolKind::ExtV1,
                manager_name: 30,
                manager_version: 1,
                seat_name: 10,
                seat_version: 1,
            })
        );

        let wlr_only = vec![both[0].clone(), both[1].clone()];
        assert_eq!(
            select_data_control_globals(&wlr_only).map(|g| g.protocol),
            Some(DataControlProtocolKind::WlrV1)
        );
        assert_eq!(
            DataControlProtocolKind::ExtV1.interface_name(),
            EXT_DATA_CONTROL_MANAGER_IFACE
        );
        assert_eq!(
            DataControlProtocolKind::WlrV1.interface_name(),
            WLR_DATA_CONTROL_MANAGER_IFACE
        );

        // GNOME Wayland without data-control global must resolve to None (CompositorRestricted).
        let gnome_only = vec![both[0].clone()];
        assert_eq!(select_data_control_globals(&gnome_only), None);
    }

    #[test]
    fn counterexample_wayland_source_entries_offer_atomic_rich_text_and_confidential_hint() {
        let rich = ClipboardPayload::RichText {
            plain: "hello".to_owned(),
            html: Some("<b>hello</b>".to_owned()),
            rtf: Some("{\\rtf1 hello}".to_owned()),
        };
        let entries = build_wayland_source_mime_entries(&rich, true);
        let mimes: Vec<&str> = entries.iter().map(|(m, _)| m.as_str()).collect();
        assert!(mimes.contains(&"text/html"));
        assert!(mimes.contains(&"text/rtf"));
        assert!(mimes.contains(&"text/plain;charset=utf-8"));
        assert!(mimes.contains(&"text/plain"));
        assert!(mimes.contains(&"UTF8_STRING"));
        assert!(mimes.contains(&LINUX_KDE_PASSWORD_MANAGER_HINT_TARGET));
        let (order, map) = index_mime_entries(entries);
        assert_eq!(order.len(), map.len());
        assert_eq!(
            map.get(LINUX_KDE_PASSWORD_MANAGER_HINT_TARGET)
                .map(Vec::as_slice),
            Some(LINUX_KDE_PASSWORD_MANAGER_HINT_VALUE)
        );

        let non_secret = build_wayland_source_mime_entries(
            &ClipboardPayload::Text {
                plain: "abc".to_owned(),
            },
            false,
        );
        assert!(
            !non_secret
                .iter()
                .any(|(m, _)| m == LINUX_KDE_PASSWORD_MANAGER_HINT_TARGET)
        );
    }

    #[test]
    fn resolve_wayland_socket_path_handles_relative_and_absolute_display() {
        assert_eq!(
            resolve_wayland_socket_path(Some("wayland-0"), Some("/run/user/1000")),
            Some(PathBuf::from("/run/user/1000/wayland-0"))
        );
        assert_eq!(
            resolve_wayland_socket_path(Some("/tmp/custom-wl.sock"), None),
            Some(PathBuf::from("/tmp/custom-wl.sock"))
        );
        assert_eq!(
            resolve_wayland_socket_path(None, Some("/run/user/1000")),
            None
        );
        assert_eq!(resolve_wayland_socket_path(Some("wayland-0"), None), None);
    }

    #[test]
    fn counterexample_stale_wayland_source_send_pops_and_discards_fd_preventing_cross_client_leak()
    {
        assert_eq!(
            classify_wayland_source_send(42, 43, true),
            WaylandSourceSendDisposition::DiscardStale
        );
        assert_eq!(
            classify_wayland_source_send(43, 43, true),
            WaylandSourceSendDisposition::WriteActive
        );
        assert_eq!(
            classify_wayland_source_send(43, 0, true),
            WaylandSourceSendDisposition::DiscardStale
        );
        assert_eq!(
            classify_wayland_source_send(43, 43, false),
            WaylandSourceSendDisposition::NoDescriptor
        );
    }

    #[test]
    fn counterexample_wayland_batch_mime_entries_preserve_native_formats_staged_files_and_confidential_hint()
     {
        let mut batch = ClipboardWriteBatch::with_native_formats(
            ClipboardPayload::RichText {
                plain: "hello".to_owned(),
                html: Some("<b>hello</b>".to_owned()),
                rtf: None,
            },
            vec![
                cbx_model::CapturedNativeFormat {
                    os_kind: OsKind::Linux,
                    format_name: "application/x-custom-editor".to_owned(),
                    bytes: b"editor-blob".to_vec(),
                },
                cbx_model::CapturedNativeFormat {
                    os_kind: OsKind::Windows,
                    format_name: "CF_IGNORED_WIN".to_owned(),
                    bytes: b"win-only".to_vec(),
                },
            ],
        );
        batch.staged_file_paths = vec!["/tmp/sample.png".to_owned()];
        batch.sensitivity = cbx_model::ClipboardSensitivity::Confidential;

        let entries = build_wayland_source_batch_mime_entries(&batch);
        assert!(entries.iter().any(|(m, _)| m == "text/html"));
        assert!(entries.iter().any(|(m, _)| m == "text/plain;charset=utf-8"));
        assert!(
            entries
                .iter()
                .any(|(m, _)| m == "application/x-custom-editor")
        );
        assert!(!entries.iter().any(|(m, _)| m == "CF_IGNORED_WIN"));
        assert!(entries.iter().any(|(m, _)| m == "text/uri-list"));
        assert!(
            entries
                .iter()
                .any(|(m, _)| m == LINUX_KDE_PASSWORD_MANAGER_HINT_TARGET)
        );
    }

    #[test]
    fn property_wayland_client_object_ids_stay_strictly_within_client_namespace() {
        for seed in [
            0u32,
            1,
            2,
            3,
            100,
            WL_MAX_CLIENT_OBJECT_ID - 1,
            WL_MAX_CLIENT_OBJECT_ID,
            WL_MAX_CLIENT_OBJECT_ID + 1,
            u32::MAX,
        ] {
            let next = next_wayland_client_object_id(seed);
            assert!((2..=WL_MAX_CLIENT_OBJECT_ID).contains(&next));
        }
    }

    #[test]
    fn counterexample_cancelled_source_send_frame_still_classified_as_send_consuming_fd() {
        let fixed_non_sources = [1u32, 2, 3, 4, 5, 6];
        // Active, recently-cancelled, and unknown client-namespace source IDs with opcode 0
        // (`DC_SOURCE_EVT_SEND`) must all consume their paired `SCM_RIGHTS` descriptor.
        assert!(is_wayland_source_server_send_frame(
            7,
            0,
            true,
            &fixed_non_sources
        ));
        assert!(is_wayland_source_server_send_frame(
            8,
            0,
            false,
            &fixed_non_sources
        ));
        assert!(is_wayland_source_server_send_frame(
            WL_MAX_CLIENT_OBJECT_ID,
            0,
            false,
            &fixed_non_sources
        ));

        // Fixed singleton / setup IDs must not be mistaken for data sources even on opcode 0.
        for fixed_id in fixed_non_sources {
            assert!(!is_wayland_source_server_send_frame(
                fixed_id,
                0,
                false,
                &fixed_non_sources
            ));
        }

        // Null ID and server-allocated offer IDs (>= 0xFF00_0000) are never data sources.
        assert!(!is_wayland_source_server_send_frame(
            0,
            0,
            false,
            &fixed_non_sources
        ));
        assert!(!is_wayland_source_server_send_frame(
            0xFF00_0000,
            0,
            false,
            &fixed_non_sources
        ));

        // Non-zero opcodes (`cancelled=1`, `delete_id=1`, `selection=1`) carry no send FD.
        for opcode in [1u16, 2, 3] {
            assert!(!is_wayland_source_server_send_frame(
                7,
                opcode,
                true,
                &fixed_non_sources
            ));
            assert!(!is_wayland_source_server_send_frame(
                8,
                opcode,
                false,
                &fixed_non_sources
            ));
        }
    }
}
