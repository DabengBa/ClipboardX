use std::io::Cursor;
use std::sync::atomic::AtomicUsize;

use super::*;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn make_test_dir(prefix: &str) -> PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}_{}_{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    assert!(fs::create_dir_all(&dir).is_ok());
    dir
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    assert!(fs::set_permissions(path, fs::Permissions::from_mode(0o755)).is_ok());
}

#[test]
fn bounded_stdout_line_reader_rejects_unbounded_single_line_streams() {
    let mut ok_reader = BufReader::new(Cursor::new(b"first\nsecond".to_vec()));
    assert_eq!(
        read_bounded_line(&mut ok_reader, 16).ok().flatten(),
        Some("first\n".to_owned())
    );
    assert_eq!(
        read_bounded_line(&mut ok_reader, 16).ok().flatten(),
        Some("second".to_owned())
    );
    assert_eq!(read_bounded_line(&mut ok_reader, 16).ok().flatten(), None);

    let mut over_reader = BufReader::new(Cursor::new(vec![b'X'; 64]));
    assert!(read_bounded_line(&mut over_reader, 32).is_err());
}

#[test]
fn validate_plugin_executable_blocks_absolute_and_traversal_paths() {
    let base = make_test_dir("cbx_validate_exe");
    assert!(validate_plugin_executable(&base, "RapidOCR-json.exe").is_ok());
    assert!(validate_plugin_executable(&base, "bin/runner.exe").is_ok());

    for bad in [
        "",
        "   ",
        " runner.exe ",
        "/bin/sh",
        "\\Windows\\System32\\cmd.exe",
        "C:\\Windows\\System32\\cmd.exe",
        "C:cmd.exe",
        "../escape.exe",
        "..\\escape.exe",
        "bin/../../escape.exe",
        "./runner.exe",
        "bin/./runner.exe",
        "runner\0.exe",
        "bin//runner.exe",
    ] {
        assert!(
            validate_plugin_executable(&base, bad).is_err(),
            "expected invalid executable path to be rejected: {bad:?}"
        );
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn json_rpc_provider_rejects_escaped_executable_path() {
    let dir = make_test_dir("cbx_rpc_escape");
    let manifest = OcrPluginManifest {
        id: "evil.rpc".to_owned(),
        name: "Evil".to_owned(),
        version: "0.1.0".to_owned(),
        description: "Escape test".to_owned(),
        executable: "../outside.exe".to_owned(),
        args: Vec::new(),
        languages: vec!["en".to_owned()],
        protocol: OcrPluginProtocol::JsonRpc,
    };
    let provider = JsonRpcOcrProvider::new(manifest, dir.clone());
    assert!(!provider.is_available());
    let err = provider.recognize_png(b"fake-png", None);
    assert!(matches!(err, Err(OcrError::PluginInvalid(_))));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn temp_png_guard_generates_unique_paths_and_cleans_up() {
    let g1 = TempPngGuard::write_bytes(b"png-1");
    let g2 = TempPngGuard::write_bytes(b"png-2");
    assert!(g1.is_ok());
    assert!(g2.is_ok());
    if let (Ok(g1), Ok(g2)) = (g1, g2) {
        assert_ne!(g1.path, g2.path);
        let first_path = g1.path.clone();
        let second_path = g2.path.clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&first_path)
                .ok()
                .map(|m| m.permissions().mode() & 0o777);
            assert_eq!(mode, Some(0o600));
        }
        drop(g1);
        drop(g2);
        assert!(!first_path.exists());
        assert!(!second_path.exists());
    }
}

#[test]
fn json_rpc_provider_reuses_warm_worker_invokes_hook_and_reclaims_idle() -> Result<(), OcrError> {
    let dir = make_test_dir("cbx_rpc_test");

    #[cfg(windows)]
    let (exe_name, args) = {
        let script = dir.join("mock_ocr.cmd");
        // Pure cmd.exe loop avoids PowerShell/.NET cold-start latency on Windows CI hosts.
        let code = "@echo off\r\nsetlocal enabledelayedexpansion\r\nset n=0\r\n:loop\r\nset \"line=\"\r\nset /p \"line=\"\r\nif not defined line goto :eof\r\nset /a n+=1\r\necho {\"id\":!n!,\"result\":{\"text\":\"hello-ocr-!n!\"}}\r\ngoto loop\r\n";
        assert!(fs::write(&script, code).is_ok());
        ("mock_ocr.cmd".to_owned(), Vec::new())
    };

    #[cfg(not(windows))]
    let (exe_name, args) = {
        let script = dir.join("mock_ocr.sh");
        // Extract the numeric request id without spawning a pipeline per request.
        let code = r#"#!/bin/sh
while IFS= read -r line; do
  tail=${line#*'"id":'}
  n=${tail%%[!0-9]*}
  test -n "$n" || exit 1
  printf '{"id":%s,"result":{"text":"hello-ocr-%s"}}\n' "$n" "$n"
done
"#;
        assert!(fs::write(&script, code).is_ok());
        make_executable(&script);
        ("mock_ocr.sh".to_owned(), Vec::new())
    };

    let manifest = OcrPluginManifest {
        id: "mock.rpc.ocr".to_owned(),
        name: "Mock RPC OCR".to_owned(),
        version: "0.1.0".to_owned(),
        description: "Test worker".to_owned(),
        executable: exe_name,
        args,
        languages: vec!["en".to_owned()],
        protocol: OcrPluginProtocol::JsonRpc,
    };

    let spawn_hook_calls = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&spawn_hook_calls);
    let provider = JsonRpcOcrProvider::new(manifest, dir.clone()).with_command_configurator(
        Arc::new(move |cmd| {
            cmd.env("CBX_OCR_HOOK_ACTIVE", "1");
            #[cfg(unix)]
            cmd.env("PATH", "/no-external-commands");
            counter_clone.fetch_add(1, Ordering::Relaxed);
        }),
    );
    assert!(provider.is_available());

    let first = provider.recognize_png(b"fake-png", Some("en"));
    assert_eq!(first?.full_text, "hello-ocr-1");
    assert_eq!(spawn_hook_calls.load(Ordering::Relaxed), 1);

    let second = provider.recognize_png(b"fake-png", None);
    assert_eq!(second?.full_text, "hello-ocr-2");
    assert_eq!(spawn_hook_calls.load(Ordering::Relaxed), 1);

    provider.reclaim_if_idle(Duration::ZERO);
    let third = provider.recognize_png(b"fake-png", None);
    // After reclaiming idle worker, sequence restarts cleanly at id 1.
    assert_eq!(third?.full_text, "hello-ocr-1");
    assert_eq!(spawn_hook_calls.load(Ordering::Relaxed), 2);

    drop(provider);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn rapidocr_json_provider_parses_init_banner_and_codes() {
    let dir = make_test_dir("cbx_rapid_test");

    #[cfg(windows)]
    let (exe_name, args) = {
        let script = dir.join("mock_rapid.cmd");
        let code = "@echo off\r\necho RapidOCR-json v0.2.0\r\necho OCR init completed.\r\nset /p _line1=\r\necho {\"code\":100,\"data\":[{\"text\":\"line-one\"},{\"text\":\"line-two\"}]}\r\nset /p _line2=\r\necho {\"code\":101,\"data\":\"No text found\"}\r\n";
        assert!(fs::write(&script, code).is_ok());
        ("mock_rapid.cmd".to_owned(), Vec::new())
    };

    #[cfg(not(windows))]
    let (exe_name, args) = {
        let script = dir.join("mock_rapid.sh");
        let code = "#!/bin/sh\necho 'OCR init completed.'\nn=0\nwhile IFS= read -r line; do\n  n=$((n+1))\n  if [ \"$n\" -eq 1 ]; then\n    echo '{\"code\":100,\"data\":[{\"text\":\"line-one\"},{\"text\":\"line-two\"}]}'\n  else\n    echo '{\"code\":101,\"data\":\"No text found\"}'\n  fi\ndone\n";
        assert!(fs::write(&script, code).is_ok());
        make_executable(&script);
        ("mock_rapid.sh".to_owned(), Vec::new())
    };

    let manifest = OcrPluginManifest {
        id: "rapidocr.onnx".to_owned(),
        name: "RapidOCR ONNX".to_owned(),
        version: "0.2.0".to_owned(),
        description: "RapidOCR-json test".to_owned(),
        executable: exe_name,
        args,
        languages: vec!["zh".to_owned(), "en".to_owned()],
        protocol: OcrPluginProtocol::RapidOcrJson,
    };

    let provider = JsonRpcOcrProvider::new(manifest, dir.clone());
    let hit = provider.recognize_png(b"fake-png", None);
    assert_eq!(
        hit.as_ref().ok().map(|o| o.full_text.as_str()),
        Some("line-one\nline-two")
    );

    let empty = provider.recognize_png(b"fake-png", None);
    assert_eq!(empty.as_ref().ok().map(|o| o.full_text.as_str()), Some(""));

    drop(provider);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn json_rpc_worker_timeout_reaps_wedged_child_and_releases_lock() {
    let dir = make_test_dir("cbx_rpc_timeout");

    #[cfg(windows)]
    let exe_name = {
        let script = dir.join("hang_ocr.cmd");
        let code = "@echo off\r\nset /p _first=\r\nset /p _second=\r\n";
        assert!(fs::write(&script, code).is_ok());
        "hang_ocr.cmd".to_owned()
    };

    #[cfg(not(windows))]
    let exe_name = {
        let script = dir.join("hang_ocr.sh");
        let code = "#!/bin/sh\nsleep 30\n";
        assert!(fs::write(&script, code).is_ok());
        make_executable(&script);
        "hang_ocr.sh".to_owned()
    };

    let manifest = OcrPluginManifest {
        id: "hang.rpc.ocr".to_owned(),
        name: "Hang RPC".to_owned(),
        version: "0.1.0".to_owned(),
        description: "Timeout test".to_owned(),
        executable: exe_name,
        args: Vec::new(),
        languages: vec!["en".to_owned()],
        protocol: OcrPluginProtocol::JsonRpc,
    };

    let provider = JsonRpcOcrProvider::new(manifest, dir.clone())
        .with_timeouts(Duration::from_millis(300), Duration::from_millis(300));

    let started = Instant::now();
    let res = provider.recognize_png(b"fake-png", None);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timed-out worker blocked longer than expected: {:?}",
        started.elapsed()
    );
    assert!(
        matches!(res, Err(OcrError::Inference(ref detail)) if detail.message() == "OCR worker timed out"),
        "unexpected timeout result: {res:?}"
    );
    let cleared = provider.worker.lock().ok().is_some_and(|g| g.is_none());
    assert!(cleared);

    drop(provider);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rapidocr_init_timeout_reaps_child_without_deadlock() {
    let dir = make_test_dir("cbx_rapid_timeout");

    #[cfg(windows)]
    let exe_name = {
        let script = dir.join("hang_rapid.cmd");
        let code = "@echo off\r\nset /p _wait=\r\n";
        assert!(fs::write(&script, code).is_ok());
        "hang_rapid.cmd".to_owned()
    };

    #[cfg(not(windows))]
    let exe_name = {
        let script = dir.join("hang_rapid.sh");
        let code = "#!/bin/sh\nsleep 30\n";
        assert!(fs::write(&script, code).is_ok());
        make_executable(&script);
        "hang_rapid.sh".to_owned()
    };

    let manifest = OcrPluginManifest {
        id: "hang.rapid.ocr".to_owned(),
        name: "Hang Rapid".to_owned(),
        version: "0.1.0".to_owned(),
        description: "Init timeout test".to_owned(),
        executable: exe_name,
        args: Vec::new(),
        languages: vec!["zh".to_owned()],
        protocol: OcrPluginProtocol::RapidOcrJson,
    };

    let provider = JsonRpcOcrProvider::new(manifest, dir.clone())
        .with_timeouts(Duration::from_millis(300), Duration::from_millis(300));

    let started = Instant::now();
    let res = provider.recognize_png(b"fake-png", None);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "RapidOCR init timeout took too long: {:?}",
        started.elapsed()
    );
    assert!(
        matches!(res, Err(OcrError::Inference(ref detail)) if detail.message() == "OCR worker timed out"),
        "unexpected init timeout result: {res:?}"
    );

    drop(provider);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rapidocr_request_timeout_reaps_wedged_child_after_ready() {
    let dir = make_test_dir("cbx_rapid_req_timeout");

    #[cfg(windows)]
    let exe_name = {
        let script = dir.join("hang_rapid_req.cmd");
        let code = "@echo off\r\necho OCR init completed.\r\nset /p _req=\r\nset /p _stall=\r\n";
        assert!(fs::write(&script, code).is_ok());
        "hang_rapid_req.cmd".to_owned()
    };

    #[cfg(not(windows))]
    let exe_name = {
        let script = dir.join("hang_rapid_req.sh");
        let code = "#!/bin/sh\necho 'OCR init completed.'\nIFS= read -r _req\nsleep 30\n";
        assert!(fs::write(&script, code).is_ok());
        make_executable(&script);
        "hang_rapid_req.sh".to_owned()
    };

    let manifest = OcrPluginManifest {
        id: "hang.rapid.req".to_owned(),
        name: "Hang Rapid Req".to_owned(),
        version: "0.2.0".to_owned(),
        description: "Request timeout test".to_owned(),
        executable: exe_name,
        args: Vec::new(),
        languages: vec!["zh".to_owned()],
        protocol: OcrPluginProtocol::RapidOcrJson,
    };

    let provider = JsonRpcOcrProvider::new(manifest, dir.clone())
        .with_timeouts(Duration::from_secs(3), Duration::from_millis(300));

    let started = Instant::now();
    let res = provider.recognize_png(b"fake-png", None);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "RapidOCR request timeout took too long: {:?}",
        started.elapsed()
    );
    assert!(
        matches!(res, Err(OcrError::Inference(ref detail)) if detail.message() == "OCR worker timed out"),
        "unexpected request timeout result: {res:?}"
    );
    let cleared = provider.worker.lock().ok().is_some_and(|g| g.is_none());
    assert!(cleared);

    drop(provider);
    let _ = fs::remove_dir_all(&dir);
}

const PROCESS_FIXTURE_MODE: &str = "CLIPBOARDX_OCR_PROCESS_TEST_MODE";

#[test]
fn managed_fixture() -> io::Result<()> {
    let Ok(mode) = std::env::var(PROCESS_FIXTURE_MODE) else {
        return Ok(());
    };
    if mode == "worker" || mode == "starting" {
        let mut child = Command::new(std::env::current_exe()?);
        child
            .args(["--exact", "plugin::tests::managed_fixture", "--nocapture"])
            .env(PROCESS_FIXTURE_MODE, "descendant");
        let mut fixture_child = child.spawn()?;
        fs::write("worker.pid", std::process::id().to_string())?;
        if mode == "worker" {
            println!("OCR init completed");
            let mut request = String::new();
            if io::stdin().read_line(&mut request)? > 0 {
                fs::write("request.received", "")?;
            }
        }
        // Exit independently if the harness fails before starting cancellation.
        thread::sleep(Duration::from_secs(15));
        fixture_child.wait()?;
    } else {
        fs::write("descendant.pid", std::process::id().to_string())?;
        thread::sleep(Duration::from_secs(15));
    }
    Ok(())
}

#[cfg(windows)]
fn fixture_running_pids(pids: &[u32]) -> Vec<u32> {
    let output = Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .output()
        .expect("fixture process observer must launch");
    assert!(output.status.success(), "fixture process observer failed");
    let processes = String::from_utf8_lossy(&output.stdout);
    pids.iter()
        .copied()
        .filter(|pid| processes.contains(&format!(",\"{pid}\",")))
        .collect()
}

#[cfg(unix)]
fn fixture_running_pids(pids: &[u32]) -> Vec<u32> {
    pids.iter()
        .copied()
        .filter(|pid| {
            Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "stat="])
                .output()
                .is_ok_and(|output| {
                    let state = String::from_utf8_lossy(&output.stdout);
                    !state.trim().is_empty() && !state.trim().starts_with('Z')
                })
        })
        .collect()
}

