use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};

use cbx_domain::{CapturedHotkeyEvent, HotkeyCaptureSubscription};
use cbx_domain::{HotkeyEventKind, PassivePanelKeyEvent, PlatformError};
use cbx_platform_shared::input::TimedHotkey;
use cbx_platform_shared::{
    GlobalHotkeyDispatchSlot, GlobalHotkeySlots, HeldKey, HotkeyModifiers,
    HotkeyRegistrationIssueCallback, HotkeySubscription, NativeWindowHandle, PassiveOverlayEpoch,
    PassiveOverlaySession, PassiveOverlayWakeupCallback, PlannedHookBinding, global_window_roles,
    is_reserved_system_key, parse_global_hotkey_spec, plan_and_register_global_hotkeys,
    requires_native_text_input, resolve_hotkey_event,
};
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

use super::hook_engine::{CaptureDecisionEngine, HookDecisionEngine, PassiveTextKey};
use crate::ffi::ime_text::{KeyText, foreground_text_context, translate_key};
use crate::ffi::kbd_hook::{
    LockFreePassiveKeyRing, LowLevelHookAction, LowLevelKeyHandler, LowLevelKeyboardHook,
    PowerAwareMessagePump, PowerResumePumpState, RawKeyInput, TextHandoffRequest, current_tick_ms,
    query_physical_modifiers, request_runtime_hook_chain_refresh, request_text_handoff_reset,
    set_hotkey_wake_callback, set_passive_wake_callback, set_raw_keyboard_watch_from_any_thread,
    signal_passive_wake_lock_free,
};
use crate::ffi::win32_hwnd::is_hwnd_currently_visible_lock_free;

static DISPATCH_SLOT: GlobalHotkeyDispatchSlot = GlobalHotkeyDispatchSlot::new();
static PASSIVE_OVERLAY_SESSION: PassiveOverlaySession = PassiveOverlaySession::new();
static PASSIVE_OVERLAY_KEY_RING: LockFreePassiveKeyRing = LockFreePassiveKeyRing::new();

pub(super) fn set_passive_overlay_wakeup(wakeup: Option<PassiveOverlayWakeupCallback>) {
    set_passive_wake_callback(wakeup);
}

pub(super) fn arm_passive_overlay_summon() -> PassiveOverlayEpoch {
    request_runtime_hook_chain_refresh();
    set_raw_keyboard_watch_from_any_thread(false);
    PASSIVE_OVERLAY_SESSION.arm_summon_at(current_tick_ms(), query_physical_modifiers())
}

pub(super) fn commit_passive_overlay_visible(
    epoch: PassiveOverlayEpoch,
    main_handle: Option<NativeWindowHandle>,
) {
    let raw_hwnd = match main_handle {
        Some(NativeWindowHandle::Win32Hwnd(nz)) => nz.get() as usize,
        _ => global_window_roles().main_handle_lock_free(),
    };
    let _ = PASSIVE_OVERLAY_SESSION.commit_visible_hwnd(epoch, raw_hwnd);
}

pub(super) fn disarm_passive_overlay_capture() {
    let _ = PASSIVE_OVERLAY_SESSION.disarm();
    PASSIVE_OVERLAY_KEY_RING.clear();
    request_text_handoff_reset();
    set_raw_keyboard_watch_from_any_thread(true);
}

pub(super) fn poll_passive_overlay_key() -> Option<PassivePanelKeyEvent> {
    PASSIVE_OVERLAY_KEY_RING.pop()
}

fn push_passive_overlay_key(ev: PassivePanelKeyEvent) {
    PASSIVE_OVERLAY_KEY_RING.push(ev);
    signal_passive_wake_lock_free();
}

struct HotkeyPumpThreadState {
    manager: GlobalHotKeyManager,
    registered: Vec<HotKey>,
}

pub(super) fn rebind_hotkeys_after_power_resume<U, R>(
    registered: &[HotKey],
    mut unregister_fn: U,
    mut register_fn: R,
) -> usize
where
    U: FnMut(HotKey),
    R: FnMut(HotKey) -> Result<(), String>,
{
    let mut rebound = 0usize;
    for &hk in registered {
        unregister_fn(hk);
        match register_fn(hk) {
            Ok(()) => rebound += 1,
            Err(err) => {
                tracing::warn!(
                    hotkey_id = hk.id(),
                    error = %err,
                    "failed to rebind Windows RegisterHotKey slot after power resume"
                );
            }
        }
    }
    rebound
}

