//! Single Source of Truth (SSOT) platform capability, credential policy, and self-update contracts.
//!
//! Centralizes operating system classification, desktop display session protocols,
//! clipboard monitoring modes, background pasteboard privacy access behavior, self-update
//! installation strategies, structured three-state capability projections with explicit reasons,
//! and the unified [`PlatformCapabilities`] table consumed across crates without scattered
//! `target_os` conditionals.

use serde::{Deserialize, Serialize};

/// Logical shadow expansion margin reserved around transparent custom-shadow windows (Windows / macOS).
pub const CUSTOM_SHADOW_MARGIN_LOGICAL: f32 = 14.0;

/// Outward logical hit-slop extending full-panel borderless resize handles into the transparent
/// custom-shadow margin so edge and corner drags trigger reliably without stealing interior controls.
pub const RESIZE_HANDLE_OUTER_HIT_SLOP_LOGICAL: f32 = 6.0;

/// Target operating system family (SSOT).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OsKind {
    Windows,
    MacOs,
    Linux,
}

impl OsKind {
    pub const fn is_windows(self) -> bool {
        matches!(self, Self::Windows)
    }

    pub const fn is_macos(self) -> bool {
        matches!(self, Self::MacOs)
    }

    pub const fn is_linux(self) -> bool {
        matches!(self, Self::Linux)
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::MacOs => "macOS",
            Self::Linux => "Linux",
        }
    }

    /// Canonical lowercase OS identifier persisted in portable archive manifests.
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::MacOs => "macos",
            Self::Linux => "linux",
        }
    }

    /// Parses a portable OS identifier (`"windows"`, `"macos"`, `"darwin"`, `"linux"`).
    pub fn parse_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "windows" | "win32" | "win" => Some(Self::Windows),
            "macos" | "darwin" | "mac" => Some(Self::MacOs),
            "linux" => Some(Self::Linux),
            _ => None,
        }
    }

    /// Resolves [`OsKind`] from `std::env::consts::OS` without `cfg(target_os)` conditionals.
    pub fn from_std_env() -> Self {
        match std::env::consts::OS {
            "macos" => Self::MacOs,
            "linux" => Self::Linux,
            _ => Self::Windows,
        }
    }
}

/// Resolves the canonical signed release manifest asset key (e.g. `"windows-x86_64"`) for `(os, arch)`.
pub fn release_platform_key_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("windows", "x86_64") => Some("windows-x86_64"),
        ("windows", "aarch64") => Some("windows-aarch64"),
        ("macos", "aarch64") => Some("macos-aarch64"),
        ("macos", "x86_64") => Some("macos-x86_64"),
        ("linux", "x86_64") => Some("linux-x86_64"),
        ("linux", "aarch64") => Some("linux-aarch64"),
        _ => None,
    }
}

/// Resolves the canonical signed release manifest asset key for the active runtime environment.
pub fn current_release_platform_key() -> Option<&'static str> {
    release_platform_key_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// Standardized desktop display session protocol classification (SSOT).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DisplaySession {
    WindowsWin32,
    MacOsCocoa,
    LinuxX11,
    LinuxWaylandWithXWayland,
    LinuxWaylandPure,
}

impl DisplaySession {
    pub const fn os_kind(self) -> OsKind {
        match self {
            Self::WindowsWin32 => OsKind::Windows,
            Self::MacOsCocoa => OsKind::MacOs,
            Self::LinuxX11 | Self::LinuxWaylandWithXWayland | Self::LinuxWaylandPure => {
                OsKind::Linux
            }
        }
    }

    pub const fn is_wayland(self) -> bool {
        matches!(
            self,
            Self::LinuxWaylandWithXWayland | Self::LinuxWaylandPure
        )
    }

    pub const fn is_x11(self) -> bool {
        matches!(self, Self::LinuxX11)
    }

    pub const fn has_x11_bridge(self) -> bool {
        matches!(self, Self::LinuxX11 | Self::LinuxWaylandWithXWayland)
    }

    pub const fn display_label(self) -> &'static str {
        match self {
            Self::WindowsWin32 => "Windows Desktop (Win32)",
            Self::MacOsCocoa => "macOS Cocoa",
            Self::LinuxX11 => "Linux X11",
            Self::LinuxWaylandWithXWayland => "Linux Wayland (XWayland)",
            Self::LinuxWaylandPure => "Linux Wayland (Pure)",
        }
    }
}

