//! Linux X11 [`InputBackend`] implementation (`XTestFakeKeyEvent`, `XQueryKeymap`, `XQueryPointer`, `global-hotkey`).

#[cfg(test)]
use std::sync::atomic::AtomicU64;

use cbx_model::{HotkeyEventKind, MouseTriggerButton, PlatformError, SimulatedKey};
#[cfg(test)]
use cbx_platform_shared::GlobalHotkeyDispatchSlot;
pub use cbx_platform_shared::HotkeyDispatchGenerationGuard;
use cbx_platform_shared::{
    HotkeyRegistrationIssueCallback, HotkeySubscription, InputBackend, PasteShortcut,
};

/// Standard evdev X11 keycode (`KEY_V (47) + 8 = 55`) used when a non-Latin XKB keyboard layout
/// causes `XKeysymToKeycode(dpy, XK_v)` to return `0`.
pub const EVDEV_FALLBACK_V_KEYCODE: u8 = 55;

/// X11 core `Button2Mask` (`1 << 9`) reported by `XQueryPointer` when the middle mouse button is held.
pub const X11_BUTTON2_MASK: u32 = 1 << 9;

/// Evaluates an X11 core `XQueryPointer` modifier/button mask against `button`.
///
/// Core X11 pointer state masks only expose `Button1Mask..Button5Mask` (bits `8..=12`), so middle
/// mouse hold (`Button2Mask = 1 << 9`) is matched accurately while side buttons (`8`/`9`) return `false`.
pub const fn x11_pointer_mask_matches_trigger(mask: u32, button: MouseTriggerButton) -> bool {
    match button {
        MouseTriggerButton::MiddleClickHold => (mask & X11_BUTTON2_MASK) != 0,
        MouseTriggerButton::Disabled
        | MouseTriggerButton::SideBackHold
        | MouseTriggerButton::SideForwardHold => false,
    }
}

/// Resolves the X11 keycode for physical `'v'`, falling back to [`EVDEV_FALLBACK_V_KEYCODE`]
/// whenever `XKeysymToKeycode` reports `0` under a non-Latin XKB layout.
pub const fn resolve_v_keycode(mapped: u8) -> u8 {
    if mapped != 0 {
        mapped
    } else {
        EVDEV_FALLBACK_V_KEYCODE
    }
}

/// Plans the ordered `(keycode, is_press)` XTest sequence for a paste chord.
///
/// Modifiers are pressed before `'v'` and released in strict reverse (LIFO) order so modifiers
/// never remain stuck.
pub fn plan_x11_paste_sequence(
    shortcut: PasteShortcut,
    ctrl_kc: u8,
    shift_kc: Option<u8>,
    v_kc: u8,
) -> Vec<(u8, bool)> {
    match (shortcut, shift_kc) {
        (PasteShortcut::CtrlShiftV, Some(shift)) => vec![
            (ctrl_kc, true),
            (shift, true),
            (v_kc, true),
            (v_kc, false),
            (shift, false),
            (ctrl_kc, false),
        ],
        _ => vec![
            (ctrl_kc, true),
            (v_kc, true),
            (v_kc, false),
            (ctrl_kc, false),
        ],
    }
}

/// Executes a planned paste chord via `emit_key`, guaranteeing that every successfully pressed
/// modifier key is released in LIFO reverse order even if an intermediate injection step fails.
pub fn execute_x11_paste_sequence_with<F>(
    shortcut: PasteShortcut,
    ctrl_kc: u8,
    shift_kc: Option<u8>,
    v_kc: u8,
    mut emit_key: F,
) -> Result<(), PlatformError>
where
    F: FnMut(u8, bool) -> bool,
{
    let sequence = plan_x11_paste_sequence(shortcut, ctrl_kc, shift_kc, v_kc);
    let mut held_stack: Vec<u8> = Vec::with_capacity(3);
    let mut failed = false;

    for (kc, is_press) in sequence {
        if is_press {
            if failed {
                continue;
            }
            if emit_key(kc, true) {
                held_stack.push(kc);
            } else {
                failed = true;
            }
        } else if let Some(pos) = held_stack.iter().rposition(|&held| held == kc) {
            held_stack.remove(pos);
            if !emit_key(kc, false) {
                failed = true;
            }
        }
    }

    while let Some(stuck_kc) = held_stack.pop() {
        let _ = emit_key(stuck_kc, false);
    }

    if failed {
        Err(PlatformError::InputSimulation(
            "XTestFakeKeyEvent paste chord sequence failed".to_owned(),
        ))
    } else {
        Ok(())
    }
}

