use super::*;

#[test]
fn vault_autofill_policy_requires_known_support_and_a_destination() {
    let target = ForegroundWindowToken(5);
    for source in [
        InputCapabilitySource::WindowsInputDesktop,
        InputCapabilitySource::MacOsAccessibility,
        InputCapabilitySource::X11Xtest,
    ] {
        for unsupported in [
            RuntimeCapabilityState::PermissionRequired,
            RuntimeCapabilityState::Denied,
            RuntimeCapabilityState::TemporarilyUnavailable,
            RuntimeCapabilityState::Unsupported,
            RuntimeCapabilityState::Unknown,
            RuntimeCapabilityState::Failed,
        ] {
            let facts = CapabilitySet::sensitive_input(unsupported, source);
            assert_eq!(
                ShellPolicy::vault_autofill(facts, Some(target), true),
                Err(VaultAutofillBlock::InputUnavailable(facts)),
            );
        }

        let facts = CapabilitySet::sensitive_input(RuntimeCapabilityState::Supported, source);
        assert_eq!(
            ShellPolicy::vault_autofill(facts, None, true),
            Err(VaultAutofillBlock::MissingTarget),
        );
        for restore_clipboard in [false, true] {
            assert_eq!(
                ShellPolicy::vault_autofill(facts, Some(target), restore_clipboard),
                Ok(VaultAutofillPlan {
                    target,
                    restore_clipboard
                }),
            );
        }
    }
    for source in [
        InputCapabilitySource::Unprobed,
        InputCapabilitySource::WaylandTargetVerification,
    ] {
        let facts = CapabilitySet::sensitive_input(RuntimeCapabilityState::Supported, source);
        assert_eq!(
            ShellPolicy::vault_autofill(facts, Some(target), false),
            Err(VaultAutofillBlock::InputUnavailable(facts)),
        );
    }
}

#[test]
fn display_session_maps_os_protocol_and_labels() {
    assert_eq!(DisplaySession::WindowsWin32.os_kind(), OsKind::Windows);
    assert_eq!(DisplaySession::MacOsCocoa.os_kind(), OsKind::MacOs);
    assert_eq!(DisplaySession::LinuxX11.os_kind(), OsKind::Linux);
    assert_eq!(
        DisplaySession::LinuxWaylandWithXWayland.os_kind(),
        OsKind::Linux
    );
    assert_eq!(DisplaySession::LinuxWaylandPure.os_kind(), OsKind::Linux);

    assert!(!DisplaySession::WindowsWin32.is_wayland());
    assert!(!DisplaySession::MacOsCocoa.is_wayland());
    assert!(!DisplaySession::LinuxX11.is_wayland());
    assert!(DisplaySession::LinuxWaylandWithXWayland.is_wayland());
    assert!(DisplaySession::LinuxWaylandPure.is_wayland());

    assert!(DisplaySession::LinuxX11.is_x11());
    assert!(!DisplaySession::LinuxWaylandWithXWayland.is_x11());
    assert!(DisplaySession::LinuxX11.has_x11_bridge());
    assert!(DisplaySession::LinuxWaylandWithXWayland.has_x11_bridge());
    assert!(!DisplaySession::LinuxWaylandPure.has_x11_bridge());

    assert_eq!(
        DisplaySession::WindowsWin32.display_label(),
        "Windows Desktop (Win32)"
    );
    assert_eq!(DisplaySession::MacOsCocoa.display_label(), "macOS Cocoa");
    assert_eq!(DisplaySession::LinuxX11.display_label(), "Linux X11");
    assert_eq!(
        DisplaySession::LinuxWaylandWithXWayland.display_label(),
        "Linux Wayland (XWayland)"
    );
    assert_eq!(
        DisplaySession::LinuxWaylandPure.display_label(),
        "Linux Wayland (Pure)"
    );
}

