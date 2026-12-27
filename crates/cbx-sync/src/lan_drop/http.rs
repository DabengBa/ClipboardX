//! Bounded HTTP/1.1 request parsing, image transcoding, and route dispatch for
//! [`super::LanDropServer`].

use std::io::{Cursor, Read, Write};
use std::net::TcpStream;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use serde_json::json;

use crate::error::SyncError;

use super::network::constant_time_token_eq;
use super::{
    LanDropIngestError, LanDropReceiveCallback, LanReceivedItem, LanSharedClip,
    MAX_LAN_DROP_BODY_BYTES, MAX_LAN_DROP_IMAGE_DECODE_ALLOC_BYTES, MAX_LAN_DROP_IMAGE_DIM,
};

const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
pub(super) const STREAM_IO_TIMEOUT: Duration = Duration::from_secs(3);

/// Decodes an uploaded image payload under strict pixel-dimension and allocation ceilings,
/// catching any decoder panic so malformed or adversarial files cannot kill the LAN worker.
pub(crate) fn decode_bounded_lan_image(raw_bytes: &[u8]) -> Result<DynamicImage, ()> {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let mut reader = ImageReader::new(Cursor::new(raw_bytes))
            .with_guessed_format()
            .map_err(|_| ())?;
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_LAN_DROP_IMAGE_DIM);
        limits.max_image_height = Some(MAX_LAN_DROP_IMAGE_DIM);
        limits.max_alloc = Some(MAX_LAN_DROP_IMAGE_DECODE_ALLOC_BYTES);
        reader.limits(limits);
        reader.decode().map_err(|_| ())
    }));
    outcome.unwrap_or(Err(()))
}

struct ParsedHttpHead {
    method: String,
    path: String,
    query: String,
    content_length: Option<usize>,
    content_type: String,
    accept: String,
    prefetched_body: Vec<u8>,
}

fn read_chunk_with_deadlines(
    stream: &mut TcpStream,
    buf: &mut [u8],
    conn_deadline: Instant,
    stop_flag: &AtomicBool,
) -> Result<usize, (u16, &'static str)> {
    let idle_deadline = Instant::now() + STREAM_IO_TIMEOUT;
    loop {
        if stop_flag.load(Ordering::Acquire) {
            return Err((503, "Service Unavailable"));
        }
        let now = Instant::now();
        if now >= conn_deadline || now >= idle_deadline {
            return Err((408, "Request Timeout"));
        }
        match stream.read(buf) {
            Ok(n) => return Ok(n),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => return Err((400, "Bad Request")),
        }
    }
}

fn read_http_head(
    stream: &mut TcpStream,
    conn_deadline: Instant,
    stop_flag: &AtomicBool,
) -> Result<ParsedHttpHead, (u16, &'static str)> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = find_header_terminator(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            return Err((431, "Request Header Fields Too Large"));
        }
        let n = read_chunk_with_deadlines(stream, &mut chunk, conn_deadline, stop_flag)?;
        if n == 0 {
            return Err((400, "Bad Request"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head_str = std::str::from_utf8(&buf[..header_end]).map_err(|_| (400, "Bad Request"))?;
    let prefetched_body = buf[header_end + 4..].to_vec();

    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().ok_or((400, "Bad Request"))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or((400, "Bad Request"))?
        .to_ascii_uppercase();
    let raw_target = parts.next().ok_or((400, "Bad Request"))?;

    let (path_part, query_part) = raw_target
        .split_once('?')
        .map_or((raw_target, ""), |(p, q)| (p, q));

    let mut content_length = None;
    let mut content_type = String::new();
    let mut accept = String::new();

    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, val)) = line.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let v = val.trim();
            if key == "content-length" {
                let parsed = v.parse::<usize>().map_err(|_| (413, "Payload Too Large"))?;
                if parsed > MAX_LAN_DROP_BODY_BYTES {
                    return Err((413, "Payload Too Large"));
                }
                content_length = Some(parsed);
            } else if key == "content-type" {
                content_type = v.to_ascii_lowercase();
            } else if key == "accept" {
                accept = v.to_ascii_lowercase();
            }
        }
    }

    Ok(ParsedHttpHead {
        method,
        path: path_part.to_owned(),
        query: query_part.to_owned(),
        content_length,
        content_type,
        accept,
        prefetched_body,
    })
}

