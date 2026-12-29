//! Pure-safe Linux native Wayland [`InputBackend`] and [`DragBackend`] implementations.
//!
//! Integrates cancellable D-Bus XDG Desktop Portal `org.freedesktop.portal.GlobalShortcuts`
//! sessions for Wayland global hotkeys and `org.freedesktop.portal.RemoteDesktop` (`ConnectToEIS` +
//! `0o600` `restore_token`) pure-safe `EIS` keyboard injection for Wayland auto-paste, degrading
//! cleanly with structured [`PlatformError::Unsupported`] diagnostics when unavailable.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cbx_domain::{
    CapabilitySet, ForegroundWindowToken, HotkeyEventKind, InputCapabilitySource,
    MouseTriggerButton, PlatformError, RuntimeCapabilityState, SimulatedKey,
};
use cbx_domain::{NativeDragBadgeVisual, NativeDragData, NativeDragOutcome};
use cbx_platform_shared::{
    DragBackend, GlobalHotkeySlots, HotkeyRegistrationIssue, HotkeyRegistrationIssueCallback,
    HotkeySubscription, InputBackend, OrdinaryPasteDispatch, PasteShortcut,
    validate_global_hotkey_slots,
};

pub use crate::ffi::eis::{
    EIS_HEADER_BYTES, EVDEV_KEY_ENTER, EVDEV_KEY_LEFTCTRL, EVDEV_KEY_LEFTSHIFT, EVDEV_KEY_TAB,
    EVDEV_KEY_V, EisFrame, EisKeyStep, EisKeyboardSession, eis_key_tap_steps, eis_paste_steps,
    encode_eis_frame, read_eis_frame,
};
pub use crate::ffi::portal::{
    PORTAL_APP_ID, PORTAL_HOST_REGISTRY_IFACE, PORTAL_REGISTER_RETRY_DELAYS_AFTER_WRITE,
    PORTAL_REGISTER_RETRY_DELAYS_EXISTING, PORTAL_SHORTCUT_ID_COMPACT, PORTAL_SHORTCUT_ID_PAUSE,
    PORTAL_SHORTCUT_ID_QUEUE, PORTAL_SHORTCUT_ID_TOGGLE, PortalRegisterOutcome,
    default_portal_restore_token_path, desktop_entry_search_paths_from_env,
    ensure_portal_desktop_entry_in, evaluate_portal_bound_shortcuts, format_desktop_entry_exec_arg,
    is_portal_registry_already_registered, is_private_portal_token_mode,
    is_retryable_portal_registry_error, is_valid_portal_app_id, map_portal_shortcut_signal,
    portal_registry_retry_delays, read_portal_restore_token_at, render_portal_desktop_entry,
    resolve_portal_restore_token_path_from_env, resolve_user_desktop_entry_path_from_env,
    run_portal_register_with_retry, sanitize_dbus_sender_token, should_retry_portal_session_once,
    to_xdg_portal_preferred_trigger, write_portal_restore_token_at,
};

const WAYLAND_HOTKEY_LIMITATION_REASON: &str = "Wayland compositor lacks GlobalShortcuts portal support; bind `clipboardx --toggle` in your desktop shortcut settings";

/// Isolated pure-safe Linux native Wayland input and XDG Portal hotkey/EIS backend.
#[derive(Debug, Clone)]
pub struct LinuxWaylandInputBackend {
    toggle_held: Arc<AtomicBool>,
    portal_enabled: bool,
}

impl Default for LinuxWaylandInputBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxWaylandInputBackend {
    pub fn new() -> Self {
        Self {
            toggle_held: Arc::new(AtomicBool::new(false)),
            portal_enabled: true,
        }
    }

    /// Constructs a Wayland input backend with live D-Bus Portal calls disabled (used in
    /// deterministic headless unit tests so host desktop authorization dialogs never pop up).
    pub fn without_portal() -> Self {
        Self {
            toggle_held: Arc::new(AtomicBool::new(false)),
            portal_enabled: false,
        }
    }

    /// Returns whether live XDG Desktop Portal D-Bus integration is enabled for this instance.
    pub const fn is_portal_enabled(&self) -> bool {
        self.portal_enabled
    }
}

/// Isolated pure-safe Linux native Wayland drag-out backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxWaylandDragBackend;

impl LinuxWaylandDragBackend {
    pub const fn new() -> Self {
        Self
    }
}

