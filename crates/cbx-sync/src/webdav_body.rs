//! Bounded response-body reading for WebDAV.

use std::io::Read;

use crate::error::SyncError;

pub(crate) const MAX_WEBDAV_OBJECT_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_WEBDAV_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_WEBDAV_REPO_METADATA_BYTES: usize = 64 * 1024;

pub(crate) fn check_body_size(size: u64, limit: usize) -> Result<(), SyncError> {
    let estimated_bytes = usize::try_from(size).unwrap_or(usize::MAX);
    if estimated_bytes > limit {
        return Err(SyncError::PayloadBudgetExceeded {
            estimated_bytes,
            max_bytes: limit,
        });
    }
    Ok(())
}

/// Rejects a declared oversize before reading and never grows the output buffer past `limit`.
pub(crate) fn read_bounded_body(
    mut reader: impl Read,
    declared_length: Option<u64>,
    limit: usize,
) -> Result<Vec<u8>, SyncError> {
    if let Some(length) = declared_length {
        check_body_size(length, limit)?;
    }
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let remaining = limit - bytes.len();
        let read_max = remaining.saturating_add(1).min(chunk.len());
        let count = reader.read(&mut chunk[..read_max]).map_err(|error| {
            if error.kind() == std::io::ErrorKind::TimedOut {
                SyncError::RemoteTimeout
            } else {
                SyncError::Transport("read WebDAV body failed".into())
            }
        })?;
        if count == 0 {
            return Ok(bytes);
        }
        let required = bytes.len().saturating_add(count);
        check_body_size(required as u64, limit)?;
        if required > bytes.capacity() {
            let capacity = bytes.capacity().saturating_mul(2).max(required).min(limit);
            bytes
                .try_reserve_exact(capacity - bytes.len())
                .map_err(|_| SyncError::Transport("cannot allocate bounded WebDAV body".into()))?;
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    use zeroize::Zeroizing;

    use super::*;
    use crate::webdav::{SyncTransport, WebDavTransport};

    #[derive(Clone, Copy, Debug)]
    enum Framing {
        Length,
        UntilClose,
        Chunked,
    }

    type FixtureResult = Result<Result<Option<Vec<u8>>, SyncError>, Box<dyn std::error::Error>>;

    fn reply(
        mut stream: TcpStream,
        framing: Framing,
        declared: usize,
        body: &[u8],
    ) -> std::io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut reader = BufReader::new(&mut stream);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                break;
            }
        }
        write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\n")?;
        match framing {
            Framing::Length => write!(stream, "Content-Length: {declared}\r\n\r\n")?,
            Framing::UntilClose => write!(stream, "\r\n")?,
            Framing::Chunked => write!(stream, "Transfer-Encoding: chunked\r\n\r\n")?,
        }
        if matches!(framing, Framing::Chunked) {
            for chunk in body.chunks(17) {
                write!(stream, "{:x}\r\n", chunk.len())?;
                stream.write_all(chunk)?;
                stream.write_all(b"\r\n")?;
            }
            stream.write_all(b"0\r\n\r\n")?;
        } else {
            stream.write_all(body)?;
        }
        Ok(())
    }

    fn fetch_fixture(
        path: &str,
        framing: Framing,
        declared: usize,
        body: Vec<u8>,
        budget: usize,
    ) -> FixtureResult {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let address = listener.local_addr()?;
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept()?;
            reply(stream, framing, declared, &body)
        });
        let result = WebDavTransport::new(
            format!("http://{address}"),
            "fixture",
            Zeroizing::new("fictional".to_owned()),
            "",
        )?
        .get_optional_bounded(path, budget);
        if let Err(err) = server.join().map_err(|_| "fixture server panicked")?
            && !(matches!(result, Err(SyncError::PayloadBudgetExceeded { .. }))
                && matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::BrokenPipe
                ))
        {
            return Err(err.into());
        }
        Ok(result)
    }

    #[test]
    fn bounded_response_accepts_exact_limits_and_rejects_oversized_downloads()
    -> Result<(), Box<dyn std::error::Error>> {
        const BUDGET: usize = 128;
        for path in ["nodes/test.cxs", "batches/test.cxs", "blobs/test.cxb"] {
            for framing in [Framing::Length, Framing::UntilClose, Framing::Chunked] {
                for delta in [-1, 0, 1] {
                    let length = BUDGET.saturating_add_signed(delta);
                    // Oversize with a known length returns the budget error even without a body.
                    let body = if delta > 0 && matches!(framing, Framing::Length) {
                        Vec::new()
                    } else {
                        vec![7; length]
                    };
                    let result = fetch_fixture(path, framing, length, body, BUDGET)?;
                    if delta > 0 {
                        assert_eq!(
                            result,
                            Err(SyncError::PayloadBudgetExceeded {
                                estimated_bytes: length,
                                max_bytes: BUDGET,
                            })
                        );
                    } else {
                        assert_eq!(result?, Some(vec![7; length]));
                    }
                    eprintln!(
                        "path={path} framing={framing:?} bytes={length} accepted={}",
                        delta <= 0
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn short_content_length_is_an_error_and_next_request_succeeds()
    -> Result<(), Box<dyn std::error::Error>> {
        let failure = fetch_fixture("blobs/test.cxb", Framing::Length, 128, vec![7; 127], 128)?;
        assert!(matches!(failure, Err(SyncError::Transport(_))));
        let retry = fetch_fixture("blobs/test.cxb", Framing::Length, 128, vec![7; 128], 128)?;
        assert_eq!(retry?, Some(vec![7; 128]));
        Ok(())
    }
}
