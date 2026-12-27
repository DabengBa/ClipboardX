//! Pure-Rust native Wayland data-control Unix socket client, selection server, and watcher.
//!
//! Connects directly to `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY` without linking `libwayland-client.so`
//! or spawning `wl-paste`/`wl-copy` subprocesses. Reuses wire codecs from `wayland_wire`.

#[cfg(target_os = "linux")]
pub(crate) use super::wayland_wire::NativeDataControlAvailability;

#[cfg(target_os = "linux")]
#[path = "wayland_data_control/confidential.rs"]
mod confidential;
#[cfg(target_os = "linux")]
pub(crate) use confidential::{finish_confidential_write, write_owned_confidential_text};

#[cfg(target_os = "linux")]
#[path = "wayland_data_control_pipe_io.rs"]
mod pipe_io;
#[cfg(target_os = "linux")]
#[path = "wayland_data_control/state.rs"]
mod state;

#[cfg(target_os = "linux")]
pub(crate) use linux_imp::{
    NativeWaylandWatcher, clear_native_selection, list_native_mimes, probe_native_availability,
    read_native_selection_mimes, start_native_watcher, write_native_selection_batch,
};

#[cfg(target_os = "linux")]
mod linux_imp {
    use std::collections::{HashMap, VecDeque};
    use std::ffi::{c_int, c_ulong, c_void};
    use std::io::{self, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant, SystemTime};
    use zeroize::Zeroizing;

    use cbx_domain::{ClipboardWriteBatch, PlatformError};

    use super::super::unix_ancillary::{
        BoundedOfferRing, close_transferred_raw_fd, unpack_scm_rights_transactional,
    };
    use super::super::wayland_mime::{
        NativeWatchExitReason, build_wayland_source_batch_mime_entries,
    };
    use super::super::wayland_wire::{
        DC_DEVICE_EVT_DATA_OFFER, DC_DEVICE_EVT_FINISHED, DC_DEVICE_EVT_PRIMARY_SELECTION,
        DC_DEVICE_EVT_SELECTION, DC_DEVICE_REQ_DESTROY, DC_DEVICE_REQ_SET_SELECTION,
        DC_MANAGER_REQ_CREATE_DATA_SOURCE, DC_MANAGER_REQ_DESTROY, DC_MANAGER_REQ_GET_DATA_DEVICE,
        DC_OFFER_EVT_OFFER, DC_OFFER_REQ_DESTROY, DC_OFFER_REQ_RECEIVE, DC_SOURCE_EVT_CANCELLED,
        DC_SOURCE_REQ_DESTROY, DC_SOURCE_REQ_OFFER, DataControlProtocolKind,
        NativeDataControlAvailability, SelectedDataControlGlobals, WL_CALLBACK_EVT_DONE,
        WL_DISPLAY_EVT_DELETE_ID, WL_DISPLAY_EVT_ERROR, WL_DISPLAY_ID, WL_DISPLAY_REQ_GET_REGISTRY,
        WL_DISPLAY_REQ_SYNC, WL_REGISTRY_EVT_GLOBAL, WL_REGISTRY_REQ_BIND, WL_SEAT_IFACE,
        WaylandSourceSendDisposition, WlFrame, WlGlobal, WlPayloadBuilder, WlPayloadCursor,
        classify_wayland_source_send, encode_wl_frame, index_mime_entries,
        is_wayland_source_server_send_frame, next_wayland_client_object_id,
        resolve_wayland_socket_path, select_data_control_globals, try_decode_wl_frame,
    };
    pub(in crate::ffi) use super::pipe_io::read_mime_pipe_until_complete;
    pub(super) use super::pipe_io::{
        ASYNC_SOURCE_SEND_TIMEOUT, CONNECT_HANDSHAKE_TIMEOUT, EAGAIN, EINTR, F_GETFL, F_SETFL,
        IoVec, MAX_CONCURRENT_ASYNC_PIPE_WRITERS, MAX_TRACKED_LIVE_SOURCE_IDS, MIME_READ_TIMEOUT,
        MSG_CMSG_CLOEXEC, MSG_DONTWAIT, MsgHdr, O_NONBLOCK, POLLERR, POLLHUP, POLLIN, POLLOUT,
        PollFd, SOURCE_SEND_TIMEOUT, create_nonblocking_pipe, fcntl, poll, poll_fd, recvmsg,
        send_bytes_with_optional_fd,
    };
    use super::state::{BoundedLiveSourceTracker, PersistentNativeReader};

    pub(super) struct WlWireClient {
        pub(super) stream: UnixStream,
        read_buf: Vec<u8>,
        received_fds: VecDeque<OwnedFd>,
        next_id: u32,
        pub(super) selected: SelectedDataControlGlobals,
        registry_id: u32,
        init_sync_id: u32,
        manager_id: u32,
        seat_id: u32,
        pub(super) device_id: u32,
    }

    impl WlWireClient {
        #[cfg(test)]
        pub(super) fn new_for_test(stream: UnixStream) -> Self {
            Self {
                stream,
                read_buf: Vec::with_capacity(4096),
                received_fds: VecDeque::new(),
                next_id: 7,
                selected: SelectedDataControlGlobals {
                    protocol: DataControlProtocolKind::ExtV1,
                    manager_name: 1,
                    manager_version: 1,
                    seat_name: 2,
                    seat_version: 1,
                },
                registry_id: 2,
                init_sync_id: 3,
                manager_id: 4,
                seat_id: 5,
                device_id: 6,
            }
        }
        fn connect_raw() -> Result<UnixStream, NativeDataControlAvailability> {
            let display = std::env::var("WAYLAND_DISPLAY").ok();
            let runtime = std::env::var("XDG_RUNTIME_DIR").ok();
            let Some(sock_path) =
                resolve_wayland_socket_path(display.as_deref(), runtime.as_deref())
            else {
                return Err(NativeDataControlAvailability::NoWaylandSocket);
            };
            let stream = UnixStream::connect(&sock_path)
                .map_err(|_| NativeDataControlAvailability::NoWaylandSocket)?;
            let _ = stream.set_read_timeout(Some(CONNECT_HANDSHAKE_TIMEOUT));
            let _ = stream.set_write_timeout(Some(CONNECT_HANDSHAKE_TIMEOUT));
            Ok(stream)
        }

