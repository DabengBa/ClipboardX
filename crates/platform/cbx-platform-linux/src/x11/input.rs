//! Linux X11 [`InputBackend`] implementation (`XTestFakeKeyEvent`, `XQueryKeymap`, `XQueryPointer`, `global-hotkey`).

#[cfg(test)]
use std::sync::atomic::AtomicU64;

#[cfg(target_os = "linux")]
use cbx_domain::{
    CapabilitySet, ForegroundWindowToken, InputCapabilitySource, RuntimeCapabilityState,
};
use cbx_domain::{HotkeyEventKind, MouseTriggerButton, PlatformError, SimulatedKey};
#[cfg(test)]
use cbx_platform_shared::GlobalHotkeyDispatchSlot;
pub use cbx_platform_shared::HotkeyDispatchGenerationGuard;
#[cfg(target_os = "linux")]
use cbx_platform_shared::should_use_linux_wayland_backends_from_process;
use cbx_platform_shared::{
    ChordKey, GlobalHotkeySlots, HeldModifierKeys, HotkeyRegistrationIssueCallback,
    HotkeySubscription, InputBackend, PasteShortcut, plan_modifier_aware_paste_steps,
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

/// Resolved X11 keycodes for modifier-aware XTest paste injection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct X11PasteKeycodes {
    pub left_ctrl: u8,
    pub right_ctrl: u8,
    pub left_shift: u8,
    pub right_shift: u8,
    pub left_alt: u8,
    pub right_alt: u8,
    pub left_meta: u8,
    pub right_meta: u8,
    pub key_v: u8,
}

impl X11PasteKeycodes {
    fn keycode_for(&self, key: ChordKey) -> u8 {
        match key {
            ChordKey::LeftCtrl => {
                if self.left_ctrl != 0 {
                    self.left_ctrl
                } else {
                    self.right_ctrl
                }
            }
            ChordKey::RightCtrl => self.right_ctrl,
            ChordKey::LeftShift => {
                if self.left_shift != 0 {
                    self.left_shift
                } else {
                    self.right_shift
                }
            }
            ChordKey::RightShift => self.right_shift,
            ChordKey::LeftAlt => self.left_alt,
            ChordKey::RightAlt => self.right_alt,
            ChordKey::LeftMeta => self.left_meta,
            ChordKey::RightMeta => self.right_meta,
            ChordKey::KeyV => self.key_v,
        }
    }
}

/// Plans the ordered `(keycode, is_press)` XTest sequence for `shortcut` preserving `held`
/// physical modifier keys across consecutive hotkey taps.
pub fn plan_x11_paste_sequence(
    shortcut: PasteShortcut,
    keycodes: X11PasteKeycodes,
    held: HeldModifierKeys,
) -> Result<Vec<(u8, bool)>, PlatformError> {
    plan_modifier_aware_paste_steps(shortcut, held)?
        .into_iter()
        .map(|step| {
            let kc = keycodes.keycode_for(step.key);
            if kc == 0 {
                return Err(PlatformError::PasteKeyNotSent);
            }
            Ok((kc, step.press))
        })
        .collect()
}

