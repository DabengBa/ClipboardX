//! macOS CoreGraphics physical keyboard/mouse polling, Accessibility trust checks, thread-safe
//! synthetic paste/key-tap injection (`Cmd+V` / `Ctrl+Shift+V` / `Tab` / `Enter` via `CGEventPost`),
//! and four-slot `global-hotkey` registration (`InputBackend`).

#[cfg(target_os = "macos")]
use std::sync::Mutex;
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use cbx_model::{HotkeyEventKind, MouseTriggerButton, PlatformError, SimulatedKey};
#[cfg(target_os = "macos")]
use cbx_platform_shared::{
    GlobalHotkeyDispatchSlot, HotkeyDispatchGenerationGuard, HotkeySlotSpecsWithQueue,
    macos_virtual_keycode, parse_hotkey_spec, plan_and_register_hotkey_slots_with_queue,
};
use cbx_platform_shared::{
    HotkeyModifiers, HotkeyRegistrationIssueCallback, HotkeySubscription, InputBackend,
    MACOS_VK_RETURN, MACOS_VK_TAB, PasteShortcut,
};
#[cfg(target_os = "macos")]
use global_hotkey::hotkey::HotKey;
#[cfg(target_os = "macos")]
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

#[cfg(target_os = "macos")]
use crate::ffi::ax_cg;

/// CoreGraphics Shift modifier mask (`kCGEventFlagMaskShift`).
pub const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
/// CoreGraphics Control modifier mask (`kCGEventFlagMaskControl`).
pub const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
/// CoreGraphics Option/Alt modifier mask (`kCGEventFlagMaskAlternate`).
pub const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
/// CoreGraphics Command modifier mask (`kCGEventFlagMaskCommand` / `NX_COMMANDMASK`).
pub const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

/// Device-dependent Left Control modifier bit (`NX_DEVICELCTLKEYMASK`).
pub const K_CG_EVENT_FLAG_DEVICE_LEFT_CONTROL: u64 = 0x0000_0001;
/// Device-dependent Left Shift modifier bit (`NX_DEVICELSHIFTKEYMASK`).
pub const K_CG_EVENT_FLAG_DEVICE_LEFT_SHIFT: u64 = 0x0000_0002;
/// Device-dependent Left Command modifier bit (`NX_DEVICELCMDKEYMASK`).
///
/// Remote Desktop and VM clients inspect device-level modifier bits alongside
/// `kCGEventFlagMaskCommand`; including this bit ensures synthetic `Cmd+V` never degrades into `'v'`.
pub const K_CG_EVENT_FLAG_DEVICE_LEFT_COMMAND: u64 = 0x0000_0008;

/// CoreGraphics local-event filter bit permitting local mouse events during suppression.
pub const K_CG_EVENT_FILTER_MASK_PERMIT_LOCAL_MOUSE_EVENTS: u32 = 0x0000_0001;
/// CoreGraphics local-event filter bit permitting local keyboard events during suppression.
pub const K_CG_EVENT_FILTER_MASK_PERMIT_LOCAL_KEYBOARD_EVENTS: u32 = 0x0000_0002;
/// CoreGraphics local-event filter bit permitting system-defined events during suppression.
pub const K_CG_EVENT_FILTER_MASK_PERMIT_SYSTEM_DEFINED_EVENTS: u32 = 0x0000_0004;

/// CoreGraphics suppression state covering the post-event suppression interval (`0`).
pub const K_CG_EVENT_SUPPRESSION_STATE_SUPPRESSION_INTERVAL: u32 = 0;
/// CoreGraphics suppression state active during remote mouse drag (`1`).
pub const K_CG_EVENT_SUPPRESSION_STATE_REMOTE_MOUSE_DRAG: u32 = 1;
/// CoreGraphics HID system event source state (`kCGEventSourceStateHIDSystemState = 1`).
pub const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
/// Cooldown window throttling consecutive `AXIsProcessTrustedWithOptions` native dialogs.
pub const ACCESSIBILITY_PROMPT_COOLDOWN: Duration = Duration::from_secs(30);