        pub(super) fn connect_and_bind() -> Result<Self, NativeDataControlAvailability> {
            let stream = Self::connect_raw()?;
            let mut client = Self {
                stream,
                read_buf: Vec::with_capacity(4096),
                received_fds: VecDeque::new(),
                next_id: 2,
                selected: SelectedDataControlGlobals {
                    protocol: DataControlProtocolKind::ExtV1,
                    manager_name: 0,
                    manager_version: 1,
                    seat_name: 0,
                    seat_version: 1,
                },
                registry_id: 0,
                init_sync_id: 0,
                manager_id: 0,
                seat_id: 0,
                device_id: 0,
            };

            let registry_id = client.alloc_id();
            let sync_id = client.alloc_id();
            client.registry_id = registry_id;
            client.init_sync_id = sync_id;
            let mut reg_payload = WlPayloadBuilder::new();
            reg_payload.put_u32(registry_id);
            let mut sync_payload = WlPayloadBuilder::new();
            sync_payload.put_u32(sync_id);
            if client
                .send_request(
                    WL_DISPLAY_ID,
                    WL_DISPLAY_REQ_GET_REGISTRY,
                    &reg_payload.finish(),
                    None,
                )
                .is_err()
                || client
                    .send_request(
                        WL_DISPLAY_ID,
                        WL_DISPLAY_REQ_SYNC,
                        &sync_payload.finish(),
                        None,
                    )
                    .is_err()
            {
                return Err(NativeDataControlAvailability::NoWaylandSocket);
            }

            let mut globals = Vec::new();
            let deadline = Instant::now() + CONNECT_HANDSHAKE_TIMEOUT;
            let mut sync_done = false;
            while Instant::now() < deadline && !sync_done {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let Ok(Some(frame)) = client.read_next_frame(remaining) else {
                    break;
                };
                if frame.object_id == registry_id && frame.opcode == WL_REGISTRY_EVT_GLOBAL {
                    let mut cur = WlPayloadCursor::new(&frame.payload);
                    if let (Ok(name), Ok(interface), Ok(version)) =
                        (cur.take_u32(), cur.take_string(), cur.take_u32())
                    {
                        globals.push(WlGlobal {
                            name,
                            interface,
                            version,
                        });
                    }
                } else if frame.object_id == sync_id && frame.opcode == WL_CALLBACK_EVT_DONE {
                    sync_done = true;
                } else if frame.object_id == WL_DISPLAY_ID && frame.opcode == WL_DISPLAY_EVT_ERROR {
                    return Err(NativeDataControlAvailability::CompositorRestricted);
                }
            }

            let Some(selected) = select_data_control_globals(&globals) else {
                return Err(NativeDataControlAvailability::CompositorRestricted);
            };
            client.selected = selected.clone();

            let manager_id = client.alloc_id();
            let seat_id = client.alloc_id();
            let device_id = client.alloc_id();

            let mut bind_mgr = WlPayloadBuilder::new();
            bind_mgr.put_u32(selected.manager_name);
            let _ = bind_mgr.put_string(selected.protocol.interface_name());
            bind_mgr.put_u32(selected.manager_version);
            bind_mgr.put_u32(manager_id);

            let mut bind_seat = WlPayloadBuilder::new();
            bind_seat.put_u32(selected.seat_name);
            let _ = bind_seat.put_string(WL_SEAT_IFACE);
            bind_seat.put_u32(selected.seat_version);
            bind_seat.put_u32(seat_id);

            let mut get_dev = WlPayloadBuilder::new();
            get_dev.put_u32(device_id);
            get_dev.put_u32(seat_id);

            if client
                .send_request(registry_id, WL_REGISTRY_REQ_BIND, &bind_mgr.finish(), None)
                .is_err()
                || client
                    .send_request(registry_id, WL_REGISTRY_REQ_BIND, &bind_seat.finish(), None)
                    .is_err()
                || client
                    .send_request(
                        manager_id,
                        DC_MANAGER_REQ_GET_DATA_DEVICE,
                        &get_dev.finish(),
                        None,
                    )
                    .is_err()
            {
                return Err(NativeDataControlAvailability::CompositorRestricted);
            }

            client.manager_id = manager_id;
            client.seat_id = seat_id;
            client.device_id = device_id;
            Ok(client)
        }

        fn alloc_id(&mut self) -> u32 {
            let id = self.next_id;
            self.next_id = next_wayland_client_object_id(self.next_id);
            id
        }

        const fn fixed_non_source_ids(&self) -> [u32; 6] {
            [
                WL_DISPLAY_ID,
                self.registry_id,
                self.init_sync_id,
                self.manager_id,
                self.seat_id,
                self.device_id,
            ]
        }

        fn send_request(
            &self,
            object_id: u32,
            opcode: u16,
            payload: &[u8],
            fd: Option<RawFd>,
        ) -> io::Result<()> {
            let frame = encode_wl_frame(object_id, opcode, payload)?;
            send_bytes_with_optional_fd(self.stream.as_raw_fd(), &frame, fd)
        }

