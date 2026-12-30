use cbx_domain::ClipboardWatchMode;

use super::*;

#[test]
fn shortcut_labels_and_launch_policies_follow_semantic_capabilities() {
    let win = PlatformCapabilities::windows_desktop();
    let mac = PlatformCapabilities::macos_cocoa(true);
    let linux_x11 = PlatformCapabilities::linux_x11();
    let linux_wayland = PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::Unavailable);

    assert_eq!(primary_shortcut_modifier_label_for(&mac), "Cmd");
    assert_eq!(primary_shortcut_modifier_label_for(&win), "Ctrl");
    assert_eq!(primary_shortcut_modifier_label_for(&linux_x11), "Ctrl");
    assert_eq!(primary_shortcut_modifier_label_for(&linux_wayland), "Ctrl");

    assert_eq!(platform_meta_key_label_for(&mac), "Cmd");
    assert_eq!(platform_meta_key_label_for(&win), "Win");
    assert_eq!(platform_meta_key_label_for(&linux_x11), "Win");

    assert!(should_remember_window_on_launch_for(&mac));
    assert!(!should_remember_window_on_launch_for(&win));
    assert!(!should_remember_window_on_launch_for(&linux_x11));

    assert!(uses_fixed_hover_popup_canvas_for(&win));
    assert!(!uses_fixed_hover_popup_canvas_for(&mac));
    assert!(!uses_fixed_hover_popup_canvas_for(&linux_x11));
    assert!(!uses_fixed_hover_popup_canvas_for(&linux_wayland));

    assert!(uses_custom_hover_popup_shadow_for(&win));
    assert!(uses_custom_hover_popup_shadow_for(&mac));
    assert!(!uses_custom_hover_popup_shadow_for(&linux_x11));
    assert!(!uses_custom_hover_popup_shadow_for(&linux_wayland));

    assert_eq!(
        hover_popup_shadow_margin_for(&win),
        cbx_domain::CUSTOM_SHADOW_MARGIN_LOGICAL
    );
    assert_eq!(
        hover_popup_shadow_margin_for(&mac),
        cbx_domain::CUSTOM_SHADOW_MARGIN_LOGICAL
    );
    assert_eq!(hover_popup_shadow_margin_for(&linux_x11), 0.0);
    assert_eq!(hover_popup_shadow_margin_for(&linux_wayland), 0.0);

    assert_eq!(
        hover_popup_canvas_size_for(&win, 260.0, 146.0, 340.0, 560.0),
        (340.0, 560.0)
    );
    assert_eq!(
        hover_popup_canvas_size_for(&mac, 260.0, 146.0, 340.0, 560.0),
        (260.0, 146.0)
    );
    assert_eq!(
        hover_popup_canvas_size_for(&linux_x11, 260.0, 146.0, 340.0, 560.0),
        (260.0, 146.0)
    );
}

#[test]
fn counterexample_macos_hover_popup_reserves_custom_shadow_margin_without_fixed_canvas() {
    let mac = PlatformCapabilities::macos_cocoa(true);
    assert_eq!(
        mac.hover_popup_strategy,
        cbx_domain::HoverPopupSurfaceStrategy::FitToCardCustomShadow
    );
    assert!(!uses_fixed_hover_popup_canvas_for(&mac));
    assert!(uses_custom_hover_popup_shadow_for(&mac));
    assert_eq!(
        hover_popup_shadow_margin_for(&mac),
        cbx_domain::CUSTOM_SHADOW_MARGIN_LOGICAL
    );
    assert_eq!(
        hover_popup_canvas_size_for(&mac, 280.0, 180.0, 520.0, 520.0),
        (280.0, 180.0)
    );
}

#[test]
fn property_hover_popup_shadow_margin_matches_surface_strategy_invariants() {
    let presets = [
        PlatformCapabilities::windows_desktop(),
        PlatformCapabilities::macos_cocoa(true),
        PlatformCapabilities::macos_cocoa(false),
        PlatformCapabilities::linux_x11(),
        PlatformCapabilities::linux_wayland(true, ClipboardWatchMode::WaylandDataControlPolling),
        PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::Unavailable),
    ];
    for caps in presets {
        let margin = hover_popup_shadow_margin_for(&caps);
        if uses_custom_hover_popup_shadow_for(&caps) {
            assert_eq!(margin, caps.custom_shadow_margin_logical);
            assert!(margin > 0.0);
        } else {
            assert_eq!(margin, 0.0);
        }
        let (cw, ch) = hover_popup_canvas_size_for(&caps, 240.0, 160.0, 520.0, 520.0);
        if uses_fixed_hover_popup_canvas_for(&caps) {
            assert_eq!((cw, ch), (520.0, 520.0));
        } else {
            assert_eq!((cw, ch), (240.0, 160.0));
        }
    }
}

