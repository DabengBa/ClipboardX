use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

use super::super::wayland_wire::{
    DC_DEVICE_EVT_DATA_OFFER, DC_DEVICE_EVT_SELECTION, DC_DEVICE_REQ_SET_SELECTION,
    DC_OFFER_EVT_OFFER, DC_OFFER_REQ_DESTROY, DC_OFFER_REQ_RECEIVE, DC_SOURCE_EVT_CANCELLED,
    DC_SOURCE_EVT_SEND, WL_CALLBACK_EVT_DONE, WL_DISPLAY_EVT_DELETE_ID, WL_DISPLAY_ID,
    WL_DISPLAY_REQ_SYNC, WlPayloadBuilder, WlPayloadCursor, encode_wl_frame, try_decode_wl_frame,
};
use super::linux_imp::{
    CONNECT_HANDSHAKE_TIMEOUT, POLLERR, POLLHUP, POLLIN, SourceCommand, WlWireClient,
    create_nonblocking_pipe, libc_write_wake, poll_fd, run_native_source_server_with,
    send_bytes_with_optional_fd,
};
use super::state::{BoundedLiveSourceTracker, PersistentNativeReader};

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
                entries: vec![(
                    "text/plain;charset=utf-8".to_owned(),
                    Zeroizing::new(b"first".to_vec())
                )],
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
                    Zeroizing::new(b"hello-wayland".to_vec()),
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
                    (
                        "text/plain;charset=utf-8".to_owned(),
                        Zeroizing::new(payload.clone())
                    ),
                    ("text/plain".to_owned(), Zeroizing::new(payload.clone())),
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

#[test]
fn counterexample_bounded_live_source_tracker_evicts_oldest_fifo_without_wiping_recent_ids() {
    let mut tracker = BoundedLiveSourceTracker::with_capacity(4);
    for id in [10u32, 11, 12, 13] {
        tracker.insert(id);
    }
    assert_eq!(tracker.len(), 4);
    assert!(tracker.contains(10));

    // Overflowing capacity by 1 must evict ONLY `10`, preserving `11..=14` instead of `.clear()`.
    tracker.insert(14);
    assert_eq!(tracker.len(), 4);
    assert!(!tracker.contains(10));
    for recent in [11u32, 12, 13, 14] {
        assert!(
            tracker.contains(recent),
            "recent live source {recent} must survive FIFO eviction"
        );
    }

    tracker.remove(12);
    assert_eq!(tracker.len(), 3);
    assert!(!tracker.contains(12));
    tracker.insert(15);
    assert_eq!(tracker.len(), 4);
    assert!(tracker.contains(11));
    assert!(tracker.contains(15));
}