#[cfg(target_os = "macos")]
static HOTKEY_DISPATCH_SLOT: GlobalHotkeyDispatchSlot = GlobalHotkeyDispatchSlot::new();
#[cfg(target_os = "macos")]
static ACTIVE_HOTKEY_GEN: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "macos")]
static NEXT_HOTKEY_GEN: AtomicU64 = AtomicU64::new(1);
#[cfg(target_os = "macos")]
static LAST_AX_PROMPT_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// Pure cooldown gate deciding whether a new OS Accessibility authorization prompt may fire at `now`.
pub fn should_emit_accessibility_prompt(
    last_prompt_at: Option<Instant>,
    now: Instant,
    cooldown: Duration,
) -> bool {
    match last_prompt_at {
        None => true,
        Some(prev) => now
            .checked_duration_since(prev)
            .is_some_and(|elapsed| elapsed >= cooldown),
    }
}

/// Returns the CoreGraphics modifier flags for standard macOS `Cmd+V` pasting.
pub const fn paste_command_event_flags() -> u64 {
    K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_DEVICE_LEFT_COMMAND
}

/// Maps a [`PasteShortcut`] into the corresponding CoreGraphics modifier flag bitmask,
/// including device-dependent left-modifier bits required by VM/RDP/terminal clients.
pub const fn paste_event_flags_for_shortcut(shortcut: PasteShortcut) -> u64 {
    match shortcut {
        PasteShortcut::PrimaryV => paste_command_event_flags(),
        PasteShortcut::CtrlShiftV => {
            K_CG_EVENT_FLAG_MASK_CONTROL
                | K_CG_EVENT_FLAG_DEVICE_LEFT_CONTROL
                | K_CG_EVENT_FLAG_MASK_SHIFT
                | K_CG_EVENT_FLAG_DEVICE_LEFT_SHIFT
        }
    }
}

/// Returns the CoreGraphics local-event filter mask applied while posting synthetic paste events.
pub const fn paste_local_events_filter_mask() -> u32 {
    K_CG_EVENT_FILTER_MASK_PERMIT_LOCAL_MOUSE_EVENTS
        | K_CG_EVENT_FILTER_MASK_PERMIT_SYSTEM_DEFINED_EVENTS
}

/// Maps a [`SimulatedKey`] into its macOS Carbon virtual keycode (`kVK_*`).
pub const fn simulated_key_to_macos_keycode(key: SimulatedKey) -> u16 {
    match key {
        SimulatedKey::Tab => MACOS_VK_TAB,
        SimulatedKey::Enter => MACOS_VK_RETURN,
    }
}

/// Evaluates whether all required modifiers in `mods` are present in CoreGraphics `flags`.
pub const fn modifiers_match_cg_flags(mods: HotkeyModifiers, flags: u64) -> bool {
    if mods.is_empty() {
        return false;
    }
    (!mods.ctrl || (flags & K_CG_EVENT_FLAG_MASK_CONTROL) != 0)
        && (!mods.alt || (flags & K_CG_EVENT_FLAG_MASK_ALTERNATE) != 0)
        && (!mods.shift || (flags & K_CG_EVENT_FLAG_MASK_SHIFT) != 0)
        && (!mods.meta || (flags & K_CG_EVENT_FLAG_MASK_COMMAND) != 0)
}

/// Maps a [`MouseTriggerButton`] into its CoreGraphics mouse button number
/// (`MiddleClickHold => 2`, `SideBackHold => 3`, `SideForwardHold => 4`).
pub const fn mouse_trigger_to_cg_button(button: MouseTriggerButton) -> Option<u32> {
    match button {
        MouseTriggerButton::Disabled => None,
        MouseTriggerButton::MiddleClickHold => Some(2),
        MouseTriggerButton::SideBackHold => Some(3),
        MouseTriggerButton::SideForwardHold => Some(4),
    }
}

/// Enforces that macOS synthetic input emission fails with [`PlatformError::AccessibilityPermissionDenied`]
/// when OS Accessibility trust has not been granted.
pub const fn check_macos_accessibility_for_input(trusted: bool) -> Result<(), PlatformError> {
    if trusted {
        Ok(())
    } else {
        Err(PlatformError::AccessibilityPermissionDenied)
    }
}

#[cfg(target_os = "macos")]
struct MacosHotkeySubscription {
    manager: GlobalHotKeyManager,
    toggle_id: u32,
    compact_id: u32,
    pause_id: u32,
    queue_id: Option<u32>,
    registered: Vec<HotKey>,
    guard: HotkeyDispatchGenerationGuard<'static>,
}