        pub(super) fn send_sync(&mut self) -> io::Result<u32> {
            let cb_id = self.alloc_id();
            let mut b = WlPayloadBuilder::new();
            b.put_u32(cb_id);
            self.send_request(WL_DISPLAY_ID, WL_DISPLAY_REQ_SYNC, &b.finish(), None)?;
            Ok(cb_id)
        }

        fn read_more_bytes(&mut self, timeout: Duration) -> io::Result<bool> {
            let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
            let revents = poll_fd(self.stream.as_raw_fd(), POLLIN, ms)?;
            if revents == 0 {
                return Ok(false);
            }
            let mut tmp = [0u8; 16384];
            let mut iov = IoVec {
                iov_base: tmp.as_mut_ptr().cast::<c_void>(),
                iov_len: tmp.len(),
            };
            let mut cmsg_buf = [0usize; 128];
            let mut hdr = MsgHdr {
                msg_name: std::ptr::null_mut(),
                msg_namelen: 0,
                msg_iov: &raw mut iov,
                msg_iovlen: 1,
                msg_control: cmsg_buf.as_mut_ptr().cast::<c_void>(),
                msg_controllen: std::mem::size_of_val(&cmsg_buf),
                msg_flags: 0,
            };
            // SAFETY: `hdr` points to valid stack buffers `tmp` and `cmsg_buf`; `MSG_CMSG_CLOEXEC`
            // guarantees any received file descriptors inherit `FD_CLOEXEC`, and `MSG_DONTWAIT`
            // avoids blocking on spurious poll wakeups.
            let n = unsafe {
                recvmsg(
                    self.stream.as_raw_fd(),
                    &raw mut hdr,
                    MSG_CMSG_CLOEXEC | MSG_DONTWAIT,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(EINTR) || err.raw_os_error() == Some(EAGAIN) {
                    return Ok(false);
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Wayland compositor closed connection",
                ));
            }
            self.read_buf.extend_from_slice(&tmp[..n as usize]);

            let ctrl_len = hdr.msg_controllen.min(std::mem::size_of_val(&cmsg_buf));
            // SAFETY: `hdr.msg_control` points to stack `cmsg_buf` and `ctrl_len <= size_of_val(&cmsg_buf)`.
            let ctrl_bytes =
                unsafe { std::slice::from_raw_parts(hdr.msg_control.cast::<u8>(), ctrl_len) };
            let unpacked_fds = unpack_scm_rights_transactional(
                ctrl_bytes,
                hdr.msg_flags,
                close_transferred_raw_fd,
            )?;
            for raw_fd in unpacked_fds {
                // SAFETY: Kernel transferred ownership of `raw_fd` via `SCM_RIGHTS` and batch verified intact.
                self.received_fds
                    .push_back(unsafe { OwnedFd::from_raw_fd(raw_fd) });
            }
            Ok(true)
        }