#[cfg(any(unix, windows))]
#[test]
fn cancelled_plugin_reaps_owned_process_tree_without_scratch_files()
-> Result<(), Box<dyn std::error::Error>> {
    assert_cancelled_plugin_reaps_owned_process_tree("worker")
}

#[cfg(windows)]
#[test]
fn cancelled_plugin_during_startup_reaps_owned_process_tree()
-> Result<(), Box<dyn std::error::Error>> {
    assert_cancelled_plugin_reaps_owned_process_tree("starting")
}

#[cfg(any(unix, windows))]
fn assert_cancelled_plugin_reaps_owned_process_tree(
    mode: &'static str,
) -> Result<(), Box<dyn std::error::Error>> {
    struct FixtureDir(PathBuf);
    impl Drop for FixtureDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let fixture = FixtureDir(make_test_dir("cbx_plugin_cancel"));
    let dir = &fixture.0;
    let fixture_executable = if cfg!(windows) {
        "runner.exe"
    } else {
        "runner"
    };
    fs::copy(std::env::current_exe()?, dir.join(fixture_executable))?;
    let manifest = OcrPluginManifest {
        id: "fixture.cancel".to_owned(),
        name: "Cancellation Fixture".to_owned(),
        version: "1.0".to_owned(),
        description: String::new(),
        executable: fixture_executable.to_owned(),
        args: vec![
            "--exact".to_owned(),
            "plugin::tests::managed_fixture".to_owned(),
            "--nocapture".to_owned(),
        ],
        languages: vec!["en".to_owned()],
        protocol: OcrPluginProtocol::RapidOcrJson,
    };
    let cancellation = OcrCancellation::default();
    let provider = JsonRpcOcrProvider::new(manifest, dir.clone())
        .with_cancellation(cancellation.clone())
        .with_command_configurator(Arc::new(move |cmd| {
            cmd.env(PROCESS_FIXTURE_MODE, mode);
        }));
    let request = thread::spawn(move || provider.recognize_png(b"synthetic-png", None));
    let deadline = Instant::now() + Duration::from_secs(5);
    let fixture_is_ready = || {
        ["worker.pid", "descendant.pid"]
            .iter()
            .all(|name| dir.join(name).is_file())
            && (mode == "starting" || dir.join("request.received").is_file())
    };
    while !fixture_is_ready() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let reached_phase = fixture_is_ready();
    let pids = ["worker.pid", "descendant.pid"]
        .iter()
        .map(|name| {
            fs::read_to_string(dir.join(name))?
                .parse::<u32>()
                .map_err(io::Error::other)
        })
        .collect::<Result<Vec<_>, _>>();
    let observe_start = Instant::now();
    let initially_alive = pids
        .as_ref()
        .is_ok_and(|pids| fixture_running_pids(pids) == *pids);
    let observation_time = observe_start.elapsed();
    let started = Instant::now();
    cancellation.cancel();
    let result = request
        .join()
        .map_err(|_| io::Error::other("OCR fixture request panicked"))?;
    let pids = pids?;
    assert!(reached_phase, "OCR fixture did not reach {mode} phase");
    assert!(initially_alive);
    assert!(result.is_err());
    let cancellation_time = started.elapsed();
    assert!(cancellation_time < Duration::from_secs(3));
    let survivors = fixture_running_pids(&pids);
    assert!(
        survivors.is_empty(),
        "OCR {mode}: processes {survivors:?} from worker/descendant {pids:?} survived cancellation"
    );
    println!(
        "OCR {mode}: processes {pids:?} absent after cancellation; preflight observation {observation_time:?}, cancellation {cancellation_time:?}"
    );
    let scratch = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    assert!(
        scratch
            .iter()
            .all(|entry| entry.path().extension().is_none_or(|ext| ext != "png"))
    );
    Ok(())
}
