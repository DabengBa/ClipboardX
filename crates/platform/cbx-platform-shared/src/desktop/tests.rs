use std::time::{SystemTime, UNIX_EPOCH};

use proptest::prelude::*;

use super::*;

#[test]
fn single_instance_lock_and_wakeup_roundtrip() -> io::Result<()> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "cbx-plat-desktop-test-{}-{nanos}",
        std::process::id()
    ));
    let lock_path = FileSingleInstanceLock::lock_path_for(&dir, "../alice_01!");
    let first = FileSingleInstanceLock::try_acquire_at(&lock_path)?;
    assert!(first.is_some());
    assert!(FileSingleInstanceLock::try_acquire_at(&lock_path)?.is_none());
    drop(first);
    assert!(FileSingleInstanceLock::try_acquire_at(&lock_path)?.is_some());

    let inbox = FileWakeupInbox::open(&dir)?;
    send_single_instance_wakeup(&dir, SingleInstanceWakeup::Toggle)?;
    assert_eq!(inbox.poll(), Some(SingleInstanceWakeup::Toggle));
    assert_eq!(inbox.poll(), None);
    drop(inbox);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn counterexample_wakeup_file_queue_preserves_back_to_back_paste_slots() -> io::Result<()> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir =
        std::env::temp_dir().join(format!("cbx-wakeup-fifo-ce-{}-{nanos}", std::process::id()));
    let inbox = FileWakeupInbox::open(&dir)?;
    send_single_instance_wakeup(&dir, SingleInstanceWakeup::PasteSlot(1))?;
    send_single_instance_wakeup(&dir, SingleInstanceWakeup::PasteSlot(2))?;

    assert_eq!(
        inbox.poll(),
        Some(SingleInstanceWakeup::PasteSlot(1)),
        "first queued paste-slot must not be clobbered by a second write before polling"
    );
    assert_eq!(inbox.poll(), Some(SingleInstanceWakeup::PasteSlot(2)));
    assert_eq!(inbox.poll(), None);
    drop(inbox);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn property_wakeup_file_queue_delivers_arbitrary_sequences_in_fifo_order() -> io::Result<()> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "cbx-wakeup-fifo-prop-{}-{nanos}",
        std::process::id()
    ));
    let sequences: &[&[SingleInstanceWakeup]] = &[
        &[SingleInstanceWakeup::Wake, SingleInstanceWakeup::Toggle],
        &[
            SingleInstanceWakeup::PasteSlot(9),
            SingleInstanceWakeup::PasteSlot(1),
            SingleInstanceWakeup::Toggle,
            SingleInstanceWakeup::PasteSlot(5),
            SingleInstanceWakeup::Wake,
        ],
        &[
            SingleInstanceWakeup::PasteSlot(1),
            SingleInstanceWakeup::PasteSlot(2),
            SingleInstanceWakeup::PasteSlot(3),
            SingleInstanceWakeup::PasteSlot(4),
        ],
    ];
    for seq in sequences {
        let inbox = FileWakeupInbox::open(&dir)?;
        for &sig in *seq {
            send_single_instance_wakeup(&dir, sig)?;
        }
        let mut drained = Vec::new();
        while let Some(sig) = inbox.poll() {
            drained.push(sig);
        }
        assert_eq!(drained.as_slice(), *seq);
    }
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn autostart_path_handles_appimage_translocation_and_spaces() {
    let current = Path::new("/tmp/.mount_cbx/usr/bin/clipboardx");
    let outer = "/home/u/Apps/ClipboardX.AppImage";
    assert_eq!(
        resolve_autostart_executable_path(OsKind::Linux, current, Some(outer), |_| true)
            .ok()
            .as_deref(),
        Some(Path::new(outer))
    );

    let translocated = Path::new(
        "/private/var/folders/xx/AppTranslocation/UUID/d/ClipboardX.app/Contents/MacOS/clipboardx",
    );
    assert!(
        resolve_autostart_executable_path(OsKind::MacOs, translocated, None, |_| false).is_err()
    );

    assert_eq!(
        format_autostart_app_path(
            OsKind::Windows,
            Path::new(r"C:\Program Files\CBX\clipboardx.exe")
        ),
        r#""C:\Program Files\CBX\clipboardx.exe""#
    );
    assert_eq!(
        format_autostart_app_path(
            OsKind::MacOs,
            Path::new("/Applications/My Apps/ClipboardX.app")
        ),
        "/Applications/My Apps/ClipboardX.app"
    );

    assert!(is_windows_startup_approved_bytes(&[]));
    assert!(is_windows_startup_approved_bytes(&[0x02, 0, 0, 0]));
    assert!(is_windows_startup_approved_bytes(&[0x06, 0, 0, 0]));
    assert!(!is_windows_startup_approved_bytes(&[0x03, 0, 0, 0]));
    assert!(!is_windows_startup_approved_bytes(&[0x01, 0, 0, 0]));
}