/// Isolated Linux X11 physical input state, XTest synthetic paste, and global hotkey backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxX11InputBackend;

impl LinuxX11InputBackend {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;

    use cbx_model::{HotkeyEventKind, MouseTriggerButton, PlatformError, SimulatedKey};
    use cbx_platform_shared::{
        CanonicalKey, GlobalHotkeyDispatchSlot, HotkeyRegistrationIssueCallback,
        HotkeySlotSpecsWithQueue, HotkeySubscription, PasteShortcut, XK_ALT_L, XK_ALT_R,
        XK_CONTROL_L, XK_CONTROL_R, XK_SHIFT_L, XK_SHIFT_R, XK_SUPER_L, XK_SUPER_R,
        parse_hotkey_spec, plan_and_register_hotkey_slots_with_queue,
        should_use_linux_wayland_backends_from_process, x11_keysym_for_key,
    };
    use crossbeam_channel::{Receiver, Sender};
    use global_hotkey::hotkey::HotKey;
    use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

    use super::{
        HotkeyDispatchGenerationGuard, execute_x11_paste_sequence_with, resolve_v_keycode,
        x11_pointer_mask_matches_trigger,
    };
    use crate::ffi::x11::{
        BUTTON1_MASK, BUTTON2_MASK, BUTTON3_MASK, init_x11_threads_if_available, u64_to_ulong,
        with_x11,
    };

    type X11HotkeyWakeupSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync + 'static>>>>;

    struct ActiveX11HotkeySink {
        generation: u64,
        toggle_id: u32,
        compact_id: u32,
        pause_id: u32,
        queue_id: Option<u32>,
        tx: Sender<HotkeyEventKind>,
        wakeup: X11HotkeyWakeupSlot,
    }

    static HOTKEY_DISPATCH_SLOT: GlobalHotkeyDispatchSlot = GlobalHotkeyDispatchSlot::new();
    static ACTIVE_HOTKEY_GEN: AtomicU64 = AtomicU64::new(0);
    static NEXT_HOTKEY_GEN: AtomicU64 = AtomicU64::new(1);
    static ACTIVE_X11_HOTKEY_SINK: Mutex<Option<ActiveX11HotkeySink>> = Mutex::new(None);
    static X11_HOTKEY_RELAY_INIT: OnceLock<()> = OnceLock::new();
    static X11_HOTKEY_RELAY_ACTIVE: AtomicBool = AtomicBool::new(false);

    fn ensure_x11_hotkey_relay_thread() -> bool {
        X11_HOTKEY_RELAY_INIT.get_or_init(|| {
            if thread::Builder::new()
                .name("cbx-x11-hotkey-relay".to_owned())
                .spawn(|| {
                    let receiver = GlobalHotKeyEvent::receiver();
                    while let Ok(ev) = receiver.recv() {
                        if ev.state != HotKeyState::Pressed {
                            continue;
                        }
                        let wakeup_cb = ACTIVE_X11_HOTKEY_SINK.lock().ok().and_then(|slot| {
                            let sink = slot.as_ref()?;
                            if ACTIVE_HOTKEY_GEN.load(Ordering::Acquire) != sink.generation {
                                return None;
                            }
                            let mapped = if ev.id == sink.toggle_id {
                                Some(HotkeyEventKind::TogglePanelPressed)
                            } else if ev.id == sink.compact_id {
                                Some(HotkeyEventKind::ToggleCompactPressed)
                            } else if ev.id == sink.pause_id {
                                Some(HotkeyEventKind::TogglePausePressed)
                            } else if sink.queue_id == Some(ev.id) {
                                Some(HotkeyEventKind::AdvancePasteQueuePressed)
                            } else {
                                None
                            }?;
                            let _ = sink.tx.try_send(mapped);
                            sink.wakeup.lock().ok().and_then(|w| w.clone())
                        });
                        if let Some(cb) = wakeup_cb {
                            cb();
                        }
                    }
                })
                .is_ok()
            {
                X11_HOTKEY_RELAY_ACTIVE.store(true, Ordering::Release);
            }
        });
        X11_HOTKEY_RELAY_ACTIVE.load(Ordering::Acquire)
    }