fn shortcut_for_requested_slot(
    slots: &GlobalHotkeySlots,
    required_slot: Option<HotkeyEventKind>,
) -> String {
    match required_slot {
        Some(HotkeyEventKind::TogglePanelPressed | HotkeyEventKind::TogglePanelReleased) | None => {
            slots.toggle.clone()
        }
        Some(HotkeyEventKind::ToggleCompactPressed) => slots
            .compact
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&slots.toggle)
            .to_owned(),
        Some(HotkeyEventKind::TogglePausePressed) => slots
            .pause
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&slots.toggle)
            .to_owned(),
        Some(HotkeyEventKind::AdvancePasteQueuePressed) => slots
            .queue_paste
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&slots.toggle)
            .to_owned(),
        Some(HotkeyEventKind::QuickPasteSlot(slot)) => slots
            .quick_paste_prefix
            .slot_hotkey_spec(slot)
            .unwrap_or_else(|| slots.toggle.clone()),
    }
}

impl InputBackend for LinuxWaylandInputBackend {
    fn is_hotkey_modifier_held(&self, _hotkey_spec: &str) -> bool {
        self.toggle_held.load(Ordering::Acquire)
    }

    fn is_hotkey_main_key_held(&self, _hotkey_spec: &str) -> bool {
        self.toggle_held.load(Ordering::Acquire)
    }

    fn are_any_modifiers_held(&self) -> bool {
        self.toggle_held.load(Ordering::Acquire)
    }

    fn is_left_mouse_button_down(&self) -> bool {
        false
    }

    fn is_any_mouse_button_down(&self) -> bool {
        false
    }

    fn is_mouse_trigger_button_down(&self, _button: MouseTriggerButton) -> bool {
        false
    }

    fn is_accessibility_trusted(&self) -> bool {
        true
    }

    fn probe_sensitive_input(&self, _target: Option<ForegroundWindowToken>) -> CapabilitySet {
        // Portal access does not provide a verifiable foreground target.
        CapabilitySet::sensitive_input(
            RuntimeCapabilityState::Unsupported,
            InputCapabilitySource::WaylandTargetVerification,
        )
    }

    fn send_native_paste_with_shortcut(
        &self,
        _shortcut: PasteShortcut,
        _target: Option<cbx_domain::ForegroundWindowToken>,
    ) -> Option<Result<(), PlatformError>> {
        // Only the checked ordinary paste path may use a targetless portal session.
        Some(Err(PlatformError::unsupported(
            "Wayland cannot verify a target for native paste",
        )))
    }

    fn send_native_ordinary_paste(
        &self,
        shortcut: PasteShortcut,
        _target: Option<cbx_domain::ForegroundWindowToken>,
        dispatch: &OrdinaryPasteDispatch<'_>,
    ) -> Result<(), PlatformError> {
        #[cfg(target_os = "linux")]
        if self.portal_enabled {
            return crate::ffi::portal_remote_desktop::send_wayland_portal_paste_shortcut(
                shortcut, dispatch,
            );
        }
        let _ = (shortcut, dispatch);
        Err(PlatformError::unsupported(
            "Wayland compositor blocks unauthorized global synthetic paste",
        ))
    }

    fn send_native_key_tap(&self, _key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        Some(Err(PlatformError::unsupported(
            "Wayland cannot verify the target of a synthetic key tap",
        )))
    }

    fn register_global_hotkeys(
        &self,
        slots: &GlobalHotkeySlots,
        required_slot: Option<HotkeyEventKind>,
        on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        validate_global_hotkey_slots(slots)?;

        // Wayland Portal only registers the core shortcuts and deliberately omits expanded
        // `1..=9` quick-paste slots so compositors never bombard the user with 9 extra prompts.
        #[cfg(target_os = "linux")]
        if self.portal_enabled {
            let compact_spec = slots.compact.as_deref().unwrap_or("");
            let pause_spec = slots.pause.as_deref().unwrap_or("");
            let queue_trimmed = slots
                .queue_paste
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match crate::ffi::portal::try_register_portal_hotkeys_with_queue(
                &slots.toggle,
                compact_spec,
                pause_spec,
                queue_trimmed,
                required_slot,
                Arc::clone(&self.toggle_held),
                Arc::clone(&on_issue),
            ) {
                Ok(sub) => return Ok(sub),
                Err(PlatformError::Hotkey(err)) => return Err(PlatformError::Hotkey(err)),
                Err(PlatformError::Unsupported(_)) => {}
                Err(other) => return Err(other),
            }
        }

        let shortcut = shortcut_for_requested_slot(slots, required_slot);
        let reason = WAYLAND_HOTKEY_LIMITATION_REASON.to_owned();
        on_issue(HotkeyRegistrationIssue {
            slot: required_slot,
            shortcut,
            reason: reason.clone(),
        });
        Err(PlatformError::unsupported(reason))
    }
}

impl DragBackend for LinuxWaylandDragBackend {
    fn start_native_drag(&self, _data: &NativeDragData) -> NativeDragOutcome {
        NativeDragOutcome::Unsupported
    }

