use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::super::wayland_wire::{
    DC_DEVICE_REQ_SET_SELECTION, DC_SOURCE_EVT_CANCELLED, DC_SOURCE_EVT_SEND,
    WL_DISPLAY_EVT_DELETE_ID, WL_DISPLAY_ID, WlPayloadBuilder, WlPayloadCursor, encode_wl_frame,
    try_decode_wl_frame,
};
use super::linux_imp::{
    CONNECT_HANDSHAKE_TIMEOUT, POLLERR, POLLHUP, POLLIN, SourceCommand, WlWireClient,
    create_nonblocking_pipe, libc_write_wake, poll_fd, run_native_source_server_with,
    send_bytes_with_optional_fd,
};

fn spawn_mock_source_server() -> io::Result<(
    UnixStream,
    mpsc::Sender<SourceCommand>,
    OwnedFd,
    JoinHandle<()>,
)> {
    let (client_sock, server_sock) = UnixStream::pair()?;
    client_sock.set_read_timeout(Some(CONNECT_HANDSHAKE_TIMEOUT))?;
    client_sock.set_write_timeout(Some(CONNECT_HANDSHAKE_TIMEOUT))?;
    server_sock.set_read_timeout(Some(Duration::from_secs(2)))?;
    server_sock.set_write_timeout(Some(Duration::from_secs(2)))?;

    let (wake_read, wake_write) = create_nonblocking_pipe()?;
    let (tx, rx) = mpsc::channel();

    let mut initial_client = Some(WlWireClient::new_for_test(client_sock));

    let handle = thread::Builder::new()
        .name("cbx-wl-mock-srv".to_owned())
        .spawn(move || {
            run_native_source_server_with(rx, wake_read, move || initial_client.take());
        })?;

    Ok((server_sock, tx, wake_write, handle))
}

fn send_server_frame(
    server_sock: &UnixStream,
    object_id: u32,
    opcode: u16,
    payload: &[u8],
    fd: Option<RawFd>,
) -> io::Result<()> {
    let frame = encode_wl_frame(object_id, opcode, payload)?;
    send_bytes_with_optional_fd(server_sock.as_raw_fd(), &frame, fd)
}

fn read_until_set_selection(
    server_sock: &mut UnixStream,
    read_buf: &mut Vec<u8>,
) -> io::Result<u32> {
    let mut chunk = [0u8; 4096];
    loop {
        while let Some((frame, consumed)) = try_decode_wl_frame(read_buf)? {
            read_buf.drain(..consumed);
            if frame.object_id == 6 && frame.opcode == DC_DEVICE_REQ_SET_SELECTION {
                let mut cur = WlPayloadCursor::new(&frame.payload);
                return cur.take_u32();
            }
        }
        let n = server_sock.read(&mut chunk)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "mock source server closed socket",
            ));
        }
        read_buf.extend_from_slice(&chunk[..n]);
    }
}

fn read_pipe_until_eof_with_timeout(read_fd: OwnedFd, timeout: Duration) -> io::Result<Vec<u8>> {
    let mut file = std::fs::File::from(read_fd);
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for pipe EOF",
            ));
        }
        let rem_ms = i32::try_from(remaining.as_millis()).unwrap_or(100).max(1);
        let revents = poll_fd(file.as_raw_fd(), POLLIN | POLLHUP | POLLERR, rem_ms)?;
        if revents == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "poll timed out waiting for pipe EOF",
            ));
        }
        match file.read(&mut chunk) {
            Ok(0) => return Ok(out),
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e),
        }
    }
}