    pub(super) fn is_hotkey_modifier_held(hotkey_spec: &str) -> bool {
        let Some(parsed) = parse_hotkey_spec(hotkey_spec) else {
            return false;
        };
        let mods = parsed.modifiers;
        if mods.is_empty() {
            return false;
        }
        with_x11(|conn| {
            let km = conn.read_keymap();
            (!mods.ctrl || conn.keymap_is_any_sym_down(&km, &[XK_CONTROL_L, XK_CONTROL_R]))
                && (!mods.alt || conn.keymap_is_any_sym_down(&km, &[XK_ALT_L, XK_ALT_R]))
                && (!mods.shift || conn.keymap_is_any_sym_down(&km, &[XK_SHIFT_L, XK_SHIFT_R]))
                && (!mods.meta || conn.keymap_is_any_sym_down(&km, &[XK_SUPER_L, XK_SUPER_R]))
        })
        .unwrap_or(false)
    }

    pub(super) fn is_hotkey_main_key_held(hotkey_spec: &str) -> bool {
        let Some(parsed) = parse_hotkey_spec(hotkey_spec) else {
            return false;
        };
        let Some(sym) = x11_keysym_for_key(parsed.key) else {
            return false;
        };
        with_x11(|conn| {
            let km = conn.read_keymap();
            conn.keymap_is_any_sym_down(&km, &[sym])
        })
        .unwrap_or(false)
    }

    pub(super) fn are_any_modifiers_held() -> bool {
        with_x11(|conn| {
            let km = conn.read_keymap();
            conn.keymap_is_any_sym_down(
                &km,
                &[
                    XK_CONTROL_L,
                    XK_CONTROL_R,
                    XK_ALT_L,
                    XK_ALT_R,
                    XK_SHIFT_L,
                    XK_SHIFT_R,
                    XK_SUPER_L,
                    XK_SUPER_R,
                ],
            )
        })
        .unwrap_or(false)
    }

    pub(super) fn is_left_mouse_button_down() -> bool {
        with_x11(|conn| {
            conn.query_pointer_mask()
                .is_none_or(|mask| (mask & BUTTON1_MASK) != 0)
        })
        .unwrap_or(true)
    }

    pub(super) fn is_any_mouse_button_down() -> bool {
        with_x11(|conn| {
            conn.query_pointer_mask()
                .is_some_and(|mask| (mask & (BUTTON1_MASK | BUTTON2_MASK | BUTTON3_MASK)) != 0)
        })
        .unwrap_or(false)
    }

    pub(super) fn is_mouse_trigger_button_down(button: MouseTriggerButton) -> bool {
        if !matches!(button, MouseTriggerButton::MiddleClickHold)
            || should_use_linux_wayland_backends_from_process()
        {
            return false;
        }
        with_x11(|conn| {
            conn.query_pointer_mask()
                .is_some_and(|mask| x11_pointer_mask_matches_trigger(mask, button))
        })
        .unwrap_or(false)
    }