impl PowerResumePumpState for HotkeyPumpThreadState {
    fn on_power_resume(&mut self) {
        if self.registered.is_empty() {
            return;
        }
        let manager = &self.manager;
        let rebound = rebind_hotkeys_after_power_resume(
            &self.registered,
            |hk| {
                let _ = manager.unregister(hk);
            },
            |hk| manager.register(hk).map_err(|err| err.to_string()),
        );
        tracing::debug!(
            rebound,
            total = self.registered.len(),
            "rebound Windows RegisterHotKey slots after power resume"
        );
    }

    fn teardown(&mut self) {
        let _ = self.manager.unregister_all(&self.registered);
    }
}

struct RuntimeHookHandler {
    engine: HookDecisionEngine,
    tx: SyncSender<TimedHotkey>,
}

impl LowLevelKeyHandler for RuntimeHookHandler {
    fn on_key(&mut self, input: RawKeyInput) -> LowLevelHookAction {
        let now_ms = current_tick_ms();
        let fallback_main_hwnd = global_window_roles().main_handle_lock_free();
        let session_eval = PASSIVE_OVERLAY_SESSION.evaluate_hook_tick(
            input.injection,
            input.logical_mods,
            fallback_main_hwnd,
            is_hwnd_currently_visible_lock_free,
            || now_ms,
        );
        if session_eval.fail_open_disarmed {
            PASSIVE_OVERLAY_KEY_RING.clear();
            crate::ffi::kbd_hook::request_text_handoff_reset();
            crate::ffi::kbd_hook::set_raw_keyboard_watch_from_any_thread(true);
        }
        let dec = self
            .engine
            .process(input, session_eval.active, session_eval.residual_mods);
        if let Some(ev) = dec.emit {
            if ev == HotkeyEventKind::TogglePanelPressed {
                let main_visible = fallback_main_hwnd != 0
                    && is_hwnd_currently_visible_lock_free(fallback_main_hwnd);
                PASSIVE_OVERLAY_SESSION.on_summon_hotkey_in_hook(
                    now_ms,
                    input.logical_mods,
                    !main_visible,
                );
            }
            let _ = self.tx.try_send(TimedHotkey::observed(ev));
            signal_passive_wake_lock_free();
        }
        if let Some(pev) = dec.passive_key {
            push_passive_overlay_key(pev);
        }
        let action = LowLevelHookAction {
            suppress: dec.suppress,
            send_win_mask: dec.send_win_mask,
            text_handoff: None,
        };
        match dec.passive_text {
            Some(text) => self.route_passive_text(text, action),
            None => action,
        }
    }

    fn on_power_resume(&mut self) {
        self.engine.reset_latched_state();
    }

    fn on_text_handoff_started(&mut self) {
        push_passive_overlay_key(PassivePanelKeyEvent::TextInputHandoff);
    }

    fn on_text_handoff_settled(&mut self) {
        push_passive_overlay_key(PassivePanelKeyEvent::TextInputSettled);
    }

    fn on_text_handoff_released(&mut self, held: &[HeldKey]) {
        // The panel could not take focus: deliver printable keys as literal search text in the
        // external app's layout, tracking Shift/Ctrl/Alt/Meta so modifier chords are never
        // mistyped as letters, then settle the session hand-off.
        let layout = foreground_text_context().layout;
        let mut mods = HotkeyModifiers::NONE;
        for key in held {
            if update_released_mods(&mut mods, key.vk, !key.key_up) {
                continue;
            }
            if key.key_up || mods.ctrl || mods.alt || mods.meta {
                continue;
            }
            if let KeyText::Text(text) = translate_key(key.vk, key.scan, mods, false, layout) {
                for ch in text.chars() {
                    PASSIVE_OVERLAY_KEY_RING.push(PassivePanelKeyEvent::TypeToSearch(ch));
                }
            }
        }
        PASSIVE_OVERLAY_KEY_RING.push(PassivePanelKeyEvent::TextInputSettled);
        signal_passive_wake_lock_free();
    }
}