#[test]
fn counterexample_explorer_disabled_hotkeys_preserves_other_keys_and_deletes_when_empty() {
    assert!(!is_explorer_win_v_disabled_in_value(None));
    assert!(!is_explorer_win_v_disabled_in_value(Some("")));
    assert!(!is_explorer_win_v_disabled_in_value(Some("SC")));
    assert!(is_explorer_win_v_disabled_in_value(Some("v")));
    assert!(is_explorer_win_v_disabled_in_value(Some("scV")));

    assert_eq!(
        update_explorer_disabled_hotkeys_value(None, true),
        Some("V".to_owned())
    );
    assert_eq!(update_explorer_disabled_hotkeys_value(None, false), None);
    assert_eq!(
        update_explorer_disabled_hotkeys_value(Some("V"), false),
        None
    );
    assert_eq!(
        update_explorer_disabled_hotkeys_value(Some("vV \t\r\n\0"), false),
        None
    );

    // Counterexample: user previously disabled Win+S and Win+C; toggling Win+V on and off
    // must never clobber existing 'S' and 'C' entries.
    assert_eq!(
        update_explorer_disabled_hotkeys_value(Some("SC"), true),
        Some("SCV".to_owned())
    );
    assert_eq!(
        update_explorer_disabled_hotkeys_value(Some("SCV"), false),
        Some("SC".to_owned())
    );
    assert_eq!(
        update_explorer_disabled_hotkeys_value(Some(" s c v S "), false),
        Some("SC".to_owned())
    );
}

/// Reference two-layer Freedesktop Desktop Entry `Exec=` single-argument decoder:
/// 1. Key File string value unescaping (`\\`, `\s`, `\n`, `\t`, `\r`);
/// 2. `Exec=` argument unquoting (`\"`, `\$`, `` \` ``, `\\`) and `%%` -> `%` unescaping.
fn decode_desktop_entry_single_exec_arg(encoded: &str) -> Result<String, String> {
    // Layer 1: Key File string value unescaping.
    let mut keyfile_decoded = String::with_capacity(encoded.len());
    let mut chars = encoded.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => keyfile_decoded.push('\\'),
                Some('s') => keyfile_decoded.push(' '),
                Some('n') => keyfile_decoded.push('\n'),
                Some('t') => keyfile_decoded.push('\t'),
                Some('r') => keyfile_decoded.push('\r'),
                Some(other) => {
                    return Err(format!("invalid Key File escape sequence `\\{other}`"));
                }
                None => return Err("dangling backslash in Key File string".to_owned()),
            }
        } else {
            keyfile_decoded.push(ch);
        }
    }

    // Layer 2: Exec argument unquoting and `%%` field-code expansion.
    let mut exec_decoded = String::with_capacity(keyfile_decoded.len());
    let mut in_quotes = false;
    let mut exec_chars = keyfile_decoded.chars();
    while let Some(ch) = exec_chars.next() {
        if in_quotes {
            match ch {
                '"' => in_quotes = false,
                '\\' => match exec_chars.next() {
                    Some(esc @ ('"' | '`' | '$' | '\\')) => exec_decoded.push(esc),
                    Some(other) => {
                        return Err(format!("invalid quoted Exec escape `\\{other}`"));
                    }
                    None => return Err("dangling backslash inside quoted Exec arg".to_owned()),
                },
                '%' => match exec_chars.next() {
                    Some('%') => exec_decoded.push('%'),
                    Some(other) => {
                        return Err(format!("unescaped Exec field code `%{other}`"));
                    }
                    None => return Err("dangling `%` inside quoted Exec arg".to_owned()),
                },
                other => exec_decoded.push(other),
            }
        } else {
            match ch {
                '"' => in_quotes = true,
                ' ' | '\t' => {
                    return Err("unquoted whitespace split Exec argument".to_owned());
                }
                '%' => match exec_chars.next() {
                    Some('%') => exec_decoded.push('%'),
                    Some(other) => {
                        return Err(format!("unescaped Exec field code `%{other}`"));
                    }
                    None => return Err("dangling `%` in Exec arg".to_owned()),
                },
                other => exec_decoded.push(other),
            }
        }
    }
    if in_quotes {
        return Err("unterminated double quote in Exec arg".to_owned());
    }
    Ok(exec_decoded)
}

