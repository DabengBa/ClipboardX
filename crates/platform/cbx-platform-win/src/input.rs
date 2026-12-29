//! Windows physical key/mouse polling, atomic `SendInput` paste/key synthesis, table-driven
//! `global-hotkey` registration, and single-track `WH_KEYBOARD_LL` pre-arm & passive key routing.

use cbx_domain::HotkeyCaptureSubscription;
#[cfg(target_os = "windows")]
use cbx_domain::{
    CapabilitySet, ForegroundWindowToken, InputCapabilitySource, PassivePanelKeyEvent,
    RuntimeCapabilityState,
};
use cbx_domain::{HotkeyEventKind, MouseTriggerButton, PlatformError, SimulatedKey};
use cbx_platform_shared::{
    GlobalHotkeySlots, HotkeyRegistrationIssueCallback, HotkeySubscription, InputBackend,
    PasteShortcut,
};
#[cfg(target_os = "windows")]
use cbx_platform_shared::{NativeWindowHandle, PassiveOverlayWakeupCallback};

/// Cross-channel deduplication window (milliseconds) guarding against simultaneous `WH_KEYBOARD_LL`
/// and `WM_HOTKEY` delivery of `TogglePanelPressed` on exotic keyboard drivers while still allowing
/// rapid intentional human double-taps (`>= 45ms`).
pub const DUAL_CHANNEL_TOGGLE_DEDUP_MS: u64 = 45;

/// Returns `true` when a `TogglePanelPressed` event should be dropped as an immediate cross-channel
/// duplicate of a toggle emitted on the complementary input channel (`WH_KEYBOARD_LL` vs `WM_HOTKEY`).
pub const fn should_dedup_dual_channel_toggle(
    last_from_hook: bool,
    last_tick_ms: u64,
    current_from_hook: bool,
    now_tick_ms: u64,
) -> bool {
    last_tick_ms != 0
        && last_from_hook != current_from_hook
        && now_tick_ms.saturating_sub(last_tick_ms) < DUAL_CHANNEL_TOGGLE_DEDUP_MS
}

/// Windows native implementation of [`InputBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct WinInputBackend;