/// Background clipboard monitoring mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClipboardWatchMode {
    /// OS native event listener or low-overhead change-count watcher (Win32 / macOS / X11).
    EventDriven,
    /// Native Wayland `ext-data-control-v1` / `zwlr-data-control-v1` streaming event watch.
    WaylandDataControlEventStream,
    /// Wayland controlled polling fallback (`wl-paste` / `data-control` probe).
    WaylandDataControlPolling,
    /// Wayland compositor restricts background clipboard observation (e.g. GNOME without data-control).
    WaylandCompositorRestricted,
    /// Background clipboard access is unavailable in the current session.
    Unavailable,
}

impl ClipboardWatchMode {
    pub const fn is_available(self) -> bool {
        matches!(
            self,
            Self::EventDriven
                | Self::WaylandDataControlEventStream
                | Self::WaylandDataControlPolling
        )
    }
}

/// OS pasteboard background read authorization state (such as macOS 15.4+ / Tahoe `NSPasteboard.accessBehavior`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ClipboardAccessPermission {
    /// Background pasteboard reads proceed silently without user prompts.
    #[default]
    Granted,
    /// OS prompts the user on background pasteboard reads (`NSPasteboardAccessBehaviorAsk`).
    PromptOnBackgroundRead,
    /// OS blocks programmatic pasteboard reads (`NSPasteboardAccessBehaviorAlwaysDeny`).
    Denied,
}

/// Structured reason explaining why a platform capability operates in degraded or conditional mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CapabilityDegradeReason {
    RequiresCompositorSupport,
    RequiresPortalPermission,
    RequiresAccessibilityPermission,
    RequiresClipboardAccessPermission,
    AdaptivePollingFallback,
    WaylandXWaylandBridge,
    VolatileAppSigningIdentity,
    UnprotectedLocalFallback,
    RdpOrVirtualSession,
}

impl CapabilityDegradeReason {
    /// Canonical bilingual locale catalog key describing this degradation reason.
    pub const fn locale_key(self) -> &'static str {
        match self {
            Self::RequiresCompositorSupport => "capabilities.degrade.requires_compositor_support",
            Self::RequiresPortalPermission => "capabilities.degrade.requires_portal_permission",
            Self::RequiresAccessibilityPermission => {
                "capabilities.degrade.requires_accessibility_permission"
            }
            Self::RequiresClipboardAccessPermission => {
                "capabilities.degrade.requires_clipboard_access_permission"
            }
            Self::AdaptivePollingFallback => "capabilities.degrade.adaptive_polling_fallback",
            Self::WaylandXWaylandBridge => "capabilities.degrade.wayland_xwayland_bridge",
            Self::VolatileAppSigningIdentity => {
                "capabilities.degrade.volatile_app_signing_identity"
            }
            Self::UnprotectedLocalFallback => "capabilities.degrade.unprotected_local_fallback",
            Self::RdpOrVirtualSession => "capabilities.degrade.rdp_or_virtual_session",
        }
    }
}

/// Structured reason explaining why a platform capability is unavailable in the current desktop session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CapabilityBlockReason {
    MissingAccessibilityPermission,
    ClipboardAccessDenied,
    CompositorProtocolMissing,
    WaylandFocusIsolation,
    WaylandGlobalHotkeyRestricted,
    WaylandDragProtocolUnavailable,
    SecureEventInputActive,
    UnsupportedByDisplayServer,
    ClipboardWatchUnavailable,
}

impl CapabilityBlockReason {
    /// Canonical bilingual locale catalog key describing this block reason.
    pub const fn locale_key(self) -> &'static str {
        match self {
            Self::MissingAccessibilityPermission => {
                "capabilities.block.missing_accessibility_permission"
            }
            Self::ClipboardAccessDenied => "capabilities.block.clipboard_access_denied",
            Self::CompositorProtocolMissing => "capabilities.block.compositor_protocol_missing",
            Self::WaylandFocusIsolation => "capabilities.block.wayland_focus_isolation",
            Self::WaylandGlobalHotkeyRestricted => {
                "capabilities.block.wayland_global_hotkey_restricted"
            }
            Self::WaylandDragProtocolUnavailable => {
                "capabilities.block.wayland_drag_protocol_unavailable"
            }
            Self::SecureEventInputActive => "capabilities.block.secure_event_input_active",
            Self::UnsupportedByDisplayServer => "capabilities.block.unsupported_by_display_server",
            Self::ClipboardWatchUnavailable => "capabilities.block.clipboard_watch_unavailable",
        }
    }
}