#[test]
fn active_panels_wait_for_positive_focus_evidence() {
    for caps in [
        PlatformCapabilities::windows_desktop(),
        PlatformCapabilities::macos_cocoa(true),
        PlatformCapabilities::linux_x11(),
        PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::Unavailable),
    ] {
        for foreground in [false, true] {
            assert_eq!(
                crate::PanelPolicy::from_capabilities(&caps).focus_on_open(
                    PanelFocusMode::ActiveInput,
                    false,
                    || foreground
                ),
                foreground
            );
        }
        assert!(!crate::PanelPolicy::from_capabilities(&caps).focus_on_open(
            PanelFocusMode::PassiveOverlay,
            true,
            || true
        ));
        assert_eq!(
            crate::PanelPolicy::from_capabilities(&caps).focus_on_open(
                PanelFocusMode::PassiveOverlay,
                false,
                || false
            ),
            caps.supports_non_activating_panel_summon()
        );
    }
}

#[test]
fn custom_capability_toggles_drive_policy_independently_of_os_family() {
    let mut synthetic = PlatformCapabilities::linux_x11();
    synthetic.primary_modifier_is_command = true;
    synthetic.remember_window_on_launch = true;

    assert_eq!(primary_shortcut_modifier_label_for(&synthetic), "Cmd");
    assert_eq!(platform_meta_key_label_for(&synthetic), "Cmd");
    assert!(should_remember_window_on_launch_for(&synthetic));
}

#[test]
fn main_panel_app_id_only_targets_native_wayland_compositor() {
    assert_eq!(
        resolve_main_panel_app_id("Wayland"),
        Some(MAIN_PANEL_WAYLAND_APP_ID.to_owned())
    );
    assert_eq!(resolve_main_panel_app_id("X11"), None);
    assert_eq!(resolve_main_panel_app_id("headless"), None);
    assert_eq!(resolve_main_panel_app_id(""), None);
}

#[test]
fn borderless_wayland_decoration_policy_scopes_strictly_to_native_wayland() {
    assert!(uses_wayland_client_decorations("Wayland"));

    for other in ["X11", "headless", "", "Windows", "macOS", "wayland"] {
        assert!(!uses_wayland_client_decorations(other));
    }
}

#[test]
fn tiered_idle_reclamation_transitions_at_10s_and_60s() {
    assert_eq!(
        next_idle_reclaim_tier(IdleReclaimTier::Active, Duration::from_secs(9)),
        None
    );
    assert_eq!(
        next_idle_reclaim_tier(IdleReclaimTier::Active, Duration::from_secs(10)),
        Some(IdleReclaimTier::LightReclaimed)
    );
    assert_eq!(
        next_idle_reclaim_tier(IdleReclaimTier::LightReclaimed, Duration::from_secs(59)),
        None
    );
    assert_eq!(
        next_idle_reclaim_tier(IdleReclaimTier::LightReclaimed, Duration::from_secs(60)),
        Some(IdleReclaimTier::DeepReclaimed)
    );
    assert_eq!(
        next_idle_reclaim_tier(IdleReclaimTier::DeepReclaimed, Duration::from_secs(600)),
        None
    );
}

#[test]
fn counterexample_search_focus_rejects_panel_summon_hotkey_release_and_submodal_exit() {
    for automatic_trigger in [
        SearchFocusTrigger::PanelSummonOrRestore,
        SearchFocusTrigger::HotkeyPhysicalRelease,
        SearchFocusTrigger::SubmodalDismissed,
    ] {
        assert!(
            !should_focus_search_input(automatic_trigger, true),
            "automatic trigger {automatic_trigger:?} must never auto-focus search input"
        );
        assert!(!should_focus_search_input(automatic_trigger, false));
    }

    assert!(should_focus_search_input(
        SearchFocusTrigger::ExplicitPointerClick,
        true
    ));
    assert!(should_focus_search_input(
        SearchFocusTrigger::ExplicitShortcut,
        true
    ));
    assert!(should_focus_search_input(
        SearchFocusTrigger::ExplicitPointerClick,
        false
    ));
    assert!(should_focus_search_input(
        SearchFocusTrigger::ExplicitShortcut,
        false
    ));
}

#[test]
fn counterexample_passive_os_focus_never_locks_a_hover_expanded_panel() {
    // Reproduces the exact user-reported deadlock:
    // 1. Mini-capsule expands on hover (`hover_expanded = true`).
    // 2. An owned popup closes or residual OS foreground lands on ClipboardX, without the user
    //    clicking the search input, opening an inline form, entering Settings, or pinning.
    let unlocked = HoverExpandLockState {
        hover_expanded: true,
        search_focused: false,
        editing_inline: false,
        on_settings: false,
        window_pinned: false,
    };
    assert!(
        !should_promote_hover_expanded_to_focused(unlocked),
        "passive OS foreground without explicit search/editor/settings/pin must not lock hover-expanded panel"
    );

    // Once the user explicitly clicks the search box, the hover expansion is locked open.
    let search_locked = HoverExpandLockState {
        search_focused: true,
        ..unlocked
    };
    assert!(should_promote_hover_expanded_to_focused(search_locked));
}