pub(super) fn find_header_terminator(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn read_bounded_body(
    stream: &mut TcpStream,
    head: &ParsedHttpHead,
    conn_deadline: Instant,
    stop_flag: &AtomicBool,
) -> Result<Vec<u8>, (u16, &'static str)> {
    if head.prefetched_body.len() > MAX_LAN_DROP_BODY_BYTES {
        return Err((413, "Payload Too Large"));
    }

    let mut chunk = [0u8; 8192];
    if let Some(expected_len) = head.content_length {
        if expected_len > MAX_LAN_DROP_BODY_BYTES {
            return Err((413, "Payload Too Large"));
        }
        let mut body = Vec::with_capacity(expected_len.min(64 * 1024));
        let take_from_prefetch = head.prefetched_body.len().min(expected_len);
        body.extend_from_slice(&head.prefetched_body[..take_from_prefetch]);
        while body.len() < expected_len {
            let need = (expected_len - body.len()).min(chunk.len());
            let n =
                read_chunk_with_deadlines(stream, &mut chunk[..need], conn_deadline, stop_flag)?;
            if n == 0 {
                return Err((400, "Bad Request"));
            }
            body.extend_from_slice(&chunk[..n]);
        }
        Ok(body)
    } else {
        let mut body = head.prefetched_body.clone();
        loop {
            if body.len() > MAX_LAN_DROP_BODY_BYTES {
                return Err((413, "Payload Too Large"));
            }
            let budget = (MAX_LAN_DROP_BODY_BYTES + 1).saturating_sub(body.len());
            if budget == 0 {
                return Err((413, "Payload Too Large"));
            }
            let max_read = budget.min(chunk.len());
            let n = read_chunk_with_deadlines(
                stream,
                &mut chunk[..max_read],
                conn_deadline,
                stop_flag,
            )?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        if body.len() > MAX_LAN_DROP_BODY_BYTES {
            return Err((413, "Payload Too Large"));
        }
        Ok(body)
    }
}

pub(super) fn handle_http_connection(
    stream: &mut TcpStream,
    expected_token: &str,
    shared_clip: &Mutex<Option<LanSharedClip>>,
    callback: &LanDropReceiveCallback,
    conn_deadline: Instant,
    stop_flag: &AtomicBool,
) {
    let head = match read_http_head(stream, conn_deadline, stop_flag) {
        Ok(h) => h,
        Err((code, msg)) => {
            let _ = write_http_response(
                stream,
                code,
                msg,
                "text/plain; charset=utf-8",
                msg.as_bytes(),
            );
            return;
        }
    };

    // Route structure must strictly begin with `/d/<token>`.
    let Some(after_prefix) = head.path.strip_prefix("/d/") else {
        let _ = write_http_response(
            stream,
            403,
            "Forbidden",
            "text/plain; charset=utf-8",
            b"Forbidden",
        );
        return;
    };
    let (candidate_token, tail_route) = after_prefix
        .split_once('/')
        .map_or((after_prefix, ""), |(tok, rest)| {
            (tok, rest.trim_end_matches('/'))
        });

    if !constant_time_token_eq(candidate_token.as_bytes(), expected_token.as_bytes()) {
        let _ = write_http_response(
            stream,
            403,
            "Forbidden",
            "text/plain; charset=utf-8",
            b"Forbidden",
        );
        return;
    }

    match (head.method.as_str(), tail_route) {
        ("GET", "") => {
            let html = crate::lan_drop_page::render_portal_html(
                expected_token,
                MAX_LAN_DROP_BODY_BYTES,
                MAX_LAN_DROP_IMAGE_DIM,
            );
            let _ = write_http_response(
                stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
            );
        }
        ("POST", "text") => {
            handle_post_text(stream, &head, callback, conn_deadline, stop_flag);
        }
        ("POST", "image") => {
            handle_post_image(stream, &head, callback, conn_deadline, stop_flag);
        }
        ("GET", "current") | ("GET", "current/image.png") => {
            handle_get_current(stream, expected_token, &head, tail_route, shared_clip);
        }
        _ => {
            let _ = write_http_response(
                stream,
                404,
                "Not Found",
                "application/json",
                br#"{"ok":false,"error":"not found"}"#,
            );
        }
    }
}

fn write_ingest_error_response(stream: &mut TcpStream, err: &LanDropIngestError) {
    let (code, reason) = err.http_status();
    let body = json!({
        "ok": false,
        "error": err.message(),
    })
    .to_string();
    let _ = write_http_response(stream, code, reason, "application/json", body.as_bytes());
}

fn handle_post_text(
    stream: &mut TcpStream,
    head: &ParsedHttpHead,
    callback: &LanDropReceiveCallback,
    conn_deadline: Instant,
    stop_flag: &AtomicBool,
) {
    let body = match read_bounded_body(stream, head, conn_deadline, stop_flag) {
        Ok(b) => b,
        Err((code, msg)) => {
            let _ = write_http_response(
                stream,
                code,
                msg,
                "text/plain; charset=utf-8",
                msg.as_bytes(),
            );
            return;
        }
    };
    let decoded_text = if head.content_type.contains("application/json") {
        match serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|val| val.get("text").and_then(|v| v.as_str()).map(str::to_owned))
        {
            Some(t) => t,
            None => {
                let _ = write_http_response(
                    stream,
                    400,
                    "Bad Request",
                    "application/json",
                    br#"{"ok":false,"error":"invalid JSON text payload"}"#,
                );
                return;
            }
        }
    } else {
        match String::from_utf8(body) {
            Ok(s) => s,
            Err(_) => {
                let _ = write_http_response(
                    stream,
                    400,
                    "Bad Request",
                    "application/json",
                    br#"{"ok":false,"error":"invalid UTF-8 text"}"#,
                );
                return;
            }
        }
    };

    if decoded_text.trim().is_empty() {
        let _ = write_http_response(
            stream,
            400,
            "Bad Request",
            "application/json",
            br#"{"ok":false,"error":"text cannot be empty"}"#,
        );
        return;
    }

    if stop_flag.load(Ordering::Acquire) || Instant::now() >= conn_deadline {
        return;
    }
    if let Err(err) = callback(LanReceivedItem::Text {
        plain: decoded_text,
    }) {
        write_ingest_error_response(stream, &err);
        return;
    }
    let _ = write_http_response(
        stream,
        200,
        "OK",
        "application/json",
        br#"{"ok":true,"kind":"text"}"#,
    );
}

fn handle_post_image(
    stream: &mut TcpStream,
    head: &ParsedHttpHead,
    callback: &LanDropReceiveCallback,
    conn_deadline: Instant,
    stop_flag: &AtomicBool,
) {
    let body = match read_bounded_body(stream, head, conn_deadline, stop_flag) {
        Ok(b) => b,
        Err((code, msg)) => {
            let _ = write_http_response(
                stream,
                code,
                msg,
                "text/plain; charset=utf-8",
                msg.as_bytes(),
            );
            return;
        }
    };
    let raw_img_bytes = match extract_image_bytes(&body) {
        Ok(b) if !b.is_empty() => b,
        _ => {
            let _ = write_http_response(
                stream,
                400,
                "Bad Request",
                "application/json",
                br#"{"ok":false,"error":"invalid image payload"}"#,
            );
            return;
        }
    };

    let Ok(decoded) = decode_bounded_lan_image(&raw_img_bytes) else {
        let _ = write_http_response(
            stream,
            400,
            "Bad Request",
            "application/json",
            br#"{"ok":false,"error":"unsupported or oversized image payload"}"#,
        );
        return;
    };
    let width = decoded.width();
    let height = decoded.height();
    let Ok(png_bytes) = encode_dynamic_image_to_png(decoded) else {
        let _ = write_http_response(
            stream,
            500,
            "Internal Server Error",
            "application/json",
            br#"{"ok":false,"error":"PNG transcode failed"}"#,
        );
        return;
    };

    if stop_flag.load(Ordering::Acquire) || Instant::now() >= conn_deadline {
        return;
    }
    if let Err(err) = callback(LanReceivedItem::Image {
        png_bytes,
        width,
        height,
    }) {
        write_ingest_error_response(stream, &err);
        return;
    }
    let resp_json = json!({
        "ok": true,
        "kind": "image",
        "width": width,
        "height": height,
    })
    .to_string();
    let _ = write_http_response(stream, 200, "OK", "application/json", resp_json.as_bytes());
}

fn handle_get_current(
    stream: &mut TcpStream,
    expected_token: &str,
    head: &ParsedHttpHead,
    tail_route: &str,
    shared_clip: &Mutex<Option<LanSharedClip>>,
) {
    let snapshot = shared_clip.lock().ok().and_then(|g| g.clone());
    let wants_raw_png = tail_route == "current/image.png"
        || head.query.contains("raw=1")
        || head.accept.contains("image/png");

    match snapshot {
        None => {
            let _ = write_http_response(
                stream,
                200,
                "OK",
                "application/json",
                br#"{"available":false}"#,
            );
        }
        Some(LanSharedClip::Text { plain }) => {
            let payload = json!({
                "available": true,
                "kind": "text",
                "text": plain,
            })
            .to_string();
            let _ = write_http_response(stream, 200, "OK", "application/json", payload.as_bytes());
        }
        Some(LanSharedClip::Image {
            png_bytes,
            width,
            height,
        }) => {
            if wants_raw_png {
                let _ = write_http_response(stream, 200, "OK", "image/png", &png_bytes);
            } else {
                let payload = json!({
                    "available": true,
                    "kind": "image",
                    "width": width,
                    "height": height,
                    "byte_size": png_bytes.len(),
                    "image_url": format!("/d/{expected_token}/current/image.png"),
                })
                .to_string();
                let _ =
                    write_http_response(stream, 200, "OK", "application/json", payload.as_bytes());
            }
        }
    }
}

fn encode_dynamic_image_to_png(img: DynamicImage) -> Result<Vec<u8>, SyncError> {
    let mut cursor = Cursor::new(Vec::new());
    img.write_to(&mut cursor, ImageFormat::Png)
        .map_err(|err| SyncError::LanDrop(format!("PNG encode failed: {err}")))?;
    Ok(cursor.into_inner())
}

fn extract_image_bytes(raw: &[u8]) -> Result<Vec<u8>, ()> {
    let trimmed = trim_ascii_whitespace(raw);
    if trimmed.starts_with(b"data:image/")
        && let Ok(as_str) = std::str::from_utf8(trimmed)
        && let Some((_, b64_part)) = as_str.split_once(";base64,")
    {
        return cbx_domain::decode_base64_strict(b64_part).ok_or(());
    }
    Ok(raw.to_vec())
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

pub(super) fn write_http_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status_code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}