#[test]
fn os_kind_and_watch_and_update_helpers_are_consistent() {
    assert!(OsKind::Windows.is_windows());
    assert!(!OsKind::Windows.is_macos());
    assert!(!OsKind::Windows.is_linux());
    assert_eq!(OsKind::Windows.display_name(), "Windows");

    assert!(OsKind::MacOs.is_macos());
    assert_eq!(OsKind::MacOs.display_name(), "macOS");

    assert!(OsKind::Linux.is_linux());
    assert_eq!(OsKind::Linux.display_name(), "Linux");

    assert!(ClipboardWatchMode::EventDriven.is_available());
    assert!(ClipboardWatchMode::WaylandDataControlEventStream.is_available());
    assert!(ClipboardWatchMode::WaylandGnomeShellBridge.is_available());
    assert!(ClipboardWatchMode::WaylandPortalClipboard.is_available());
    assert!(ClipboardWatchMode::WaylandDataControlPolling.is_available());
    assert!(!ClipboardWatchMode::WaylandCompositorRestricted.is_available());
    assert!(!ClipboardWatchMode::Unavailable.is_available());

    assert!(SelfUpdateStrategy::AtomicBinarySwap.supports_in_app_update());
    assert!(SelfUpdateStrategy::MacOsAppBundleTransaction.supports_in_app_update());
    assert!(SelfUpdateStrategy::LinuxAppImageSwap.supports_in_app_update());
    assert!(SelfUpdateStrategy::LinuxTarballSwap.supports_in_app_update());
    assert!(!SelfUpdateStrategy::ExternalManual.supports_in_app_update());

    assert!(SecretStorePolicy::OsKeyring.supports_trusted_vault_keyring());
    assert!(SecretStorePolicy::OsKeyring.allows_persistent_tokens());
    assert!(
        !SecretStorePolicy::LocalProtectedFileWithKeyringMigration.supports_trusted_vault_keyring()
    );
    assert!(!SecretStorePolicy::LocalProtectedFileWithKeyringMigration.allows_persistent_tokens());
}

#[test]
fn windows_preset_matches_blueprint_contract() {
    let caps = PlatformCapabilities::windows_desktop();
    assert_eq!(caps.os_kind(), OsKind::Windows);
    assert_eq!(caps.display_label(), "Windows Desktop (Win32)");
    assert_eq!(caps.clipboard_watch_mode, ClipboardWatchMode::EventDriven);
    assert_eq!(caps.native_drag_state(), CapabilityState::Supported);
    assert_eq!(caps.clipboard_watch_state(), CapabilityState::Supported);
    assert_eq!(caps.auto_paste_state(), CapabilityState::Supported);
    assert_eq!(caps.global_hotkey_state(), CapabilityState::Supported);
    assert_eq!(caps.capture_protection_state(), CapabilityState::Supported);
    assert_eq!(caps.secret_store_state(), CapabilityState::Supported);
    assert_eq!(caps.auto_paste_state().reason_locale_key(), None);
    assert!(caps.has_custom_shadow_margin());
    assert!(caps.uses_fixed_hover_popup_canvas());
}