#[test]
fn property_hover_expand_lock_and_search_focus_gate_invariants() {
    let triggers = [
        SearchFocusTrigger::ExplicitPointerClick,
        SearchFocusTrigger::ExplicitShortcut,
        SearchFocusTrigger::TypedCharacter,
        SearchFocusTrigger::PanelSummonOrRestore,
        SearchFocusTrigger::HotkeyPhysicalRelease,
        SearchFocusTrigger::SubmodalDismissed,
    ];
    for trigger in triggers {
        for arbiter_ok in [false, true] {
            let got = should_focus_search_input(trigger, arbiter_ok);
            let is_explicit = matches!(
                trigger,
                SearchFocusTrigger::ExplicitPointerClick | SearchFocusTrigger::ExplicitShortcut
            );
            assert_eq!(
                got,
                is_explicit || (arbiter_ok && trigger == SearchFocusTrigger::TypedCharacter)
            );
        }
    }

    for mask in 0u32..32 {
        let hover_expanded = (mask & 1) != 0;
        let search_focused = (mask & 2) != 0;
        let editing_inline = (mask & 4) != 0;
        let on_settings = (mask & 8) != 0;
        let window_pinned = (mask & 16) != 0;

        let lock = HoverExpandLockState {
            hover_expanded,
            search_focused,
            editing_inline,
            on_settings,
            window_pinned,
        };
        let promoted = should_promote_hover_expanded_to_focused(lock);
        let any_user_lock = search_focused || editing_inline || on_settings || window_pinned;
        assert_eq!(promoted, hover_expanded && any_user_lock);
    }
}

#[test]
fn summons_start_passive_and_settings_starts_active() {
    assert_eq!(
        initial_panel_focus_mode(false),
        PanelFocusMode::PassiveOverlay
    );
    assert_eq!(initial_panel_focus_mode(true), PanelFocusMode::ActiveInput);
}

#[test]
fn counterexample_auto_hide_history_panel_stays_topmost_while_visible_and_yields_to_modal_or_settings()
 {
    // Hotkey-summoned history panel under AutoHide (unpinned, not on settings, no modal)
    // must stay topmost while visible so frontmost or floating external apps never occlude it.
    assert!(resolve_visible_panel_topmost(false, false, false));

    // Opening Settings without an explicit window pin drops to normal z-order so users can
    // switch to an external browser or document without Settings covering it.
    assert!(!resolve_visible_panel_topmost(true, false, false));
    assert!(resolve_visible_panel_topmost(true, false, true));

    // Active native OS file/confirm dialogs always take z-order precedence over the panel.
    assert!(!resolve_visible_panel_topmost(false, true, true));
    assert!(!resolve_visible_panel_topmost(true, true, true));
}

#[test]
fn property_visible_panel_topmost_invariants() {
    for mask in 0u8..8 {
        let on_settings = (mask & 1) != 0;
        let has_modal = (mask & 2) != 0;
        let pinned = (mask & 4) != 0;
        let topmost = resolve_visible_panel_topmost(on_settings, has_modal, pinned);

        if has_modal {
            assert!(!topmost, "modal dialog must always clear topmost");
        } else if !on_settings {
            assert!(
                topmost,
                "visible history/capsule surface without modal must always stay topmost"
            );
        } else {
            assert_eq!(topmost, pinned);
        }
    }
}

#[test]
fn counterexample_blind_drag_native_fallback_avoids_toolkit_move_on_macos_windows_and_x11() {
    use cbx_domain::ClipboardWatchMode;

    // macOS must route blind-drag fallback through `begin_native_window_drag()` (never GPUI's
    // unchecked `performWindowDragWithEvent:` inside a `MouseMoveEvent`), and X11/Windows
    // already own their native drag initiators; only Wayland requires `xdg_toplevel.move`.
    assert!(!should_use_toolkit_window_move_for_blind_drag(
        &PlatformCapabilities::macos_cocoa(true)
    ));
    assert!(!should_use_toolkit_window_move_for_blind_drag(
        &PlatformCapabilities::macos_cocoa(false)
    ));
    assert!(!should_use_toolkit_window_move_for_blind_drag(
        &PlatformCapabilities::windows_desktop()
    ));
    assert!(!should_use_toolkit_window_move_for_blind_drag(
        &PlatformCapabilities::linux_x11()
    ));
    assert!(should_use_toolkit_window_move_for_blind_drag(
        &PlatformCapabilities::linux_wayland(
            true,
            ClipboardWatchMode::WaylandDataControlEventStream
        )
    ));
    assert!(should_use_toolkit_window_move_for_blind_drag(
        &PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::Unavailable)
    ));
}

proptest::proptest! {
    #[test]
    fn property_wayland_client_decorations_only_targets_exact_wayland_compositor(
        compositor in "[A-Za-z0-9_\\- ]{0,24}"
    ) {
        proptest::prop_assert_eq!(
            uses_wayland_client_decorations(&compositor),
            compositor == "Wayland"
        );
    }
}
