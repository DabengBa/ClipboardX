//! Pure capability-driven desktop window shell policies, focus arbitration helpers,
//! and progressive standby memory reclamation schedules.

use std::time::Duration;

use cbx_model::PlatformCapabilities;

/// Grace period (milliseconds) before outside mouse clicks dismiss a freshly opened tray menu.
pub const TRAY_MENU_OUTSIDE_CLICK_GRACE_MS: u64 = 80;

/// Grace period (milliseconds) before focus-loss polling dismisses a freshly opened tray menu
/// while the OS settles foreground activation.
pub const TRAY_MENU_FOCUS_BLUR_GRACE_MS: u64 = 220;

/// Quiet standby duration (seconds) before light cache reclamation runs.
pub const IDLE_LIGHT_RECLAIM_SECS: u64 = 10;

/// Quiet standby duration (seconds) before deep GPU/window/SQLite reclamation runs.
pub const IDLE_DEEP_RECLAIM_SECS: u64 = 60;

/// Reverse-DNS desktop-entry identity emitted on native Wayland so compositors match
/// `dev.clipboardx.ClipboardX.desktop` and XDG Desktop Portal `app_id` uniformly.
pub use cbx_model::WAYLAND_DESKTOP_APP_ID as MAIN_PANEL_WAYLAND_APP_ID;

/// Returns whether the hover preview popup uses a fixed maximum-size canvas with transparent
/// hit-test passthrough outside the card.
pub const fn uses_fixed_hover_popup_canvas_for(caps: &PlatformCapabilities) -> bool {
    caps.uses_fixed_hover_popup_canvas()
}

/// Returns whether the hover preview popup renders GPUI custom shadows inside a transparent outer
/// margin instead of enabling native compositor window shadows.
pub const fn uses_custom_hover_popup_shadow_for(caps: &PlatformCapabilities) -> bool {
    caps.uses_custom_hover_popup_shadow()
}

/// Resolves the logical transparent outer shadow margin reserved around the hover preview card.
pub const fn hover_popup_shadow_margin_for(caps: &PlatformCapabilities) -> f32 {
    if caps.uses_custom_hover_popup_shadow() {
        caps.custom_shadow_margin_logical
    } else {
        0.0
    }
}

/// Resolves the logical visual canvas `(width, height)` for a hover preview popup card according
/// to [`PlatformCapabilities::hover_popup_strategy`].
pub fn hover_popup_canvas_size_for(
    caps: &PlatformCapabilities,
    card_w: f32,
    card_h: f32,
    fixed_w: f32,
    fixed_h: f32,
) -> (f32, f32) {
    if caps.uses_fixed_hover_popup_canvas() {
        (fixed_w.max(card_w), fixed_h.max(card_h))
    } else {
        (card_w.max(24.0), card_h.max(24.0))
    }
}

/// Maps [`PlatformCapabilities`] to its primary shortcut modifier display label (`"Cmd"` or `"Ctrl"`).
pub const fn primary_shortcut_modifier_label_for(caps: &PlatformCapabilities) -> &'static str {
    if caps.primary_modifier_is_command {
        "Cmd"
    } else {
        "Ctrl"
    }
}

/// Maps [`PlatformCapabilities`] to its hotkey meta/super key token (`"Cmd"` or `"Win"`).
pub const fn platform_meta_key_label_for(caps: &PlatformCapabilities) -> &'static str {
    if caps.primary_modifier_is_command {
        "Cmd"
    } else {
        "Win"
    }
}

/// Returns `true` when the main window handle should be captured immediately after desktop setup.
pub const fn should_remember_window_on_launch_for(caps: &PlatformCapabilities) -> bool {
    caps.remember_window_on_launch
}

/// Evaluates whether the floating panel should be treated as focused immediately after opening.
///
/// On sessions without strict OS foreground tracking where native visual rect introspection is
/// unavailable (such as Wayland), a freshly shown panel is trusted to avoid immediate auto-hide.
pub const fn is_panel_initially_focused_for(
    caps: &PlatformCapabilities,
    os_fg: bool,
    has_visual_rect: bool,
) -> bool {
    os_fg || (!caps.strict_os_foreground_focus && !has_visual_rect)
}

/// Decides whether a focus poll tick needs to query toolkit window activation state.
pub const fn needs_window_active_poll_for(
    caps: &PlatformCapabilities,
    hover_state_changed: bool,
    capsule_timer_pending: bool,
    os_fg: bool,
) -> bool {
    !caps.strict_os_foreground_focus || hover_state_changed || capsule_timer_pending || !os_fg
}

/// Resolves whether the main floating workspace is considered focused across OS and toolkit signals.
///
/// Platforms with `strict_os_foreground_focus == true` rely strictly on OS foreground window state;
/// other sessions combine OS foreground state with toolkit main and hover-preview activation flags.
pub const fn resolve_panel_focus_for(
    caps: &PlatformCapabilities,
    os_fg: bool,
    main_active: bool,
    preview_active: bool,
) -> bool {
    if caps.strict_os_foreground_focus {
        os_fg
    } else {
        os_fg || main_active || preview_active
    }
}

/// Returns whether the focus arbiter should query toolkit hover-preview window activation state.
pub const fn should_poll_hover_preview_activation_for(caps: &PlatformCapabilities) -> bool {
    !caps.strict_os_foreground_focus
}

/// Resolves the `app_id` for the main ClipboardX panel based on the active compositor name,
/// targeting native Wayland while leaving X11 (`WM_CLASS`), Windows, and macOS untouched.
pub fn resolve_main_panel_app_id(compositor_name: &str) -> Option<String> {
    (compositor_name == "Wayland").then(|| MAIN_PANEL_WAYLAND_APP_ID.to_owned())
}

