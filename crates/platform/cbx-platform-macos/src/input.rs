//! macOS CoreGraphics physical keyboard/mouse polling, Accessibility trust checks, thread-safe
//! synthetic paste/key-tap injection (`Cmd+V` / `Ctrl+Shift+V` / `Tab` / `Enter` via `CGEventPost`),
//! and four-slot `global-hotkey` registration (`InputBackend`).

#[cfg(target_os = "macos")]
use std::sync::Mutex;
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use cbx_domain::{
    CapabilitySet, ForegroundWindowToken, InputCapabilitySource, RuntimeCapabilityState,
};
use cbx_domain::{HotkeyEventKind, MouseTriggerButton, PlatformError, SimulatedKey};
#[cfg(target_os = "macos")]
use cbx_platform_shared::input::TimedHotkey;
#[cfg(target_os = "macos")]
use cbx_platform_shared::{
    GlobalHotkeyDispatchSlot, HotkeyDispatchGenerationGuard, macos_virtual_keycode,
    parse_hotkey_spec, resolve_hotkey_event,
};
use cbx_platform_shared::{
    GlobalHotkeySlots, HotkeyModifiers, HotkeyRegistrationIssueCallback, HotkeySubscription,
    InputBackend, MACOS_VK_RETURN, MACOS_VK_TAB, PasteShortcut,
};
#[cfg(any(test, target_os = "macos"))]
use cbx_platform_shared::{
    SlotRegistrationPlan, is_reserved_system_hotkey_for_os, parse_hotkey,
    plan_and_register_global_hotkeys,
};
#[cfg(any(test, target_os = "macos"))]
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
type MacosHotkeyWakeupSlot =
    std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync + 'static>>>>;

#[cfg(target_os = "macos")]
struct ActiveMacosHotkeySink {
    generation: u64,
    bindings: Vec<(u32, HotkeyEventKind)>,
    tx: std::sync::mpsc::SyncSender<TimedHotkey>,
    wakeup: MacosHotkeyWakeupSlot,
}

#[cfg(target_os = "macos")]
static ACTIVE_MACOS_HOTKEY_SINK: std::sync::Mutex<Option<ActiveMacosHotkeySink>> =
    std::sync::Mutex::new(None);
#[cfg(target_os = "macos")]
static MACOS_HOTKEY_RELAY_INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
#[cfg(target_os = "macos")]
static MACOS_HOTKEY_RELAY_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "macos")]
fn ensure_macos_hotkey_relay_thread() -> bool {
    MACOS_HOTKEY_RELAY_INIT.get_or_init(|| {
        if std::thread::Builder::new()
            .name("cbx-macos-hotkey-relay".to_owned())
            .spawn(|| {
                let receiver = GlobalHotKeyEvent::receiver();
                while let Ok(ev) = receiver.recv() {
                    let wakeup_cb = ACTIVE_MACOS_HOTKEY_SINK.lock().ok().and_then(|slot| {
                        let sink = slot.as_ref()?;
                        if ACTIVE_HOTKEY_GEN.load(std::sync::atomic::Ordering::Acquire)
                            != sink.generation
                        {
                            return None;
                        }
                        let mapped = match (ev.state, resolve_hotkey_event(&sink.bindings, ev.id)?)
                        {
                            (HotKeyState::Pressed, kind) => kind,
                            (HotKeyState::Released, HotkeyEventKind::TogglePanelPressed) => {
                                HotkeyEventKind::TogglePanelReleased
                            }
                            (HotKeyState::Released, _) => return None,
                        };
                        let _ = sink.tx.try_send(TimedHotkey::observed(mapped));
                        sink.wakeup.lock().ok().and_then(|w| w.clone())
                    });
                    if let Some(cb) = wakeup_cb {
                        cb();
                    }
                }
            })
            .is_ok()
        {
            MACOS_HOTKEY_RELAY_ACTIVE.store(true, std::sync::atomic::Ordering::Release);
        }
    });
    MACOS_HOTKEY_RELAY_ACTIVE.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(target_os = "macos")]
struct MacosHotkeySubscription {
    manager: GlobalHotKeyManager,
    rx: std::sync::Mutex<std::sync::mpsc::Receiver<TimedHotkey>>,
    wakeup: MacosHotkeyWakeupSlot,
    relay_active: bool,
    bindings: Vec<(u32, HotkeyEventKind)>,
    registered: Vec<HotKey>,
    guard: HotkeyDispatchGenerationGuard<'static>,
}