#[cfg(target_os = "macos")]
impl HotkeySubscription for MacosHotkeySubscription {
    fn poll_event(&self) -> Option<HotkeyEventKind> {
        if !self.guard.is_current() {
            return None;
        }
        while let Ok(ev) = GlobalHotKeyEvent::receiver().try_recv() {
            if ev.state != HotKeyState::Pressed {
                continue;
            }
            if ev.id == self.toggle_id {
                return Some(HotkeyEventKind::TogglePanelPressed);
            }
            if ev.id == self.compact_id {
                return Some(HotkeyEventKind::ToggleCompactPressed);
            }
            if ev.id == self.pause_id {
                return Some(HotkeyEventKind::TogglePausePressed);
            }
            if self.queue_id == Some(ev.id) {
                return Some(HotkeyEventKind::AdvancePasteQueuePressed);
            }
        }
        None
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacosHotkeySubscription {
    fn drop(&mut self) {
        let _ = self.manager.unregister_all(&self.registered);
    }
}

#[cfg(target_os = "macos")]
fn register_hotkey_slots(
    toggle_spec: &str,
    compact_spec: &str,
    pause_spec: &str,
    queue_spec: Option<&str>,
    required_slot: Option<HotkeyEventKind>,
    on_issue: HotkeyRegistrationIssueCallback,
) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
    let manager = GlobalHotKeyManager::new()
        .map_err(|err| PlatformError::Hotkey(format!("init hotkey manager failed: {err}")))?;

    let plan = plan_and_register_hotkey_slots_with_queue(
        HotkeySlotSpecsWithQueue {
            toggle: toggle_spec,
            compact: compact_spec,
            pause: pause_spec,
            queue: queue_spec,
        },
        required_slot,
        false,
        &on_issue,
        |hk| manager.register(hk).map_err(|err| err.to_string()),
        |regs| {
            let _ = manager.unregister_all(regs);
        },
    )?;

    let guard = HotkeyDispatchGenerationGuard::claim(
        &HOTKEY_DISPATCH_SLOT,
        &ACTIVE_HOTKEY_GEN,
        &NEXT_HOTKEY_GEN,
    );
    while GlobalHotKeyEvent::receiver().try_recv().is_ok() {}

    tracing::debug!(
        registered_slots = plan.registered.len(),
        "registered macOS global hotkeys"
    );
    Ok(Box::new(MacosHotkeySubscription {
        manager,
        toggle_id: plan.toggle_id,
        compact_id: plan.compact_id,
        pause_id: plan.pause_id,
        queue_id: plan.queue_id,
        registered: plan.registered,
        guard,
    }))
}

/// macOS CoreGraphics / Carbon hotkey backend implementing [`InputBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct MacosInputBackend;

impl MacosInputBackend {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "macos")]
impl InputBackend for MacosInputBackend {
    fn is_hotkey_modifier_held(&self, hotkey_spec: &str) -> bool {
        let Some(parsed) = parse_hotkey_spec(hotkey_spec) else {
            return false;
        };
        // SAFETY: `CGEventSourceFlagsState` is a thread-safe read-only CoreGraphics query.
        let flags = unsafe {
            ax_cg::CGEventSourceFlagsState(ax_cg::K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION)
        };
        modifiers_match_cg_flags(parsed.modifiers, flags)
    }

    fn is_hotkey_main_key_held(&self, hotkey_spec: &str) -> bool {
        let Some(parsed) = parse_hotkey_spec(hotkey_spec) else {
            return false;
        };
        let Some(keycode) = macos_virtual_keycode(parsed.key) else {
            return false;
        };
        // SAFETY: `CGEventSourceKeyState` is a thread-safe read-only CoreGraphics query.
        unsafe {
            ax_cg::cg_event_source_key_state(
                ax_cg::K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION,
                keycode,
            )
        }
    }

    fn are_any_modifiers_held(&self) -> bool {
        // SAFETY: `CGEventSourceFlagsState` is a thread-safe read-only CoreGraphics query.
        let flags = unsafe {
            ax_cg::CGEventSourceFlagsState(ax_cg::K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION)
        };
        let mask = K_CG_EVENT_FLAG_MASK_SHIFT
            | K_CG_EVENT_FLAG_MASK_CONTROL
            | K_CG_EVENT_FLAG_MASK_ALTERNATE
            | K_CG_EVENT_FLAG_MASK_COMMAND;
        (flags & mask) != 0
    }