#[test]
fn macos_and_linux_presets_emit_structured_degrade_and_block_reasons() {
    let untrusted = PlatformCapabilities::macos_cocoa(false);
    assert_eq!(
        untrusted.auto_paste_state(),
        CapabilityState::Degraded {
            reason: CapabilityDegradeReason::RequiresAccessibilityPermission
        }
    );
    assert_eq!(
        untrusted.secret_store_state(),
        CapabilityState::Degraded {
            reason: CapabilityDegradeReason::VolatileAppSigningIdentity
        }
    );
    assert!(untrusted.requires_accessibility_permission());
    assert!(untrusted.has_custom_shadow_margin());
    assert!(!untrusted.uses_fixed_hover_popup_canvas());
    assert!(untrusted.uses_custom_hover_popup_shadow());
    assert_eq!(
        untrusted.hover_popup_strategy,
        HoverPopupSurfaceStrategy::FitToCardCustomShadow
    );

    let tahoe_ask = PlatformCapabilities::macos_cocoa(true)
        .with_clipboard_access_permission(ClipboardAccessPermission::PromptOnBackgroundRead);
    assert!(tahoe_ask.requires_clipboard_access_permission());
    assert_eq!(
        tahoe_ask.clipboard_watch_state(),
        CapabilityState::Degraded {
            reason: CapabilityDegradeReason::RequiresClipboardAccessPermission
        }
    );

    let tahoe_deny = PlatformCapabilities::macos_cocoa(true)
        .with_clipboard_access_permission(ClipboardAccessPermission::Denied);
    assert_eq!(
        tahoe_deny.clipboard_watch_state(),
        CapabilityState::Unsupported {
            reason: CapabilityBlockReason::ClipboardAccessDenied
        }
    );

    let x11 = PlatformCapabilities::linux_x11();
    assert_eq!(
        x11.capture_protection_state(),
        CapabilityState::Degraded {
            reason: CapabilityDegradeReason::RequiresCompositorSupport
        }
    );
    assert!(x11.uses_native_tray_menu);

    let xwayland =
        PlatformCapabilities::linux_wayland(true, ClipboardWatchMode::WaylandDataControlPolling);
    assert!(!xwayland.native_drag_out);
    assert_eq!(
        xwayland.native_drag_state(),
        CapabilityState::Unsupported {
            reason: CapabilityBlockReason::WaylandDragProtocolUnavailable
        }
    );
    assert_eq!(
        xwayland.clipboard_watch_state(),
        CapabilityState::Degraded {
            reason: CapabilityDegradeReason::AdaptivePollingFallback
        }
    );
    assert_eq!(
        xwayland.global_hotkey_state(),
        CapabilityState::Unsupported {
            reason: CapabilityBlockReason::WaylandGlobalHotkeyRestricted
        }
    );
    assert!(xwayland.requires_wayland_toggle_binding());

    let wayland_portal = xwayland
        .clone()
        .with_portal_global_shortcuts(true)
        .with_wayland_portal_auto_paste(true);
    assert_eq!(
        wayland_portal.global_hotkey_state(),
        CapabilityState::Degraded {
            reason: CapabilityDegradeReason::RequiresPortalPermission
        }
    );
    assert_eq!(
        wayland_portal.auto_paste_state(),
        CapabilityState::Degraded {
            reason: CapabilityDegradeReason::RequiresPortalPermission
        }
    );
    assert!(!wayland_portal.requires_wayland_toggle_binding());

    let gnome_wayland =
        PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::WaylandCompositorRestricted);
    assert_eq!(
        gnome_wayland.native_drag_state(),
        CapabilityState::Unsupported {
            reason: CapabilityBlockReason::WaylandDragProtocolUnavailable
        }
    );
    assert_eq!(
        gnome_wayland.clipboard_watch_state(),
        CapabilityState::Unsupported {
            reason: CapabilityBlockReason::CompositorProtocolMissing
        }
    );
    assert!(
        gnome_wayland
            .clipboard_watch_state()
            .reason_locale_key()
            .is_some()
    );
    assert!(PlatformCapabilities::windows_desktop().edge_capsule_docking);
    assert!(PlatformCapabilities::macos_cocoa(true).edge_capsule_docking);
    assert!(PlatformCapabilities::linux_x11().edge_capsule_docking);
    assert!(!xwayland.edge_capsule_docking);
    assert!(!gnome_wayland.edge_capsule_docking);
}

#[test]
fn counterexample_macos_cocoa_enables_native_borderless_window_resize() {
    // Upstream `gpui-pre-macos` leaves `PlatformWindow::start_window_resize` as a no-op and
    // drops `NSWindowStyleMask::Resizable` when `titlebar = None`, so macOS must route
    // borderless 8-edge handles through `WindowFrameBackend::begin_native_window_resize`.
    assert!(PlatformCapabilities::macos_cocoa(false).native_window_resize);
    assert!(PlatformCapabilities::macos_cocoa(true).native_window_resize);
}