    pub(super) fn send_native_paste_with_shortcut(
        shortcut: PasteShortcut,
    ) -> Option<Result<(), PlatformError>> {
        if should_use_linux_wayland_backends_from_process() {
            return Some(Err(PlatformError::Unsupported(
                "Wayland session blocks XTest synthetic paste".to_owned(),
            )));
        }

        let res = with_x11(|conn| {
            if !conn.xtest_supported() {
                return Err(PlatformError::Unsupported(
                    "libXtst.so.6 or XTEST extension is unavailable".to_owned(),
                ));
            }

            let ctrl_kc = match conn.keysym_to_keycode(u64_to_ulong(XK_CONTROL_L)) {
                0 => conn.keysym_to_keycode(u64_to_ulong(XK_CONTROL_R)),
                kc => kc,
            };
            if ctrl_kc == 0 {
                return Err(PlatformError::InputSimulation(
                    "failed to resolve X11 keycode for Control modifier".to_owned(),
                ));
            }

            let shift_kc = if shortcut == PasteShortcut::CtrlShiftV {
                let kc = match conn.keysym_to_keycode(u64_to_ulong(XK_SHIFT_L)) {
                    0 => conn.keysym_to_keycode(u64_to_ulong(XK_SHIFT_R)),
                    kc => kc,
                };
                if kc == 0 {
                    return Err(PlatformError::InputSimulation(
                        "failed to resolve X11 keycode for Shift modifier".to_owned(),
                    ));
                }
                Some(kc)
            } else {
                None
            };

            let Some(v_sym) = x11_keysym_for_key(CanonicalKey::KeyV) else {
                return Err(PlatformError::InputSimulation(
                    "missing X11 keysym mapping for KeyV".to_owned(),
                ));
            };
            let v_kc = resolve_v_keycode(conn.keysym_to_keycode(u64_to_ulong(v_sym)));

            let outcome = execute_x11_paste_sequence_with(
                shortcut,
                ctrl_kc,
                shift_kc,
                v_kc,
                |kc, is_press| conn.xtest_fake_key(kc, is_press),
            );
            conn.sync();
            outcome
        });

        Some(res.unwrap_or_else(|| {
            Err(PlatformError::Unsupported(
                "X11 display unavailable for synthetic paste".to_owned(),
            ))
        }))
    }

    pub(super) fn send_native_key_tap(key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        if should_use_linux_wayland_backends_from_process() {
            return Some(Err(PlatformError::Unsupported(
                "Wayland session blocks XTest synthetic key taps".to_owned(),
            )));
        }

        let canonical = match key {
            SimulatedKey::Tab => CanonicalKey::Tab,
            SimulatedKey::Enter => CanonicalKey::Enter,
        };

        let res = with_x11(|conn| {
            if !conn.xtest_supported() {
                return Err(PlatformError::Unsupported(
                    "libXtst.so.6 or XTEST extension is unavailable".to_owned(),
                ));
            }

            let Some(sym) = x11_keysym_for_key(canonical) else {
                return Err(PlatformError::InputSimulation(
                    "missing X11 keysym mapping for simulated key".to_owned(),
                ));
            };
            let kc = conn.keysym_to_keycode(u64_to_ulong(sym));
            if kc == 0 {
                return Err(PlatformError::InputSimulation(
                    "failed to resolve X11 keycode for simulated key".to_owned(),
                ));
            }

            if !conn.xtest_fake_key(kc, true) {
                return Err(PlatformError::InputSimulation(
                    "XTestFakeKeyEvent key press failed".to_owned(),
                ));
            }
            let released = conn.xtest_fake_key(kc, false);
            conn.sync();

            if released {
                Ok(())
            } else {
                Err(PlatformError::InputSimulation(
                    "XTestFakeKeyEvent key release failed".to_owned(),
                ))
            }
        });

        Some(res.unwrap_or_else(|| {
            Err(PlatformError::Unsupported(
                "X11 display unavailable for synthetic key tap".to_owned(),
            ))
        }))
    }

    struct X11HotkeySubscription {
        manager: GlobalHotKeyManager,
        rx: Receiver<HotkeyEventKind>,
        wakeup: X11HotkeyWakeupSlot,
        relay_active: bool,
        toggle_id: u32,
        compact_id: u32,
        pause_id: u32,
        queue_id: Option<u32>,
        registered: Vec<HotKey>,
        guard: HotkeyDispatchGenerationGuard<'static>,
    }