    fn is_left_mouse_button_down(&self) -> bool {
        ax_cg::is_left_mouse_button_down()
    }

    fn is_any_mouse_button_down(&self) -> bool {
        // SAFETY: Read-only CoreGraphics button queries for left (`0`), right (`1`), and middle (`2`).
        unsafe {
            ax_cg::cg_event_source_button_state(ax_cg::K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 0)
                || ax_cg::cg_event_source_button_state(
                    ax_cg::K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION,
                    1,
                )
                || ax_cg::cg_event_source_button_state(
                    ax_cg::K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION,
                    2,
                )
        }
    }

    fn is_mouse_trigger_button_down(&self, button: MouseTriggerButton) -> bool {
        let Some(button_num) = mouse_trigger_to_cg_button(button) else {
            return false;
        };
        // SAFETY: `CGEventSourceButtonState` is a thread-safe read-only CoreGraphics query against
        // `kCGEventSourceStateHIDSystemState` (`1`).
        unsafe {
            ax_cg::cg_event_source_button_state(
                K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE,
                button_num,
            )
        }
    }

    fn is_accessibility_trusted(&self) -> bool {
        ax_cg::is_accessibility_trusted()
    }

    fn request_accessibility_permission_prompt(&self) -> bool {
        if ax_cg::is_accessibility_trusted() {
            return true;
        }
        let now = Instant::now();
        let should_prompt = if let Ok(mut guard) = LAST_AX_PROMPT_AT.lock() {
            if should_emit_accessibility_prompt(*guard, now, ACCESSIBILITY_PROMPT_COOLDOWN) {
                *guard = Some(now);
                true
            } else {
                false
            }
        } else {
            false
        };
        if should_prompt {
            ax_cg::request_accessibility_trust_prompt()
        } else {
            false
        }
    }

    fn send_native_paste_with_shortcut(
        &self,
        shortcut: PasteShortcut,
    ) -> Option<Result<(), PlatformError>> {
        if let Err(err) = check_macos_accessibility_for_input(self.is_accessibility_trusted()) {
            return Some(Err(err));
        }
        let v_keycode = ax_cg::resolve_paste_v_keycode();
        Some(ax_cg::post_key_event(
            v_keycode,
            paste_event_flags_for_shortcut(shortcut),
            paste_local_events_filter_mask(),
        ))
    }

    fn send_native_key_tap(&self, key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        if let Err(err) = check_macos_accessibility_for_input(self.is_accessibility_trusted()) {
            return Some(Err(err));
        }
        Some(ax_cg::post_key_event(
            simulated_key_to_macos_keycode(key),
            0,
            paste_local_events_filter_mask(),
        ))
    }

    fn register_hotkeys(
        &self,
        toggle_spec: &str,
        compact_spec: &str,
        pause_spec: &str,
        required_slot: Option<HotkeyEventKind>,
        on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        register_hotkey_slots(
            toggle_spec,
            compact_spec,
            pause_spec,
            None,
            required_slot,
            on_issue,
        )
    }

    fn register_hotkeys_with_queue(
        &self,
        toggle_spec: &str,
        compact_spec: &str,
        pause_spec: &str,
        queue_spec: Option<&str>,
        required_slot: Option<HotkeyEventKind>,
        on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        register_hotkey_slots(
            toggle_spec,
            compact_spec,
            pause_spec,
            queue_spec,
            required_slot,
            on_issue,
        )
    }
}

#[cfg(not(target_os = "macos"))]
impl InputBackend for MacosInputBackend {
    fn is_hotkey_modifier_held(&self, _hotkey_spec: &str) -> bool {
        false
    }

    fn is_hotkey_main_key_held(&self, _hotkey_spec: &str) -> bool {
        false
    }

    fn are_any_modifiers_held(&self) -> bool {
        false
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
        false
    }

    fn send_native_paste_with_shortcut(
        &self,
        _shortcut: PasteShortcut,
    ) -> Option<Result<(), PlatformError>> {
        Some(Err(PlatformError::Unsupported(
            "macOS input backend requires macOS".to_owned(),
        )))
    }