#[test]
fn counterexample_wayland_confidential_probe_tracks_data_control_availability() {
    let pure_stream = PlatformCapabilities::linux_wayland(
        false,
        ClipboardWatchMode::WaylandDataControlEventStream,
    );
    assert!(pure_stream.confidential_marker_probe);

    let pure_poll =
        PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::WaylandDataControlPolling);
    assert!(pure_poll.confidential_marker_probe);

    let xwayland_restricted =
        PlatformCapabilities::linux_wayland(true, ClipboardWatchMode::WaylandCompositorRestricted);
    assert!(!xwayland_restricted.confidential_marker_probe);

    let xwayland_unavailable =
        PlatformCapabilities::linux_wayland(true, ClipboardWatchMode::Unavailable);
    assert!(!xwayland_unavailable.confidential_marker_probe);
}

#[test]
fn counterexample_wayland_with_xwayland_reports_native_drag_unsupported_matching_backend() {
    let caps = PlatformCapabilities::linux_wayland(
        true,
        ClipboardWatchMode::WaylandDataControlEventStream,
    );
    assert_eq!(caps.session, DisplaySession::LinuxWaylandWithXWayland);
    assert!(
        !caps.native_drag_out,
        "native Wayland process wires LinuxWaylandDragBackend and must not claim native_drag_out"
    );
    assert_eq!(
        caps.native_drag_state(),
        CapabilityState::Unsupported {
            reason: CapabilityBlockReason::WaylandDragProtocolUnavailable
        }
    );
}

#[test]
fn property_wayland_capabilities_never_claim_native_drag_out_without_wayland_drag_protocol() {
    let watch_modes = [
        ClipboardWatchMode::EventDriven,
        ClipboardWatchMode::WaylandDataControlEventStream,
        ClipboardWatchMode::WaylandGnomeShellBridge,
        ClipboardWatchMode::WaylandPortalClipboard,
        ClipboardWatchMode::WaylandDataControlPolling,
        ClipboardWatchMode::WaylandCompositorRestricted,
        ClipboardWatchMode::Unavailable,
    ];
    for has_xwayland in [false, true] {
        for mode in watch_modes {
            for portal_shortcuts in [false, true] {
                for portal_auto_paste in [false, true] {
                    let caps = PlatformCapabilities::linux_wayland(has_xwayland, mode)
                        .with_portal_global_shortcuts(portal_shortcuts)
                        .with_wayland_portal_auto_paste(portal_auto_paste);
                    assert!(
                        !caps.native_drag_out,
                        "Wayland preset unexpectedly claimed native_drag_out (has_xwayland={has_xwayland}, mode={mode:?})"
                    );
                    assert_eq!(
                        caps.native_drag_state(),
                        CapabilityState::Unsupported {
                            reason: CapabilityBlockReason::WaylandDragProtocolUnavailable
                        }
                    );
                }
            }
        }
    }
}

#[test]
fn counterexample_windowless_graphics_session_is_only_supported_on_win32() {
    assert!(PlatformCapabilities::windows_desktop().supports_windowless_graphics_session());
    for unsupported in [
        PlatformCapabilities::macos_cocoa(false),
        PlatformCapabilities::macos_cocoa(true),
        PlatformCapabilities::linux_x11(),
        PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::Unavailable),
        PlatformCapabilities::linux_wayland(true, ClipboardWatchMode::Unavailable),
    ] {
        assert!(!unsupported.supports_windowless_graphics_session());
    }
}