/// Returns `true` when borderless transparent GPUI windows must request `WindowDecorations::Client`
/// during initial `Window::new` construction to avoid Wayland `is_transparent()` bouncing
/// (`true -> false -> true`) and rebuilding Wgpu/Vulkan pipelines twice on every window open.
pub fn uses_wayland_initial_client_decorations(compositor_name: &str) -> bool {
    compositor_name == "Wayland"
}

/// Returns `true` when `window.request_decorations(WindowDecorations::Server)` should run inside
/// the `open_window` builder once `background_appearance` is already `Transparent`, keeping
/// `is_transparent()` continuously `true` (zero pipeline rebuilds) while preventing
/// `gpui-component`'s `WindowBorder` from adding a duplicate 20px Linux CSD inset.
pub fn should_restore_server_decorations_after_open(compositor_name: &str) -> bool {
    compositor_name == "Wayland"
}

/// Returns `true` when a blind-drag fallback (`BlindDragMoveDecision::StartNativeDrag`) must drive
/// GPUI's `Window::start_window_move()` instead of `WindowFrameBackend::begin_native_window_drag()`.
///
/// Native Wayland requires GPUI's `xdg_toplevel.move` with the compositor's `MousePress` serial,
/// whereas Windows, macOS, and X11 handle dragging through `begin_native_window_drag()`. Calling
/// `Window::start_window_move()` during a `MouseMoveEvent` (`LeftMouseDragged`) on macOS feeds a
/// non-`LeftMouseDown` event into `-[NSWindow performWindowDragWithEvent:]` (raising an AppKit
/// exception), and on X11 duplicates `_NET_WM_MOVERESIZE`.
pub const fn should_use_toolkit_window_move_for_blind_drag(caps: &PlatformCapabilities) -> bool {
    caps.uses_toolkit_window_move_for_blind_drag()
}

/// Evaluates whether the custom tray context menu should close based on outside clicks and focus.
pub fn should_close_tray_menu(
    elapsed: Duration,
    strict_os_foreground_focus: bool,
    os_fg: bool,
    window_active: bool,
    mouse_just_pressed: bool,
    cursor_over_tray: Option<bool>,
) -> bool {
    if elapsed >= Duration::from_millis(TRAY_MENU_OUTSIDE_CLICK_GRACE_MS)
        && mouse_just_pressed
        && cursor_over_tray == Some(false)
    {
        return true;
    }
    if elapsed < Duration::from_millis(TRAY_MENU_FOCUS_BLUR_GRACE_MS) {
        return false;
    }
    if strict_os_foreground_focus {
        !os_fg || !window_active
    } else {
        !window_active
    }
}

/// Combines main-window cursor coverage with companion hover-preview and external context-menu
/// popup hit-test flags so moving onto a companion popup never registers as leaving the panel.
pub const fn merge_panel_cursor_coverage(
    over_main: Option<bool>,
    over_preview: bool,
    over_context: bool,
) -> Option<bool> {
    match over_main {
        Some(main) => Some(main || over_preview || over_context),
        None if over_preview || over_context => Some(true),
        None => None,
    }
}

/// Returns `true` only when keyboard focus should be handed back from an active hover-preview
/// popup to the main panel while no external context menu is open or opening.
pub const fn should_restore_main_focus_from_hover_preview(
    in_capsule: bool,
    os_fg: bool,
    hover_preview_visible: bool,
    over_preview: bool,
    context_popup_active: bool,
    any_mouse_down: bool,
    cursor_over_main: Option<bool>,
) -> bool {
    !in_capsule
        && os_fg
        && hover_preview_visible
        && !over_preview
        && !context_popup_active
        && !any_mouse_down
        && matches!(cursor_over_main, Some(true))
}

/// Evaluates whether a focus-blur event should dismiss or collapse the main floating window.
pub const fn should_dismiss_on_blur(blur_exempt: bool, on_settings: bool) -> bool {
    !blur_exempt && !on_settings
}

/// Inputs deciding whether an unfocused full floating panel (`!now_focused && !in_capsule`)
/// should keep open, arm/advance blur debounce, or collapse into standby immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnfocusedPanelDismissInput {
    pub in_capsule: bool,
    pub closing_to_idle: bool,
    pub hover_expanded: bool,
    pub blur_exempt: bool,
    pub on_settings: bool,
    pub in_open_blur_suppress_window: bool,
    pub last_window_focused: bool,
    pub blur_debounce_elapsed: bool,
    pub clicked_outside: bool,
    pub outside_click_grace_elapsed: bool,
}

/// Disposition returned by [`evaluate_unfocused_panel_dismiss`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnfocusedDismissDecision {
    /// Panel stays open and clears any blur-debounce timestamp (`blur_exempt` / `on_settings`).
    ExemptResetFocus,
    /// Panel stays open without clearing existing focus/debounce state.
    KeepOpen,
    /// Panel was previously focused and just lost focus; arm or continue the 120ms blur debounce.
    ArmOrWaitBlurDebounce,
    /// Panel must collapse into capsule standby (or auto-hide) immediately.
    DismissNow,
}