#[test]
fn counterexample_linux_autostart_passes_raw_path_and_desktop_entry_uses_two_layer_escaping() {
    // 1. `auto-launch 0.6.1` already runs `quote_xdg_exec_argument` on Linux `app_path`.
    //    Passing pre-quoted or `%%`-escaped text would double-escape into `Exec="\"...\""`
    //    or `%%%%` and break Linux autostart with ENOENT.
    let spaced_and_percent = Path::new("/home/alice/My Apps (v2)/ClipboardX_100%#1.AppImage");
    assert_eq!(
        format_autostart_app_path(OsKind::Linux, spaced_and_percent),
        "/home/alice/My Apps (v2)/ClipboardX_100%#1.AppImage"
    );
    assert!(validate_autostart_executable_path(Path::new("/tmp/evil\nExec=sh")).is_err());
    assert!(validate_autostart_executable_path(Path::new("")).is_err());
    assert!(validate_autostart_executable_path(spaced_and_percent).is_ok());

    // 2. Direct `.desktop` file rendering (`format_freedesktop_desktop_exec_arg`) must escape
    //    both the Key File string layer and the Exec quoting layer so `gio`/systemd launch
    //    decodes back to the exact original path.
    let tricky = Path::new(r#"/opt/My Apps/a"b\c$d`e 100%.AppImage"#);
    let encoded = format_freedesktop_desktop_exec_arg(tricky);
    assert_eq!(
        encoded.as_deref(),
        Some(r#""/opt/My Apps/a\\"b\\\\c\\$d\\`e 100%%.AppImage""#)
    );
    assert_eq!(
        decode_desktop_entry_single_exec_arg(encoded.as_deref().unwrap_or_default()),
        Ok(tricky.to_string_lossy().into_owned())
    );
    assert_eq!(
        format_freedesktop_desktop_exec_arg(Path::new("/tmp/evil\nExec=sh")),
        None
    );
}

proptest! {
    #[test]
    fn property_desktop_entry_exec_arg_roundtrips_through_two_layer_keyfile_and_exec_decode(
        seg_a in "[a-zA-Z0-9._%()#&=+ -]{1,12}",
        seg_b in "[a-zA-Z0-9._%\"$`\\\\ -]{1,12}",
    ) {
        let raw = format!("/opt/{seg_a}/{seg_b}/clipboardx");
        let formatted = format_freedesktop_desktop_exec_arg(Path::new(&raw));
        prop_assert!(formatted.is_some());
        if let Some(encoded) = formatted {
            prop_assert!(!encoded.chars().any(char::is_control));
            prop_assert_eq!(
                decode_desktop_entry_single_exec_arg(&encoded),
                Ok(raw.clone())
            );
        }
        // Linux `format_autostart_app_path` must preserve the raw path without pre-escaping
        // so `auto-launch 0.6.1` never double-quotes or quadruple-escapes `%`.
        prop_assert_eq!(format_autostart_app_path(OsKind::Linux, Path::new(&raw)), raw);
    }
    #[test]
    fn explorer_disabled_hotkeys_update_is_idempotent(
        existing in proptest::option::of("[A-Za-z0-9 \\t\\r\\n]{0,24}"),
        disable_v in any::<bool>(),
    ) {
        let once = update_explorer_disabled_hotkeys_value(existing.as_deref(), disable_v);
        let twice = update_explorer_disabled_hotkeys_value(once.as_deref(), disable_v);
        prop_assert_eq!(&once, &twice);
        prop_assert_eq!(
            is_explorer_win_v_disabled_in_value(once.as_deref()),
            disable_v
        );
    }

    #[test]
    fn explorer_disabled_hotkeys_preserves_all_non_v_letters_and_strips_v_on_disable(
        raw in "[A-Za-z0-9 \\t\\r\\n]{0,32}",
        disable_v in any::<bool>(),
    ) {
        let mut expected_non_v: Vec<char> = Vec::new();
        for ch in raw.chars() {
            if ch.is_control() || ch.is_whitespace() || ch.eq_ignore_ascii_case(&'V') {
                continue;
            }
            let upper = ch.to_ascii_uppercase();
            if !expected_non_v.contains(&upper) {
                expected_non_v.push(upper);
            }
        }

        let updated = update_explorer_disabled_hotkeys_value(Some(&raw), disable_v);
        if !disable_v {
            if expected_non_v.is_empty() {
                prop_assert_eq!(updated, None);
            } else {
                let expected_str: String = expected_non_v.iter().collect();
                prop_assert_eq!(updated.as_deref(), Some(expected_str.as_str()));
                prop_assert!(!is_explorer_win_v_disabled_in_value(updated.as_deref()));
            }
        } else {
            let text = updated.unwrap_or_default();
            prop_assert!(text.chars().any(|c| c == 'V'));
            for ch in &expected_non_v {
                prop_assert!(text.contains(*ch));
            }
            let actual_non_v: Vec<char> = text.chars().filter(|&c| c != 'V').collect();
            prop_assert_eq!(actual_non_v, expected_non_v);
        }
    }
}

#[test]
fn counterexample_autostart_targets_running_binary_or_outer_appimage() {
    // A stale sibling from an older install never redirects the autostart entry.
    let linux_ui = Path::new("/usr/bin/clipboardx");
    assert_eq!(
        resolve_autostart_executable_path(OsKind::Linux, linux_ui, None, |_| true).ok(),
        Some(linux_ui.to_path_buf())
    );

    // Linux AppImage takes priority over inner FUSE binaries.
    let appimage_outer = Path::new("/home/user/Apps/ClipboardX.AppImage");
    assert_eq!(
        resolve_autostart_executable_path(
            OsKind::Linux,
            Path::new("/tmp/.mount_xyz/usr/bin/clipboardx"),
            Some("/home/user/Apps/ClipboardX.AppImage"),
            |p| p == appimage_outer
        )
        .ok(),
        Some(appimage_outer.to_path_buf())
    );

    let mac_exe = Path::new("/Applications/ClipboardX.app/Contents/MacOS/ClipboardX");
    assert_eq!(
        resolve_autostart_executable_path(OsKind::MacOs, mac_exe, None, |_| true).ok(),
        Some(mac_exe.to_path_buf())
    );
}

#[test]
fn counterexample_empty_or_truncated_wakeup_file_never_misclassifies_as_wake() {
    assert_eq!(parse_wakeup_payload(""), None);
    assert_eq!(parse_wakeup_payload("   \r\n"), None);
    assert_eq!(parse_wakeup_payload("\u{FEFF}"), None);
    assert_eq!(
        parse_wakeup_payload("toggle"),
        Some(SingleInstanceWakeup::Toggle)
    );
    assert_eq!(
        parse_wakeup_payload("wake"),
        Some(SingleInstanceWakeup::Wake)
    );
}

#[test]
fn counterexample_macos_single_instance_lock_is_invariant_across_launchd_finder_and_terminal_envs()
{
    let launchd_path = resolve_single_instance_lock_path_with_env(
        OsKind::MacOs,
        |key| match key {
            "HOME" => Some("/Users/alice".to_owned()),
            _ => None,
        },
        Path::new("/tmp"),
    );
    let finder_path = resolve_single_instance_lock_path_with_env(
        OsKind::MacOs,
        |key| match key {
            "HOME" => Some("/Users/alice".to_owned()),
            "USER" => Some("alice".to_owned()),
            _ => None,
        },
        Path::new("/var/folders/aa/bb1234/T"),
    );
    let terminal_path = resolve_single_instance_lock_path_with_env(
        OsKind::MacOs,
        |key| match key {
            "HOME" => Some("/Users/alice".to_owned()),
            "USER" => Some("different-user-var".to_owned()),
            "XDG_RUNTIME_DIR" => Some("/private/tmp/runtime".to_owned()),
            _ => None,
        },
        Path::new("/private/tmp/custom"),
    );

    let expected = PathBuf::from("/Users/alice")
        .join("Library")
        .join("Application Support")
        .join("ClipboardX")
        .join(SINGLE_INSTANCE_LOCK_FILE_NAME);
    assert_eq!(launchd_path, expected);
    assert_eq!(finder_path, expected);
    assert_eq!(terminal_path, expected);
}

#[test]
fn property_single_instance_lock_path_is_deterministic_and_scoped_across_os_envs() {
    // macOS must remain immune to TMPDIR, USER, and XDG_RUNTIME_DIR variations whenever HOME is set.
    for home in ["/Users/alice", "/Users/bob_dev"] {
        let expected = PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("ClipboardX")
            .join(SINGLE_INSTANCE_LOCK_FILE_NAME);
        for (user, tmp, xdg) in [
            (None, "/tmp", None),
            (Some("alice"), "/var/folders/1/2/T", None),
            (Some("other"), "/private/tmp", Some("/run/user/501")),
        ] {
            let resolved = resolve_single_instance_lock_path_with_env(
                OsKind::MacOs,
                |key| match key {
                    "HOME" => Some(home.to_owned()),
                    "USER" => user.map(str::to_owned),
                    "XDG_RUNTIME_DIR" => xdg.map(str::to_owned),
                    _ => None,
                },
                Path::new(tmp),
            );
            assert_eq!(resolved, expected);
        }
    }

    // Linux uses XDG_RUNTIME_DIR first, then XDG_CACHE_HOME / HOME/.cache, never drifting on temp_dir.
    let linux_xdg = resolve_single_instance_lock_path_with_env(
        OsKind::Linux,
        |key| match key {
            "XDG_RUNTIME_DIR" => Some("/run/user/1000".to_owned()),
            "HOME" => Some("/home/alice".to_owned()),
            "USER" => Some("alice".to_owned()),
            _ => None,
        },
        Path::new("/tmp"),
    );
    assert_eq!(
        linux_xdg,
        PathBuf::from("/run/user/1000").join("clipboardx-instance-alice.lock")
    );

    let linux_no_runtime = resolve_single_instance_lock_path_with_env(
        OsKind::Linux,
        |key| match key {
            "HOME" => Some("/home/alice".to_owned()),
            _ => None,
        },
        Path::new("/tmp/other-session"),
    );
    assert_eq!(
        linux_no_runtime,
        PathBuf::from("/home/alice")
            .join(".cache")
            .join("clipboardx")
            .join(SINGLE_INSTANCE_LOCK_FILE_NAME)
    );

    // Windows fallback anchors under LOCALAPPDATA when available.
    let win_local = resolve_single_instance_lock_path_with_env(
        OsKind::Windows,
        |key| match key {
            "LOCALAPPDATA" => Some(r"C:\Users\alice\AppData\Local".to_owned()),
            _ => None,
        },
        Path::new(r"C:\Windows\Temp"),
    );
    assert_eq!(
        win_local,
        PathBuf::from(r"C:\Users\alice\AppData\Local")
            .join("ClipboardX")
            .join(SINGLE_INSTANCE_LOCK_FILE_NAME)
    );
}

#[test]
fn counterexample_single_instance_lock_surfaces_io_error_instead_of_reporting_busy()
-> io::Result<()> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("cbx-si-lock-io-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir)?;
    // A directory at the lock path makes opening the lock file fail with an OS I/O error rather
    // than "would block"; the API must surface Err, never Ok(None) (busy).
    let blocked_path = dir.join("clipboardx-instance-user.lock");
    fs::create_dir(&blocked_path)?;
    let err = FileSingleInstanceLock::try_acquire_at(&blocked_path)
        .expect_err("opening a directory as the lock file must surface an I/O error");
    assert!(
        matches!(
            err.kind(),
            io::ErrorKind::IsADirectory | io::ErrorKind::Other | io::ErrorKind::PermissionDenied
        ),
        "unexpected error kind: {:?}",
        err.kind()
    );

    // Missing parent directories are created automatically for a valid lock path.
    let nested = dir.join("nested").join("deeper").join("lock.file");
    let acquired = FileSingleInstanceLock::try_acquire_at(&nested)?
        .expect("valid nested lock path must be acquired");
    drop(acquired);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn explicit_data_dir_uses_last_non_empty_argument_then_env() {
    let args = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let no_env = |_: &str| None;
    let env = |key: &str| (key == "CLIPBOARDX_DATA_DIR").then(|| "/env/dir".to_owned());

    assert_eq!(explicit_data_dir_from(&args(&[]), no_env), None);
    assert_eq!(
        explicit_data_dir_from(&args(&["--background"]), env).as_deref(),
        Some("/env/dir")
    );
    assert_eq!(
        explicit_data_dir_from(&args(&["--data-dir", "/a", "--data-dir=/b"]), env).as_deref(),
        Some("/b")
    );
    assert_eq!(
        explicit_data_dir_from(&args(&["--data-dir=/a", "--data-dir", "  "]), no_env).as_deref(),
        Some("/a")
    );
    assert_eq!(explicit_data_dir_from(&args(&["--data-dir"]), no_env), None);
    let blank_env = |_: &str| Some("   ".to_owned());
    assert_eq!(explicit_data_dir_from(&args(&[]), blank_env), None);
}

#[test]
fn data_dir_hash_folds_case_and_separators_only_on_windows() {
    let win = |d| data_dir_instance_hash(OsKind::Windows, d);
    assert_eq!(
        win(r"D:\Portable\ClipboardX"),
        win("d:/portable/clipboardx")
    );
    assert_ne!(
        win(r"D:\Portable\ClipboardX"),
        win(r"E:\Portable\ClipboardX")
    );
    for os in [OsKind::Linux, OsKind::MacOs] {
        assert_ne!(
            data_dir_instance_hash(os, "/home/a/Data"),
            data_dir_instance_hash(os, "/home/a/data")
        );
    }
}

#[test]
fn counterexample_explicit_data_dir_instances_never_share_the_default_lock_file() -> io::Result<()>
{
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let base = std::env::temp_dir().join(format!("cbx-lock-dirs-{}-{nanos}", std::process::id()));
    let default_path = base.join(SINGLE_INSTANCE_LOCK_FILE_NAME);
    let a = lock_path_for_data_dir(
        &default_path,
        data_dir_instance_hash(OsKind::Linux, "/data/a"),
    );
    let b = lock_path_for_data_dir(
        &default_path,
        data_dir_instance_hash(OsKind::Linux, "/data/b"),
    );
    assert_eq!(a.parent(), default_path.parent());
    assert_ne!(a, default_path);
    assert_ne!(a, b);

    let default_lock = FileSingleInstanceLock::try_acquire_at(&default_path)?;
    assert!(default_lock.is_some());
    let a_lock = FileSingleInstanceLock::try_acquire_at(&a)?;
    assert!(
        a_lock.is_some(),
        "explicit data-dir instance must not collide with the default one"
    );
    assert!(FileSingleInstanceLock::try_acquire_at(&a)?.is_none());
    drop((default_lock, a_lock));
    let _ = fs::remove_dir_all(&base);
    Ok(())
}

#[cfg(windows)]
#[test]
fn windows_nonexistent_data_dir_matches_extended_canonical_path() {
    let win_before = normalize_explicit_data_dir_with(
        OsKind::Windows,
        r"C:\tmp\cbx-new\",
        |p| {
            if p == Path::new(r"C:\tmp") {
                Ok(PathBuf::from(r"\\?\C:\tmp"))
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "not created yet"))
            }
        },
        || Ok(PathBuf::from(r"C:\work")),
    );
    let win_after = normalize_explicit_data_dir_with(
        OsKind::Windows,
        r"C:/tmp/cbx-new",
        |_| Ok(PathBuf::from(r"\\?\C:\tmp\cbx-new")),
        || Ok(PathBuf::from(r"C:\work")),
    );
    assert_eq!(
        data_dir_instance_hash(OsKind::Windows, &win_before),
        data_dir_instance_hash(OsKind::Windows, &win_after),
        "Windows extended-length canonicalization must not change the instance hash"
    );
}

#[test]
fn macos_nonexistent_data_dir_matches_canonical_parent_alias() {
    let mac_before = normalize_explicit_data_dir_with(
        OsKind::MacOs,
        "/var/folders/cbx-new/",
        |p| {
            if p == Path::new("/var/folders") {
                Ok(PathBuf::from("/private/var/folders"))
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "not created yet"))
            }
        },
        || Ok(PathBuf::from("/Users/test")),
    );
    let mac_after = normalize_explicit_data_dir_with(
        OsKind::MacOs,
        "/var/folders/cbx-new",
        |_| Ok(PathBuf::from("/private/var/folders/cbx-new")),
        || Ok(PathBuf::from("/Users/test")),
    );
    assert_eq!(
        data_dir_instance_hash(OsKind::MacOs, &mac_before),
        data_dir_instance_hash(OsKind::MacOs, &mac_after),
        "macOS /var -> /private/var symlink resolution must not change the instance hash"
    );
}