/// Three-state UI capability projection carrying explicit structured degradation or block reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CapabilityState {
    Supported,
    Degraded { reason: CapabilityDegradeReason },
    Unsupported { reason: CapabilityBlockReason },
}

impl CapabilityState {
    pub const fn is_supported(self) -> bool {
        matches!(self, Self::Supported)
    }

    pub const fn is_degraded(self) -> bool {
        matches!(self, Self::Degraded { .. })
    }

    pub const fn is_unsupported(self) -> bool {
        matches!(self, Self::Unsupported { .. })
    }

    pub const fn is_usable(self) -> bool {
        matches!(self, Self::Supported | Self::Degraded { .. })
    }

    pub const fn degrade_reason(self) -> Option<CapabilityDegradeReason> {
        match self {
            Self::Degraded { reason } => Some(reason),
            _ => None,
        }
    }

    pub const fn block_reason(self) -> Option<CapabilityBlockReason> {
        match self {
            Self::Unsupported { reason } => Some(reason),
            _ => None,
        }
    }

    /// Returns the bilingual locale key explaining a degraded or unsupported state, or `None` when supported.
    pub const fn reason_locale_key(self) -> Option<&'static str> {
        match self {
            Self::Supported => None,
            Self::Degraded { reason } => Some(reason.locale_key()),
            Self::Unsupported { reason } => Some(reason.locale_key()),
        }
    }
}

/// Cross-platform self-update installation strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SelfUpdateStrategy {
    AtomicBinarySwap,
    MacOsAppBundleTransaction,
    LinuxAppImageSwap,
    ExternalManual,
}

impl SelfUpdateStrategy {
    pub const fn supports_in_app_update(self) -> bool {
        !matches!(self, Self::ExternalManual)
    }
}

/// Credential storage strategy governing legacy key migration and trusted vault DEK caching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SecretStorePolicy {
    OsKeyring,
    LocalProtectedFileWithKeyringMigration,
}

impl SecretStorePolicy {
    pub const fn supports_trusted_vault_keyring(self) -> bool {
        matches!(self, Self::OsKeyring)
    }

    /// Returns `true` when persistent portal or vault tokens may be safely cached in the OS keyring.
    pub const fn allows_persistent_tokens(self) -> bool {
        matches!(self, Self::OsKeyring)
    }
}

/// Host window sizing and shadow strategy for the hover preview popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HoverPopupSurfaceStrategy {
    /// Fixed maximum-size canvas with GPUI custom shadow and native hit-test passthrough outside the card.
    FixedCanvasWithHitTestPassthrough,
    /// Card-fitted window expanded by the transparent custom-shadow margin with GPUI-rendered shadow
    /// and native WindowServer shadow disabled (avoids `NSWindowStyleMask::Titled` rim borders on macOS).
    FitToCardCustomShadow,
    /// Card-fitted zero-margin window relying on the desktop compositor's native drop shadow.
    FitToCardNativeShadow,
}

/// Cross-platform desktop capability matrix (SSOT).
#[derive(Debug, Clone, PartialEq)]
pub struct PlatformCapabilities {
    pub session: DisplaySession,
    pub clipboard_watch_mode: ClipboardWatchMode,
    pub clipboard_access_permission: ClipboardAccessPermission,
    pub accessibility_granted: bool,
    pub auto_paste: bool,
    pub auto_paste_requires_portal: bool,
    pub foreground_window_capture: bool,
    pub confidential_marker_probe: bool,
    pub global_hotkey_supported: bool,
    pub portal_global_shortcuts: bool,
    pub global_hotkey_capture_hook: bool,
    pub passive_overlay_key_hook: bool,
    pub native_drag_out: bool,
    pub absolute_screen_coords: bool,
    pub edge_capsule_docking: bool,
    pub foreground_caret_tracking: bool,
    pub custom_shadow_margin_logical: f32,
    pub hover_popup_strategy: HoverPopupSurfaceStrategy,
    pub native_window_resize: bool,
    pub toolkit_window_move_for_stickers: bool,
    pub atomic_window_transition: bool,
    pub prefer_semibold_for_ui_bold: bool,
    pub capture_protection_supported: bool,
    pub strict_os_foreground_focus: bool,
    pub remember_window_on_launch: bool,
    pub primary_modifier_is_command: bool,
    pub uses_native_tray_menu: bool,
    pub prefer_ephemeral_ui_worker: bool,
    pub daemon_requires_main_thread_event_pump: bool,
    pub native_standby_capsule: bool,
    pub ephemeral_ui_worker_warm_standby_secs: u64,
    pub deep_idle_hidden_window_teardown: bool,
    pub secret_store_policy: SecretStorePolicy,
}