/// Executes a modifier-aware paste chord via `emit_key`, rolling back every already-emitted
/// modifier transition in reverse order if an intermediate XTest call fails.
pub fn execute_x11_paste_sequence_with<F>(
    shortcut: PasteShortcut,
    keycodes: X11PasteKeycodes,
    held: HeldModifierKeys,
    mut emit_key: F,
) -> Result<(), PlatformError>
where
    F: FnMut(u8, bool) -> bool,
{
    let sequence = plan_x11_paste_sequence(shortcut, keycodes, held)?;
    let mut applied: Vec<(u8, bool)> = Vec::with_capacity(sequence.len());

    for (kc, is_press) in sequence {
        if emit_key(kc, is_press) {
            applied.push((kc, is_press));
        } else {
            for (prev_kc, prev_press) in applied.into_iter().rev() {
                if prev_kc == keycodes.key_v && !prev_press {
                    continue;
                }
                let _ = emit_key(prev_kc, !prev_press);
            }
            return Err(PlatformError::input_simulation(
                "XTestFakeKeyEvent paste chord sequence failed".to_owned(),
            ));
        }
    }

    Ok(())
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
    use cbx_platform_shared::input::TimedHotkey;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;

    use cbx_domain::{HotkeyEventKind, MouseTriggerButton, PlatformError, SimulatedKey};
    use cbx_platform_shared::{
        CanonicalKey, GlobalHotkeyDispatchSlot, GlobalHotkeySlots, HotkeyRegistrationIssueCallback,
        HotkeySubscription, PasteShortcut, XK_ALT_L, XK_ALT_R, XK_CONTROL_L, XK_CONTROL_R,
        XK_SHIFT_L, XK_SHIFT_R, XK_SUPER_L, XK_SUPER_R, parse_hotkey_spec,
        plan_and_register_global_hotkeys, resolve_hotkey_event,
        should_use_linux_wayland_backends_from_process, x11_keysym_for_key,
    };
    use crossbeam_channel::{Receiver, Sender};
    use global_hotkey::hotkey::HotKey;
    use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

    use super::{
        HotkeyDispatchGenerationGuard, X11PasteKeycodes, execute_x11_paste_sequence_with,
        resolve_v_keycode, x11_pointer_mask_matches_trigger,
    };
    use crate::ffi::x11::{
        BUTTON1_MASK, BUTTON2_MASK, BUTTON3_MASK, init_x11_threads_if_available, u64_to_ulong,
        with_x11,
    };

    type X11HotkeyWakeupSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync + 'static>>>>;

    struct ActiveX11HotkeySink {
        generation: u64,
        bindings: Vec<(u32, HotkeyEventKind)>,
        tx: Sender<TimedHotkey>,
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
                        let wakeup_cb = ACTIVE_X11_HOTKEY_SINK.lock().ok().and_then(|slot| {
                            let sink = slot.as_ref()?;
                            if ACTIVE_HOTKEY_GEN.load(Ordering::Acquire) != sink.generation {
                                return None;
                            }
                            let mapped =
                                match (ev.state, resolve_hotkey_event(&sink.bindings, ev.id)?) {
                                    (HotKeyState::Pressed, kind) => kind,
                                    (
                                        HotKeyState::Released,
                                        HotkeyEventKind::TogglePanelPressed,
                                    ) => HotkeyEventKind::TogglePanelReleased,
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

    pub(super) fn supports_modifier_aware_paste() -> bool {
        !should_use_linux_wayland_backends_from_process()
    }

    pub(super) fn has_conflicting_modifiers_held(shortcut: PasteShortcut) -> bool {
        if should_use_linux_wayland_backends_from_process() {
            return are_any_modifiers_held();
        }
        with_x11(|conn| {
            let km = conn.read_keymap();
            let held = cbx_platform_shared::HeldModifierKeys {
                left_ctrl: conn.keymap_is_any_sym_down(&km, &[XK_CONTROL_L]),
                right_ctrl: conn.keymap_is_any_sym_down(&km, &[XK_CONTROL_R]),
                left_shift: conn.keymap_is_any_sym_down(&km, &[XK_SHIFT_L]),
                right_shift: conn.keymap_is_any_sym_down(&km, &[XK_SHIFT_R]),
                left_alt: conn.keymap_is_any_sym_down(&km, &[XK_ALT_L]),
                right_alt: conn.keymap_is_any_sym_down(&km, &[XK_ALT_R]),
                left_meta: conn.keymap_is_any_sym_down(&km, &[XK_SUPER_L]),
                right_meta: conn.keymap_is_any_sym_down(&km, &[XK_SUPER_R]),
            };
            cbx_platform_shared::has_conflicting_paste_modifiers(shortcut, held)
        })
        .unwrap_or_else(are_any_modifiers_held)
    }

    pub(super) fn send_native_paste_with_shortcut(
        shortcut: PasteShortcut,
        target: Option<cbx_domain::ForegroundWindowToken>,
    ) -> Option<Result<(), PlatformError>> {
        if should_use_linux_wayland_backends_from_process() {
            return Some(Err(PlatformError::unsupported(
                "Wayland session blocks XTest synthetic paste".to_owned(),
            )));
        }

        let res = with_x11(|conn| {
            if !conn.xtest_supported() {
                return Err(PlatformError::unsupported(
                    "libXtst.so.6 or XTEST extension is unavailable".to_owned(),
                ));
            }

            let left_ctrl = conn.keysym_to_keycode(u64_to_ulong(XK_CONTROL_L));
            let right_ctrl = conn.keysym_to_keycode(u64_to_ulong(XK_CONTROL_R));
            if left_ctrl == 0 && right_ctrl == 0 {
                return Err(PlatformError::input_simulation(
                    "failed to resolve X11 keycode for Control modifier".to_owned(),
                ));
            }
            let left_shift = conn.keysym_to_keycode(u64_to_ulong(XK_SHIFT_L));
            let right_shift = conn.keysym_to_keycode(u64_to_ulong(XK_SHIFT_R));
            if shortcut == PasteShortcut::CtrlShiftV && left_shift == 0 && right_shift == 0 {
                return Err(PlatformError::input_simulation(
                    "failed to resolve X11 keycode for Shift modifier".to_owned(),
                ));
            }

            let Some(v_sym) = x11_keysym_for_key(CanonicalKey::KeyV) else {
                return Err(PlatformError::input_simulation(
                    "missing X11 keysym mapping for KeyV".to_owned(),
                ));
            };
            let v_kc = resolve_v_keycode(conn.keysym_to_keycode(u64_to_ulong(v_sym)));
            let km = conn.read_keymap();
            let keycodes = X11PasteKeycodes {
                left_ctrl,
                right_ctrl,
                left_shift,
                right_shift,
                left_alt: conn.keysym_to_keycode(u64_to_ulong(XK_ALT_L)),
                right_alt: conn.keysym_to_keycode(u64_to_ulong(XK_ALT_R)),
                left_meta: conn.keysym_to_keycode(u64_to_ulong(XK_SUPER_L)),
                right_meta: conn.keysym_to_keycode(u64_to_ulong(XK_SUPER_R)),
                key_v: v_kc,
            };
            let held = cbx_platform_shared::HeldModifierKeys {
                left_ctrl: conn.keymap_is_any_sym_down(&km, &[XK_CONTROL_L]),
                right_ctrl: conn.keymap_is_any_sym_down(&km, &[XK_CONTROL_R]),
                left_shift: conn.keymap_is_any_sym_down(&km, &[XK_SHIFT_L]),
                right_shift: conn.keymap_is_any_sym_down(&km, &[XK_SHIFT_R]),
                left_alt: conn.keymap_is_any_sym_down(&km, &[XK_ALT_L]),
                right_alt: conn.keymap_is_any_sym_down(&km, &[XK_ALT_R]),
                left_meta: conn.keymap_is_any_sym_down(&km, &[XK_SUPER_L]),
                right_meta: conn.keymap_is_any_sym_down(&km, &[XK_SUPER_R]),
            };

            // Keymap and extension lookups can outlive the preceding focus check.
            if let Some(target) = target {
                let Ok(xid) = std::ffi::c_ulong::try_from(target.0) else {
                    return Err(PlatformError::window("invalid X11 paste target"));
                };
                if !conn.keyboard_target_matches(xid) {
                    return Err(PlatformError::window(
                        "X11 keyboard target changed before paste",
                    ));
                }
            }
            let outcome =
                execute_x11_paste_sequence_with(shortcut, keycodes, held, |kc, is_press| {
                    conn.xtest_fake_key(kc, is_press)
                });
            conn.sync();
            outcome
        });

        Some(res.unwrap_or_else(|| {
            Err(PlatformError::unsupported(
                "X11 display unavailable for synthetic paste".to_owned(),
            ))
        }))
    }

    pub(super) fn send_native_key_tap(key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        if should_use_linux_wayland_backends_from_process() {
            return Some(Err(PlatformError::unsupported(
                "Wayland session blocks XTest synthetic key taps".to_owned(),
            )));
        }

        let canonical = match key {
            SimulatedKey::Tab => CanonicalKey::Tab,
            SimulatedKey::Enter => CanonicalKey::Enter,
        };

        let res = with_x11(|conn| {
            if !conn.xtest_supported() {
                return Err(PlatformError::unsupported(
                    "libXtst.so.6 or XTEST extension is unavailable".to_owned(),
                ));
            }

            let Some(sym) = x11_keysym_for_key(canonical) else {
                return Err(PlatformError::input_simulation(
                    "missing X11 keysym mapping for simulated key".to_owned(),
                ));
            };
            let kc = conn.keysym_to_keycode(u64_to_ulong(sym));
            if kc == 0 {
                return Err(PlatformError::input_simulation(
                    "failed to resolve X11 keycode for simulated key".to_owned(),
                ));
            }

            if !conn.xtest_fake_key(kc, true) {
                return Err(PlatformError::input_simulation(
                    "XTestFakeKeyEvent key press failed".to_owned(),
                ));
            }
            let released = conn.xtest_fake_key(kc, false);
            conn.sync();

            if released {
                Ok(())
            } else {
                Err(PlatformError::input_simulation(
                    "XTestFakeKeyEvent key release failed".to_owned(),
                ))
            }
        });

        Some(res.unwrap_or_else(|| {
            Err(PlatformError::unsupported(
                "X11 display unavailable for synthetic key tap".to_owned(),
            ))
        }))
    }

    struct X11HotkeySubscription {
        manager: GlobalHotKeyManager,
        rx: Receiver<TimedHotkey>,
        wakeup: X11HotkeyWakeupSlot,
        relay_active: bool,
        bindings: Vec<(u32, HotkeyEventKind)>,
        registered: Vec<HotKey>,
        guard: HotkeyDispatchGenerationGuard<'static>,
    }

    impl HotkeySubscription for X11HotkeySubscription {
        fn poll_event(&self) -> Option<TimedHotkey> {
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
                if let Some(kind) = resolve_hotkey_event(&self.bindings, ev.id) {
                    match (ev.state, kind) {
                        (HotKeyState::Pressed, k) => return Some(TimedHotkey::observed(k)),
                        (HotKeyState::Released, HotkeyEventKind::TogglePanelPressed) => {
                            return Some(TimedHotkey::observed(
                                HotkeyEventKind::TogglePanelReleased,
                            ));
                        }
                        (HotKeyState::Released, _) => {}
                    }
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

    pub(super) fn register_global_hotkeys(
        slots: &GlobalHotkeySlots,
        required_slot: Option<HotkeyEventKind>,
        on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        init_x11_threads_if_available();
        let manager = GlobalHotKeyManager::new().map_err(|err| {
            PlatformError::hotkey(format!("init X11 hotkey manager failed: {err}"))
        })?;

        let plan = plan_and_register_global_hotkeys(
            slots,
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
        let (tx, rx) = crossbeam_channel::bounded::<TimedHotkey>(32);
        let wakeup: X11HotkeyWakeupSlot = Arc::new(Mutex::new(None));
        let generation = ACTIVE_HOTKEY_GEN.load(Ordering::Acquire);
        if let Ok(mut slot) = ACTIVE_X11_HOTKEY_SINK.lock() {
            *slot = Some(ActiveX11HotkeySink {
                generation,
                bindings: plan.bindings.clone(),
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
            bindings: plan.bindings,
            registered: plan.registered,
            guard,
        }))
    }
}

impl InputBackend for LinuxX11InputBackend {
    fn watch_pointer_buttons(&self, sink: Option<cbx_platform_shared::PointerButtonSink>) -> bool {
        #[cfg(target_os = "linux")]
        {
            crate::ffi::x11_desktop_events::watch_pointer(sink)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = sink;
            false
        }
    }

    fn watch_pointer_motion(&self, sink: Option<cbx_platform_shared::PointerMotionSink>) -> bool {
        #[cfg(target_os = "linux")]
        {
            crate::ffi::x11_desktop_events::watch_pointer_motion(sink)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = sink;
            false
        }
    }

    fn watch_hotkey_release(
        &self,
        watch: Option<(&str, cbx_platform_shared::HotkeyReleaseSink)>,
    ) -> bool {
        #[cfg(target_os = "linux")]
        {
            match watch {
                None => crate::ffi::x11_desktop_events::watch_raw_key_release(None),
                Some((spec, sink)) => {
                    let owned_spec = spec.to_owned();
                    let cb = std::sync::Arc::new(move || {
                        let main_key_held = imp::is_hotkey_main_key_held(&owned_spec);
                        let modifier_held = imp::is_hotkey_modifier_held(&owned_spec);
                        sink(cbx_platform_shared::HotkeyReleaseEvent {
                            occurred_at: std::time::Instant::now(),
                            main_key_held,
                            modifier_held,
                        });
                    });
                    crate::ffi::x11_desktop_events::watch_raw_key_release(Some(cb))
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = watch;
            false
        }
    }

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

    fn supports_modifier_aware_paste(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::supports_modifier_aware_paste()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn has_conflicting_modifiers_held(&self, shortcut: PasteShortcut) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::has_conflicting_modifiers_held(shortcut)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = shortcut;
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

    #[cfg(target_os = "linux")]
    fn probe_sensitive_input(&self, _target: Option<ForegroundWindowToken>) -> CapabilitySet {
        if should_use_linux_wayland_backends_from_process() {
            return CapabilitySet::sensitive_input(
                RuntimeCapabilityState::Unsupported,
                InputCapabilitySource::WaylandTargetVerification,
            );
        }
        let state = match crate::ffi::x11::probe_x11_and_xtest(true) {
            (true, true) => RuntimeCapabilityState::Supported,
            (true, false) => RuntimeCapabilityState::Unsupported,
            // The combined probe does not expose separate display connection errors.
            (false, _) => RuntimeCapabilityState::Unknown,
        };
        CapabilitySet::sensitive_input(state, InputCapabilitySource::X11Xtest)
    }

    fn send_native_paste_with_shortcut(
        &self,
        shortcut: PasteShortcut,
        target: Option<cbx_domain::ForegroundWindowToken>,
    ) -> Option<Result<(), PlatformError>> {
        #[cfg(target_os = "linux")]
        {
            imp::send_native_paste_with_shortcut(shortcut, target)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (shortcut, target);
            Some(Err(PlatformError::unsupported(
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
            Some(Err(PlatformError::unsupported(
                "Linux XTest backend unavailable on non-Linux target".to_owned(),
            )))
        }
    }

    fn register_global_hotkeys(
        &self,
        slots: &GlobalHotkeySlots,
        required_slot: Option<HotkeyEventKind>,
        on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        #[cfg(target_os = "linux")]
        {
            imp::register_global_hotkeys(slots, required_slot, on_issue)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (slots, required_slot, on_issue);
            Err(PlatformError::unsupported(
                "Linux X11 global hotkeys are only available on Linux".to_owned(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use cbx_domain::QuickPasteHotkeyPrefix;
    use cbx_platform_shared::{
        parse_hotkey, plan_and_register_global_hotkeys, resolve_hotkey_event,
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
    fn paste_key_sequence_preserves_held_modifiers_and_rolls_back_on_partial_failure() {
        let keycodes = X11PasteKeycodes {
            left_ctrl: 37,
            left_shift: 50,
            key_v: resolve_v_keycode(0),
            ..X11PasteKeycodes::default()
        };
        let idle = HeldModifierKeys::default();

        assert_eq!(
            plan_x11_paste_sequence(PasteShortcut::PrimaryV, keycodes, idle).expect("idle chord"),
            vec![(37, true), (55, true), (55, false), (37, false)]
        );
        assert_eq!(
            plan_x11_paste_sequence(PasteShortcut::CtrlShiftV, keycodes, idle).expect("idle chord"),
            vec![
                (37, true),
                (50, true),
                (55, true),
                (55, false),
                (50, false),
                (37, false),
            ]
        );

        let held_ctrl_shift = HeldModifierKeys {
            left_ctrl: true,
            left_shift: true,
            ..HeldModifierKeys::default()
        };
        let mut events = Vec::new();
        for (keys, held, expected) in [
            (keycodes, held_ctrl_shift, PlatformError::ModifiersHeld),
            (
                X11PasteKeycodes {
                    key_v: 0,
                    ..keycodes
                },
                idle,
                PlatformError::PasteKeyNotSent,
            ),
        ] {
            assert_eq!(
                execute_x11_paste_sequence_with(
                    PasteShortcut::PrimaryV,
                    keys,
                    held,
                    |kc, press| {
                        events.push((kc, press));
                        true
                    }
                ),
                Err(expected)
            );
            assert!(events.is_empty());
        }
        let res = execute_x11_paste_sequence_with(
            PasteShortcut::CtrlShiftV,
            keycodes,
            idle,
            |kc, press| {
                events.push((kc, press));
                !(kc == keycodes.key_v && press)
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
        let plan = plan_and_register_global_hotkeys(
            &GlobalHotkeySlots {
                toggle: "Alt+V".to_owned(),
                compact: Some("Ctrl+\\".to_owned()),
                pause: Some("Ctrl+Alt+P".to_owned()),
                queue_paste: Some("Ctrl+Shift+G".to_owned()),
                quick_paste_prefix: QuickPasteHotkeyPrefix::Disabled,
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
        assert_eq!(resolve_hotkey_event(&plan.bindings, queue_id), None);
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