        pub(super) fn read_next_frame(&mut self, timeout: Duration) -> io::Result<Option<WlFrame>> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some((frame, consumed)) = try_decode_wl_frame(&self.read_buf)? {
                    self.read_buf.drain(..consumed);
                    return Ok(Some(frame));
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(None);
                }
                if !self.read_more_bytes(remaining)? {
                    return Ok(None);
                }
            }
        }

        fn take_received_fd(&mut self) -> Option<OwnedFd> {
            self.received_fds.pop_front()
        }

        pub(super) fn destroy_offer(&self, offer_id: u32) {
            if offer_id != 0 {
                let _ = self.send_request(offer_id, DC_OFFER_REQ_DESTROY, &[], None);
            }
        }

        pub(super) fn receive_offer_mime(
            &self,
            offer_id: u32,
            mime: &str,
            max_bytes: usize,
        ) -> io::Result<Vec<u8>> {
            let (read_fd, write_fd) = create_nonblocking_pipe()?;

            let mut b = WlPayloadBuilder::new();
            b.put_string(mime)?;
            self.send_request(
                offer_id,
                DC_OFFER_REQ_RECEIVE,
                &b.finish(),
                Some(write_fd.as_raw_fd()),
            )?;
            drop(write_fd);

            let mut file = std::fs::File::from(read_fd);
            let deadline = Instant::now() + MIME_READ_TIMEOUT;
            read_mime_pipe_until_complete(&mut file, deadline, max_bytes, mime)
        }

        fn capture_current_selection_offer(&mut self) -> io::Result<Option<(u32, Vec<String>)>> {
            let sync_id = self.send_sync()?;
            let mut offers: HashMap<u32, Vec<String>> = HashMap::new();
            let mut active_offer: Option<u32> = None;
            let deadline = Instant::now() + CONNECT_HANDSHAKE_TIMEOUT;

            while Instant::now() < deadline {
                let rem = deadline.saturating_duration_since(Instant::now());
                let Some(frame) = self.read_next_frame(rem)? else {
                    break;
                };
                if frame.object_id == self.device_id {
                    let mut cur = WlPayloadCursor::new(&frame.payload);
                    match frame.opcode {
                        DC_DEVICE_EVT_DATA_OFFER => {
                            if let Ok(offer_id) = cur.take_u32() {
                                offers.entry(offer_id).or_default();
                            }
                        }
                        DC_DEVICE_EVT_SELECTION => {
                            if let Ok(offer_id) = cur.take_u32() {
                                if let Some(prev) = active_offer.take()
                                    && prev != offer_id
                                {
                                    self.destroy_offer(prev);
                                    offers.remove(&prev);
                                }
                                active_offer = (offer_id != 0).then_some(offer_id);
                            }
                        }
                        DC_DEVICE_EVT_PRIMARY_SELECTION => {
                            if let Ok(primary_id) = cur.take_u32()
                                && primary_id != 0
                                && active_offer != Some(primary_id)
                            {
                                self.destroy_offer(primary_id);
                                offers.remove(&primary_id);
                            }
                        }
                        DC_DEVICE_EVT_FINISHED => break,
                        _ => {}
                    }
                } else if frame.object_id == sync_id && frame.opcode == WL_CALLBACK_EVT_DONE {
                    break;
                } else if frame.object_id == WL_DISPLAY_ID && frame.opcode == WL_DISPLAY_EVT_ERROR {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "Wayland compositor returned protocol error",
                    ));
                } else if frame.opcode == DC_OFFER_EVT_OFFER
                    && let Some(mimes) = offers.get_mut(&frame.object_id)
                {
                    let mut cur = WlPayloadCursor::new(&frame.payload);
                    if let Ok(mime) = cur.take_string()
                        && !mime.is_empty()
                    {
                        mimes.push(mime);
                    }
                }
            }

            for &id in offers.keys() {
                if Some(id) != active_offer {
                    self.destroy_offer(id);
                }
            }

            Ok(active_offer.map(|id| {
                let mimes = offers.remove(&id).unwrap_or_default();
                (id, mimes)
            }))
        }
    }

    impl Drop for WlWireClient {
        fn drop(&mut self) {
            if self.device_id != 0 {
                let _ = self.send_request(self.device_id, DC_DEVICE_REQ_DESTROY, &[], None);
            }
            if self.manager_id != 0 {
                let _ = self.send_request(self.manager_id, DC_MANAGER_REQ_DESTROY, &[], None);
            }
        }
    }

    fn global_native_reader() -> &'static Mutex<Option<PersistentNativeReader>> {
        static READER: OnceLock<Mutex<Option<PersistentNativeReader>>> = OnceLock::new();
        READER.get_or_init(|| Mutex::new(None))
    }

    fn sync_persistent_reader(
        slot: &mut Option<PersistentNativeReader>,
    ) -> Result<Option<(u32, Vec<String>)>, NativeDataControlAvailability> {
        if let Some(existing) = slot.as_mut() {
            match existing.sync_selection() {
                Ok(active) => return Ok(active),
                Err(_) => {
                    *slot = None;
                }
            }
        }
        let client = WlWireClient::connect_and_bind()?;
        let mut fresh = PersistentNativeReader::new(client);
        match fresh.sync_selection() {
            Ok(active) => {
                *slot = Some(fresh);
                Ok(active)
            }
            Err(_) => Err(NativeDataControlAvailability::CompositorRestricted),
        }
    }

    pub(crate) fn probe_native_availability() -> NativeDataControlAvailability {
        let Ok(mut guard) = global_native_reader().lock() else {
            return NativeDataControlAvailability::NoWaylandSocket;
        };
        if let Some(existing) = guard.as_mut() {
            if existing.sync_selection().is_ok() {
                return NativeDataControlAvailability::Available(existing.protocol());
            }
            *guard = None;
        }
        match WlWireClient::connect_and_bind() {
            Ok(client) => {
                let proto = client.selected.protocol;
                let mut reader = PersistentNativeReader::new(client);
                if reader.sync_selection().is_ok() {
                    *guard = Some(reader);
                }
                NativeDataControlAvailability::Available(proto)
            }
            Err(status) => status,
        }
    }

    pub(crate) fn list_native_mimes() -> Result<Vec<String>, NativeDataControlAvailability> {
        let mut guard = global_native_reader()
            .lock()
            .map_err(|_| NativeDataControlAvailability::NoWaylandSocket)?;
        Ok(sync_persistent_reader(&mut guard)?.map_or_else(Vec::new, |(_, mimes)| mimes))
    }

    /// Synchronizes the persistent Wayland data-control reader connection (connecting once and
    /// reusing the warm socket across copies, reconnecting automatically on socket failure) and
    /// invokes `read_fn` with the advertised MIME list and a live pipe reader closure.
    pub(crate) fn read_native_selection_mimes<T, F>(
        read_fn: F,
    ) -> Result<T, NativeDataControlAvailability>
    where
        F: FnOnce(&[String], &mut dyn FnMut(&str, usize) -> Option<Vec<u8>>) -> T,
    {
        let mut guard = global_native_reader()
            .lock()
            .map_err(|_| NativeDataControlAvailability::NoWaylandSocket)?;
        let captured = sync_persistent_reader(&mut guard)?;
        match (captured, guard.as_ref()) {
            (Some((offer_id, mimes)), Some(reader)) => {
                let mut pipe_error = false;
                let mut mime_reader = |mime: &str, max_bytes: usize| -> Option<Vec<u8>> {
                    match reader.client.receive_offer_mime(offer_id, mime, max_bytes) {
                        Ok(bytes) if !bytes.is_empty() => Some(bytes),
                        Ok(_) => None,
                        Err(_) => {
                            pipe_error = true;
                            None
                        }
                    }
                };
                let result = read_fn(&mimes, &mut mime_reader);
                if pipe_error {
                    *guard = None;
                }
                Ok(result)
            }
            _ => {
                let mut empty_reader = |_mime: &str, _max_bytes: usize| -> Option<Vec<u8>> { None };
                Ok(read_fn(&[], &mut empty_reader))
            }
        }
    }

    pub(super) enum SourceCommand {
        Set {
            entries: Vec<(String, Zeroizing<Vec<u8>>)>,
            reply: mpsc::Sender<Result<(), PlatformError>>,
        },
        Clear {
            reply: mpsc::Sender<Result<(), PlatformError>>,
        },
    }

    static ASYNC_PIPE_WRITERS: AtomicUsize = AtomicUsize::new(0);

    struct AsyncPipeWriterGuard;

    impl Drop for AsyncPipeWriterGuard {
        fn drop(&mut self) {
            ASYNC_PIPE_WRITERS.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn try_acquire_async_pipe_writer() -> Option<AsyncPipeWriterGuard> {
        let mut current = ASYNC_PIPE_WRITERS.load(Ordering::Acquire);
        loop {
            if current >= MAX_CONCURRENT_ASYNC_PIPE_WRITERS {
                return None;
            }
            match ASYNC_PIPE_WRITERS.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(AsyncPipeWriterGuard),
                Err(actual) => current = actual,
            }
        }
    }

    fn drain_pipe_with_timeout(mut file: std::fs::File, remaining: &[u8], timeout: Duration) {
        let mut written = 0usize;
        let deadline = Instant::now() + timeout;
        while written < remaining.len() && Instant::now() < deadline {
            let rem_ms = i32::try_from(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis(),
            )
            .unwrap_or(50);
            let Ok(revents) = poll_fd(file.as_raw_fd(), POLLOUT, rem_ms.max(1)) else {
                break;
            };
            if revents == 0 || (revents & (POLLERR | POLLHUP)) != 0 {
                break;
            }
            match file.write(&remaining[written..]) {
                Ok(0) => break,
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(_) => break,
            }
        }
    }

    fn serve_source_send_fd(fd: OwnedFd, data: Arc<Zeroizing<Vec<u8>>>, confidential: bool) {
        let raw = fd.as_raw_fd();
        // SAFETY: Preserves existing descriptor flags and sets `O_NONBLOCK` so stalled readers time out cleanly.
        unsafe {
            let flags = fcntl(raw, F_GETFL);
            let next_flags = if flags < 0 {
                O_NONBLOCK
            } else {
                flags | O_NONBLOCK
            };
            let _ = fcntl(raw, F_SETFL, next_flags);
        }
        let mut file = std::fs::File::from(fd);
        let mut written = 0usize;
        while written < data.len() {
            match file.write(&data[written..]) {
                Ok(0) => return,
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return,
            }
        }
        if written >= data.len() || confidential {
            return;
        }

        if let Some(guard) = try_acquire_async_pipe_writer() {
            let file_slot = Arc::new(Mutex::new(Some(file)));
            let worker_slot = Arc::clone(&file_slot);
            let data_for_worker = Arc::clone(&data);
            let spawned = thread::Builder::new()
                .name("cbx-wl-pipe-wr".to_owned())
                .spawn(move || {
                    let _guard = guard;
                    let taken = worker_slot.lock().ok().and_then(|mut slot| slot.take());
                    if let Some(worker_file) = taken {
                        drain_pipe_with_timeout(
                            worker_file,
                            &data_for_worker[written..],
                            ASYNC_SOURCE_SEND_TIMEOUT,
                        );
                    }
                });
            if spawned.is_ok() {
                return;
            }
            if let Ok(mut slot) = file_slot.lock()
                && let Some(fallback_file) = slot.take()
            {
                drain_pipe_with_timeout(fallback_file, &data[written..], SOURCE_SEND_TIMEOUT);
            }
            return;
        }

        drain_pipe_with_timeout(file, &data[written..], SOURCE_SEND_TIMEOUT);
    }

    fn run_native_source_server(cmd_rx: mpsc::Receiver<SourceCommand>, wake_read: OwnedFd) {
        run_native_source_server_with(cmd_rx, wake_read, || WlWireClient::connect_and_bind().ok());
    }

    /// Reads and dispatches compositor frames for the active native Wayland data source.
    fn handle_native_source_client_readable(
        client: &mut WlWireClient,
        active_source_id: &mut u32,
        active_mimes: &mut HashMap<String, Arc<Zeroizing<Vec<u8>>>>,
        live_source_ids: &mut BoundedLiveSourceTracker,
        confidential: bool,
    ) -> bool {
        let mut disconnected = false;
        match client.read_more_bytes(Duration::from_millis(0)) {
            Ok(_) => loop {
                let frame = match try_decode_wl_frame(&client.read_buf) {
                    Ok(Some((frame, consumed))) => {
                        client.read_buf.drain(..consumed);
                        frame
                    }
                    Ok(None) => break,
                    Err(_) => {
                        disconnected = true;
                        break;
                    }
                };
                let fixed_ids = client.fixed_non_source_ids();
                let known_source = frame.object_id == *active_source_id
                    || live_source_ids.contains(frame.object_id);
                if is_wayland_source_server_send_frame(
                    frame.object_id,
                    frame.opcode,
                    known_source,
                    &fixed_ids,
                ) {
                    // Always pop the SCM_RIGHTS fd for EVERY `send` event, even
                    // for cancelled or recently destroyed sources, so `received_fds`
                    // stays in strict 1:1 sync with wire frames and never leaks a
                    // newer clipboard secret into an older peer's pipe.
                    let fd_opt = client.take_received_fd();
                    match classify_wayland_source_send(
                        frame.object_id,
                        *active_source_id,
                        fd_opt.is_some(),
                    ) {
                        WaylandSourceSendDisposition::WriteActive => {
                            let mut cur = WlPayloadCursor::new(&frame.payload);
                            let mime = cur.take_string().unwrap_or_default();
                            if let (Some(fd), Some(bytes)) = (fd_opt, active_mimes.get(&mime)) {
                                serve_source_send_fd(fd, Arc::clone(bytes), confidential);
                            }
                        }
                        WaylandSourceSendDisposition::DiscardStale
                        | WaylandSourceSendDisposition::NoDescriptor => {
                            drop(fd_opt);
                        }
                    }
                } else if *active_source_id != 0
                    && frame.object_id == *active_source_id
                    && frame.opcode == DC_SOURCE_EVT_CANCELLED
                {
                    let _ =
                        client.send_request(*active_source_id, DC_SOURCE_REQ_DESTROY, &[], None);
                    *active_source_id = 0;
                    active_mimes.clear();
                } else if frame.object_id == WL_DISPLAY_ID
                    && frame.opcode == WL_DISPLAY_EVT_DELETE_ID
                {
                    let mut cur = WlPayloadCursor::new(&frame.payload);
                    if let Ok(deleted_id) = cur.take_u32() {
                        live_source_ids.remove(deleted_id);
                    }
                } else if frame.object_id == client.device_id {
                    let mut cur = WlPayloadCursor::new(&frame.payload);
                    if matches!(
                        frame.opcode,
                        DC_DEVICE_EVT_SELECTION | DC_DEVICE_EVT_PRIMARY_SELECTION
                    ) && let Ok(offer_id) = cur.take_u32()
                        && offer_id != 0
                    {
                        client.destroy_offer(offer_id);
                    } else if frame.opcode == DC_DEVICE_EVT_FINISHED {
                        disconnected = true;
                        break;
                    }
                } else if frame.object_id == WL_DISPLAY_ID && frame.opcode == WL_DISPLAY_EVT_ERROR {
                    disconnected = true;
                    break;
                }
            },
            Err(_) => {
                disconnected = true;
            }
        }
        disconnected
    }

    pub(super) fn run_native_source_server_with<F>(
        cmd_rx: mpsc::Receiver<SourceCommand>,
        wake_read: OwnedFd,
        connect_client: F,
    ) where
        F: FnMut() -> Option<WlWireClient>,
    {
        run_source_server(cmd_rx, wake_read, connect_client, None);
    }

    pub(super) fn run_source_server(
        cmd_rx: mpsc::Receiver<SourceCommand>,
        wake_read: OwnedFd,
        mut connect_client: impl FnMut() -> Option<WlWireClient>,
        lifetime: Option<Duration>,
    ) {
        let mut client_opt: Option<WlWireClient> = None;
        let mut active_source_id: u32 = 0;
        let mut active_mimes: HashMap<String, Arc<Zeroizing<Vec<u8>>>> = HashMap::new();
        let mut live_source_ids =
            BoundedLiveSourceTracker::with_capacity(MAX_TRACKED_LIVE_SOURCE_IDS);
        let mut wake_drain = [0u8; 64];
        let mut deadline: Option<(Instant, SystemTime)> = None;

        loop {
            let timeout = if let Some((local, wall)) = deadline {
                let remaining = local
                    .saturating_duration_since(Instant::now())
                    .min(wall.duration_since(SystemTime::now()).unwrap_or_default());
                if remaining.is_zero() {
                    return;
                }
                c_int::try_from(remaining.as_millis())
                    .unwrap_or(c_int::MAX)
                    .max(1)
            } else {
                -1
            };
            let mut pfds = [
                PollFd {
                    fd: wake_read.as_raw_fd(),
                    events: POLLIN,
                    revents: 0,
                },
                PollFd {
                    fd: client_opt.as_ref().map_or(-1, |c| c.stream.as_raw_fd()),
                    events: POLLIN,
                    revents: 0,
                },
            ];
            let nfds: c_ulong = if client_opt.is_some() { 2 } else { 1 };
            // SAFETY: `pfds` holds `nfds` valid `pollfd` entries; sleeps at 0% CPU until either a
            // write command arrives or the compositor requests a MIME payload.
            let rc = unsafe { poll(pfds.as_mut_ptr(), nfds, timeout) };
            if rc < 0 {
                if io::Error::last_os_error().raw_os_error() == Some(EINTR) {
                    continue;
                }
                break;
            }

            if (pfds[0].revents & (POLLIN | POLLHUP)) != 0 {
                // SAFETY: Drains all pending bytes from the non-blocking wakeup pipe.
                while unsafe { libc_read_nonblock(wake_read.as_raw_fd(), &mut wake_drain) } > 0 {}
                loop {
                    let cmd = match cmd_rx.try_recv() {
                        Ok(cmd) => cmd,
                        Err(mpsc::TryRecvError::Empty) => {
                            if (pfds[0].revents & POLLHUP) != 0 {
                                return;
                            }
                            break;
                        }
                        Err(mpsc::TryRecvError::Disconnected) => return,
                    };
                    if client_opt.is_none() {
                        client_opt = connect_client();
                    }
                    let Some(client) = client_opt.as_mut() else {
                        let err = Err(PlatformError::unsupported(
                            "native Wayland data-control unavailable".to_owned(),
                        ));
                        match cmd {
                            SourceCommand::Set { reply, .. } | SourceCommand::Clear { reply } => {
                                let _ = reply.send(err);
                            }
                        }
                        continue;
                    };

                    if active_source_id != 0 {
                        let _ =
                            client.send_request(active_source_id, DC_SOURCE_REQ_DESTROY, &[], None);
                        live_source_ids.insert(active_source_id);
                        active_source_id = 0;
                        active_mimes.clear();
                    }

                    match cmd {
                        SourceCommand::Clear { reply } => {
                            let mut b = WlPayloadBuilder::new();
                            b.put_u32(0);
                            let res = client.send_request(
                                client.device_id,
                                DC_DEVICE_REQ_SET_SELECTION,
                                &b.finish(),
                                None,
                            );
                            if res.is_err() {
                                client_opt = None;
                                live_source_ids.clear();
                            }
                            let _ = reply.send(res.map_err(|e| {
                                PlatformError::clipboard(format!(
                                    "native Wayland clear failed: {e}"
                                ))
                            }));
                        }
                        SourceCommand::Set { entries, reply } => {
                            let (order, raw_map) = index_mime_entries(entries);
                            let map: HashMap<String, Arc<Zeroizing<Vec<u8>>>> =
                                raw_map.into_iter().map(|(k, v)| (k, Arc::new(v))).collect();
                            let src_id = client.alloc_id();
                            let mut create_b = WlPayloadBuilder::new();
                            create_b.put_u32(src_id);
                            let mut setup_res = client.send_request(
                                client.manager_id,
                                DC_MANAGER_REQ_CREATE_DATA_SOURCE,
                                &create_b.finish(),
                                None,
                            );
                            for mime in &order {
                                if setup_res.is_err() {
                                    break;
                                }
                                let mut offer_b = WlPayloadBuilder::new();
                                setup_res = offer_b.put_string(mime).and_then(|()| {
                                    client.send_request(
                                        src_id,
                                        DC_SOURCE_REQ_OFFER,
                                        &offer_b.finish(),
                                        None,
                                    )
                                });
                            }
                            if setup_res.is_ok() {
                                let mut set_b = WlPayloadBuilder::new();
                                set_b.put_u32(src_id);
                                setup_res = client.send_request(
                                    client.device_id,
                                    DC_DEVICE_REQ_SET_SELECTION,
                                    &set_b.finish(),
                                    None,
                                );
                            }
                            match setup_res {
                                Ok(()) => {
                                    live_source_ids.insert(src_id);
                                    active_source_id = src_id;
                                    active_mimes = map;
                                    deadline = lifetime
                                        .map(|ttl| (Instant::now() + ttl, SystemTime::now() + ttl));
                                    if reply.send(Ok(())).is_err() && lifetime.is_some() {
                                        return;
                                    }
                                }
                                Err(err) => {
                                    client_opt = None;
                                    live_source_ids.clear();
                                    let _ = reply.send(Err(PlatformError::clipboard(format!(
                                        "native Wayland selection write failed: {err}"
                                    ))));
                                }
                            }
                        }
                    }
                }
            }

            if nfds == 2 && (pfds[1].revents & (POLLIN | POLLHUP | POLLERR)) != 0 {
                let mut disconnected = (pfds[1].revents & POLLIN) == 0;
                if !disconnected && let Some(client) = client_opt.as_mut() {
                    disconnected = handle_native_source_client_readable(
                        client,
                        &mut active_source_id,
                        &mut active_mimes,
                        &mut live_source_ids,
                        lifetime.is_some(),
                    );
                }
                if disconnected {
                    client_opt = None;
                    active_source_id = 0;
                    active_mimes.clear();
                    live_source_ids.clear();
                }
                if lifetime.is_some() && active_source_id == 0 {
                    return;
                }
            }
        }
    }

    unsafe fn libc_read_nonblock(fd: RawFd, buf: &mut [u8]) -> isize {
        unsafe extern "C" {
            fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
        }
        // SAFETY: Caller passes a valid open non-blocking fd and writable slice.
        unsafe { read(fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) }
    }

    pub(super) fn libc_write_wake(fd: RawFd) {
        unsafe extern "C" {
            fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        }
        let byte: u8 = 1;
        // SAFETY: Writes 1 wake byte to the pre-opened non-blocking pipe.
        unsafe {
            let _ = write(fd, (&raw const byte).cast::<c_void>(), 1);
        }
    }

    struct SourceServerHandle {
        tx: Mutex<mpsc::Sender<SourceCommand>>,
        wake_write: OwnedFd,
    }

    fn global_source_server() -> Option<&'static SourceServerHandle> {
        static SERVER: OnceLock<Option<SourceServerHandle>> = OnceLock::new();
        SERVER
            .get_or_init(|| {
                let (wake_read, wake_write) = create_nonblocking_pipe().ok()?;
                let (tx, rx) = mpsc::channel();
                thread::Builder::new()
                    .name("cbx-wl-source-srv".to_owned())
                    .spawn(move || run_native_source_server(rx, wake_read))
                    .ok()?;
                Some(SourceServerHandle {
                    tx: Mutex::new(tx),
                    wake_write,
                })
            })
            .as_ref()
    }

    pub(crate) fn write_native_selection_batch(
        batch: &ClipboardWriteBatch,
    ) -> Result<(), PlatformError> {
        let Some(srv) = global_source_server() else {
            return Err(PlatformError::unsupported(
                "Wayland native selection server unavailable".to_owned(),
            ));
        };
        let entries = build_wayland_source_batch_mime_entries(batch)
            .into_iter()
            .map(|(mime, data)| (mime, Zeroizing::new(data)))
            .collect();
        let (reply_tx, reply_rx) = mpsc::channel();
        srv.tx
            .lock()
            .map_err(|_| {
                PlatformError::clipboard("Wayland source server mutex poisoned".to_owned())
            })?
            .send(SourceCommand::Set {
                entries,
                reply: reply_tx,
            })
            .map_err(|_| {
                PlatformError::clipboard("Wayland source server channel closed".to_owned())
            })?;
        libc_write_wake(srv.wake_write.as_raw_fd());
        reply_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| PlatformError::clipboard("Wayland selection write timed out".to_owned()))?
    }

    pub(crate) fn clear_native_selection() -> Result<(), PlatformError> {
        let Some(srv) = global_source_server() else {
            return Err(PlatformError::unsupported(
                "Wayland native selection server unavailable".to_owned(),
            ));
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        srv.tx
            .lock()
            .map_err(|_| {
                PlatformError::clipboard("Wayland source server mutex poisoned".to_owned())
            })?
            .send(SourceCommand::Clear { reply: reply_tx })
            .map_err(|_| {
                PlatformError::clipboard("Wayland source server channel closed".to_owned())
            })?;
        libc_write_wake(srv.wake_write.as_raw_fd());
        reply_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| PlatformError::clipboard("Wayland selection clear timed out".to_owned()))?
    }

    /// Running zero-subprocess Wayland data-control watcher handle.
    pub(crate) struct NativeWaylandWatcher {
        stop: Arc<AtomicBool>,
        wake_write: OwnedFd,
        handle: Option<JoinHandle<()>>,
    }

    impl NativeWaylandWatcher {
        pub(crate) fn stop(&mut self) {
            self.stop.store(true, Ordering::Release);
            libc_write_wake(self.wake_write.as_raw_fd());
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    impl Drop for NativeWaylandWatcher {
        fn drop(&mut self) {
            self.stop();
        }
    }

    /// Starts a zero-subprocess native Wayland data-control event watcher that blocks on `poll(2)`
    /// at 0% idle CPU, invokes `on_selection(mimes)` on compositor selection changes, and reports
    /// its terminal [`NativeWatchExitReason`] via `on_exit` so a supervisor can reconnect or
    /// failover cleanly instead of silently losing clipboard updates.
    pub(crate) fn start_native_watcher<F, D>(
        mut on_selection: F,
        on_exit: D,
    ) -> Result<NativeWaylandWatcher, NativeDataControlAvailability>
    where
        F: FnMut(Vec<String>) + Send + 'static,
        D: FnOnce(NativeWatchExitReason) + Send + 'static,
    {
        let mut client = WlWireClient::connect_and_bind()?;
        let (wake_read, wake_write) = create_nonblocking_pipe()
            .map_err(|_| NativeDataControlAvailability::NoWaylandSocket)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);

        // Drain initial startup offer so the first change notification represents a real copy.
        if let Ok(Some((init_offer, _))) = client.capture_current_selection_offer() {
            client.destroy_offer(init_offer);
        }

        let handle = thread::Builder::new()
            .name("cbx-wl-native-watcher".to_owned())
            .spawn(move || {
                let mut offers: BoundedOfferRing<Vec<String>> = BoundedOfferRing::with_capacity(64);
                let exit_reason = 'watch: loop {
                    if stop_worker.load(Ordering::Acquire) {
                        break NativeWatchExitReason::Stopped;
                    }
                    let mut pfds = [
                        PollFd {
                            fd: wake_read.as_raw_fd(),
                            events: POLLIN,
                            revents: 0,
                        },
                        PollFd {
                            fd: client.stream.as_raw_fd(),
                            events: POLLIN,
                            revents: 0,
                        },
                    ];
                    // SAFETY: Blocks cleanly on both shutdown pipe and Wayland compositor socket.
                    let rc = unsafe { poll(pfds.as_mut_ptr(), 2, -1) };
                    if rc < 0 {
                        if io::Error::last_os_error().raw_os_error() == Some(EINTR) {
                            continue;
                        }
                        break NativeWatchExitReason::SocketError;
                    }
                    if stop_worker.load(Ordering::Acquire) || (pfds[0].revents & POLLIN) != 0 {
                        break NativeWatchExitReason::Stopped;
                    }
                    if (pfds[1].revents & POLLIN) == 0 {
                        if (pfds[1].revents & (POLLHUP | POLLERR)) != 0 {
                            break NativeWatchExitReason::SocketError;
                        }
                        continue;
                    }
                    if client.read_more_bytes(Duration::from_millis(0)).is_err() {
                        break NativeWatchExitReason::SocketError;
                    }
                    loop {
                        let frame = match try_decode_wl_frame(&client.read_buf) {
                            Ok(Some((frame, consumed))) => {
                                client.read_buf.drain(..consumed);
                                frame
                            }
                            Ok(None) => break,
                            Err(_) => break 'watch NativeWatchExitReason::ProtocolError,
                        };
                        if frame.object_id == client.device_id {
                            let mut cur = WlPayloadCursor::new(&frame.payload);
                            match frame.opcode {
                                DC_DEVICE_EVT_DATA_OFFER => {
                                    if let Ok(offer_id) = cur.take_u32()
                                        && let Some(oldest_id) =
                                            offers.insert_or_keep(offer_id, Vec::new())
                                    {
                                        client.destroy_offer(oldest_id);
                                    }
                                }
                                DC_DEVICE_EVT_SELECTION => {
                                    if let Ok(offer_id) = cur.take_u32() {
                                        if offer_id == 0 {
                                            for stale_id in offers.drain_ids() {
                                                client.destroy_offer(stale_id);
                                            }
                                            on_selection(Vec::new());
                                        } else {
                                            let mimes =
                                                offers.remove(&offer_id).unwrap_or_default();
                                            for stale_id in offers.drain_ids() {
                                                client.destroy_offer(stale_id);
                                            }
                                            client.destroy_offer(offer_id);
                                            on_selection(mimes);
                                        }
                                    }
                                }
                                DC_DEVICE_EVT_PRIMARY_SELECTION => {
                                    if let Ok(primary_id) = cur.take_u32()
                                        && primary_id != 0
                                    {
                                        offers.remove(&primary_id);
                                        client.destroy_offer(primary_id);
                                    }
                                }
                                DC_DEVICE_EVT_FINISHED => {
                                    break 'watch NativeWatchExitReason::Finished;
                                }
                                _ => {}
                            }
                        } else if frame.object_id == WL_DISPLAY_ID
                            && frame.opcode == WL_DISPLAY_EVT_ERROR
                        {
                            break 'watch NativeWatchExitReason::ProtocolError;
                        } else if frame.opcode == DC_OFFER_EVT_OFFER
                            && let Some(mimes) = offers.get_mut(&frame.object_id)
                        {
                            let mut cur = WlPayloadCursor::new(&frame.payload);
                            if let Ok(mime) = cur.take_string()
                                && !mime.is_empty()
                            {
                                mimes.push(mime);
                            }
                        }
                    }
                };
                on_exit(exit_reason);
            })
            .map_err(|_| NativeDataControlAvailability::NoWaylandSocket)?;

        Ok(NativeWaylandWatcher {
            stop,
            wake_write,
            handle: Some(handle),
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