impl PlatformCapabilities {
    pub const fn windows_desktop() -> Self {
        Self {
            session: DisplaySession::WindowsWin32,
            clipboard_watch_mode: ClipboardWatchMode::EventDriven,
            clipboard_access_permission: ClipboardAccessPermission::Granted,
            accessibility_granted: true,
            auto_paste: true,
            auto_paste_requires_portal: false,
            foreground_window_capture: true,
            confidential_marker_probe: true,
            global_hotkey_supported: true,
            portal_global_shortcuts: false,
            global_hotkey_capture_hook: true,
            passive_overlay_key_hook: true,
            native_drag_out: true,
            absolute_screen_coords: true,
            edge_capsule_docking: true,
            foreground_caret_tracking: true,
            custom_shadow_margin_logical: CUSTOM_SHADOW_MARGIN_LOGICAL,
            hover_popup_strategy: HoverPopupSurfaceStrategy::FixedCanvasWithHitTestPassthrough,
            native_window_resize: true,
            toolkit_window_move_for_stickers: false,
            atomic_window_transition: true,
            prefer_semibold_for_ui_bold: true,
            capture_protection_supported: true,
            strict_os_foreground_focus: true,
            remember_window_on_launch: false,
            primary_modifier_is_command: false,
            uses_native_tray_menu: false,
            prefer_ephemeral_ui_worker: false,
            daemon_requires_main_thread_event_pump: false,
            native_standby_capsule: false,
            ephemeral_ui_worker_warm_standby_secs: 0,
            deep_idle_hidden_window_teardown: false,
            secret_store_policy: SecretStorePolicy::OsKeyring,
        }
    }

    pub const fn macos_cocoa(accessibility_granted: bool) -> Self {
        Self {
            session: DisplaySession::MacOsCocoa,
            clipboard_watch_mode: ClipboardWatchMode::EventDriven,
            clipboard_access_permission: ClipboardAccessPermission::Granted,
            accessibility_granted,
            auto_paste: accessibility_granted,
            auto_paste_requires_portal: false,
            foreground_window_capture: true,
            confidential_marker_probe: true,
            global_hotkey_supported: true,
            portal_global_shortcuts: false,
            global_hotkey_capture_hook: false,
            passive_overlay_key_hook: false,
            native_drag_out: true,
            absolute_screen_coords: true,
            edge_capsule_docking: true,
            foreground_caret_tracking: accessibility_granted,
            custom_shadow_margin_logical: CUSTOM_SHADOW_MARGIN_LOGICAL,
            hover_popup_strategy: HoverPopupSurfaceStrategy::FitToCardCustomShadow,
            native_window_resize: true,
            toolkit_window_move_for_stickers: true,
            atomic_window_transition: false,
            prefer_semibold_for_ui_bold: false,
            capture_protection_supported: true,
            strict_os_foreground_focus: false,
            remember_window_on_launch: true,
            primary_modifier_is_command: true,
            uses_native_tray_menu: true,
            prefer_ephemeral_ui_worker: true,
            daemon_requires_main_thread_event_pump: true,
            native_standby_capsule: true,
            ephemeral_ui_worker_warm_standby_secs: 20,
            deep_idle_hidden_window_teardown: true,
            secret_store_policy: SecretStorePolicy::LocalProtectedFileWithKeyringMigration,
        }
    }