#[test]
fn property_orthogonal_semantic_capability_predicates_match_display_sessions() {
    let win = PlatformCapabilities::windows_desktop();
    let mac = PlatformCapabilities::macos_cocoa(true);
    let x11 = PlatformCapabilities::linux_x11();
    let xwayland = PlatformCapabilities::linux_wayland(
        true,
        ClipboardWatchMode::WaylandDataControlEventStream,
    );
    let pure_wayland =
        PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::WaylandCompositorRestricted);

    let presets = [win, mac, x11, xwayland, pure_wayland];
    for caps in presets {
        assert_eq!(
            caps.uses_floating_main_panel_window(),
            caps.session.is_x11(),
            "floating main panel must only activate on X11"
        );
        assert_eq!(
            caps.uses_toolkit_window_move_for_blind_drag(),
            caps.session.is_wayland(),
            "toolkit blind-drag move must only activate on Wayland"
        );
        assert_eq!(
            caps.requires_autostart_portal_hint(),
            caps.session.is_wayland(),
            "autostart portal hint must only activate on Wayland"
        );
    }
}

#[test]
fn counterexample_gnome_bridge_and_portal_clipboard_states_are_honest() {
    let bridged =
        PlatformCapabilities::linux_wayland(true, ClipboardWatchMode::WaylandGnomeShellBridge)
            .with_companion_bridge_status(DesktopCompanionBridgeStatus::Active);
    assert_eq!(bridged.clipboard_watch_state(), CapabilityState::Supported);
    assert!(
        !bridged.foreground_window_capture,
        "GNOME companion bridge cannot capture foreground tokens; flag must stay honest"
    );
    assert!(bridged.confidential_marker_probe);
    assert!(bridged.shows_companion_bridge_card());

    let portal_only =
        PlatformCapabilities::linux_wayland(true, ClipboardWatchMode::WaylandPortalClipboard)
            .with_portal_clipboard(true)
            .with_companion_bridge_status(DesktopCompanionBridgeStatus::NotInstalled);
    assert_eq!(
        portal_only.clipboard_watch_state(),
        CapabilityState::Degraded {
            reason: CapabilityDegradeReason::RequiresPortalPermission
        }
    );
    assert!(!portal_only.foreground_window_capture);
    assert!(portal_only.confidential_marker_probe);
    assert!(portal_only.shows_companion_bridge_card());

    assert!(!PlatformCapabilities::windows_desktop().shows_companion_bridge_card());
    assert!(!PlatformCapabilities::macos_cocoa(true).shows_companion_bridge_card());
    assert!(!PlatformCapabilities::linux_x11().shows_companion_bridge_card());
}

#[test]
fn early_hotkeys_require_native_pre_loop_delivery() {
    let mut native = PlatformCapabilities::linux_x11();
    assert!(native.supports_early_hotkey_registration());
    native.portal_global_shortcuts = true;
    assert!(!native.supports_early_hotkey_registration());
    native.portal_global_shortcuts = false;
    native.global_hotkey_supported = false;
    assert!(!native.supports_early_hotkey_registration());
    for caps in [
        PlatformCapabilities::windows_desktop(),
        PlatformCapabilities::macos_cocoa(true),
        PlatformCapabilities::linux_wayland(true, ClipboardWatchMode::WaylandDataControlPolling),
        PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::WaylandCompositorRestricted),
    ] {
        assert!(!caps.supports_early_hotkey_registration());
    }
}

#[test]
fn root_text_input_only_bridges_native_x11_without_a_capture_hook() {
    let mut x11 = PlatformCapabilities::linux_x11();
    assert!(x11.needs_panel_root_text_input());
    x11.passive_overlay_key_hook = true;
    for caps in [
        x11,
        PlatformCapabilities::windows_desktop(),
        PlatformCapabilities::macos_cocoa(true),
        PlatformCapabilities::linux_wayland(true, ClipboardWatchMode::WaylandDataControlPolling),
        PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::WaylandCompositorRestricted),
    ] {
        assert!(!caps.needs_panel_root_text_input());
    }
}