    fn start_native_drag_with_badge(
        &self,
        _data: &NativeDragData,
        _badge: Option<&NativeDragBadgeVisual>,
    ) -> NativeDragOutcome {
        NativeDragOutcome::Unsupported
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;

    #[test]
    fn portal_trigger_formatting_signal_mapping_and_partial_bind_diagnostics_work() {
        assert_eq!(sanitize_dbus_sender_token(":1.204"), "1_204");
        assert_eq!(
            to_xdg_portal_preferred_trigger("Alt+V"),
            Some("ALT+v".to_owned())
        );
        assert_eq!(
            to_xdg_portal_preferred_trigger("Ctrl+\\"),
            Some("CTRL+backslash".to_owned())
        );
        assert_eq!(
            to_xdg_portal_preferred_trigger("Win+Shift+P"),
            Some("LOGO+SHIFT+p".to_owned())
        );
        assert_eq!(to_xdg_portal_preferred_trigger("Win+L"), None);
        assert_eq!(to_xdg_portal_preferred_trigger("V"), None);

        assert_eq!(
            map_portal_shortcut_signal("toggle_panel", true),
            Some(HotkeyEventKind::TogglePanelPressed)
        );
        assert_eq!(
            map_portal_shortcut_signal("toggle_panel", false),
            Some(HotkeyEventKind::TogglePanelReleased)
        );
        assert_eq!(
            map_portal_shortcut_signal("toggle_compact", true),
            Some(HotkeyEventKind::ToggleCompactPressed)
        );
        assert_eq!(map_portal_shortcut_signal("toggle_compact", false), None);
        assert_eq!(PORTAL_SHORTCUT_ID_QUEUE, "clipboardx-queue-advance");
        assert_eq!(
            map_portal_shortcut_signal(PORTAL_SHORTCUT_ID_QUEUE, true),
            Some(HotkeyEventKind::AdvancePasteQueuePressed)
        );
        assert_eq!(
            map_portal_shortcut_signal(PORTAL_SHORTCUT_ID_QUEUE, false),
            None
        );

        let requested = [
            ("toggle_panel", HotkeyEventKind::TogglePanelPressed, "Alt+V"),
            (
                "toggle_compact",
                HotkeyEventKind::ToggleCompactPressed,
                "Ctrl+\\",
            ),
            (
                "toggle_pause",
                HotkeyEventKind::TogglePausePressed,
                "Ctrl+Alt+P",
            ),
            (
                PORTAL_SHORTCUT_ID_QUEUE,
                HotkeyEventKind::AdvancePasteQueuePressed,
                "Ctrl+Shift+G",
            ),
        ];

        let partial =
            evaluate_portal_bound_shortcuts(&requested, &["toggle_panel", "toggle_compact"], 0);
        assert!(partial.is_ok());
        if let Ok(issues) = partial {
            assert_eq!(issues.len(), 2);
            assert_eq!(issues[0].slot, Some(HotkeyEventKind::TogglePausePressed));
            assert_eq!(issues[0].shortcut, "Ctrl+Alt+P");
            assert_eq!(
                issues[1].slot,
                Some(HotkeyEventKind::AdvancePasteQueuePressed)
            );
            assert_eq!(issues[1].shortcut, "Ctrl+Shift+G");
        }

        let cancelled = evaluate_portal_bound_shortcuts(&requested, &["toggle_panel"], 1);
        assert!(cancelled.is_err());
    }

    #[test]
    fn wayland_input_and_drag_degrade_cleanly_when_portal_is_absent() {
        let input = LinuxWaylandInputBackend::without_portal();
        assert!(!input.is_hotkey_modifier_held("Alt+V"));
        assert!(!input.is_hotkey_main_key_held("Alt+V"));
        assert!(!input.are_any_modifiers_held());
        assert!(!input.is_left_mouse_button_down());
        assert!(!input.is_any_mouse_button_down());
        assert!(!input.is_mouse_trigger_button_down(MouseTriggerButton::MiddleClickHold));
        assert!(input.is_accessibility_trusted());
        assert!(matches!(
            input.send_native_paste(),
            Some(Err(PlatformError::Unsupported(_)))
        ));
        assert!(matches!(
            input.send_native_paste_with_shortcut(PasteShortcut::CtrlShiftV, None),
            Some(Err(PlatformError::Unsupported(_)))
        ));
        assert!(matches!(
            input.send_native_key_tap(SimulatedKey::Tab),
            Some(Err(PlatformError::Unsupported(_)))
        ));

        let issues = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&issues);
        let cb: HotkeyRegistrationIssueCallback = Arc::new(move |issue| {
            if let Ok(mut g) = sink.lock() {
                g.push(issue);
            }
        });

        let reg_res = input.register_global_hotkeys(
            &GlobalHotkeySlots {
                toggle: "Alt+V".to_owned(),
                compact: Some("Ctrl+\\".to_owned()),
                pause: Some("Ctrl+Alt+P".to_owned()),
                queue_paste: None,
                quick_paste_prefix: cbx_domain::QuickPasteHotkeyPrefix::Disabled,
            },
            Some(HotkeyEventKind::ToggleCompactPressed),
            cb,
        );
        assert!(matches!(reg_res, Err(PlatformError::Unsupported(_))));
        let recorded = issues.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].slot,
            Some(HotkeyEventKind::ToggleCompactPressed)
        );
        assert_eq!(recorded[0].shortcut, "Ctrl+\\");

        let dup_queue = input.register_global_hotkeys(
            &GlobalHotkeySlots {
                toggle: "Alt+V".to_owned(),
                compact: Some("Ctrl+\\".to_owned()),
                pause: Some("Ctrl+Alt+P".to_owned()),
                queue_paste: Some("alt+v".to_owned()),
                quick_paste_prefix: cbx_domain::QuickPasteHotkeyPrefix::Disabled,
            },
            Some(HotkeyEventKind::AdvancePasteQueuePressed),
            Arc::new(|_| {}),
        );
        assert!(matches!(dup_queue, Err(PlatformError::Hotkey(_))));

        let queue_issues = Arc::new(Mutex::new(Vec::new()));
        let queue_sink = Arc::clone(&queue_issues);
        let queue_res = input.register_global_hotkeys(
            &GlobalHotkeySlots {
                toggle: "Alt+V".to_owned(),
                compact: Some("Ctrl+\\".to_owned()),
                pause: Some("Ctrl+Alt+P".to_owned()),
                queue_paste: Some("Ctrl+Shift+G".to_owned()),
                quick_paste_prefix: cbx_domain::QuickPasteHotkeyPrefix::Disabled,
            },
            Some(HotkeyEventKind::AdvancePasteQueuePressed),
            Arc::new(move |issue| {
                if let Ok(mut g) = queue_sink.lock() {
                    g.push(issue);
                }
            }),
        );
        assert!(matches!(queue_res, Err(PlatformError::Unsupported(_))));
        let q_rec = queue_issues.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(q_rec.len(), 1);
        assert_eq!(
            q_rec[0].slot,
            Some(HotkeyEventKind::AdvancePasteQueuePressed)
        );
        assert_eq!(q_rec[0].shortcut, "Ctrl+Shift+G");

        let drag = LinuxWaylandDragBackend::new();
        assert_eq!(
            drag.start_native_drag(&NativeDragData::Text("hello".to_owned())),
            NativeDragOutcome::Unsupported
        );
        assert_eq!(
            drag.start_native_drag(&NativeDragData::Files(vec![PathBuf::from("/tmp/a.png")])),
            NativeDragOutcome::Unsupported
        );
    }

    #[test]
    fn portal_restore_token_storage_enforces_xdg_paths_and_strict_0600_mode() -> std::io::Result<()>
    {
        use std::time::{SystemTime, UNIX_EPOCH};

        assert_eq!(
            resolve_portal_restore_token_path_from_env(Some("/var/xdg-data"), Some("/home/alice")),
            Some(
                PathBuf::from("/var/xdg-data")
                    .join("clipboardx")
                    .join("portal_remote_desktop.token")
            )
        );
        assert_eq!(
            resolve_portal_restore_token_path_from_env(Some("  "), Some("/home/alice")),
            Some(
                PathBuf::from("/home/alice")
                    .join(".local")
                    .join("share")
                    .join("clipboardx")
                    .join("portal_remote_desktop.token")
            )
        );
        assert_eq!(resolve_portal_restore_token_path_from_env(None, None), None);

        assert!(is_private_portal_token_mode(0o600));
        assert!(is_private_portal_token_mode(0o400));
        assert!(!is_private_portal_token_mode(0o644));
        assert!(!is_private_portal_token_mode(0o660));

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "cbx-portal-token-test-{}-{nanos}",
            std::process::id()
        ));
        let token_path = dir.join("clipboardx").join("portal_remote_desktop.token");

        write_portal_restore_token_at(&token_path, "  tok-uuid-9876  ")?;
        assert_eq!(
            read_portal_restore_token_at(&token_path),
            Some("tok-uuid-9876".to_owned())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o644))?;
            assert_eq!(read_portal_restore_token_at(&token_path), None);
        }

        write_portal_restore_token_at(&token_path, "")?;
        assert!(!token_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn counterexample_portal_registry_app_id_and_desktop_entry_self_heal_for_bare_tarball()
    -> std::io::Result<()> {
        use std::path::PathBuf;
        use std::time::{SystemTime, UNIX_EPOCH};

        // Bare single-label names like `"clipboardx"` fail `g_dbus_is_name` in
        // `xdg-desktop-portal` 1.18+; `PORTAL_APP_ID` must be a valid reverse-DNS ID and the
        // host-portal D-Bus interface must include the `host.` namespace.
        assert_eq!(
            PORTAL_HOST_REGISTRY_IFACE,
            "org.freedesktop.host.portal.Registry"
        );
        assert!(is_valid_portal_app_id(PORTAL_APP_ID));
        assert!(!is_valid_portal_app_id("clipboardx"));
        assert!(!is_valid_portal_app_id(""));
        assert!(!is_valid_portal_app_id("dev.123.ClipboardX"));
        assert!(!is_valid_portal_app_id("dev.clipboardx."));

        // Verify POSIX colon-delimited XDG_DATA_DIRS search path resolution independently of host
        // filesystem drive letters (Windows CI runners host workspace on D:\ and TEMP on C:\).
        assert_eq!(
            desktop_entry_search_paths_from_env(
                Some("/home/alice/.local/share"),
                None,
                Some("/opt/share:/usr/share"),
            ),
            vec![
                PathBuf::from(
                    "/home/alice/.local/share/applications/dev.clipboardx.ClipboardX.desktop"
                ),
                PathBuf::from("/opt/share/applications/dev.clipboardx.ClipboardX.desktop"),
                PathBuf::from("/usr/share/applications/dev.clipboardx.ClipboardX.desktop"),
            ]
        );
        assert_eq!(
            desktop_entry_search_paths_from_env(None, Some("/home/alice"), None),
            vec![
                PathBuf::from(
                    "/home/alice/.local/share/applications/dev.clipboardx.ClipboardX.desktop"
                ),
                PathBuf::from("/usr/local/share/applications/dev.clipboardx.ClipboardX.desktop"),
                PathBuf::from("/usr/share/applications/dev.clipboardx.ClipboardX.desktop"),
            ]
        );

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "cbx-portal-desktop-test-{}-{nanos}",
            std::process::id()
        ));
        let user_data = root.join("xdg_data_home");
        let sys_data = root.join("sys_share");
        let user_target =
            resolve_user_desktop_entry_path_from_env(user_data.to_str(), None).unwrap_or_default();
        let sys_desktop = sys_data
            .join("applications")
            .join("dev.clipboardx.ClipboardX.desktop");
        let search_paths = vec![user_target.clone(), sys_desktop.clone()];

        // Bare tarball extracted into a path containing spaces and `%` creates a hidden user entry.
        let exec = PathBuf::from("/home/alice/My Apps/ClipboardX 100%/clipboardx");
        assert!(ensure_portal_desktop_entry_in(
            &search_paths,
            &user_target,
            &exec
        )?);
        let content = std::fs::read_to_string(&user_target)?;
        assert!(content.contains("Name=ClipboardX\n"));
        assert!(content.contains(&format!("StartupWMClass={PORTAL_APP_ID}\n")));
        assert!(content.contains("NoDisplay=true\n"));
        assert!(
            content.contains("Exec=\"/home/alice/My Apps/ClipboardX 100%%/clipboardx\"\n"),
            "unexpected desktop Exec line: {content}"
        );

        // Subsequent calls with the same executable path are idempotent.
        assert!(!ensure_portal_desktop_entry_in(
            &search_paths,
            &user_target,
            &exec
        )?);

        // Moving the portable binary or upgrading a versioned AppImage refreshes the managed Exec.
        let moved_exec = PathBuf::from("/home/alice/Apps/ClipboardX-v0.8.5.AppImage");
        assert!(ensure_portal_desktop_entry_in(
            &search_paths,
            &user_target,
            &moved_exec
        )?);
        let refreshed = std::fs::read_to_string(&user_target)?;
        assert!(refreshed.contains("Exec=/home/alice/Apps/ClipboardX-v0.8.5.AppImage\n"));

        // A hand-authored user entry without the managed marker must never be overwritten.
        let custom_entry = "[Desktop Entry]\nName=Custom ClipboardX\nExec=/custom/bin/cbx\n";
        std::fs::write(&user_target, custom_entry)?;
        assert!(!ensure_portal_desktop_entry_in(
            &search_paths,
            &user_target,
            &exec
        )?);
        assert_eq!(std::fs::read_to_string(&user_target)?, custom_entry);

        // If a system package already installed the desktop file, user fallback creation is skipped.
        let _ = std::fs::remove_file(&user_target);
        std::fs::create_dir_all(sys_desktop.parent().unwrap_or(&sys_data))?;
        std::fs::write(&sys_desktop, "[Desktop Entry]\nName=System ClipboardX\n")?;
        assert!(!ensure_portal_desktop_entry_in(
            &search_paths,
            &user_target,
            &exec
        )?);
        assert!(!user_target.exists());

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn property_desktop_entry_exec_formatter_forbids_control_injection_and_escapes_percent() {
        use std::path::Path;

        const FRAGMENTS: &[&str] = &[
            "/opt/clipboardx/bin",
            "My Apps",
            "v1.0%test",
            "quote\"here",
            "back\\slash",
            "dollar$var",
            "tick`cmd`",
            "plain-dir_01",
        ];

        let mut seed: u64 = 0x2026_1211_A099_1337;
        for _ in 0..256 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let a = FRAGMENTS[(seed as usize) % FRAGMENTS.len()];
            let b = FRAGMENTS[((seed >> 8) as usize) % FRAGMENTS.len()];
            let inject_ctrl = (seed & 0x10000) != 0;
            let raw = if inject_ctrl {
                format!("{a}/{b}\nExec=evil")
            } else {
                format!("{a}/{b}/clipboardx")
            };
            let formatted = format_desktop_entry_exec_arg(Path::new(&raw));
            if inject_ctrl {
                assert_eq!(formatted, None);
                assert_eq!(render_portal_desktop_entry(Path::new(&raw)), None);
            } else {
                let exec_arg = formatted.as_deref().unwrap_or_default();
                assert!(!exec_arg.is_empty());
                assert!(!exec_arg.chars().any(char::is_control));
                // Every literal `%` must be doubled to `%%` per Desktop Entry Specification.
                assert_eq!(
                    exec_arg.matches("%%").count(),
                    raw.matches('%').count(),
                    "unescaped percent in {exec_arg}"
                );
                let rendered = render_portal_desktop_entry(Path::new(&raw)).unwrap_or_default();
                assert!(rendered.starts_with("[Desktop Entry]\n"));
                assert!(rendered.contains(&format!("\nStartupWMClass={PORTAL_APP_ID}\n")));
                assert!(rendered.contains("\nNoDisplay=true\n"));
            }
        }
    }

    #[test]
    fn counterexample_wayland_hotkeys_reject_reserved_and_invalid_specs_before_portal() {
        let backend = LinuxWaylandInputBackend::without_portal();
        let issues = Arc::new(Mutex::new(Vec::<HotkeyRegistrationIssue>::new()));
        let make_cb = || {
            let slot = Arc::clone(&issues);
            Arc::new(move |issue: HotkeyRegistrationIssue| {
                if let Ok(mut guard) = slot.lock() {
                    guard.push(issue);
                }
            })
        };

        // System-reserved shortcut (`Win+L`), bare key (`V`), invalid syntax, and reordered
        // alias duplicate must all fail with `PlatformError::Hotkey` consistently with X11/Win/macOS.
        for (toggle, compact, pause, queue) in [
            ("Win+L", "Alt+C", "Alt+P", None),
            ("Alt+V", "V", "Alt+P", None),
            ("Alt+V", "Alt+C", "Ctrl+NotAKey", None),
            ("Alt+V", "Alt+C", "Alt+P", Some("Ctrl+Alt+Delete")),
            ("Ctrl+Alt+V", "Alt+Ctrl+V", "Alt+P", None),
        ] {
            let res = backend.register_global_hotkeys(
                &GlobalHotkeySlots {
                    toggle: toggle.to_owned(),
                    compact: Some(compact.to_owned()),
                    pause: Some(pause.to_owned()),
                    queue_paste: queue.map(str::to_owned),
                    quick_paste_prefix: cbx_domain::QuickPasteHotkeyPrefix::Disabled,
                },
                Some(HotkeyEventKind::TogglePanelPressed),
                make_cb(),
            );
            assert!(
                matches!(res, Err(PlatformError::Hotkey(_))),
                "expected PlatformError::Hotkey for ({toggle}, {compact}, {pause}, {queue:?}), got {:?}",
                res.err()
            );
        }
        assert!(
            issues.lock().map(|g| g.is_empty()).unwrap_or(false),
            "validation failures must abort before emitting unsupported-portal issues"
        );

        // Valid non-conflicting shortcuts pass validation and degrade to `Unsupported` when Portal
        // is disabled, recording a structured diagnostic issue.
        let valid = backend.register_global_hotkeys(
            &GlobalHotkeySlots {
                toggle: "Alt+V".to_owned(),
                compact: Some("Ctrl+Shift+C".to_owned()),
                pause: Some("Ctrl+Shift+P".to_owned()),
                queue_paste: Some("Ctrl+Shift+Q".to_owned()),
                quick_paste_prefix: cbx_domain::QuickPasteHotkeyPrefix::Disabled,
            },
            Some(HotkeyEventKind::TogglePanelPressed),
            make_cb(),
        );
        assert!(matches!(valid, Err(PlatformError::Unsupported(_))));
        assert_eq!(issues.lock().map(|g| g.len()).unwrap_or(0), 1);
    }

    #[test]
    fn property_wayland_hotkey_prevalidation_matches_shared_policy() {
        const POOL: &[&str] = &[
            "Alt+V",
            "Ctrl+Shift+C",
            "Ctrl+Shift+P",
            "Alt+Shift+Q",
            "Win+L",
            "Ctrl+Alt+Delete",
            "V",
            "Alt+BogusKey",
            "Shift+Ctrl+C",
        ];

        let backend = LinuxWaylandInputBackend::without_portal();
        let noop_cb: HotkeyRegistrationIssueCallback = Arc::new(|_| {});
        let mut seed: u64 = 0x2026_1213_0001_55AA;
        for _ in 0..192 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let t = POOL[(seed as usize) % POOL.len()];
            let c = POOL[((seed >> 8) as usize) % POOL.len()];
            let p = POOL[((seed >> 16) as usize) % POOL.len()];
            let q = ((seed >> 24) & 1 == 0).then(|| POOL[((seed >> 25) as usize) % POOL.len()]);

            let slots = GlobalHotkeySlots {
                toggle: t.to_owned(),
                compact: Some(c.to_owned()),
                pause: Some(p.to_owned()),
                queue_paste: q.map(str::to_owned),
                quick_paste_prefix: cbx_domain::QuickPasteHotkeyPrefix::Disabled,
            };
            let shared_ok = validate_global_hotkey_slots(&slots).is_ok();
            let wayland_res = backend.register_global_hotkeys(
                &slots,
                Some(HotkeyEventKind::TogglePanelPressed),
                Arc::clone(&noop_cb),
            );
            if shared_ok {
                assert!(
                    matches!(wayland_res, Err(PlatformError::Unsupported(_))),
                    "valid specs ({t}, {c}, {p}, {q:?}) must reach portal fallback"
                );
            } else {
                assert!(
                    matches!(wayland_res, Err(PlatformError::Hotkey(_))),
                    "invalid/conflicting specs ({t}, {c}, {p}, {q:?}) must fail with Hotkey error"
                );
            }
        }
    }

    #[test]
    fn counterexample_wayland_drag_backend_matches_honest_capability_table() {
        use cbx_domain::{
            CapabilityBlockReason, CapabilityState, ClipboardWatchMode, PlatformCapabilities,
        };

        let drag = LinuxWaylandDragBackend::new();
        for has_xwayland in [false, true] {
            let caps = PlatformCapabilities::linux_wayland(
                has_xwayland,
                ClipboardWatchMode::WaylandDataControlEventStream,
            );
            assert!(!caps.native_drag_out);
            assert_eq!(
                caps.native_drag_state(),
                CapabilityState::Unsupported {
                    reason: CapabilityBlockReason::WaylandDragProtocolUnavailable,
                }
            );
            assert_eq!(
                drag.start_native_drag(&NativeDragData::Text("sample".to_owned())),
                NativeDragOutcome::Unsupported
            );
        }
    }

    #[test]
    fn counterexample_portal_trigger_accepts_standalone_function_keys_matching_shared_policy() {
        // Shared cross-platform hotkey policy permits standalone F1..=F12 across Windows, macOS,
        // and X11; Wayland Portal preferred triggers must accept them consistently while still
        // rejecting bare non-function keys and reserved system shortcuts.
        for fkey in [
            "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
        ] {
            assert_eq!(
                to_xdg_portal_preferred_trigger(fkey),
                Some(fkey.to_owned()),
                "standalone function key {fkey} must be accepted by Wayland Portal trigger"
            );
        }
        assert_eq!(
            to_xdg_portal_preferred_trigger("Ctrl+F8"),
            Some("CTRL+F8".to_owned())
        );
        assert_eq!(to_xdg_portal_preferred_trigger("V"), None);
        assert_eq!(to_xdg_portal_preferred_trigger("Space"), None);
        assert_eq!(to_xdg_portal_preferred_trigger("Escape"), None);
        assert_eq!(to_xdg_portal_preferred_trigger("Ctrl+Escape"), None);
        assert_eq!(to_xdg_portal_preferred_trigger("Win+L"), None);
        assert_eq!(to_xdg_portal_preferred_trigger("Ctrl+Alt+Delete"), None);
    }

    #[test]
    fn property_portal_trigger_aligns_with_shared_hotkey_policy_across_keys_and_modifiers() {
        use cbx_platform_shared::{parse_global_hotkey_spec, validate_hotkey_policy};

        const MODIFIERS: &[&str] = &["", "Ctrl+", "Alt+", "Shift+", "Win+", "Ctrl+Shift+"];
        const KEYS: &[&str] = &[
            "A",
            "V",
            "0",
            "9",
            "F1",
            "F6",
            "F12",
            "Space",
            "Tab",
            "Home",
            "Backslash",
        ];

        for m in MODIFIERS {
            for k in KEYS {
                let spec = format!("{m}{k}");
                let shared_allowed = parse_global_hotkey_spec(&spec)
                    .and_then(|parsed| validate_hotkey_policy(&spec, &parsed))
                    .is_ok();
                let portal_trigger = to_xdg_portal_preferred_trigger(&spec);
                assert_eq!(
                    portal_trigger.is_some(),
                    shared_allowed,
                    "Wayland Portal trigger policy diverged from shared policy for {spec:?}: portal={portal_trigger:?}"
                );
            }
        }
    }

    #[test]
    fn counterexample_portal_wait_watchdog_fires_on_timeout_and_cancels_immediately_on_drop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        use crate::ffi::portal::PortalWaitWatchdog;

        // 1. Early completion: dropping the watchdog cancels it immediately without firing the
        //    timeout callback or waiting for the long deadline.
        let early_fired = Arc::new(AtomicBool::new(false));
        let early_cb = Arc::clone(&early_fired);
        let t0 = Instant::now();
        {
            let guard = PortalWaitWatchdog::arm(Duration::from_secs(5), move || {
                early_cb.store(true, Ordering::Release);
            });
            assert!(!guard.was_timed_out());
        }
        assert!(t0.elapsed() < Duration::from_millis(500));
        assert!(!early_fired.load(Ordering::Acquire));

        // 2. Stalled portal: once the deadline expires, the watchdog fires its interrupt callback
        //    exactly and marks `was_timed_out()`.
        let expired_fired = Arc::new(AtomicBool::new(false));
        let expired_cb = Arc::clone(&expired_fired);
        let guard = PortalWaitWatchdog::arm(Duration::from_millis(25), move || {
            expired_cb.store(true, Ordering::Release);
        });
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !expired_fired.load(Ordering::Acquire) && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(expired_fired.load(Ordering::Acquire));
        assert!(guard.was_timed_out());
        drop(guard);
    }

    #[test]
    fn counterexample_portal_wait_watchdog_runs_timeout_outside_lock_and_disarm_detects_expiry() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::time::Duration;

        use crate::ffi::portal::PortalWaitWatchdog;

        // 1. Timeout callback must execute outside the watchdog state mutex so querying state
        //    never blocks/deadlocks while D-Bus close IPC is in flight, and `disarm()` must
        //    return `false` so callers never return `Ok` on a connection closed by timeout.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = Arc::clone(&calls);
        let mut guard = PortalWaitWatchdog::arm(Duration::from_millis(15), move || {
            calls_bg.fetch_add(1, Ordering::AcqRel);
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_millis(800));
        });
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        // Must acquire the state lock immediately even though `on_timeout` is still blocked!
        let t_query = std::time::Instant::now();
        assert!(guard.was_timed_out());
        assert!(
            t_query.elapsed() < Duration::from_millis(300),
            "was_timed_out() blocked on state lock while on_timeout was running"
        );
        let _ = release_tx.send(());
        assert!(!guard.disarm());
        assert!(!guard.disarm());
        assert_eq!(calls.load(Ordering::Acquire), 1);

        // 2. Clean early disarm returns `true` idempotently and guarantees `on_timeout` never runs.
        let early_calls = Arc::new(AtomicUsize::new(0));
        let early_bg = Arc::clone(&early_calls);
        let mut early = PortalWaitWatchdog::arm(Duration::from_secs(5), move || {
            early_bg.fetch_add(1, Ordering::AcqRel);
        });
        assert!(early.disarm());
        assert!(early.disarm());
        assert!(!early.was_timed_out());
        assert_eq!(early_calls.load(Ordering::Acquire), 0);
    }

    #[test]
    fn property_portal_wait_watchdog_disarm_and_timeout_are_strictly_mutually_exclusive() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use crate::ffi::portal::PortalWaitWatchdog;

        for iter in 0..32u64 {
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_bg = Arc::clone(&calls);
            let timeout_ms = 1 + (iter % 4);
            let mut guard = PortalWaitWatchdog::arm(Duration::from_millis(timeout_ms), move || {
                calls_bg.fetch_add(1, Ordering::AcqRel);
            });
            if iter % 2 == 0 {
                std::thread::sleep(Duration::from_millis(timeout_ms));
            }
            let disarmed = guard.disarm();
            let fired = calls.load(Ordering::Acquire);
            if disarmed {
                assert_eq!(
                    fired, 0,
                    "disarm() returned true yet timeout callback still fired (iter={iter})"
                );
                assert!(!guard.was_timed_out());
            } else {
                assert_eq!(
                    fired, 1,
                    "disarm() returned false yet timeout callback ran {fired} times (iter={iter})"
                );
                assert!(guard.was_timed_out());
            }
        }
    }
}