#[test]
fn counterexample_cancelled_source_late_send_drains_fd_and_never_freezes_next_paste()
-> io::Result<()> {
    let (mut server_sock, cmd_tx, wake_write, handle) = spawn_mock_source_server()?;
    let mut server_buf = Vec::new();

    let (reply1_tx, reply1_rx) = mpsc::channel();
    assert!(
        cmd_tx
            .send(SourceCommand::Set {
                entries: vec![("text/plain;charset=utf-8".to_owned(), b"first".to_vec())],
                reply: reply1_tx,
            })
            .is_ok()
    );
    libc_write_wake(wake_write.as_raw_fd());
    assert!(reply1_rx.recv_timeout(Duration::from_secs(2)).is_ok());
    let src1_id = read_until_set_selection(&mut server_sock, &mut server_buf)?;

    // Compositor cancels `src1_id`, sends a late in-flight `send` for `src1_id` before
    // processing `destroy`, and then issues `wl_display.delete_id(src1_id)`.
    send_server_frame(&server_sock, src1_id, DC_SOURCE_EVT_CANCELLED, &[], None)?;
    let (stale_read_fd, stale_write_fd) = create_nonblocking_pipe()?;
    let mut send1_payload = WlPayloadBuilder::new();
    send1_payload.put_string("text/plain;charset=utf-8")?;
    send_server_frame(
        &server_sock,
        src1_id,
        DC_SOURCE_EVT_SEND,
        &send1_payload.finish(),
        Some(stale_write_fd.as_raw_fd()),
    )?;
    drop(stale_write_fd);

    let mut del_payload = WlPayloadBuilder::new();
    del_payload.put_u32(src1_id);
    send_server_frame(
        &server_sock,
        WL_DISPLAY_ID,
        WL_DISPLAY_EVT_DELETE_ID,
        &del_payload.finish(),
        None,
    )?;

    // The stale pipe MUST be popped and closed immediately so reader reaches EOF without
    // stalling or poisoning the FIFO for the next selection.
    let stale_bytes = read_pipe_until_eof_with_timeout(stale_read_fd, Duration::from_millis(500))?;
    assert!(stale_bytes.is_empty());

    let (reply2_tx, reply2_rx) = mpsc::channel();
    assert!(
        cmd_tx
            .send(SourceCommand::Set {
                entries: vec![(
                    "text/plain;charset=utf-8".to_owned(),
                    b"hello-wayland".to_vec(),
                )],
                reply: reply2_tx,
            })
            .is_ok()
    );
    libc_write_wake(wake_write.as_raw_fd());
    assert!(reply2_rx.recv_timeout(Duration::from_secs(2)).is_ok());
    let src2_id = read_until_set_selection(&mut server_sock, &mut server_buf)?;

    let (live_read_fd, live_write_fd) = create_nonblocking_pipe()?;
    let mut send2_payload = WlPayloadBuilder::new();
    send2_payload.put_string("text/plain;charset=utf-8")?;
    send_server_frame(
        &server_sock,
        src2_id,
        DC_SOURCE_EVT_SEND,
        &send2_payload.finish(),
        Some(live_write_fd.as_raw_fd()),
    )?;
    drop(live_write_fd);

    let live_bytes = read_pipe_until_eof_with_timeout(live_read_fd, Duration::from_millis(500))?;
    assert_eq!(live_bytes, b"hello-wayland");

    drop(cmd_tx);
    libc_write_wake(wake_write.as_raw_fd());
    assert!(handle.join().is_ok());
    Ok(())
}

#[test]
fn counterexample_large_concurrent_multi_mime_sends_do_not_head_of_line_block() -> io::Result<()> {
    let (mut server_sock, cmd_tx, wake_write, handle) = spawn_mock_source_server()?;
    let mut server_buf = Vec::new();
    let payload = vec![b'X'; 256 * 1024];

    let (reply_tx, reply_rx) = mpsc::channel();
    assert!(
        cmd_tx
            .send(SourceCommand::Set {
                entries: vec![
                    ("text/plain;charset=utf-8".to_owned(), payload.clone()),
                    ("text/plain".to_owned(), payload.clone()),
                ],
                reply: reply_tx,
            })
            .is_ok()
    );
    libc_write_wake(wake_write.as_raw_fd());
    assert!(reply_rx.recv_timeout(Duration::from_secs(2)).is_ok());
    let src_id = read_until_set_selection(&mut server_sock, &mut server_buf)?;

    let (pipe1_r, pipe1_w) = create_nonblocking_pipe()?;
    let (pipe2_r, pipe2_w) = create_nonblocking_pipe()?;

    let mut p1 = WlPayloadBuilder::new();
    p1.put_string("text/plain;charset=utf-8")?;
    send_server_frame(
        &server_sock,
        src_id,
        DC_SOURCE_EVT_SEND,
        &p1.finish(),
        Some(pipe1_w.as_raw_fd()),
    )?;
    drop(pipe1_w);

    let mut p2 = WlPayloadBuilder::new();
    p2.put_string("text/plain")?;
    send_server_frame(
        &server_sock,
        src_id,
        DC_SOURCE_EVT_SEND,
        &p2.finish(),
        Some(pipe2_w.as_raw_fd()),
    )?;
    drop(pipe2_w);

    // Drain `pipe2_r` completely BEFORE reading `pipe1_r`; if `pipe1` blocked the single
    // source-server loop inline, `pipe2_r` would stall and time out.
    let got2 = read_pipe_until_eof_with_timeout(pipe2_r, Duration::from_secs(1))?;
    assert_eq!(got2.len(), payload.len());
    assert_eq!(got2, payload);

    let got1 = read_pipe_until_eof_with_timeout(pipe1_r, Duration::from_secs(1))?;
    assert_eq!(got1.len(), payload.len());
    assert_eq!(got1, payload);

    drop(cmd_tx);
    libc_write_wake(wake_write.as_raw_fd());
    assert!(handle.join().is_ok());
    Ok(())
}
