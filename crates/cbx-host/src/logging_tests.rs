use std::cell::Cell;

use super::*;

thread_local! {
    static TEST_DAY_OFFSET: Cell<i64> = const { Cell::new(20_430) };
    static TEST_CLOCK_MS: Cell<u64> = const { Cell::new(1_000) };
}

fn set_test_day(day: i64) {
    TEST_DAY_OFFSET.with(|cell| cell.set(day));
}

fn fake_day_clock() -> (i64, String) {
    let day = TEST_DAY_OFFSET.with(Cell::get);
    let (y, m, d) = civil_date_from_days(day);
    (day, format!("{y:04}-{m:02}-{d:02}"))
}

fn set_test_clock_ms(ms: u64) {
    TEST_CLOCK_MS.with(|cell| cell.set(ms));
}

fn fake_millis_clock() -> u64 {
    TEST_CLOCK_MS.with(Cell::get)
}

fn make_temp_logs_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cbx_log_{label}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::create_dir_all(&dir);
    dir
}

fn total_dir_bytes(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| fs::metadata(e.path()).ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .fold(0u64, u64::saturating_add)
}

#[test]
fn counterexample_evicts_oversized_legacy_logs_even_when_file_count_is_below_seven() {
    let dir = make_temp_logs_dir("legacy_oversized_under_seven");
    let budget = LogDiskBudget {
        max_bytes_per_day: 256,
        max_total_bytes: 768,
        max_retained_days: 7,
        max_crash_log_bytes: 128,
    };

    // Reproduces the exact 6-file (< 7) failure shape: 3 runaway legacy daily logs plus 3 normal logs.
    assert!(fs::write(dir.join("clipboardx.log.2026-12-06"), vec![b'A'; 4096]).is_ok());
    assert!(fs::write(dir.join("clipboardx.log.2026-12-07"), vec![b'B'; 3072]).is_ok());
    assert!(fs::write(dir.join("clipboardx.log.2026-12-08"), vec![b'C'; 2048]).is_ok());
    assert!(fs::write(dir.join("clipboardx.log.2026-12-09"), b"INFO small-09\n").is_ok());
    assert!(fs::write(dir.join("clipboardx.log.2026-12-10"), b"INFO small-10\n").is_ok());
    assert!(fs::write(dir.join("clipboardx.log.2026-12-11"), b"INFO small-11\n").is_ok());
    assert!(fs::write(dir.join("clipboardx-crash.log"), vec![b'X'; 512]).is_ok());

    let reclaimed = enforce_logs_dir_budget(&dir, Some("clipboardx.log.2026-12-11"), budget);
    assert!(reclaimed >= 4096 + 3072 + 2048);

    assert!(!dir.join("clipboardx.log.2026-12-06").exists());
    assert!(!dir.join("clipboardx.log.2026-12-07").exists());
    assert!(!dir.join("clipboardx.log.2026-12-08").exists());
    assert!(dir.join("clipboardx.log.2026-12-09").exists());
    assert!(dir.join("clipboardx.log.2026-12-10").exists());
    assert!(dir.join("clipboardx.log.2026-12-11").exists());
    assert!(
        fs::metadata(dir.join("clipboardx-crash.log"))
            .map(|m| m.len() <= budget.max_crash_log_bytes)
            .unwrap_or(false)
    );
    assert!(total_dir_bytes(&dir) <= budget.max_total_bytes);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn counterexample_upgrade_from_legacy_log_storm_reclaims_all_oversized_files_on_first_boot() {
    let dir = make_temp_logs_dir("legacy_14day_storm");
    let budget = LogDiskBudget {
        max_bytes_per_day: 256,
        max_total_bytes: 1024,
        max_retained_days: 7,
        max_crash_log_bytes: 128,
    };
    let today_day = 20_550;
    set_test_day(today_day);

    // Seed 13 oversized historical daily logs, an oversized today daemon log, and an oversized
    // today UI worker log to mirror upgrading from an unbounded legacy installation.
    for offset in 1..=13 {
        let (y, m, d) = civil_date_from_days(today_day - offset);
        let name = format!("clipboardx.log.{y:04}-{m:02}-{d:02}");
        assert!(fs::write(dir.join(name), vec![b'H'; 4096]).is_ok());
    }
    let (_, today_tag) = fake_day_clock();
    let today_daemon = dir.join(format!("clipboardx.log.{today_tag}"));
    let today_ui = dir.join(format!("clipboardx-ui.log.{today_tag}"));
    assert!(fs::write(&today_daemon, vec![b'D'; 4096]).is_ok());
    assert!(fs::write(&today_ui, vec![b'U'; 4096]).is_ok());

    let log_opt = DiskBoundedRollingLog::open_with_options(
        &dir,
        LOG_FILENAME_PREFIX,
        true,
        budget,
        fake_day_clock,
    );
    assert!(log_opt.is_some());

    // All 13 historical oversized logs must be deleted immediately on first boot.
    for offset in 1..=13 {
        let (y, m, d) = civil_date_from_days(today_day - offset);
        let name = format!("clipboardx.log.{y:04}-{m:02}-{d:02}");
        assert!(
            !dir.join(&name).exists(),
            "oversized legacy log {name} must be removed on boot"
        );
    }

    // Both today's daemon log and today's oversized UI worker log must be reset within budget.
    let daemon_text = fs::read_to_string(&today_daemon).unwrap_or_default();
    let ui_text = fs::read_to_string(&today_ui).unwrap_or_default();
    assert!(daemon_text.contains("previous oversized log file was reset"));
    assert!(ui_text.contains("previous oversized log file was reset"));
    assert!(total_dir_bytes(&dir) <= budget.max_total_bytes);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn disk_bounded_rolling_log_enforces_per_day_cap_across_restarts_and_resets_next_day() {
    let dir = make_temp_logs_dir("restart_and_midnight");
    let budget = LogDiskBudget {
        max_bytes_per_day: 128,
        max_total_bytes: 384,
        max_retained_days: 3,
        max_crash_log_bytes: 128,
    };
    let base_day = 20_432;
    set_test_day(base_day);
    let (_, day0_tag) = fake_day_clock();
    let day0_path = dir.join(format!("clipboardx.log.{day0_tag}"));

    // Pre-seed today's log with a runaway oversized file; opening must reset it cleanly.
    assert!(fs::write(&day0_path, vec![b'Z'; 2048]).is_ok());

    // Simulate 5 restarts on the same day, each attempting to flood 100 bytes.
    for restart_idx in 0..5 {
        let log_opt = DiskBoundedRollingLog::open(&dir, budget, fake_day_clock);
        assert!(
            log_opt.is_some(),
            "expected DiskBoundedRollingLog::open to succeed"
        );
        if let Some(mut log) = log_opt {
            let line = format!("restart-{restart_idx}-payload-012345678901234567890123456789\n");
            for _ in 0..4 {
                assert!(log.write_all(line.as_bytes()).is_ok());
            }
            assert!(log.flush().is_ok());
        }
    }

    let day0_len = fs::metadata(&day0_path)
        .map(|m| m.len())
        .unwrap_or(u64::MAX);
    assert!(
        day0_len <= budget.max_bytes_per_day + LOG_TRUNCATED_NOTICE.len() as u64,
        "same-day restarts must never exceed per-day cap: len={day0_len}"
    );
    let day0_content = fs::read_to_string(&day0_path).unwrap_or_default();
    assert!(day0_content.contains("previous oversized log file was reset"));
    assert_eq!(
        day0_content.matches("daily log size limit reached").count(),
        1
    );

    // Advance clock across 5 UTC days on a single live writer: each new day resets its quota,
    // and directory retention + total byte ceilings remain strictly satisfied.
    let live_opt = DiskBoundedRollingLog::open(&dir, budget, fake_day_clock);
    assert!(
        live_opt.is_some(),
        "expected live DiskBoundedRollingLog::open to succeed"
    );
    if let Some(mut live) = live_opt {
        for offset in 1..=5 {
            set_test_day(base_day + offset);
            let msg = format!("INFO day-offset-{offset}\n");
            assert!(live.write_all(msg.as_bytes()).is_ok());
            assert!(live.flush().is_ok());

            let daily_count = fs::read_dir(&dir)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_str().is_some_and(is_daily_log_filename))
                .count();
            assert!(
                daily_count <= budget.max_retained_days,
                "retained daily logs {daily_count} exceeded {}",
                budget.max_retained_days
            );
            assert!(
                total_dir_bytes(&dir) <= budget.max_total_bytes + LOG_TRUNCATED_NOTICE.len() as u64
            );
        }
    }

    let (_, last_tag) = fake_day_clock();
    let last_content =
        fs::read_to_string(dir.join(format!("clipboardx.log.{last_tag}"))).unwrap_or_default();
    assert!(
        last_content.contains("INFO day-offset-5"),
        "crossing UTC midnight must restore logging after prior day truncation"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn property_budget_invariants_hold_across_mixed_restarts_days_and_legacy_files() {
    let dir = make_temp_logs_dir("property_budget");
    let budgets = [
        LogDiskBudget {
            max_bytes_per_day: 200,
            max_total_bytes: 500,
            max_retained_days: 3,
            max_crash_log_bytes: 120,
        },
        LogDiskBudget {
            max_bytes_per_day: 300,
            max_total_bytes: 300,
            max_retained_days: 2,
            max_crash_log_bytes: 100,
        },
    ];

    for (case_idx, budget) in budgets.into_iter().enumerate() {
        let sub = dir.join(format!("case_{case_idx}"));
        assert!(fs::create_dir_all(&sub).is_ok());
        // Seed legacy undated log and oversized historical daily log.
        assert!(fs::write(sub.join("clipboardx.log"), vec![b'L'; 1024]).is_ok());
        assert!(fs::write(sub.join("clipboardx.log.2025-01-01"), vec![b'H'; 4096]).is_ok());

        let start_day = 20_500 + (case_idx as i64) * 20;
        for step in 0..18 {
            let day = start_day + (step / 3);
            set_test_day(day);
            let log_opt = DiskBoundedRollingLog::open(&sub, budget, fake_day_clock);
            assert!(log_opt.is_some(), "open failed on step {step}");
            if let Some(mut log) = log_opt {
                let chunk_len = ((step as usize * 37) % 140) + 20;
                let payload = vec![b'x'; chunk_len];
                assert!(log.write_all(&payload).is_ok());
                assert!(log.flush().is_ok());
            }

            let total = total_dir_bytes(&sub);
            let notice_margin = LOG_TRUNCATED_NOTICE.len() as u64;
            assert!(
                total <= budget.max_total_bytes + notice_margin,
                "case={case_idx} step={step}: total_bytes={total} exceeded max_total_bytes={}",
                budget.max_total_bytes
            );
        }
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn deduplicating_log_writer_folds_consecutive_identical_events() {
    let mut writer = DeduplicatingLogWriter::new(Vec::<u8>::new());
    assert!(
        writer
            .write_all(b"2026-12-08T01:00:00Z WARN poll failed\n")
            .is_ok()
    );
    assert!(
        writer
            .write_all(b"2026-12-08T01:00:01Z WARN poll failed\n")
            .is_ok()
    );
    assert!(
        writer
            .write_all(b"2026-12-08T01:00:02Z WARN poll failed\n")
            .is_ok()
    );
    assert!(
        writer
            .write_all(b"2026-12-08T01:00:03Z INFO recovered\n")
            .is_ok()
    );
    assert!(writer.flush().is_ok());

    let out = String::from_utf8_lossy(&writer.inner);
    assert_eq!(out.matches("WARN poll failed").count(), 1);
    assert!(out.contains("repeated 2 more time(s)"));
    assert!(out.contains("INFO recovered"));
}

#[test]
fn counterexample_alternating_log_storm_is_rate_limited_within_burst_window() {
    set_test_clock_ms(10_000);
    let mut writer =
        DeduplicatingLogWriter::with_rate_limit(Vec::<u8>::new(), 10_000, 8, fake_millis_clock);

    // Alternating A/B events bypass consecutive-repeat deduplication; burst throttling must cap them.
    for idx in 0..100 {
        let line = if idx % 2 == 0 {
            format!("2026-12-18T00:00:00Z WARN event-A seq={idx}\n")
        } else {
            format!("2026-12-18T00:00:00Z WARN event-B seq={idx}\n")
        };
        assert!(writer.write_all(line.as_bytes()).is_ok());
    }

    // Advance past the burst window: a single summary line is emitted and normal logging resumes.
    set_test_clock_ms(20_000);
    assert!(
        writer
            .write_all(b"2026-12-18T00:00:10Z INFO recovered-next-window\n")
            .is_ok()
    );
    assert!(writer.flush().is_ok());

    let out = String::from_utf8_lossy(&writer.inner);
    let warn_lines = out
        .lines()
        .filter(|line| line.contains("WARN event-"))
        .count();
    assert_eq!(warn_lines, 8);
    assert!(
        out.contains("suppressed 92 event(s)"),
        "expected suppression notice for 92 dropped burst events, got:\n{out}"
    );
    assert!(out.contains("INFO recovered-next-window"));
}

#[test]
fn property_burst_rate_limiter_never_exceeds_window_quota_across_arbitrary_event_patterns() {
    let max_per_window = 16u64;
    let window_ms = 1_000u64;
    set_test_clock_ms(0);
    let mut writer = DeduplicatingLogWriter::with_rate_limit(
        Vec::<u8>::new(),
        window_ms,
        max_per_window,
        fake_millis_clock,
    );

    let mut state = 0x5EED_CAFE_u64;
    for win in 0..6u64 {
        set_test_clock_ms(win * window_ms);
        let start_len = writer.inner.len();
        for step in 0..80u64 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let mode = (state >> 32) % 3;
            let line = match mode {
                0 => "2026-12-18T00:00:00Z WARN same-signature\n".to_owned(),
                1 => format!("2026-12-18T00:00:00Z WARN alt-{}\n", step % 2),
                _ => format!("2026-12-18T00:00:00Z WARN dyn-w{win}-s{step}\n"),
            };
            assert!(writer.write_all(line.as_bytes()).is_ok());
        }
        let window_slice = String::from_utf8_lossy(&writer.inner[start_len..]);
        let payload_lines = window_slice
            .lines()
            .filter(|line| !line.starts_with("[ClipboardX]"))
            .count() as u64;
        assert!(
            payload_lines <= max_per_window,
            "window {win} emitted {payload_lines} payload lines, exceeding quota {max_per_window}"
        );
    }

    assert!(writer.flush().is_ok());
}

#[test]
fn sanitized_panic_record_preserves_static_literals_and_redacts_dynamic_strings() {
    let static_rec = format_sanitized_panic_record(
        1_700_000_000,
        "main",
        Some(("crates/cbx-app/src/main.rs", 42, 9)),
        Some("already borrowed: BorrowMutError"),
        false,
    );
    assert!(static_rec.contains("thread=main"));
    assert!(static_rec.contains("location=crates/cbx-app/src/main.rs:42:9"));
    assert!(static_rec.contains("already borrowed: BorrowMutError"));

    let dynamic_rec = format_sanitized_panic_record(1_700_000_001, "worker", None, None, true);
    assert!(dynamic_rec.contains("location=unknown:0:0"));
    assert!(dynamic_rec.contains("<redacted dynamic panic payload>"));
}

#[test]
fn panic_hook_keeps_dynamic_payload_out_of_stderr_and_crash_log()
-> Result<(), Box<dyn std::error::Error>> {
    const CHILD_LOG_DIR: &str = "CBX_PANIC_HOOK_TEST_LOG_DIR";
    const PRIVATE: &str = "CBX-FAKE-PRIVATE Q0JYLUZBS0UtUFJJVkFURQ==";
    if let Some(dir) = std::env::var_os(CHILD_LOG_DIR) {
        install_sanitized_panic_hook(PathBuf::from(dir));
        std::panic::panic_any(PRIVATE.to_owned());
    }

    for backtrace_mode in ["0", "1"] {
        let dir = make_temp_logs_dir("panic_child");
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "logging::tests::panic_hook_keeps_dynamic_payload_out_of_stderr_and_crash_log",
                "--nocapture",
            ])
            .env(CHILD_LOG_DIR, &dir)
            .env("RUST_BACKTRACE", backtrace_mode)
            .output();
        let crash_log = fs::read_to_string(dir.join(CRASH_LOG_FILENAME));
        fs::remove_dir_all(&dir)?;

        let output = output?;
        assert_eq!(output.status.code(), Some(101));
        let crash_log = crash_log?;
        let stderr = String::from_utf8(output.stderr)?;
        for diagnostic in [&stderr, &crash_log] {
            assert!(!diagnostic.contains("CBX-FAKE-PRIVATE"));
            assert!(!diagnostic.contains("Q0JYLUZBS0UtUFJJVkFURQ"));
            assert!(diagnostic.contains("location="));
            assert!(diagnostic.contains("logging_tests.rs:"));
            assert!(diagnostic.contains("<redacted dynamic panic payload>"));
        }
        assert!(stderr.starts_with(&crash_log));
        assert_eq!(stderr.contains("stack backtrace:"), backtrace_mode == "1");
    }
    Ok(())
}

#[test]
fn rolling_log_sink_creates_daily_log_file() {
    let dir = std::env::temp_dir().join(format!(
        "cbx_log_sink_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let sink = build_rolling_log_sink(&dir);
    assert!(sink.is_some());
    drop(sink);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn redact_home_paths_sanitizes_linux_macos_and_windows_user_directories() {
    assert_eq!(
        redact_home_paths("opening /home/alice/.local/share/clipboardx/history.db"),
        "opening <HOME>/.local/share/clipboardx/history.db"
    );
    assert_eq!(
        redact_home_paths("dir=\"/Users/bob_dev/Library/Application Support/ClipboardX\""),
        "dir=\"<HOME>/Library/Application Support/ClipboardX\""
    );
    assert_eq!(
        redact_home_paths(r"path=C:\Users\Carol\AppData\Local\ClipboardX\logs"),
        r"path=<HOME>\AppData\Local\ClipboardX\logs"
    );
    assert_eq!(
        redact_home_paths("backup=D:/Users/张三/Documents/export.cbx"),
        "backup=<HOME>/Documents/export.cbx"
    );
    assert_eq!(
        redact_home_paths(r#"escaped="C:\\Users\\Eve\\AppData\\Local\\ClipboardX""#),
        r#"escaped="<HOME>\\AppData\\Local\\ClipboardX""#
    );
    // Non-user paths must remain intact.
    assert_eq!(
        redact_home_paths("/opt/home/service/config.toml"),
        "/opt/home/service/config.toml"
    );

    // Writer pipeline redacts across chunked writes and crash panic locations.
    let mut writer = RedactingLogWriter::new(Vec::<u8>::new());
    assert!(writer.write_all(b"WARN path=/Users/").is_ok());
    assert!(writer.write_all(b"alice/Library/Logs\n").is_ok());
    assert!(writer.flush().is_ok());
    assert_eq!(
        String::from_utf8_lossy(&writer.inner),
        "WARN path=<HOME>/Library/Logs\n"
    );

    let crash = format_sanitized_panic_record(
        1_700_000_009,
        "main",
        Some((r"C:\Users\Alice\.cargo\registry\src\lib.rs", 12, 5)),
        Some("static literal panic"),
        false,
    );
    assert!(crash.contains(r"location=<HOME>\.cargo\registry\src\lib.rs:12:5"));
    assert!(!crash.contains("Alice"));
}

#[test]
fn counterexample_default_log_filter_restricts_third_party_noise_while_keeping_app_info_and_warn() {
    let directive = default_log_filter_directive();
    assert!(directive.starts_with("warn,"));
    assert!(directive.contains("clipboardx=info"));
    assert!(directive.contains("zbus::message_stream=error"));
    assert!(directive.contains("zbus::connection=error"));
    assert!(directive.contains("wgpu_core=error"));
    assert!(directive.contains("wgpu_hal=error"));
    assert!(directive.contains("naga=error"));
    assert!(directive.contains("blade_graphics=error"));
    assert!(directive.contains("cosmic_text=error"));

    let filter = build_default_log_filter();
    let rendered = filter.to_string();
    assert!(
        rendered.contains("zbus::message_stream=error"),
        "{rendered}"
    );
    assert!(rendered.contains("zbus::connection=error"), "{rendered}");
    assert!(rendered.contains("wgpu_core=error"), "{rendered}");
}

#[test]
fn property_default_log_filter_parses_cleanly_and_preserves_app_diagnostics() {
    let parsed = EnvFilter::try_new(default_log_filter_directive());
    assert!(
        parsed.is_ok(),
        "default log filter directive must parse cleanly"
    );
    let rendered = build_default_log_filter().to_string();
    // Application crate and binary targets must stay enabled at `info`.
    for app_target in [
        "clipboardx",
        "cbx_app",
        "cbx_host",
        "cbx_domain",
        "cbx_engine",
        "cbx_storage",
        "cbx_ocr",
        "cbx_updater",
        "cbx_sync",
        "cbx_shell_fsm",
        "cbx_ui_primitives",
        "cbx_platform",
        "cbx_platform_shared",
        "cbx_platform_linux",
        "cbx_platform_win",
        "cbx_platform_macos",
    ] {
        assert!(
            rendered.contains(&format!("{app_target}=info")),
            "default filter must enable {app_target}=info: {rendered}"
        );
        assert!(
            !rendered.contains(&format!("{app_target}=error"))
                && !rendered.contains(&format!("{app_target}=off")),
            "default filter must not suppress {app_target}: {rendered}"
        );
    }
}

#[test]
fn property_concurrent_multi_thread_log_writes_never_interleave_or_leak_home_paths() {
    let dir = std::env::temp_dir().join(format!(
        "cbx_log_mt_atomic_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    let guard = build_rolling_log_sink(&dir);
    assert!(guard.is_some());
    let Some(guard) = guard else {
        return;
    };

    let make = SharedMakeWriter(Arc::clone(&guard.0));
    let handles: Vec<_> = (0..8)
        .map(|tid| {
            let mw = make.clone();
            std::thread::spawn(move || {
                for seq in 0..40 {
                    let mut writer = mw.make_writer();
                    let _ = writer.write_all(b"2026-12-16T00:00:00Z INFO ");
                    let _ = writer.write_all(format!("tid={tid} seq={seq} path=").as_bytes());
                    let _ = writer.write_all(b"C:\\Users\\");
                    std::thread::yield_now();
                    let _ = writer.write_all(format!("SecretUser{tid}").as_bytes());
                    let _ = writer.write_all(b"\\AppData\\Local\\ClipboardX ");
                    let _ = writer.write_all(b"/Users/");
                    std::thread::yield_now();
                    let _ = writer.write_all(format!("MacUser{tid}/Library\n").as_bytes());
                }
            })
        })
        .collect();
    for h in handles {
        assert!(h.join().is_ok());
    }
    drop(guard);

    let (_, today_tag) = current_utc_day_and_tag();
    let content =
        fs::read_to_string(dir.join(format!("clipboardx.log.{today_tag}"))).unwrap_or_default();
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(
        lines.len(),
        320,
        "all 8x40 concurrent lines must arrive intact"
    );
    for line in &lines {
        assert!(
            !line.contains("SecretUser") && !line.contains("MacUser"),
            "redaction bypassed by multi-thread interleaving: {line}"
        );
        assert!(line.starts_with("2026-12-16T00:00:00Z INFO tid="), "{line}");
        assert!(
            line.contains("<HOME>\\AppData\\Local\\ClipboardX"),
            "{line}"
        );
        assert!(line.contains("<HOME>/Library"), "{line}");
    }

    let _ = fs::remove_dir_all(&dir);
}