/// Evaluates whether an unfocused full panel should dismiss into standby on blur or outside click.
///
/// Guarantees no deadlock sink state exists: even if an expanded history panel failed to acquire
/// OS foreground activation (`last_window_focused == false`, e.g. blocked by an OS foreground lock
/// during a screen-capture overlay), an explicit pointer click outside the panel and hover preview
/// dismisses it cleanly once the initial open grace window has elapsed.
pub const fn evaluate_unfocused_panel_dismiss(
    input: UnfocusedPanelDismissInput,
) -> UnfocusedDismissDecision {
    if !should_dismiss_on_blur(input.blur_exempt, input.on_settings) {
        return UnfocusedDismissDecision::ExemptResetFocus;
    }
    if input.in_capsule || input.closing_to_idle || input.in_open_blur_suppress_window {
        return UnfocusedDismissDecision::KeepOpen;
    }
    if input.hover_expanded {
        // Hover-expanded panels run without stealing OS foreground focus and normally collapse via
        // pointer-leave dwell; however, an explicit click outside all ClipboardX surfaces collapses
        // the panel immediately without waiting for the dwell timer.
        return if input.clicked_outside {
            UnfocusedDismissDecision::DismissNow
        } else {
            UnfocusedDismissDecision::KeepOpen
        };
    }
    if input.last_window_focused {
        if input.clicked_outside || input.blur_debounce_elapsed {
            UnfocusedDismissDecision::DismissNow
        } else {
            UnfocusedDismissDecision::ArmOrWaitBlurDebounce
        }
    } else if input.clicked_outside && input.outside_click_grace_elapsed {
        UnfocusedDismissDecision::DismissNow
    } else {
        UnfocusedDismissDecision::KeepOpen
    }
}

/// Two-state OS focus ownership mode for the floating ClipboardX panel.
///
/// - [`PanelFocusMode::PassiveOverlay`]: Default state for every history summon (`Win+V`,
///   `Cmd+Shift+V`, mouse hold, capsule hover/click). ClipboardX never steals OS foreground
///   application activation, keeping focus-sensitive external popups (such as IntelliJ IDEA
///   `Search Everywhere`, VS Code Quick Open, and browser extension popups) alive and undisturbed.
/// - [`PanelFocusMode::ActiveInput`]: Opt-in state promoted immediately when the user opens
///   Settings, clicks the search bar or an inline editor, presses `Ctrl/Cmd+F` / `F2` / `Ctrl/Cmd+E`,
///   or types a search character, attaching full OS foreground focus and native IME composition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanelFocusMode {
    PassiveOverlay,
    ActiveInput,
}

/// Resolves the initial [`PanelFocusMode`] when summoning or expanding the main window.
pub const fn initial_panel_focus_mode(opening_settings: bool) -> PanelFocusMode {
    if opening_settings {
        PanelFocusMode::ActiveInput
    } else {
        PanelFocusMode::PassiveOverlay
    }
}

/// Grace period (milliseconds) after opening a passive overlay before outside clicks dismiss it.
pub const PASSIVE_OVERLAY_OUTSIDE_CLICK_GRACE_MS: u64 = 160;

/// Grace period (milliseconds) after opening a passive overlay before external foreground target
/// switching (`Alt+Tab` to a different external window) dismisses it.
pub const PASSIVE_OVERLAY_ANCHOR_SWITCH_GRACE_MS: u64 = 260;

/// Inputs deciding whether a visible panel running in [`PanelFocusMode::PassiveOverlay`] should
/// dismiss into standby.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PassiveOverlayDismissInput {
    pub in_capsule: bool,
    pub closing_to_idle: bool,
    pub hover_expanded: bool,
    pub blur_exempt: bool,
    pub on_settings: bool,
    pub in_open_blur_suppress_window: bool,
    pub clicked_outside: bool,
    pub outside_click_grace_elapsed: bool,
    pub has_anchor_target: bool,
    pub anchor_still_foreground: bool,
    pub anchor_switch_grace_elapsed: bool,
}

/// Evaluates whether a panel in [`PanelFocusMode::PassiveOverlay`] should dismiss immediately.
pub const fn should_dismiss_passive_overlay(input: PassiveOverlayDismissInput) -> bool {
    if !should_dismiss_on_blur(input.blur_exempt, input.on_settings) {
        return false;
    }
    if input.in_capsule || input.closing_to_idle || input.in_open_blur_suppress_window {
        return false;
    }
    if input.clicked_outside && (input.hover_expanded || input.outside_click_grace_elapsed) {
        return true;
    }
    // Hover-expanded panels remain governed by pointer-leave dwell unless clicked outside;
    // hotkey/mouse-summoned passive overlays dismiss cleanly if the user switches to a different
    // external foreground window (e.g. via Alt+Tab or closing the target popup).
    if !input.hover_expanded
        && input.has_anchor_target
        && input.anchor_switch_grace_elapsed
        && !input.anchor_still_foreground
    {
        return true;
    }
    false
}

/// Decides whether the visible main window should remain in the OS floating-topmost layer
/// (`NSFloatingWindowLevel` / `HWND_TOPMOST`).
///
/// - Yields topmost status (`false`) while a native OS modal confirm/file dialog is active so the
///   modal dialog is never occluded behind the panel.
/// - While viewing Settings (`on_settings == true`), uses normal window level unless the user
///   explicitly pinned the window, allowing external reference apps (such as browsers) to rise
///   above Settings freely.
/// - While viewing the transient History / Vault quick-paste panel or docked mini-capsule
///   (`on_settings == false`), stays topmost (`true`) regardless of whether blur behavior is
///   `DockRightCapsule` or `AutoHide`, preventing overlapping foreground or pinned external
///   windows from occluding hotkey-summoned panels.
pub const fn resolve_visible_panel_topmost(
    on_settings: bool,
    has_modal_dialog: bool,
    window_pinned: bool,
) -> bool {
    if has_modal_dialog {
        return false;
    }
    if on_settings {
        return window_pinned;
    }
    true
}