#[cfg(target_os = "macos")]
impl HotkeySubscription for MacosHotkeySubscription {
    fn poll_event(&self) -> Option<TimedHotkey> {
        if !self.guard.is_current() {
            return None;
        }
        if let Ok(rx) = self.rx.lock()
            && let Ok(ev) = rx.try_recv()
        {
            return Some(ev);
        }
        if self.relay_active {
            return None;
        }
        while let Ok(ev) = GlobalHotKeyEvent::receiver().try_recv() {
            if let Some(kind) = resolve_hotkey_event(&self.bindings, ev.id) {
                match (ev.state, kind) {
                    (HotKeyState::Pressed, k) => return Some(TimedHotkey::observed(k)),
                    (HotKeyState::Released, HotkeyEventKind::TogglePanelPressed) => {
                        return Some(TimedHotkey::observed(HotkeyEventKind::TogglePanelReleased));
                    }
                    (HotKeyState::Released, _) => {}
                }
            }
        }
        None
    }

    fn set_wakeup_callback(
        &self,
        callback: std::sync::Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> bool {
        if !self.relay_active {
            return false;
        }
        if let Ok(mut slot) = self.wakeup.lock() {
            *slot = Some(callback);
            true
        } else {
            false
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacosHotkeySubscription {
    fn drop(&mut self) {
        if self.guard.is_current()
            && let Ok(mut slot) = ACTIVE_MACOS_HOTKEY_SINK.lock()
        {
            *slot = None;
        }
        let _ = self.manager.unregister_all(&self.registered);
    }
}

#[cfg(target_os = "macos")]
fn register_hotkey_slots(
    slots: &GlobalHotkeySlots,
    required_slot: Option<HotkeyEventKind>,
    on_issue: HotkeyRegistrationIssueCallback,
) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
    let manager = GlobalHotKeyManager::new()
        .map_err(|err| PlatformError::hotkey(format!("init hotkey manager failed: {err}")))?;

    let plan = plan_macos_hotkey_registration(
        slots,
        required_slot,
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
    let (tx, rx) = std::sync::mpsc::sync_channel::<TimedHotkey>(32);
    let wakeup: MacosHotkeyWakeupSlot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let generation = ACTIVE_HOTKEY_GEN.load(std::sync::atomic::Ordering::Acquire);
    if let Ok(mut slot) = ACTIVE_MACOS_HOTKEY_SINK.lock() {
        *slot = Some(ActiveMacosHotkeySink {
            generation,
            bindings: plan.bindings.clone(),
            tx,
            wakeup: std::sync::Arc::clone(&wakeup),
        });
    }
    let relay_active = ensure_macos_hotkey_relay_thread();

    tracing::debug!(
        registered_slots = plan.registered.len(),
        relay_active,
        "registered macOS global hotkeys"
    );
    Ok(Box::new(MacosHotkeySubscription {
        manager,
        rx: std::sync::Mutex::new(rx),
        wakeup,
        relay_active,
        bindings: plan.bindings,
        registered: plan.registered,
        guard,
    }))
}

#[cfg(any(test, target_os = "macos"))]
fn plan_macos_hotkey_registration(
    slots: &GlobalHotkeySlots,
    required_slot: Option<HotkeyEventKind>,
    on_issue: &HotkeyRegistrationIssueCallback,
    mut register: impl FnMut(HotKey) -> Result<(), String>,
    rollback: impl FnMut(&[HotKey]),
) -> Result<SlotRegistrationPlan, PlatformError> {
    let mut reserved = Vec::new();
    for (_, spec) in slots.core_entries() {
        if is_reserved_system_hotkey_for_os(cbx_domain::OsKind::MacOs, spec) {
            reserved.push(parse_hotkey(spec)?.id());
        }
    }
    plan_and_register_global_hotkeys(
        slots,
        required_slot,
        false,
        on_issue,
        |hotkey| {
            if reserved.contains(&hotkey.id()) {
                Err("reserved system shortcut cannot be overridden".to_owned())
            } else {
                register(hotkey)
            }
        },
        rollback,
    )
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
#[path = "input_key_watch.rs"]
mod key_watch;

#[cfg(target_os = "macos")]
#[path = "input_pointer_watch.rs"]
mod pointer_watch;

#[cfg(target_os = "macos")]
impl InputBackend for MacosInputBackend {
    fn watch_pointer_buttons(&self, sink: Option<cbx_platform_shared::PointerButtonSink>) -> bool {
        pointer_watch::watch(sink)
    }

    fn watch_pointer_motion(&self, sink: Option<cbx_platform_shared::PointerMotionSink>) -> bool {
        pointer_watch::watch_motion(sink)
    }

    fn watch_hotkey_release(
        &self,
        watch: Option<(&str, cbx_platform_shared::HotkeyReleaseSink)>,
    ) -> bool {
        key_watch::watch(watch)
    }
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

    fn probe_sensitive_input(&self, _target: Option<ForegroundWindowToken>) -> CapabilitySet {
        // AXIsProcessTrusted does not distinguish a missing grant from a revoked grant.
        let state = if ax_cg::is_accessibility_trusted() {
            RuntimeCapabilityState::Supported
        } else {
            RuntimeCapabilityState::PermissionRequired
        };
        CapabilitySet::sensitive_input(state, InputCapabilitySource::MacOsAccessibility)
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
        _target: Option<cbx_domain::ForegroundWindowToken>,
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

    fn register_global_hotkeys(
        &self,
        slots: &GlobalHotkeySlots,
        required_slot: Option<HotkeyEventKind>,
        on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        register_hotkey_slots(slots, required_slot, on_issue)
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
        _target: Option<cbx_domain::ForegroundWindowToken>,
    ) -> Option<Result<(), PlatformError>> {
        Some(Err(PlatformError::unsupported(
            "macOS input backend requires macOS".to_owned(),
        )))
    }

    fn send_native_key_tap(&self, _key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        Some(Err(PlatformError::unsupported(
            "macOS input backend requires macOS".to_owned(),
        )))
    }

    fn register_global_hotkeys(
        &self,
        _slots: &GlobalHotkeySlots,
        _required_slot: Option<HotkeyEventKind>,
        _on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        Err(PlatformError::unsupported(
            "macOS input backend requires macOS".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use cbx_domain::QuickPasteHotkeyPrefix;
    use cbx_platform_shared::{HotkeyRegistrationIssue, resolve_hotkey_event};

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
    fn configured_macos_shortcuts_use_the_same_reservation_as_settings() -> Result<(), PlatformError>
    {
        let mut slots = GlobalHotkeySlots {
            toggle: "Cmd+Shift+V".to_owned(),
            compact: Some("Cmd+Shift+Q".to_owned()),
            pause: None,
            queue_paste: None,
            quick_paste_prefix: QuickPasteHotkeyPrefix::Disabled,
        };
        let toggle = parse_hotkey(&slots.toggle)?;
        let compact = parse_hotkey("Cmd+Shift+Q")?;
        for reserved in [
            "Cmd+Q",
            "Command+Tab",
            "Cmd+H",
            "Cmd+W",
            "Cmd+M",
            "Cmd+Space",
        ] {
            slots.queue_paste = Some(reserved.to_owned());
            assert!(is_reserved_system_hotkey_for_os(
                cbx_domain::OsKind::MacOs,
                reserved
            ));
            let mut attempts = Vec::new();
            let issues = Arc::new(Mutex::new(Vec::<HotkeyRegistrationIssue>::new()));
            let sink = Arc::clone(&issues);
            let note_issue: HotkeyRegistrationIssueCallback = Arc::new(move |issue| {
                if let Ok(mut issues) = sink.lock() {
                    issues.push(issue);
                }
            });
            let mut rolled_back = false;
            let optional = plan_macos_hotkey_registration(
                &slots,
                None,
                &note_issue,
                |hotkey| {
                    attempts.push(hotkey);
                    Ok(())
                },
                |_| rolled_back = true,
            )?;
            assert!(
                !rolled_back,
                "an optional reserved slot must not roll back a valid toggle"
            );
            assert_eq!(attempts, [toggle, compact]);
            assert_eq!(optional.registered, [toggle, compact]);
            assert!(issues.lock().is_ok_and(|entries| {
                entries.len() == 1
                    && entries[0].slot == Some(HotkeyEventKind::AdvancePasteQueuePressed)
                    && entries[0].shortcut == reserved
                    && entries[0].reason.contains("reserved")
            }));

            attempts.clear();
            let mut rolled_back = Vec::new();
            let required = plan_macos_hotkey_registration(
                &slots,
                Some(HotkeyEventKind::AdvancePasteQueuePressed),
                &note_issue,
                |hotkey| {
                    attempts.push(hotkey);
                    Ok(())
                },
                |registered| rolled_back.extend_from_slice(registered),
            );
            assert_eq!(attempts, [toggle, compact]);
            assert_eq!(rolled_back, [toggle, compact]);
            assert!(required.is_err_and(|err| err.to_string().contains(reserved)));
        }
        Ok(())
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
        let plan = plan_macos_hotkey_registration(
            &GlobalHotkeySlots {
                toggle: "Cmd+Shift+V".to_owned(),
                compact: Some("Cmd+\\".to_owned()),
                pause: Some("Cmd+Alt+P".to_owned()),
                queue_paste: Some("Cmd+Shift+G".to_owned()),
                quick_paste_prefix: QuickPasteHotkeyPrefix::Disabled,
            },
            Some(HotkeyEventKind::TogglePanelPressed),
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
        assert_eq!(resolve_hotkey_event(&plan.bindings, queue_id), None);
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