    pub const fn linux_x11() -> Self {
        Self {
            session: DisplaySession::LinuxX11,
            clipboard_watch_mode: ClipboardWatchMode::EventDriven,
            clipboard_access_permission: ClipboardAccessPermission::Granted,
            accessibility_granted: true,
            auto_paste: true,
            auto_paste_requires_portal: false,
            foreground_window_capture: true,
            confidential_marker_probe: true,
            global_hotkey_supported: true,
            portal_global_shortcuts: false,
            global_hotkey_capture_hook: false,
            passive_overlay_key_hook: false,
            native_drag_out: true,
            absolute_screen_coords: true,
            edge_capsule_docking: true,
            foreground_caret_tracking: false,
            custom_shadow_margin_logical: 0.0,
            hover_popup_strategy: HoverPopupSurfaceStrategy::FitToCardNativeShadow,
            native_window_resize: true,
            toolkit_window_move_for_stickers: true,
            atomic_window_transition: false,
            prefer_semibold_for_ui_bold: false,
            capture_protection_supported: false,
            strict_os_foreground_focus: false,
            remember_window_on_launch: false,
            primary_modifier_is_command: false,
            uses_native_tray_menu: true,
            prefer_ephemeral_ui_worker: true,
            daemon_requires_main_thread_event_pump: false,
            native_standby_capsule: false,
            ephemeral_ui_worker_warm_standby_secs: 0,
            deep_idle_hidden_window_teardown: true,
            secret_store_policy: SecretStorePolicy::OsKeyring,
        }
    }

    pub const fn linux_wayland(
        has_xwayland: bool,
        clipboard_watch_mode: ClipboardWatchMode,
    ) -> Self {
        Self {
            session: if has_xwayland {
                DisplaySession::LinuxWaylandWithXWayland
            } else {
                DisplaySession::LinuxWaylandPure
            },
            clipboard_watch_mode,
            clipboard_access_permission: ClipboardAccessPermission::Granted,
            accessibility_granted: true,
            auto_paste: false,
            auto_paste_requires_portal: false,
            foreground_window_capture: false,
            confidential_marker_probe: clipboard_watch_mode.is_available(),
            global_hotkey_supported: false,
            portal_global_shortcuts: false,
            global_hotkey_capture_hook: false,
            passive_overlay_key_hook: false,
            // Native Wayland clients bind `wl_surface` + `LinuxWaylandDragBackend`, which cannot
            // drive cross-compositor X11 XDND even when XWayland is present. Only native X11 or
            // explicit XWayland-forced launches wire `LinuxX11DragBackend` and enable drag-out.
            native_drag_out: false,
            absolute_screen_coords: has_xwayland,
            edge_capsule_docking: false,
            foreground_caret_tracking: false,
            custom_shadow_margin_logical: 0.0,
            hover_popup_strategy: HoverPopupSurfaceStrategy::FitToCardNativeShadow,
            native_window_resize: false,
            toolkit_window_move_for_stickers: true,
            atomic_window_transition: false,
            prefer_semibold_for_ui_bold: false,
            capture_protection_supported: false,
            strict_os_foreground_focus: false,
            remember_window_on_launch: false,
            primary_modifier_is_command: false,
            uses_native_tray_menu: true,
            prefer_ephemeral_ui_worker: true,
            daemon_requires_main_thread_event_pump: false,
            native_standby_capsule: false,
            ephemeral_ui_worker_warm_standby_secs: 0,
            deep_idle_hidden_window_teardown: true,
            secret_store_policy: SecretStorePolicy::OsKeyring,
        }
    }

    pub const fn with_secret_store_policy(mut self, policy: SecretStorePolicy) -> Self {
        self.secret_store_policy = policy;
        self
    }

    pub const fn with_portal_global_shortcuts(mut self, supported: bool) -> Self {
        self.portal_global_shortcuts = supported;
        self
    }

    pub const fn with_clipboard_access_permission(
        mut self,
        permission: ClipboardAccessPermission,
    ) -> Self {
        self.clipboard_access_permission = permission;
        self
    }

    pub const fn with_wayland_portal_auto_paste(mut self, supported: bool) -> Self {
        if supported {
            self.auto_paste = true;
            self.auto_paste_requires_portal = true;
        }
        self
    }

    pub const fn requires_clipboard_access_permission(&self) -> bool {
        !matches!(
            self.clipboard_access_permission,
            ClipboardAccessPermission::Granted
        )
    }