/// Evaluates whether a blur-exempt panel (such as a temporarily pinned window or active inline
/// editor) running in [`PanelFocusMode::PassiveOverlay`] must release passive keyboard hook
/// interception once the user clicks into or switches to an external application window, keeping
/// the panel visibly open while returning unrestricted typing to the external app.
pub const fn should_release_passive_overlay_key_on_external_activity(
    input: PassiveOverlayDismissInput,
) -> bool {
    if !input.blur_exempt
        || input.on_settings
        || input.in_capsule
        || input.closing_to_idle
        || input.in_open_blur_suppress_window
    {
        return false;
    }
    if input.clicked_outside && (input.hover_expanded || input.outside_click_grace_elapsed) {
        return true;
    }
    !input.hover_expanded
        && input.has_anchor_target
        && input.anchor_switch_grace_elapsed
        && !input.anchor_still_foreground
}

/// Grace period (milliseconds) suppressing transient blur-dismissal ticks while asynchronous OS
/// foreground activation settles after promoting from [`PanelFocusMode::PassiveOverlay`] to
/// [`PanelFocusMode::ActiveInput`].
pub const ACTIVE_INPUT_PROMOTION_BLUR_SUPPRESS_MS: u64 = 260;

/// Inputs deciding whether a periodic focus-poll tick should close transient popovers inside an
/// expanded floating panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransientPopoverPollInput {
    pub in_capsule: bool,
    pub closing_to_idle: bool,
    pub hover_expanded: bool,
    pub focus_mode: PanelFocusMode,
    pub passive_hook_supported: bool,
    pub now_focused: bool,
    pub last_window_focused: bool,
    pub in_open_blur_suppress_window: bool,
    pub clicked_outside: bool,
    pub has_anchor_target: bool,
    pub anchor_still_foreground: bool,
    pub anchor_switch_grace_elapsed: bool,
}

/// Evaluates whether a periodic focus-poll tick must dismiss transient popovers.
///
/// In [`PanelFocusMode::PassiveOverlay`] and capsule hover-expanded states, `now_focused == false`
/// is the expected non-activating steady state rather than a focus-loss event, so popovers and
/// dual-pane batch controls must remain open until an explicit outside pointer press or external
/// foreground window switch occurs.
pub const fn should_dismiss_transient_popovers_on_poll(input: TransientPopoverPollInput) -> bool {
    if input.in_capsule || input.closing_to_idle {
        return false;
    }
    if input.clicked_outside {
        return true;
    }
    if input.now_focused || input.in_open_blur_suppress_window {
        return false;
    }
    if matches!(input.focus_mode, PanelFocusMode::PassiveOverlay) && input.passive_hook_supported {
        return !input.hover_expanded
            && input.has_anchor_target
            && input.anchor_switch_grace_elapsed
            && !input.anchor_still_foreground;
    }
    if input.hover_expanded {
        return false;
    }
    input.last_window_focused
}

/// Trigger source requesting keyboard focus transfer inside the history panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchFocusTrigger {
    /// User explicitly left-clicked inside the search input bar.
    ExplicitPointerClick,
    /// User explicitly pressed `Ctrl+F` (or `Cmd+F` on macOS).
    ExplicitShortcut,
    /// Panel initialized, summoned via global hotkey, expanded from capsule, or returned from Settings.
    PanelSummonOrRestore,
    /// Global summon hotkey was physically released.
    HotkeyPhysicalRelease,
    /// An inline dialog, modal overlay, or editor surface was closed.
    SubmodalDismissed,
}

/// Decides whether the search text input is allowed to claim keyboard focus for `trigger`.
///
/// Search focus is strictly opt-in: only an explicit pointer click on the search slot or an
/// explicit `Ctrl/Cmd+F` shortcut focuses the text input; every automatic summon, restore,
/// hotkey release, or submodal exit keeps focus on the panel root handle so no unwanted caret
/// blinks and hover-expanded panels never lock open unexpectedly.
pub const fn should_focus_search_input(
    trigger: SearchFocusTrigger,
    arbiter_allows_focus: bool,
) -> bool {
    arbiter_allows_focus
        && matches!(
            trigger,
            SearchFocusTrigger::ExplicitPointerClick | SearchFocusTrigger::ExplicitShortcut
        )
}

/// Inputs deciding whether a capsule hover-expanded panel has been explicitly locked open by the
/// user or remains eligible for pointer-leave auto-collapse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoverExpandLockState {
    pub hover_expanded: bool,
    pub search_focused: bool,
    pub editing_inline: bool,
    pub on_settings: bool,
    pub window_pinned: bool,
}

/// Returns `true` when a hover-expanded panel should exit temporary hover-expand mode and promote
/// into a user-locked focused panel.
///
/// Passive OS foreground notifications (for example after dismissing an owned popup window) must
/// never clear `hover_expanded`; promotion occurs strictly when the user focuses the search input,
/// opens an inline form or modal, navigates to Settings, or pins the window.
pub const fn should_promote_hover_expanded_to_focused(state: HoverExpandLockState) -> bool {
    state.hover_expanded
        && (state.search_focused
            || state.editing_inline
            || state.on_settings
            || state.window_pinned)
}

/// Inputs deciding whether a hover-expanded panel should collapse back into the standby capsule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoverExpandedCollapseInput {
    pub lock: HoverExpandLockState,
    pub already_closing: bool,
    pub pointer_over_any_surface: bool,
    pub elapsed_since_leave: Option<Duration>,
    pub collapse_delay: Duration,
}

/// Evaluates whether a hover-expanded full panel should collapse back to the mini-capsule now.
///
/// Even if the process passively holds OS foreground focus, leaving the main panel, hover preview,
/// and external context menu surfaces for at least `collapse_delay` collapses the panel cleanly
/// whenever the user has not explicitly locked focus via [`should_promote_hover_expanded_to_focused`].
pub fn should_collapse_hover_expanded_panel(input: HoverExpandedCollapseInput) -> bool {
    if !input.lock.hover_expanded
        || should_promote_hover_expanded_to_focused(input.lock)
        || input.already_closing
        || input.pointer_over_any_surface
    {
        return false;
    }
    input
        .elapsed_since_leave
        .is_some_and(|elapsed| elapsed >= input.collapse_delay)
}

