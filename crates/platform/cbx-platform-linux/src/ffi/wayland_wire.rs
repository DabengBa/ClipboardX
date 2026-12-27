//! Pure-safe Wayland data-control wire protocol constants, frame codecs, and global negotiation.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;

#[cfg(test)]
use cbx_domain::{ClipboardPayload, ClipboardWriteBatch, OsKind};
#[cfg(test)]
use cbx_platform_shared::{
    LINUX_KDE_PASSWORD_MANAGER_HINT_TARGET, LINUX_KDE_PASSWORD_MANAGER_HINT_VALUE,
};

#[cfg(test)]
use super::wayland_mime::{
    build_wayland_source_batch_mime_entries, build_wayland_source_mime_entries,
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

    let max_manager_version = match protocol {
        DataControlProtocolKind::ExtV1 => 1,
        DataControlProtocolKind::WlrV1 => 2,
    };

    Some(SelectedDataControlGlobals {
        protocol,
        manager_name: manager.name,
        manager_version: manager.version.clamp(1, max_manager_version),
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
        if raw[content_len] != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Wayland string missing NUL terminator",
            ));
        }
        if raw[content_len + 1..].iter().any(|&b| b != 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Wayland string non-zero padding",
            ));
        }
        Ok(String::from_utf8_lossy(&raw[..content_len]).into_owned())
    }
}

/// Converts a list of `(mime, bytes)` pairs into an O(1) lookup map while preserving offer order.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn index_mime_entries<T>(
    entries: Vec<(String, T)>,
) -> (Vec<String>, HashMap<String, T>) {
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

        // Future compositors advertising `ext_data_control_manager_v1` > v1 must still clamp to
        // v1 (the protocol revision implemented by this client), while `zwlr` clamps to v2.
        let future_ext = vec![
            both[0].clone(),
            WlGlobal {
                name: 31,
                interface: EXT_DATA_CONTROL_MANAGER_IFACE.to_owned(),
                version: 3,
            },
        ];
        assert_eq!(
            select_data_control_globals(&future_ext).map(|g| g.manager_version),
            Some(1)
        );
        let future_wlr = vec![
            both[0].clone(),
            WlGlobal {
                name: 21,
                interface: WLR_DATA_CONTROL_MANAGER_IFACE.to_owned(),
                version: 4,
            },
        ];
        assert_eq!(
            select_data_control_globals(&future_wlr).map(|g| g.manager_version),
            Some(2)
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
                cbx_domain::CapturedNativeFormat {
                    os_kind: OsKind::Linux,
                    format_name: "application/x-custom-editor".to_owned(),
                    bytes: b"editor-blob".to_vec(),
                },
                cbx_domain::CapturedNativeFormat {
                    os_kind: OsKind::Windows,
                    format_name: "CF_IGNORED_WIN".to_owned(),
                    bytes: b"win-only".to_vec(),
                },
            ],
        );
        batch.staged_file_paths = vec!["/tmp/sample.png".to_owned()];
        batch.sensitivity = cbx_domain::ClipboardSensitivity::Confidential;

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

    #[test]
    fn property_wayland_source_server_send_frame_never_matches_fixed_or_server_ids() {
        let fixed = [1u32, 2, 3, 4, 5, 6];
        for id in [
            0u32,
            1,
            2,
            6,
            7,
            8,
            999,
            WL_MAX_CLIENT_OBJECT_ID,
            0xFF00_0000,
            u32::MAX,
        ] {
            for opcode in [0u16, 1, 2, u16::MAX] {
                let classified = is_wayland_source_server_send_frame(id, opcode, false, &fixed);
                let expected = opcode == DC_SOURCE_EVT_SEND
                    && (2..=WL_MAX_CLIENT_OBJECT_ID).contains(&id)
                    && !fixed.contains(&id);
                assert_eq!(
                    classified, expected,
                    "mismatch for id={id:#x} opcode={opcode}"
                );
            }
        }
    }
}