impl WinInputBackend {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "windows")]
mod sim {
    use cbx_domain::MouseTriggerButton;
    use cbx_platform_shared::{parse_hotkey_spec, split_hotkey_spec, windows_vk_for_key};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        VK_CONTROL, VK_LBUTTON, VK_LWIN, VK_MBUTTON, VK_MENU, VK_RBUTTON, VK_RWIN, VK_SHIFT,
        VK_XBUTTON1, VK_XBUTTON2,
    };

    pub(super) use crate::ffi::kbd_hook::{
        sample_held_modifier_keys, send_native_key_tap, send_native_paste_chord,
    };
    use crate::ffi::win32_hwnd::is_vk_down;

    /// Hands `ch`, already received by the focused panel without an input method, to the
    /// text hand-off gate so the search box's IME composes it together with the keys after it.
    pub(super) fn hand_off_typed_char(ch: char) -> bool {
        use crate::ffi::ime_text::{current_layout_is_cjk, current_thread_layout, key_for_char};
        // Without an input method on the layout the literal character is already exact.
        if !current_layout_is_cjk() || !crate::ffi::win32_hwnd::main_window_is_foreground() {
            return false;
        }
        let Some((vk, needs_shift)) = key_for_char(ch, current_thread_layout()) else {
            return false;
        };
        let synth_shift = needs_shift && !is_vk_down(i32::from(VK_SHIFT.0));
        crate::ffi::kbd_hook::request_typed_key_handoff(vk, synth_shift)
    }

    pub(super) fn is_hotkey_modifier_held(hotkey_spec: &str) -> bool {
        is_modifier_held_with(hotkey_spec, is_vk_down)
    }

    pub(super) fn is_hotkey_main_key_held(hotkey_spec: &str) -> bool {
        is_main_key_held_with(hotkey_spec, is_vk_down)
    }

    pub(super) fn is_left_mouse_button_down() -> bool {
        is_vk_down(i32::from(VK_LBUTTON.0))
    }

    pub(super) fn is_any_mouse_button_down() -> bool {
        is_vk_down(i32::from(VK_LBUTTON.0))
            || is_vk_down(i32::from(VK_RBUTTON.0))
            || is_vk_down(i32::from(VK_MBUTTON.0))
    }

    const fn mouse_trigger_button_vk(button: MouseTriggerButton) -> Option<i32> {
        match button {
            MouseTriggerButton::Disabled => None,
            MouseTriggerButton::MiddleClickHold => Some(VK_MBUTTON.0 as i32),
            MouseTriggerButton::SideBackHold => Some(VK_XBUTTON1.0 as i32),
            MouseTriggerButton::SideForwardHold => Some(VK_XBUTTON2.0 as i32),
        }
    }

    pub(super) fn is_mouse_trigger_button_down(button: MouseTriggerButton) -> bool {
        mouse_trigger_button_vk(button).is_some_and(is_vk_down)
    }

    pub(super) fn are_any_modifiers_held() -> bool {
        [
            i32::from(VK_MENU.0),
            i32::from(VK_SHIFT.0),
            i32::from(VK_CONTROL.0),
            i32::from(VK_LWIN.0),
            i32::from(VK_RWIN.0),
        ]
        .into_iter()
        .any(is_vk_down)
    }

    pub(super) fn has_conflicting_modifiers_held(
        shortcut: cbx_platform_shared::PasteShortcut,
    ) -> bool {
        cbx_platform_shared::has_conflicting_paste_modifiers(shortcut, sample_held_modifier_keys())
    }

    fn is_modifier_held_with<F>(hotkey_spec: &str, is_down: F) -> bool
    where
        F: Fn(i32) -> bool,
    {
        let (mods, _) = split_hotkey_spec(hotkey_spec);
        if mods.is_empty() {
            return false;
        }
        if mods.alt && !is_down(i32::from(VK_MENU.0)) {
            return false;
        }
        if mods.ctrl && !is_down(i32::from(VK_CONTROL.0)) {
            return false;
        }
        if mods.shift && !is_down(i32::from(VK_SHIFT.0)) {
            return false;
        }
        if mods.meta && !(is_down(i32::from(VK_LWIN.0)) || is_down(i32::from(VK_RWIN.0))) {
            return false;
        }
        true
    }

    fn parse_main_key_vk(hotkey_spec: &str) -> Option<i32> {
        parse_hotkey_spec(hotkey_spec).map(|parsed| windows_vk_for_key(parsed.key) as i32)
    }

    fn is_main_key_held_with<F>(hotkey_spec: &str, is_down: F) -> bool
    where
        F: Fn(i32) -> bool,
    {
        let Some(vk) = parse_main_key_vk(hotkey_spec) else {
            return false;
        };
        is_down(vk)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const VK_V_I32: i32 = 0x56;

        #[test]
        fn alt_v_physical_hold_tracks_modifier_and_main_key_independently() {
            let both_down = |vk: i32| vk == i32::from(VK_MENU.0) || vk == VK_V_I32;
            let only_v_down = |vk: i32| vk == VK_V_I32;
            let only_alt_down = |vk: i32| vk == i32::from(VK_MENU.0);
            let none_down = |_vk: i32| false;

            assert!(is_modifier_held_with("Alt+V", both_down));
            assert!(is_main_key_held_with("Alt+V", both_down));

            assert!(!is_modifier_held_with("Alt+V", only_v_down));
            assert!(is_main_key_held_with("Alt+V", only_v_down));

            assert!(is_modifier_held_with("Alt+V", only_alt_down));
            assert!(!is_main_key_held_with("Alt+V", only_alt_down));

            assert!(!is_modifier_held_with("Alt+V", none_down));
            assert!(!is_main_key_held_with("Alt+V", none_down));
        }

        #[test]
        fn modifier_and_main_key_detection_covers_win_cmd_meta_and_extended_keys() {
            let rwin_v = |vk: i32| vk == i32::from(VK_RWIN.0) || vk == VK_V_I32;
            assert!(is_modifier_held_with("Win+V", rwin_v));
            assert!(is_modifier_held_with("Cmd+V", rwin_v));
            assert!(is_modifier_held_with("Meta+V", rwin_v));
            assert!(is_main_key_held_with("Win+V", rwin_v));

            assert!(!is_modifier_held_with("F8", |_| true));
            assert_eq!(parse_main_key_vk("Alt+F8"), Some(0x77));
            assert_eq!(parse_main_key_vk("Ctrl+\\"), Some(0xDC));
            assert_eq!(parse_main_key_vk("Alt+Insert"), Some(0x2D));
            assert_eq!(parse_main_key_vk("Ctrl+PageDown"), Some(0x22));
            assert_eq!(parse_main_key_vk("Ctrl+Shift+1"), Some(0x31));
            assert_eq!(parse_main_key_vk("Alt+"), None);
        }

        #[test]
        fn mouse_trigger_button_maps_to_expected_win32_virtual_keys() {
            assert_eq!(mouse_trigger_button_vk(MouseTriggerButton::Disabled), None);
            assert_eq!(
                mouse_trigger_button_vk(MouseTriggerButton::MiddleClickHold),
                Some(0x04)
            );
            assert_eq!(
                mouse_trigger_button_vk(MouseTriggerButton::SideBackHold),
                Some(0x05)
            );
            assert_eq!(
                mouse_trigger_button_vk(MouseTriggerButton::SideForwardHold),
                Some(0x06)
            );
        }
    }
}

#[cfg(target_os = "windows")]
#[path = "input_hook_engine.rs"]
mod hook_engine;