    pub const fn supports_trusted_vault_keyring(&self) -> bool {
        self.secret_store_policy.supports_trusted_vault_keyring()
    }

    pub const fn os_kind(&self) -> OsKind {
        self.session.os_kind()
    }

    pub const fn display_label(&self) -> &'static str {
        self.session.display_label()
    }

    pub const fn is_restricted_wayland(&self) -> bool {
        self.session.is_wayland() && !self.auto_paste
    }

    pub const fn requires_accessibility_permission(&self) -> bool {
        matches!(self.session, DisplaySession::MacOsCocoa) && !self.accessibility_granted
    }

    pub const fn requires_wayland_toggle_binding(&self) -> bool {
        self.session.is_wayland() && !self.global_hotkey_supported && !self.portal_global_shortcuts
    }

    /// Returns `true` when the main floating panel must use WM-managed `WindowKind::Floating`
    /// rather than override-redirect `WindowKind::PopUp` so 8-edge resize and focus tracking work.
    pub const fn uses_floating_main_panel_window(&self) -> bool {
        self.session.is_x11()
    }

    /// Returns `true` when blind-drag window moves must route through toolkit `xdg_toplevel.move`
    /// rather than direct OS native drag APIs.
    pub const fn uses_toolkit_window_move_for_blind_drag(&self) -> bool {
        self.session.is_wayland()
    }

    /// Returns `true` when login autostart settings should surface the Wayland compositor /
    /// Background Portal hint banner.
    pub const fn requires_autostart_portal_hint(&self) -> bool {
        self.session.is_wayland()
    }

    pub const fn has_custom_shadow_margin(&self) -> bool {
        self.custom_shadow_margin_logical > 0.0
    }

    pub const fn supports_passive_overlay_key_hook(&self) -> bool {
        self.passive_overlay_key_hook
    }

    /// Returns whether this platform should run a thin background daemon with zero GPU/UI
    /// dependencies and spawn an ephemeral GPUI UI worker process on demand.
    pub const fn prefers_ephemeral_ui_worker(&self) -> bool {
        self.prefer_ephemeral_ui_worker
    }

    /// Returns whether the resident thin daemon must pump a lightweight main-thread OS event loop
    /// to service status-bar menus, global hotkeys, and native standby capsule interactions.
    pub const fn daemon_requires_main_thread_event_pump(&self) -> bool {
        self.daemon_requires_main_thread_event_pump
    }

    /// Returns whether the resident thin daemon renders a native zero-GPU edge capsule while the
    /// ephemeral GPUI UI worker is exited during deep standby.
    pub const fn supports_native_standby_capsule(&self) -> bool {
        self.native_standby_capsule
    }

    /// Seconds the ephemeral UI worker stays warm in standby after dismissal before handing off
    /// to the resident zero-GPU daemon and exiting (`0` exits immediately on dismissal).
    pub const fn ephemeral_ui_worker_warm_standby_secs(&self) -> u64 {
        self.ephemeral_ui_worker_warm_standby_secs
    }

    /// Returns whether 60s deep standby should tear down an already-hidden resident main window
    /// to reclaim unified GPU swapchain and sprite-atlas memory until the next summon.
    pub const fn prefers_deep_idle_hidden_window_teardown(&self) -> bool {
        self.deep_idle_hidden_window_teardown
    }

    /// Returns whether the history panel can be opened and summoned without claiming OS foreground
    /// application focus (`WindowOptions::focus = false`), either via a passive low-level keyboard
    /// hook (Windows) or a non-activating key panel (macOS `NSPanel`).
    pub const fn supports_non_activating_panel_summon(&self) -> bool {
        self.passive_overlay_key_hook || matches!(self.session, DisplaySession::MacOsCocoa)
    }

    pub const fn uses_fixed_hover_popup_canvas(&self) -> bool {
        matches!(
            self.hover_popup_strategy,
            HoverPopupSurfaceStrategy::FixedCanvasWithHitTestPassthrough
        )
    }

    /// Returns `true` when the hover preview popup reserves the transparent custom-shadow margin
    /// and renders GPUI popover shadows instead of relying on native OS window shadows.
    pub const fn uses_custom_hover_popup_shadow(&self) -> bool {
        matches!(
            self.hover_popup_strategy,
            HoverPopupSurfaceStrategy::FixedCanvasWithHitTestPassthrough
                | HoverPopupSurfaceStrategy::FitToCardCustomShadow
        )
    }

    pub const fn native_drag_state(&self) -> CapabilityState {
        if self.native_drag_out {
            if self.session.is_wayland() {
                CapabilityState::Degraded {
                    reason: CapabilityDegradeReason::WaylandXWaylandBridge,
                }
            } else {
                CapabilityState::Supported
            }
        } else if self.session.is_wayland() {
            CapabilityState::Unsupported {
                reason: CapabilityBlockReason::WaylandDragProtocolUnavailable,
            }
        } else {
            CapabilityState::Unsupported {
                reason: CapabilityBlockReason::UnsupportedByDisplayServer,
            }
        }
    }

    pub const fn clipboard_watch_state(&self) -> CapabilityState {
        match self.clipboard_access_permission {
            ClipboardAccessPermission::Denied => {
                return CapabilityState::Unsupported {
                    reason: CapabilityBlockReason::ClipboardAccessDenied,
                };
            }
            ClipboardAccessPermission::PromptOnBackgroundRead => {
                return CapabilityState::Degraded {
                    reason: CapabilityDegradeReason::RequiresClipboardAccessPermission,
                };
            }
            ClipboardAccessPermission::Granted => {}
        }
        match self.clipboard_watch_mode {
            ClipboardWatchMode::EventDriven | ClipboardWatchMode::WaylandDataControlEventStream => {
                CapabilityState::Supported
            }
            ClipboardWatchMode::WaylandDataControlPolling => CapabilityState::Degraded {
                reason: CapabilityDegradeReason::AdaptivePollingFallback,
            },
            ClipboardWatchMode::WaylandCompositorRestricted => CapabilityState::Unsupported {
                reason: CapabilityBlockReason::CompositorProtocolMissing,
            },
            ClipboardWatchMode::Unavailable => CapabilityState::Unsupported {
                reason: CapabilityBlockReason::ClipboardWatchUnavailable,
            },
        }
    }

    pub const fn auto_paste_state(&self) -> CapabilityState {
        if self.auto_paste {
            if self.auto_paste_requires_portal {
                CapabilityState::Degraded {
                    reason: CapabilityDegradeReason::RequiresPortalPermission,
                }
            } else {
                CapabilityState::Supported
            }
        } else if self.requires_accessibility_permission() {
            CapabilityState::Degraded {
                reason: CapabilityDegradeReason::RequiresAccessibilityPermission,
            }
        } else if self.session.is_wayland() {
            CapabilityState::Unsupported {
                reason: CapabilityBlockReason::WaylandFocusIsolation,
            }
        } else {
            CapabilityState::Unsupported {
                reason: CapabilityBlockReason::UnsupportedByDisplayServer,
            }
        }
    }

    pub const fn global_hotkey_state(&self) -> CapabilityState {
        if self.global_hotkey_supported {
            CapabilityState::Supported
        } else if self.portal_global_shortcuts {
            CapabilityState::Degraded {
                reason: CapabilityDegradeReason::RequiresPortalPermission,
            }
        } else if self.session.is_wayland() {
            CapabilityState::Unsupported {
                reason: CapabilityBlockReason::WaylandGlobalHotkeyRestricted,
            }
        } else {
            CapabilityState::Unsupported {
                reason: CapabilityBlockReason::UnsupportedByDisplayServer,
            }
        }
    }

    pub const fn foreground_caret_state(&self) -> CapabilityState {
        if self.foreground_caret_tracking {
            CapabilityState::Supported
        } else if self.requires_accessibility_permission() {
            CapabilityState::Degraded {
                reason: CapabilityDegradeReason::RequiresAccessibilityPermission,
            }
        } else {
            CapabilityState::Unsupported {
                reason: CapabilityBlockReason::UnsupportedByDisplayServer,
            }
        }
    }

    pub const fn capture_protection_state(&self) -> CapabilityState {
        if self.capture_protection_supported {
            CapabilityState::Supported
        } else if self.session.is_x11() {
            CapabilityState::Degraded {
                reason: CapabilityDegradeReason::RequiresCompositorSupport,
            }
        } else {
            CapabilityState::Unsupported {
                reason: CapabilityBlockReason::UnsupportedByDisplayServer,
            }
        }
    }

    pub const fn secret_store_state(&self) -> CapabilityState {
        match self.secret_store_policy {
            SecretStorePolicy::OsKeyring => CapabilityState::Supported,
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration => {
                if matches!(self.session, DisplaySession::MacOsCocoa) {
                    CapabilityState::Degraded {
                        reason: CapabilityDegradeReason::VolatileAppSigningIdentity,
                    }
                } else {
                    CapabilityState::Degraded {
                        reason: CapabilityDegradeReason::UnprotectedLocalFallback,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(ClipboardWatchMode::WaylandDataControlPolling.is_available());
        assert!(!ClipboardWatchMode::WaylandCompositorRestricted.is_available());
        assert!(!ClipboardWatchMode::Unavailable.is_available());

        assert!(SelfUpdateStrategy::AtomicBinarySwap.supports_in_app_update());
        assert!(SelfUpdateStrategy::MacOsAppBundleTransaction.supports_in_app_update());
        assert!(SelfUpdateStrategy::LinuxAppImageSwap.supports_in_app_update());
        assert!(!SelfUpdateStrategy::ExternalManual.supports_in_app_update());

        assert!(SecretStorePolicy::OsKeyring.supports_trusted_vault_keyring());
        assert!(SecretStorePolicy::OsKeyring.allows_persistent_tokens());
        assert!(
            !SecretStorePolicy::LocalProtectedFileWithKeyringMigration
                .supports_trusted_vault_keyring()
        );
        assert!(
            !SecretStorePolicy::LocalProtectedFileWithKeyringMigration.allows_persistent_tokens()
        );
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

        let xwayland = PlatformCapabilities::linux_wayland(
            true,
            ClipboardWatchMode::WaylandDataControlPolling,
        );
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

        let gnome_wayland = PlatformCapabilities::linux_wayland(
            false,
            ClipboardWatchMode::WaylandCompositorRestricted,
        );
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

        let pure_poll = PlatformCapabilities::linux_wayland(
            false,
            ClipboardWatchMode::WaylandDataControlPolling,
        );
        assert!(pure_poll.confidential_marker_probe);

        let xwayland_restricted = PlatformCapabilities::linux_wayland(
            true,
            ClipboardWatchMode::WaylandCompositorRestricted,
        );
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
    fn counterexample_deep_idle_hidden_window_teardown_enabled_on_macos_and_linux_only() {
        assert!(
            !PlatformCapabilities::windows_desktop().prefers_deep_idle_hidden_window_teardown()
        );
        assert!(
            PlatformCapabilities::macos_cocoa(false).prefers_deep_idle_hidden_window_teardown()
        );
        assert!(PlatformCapabilities::macos_cocoa(true).prefers_deep_idle_hidden_window_teardown());
        assert!(PlatformCapabilities::linux_x11().prefers_deep_idle_hidden_window_teardown());
        assert!(
            PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::Unavailable)
                .prefers_deep_idle_hidden_window_teardown()
        );
    }

    #[test]
    fn counterexample_macos_enables_dual_process_native_capsule_and_warm_standby_grace() {
        let mac = PlatformCapabilities::macos_cocoa(true);
        assert!(mac.prefers_ephemeral_ui_worker());
        assert!(mac.uses_native_tray_menu);
        assert!(mac.daemon_requires_main_thread_event_pump());
        assert!(mac.supports_native_standby_capsule());
        assert_eq!(mac.ephemeral_ui_worker_warm_standby_secs(), 20);

        let win = PlatformCapabilities::windows_desktop();
        assert!(!win.prefers_ephemeral_ui_worker());
        assert!(!win.daemon_requires_main_thread_event_pump());
        assert!(!win.supports_native_standby_capsule());
        assert_eq!(win.ephemeral_ui_worker_warm_standby_secs(), 0);

        let linux = PlatformCapabilities::linux_x11();
        assert!(linux.prefers_ephemeral_ui_worker());
        assert!(!linux.daemon_requires_main_thread_event_pump());
        assert!(!linux.supports_native_standby_capsule());
        assert_eq!(linux.ephemeral_ui_worker_warm_standby_secs(), 0);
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
        let pure_wayland = PlatformCapabilities::linux_wayland(
            false,
            ClipboardWatchMode::WaylandCompositorRestricted,
        );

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
}