    impl HotkeySubscription for X11HotkeySubscription {
        fn poll_event(&self) -> Option<HotkeyEventKind> {
            if !self.guard.is_current() {
                return None;
            }
            if let Ok(ev) = self.rx.try_recv() {
                return Some(ev);
            }
            if self.relay_active {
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

        fn set_wakeup_callback(&self, callback: Arc<dyn Fn() + Send + Sync + 'static>) -> bool {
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

    impl Drop for X11HotkeySubscription {
        fn drop(&mut self) {
            if self.guard.is_current()
                && let Ok(mut slot) = ACTIVE_X11_HOTKEY_SINK.lock()
            {
                *slot = None;
            }
            let _ = self.manager.unregister_all(&self.registered);
        }
    }

    pub(super) fn register_hotkeys_with_queue(
        toggle_spec: &str,
        compact_spec: &str,
        pause_spec: &str,
        queue_spec: Option<&str>,
        required_slot: Option<HotkeyEventKind>,
        on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        init_x11_threads_if_available();
        let manager = GlobalHotKeyManager::new().map_err(|err| {
            PlatformError::Hotkey(format!("init X11 hotkey manager failed: {err}"))
        })?;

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
        let (tx, rx) = crossbeam_channel::bounded::<HotkeyEventKind>(32);
        let wakeup: X11HotkeyWakeupSlot = Arc::new(Mutex::new(None));
        let generation = ACTIVE_HOTKEY_GEN.load(Ordering::Acquire);
        if let Ok(mut slot) = ACTIVE_X11_HOTKEY_SINK.lock() {
            *slot = Some(ActiveX11HotkeySink {
                generation,
                toggle_id: plan.toggle_id,
                compact_id: plan.compact_id,
                pause_id: plan.pause_id,
                queue_id: plan.queue_id,
                tx,
                wakeup: Arc::clone(&wakeup),
            });
        }
        let relay_active = ensure_x11_hotkey_relay_thread();

        Ok(Box::new(X11HotkeySubscription {
            manager,
            rx,
            wakeup,
            relay_active,
            toggle_id: plan.toggle_id,
            compact_id: plan.compact_id,
            pause_id: plan.pause_id,
            queue_id: plan.queue_id,
            registered: plan.registered,
            guard,
        }))
    }
}

impl InputBackend for LinuxX11InputBackend {
    fn is_hotkey_modifier_held(&self, hotkey_spec: &str) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::is_hotkey_modifier_held(hotkey_spec)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = hotkey_spec;
            false
        }
    }

    fn is_hotkey_main_key_held(&self, hotkey_spec: &str) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::is_hotkey_main_key_held(hotkey_spec)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = hotkey_spec;
            false
        }
    }

    fn are_any_modifiers_held(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::are_any_modifiers_held()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn is_left_mouse_button_down(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::is_left_mouse_button_down()
        }
        #[cfg(not(target_os = "linux"))]
        {
            true
        }
    }