const fn update_released_mods(mods: &mut HotkeyModifiers, vk: u32, down: bool) -> bool {
    match vk {
        0x10 | 0xA0 | 0xA1 => {
            mods.shift = down;
            true
        }
        0x11 | 0xA2 | 0xA3 => {
            mods.ctrl = down;
            true
        }
        0x12 | 0xA4 | 0xA5 => {
            mods.alt = down;
            true
        }
        0x5B | 0x5C => {
            mods.meta = down;
            true
        }
        _ => false,
    }
}

impl RuntimeHookHandler {
    /// Turns a passive text key into literal search text in the external app's layout, or into
    /// a text-input hand-off when that app's input method composes letters (or the key is dead).
    fn route_passive_text(
        &mut self,
        text: PassiveTextKey,
        mut action: LowLevelHookAction,
    ) -> LowLevelHookAction {
        let target = foreground_text_context();
        match translate_key(text.vk, 0, text.mods, text.alt_gr, target.layout) {
            KeyText::Nothing => {
                action.suppress = false;
            }
            KeyText::DeadKey => {
                action.text_handoff = Some(TextHandoffRequest { wanted: None });
            }
            KeyText::Text(chars) => {
                if requires_native_text_input(target.cjk, target.ime) {
                    action.text_handoff = Some(TextHandoffRequest { wanted: target.ime });
                } else {
                    self.engine.latch_swallowed(text.vk);
                    for ch in chars.chars() {
                        PASSIVE_OVERLAY_KEY_RING.push(PassivePanelKeyEvent::TypeToSearch(ch));
                    }
                    signal_passive_wake_lock_free();
                }
            }
        }
        action
    }
}

struct WinHotkeyHook {
    hook: LowLevelKeyboardHook,
    rx: Receiver<TimedHotkey>,
}

impl WinHotkeyHook {
    fn start(bindings: Vec<PlannedHookBinding>) -> Result<Self, PlatformError> {
        let (tx, rx) = mpsc::sync_channel::<TimedHotkey>(32);
        let handler = Box::new(RuntimeHookHandler {
            engine: HookDecisionEngine::new(bindings),
            tx,
        });
        let hook = LowLevelKeyboardHook::start("clipboardx-hotkey-hook", true, handler)?;
        Ok(Self { hook, rx })
    }

    fn is_installed(&self) -> bool {
        self.hook.is_installed()
    }

    fn try_recv(&self) -> Option<TimedHotkey> {
        self.rx.try_recv().ok()
    }
}

struct CaptureHookHandler {
    engine: CaptureDecisionEngine,
    tx: SyncSender<CapturedHotkeyEvent>,
}

impl LowLevelKeyHandler for CaptureHookHandler {
    fn on_key(&mut self, input: RawKeyInput) -> LowLevelHookAction {
        let dec = self.engine.process(input);
        if let Some(ev) = dec.event {
            let _ = self.tx.try_send(ev);
        }
        LowLevelHookAction {
            suppress: dec.suppress,
            send_win_mask: dec.send_win_mask,
            text_handoff: None,
        }
    }
}

struct WinHotkeyCapture {
    hook: LowLevelKeyboardHook,
    rx: Receiver<CapturedHotkeyEvent>,
}

impl WinHotkeyCapture {
    fn start() -> Result<Option<Self>, PlatformError> {
        let (tx, rx) = mpsc::sync_channel::<CapturedHotkeyEvent>(8);
        let handler = Box::new(CaptureHookHandler {
            engine: CaptureDecisionEngine::new(),
            tx,
        });
        let hook = LowLevelKeyboardHook::start("clipboardx-hotkey-capture", false, handler)?;
        Ok(Some(Self { hook, rx }))
    }
}

impl HotkeyCaptureSubscription for WinHotkeyCapture {
    fn try_recv(&self) -> Option<CapturedHotkeyEvent> {
        self.rx.try_recv().ok()
    }

    fn is_alive(&self) -> bool {
        self.hook.is_installed()
    }
}

const TOGGLE_SOURCE_BIT: u64 = 1u64 << 63;

struct WinHotkeySubscription {
    _pump: PowerAwareMessagePump,
    bindings: Vec<(u32, HotkeyEventKind)>,
    has_hook_bindings: bool,
    hook: Option<WinHotkeyHook>,
    owns_dispatch: AtomicBool,
    last_toggle_stamp: AtomicU64,
}