/// Progressive memory reclamation tiers while resting quietly in capsule or tray standby.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum IdleReclaimTier {
    /// Active panel or quiet standby for less than [`IDLE_LIGHT_RECLAIM_SECS`].
    #[default]
    Active,
    /// Quiet for at least [`IDLE_LIGHT_RECLAIM_SECS`]: lazy settings view, parsed preview cache,
    /// and editor buffers cleared.
    LightReclaimed,
    /// Quiet for at least [`IDLE_DEEP_RECLAIM_SECS`]: hidden hover preview window destroyed,
    /// GPU thumbnail textures dropped, SQLite caches shrunk, and OS working set trimmed.
    DeepReclaimed,
}

/// Evaluates whether a quiet standby duration crosses into the next memory reclamation tier.
pub fn next_idle_reclaim_tier(
    current: IdleReclaimTier,
    idle_elapsed: Duration,
) -> Option<IdleReclaimTier> {
    match current {
        IdleReclaimTier::Active if idle_elapsed >= Duration::from_secs(IDLE_LIGHT_RECLAIM_SECS) => {
            Some(IdleReclaimTier::LightReclaimed)
        }
        IdleReclaimTier::LightReclaimed
            if idle_elapsed >= Duration::from_secs(IDLE_DEEP_RECLAIM_SECS) =>
        {
            Some(IdleReclaimTier::DeepReclaimed)
        }
        _ => None,
    }
}

/// Adaptive event-pump interval policy that runs at 60Hz during active pointer/hotkey gestures
/// and backs off progressively in quiet capsule/tray standby to eliminate idle CPU wakeups.
pub fn compute_standby_poll_interval(
    active_gesture: bool,
    quiet_standby: bool,
    tier: IdleReclaimTier,
) -> Duration {
    if active_gesture {
        Duration::from_millis(16)
    } else if !quiet_standby {
        Duration::from_millis(32)
    } else {
        match tier {
            IdleReclaimTier::Active => Duration::from_millis(120),
            IdleReclaimTier::LightReclaimed => Duration::from_millis(240),
            IdleReclaimTier::DeepReclaimed => Duration::from_millis(360),
        }
    }
}

#[cfg(test)]
mod tests {
    use cbx_model::ClipboardWatchMode;

    use super::*;