#[test]
fn native_nonexistent_data_dir_hashes_identically_before_and_after_creation() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!(
        "cbx-path-normalization-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos())
    ));
    let os = OsKind::from_std_env();
    let raw = root.to_string_lossy();
    let normalize = || {
        normalize_explicit_data_dir_with(
            os,
            &raw,
            |path| fs::canonicalize(path),
            std::env::current_dir,
        )
    };
    assert!(!root.exists());
    let before = normalize();
    fs::create_dir(&root)?;
    let after = normalize();
    fs::remove_dir(root)?;
    assert_eq!(before, after);
    assert_eq!(
        data_dir_instance_hash(os, &before),
        data_dir_instance_hash(os, &after)
    );
    Ok(())
}

#[test]
fn counterexample_linux_autostart_normalizes_legacy_daemon_to_primary_binary() {
    let legacy = Path::new("/opt/clipboardx/clipboardx-daemon");
    let primary = Path::new("/opt/clipboardx/clipboardx");
    assert_eq!(
        resolve_autostart_executable_path(OsKind::Linux, legacy, None, |p| p == primary)
            .ok()
            .as_deref(),
        Some(primary)
    );
}

proptest! {
    #[test]
    fn property_windows_data_dir_hash_ignores_case_slashes_and_extended_prefix(
        seg1 in "[a-zA-Z0-9_-]{1,12}",
        seg2 in "[a-zA-Z0-9_-]{1,12}",
    ) {
        let plain = format!(r"C:\{seg1}\{seg2}");
        let forward = format!("c:/{}/{}/", seg1.to_uppercase(), seg2.to_lowercase());
        let extended = format!(r"\\?\C:\{seg1}\{seg2}\");
        let h_plain = data_dir_instance_hash(OsKind::Windows, &plain);
        prop_assert_eq!(h_plain, data_dir_instance_hash(OsKind::Windows, &forward));
        prop_assert_eq!(h_plain, data_dir_instance_hash(OsKind::Windows, &extended));
    }
}

#[test]
fn wakeup_receiver_rejects_stale_paste_and_corrupt_commands() -> io::Result<()> {
    let dir = std::env::temp_dir().join(format!(
        "cbx-receiver-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos()
    ));
    let first = FileWakeupInbox::open(&dir)?;
    assert!(FileWakeupInbox::open(&dir).is_err());
    send_single_instance_wakeup(&dir, SingleInstanceWakeup::PasteSlot(3))?;
    let stale = first.queue_dir.join(format!("{}late.cmd", first.prefix));
    drop(first);
    assert!(
        matches!(send_single_instance_wakeup(&dir,SingleInstanceWakeup::Toggle),Err(e) if e.kind()==io::ErrorKind::NotConnected)
    );
    let current = FileWakeupInbox::open(&dir)?;
    fs::write(stale, "paste-slot:2")?;
    for payload in [
        "paste-slot:0",
        "paste-slot:10",
        "paste-slot:abc",
        "paste-slot:",
        "tog",
        "bad",
        &format!("{}toggle", " ".repeat(1000)),
    ] {
        fs::write(
            current.queue_dir.join(format!("{}bad.cmd", current.prefix)),
            payload,
        )?;
        assert_eq!(current.poll(), None);
    }
    send_single_instance_wakeup(&dir, SingleInstanceWakeup::Wake)?;
    assert_eq!(current.poll(), Some(SingleInstanceWakeup::Wake));
    drop(current);
    fs::remove_dir_all(dir)
}