impl WinHotkeySubscription {
    fn try_claim_dispatch(&self) -> bool {
        if self.owns_dispatch.load(Ordering::Acquire) {
            return true;
        }
        if DISPATCH_SLOT.ensure_single_dispatcher() {
            self.owns_dispatch.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    fn accept_event(&self, kind: HotkeyEventKind, from_hook: bool) -> bool {
        if kind != HotkeyEventKind::TogglePanelPressed {
            return true;
        }
        let now_ms = current_tick_ms() & !TOGGLE_SOURCE_BIT;
        let prev = self.last_toggle_stamp.load(Ordering::Acquire);
        let prev_from_hook = (prev & TOGGLE_SOURCE_BIT) != 0;
        let prev_tick = prev & !TOGGLE_SOURCE_BIT;
        if super::should_dedup_dual_channel_toggle(prev_from_hook, prev_tick, from_hook, now_ms) {
            return false;
        }
        let next = now_ms | if from_hook { TOGGLE_SOURCE_BIT } else { 0 };
        self.last_toggle_stamp.store(next, Ordering::Release);
        true
    }
}

impl HotkeySubscription for WinHotkeySubscription {
    fn poll_event(&self) -> Option<TimedHotkey> {
        if let Some(hook) = self.hook.as_ref() {
            while let Some(event) = hook.try_recv() {
                if self.accept_event(event.kind, true) {
                    return Some(event);
                }
            }
        }
        if self.try_claim_dispatch() {
            while let Ok(ev) = GlobalHotKeyEvent::receiver().try_recv() {
                if ev.state != HotKeyState::Pressed {
                    continue;
                }
                if let Some(kind) = resolve_hotkey_event(&self.bindings, ev.id)
                    && self.accept_event(kind, false)
                {
                    return Some(TimedHotkey::observed(kind));
                }
            }
        }
        None
    }

    fn is_system_hook_active(&self) -> bool {
        self.has_hook_bindings && self.hook.as_ref().is_some_and(WinHotkeyHook::is_installed)
    }

    fn set_wakeup_callback(&self, callback: Arc<dyn Fn() + Send + Sync + 'static>) -> bool {
        set_hotkey_wake_callback(Some(callback));
        true
    }
}

impl Drop for WinHotkeySubscription {
    fn drop(&mut self) {
        self.hook = None;
        set_hotkey_wake_callback(None);
        if self.owns_dispatch.swap(false, Ordering::AcqRel) {
            DISPATCH_SLOT.release_dispatcher();
        }
    }
}

struct HotkeyPumpMeta {
    bindings: Vec<(u32, HotkeyEventKind)>,
    hook_bindings: Vec<PlannedHookBinding>,
}

/// Returns the bindings the `WH_KEYBOARD_LL` hook is started with: every `RegisterHotKey`
/// fallback binding plus, unless one already exists, the primary summon chord. The summon
/// chord stays registered through `RegisterHotKey` as well, for conflict detection and the
/// UIPI elevated-foreground fallback, while the hook pre-arms `PassiveOverlaySession` at 0ms
/// and injects `VK_WIN_MASK` (`0xE8`) to suppress `Alt` menu-bar focus steal in browsers.
pub(super) fn resolve_effective_hook_bindings(
    mut hook_bindings: Vec<PlannedHookBinding>,
    toggle_spec: &str,
) -> Vec<PlannedHookBinding> {
    if !toggle_spec.is_empty()
        && let Ok(parsed) = parse_global_hotkey_spec(toggle_spec)
        && !is_reserved_system_key(parsed.modifiers, parsed.vk)
        && !hook_bindings
            .iter()
            .any(|b| b.event == HotkeyEventKind::TogglePanelPressed)
    {
        hook_bindings.push(PlannedHookBinding {
            event: HotkeyEventKind::TogglePanelPressed,
            modifiers: parsed.modifiers,
            vk: parsed.vk,
        });
    }
    hook_bindings
}

pub(super) fn register_global_hotkeys(
    slots: &GlobalHotkeySlots,
    required_slot: Option<HotkeyEventKind>,
    on_issue: HotkeyRegistrationIssueCallback,
) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
    let slots_owned = slots.clone();
    let toggle_spec = slots.toggle.trim().to_owned();

    let (pump, meta) = PowerAwareMessagePump::start("clipboardx-hotkey-pump", move || {
        let manager = GlobalHotKeyManager::new()
            .map_err(|err| PlatformError::hotkey(format!("init hotkey manager failed: {err}")))?;
        let plan = plan_and_register_global_hotkeys(
            &slots_owned,
            required_slot,
            true,
            &on_issue,
            |hk| manager.register(hk).map_err(|err| err.to_string()),
            |regs| {
                let _ = manager.unregister_all(regs);
            },
        )?;
        let state: Box<dyn PowerResumePumpState> = Box::new(HotkeyPumpThreadState {
            manager,
            registered: plan.registered,
        });
        let meta = HotkeyPumpMeta {
            bindings: plan.bindings,
            hook_bindings: plan.hook_bindings,
        };
        Ok((state, meta))
    })?;

    // The hook is always started with the effective list (fallback bindings plus the primary
    // summon chord), so "system hook active" must be derived from that same list. Deriving it
    // from the fallback list alone reported an inactive hook whenever every `RegisterHotKey`
    // registration succeeded, even though the low-level hook was running.
    let effective_hook_bindings = resolve_effective_hook_bindings(meta.hook_bindings, &toggle_spec);
    let has_hook_bindings = !effective_hook_bindings.is_empty();

    let sub = WinHotkeySubscription {
        _pump: pump,
        bindings: meta.bindings,
        has_hook_bindings,
        hook: Some(WinHotkeyHook::start(effective_hook_bindings)?),
        owns_dispatch: AtomicBool::new(false),
        last_toggle_stamp: AtomicU64::new(0),
    };
    sub.owns_dispatch
        .store(DISPATCH_SLOT.ensure_single_dispatcher(), Ordering::Release);
    Ok(Box::new(sub))
}

pub(super) fn start_hotkey_capture()
-> Result<Option<Box<dyn HotkeyCaptureSubscription>>, PlatformError> {
    let maybe_capture = WinHotkeyCapture::start()?;
    Ok(maybe_capture.map(|cap| Box::new(cap) as Box<dyn HotkeyCaptureSubscription>))
}

#[cfg(test)]
mod tests {
    use cbx_platform_shared::parse_hotkey;