#[test]
fn counterexample_persistent_native_reader_reuses_single_socket_across_selections_and_clears()
-> io::Result<()> {
    use std::io::Write;

    let (client_sock, mut server_sock) = UnixStream::pair()?;
    client_sock.set_read_timeout(Some(CONNECT_HANDSHAKE_TIMEOUT))?;
    client_sock.set_write_timeout(Some(CONNECT_HANDSHAKE_TIMEOUT))?;
    server_sock.set_read_timeout(Some(Duration::from_secs(2)))?;
    server_sock.set_write_timeout(Some(Duration::from_secs(2)))?;

    let server_worker = thread::spawn(move || -> io::Result<Vec<u32>> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut destroyed_offers = Vec::new();
        let mut sync_round = 0usize;

        loop {
            while let Some((frame, consumed)) = try_decode_wl_frame(&buf)? {
                buf.drain(..consumed);
                if frame.object_id == WL_DISPLAY_ID && frame.opcode == WL_DISPLAY_REQ_SYNC {
                    let mut cur = WlPayloadCursor::new(&frame.payload);
                    let cb_id = cur.take_u32()?;
                    sync_round += 1;
                    match sync_round {
                        1 => {
                            let offer1: u32 = 0xFF00_0001;
                            let mut b_offer = WlPayloadBuilder::new();
                            b_offer.put_u32(offer1);
                            send_server_frame(
                                &server_sock,
                                6,
                                DC_DEVICE_EVT_DATA_OFFER,
                                &b_offer.finish(),
                                None,
                            )?;
                            for mime in ["text/plain;charset=utf-8", "text/html"] {
                                let mut b_mime = WlPayloadBuilder::new();
                                b_mime.put_string(mime)?;
                                send_server_frame(
                                    &server_sock,
                                    offer1,
                                    DC_OFFER_EVT_OFFER,
                                    &b_mime.finish(),
                                    None,
                                )?;
                            }
                            let mut b_sel = WlPayloadBuilder::new();
                            b_sel.put_u32(offer1);
                            send_server_frame(
                                &server_sock,
                                6,
                                DC_DEVICE_EVT_SELECTION,
                                &b_sel.finish(),
                                None,
                            )?;
                        }
                        2 => {
                            // No selection change between sync #1 and sync #2: offer1 remains valid!
                        }
                        3 => {
                            // New selection offer2 supersedes offer1.
                            let offer2: u32 = 0xFF00_0002;
                            let mut b_offer = WlPayloadBuilder::new();
                            b_offer.put_u32(offer2);
                            send_server_frame(
                                &server_sock,
                                6,
                                DC_DEVICE_EVT_DATA_OFFER,
                                &b_offer.finish(),
                                None,
                            )?;
                            let mut b_mime = WlPayloadBuilder::new();
                            b_mime.put_string("text/plain;charset=utf-8")?;
                            send_server_frame(
                                &server_sock,
                                offer2,
                                DC_OFFER_EVT_OFFER,
                                &b_mime.finish(),
                                None,
                            )?;
                            let mut b_sel = WlPayloadBuilder::new();
                            b_sel.put_u32(offer2);
                            send_server_frame(
                                &server_sock,
                                6,
                                DC_DEVICE_EVT_SELECTION,
                                &b_sel.finish(),
                                None,
                            )?;
                        }
                        4 => {
                            // Selection cleared (`selection(0)`).
                            let mut b_sel = WlPayloadBuilder::new();
                            b_sel.put_u32(0);
                            send_server_frame(
                                &server_sock,
                                6,
                                DC_DEVICE_EVT_SELECTION,
                                &b_sel.finish(),
                                None,
                            )?;
                        }
                        _ => {}
                    }
                    let mut done = WlPayloadBuilder::new();
                    done.put_u32(0);
                    send_server_frame(
                        &server_sock,
                        cb_id,
                        WL_CALLBACK_EVT_DONE,
                        &done.finish(),
                        None,
                    )?;
                } else if frame.opcode == DC_OFFER_REQ_RECEIVE {
                    // Nothing needed here; FD test uses WlWireClient recvmsg separately.
                    let _ = frame;
                } else if frame.object_id >= 0xFF00_0000 && frame.opcode == DC_OFFER_REQ_DESTROY {
                    destroyed_offers.push(frame.object_id);
                }
            }
            let n = server_sock.read(&mut chunk)?;
            if n == 0 {
                return Ok(destroyed_offers);
            }
            buf.extend_from_slice(&chunk[..n]);
            let _ = server_sock.flush();
        }
    });

    let mut reader = PersistentNativeReader::new(WlWireClient::new_for_test(client_sock));
    let first = reader.sync_selection()?;
    assert_eq!(
        first,
        Some((
            0xFF00_0001,
            vec![
                "text/plain;charset=utf-8".to_owned(),
                "text/html".to_owned()
            ]
        ))
    );

    // Second sync with zero compositor events keeps the exact same active offer alive.
    let second = reader.sync_selection()?;
    assert_eq!(second, first);

    // Third sync transitions cleanly to offer2 and destroys offer1.
    let third = reader.sync_selection()?;
    assert_eq!(
        third,
        Some((0xFF00_0002, vec!["text/plain;charset=utf-8".to_owned()]))
    );

    // Fourth sync processes `selection(0)` clear and destroys offer2.
    let fourth = reader.sync_selection()?;
    assert_eq!(fourth, None);
    drop(reader);

    let destroyed = server_worker
        .join()
        .map_err(|_| io::Error::other("mock Wayland server thread panicked"))??;
    assert_eq!(destroyed, vec![0xFF00_0001, 0xFF00_0002]);
    Ok(())
}

#[test]
fn counterexample_mime_pipe_timeout_before_eof_reports_timed_out_not_truncated_payload()
-> io::Result<()> {
    use super::linux_imp::read_mime_pipe_until_complete;
    use std::io::Write;

    // 1. Partial payload + producer stalls (write end still open) -> TimedOut, never Ok(partial).
    let (read_fd, write_fd) = create_nonblocking_pipe()?;
    let mut reader = std::fs::File::from(read_fd);
    let mut writer = std::fs::File::from(write_fd);
    writer.write_all(b"partial-before-stall")?;
    let res = read_mime_pipe_until_complete(
        &mut reader,
        Instant::now() + Duration::from_millis(80),
        1024,
        "text/plain;charset=utf-8",
    );
    let err = res.expect_err("timed-out pipe read must not return Ok(partial)");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);

    // 2. Producer closes the write end -> EOF yields the complete payload.
    let (read_fd2, write_fd2) = create_nonblocking_pipe()?;
    let mut reader2 = std::fs::File::from(read_fd2);
    {
        let mut writer2 = std::fs::File::from(write_fd2);
        writer2.write_all(b"complete-payload")?;
    }
    let ok = read_mime_pipe_until_complete(
        &mut reader2,
        Instant::now() + Duration::from_millis(500),
        1024,
        "text/plain;charset=utf-8",
    )?;
    assert_eq!(ok, b"complete-payload");

    // 3. Reaching max_bytes is also a complete (capped) payload even without EOF.
    let (read_fd3, write_fd3) = create_nonblocking_pipe()?;
    let mut reader3 = std::fs::File::from(read_fd3);
    let mut writer3 = std::fs::File::from(write_fd3);
    writer3.write_all(b"0123456789-extra")?;
    let capped = read_mime_pipe_until_complete(
        &mut reader3,
        Instant::now() + Duration::from_millis(500),
        10,
        "application/octet-stream",
    )?;
    assert_eq!(capped.len(), 10);
    drop(writer);
    Ok(())
}