    fn send_native_key_tap(&self, _key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        Some(Err(PlatformError::Unsupported(
            "macOS input backend requires macOS".to_owned(),
        )))
    }

    fn register_hotkeys(
        &self,
        _toggle_spec: &str,
        _compact_spec: &str,
        _pause_spec: &str,
        _required_slot: Option<HotkeyEventKind>,
        _on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        Err(PlatformError::Unsupported(
            "macOS input backend requires macOS".to_owned(),
        ))
    }

    fn register_hotkeys_with_queue(
        &self,
        _toggle_spec: &str,
        _compact_spec: &str,
        _pause_spec: &str,
        _queue_spec: Option<&str>,
        _required_slot: Option<HotkeyEventKind>,
        _on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        Err(PlatformError::Unsupported(
            "macOS input backend requires macOS".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use cbx_platform_shared::{
        HotkeyRegistrationIssue, HotkeySlotSpecsWithQueue, parse_hotkey,
        plan_and_register_hotkey_slots_with_queue,
    };

    use super::*;

    #[test]
    fn paste_flags_and_keycodes_match_coregraphics_contract() {
        let cmd_flags = paste_event_flags_for_shortcut(PasteShortcut::PrimaryV);
        assert_eq!(K_CG_EVENT_FLAG_DEVICE_LEFT_COMMAND, 0x0000_0008);
        assert_ne!(cmd_flags & K_CG_EVENT_FLAG_MASK_COMMAND, 0);
        assert_ne!(cmd_flags & K_CG_EVENT_FLAG_DEVICE_LEFT_COMMAND, 0);
        assert_eq!(cmd_flags, 0x0010_0008);

        let term_flags = paste_event_flags_for_shortcut(PasteShortcut::CtrlShiftV);
        assert_eq!(
            term_flags,
            K_CG_EVENT_FLAG_MASK_CONTROL
                | K_CG_EVENT_FLAG_DEVICE_LEFT_CONTROL
                | K_CG_EVENT_FLAG_MASK_SHIFT
                | K_CG_EVENT_FLAG_DEVICE_LEFT_SHIFT
        );

        let filter = paste_local_events_filter_mask();
        assert_eq!(
            filter & K_CG_EVENT_FILTER_MASK_PERMIT_LOCAL_KEYBOARD_EVENTS,
            0
        );
        assert_ne!(filter & K_CG_EVENT_FILTER_MASK_PERMIT_LOCAL_MOUSE_EVENTS, 0);
        assert_ne!(
            filter & K_CG_EVENT_FILTER_MASK_PERMIT_SYSTEM_DEFINED_EVENTS,
            0
        );

        assert_eq!(
            simulated_key_to_macos_keycode(SimulatedKey::Tab),
            MACOS_VK_TAB
        );
        assert_eq!(
            simulated_key_to_macos_keycode(SimulatedKey::Enter),
            MACOS_VK_RETURN
        );

        let mods = HotkeyModifiers {
            ctrl: false,
            alt: false,
            shift: true,
            meta: true,
        };
        assert!(modifiers_match_cg_flags(
            mods,
            K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_SHIFT
        ));
        assert!(!modifiers_match_cg_flags(
            mods,
            K_CG_EVENT_FLAG_MASK_COMMAND
        ));
        assert!(!modifiers_match_cg_flags(
            HotkeyModifiers::default(),
            0xFFFF_FFFF
        ));

        assert_eq!(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE, 1);
        assert_eq!(
            mouse_trigger_to_cg_button(MouseTriggerButton::Disabled),
            None
        );
        assert_eq!(
            mouse_trigger_to_cg_button(MouseTriggerButton::MiddleClickHold),
            Some(2)
        );
        assert_eq!(
            mouse_trigger_to_cg_button(MouseTriggerButton::SideBackHold),
            Some(3)
        );
        assert_eq!(
            mouse_trigger_to_cg_button(MouseTriggerButton::SideForwardHold),
            Some(4)
        );
    }

    #[test]
    fn macos_four_slot_planner_disables_windows_hook_fallback_and_tolerates_queue_conflict()
    -> Result<(), PlatformError> {
        let issues: Arc<Mutex<Vec<HotkeyRegistrationIssue>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&issues);
        let cb: HotkeyRegistrationIssueCallback = Arc::new(move |issue| {
            if let Ok(mut guard) = sink.lock() {
                guard.push(issue);
            }
        });

        let pause_id = parse_hotkey("Cmd+Alt+P")?.id();
        let queue_id = parse_hotkey("Cmd+Shift+G")?.id();
        let plan = plan_and_register_hotkey_slots_with_queue(
            HotkeySlotSpecsWithQueue {
                toggle: "Cmd+Shift+V",
                compact: "Cmd+\\",
                pause: "Cmd+Alt+P",
                queue: Some("Cmd+Shift+G"),
            },
            Some(HotkeyEventKind::TogglePanelPressed),
            false,
            &cb,
            |hk| {
                if hk.id() == pause_id || hk.id() == queue_id {
                    Err("shortcut occupied".to_owned())
                } else {
                    Ok(())
                }
            },
            |_| {},
        )?;
        assert_eq!(plan.queue_id, Some(queue_id));
        assert_eq!(plan.registered.len(), 2);
        assert!(plan.hook_bindings.is_empty());
        assert_eq!(issues.lock().map(|g| g.len()).unwrap_or(0), 2);
        Ok(())
    }

    #[test]
    fn counterexample_accessibility_prompt_cooldown_throttles_burst_clicks() {
        let t0 = Instant::now();
        assert!(should_emit_accessibility_prompt(
            None,
            t0,
            ACCESSIBILITY_PROMPT_COOLDOWN
        ));
        assert!(!should_emit_accessibility_prompt(
            Some(t0),
            t0 + Duration::from_millis(250),
            ACCESSIBILITY_PROMPT_COOLDOWN,
        ));
        assert!(!should_emit_accessibility_prompt(
            Some(t0),
            t0 + Duration::from_secs(29),
            ACCESSIBILITY_PROMPT_COOLDOWN,
        ));
        assert!(should_emit_accessibility_prompt(
            Some(t0),
            t0 + ACCESSIBILITY_PROMPT_COOLDOWN,
            ACCESSIBILITY_PROMPT_COOLDOWN,
        ));
    }

    #[test]
    fn property_accessibility_prompt_cooldown_monotonic_across_intervals() {
        let base = Instant::now();
        for cooldown_ms in [0_u64, 1, 500, 5_000, 30_000] {
            let cooldown = Duration::from_millis(cooldown_ms);
            assert!(should_emit_accessibility_prompt(None, base, cooldown));
            for delta_ms in [
                0_u64, 1, 250, 499, 500, 4_999, 5_000, 29_999, 30_000, 60_000,
            ] {
                let allowed = should_emit_accessibility_prompt(
                    Some(base),
                    base + Duration::from_millis(delta_ms),
                    cooldown,
                );
                assert_eq!(allowed, delta_ms >= cooldown_ms);
            }
            if let Some(earlier) = base.checked_sub(Duration::from_millis(10)) {
                // Non-monotonic `now < last_prompt_at` must fail closed without panicking.
                assert!(!should_emit_accessibility_prompt(
                    Some(base),
                    earlier,
                    Duration::from_millis(1),
                ));
            }
        }
    }

    #[test]
    fn counterexample_macos_untrusted_accessibility_returns_permission_denied_variant() {
        assert_eq!(
            check_macos_accessibility_for_input(false),
            Err(PlatformError::AccessibilityPermissionDenied)
        );
        assert_eq!(check_macos_accessibility_for_input(true), Ok(()));
    }

    #[test]
    fn counterexample_macos_hotkey_generation_guard_supports_overlapping_reregistration() {
        use std::sync::atomic::AtomicU64;

        use cbx_platform_shared::{GlobalHotkeyDispatchSlot, HotkeyDispatchGenerationGuard};

        let slot = GlobalHotkeyDispatchSlot::new();
        let active_gen = AtomicU64::new(0);
        let next_gen = AtomicU64::new(1);

        let old_sub = HotkeyDispatchGenerationGuard::claim(&slot, &active_gen, &next_gen);
        assert!(old_sub.is_current());
        let new_sub = HotkeyDispatchGenerationGuard::claim(&slot, &active_gen, &next_gen);
        assert!(!old_sub.is_current());
        assert!(new_sub.is_current());
        drop(old_sub);
        assert!(new_sub.is_current());
        assert!(!slot.ensure_single_dispatcher());
        drop(new_sub);
        assert!(slot.ensure_single_dispatcher());
    }
}