    fn is_any_mouse_button_down(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::is_any_mouse_button_down()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn is_mouse_trigger_button_down(&self, button: MouseTriggerButton) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::is_mouse_trigger_button_down(button)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = button;
            false
        }
    }

    fn is_accessibility_trusted(&self) -> bool {
        true
    }

    fn send_native_paste_with_shortcut(
        &self,
        shortcut: PasteShortcut,
    ) -> Option<Result<(), PlatformError>> {
        #[cfg(target_os = "linux")]
        {
            imp::send_native_paste_with_shortcut(shortcut)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = shortcut;
            Some(Err(PlatformError::Unsupported(
                "Linux XTest backend unavailable on non-Linux target".to_owned(),
            )))
        }
    }

    fn send_native_key_tap(&self, key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        #[cfg(target_os = "linux")]
        {
            imp::send_native_key_tap(key)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = key;
            Some(Err(PlatformError::Unsupported(
                "Linux XTest backend unavailable on non-Linux target".to_owned(),
            )))
        }
    }

    fn register_hotkeys(
        &self,
        toggle_spec: &str,
        compact_spec: &str,
        pause_spec: &str,
        required_slot: Option<HotkeyEventKind>,
        on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        self.register_hotkeys_with_queue(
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
        #[cfg(target_os = "linux")]
        {
            imp::register_hotkeys_with_queue(
                toggle_spec,
                compact_spec,
                pause_spec,
                queue_spec,
                required_slot,
                on_issue,
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (
                toggle_spec,
                compact_spec,
                pause_spec,
                queue_spec,
                required_slot,
                on_issue,
            );
            Err(PlatformError::Unsupported(
                "Linux X11 global hotkeys are only available on Linux".to_owned(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use cbx_platform_shared::{
        HotkeySlotSpecsWithQueue, parse_hotkey, plan_and_register_hotkey_slots_with_queue,
    };

    use super::*;

    #[test]
    fn x11_pointer_mask_supports_middle_click_and_rejects_disabled_or_unexposed_side_buttons() {
        assert_eq!(X11_BUTTON2_MASK, 1 << 9);
        assert!(x11_pointer_mask_matches_trigger(
            X11_BUTTON2_MASK,
            MouseTriggerButton::MiddleClickHold
        ));
        assert!(!x11_pointer_mask_matches_trigger(
            (1 << 8) | (1 << 10),
            MouseTriggerButton::MiddleClickHold
        ));
        assert!(!x11_pointer_mask_matches_trigger(
            0xFFFF,
            MouseTriggerButton::Disabled
        ));
        assert!(!x11_pointer_mask_matches_trigger(
            0xFFFF,
            MouseTriggerButton::SideBackHold
        ));
        assert!(!x11_pointer_mask_matches_trigger(
            0xFFFF,
            MouseTriggerButton::SideForwardHold
        ));
    }

    #[test]
    fn resolve_v_keycode_falls_back_to_evdev_55_on_non_latin_layout() {
        assert_eq!(resolve_v_keycode(0), EVDEV_FALLBACK_V_KEYCODE);
        assert_eq!(resolve_v_keycode(0), 55);
        assert_eq!(resolve_v_keycode(55), 55);
        assert_eq!(resolve_v_keycode(61), 61);
    }

    #[test]
    fn paste_key_sequence_releases_modifiers_in_lifo_order_even_on_partial_failure() {
        let ctrl = 37;
        let shift = 50;
        let v = resolve_v_keycode(0);

        assert_eq!(
            plan_x11_paste_sequence(PasteShortcut::PrimaryV, ctrl, None, v),
            vec![(37, true), (55, true), (55, false), (37, false)]
        );
        assert_eq!(
            plan_x11_paste_sequence(PasteShortcut::CtrlShiftV, ctrl, Some(shift), v),
            vec![
                (37, true),
                (50, true),
                (55, true),
                (55, false),
                (50, false),
                (37, false),
            ]
        );

        let mut events = Vec::new();
        let res = execute_x11_paste_sequence_with(
            PasteShortcut::CtrlShiftV,
            ctrl,
            Some(shift),
            v,
            |kc, press| {
                events.push((kc, press));
                !(kc == v && press)
            },
        );
        assert!(res.is_err());
        assert_eq!(
            events,
            vec![(37, true), (50, true), (55, true), (50, false), (37, false)]
        );
    }

    #[test]
    fn x11_slot_registration_disables_windows_hook_fallback_and_tracks_generations()
    -> Result<(), PlatformError> {
        let issues = Arc::new(Mutex::new(Vec::new()));
        let issues_sink = Arc::clone(&issues);
        let cb: HotkeyRegistrationIssueCallback = Arc::new(move |issue| {
            if let Ok(mut g) = issues_sink.lock() {
                g.push(issue);
            }
        });

        let pause_id = parse_hotkey("Ctrl+Alt+P")?.id();
        let queue_id = parse_hotkey("Ctrl+Shift+G")?.id();
        let plan = plan_and_register_hotkey_slots_with_queue(
            HotkeySlotSpecsWithQueue {
                toggle: "Alt+V",
                compact: "Ctrl+\\",
                pause: "Ctrl+Alt+P",
                queue: Some("Ctrl+Shift+G"),
            },
            Some(HotkeyEventKind::TogglePanelPressed),
            false,
            &cb,
            |hk| {
                if hk.id() == pause_id || hk.id() == queue_id {
                    Err("grabbed by another X11 client".to_owned())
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

        let slot = GlobalHotkeyDispatchSlot::new();
        let active_gen = AtomicU64::new(0);
        let next_gen = AtomicU64::new(1);
        let g1 = HotkeyDispatchGenerationGuard::claim(&slot, &active_gen, &next_gen);
        let g2 = HotkeyDispatchGenerationGuard::claim(&slot, &active_gen, &next_gen);
        assert!(!g1.is_current());
        assert!(g2.is_current());
        drop(g1);
        assert!(g2.is_current());
        assert!(!slot.ensure_single_dispatcher());
        drop(g2);
        assert!(slot.ensure_single_dispatcher());
        slot.release_dispatcher();
        Ok(())
    }
}