    use super::*;

    #[test]
    fn power_resume_rebinds_every_registered_hotkey_slot_in_order() -> Result<(), PlatformError> {
        let hk1 = parse_hotkey("Alt+V")?;
        let hk2 = parse_hotkey("Ctrl+\\")?;
        let log = std::cell::RefCell::new(Vec::<(&'static str, u32)>::new());
        let count = rebind_hotkeys_after_power_resume(
            &[hk1, hk2],
            |hk| log.borrow_mut().push(("unregister", hk.id())),
            |hk| {
                log.borrow_mut().push(("register", hk.id()));
                if hk.id() == hk2.id() {
                    Err("occupied".to_owned())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(count, 1);
        assert_eq!(
            log.into_inner(),
            vec![
                ("unregister", hk1.id()),
                ("register", hk1.id()),
                ("unregister", hk2.id()),
                ("register", hk2.id()),
            ]
        );
        Ok(())
    }

    #[test]
    fn counterexample_primary_toggle_chord_alone_keeps_the_system_hook_reported_active() {
        // Every RegisterHotKey registration succeeded, so there is no fallback binding. The
        // low-level hook still runs for the primary summon chord, and the "hook active" flag
        // (derived from this effective list) must therefore be true.
        let effective = resolve_effective_hook_bindings(Vec::new(), "Ctrl+Shift+V");
        assert!(
            effective
                .iter()
                .any(|b| b.event == HotkeyEventKind::TogglePanelPressed),
            "primary summon chord must always be served by the low-level hook"
        );
        assert!(!effective.is_empty());

        // An existing toggle binding is never duplicated.
        let merged = resolve_effective_hook_bindings(effective, "Ctrl+Shift+V");
        assert_eq!(merged.len(), 1);

        // Empty or unparseable specs and reserved system shortcuts add no hook binding.
        assert!(resolve_effective_hook_bindings(Vec::new(), "").is_empty());
        assert!(resolve_effective_hook_bindings(Vec::new(), "not-a-hotkey").is_empty());
        assert!(resolve_effective_hook_bindings(Vec::new(), "Win+L").is_empty());
    }
}
