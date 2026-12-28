//! Isolated resident host cost probe. Only synthetic actions and counts cross the pipe.
#![forbid(unsafe_code)]

use std::io::{self, Read, Write};
use std::path::Path;

use cbx_domain::{CapturedClipboardEvent, ClipboardPayload};
use cbx_host::perf_probe::{PerfProbeDirectory, PerfProbeHostOptions, PerfProbeSeed};
use cbx_host::runtime::AppRuntime;

fn serve(host: &AppRuntime, mut input: impl Read, mut output: impl Write) -> io::Result<()> {
    let mut serial = 0;
    let mut command = [0_u8; 1];
    while input.read(&mut command)? != 0 {
        match command[0] {
            b'q' => break,
            b'\n' | b'\r' => continue,
            key => {
                let count = dispatch(host, key, &mut serial)?;
                writeln!(output, "{} {count}", char::from(key))?;
                output.flush()?;
            }
        }
    }
    Ok(())
}

pub fn dispatch(host: &AppRuntime, key: u8, serial: &mut u32) -> io::Result<u64> {
    match key {
        b'l' | b'd' => {}
        b'x' => {
            *serial = serial
                .checked_add(1)
                .ok_or_else(|| io::Error::other("fixture limit"))?;
            let event = CapturedClipboardEvent {
                payload: ClipboardPayload::Text {
                    plain: format!("Synthetic capsule event {serial}"),
                },
                native_formats: Vec::new(),
                source_app_name: None,
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 1_700_001_000_000 + i64::from(*serial) * 1000,
            };
            if host
                .engine
                .ingest_event(event)
                .map_err(io::Error::other)?
                .is_none()
            {
                return Err(io::Error::other("synthetic event rejected"));
            }
            host.engine.sync_barrier().map_err(io::Error::other)?;
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unknown action",
            ));
        }
    }
    Ok(host.render_snapshot().total_clip_count)
}

/// The caller owns a dedicated desktop and runs its event loop on this thread.
/// Native notifications stay armed with capture paused, even on tray actions.
pub fn with_desktop(
    path: &Path,
    run: impl FnOnce(&AppRuntime, bool) -> io::Result<()>,
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = PerfProbeDirectory::create(path)?;
    let host = AppRuntime::bootstrap_perf_probe(
        &dir,
        PerfProbeHostOptions {
            seed: PerfProbeSeed::History51,
            listener: true,
            isolated_listener: true,
        },
    )?;
    let tray = host.ensure_tray_created() && host.has_tray();
    let result = run(&host, tray);
    host.destroy_tray();
    host.shutdown_gracefully();
    Ok(result?)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("expected a fresh fixture path")?;
    let dir = PerfProbeDirectory::create(Path::new(&path))?;
    let host = AppRuntime::bootstrap_perf_probe(
        &dir,
        PerfProbeHostOptions {
            seed: PerfProbeSeed::History51,
            listener: false,
            isolated_listener: false,
        },
    )?;
    let result = serve(&host, io::stdin().lock(), io::stdout().lock());
    host.shutdown_gracefully();
    Ok(result?)
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
    use super::*;

    #[test]
    fn capsule_acknowledges_committed_events_without_exposing_content() {
        let parent = cbx_host::test_support::IsolatedTestDir::new("capsule-host");
        let root = parent.path().join("data");
        let directory = PerfProbeDirectory::create(&root).expect("fresh fixture");
        let host = AppRuntime::bootstrap_perf_probe(
            &directory,
            PerfProbeHostOptions {
                seed: PerfProbeSeed::History51,
                listener: false,
                isolated_listener: false,
            },
        )
        .expect("isolated runtime");
        let mut output = Vec::new();
        let result = serve(&host, &b"l\r\nd\nx\nx\nqx"[..], &mut output);
        let invalid = serve(&host, &b"!"[..], &mut output);
        host.shutdown_gracefully();
        drop(host);

        result.expect("fixture commands");
        assert_eq!(output, b"l 51\nd 51\nx 52\nx 53\n");
        assert_eq!(
            invalid.expect_err("invalid opcode").kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