#[cfg(target_os = "windows")]
#[path = "input_win_hotkey.rs"]
mod win_hotkey;

#[cfg(target_os = "windows")]
impl InputBackend for WinInputBackend {
    fn is_hotkey_modifier_held(&self, hotkey_spec: &str) -> bool {
        sim::is_hotkey_modifier_held(hotkey_spec)
    }

    fn is_hotkey_main_key_held(&self, hotkey_spec: &str) -> bool {
        sim::is_hotkey_main_key_held(hotkey_spec)
    }

    fn are_any_modifiers_held(&self) -> bool {
        sim::are_any_modifiers_held()
    }

    fn supports_modifier_aware_paste(&self) -> bool {
        true
    }

    fn has_conflicting_modifiers_held(&self, shortcut: PasteShortcut) -> bool {
        sim::has_conflicting_modifiers_held(shortcut)
    }

    fn is_left_mouse_button_down(&self) -> bool {
        sim::is_left_mouse_button_down()
    }

    fn is_any_mouse_button_down(&self) -> bool {
        sim::is_any_mouse_button_down()
    }

    fn is_mouse_trigger_button_down(&self, button: MouseTriggerButton) -> bool {
        sim::is_mouse_trigger_button_down(button)
    }

    fn is_accessibility_trusted(&self) -> bool {
        true
    }

    fn probe_sensitive_input(&self, target: Option<ForegroundWindowToken>) -> CapabilitySet {
        let state = target.map_or(
            RuntimeCapabilityState::Unknown,
            crate::ffi::input_access::probe_sensitive_input,
        );
        CapabilitySet::sensitive_input(state, InputCapabilitySource::WindowsInputDesktop)
    }

    fn send_native_paste_with_shortcut(
        &self,
        shortcut: PasteShortcut,
        _target: Option<cbx_domain::ForegroundWindowToken>,
    ) -> Option<Result<(), PlatformError>> {
        Some(sim::send_native_paste_chord(shortcut))
    }

    fn send_native_key_tap(&self, key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        Some(sim::send_native_key_tap(key))
    }

    fn hand_off_typed_char(&self, ch: char) -> bool {
        sim::hand_off_typed_char(ch)
    }

    fn register_global_hotkeys(
        &self,
        slots: &GlobalHotkeySlots,
        required_slot: Option<HotkeyEventKind>,
        on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        win_hotkey::register_global_hotkeys(slots, required_slot, on_issue)
    }

    fn start_hotkey_capture(
        &self,
    ) -> Result<Option<Box<dyn HotkeyCaptureSubscription>>, PlatformError> {
        win_hotkey::start_hotkey_capture()
    }

    fn set_passive_overlay_wakeup(&self, wakeup: Option<PassiveOverlayWakeupCallback>) {
        win_hotkey::set_passive_overlay_wakeup(wakeup);
    }

    fn arm_passive_overlay_summon(&self) -> cbx_platform_shared::PassiveOverlayEpoch {
        win_hotkey::arm_passive_overlay_summon()
    }

    fn commit_passive_overlay_visible(
        &self,
        epoch: cbx_platform_shared::PassiveOverlayEpoch,
        main_handle: Option<NativeWindowHandle>,
    ) {
        win_hotkey::commit_passive_overlay_visible(epoch, main_handle);
    }

    fn disarm_passive_overlay_capture(&self) {
        win_hotkey::disarm_passive_overlay_capture();
    }

    fn poll_passive_overlay_key(&self) -> Option<PassivePanelKeyEvent> {
        win_hotkey::poll_passive_overlay_key()
    }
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
        let parsed = match watch {
            None => None,
            Some((spec, sink)) => {
                let Some(parsed) = cbx_platform_shared::parse_hotkey_spec(spec) else {
                    return false;
                };
                let vk = cbx_platform_shared::windows_vk_for_key(parsed.key);
                if vk == 0 {
                    return false;
                }
                Some((parsed.modifiers, vk, sink))
            }
        };
        crate::ffi::kbd_hook::watch_hotkey_release(parsed)
    }
}

#[cfg(target_os = "windows")]
#[path = "input_pointer_watch.rs"]
mod pointer_watch;

#[cfg(not(target_os = "windows"))]
impl InputBackend for WinInputBackend {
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
        None
    }

    fn send_native_key_tap(&self, _key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        None
    }

    fn register_global_hotkeys(
        &self,
        _slots: &GlobalHotkeySlots,
        _required_slot: Option<HotkeyEventKind>,
        _on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        Err(PlatformError::unsupported(
            "Windows input backend is unavailable on non-Windows targets".to_owned(),
        ))
    }

    fn start_hotkey_capture(
        &self,
    ) -> Result<Option<Box<dyn HotkeyCaptureSubscription>>, PlatformError> {
        Ok(None)
    }
}

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;