    #[test]
    fn shortcut_labels_and_launch_policies_follow_semantic_capabilities() {
        let win = PlatformCapabilities::windows_desktop();
        let mac = PlatformCapabilities::macos_cocoa(true);
        let linux_x11 = PlatformCapabilities::linux_x11();
        let linux_wayland =
            PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::Unavailable);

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
            cbx_model::CUSTOM_SHADOW_MARGIN_LOGICAL
        );
        assert_eq!(
            hover_popup_shadow_margin_for(&mac),
            cbx_model::CUSTOM_SHADOW_MARGIN_LOGICAL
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
            cbx_model::HoverPopupSurfaceStrategy::FitToCardCustomShadow
        );
        assert!(!uses_fixed_hover_popup_canvas_for(&mac));
        assert!(uses_custom_hover_popup_shadow_for(&mac));
        assert_eq!(
            hover_popup_shadow_margin_for(&mac),
            cbx_model::CUSTOM_SHADOW_MARGIN_LOGICAL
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
            PlatformCapabilities::linux_wayland(
                true,
                ClipboardWatchMode::WaylandDataControlPolling,
            ),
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
    fn focus_policies_follow_strict_os_foreground_focus_capability() {
        let strict = PlatformCapabilities::windows_desktop();
        let merged_mac = PlatformCapabilities::macos_cocoa(true);
        let merged_linux = PlatformCapabilities::linux_x11();

        assert!(!is_panel_initially_focused_for(&strict, false, false));
        assert!(is_panel_initially_focused_for(&merged_linux, false, false));
        assert!(!is_panel_initially_focused_for(&merged_linux, false, true));

        assert!(!needs_window_active_poll_for(&strict, false, false, true));
        assert!(needs_window_active_poll_for(&strict, false, false, false));
        assert!(needs_window_active_poll_for(
            &merged_mac,
            false,
            false,
            true
        ));

        assert!(!resolve_panel_focus_for(&strict, false, true, true));
        assert!(resolve_panel_focus_for(&strict, true, false, false));
        assert!(resolve_panel_focus_for(&merged_linux, false, true, false));
        assert!(resolve_panel_focus_for(&merged_mac, false, false, true));

        assert!(!should_poll_hover_preview_activation_for(&strict));
        assert!(should_poll_hover_preview_activation_for(&merged_mac));
        assert!(should_poll_hover_preview_activation_for(&merged_linux));
    }

    #[test]
    fn custom_capability_toggles_drive_policy_independently_of_os_family() {
        let mut synthetic = PlatformCapabilities::linux_x11();
        synthetic.strict_os_foreground_focus = true;
        synthetic.primary_modifier_is_command = true;
        synthetic.remember_window_on_launch = true;

        assert_eq!(primary_shortcut_modifier_label_for(&synthetic), "Cmd");
        assert_eq!(platform_meta_key_label_for(&synthetic), "Cmd");
        assert!(should_remember_window_on_launch_for(&synthetic));
        assert!(!resolve_panel_focus_for(&synthetic, false, true, true));
        assert!(!should_poll_hover_preview_activation_for(&synthetic));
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
        assert!(uses_wayland_initial_client_decorations("Wayland"));
        assert!(should_restore_server_decorations_after_open("Wayland"));

        for other in ["X11", "headless", "", "Windows", "macOS"] {
            assert!(!uses_wayland_initial_client_decorations(other));
            assert!(!should_restore_server_decorations_after_open(other));
        }
    }

    #[test]
    fn blur_dismiss_respects_settings_and_exemption_guards() {
        assert!(should_dismiss_on_blur(false, false));
        assert!(!should_dismiss_on_blur(true, false));
        assert!(!should_dismiss_on_blur(false, true));
        assert!(!should_dismiss_on_blur(true, true));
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
    fn standby_poll_interval_backs_off_progressively_while_idle() {
        assert_eq!(
            compute_standby_poll_interval(true, false, IdleReclaimTier::Active),
            Duration::from_millis(16)
        );
        assert_eq!(
            compute_standby_poll_interval(false, false, IdleReclaimTier::Active),
            Duration::from_millis(32)
        );
        assert_eq!(
            compute_standby_poll_interval(false, true, IdleReclaimTier::Active),
            Duration::from_millis(120)
        );
        assert_eq!(
            compute_standby_poll_interval(false, true, IdleReclaimTier::LightReclaimed),
            Duration::from_millis(240)
        );
        assert_eq!(
            compute_standby_poll_interval(false, true, IdleReclaimTier::DeepReclaimed),
            Duration::from_millis(360)
        );
    }

    #[test]
    fn tray_menu_closes_on_outside_click_and_strict_os_foreground_loss() {
        let early = Duration::from_millis(40);
        let after_click_grace = Duration::from_millis(100);
        let after_blur_grace = Duration::from_millis(260);

        assert!(!should_close_tray_menu(
            early,
            true,
            false,
            false,
            true,
            Some(false),
        ));
        assert!(should_close_tray_menu(
            after_click_grace,
            true,
            true,
            true,
            true,
            Some(false),
        ));
        assert!(!should_close_tray_menu(
            after_click_grace,
            true,
            true,
            true,
            true,
            Some(true),
        ));
        assert!(should_close_tray_menu(
            after_blur_grace,
            true,
            false,
            true,
            false,
            None,
        ));
        assert!(!should_close_tray_menu(
            after_blur_grace,
            true,
            true,
            true,
            false,
            None,
        ));
        assert!(!should_close_tray_menu(
            after_blur_grace,
            false,
            false,
            true,
            false,
            None,
        ));
        assert!(should_close_tray_menu(
            after_blur_grace,
            false,
            false,
            false,
            false,
            None,
        ));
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
        assert!(!should_focus_search_input(
            SearchFocusTrigger::ExplicitPointerClick,
            false
        ));
        assert!(!should_focus_search_input(
            SearchFocusTrigger::ExplicitShortcut,
            false
        ));
    }

    #[test]
    fn counterexample_capsule_hover_expand_still_collapses_on_pointer_leave_after_passive_os_focus()
    {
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

        let delay = Duration::from_millis(260);
        assert!(!should_collapse_hover_expanded_panel(
            HoverExpandedCollapseInput {
                lock: unlocked,
                already_closing: false,
                pointer_over_any_surface: false,
                elapsed_since_leave: Some(Duration::from_millis(259)),
                collapse_delay: delay,
            }
        ));
        assert!(should_collapse_hover_expanded_panel(
            HoverExpandedCollapseInput {
                lock: unlocked,
                already_closing: false,
                pointer_over_any_surface: false,
                elapsed_since_leave: Some(delay),
                collapse_delay: delay,
            }
        ));

        // Once the user explicitly clicks the search box, pointer-leave auto-collapse pauses so
        // typing is never interrupted mid-sentence.
        let search_locked = HoverExpandLockState {
            search_focused: true,
            ..unlocked
        };
        assert!(should_promote_hover_expanded_to_focused(search_locked));
        assert!(!should_collapse_hover_expanded_panel(
            HoverExpandedCollapseInput {
                lock: search_locked,
                already_closing: false,
                pointer_over_any_surface: false,
                elapsed_since_leave: Some(Duration::from_millis(800)),
                collapse_delay: delay,
            }
        ));
    }

    #[test]
    fn property_hover_expanded_collapse_and_search_focus_gate_invariants() {
        let triggers = [
            SearchFocusTrigger::ExplicitPointerClick,
            SearchFocusTrigger::ExplicitShortcut,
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
                assert_eq!(got, arbiter_ok && is_explicit);
            }
        }

        let collapse_delay = Duration::from_millis(240);
        for mask in 0u32..128 {
            let hover_expanded = (mask & 1) != 0;
            let search_focused = (mask & 2) != 0;
            let editing_inline = (mask & 4) != 0;
            let on_settings = (mask & 8) != 0;
            let window_pinned = (mask & 16) != 0;
            let already_closing = (mask & 32) != 0;
            let pointer_over = (mask & 64) != 0;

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

            for elapsed_opt in [
                None,
                Some(Duration::from_millis(0)),
                Some(Duration::from_millis(239)),
                Some(Duration::from_millis(240)),
                Some(Duration::from_millis(600)),
            ] {
                let collapse = should_collapse_hover_expanded_panel(HoverExpandedCollapseInput {
                    lock,
                    already_closing,
                    pointer_over_any_surface: pointer_over,
                    elapsed_since_leave: elapsed_opt,
                    collapse_delay,
                });
                let expected = hover_expanded
                    && !any_user_lock
                    && !already_closing
                    && !pointer_over
                    && elapsed_opt.is_some_and(|d| d >= collapse_delay);
                assert_eq!(collapse, expected);
            }
        }
    }

    #[test]
    fn counterexample_orphaned_unfocused_full_panel_after_screen_capture_still_dismisses_on_outside_click()
     {
        // Reproduces the exact WeChat Alt+A screenshot bug where a non-hover full panel ended up
        // visible without OS foreground focus (`last_window_focused == false`) and without
        // `awaiting_initial_focus`, leaving outside mouse clicks unable to collapse it back into
        // the mini-capsule.
        let orphaned_idle = UnfocusedPanelDismissInput {
            in_capsule: false,
            closing_to_idle: false,
            hover_expanded: false,
            blur_exempt: false,
            on_settings: false,
            in_open_blur_suppress_window: false,
            last_window_focused: false,
            blur_debounce_elapsed: false,
            clicked_outside: false,
            outside_click_grace_elapsed: true,
        };
        assert_eq!(
            evaluate_unfocused_panel_dismiss(orphaned_idle),
            UnfocusedDismissDecision::KeepOpen
        );

        let clicked_elsewhere = UnfocusedPanelDismissInput {
            clicked_outside: true,
            ..orphaned_idle
        };
        assert_eq!(
            evaluate_unfocused_panel_dismiss(clicked_elsewhere),
            UnfocusedDismissDecision::DismissNow,
            "clicking outside an unfocused non-exempt full panel must always collapse it to standby"
        );

        // Hover-expanded panels also collapse immediately on an explicit outside click while
        // staying open during passive pointer browsing.
        let hover_browsing = UnfocusedPanelDismissInput {
            hover_expanded: true,
            clicked_outside: false,
            ..orphaned_idle
        };
        assert_eq!(
            evaluate_unfocused_panel_dismiss(hover_browsing),
            UnfocusedDismissDecision::KeepOpen
        );
        assert_eq!(
            evaluate_unfocused_panel_dismiss(UnfocusedPanelDismissInput {
                clicked_outside: true,
                ..hover_browsing
            }),
            UnfocusedDismissDecision::DismissNow
        );
    }

    #[test]
    fn property_unfocused_panel_dismiss_has_zero_outside_click_deadlock_states() {
        for mask in 0u32..1024 {
            let input = UnfocusedPanelDismissInput {
                in_capsule: (mask & 1) != 0,
                closing_to_idle: (mask & 2) != 0,
                hover_expanded: (mask & 4) != 0,
                blur_exempt: (mask & 8) != 0,
                on_settings: (mask & 16) != 0,
                in_open_blur_suppress_window: (mask & 32) != 0,
                last_window_focused: (mask & 64) != 0,
                blur_debounce_elapsed: (mask & 128) != 0,
                clicked_outside: (mask & 256) != 0,
                outside_click_grace_elapsed: (mask & 512) != 0,
            };
            let decision = evaluate_unfocused_panel_dismiss(input);

            if input.blur_exempt || input.on_settings {
                assert_eq!(decision, UnfocusedDismissDecision::ExemptResetFocus);
                continue;
            }
            if input.in_capsule || input.closing_to_idle || input.in_open_blur_suppress_window {
                assert_eq!(decision, UnfocusedDismissDecision::KeepOpen);
                continue;
            }

            // Core anti-deadlock invariant: any visible, non-closing, non-exempt history panel
            // past its open guards MUST dismiss immediately when the user clicks outside.
            if input.clicked_outside && input.outside_click_grace_elapsed {
                assert_eq!(
                    decision,
                    UnfocusedDismissDecision::DismissNow,
                    "deadlock detected for outside click state {input:?}"
                );
            }
        }
    }

    #[test]
    fn counterexample_idea_search_everywhere_summon_starts_in_passive_overlay_and_stays_open_while_anchor_lives()
     {
        assert_eq!(
            initial_panel_focus_mode(false),
            PanelFocusMode::PassiveOverlay
        );
        assert_eq!(initial_panel_focus_mode(true), PanelFocusMode::ActiveInput);

        // While IDEA's Search Everywhere remains the foreground anchor, the passive overlay stays
        // open without stealing focus, then dismisses on outside click or external window switch.
        let steady = PassiveOverlayDismissInput {
            in_capsule: false,
            closing_to_idle: false,
            hover_expanded: false,
            blur_exempt: false,
            on_settings: false,
            in_open_blur_suppress_window: false,
            clicked_outside: false,
            outside_click_grace_elapsed: true,
            has_anchor_target: true,
            anchor_still_foreground: true,
            anchor_switch_grace_elapsed: true,
        };
        assert!(!should_dismiss_passive_overlay(steady));

        assert!(should_dismiss_passive_overlay(PassiveOverlayDismissInput {
            clicked_outside: true,
            ..steady
        }));
        assert!(should_dismiss_passive_overlay(PassiveOverlayDismissInput {
            anchor_still_foreground: false,
            ..steady
        }));
    }

    #[test]
    fn property_passive_overlay_dismiss_never_deadlocks_and_honors_exemptions() {
        for mask in 0u32..2048 {
            let input = PassiveOverlayDismissInput {
                in_capsule: (mask & 1) != 0,
                closing_to_idle: (mask & 2) != 0,
                hover_expanded: (mask & 4) != 0,
                blur_exempt: (mask & 8) != 0,
                on_settings: (mask & 16) != 0,
                in_open_blur_suppress_window: (mask & 32) != 0,
                clicked_outside: (mask & 64) != 0,
                outside_click_grace_elapsed: (mask & 128) != 0,
                has_anchor_target: (mask & 256) != 0,
                anchor_still_foreground: (mask & 512) != 0,
                anchor_switch_grace_elapsed: (mask & 1024) != 0,
            };
            let dismiss = should_dismiss_passive_overlay(input);

            if input.blur_exempt
                || input.on_settings
                || input.in_capsule
                || input.closing_to_idle
                || input.in_open_blur_suppress_window
            {
                assert!(
                    !dismiss,
                    "exempt or hidden state must never dismiss: {input:?}"
                );
                continue;
            }
            if input.clicked_outside && input.outside_click_grace_elapsed {
                assert!(
                    dismiss,
                    "outside click past grace must always dismiss passive overlay: {input:?}"
                );
            }
        }
    }

    #[test]
    fn counterexample_pinned_passive_overlay_stays_open_but_releases_key_hook_on_external_activity()
    {
        let pinned_steady = PassiveOverlayDismissInput {
            in_capsule: false,
            closing_to_idle: false,
            hover_expanded: false,
            blur_exempt: true,
            on_settings: false,
            in_open_blur_suppress_window: false,
            clicked_outside: false,
            outside_click_grace_elapsed: true,
            has_anchor_target: true,
            anchor_still_foreground: true,
            anchor_switch_grace_elapsed: true,
        };
        assert!(!should_dismiss_passive_overlay(pinned_steady));
        assert!(!should_release_passive_overlay_key_on_external_activity(
            pinned_steady
        ));

        let outside_click = PassiveOverlayDismissInput {
            clicked_outside: true,
            ..pinned_steady
        };
        assert!(!should_dismiss_passive_overlay(outside_click));
        assert!(should_release_passive_overlay_key_on_external_activity(
            outside_click
        ));

        let external_window_switch = PassiveOverlayDismissInput {
            anchor_still_foreground: false,
            ..pinned_steady
        };
        assert!(!should_dismiss_passive_overlay(external_window_switch));
        assert!(should_release_passive_overlay_key_on_external_activity(
            external_window_switch
        ));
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
    fn counterexample_passive_overlay_unfocused_tick_preserves_batch_mode_and_popovers() {
        // Summoned dual-pane panel resting in PassiveOverlay has `now_focused == false` by design.
        // Periodic 30ms focus polls must never dismiss batch mode or popovers while the user
        // interacts inside the panel and the external anchor window has not changed.
        let passive_steady = TransientPopoverPollInput {
            in_capsule: false,
            closing_to_idle: false,
            hover_expanded: false,
            focus_mode: PanelFocusMode::PassiveOverlay,
            passive_hook_supported: true,
            now_focused: false,
            last_window_focused: false,
            in_open_blur_suppress_window: false,
            clicked_outside: false,
            has_anchor_target: true,
            anchor_still_foreground: true,
            anchor_switch_grace_elapsed: true,
        };
        assert!(!should_dismiss_transient_popovers_on_poll(passive_steady));

        // Clicking outside the panel immediately closes transient popovers.
        assert!(should_dismiss_transient_popovers_on_poll(
            TransientPopoverPollInput {
                clicked_outside: true,
                ..passive_steady
            }
        ));

        // Switching to a different external foreground window closes transient popovers.
        assert!(should_dismiss_transient_popovers_on_poll(
            TransientPopoverPollInput {
                anchor_still_foreground: false,
                ..passive_steady
            }
        ));

        // During asynchronous promotion from PassiveOverlay -> ActiveInput (`last_window_focused`
        // armed while `now_focused` has not settled yet), the promotion blur-suppression window
        // prevents premature dismissal of newly opened input modals (such as batch group creation).
        assert!(!should_dismiss_transient_popovers_on_poll(
            TransientPopoverPollInput {
                focus_mode: PanelFocusMode::ActiveInput,
                last_window_focused: true,
                in_open_blur_suppress_window: true,
                ..passive_steady
            }
        ));
    }

    #[test]
    fn counterexample_blind_drag_native_fallback_avoids_toolkit_move_on_macos_windows_and_x11() {
        use cbx_model::ClipboardWatchMode;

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

    #[test]
    fn property_transient_popover_poll_dismissal_invariants() {
        for mask in 0u16..(1u16 << 12) {
            let input = TransientPopoverPollInput {
                in_capsule: (mask & (1 << 0)) != 0,
                closing_to_idle: (mask & (1 << 1)) != 0,
                hover_expanded: (mask & (1 << 2)) != 0,
                focus_mode: if (mask & (1 << 3)) != 0 {
                    PanelFocusMode::ActiveInput
                } else {
                    PanelFocusMode::PassiveOverlay
                },
                passive_hook_supported: (mask & (1 << 4)) != 0,
                now_focused: (mask & (1 << 5)) != 0,
                last_window_focused: (mask & (1 << 6)) != 0,
                in_open_blur_suppress_window: (mask & (1 << 7)) != 0,
                clicked_outside: (mask & (1 << 8)) != 0,
                has_anchor_target: (mask & (1 << 9)) != 0,
                anchor_still_foreground: (mask & (1 << 10)) != 0,
                anchor_switch_grace_elapsed: (mask & (1 << 11)) != 0,
            };
            let dismiss = should_dismiss_transient_popovers_on_poll(input);

            if input.in_capsule || input.closing_to_idle {
                assert!(!dismiss);
                continue;
            }
            if input.clicked_outside {
                assert!(dismiss);
                continue;
            }
            if input.now_focused || input.in_open_blur_suppress_window {
                assert!(!dismiss);
                continue;
            }
            if input.hover_expanded {
                assert!(!dismiss);
                continue;
            }
            if matches!(input.focus_mode, PanelFocusMode::PassiveOverlay)
                && input.passive_hook_supported
            {
                let expected = input.has_anchor_target
                    && input.anchor_switch_grace_elapsed
                    && !input.anchor_still_foreground;
                assert_eq!(dismiss, expected);
            } else {
                assert_eq!(dismiss, input.last_window_focused);
            }
        }
    }
}
