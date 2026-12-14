//! Pure-safe platform contract for zero-`enigo` synthetic paste/key injection, physical key/pointer
//! state queries, global hotkey registration, and `Toggle`/`HoldToPeek`/`SmartHybrid` trigger FSM.

pub mod keymap;
pub mod quirks;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use cbx_model::{
    HotkeyEventKind, HotkeyTriggerMode, MouseTriggerButton, PassivePanelKeyEvent, PlatformError,
    SimulatedKey,
};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
pub use keymap::*;
pub use quirks::*;

const VK_DELETE: u32 = 0x2E;
const VK_L: u32 = 0x4C;

/// Events emitted by a short-lived Settings hotkey capture session (e.g. Windows `WH_KEYBOARD_LL`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapturedHotkeyEvent {
    Cancelled,
    MissingModifier,
    ReservedBlocked(String),
    Unsupported(String),
    Captured(String),
}

/// Asynchronous global hotkey registration issue surfaced to UI diagnostics (e.g. Wayland Portal
/// cancellation, partial shortcut binding, or secondary slot occupation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyRegistrationIssue {
    pub slot: Option<HotkeyEventKind>,
    pub shortcut: String,
    pub reason: String,
}

pub type HotkeyRegistrationIssueCallback =
    Arc<dyn Fn(HotkeyRegistrationIssue) + Send + Sync + 'static>;

/// Callback invoked when a passive-overlay keystroke is queued from an OS low-level hook thread.
pub type PassiveOverlayWakeupCallback = Arc<dyn Fn() + Send + Sync + 'static>;

/// Active global hotkey subscription handle (unregisters OS shortcuts when dropped).
pub trait HotkeySubscription {
    /// Non-blocking poll for global hotkey events.
    fn poll_event(&self) -> Option<HotkeyEventKind>;

    /// Returns `true` when an OS low-level hook fallback is active (e.g. Windows `Win+V`).
    fn is_system_hook_active(&self) -> bool {
        false
    }

    /// Installs an optional wake callback invoked whenever a hotkey event is queued, returning
    /// `true` when the backend pushes wakeups instead of requiring periodic polling.
    fn set_wakeup_callback(&self, _callback: Arc<dyn Fn() + Send + Sync + 'static>) -> bool {
        false
    }
}

/// Short-lived Settings hotkey recording subscription handle.
pub trait HotkeyCaptureSubscription {
    fn try_recv(&self) -> Option<CapturedHotkeyEvent>;
}

/// Ensures at most one active consumer drains global static hotkey receivers at a time.
pub struct GlobalHotkeyDispatchSlot {
    claimed: AtomicBool,
}

impl Default for GlobalHotkeyDispatchSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobalHotkeyDispatchSlot {
    pub const fn new() -> Self {
        Self {
            claimed: AtomicBool::new(false),
        }
    }

    pub fn ensure_single_dispatcher(&self) -> bool {
        !self.claimed.swap(true, Ordering::AcqRel)
    }

    pub fn release_dispatcher(&self) {
        self.claimed.store(false, Ordering::Release);
    }
}

/// Generation-tracked RAII guard over a [`GlobalHotkeyDispatchSlot`] ensuring that replacing an
/// active hotkey subscription never fails with a spurious `already active` error and dropping the
/// superseded subscription never releases the newer instance's dispatch slot.
pub struct HotkeyDispatchGenerationGuard<'a> {
    slot: &'a GlobalHotkeyDispatchSlot,
    active_gen: &'a AtomicU64,
    generation: u64,
}

impl<'a> HotkeyDispatchGenerationGuard<'a> {
    pub fn claim(
        slot: &'a GlobalHotkeyDispatchSlot,
        active_gen: &'a AtomicU64,
        next_gen: &AtomicU64,
    ) -> Self {
        let generation = next_gen.fetch_add(1, Ordering::AcqRel);
        active_gen.store(generation, Ordering::Release);
        let _ = slot.ensure_single_dispatcher();
        Self {
            slot,
            active_gen,
            generation,
        }
    }

    pub fn is_current(&self) -> bool {
        self.active_gen.load(Ordering::Acquire) == self.generation
    }
}

impl Drop for HotkeyDispatchGenerationGuard<'_> {
    fn drop(&mut self) {
        if self
            .active_gen
            .compare_exchange(self.generation, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.slot.release_dispatcher();
        }
    }
}

/// Platform backend contract for physical input queries, synthetic paste, and global hotkeys.
pub trait InputBackend: Send + Sync {
    fn is_hotkey_modifier_held(&self, hotkey_spec: &str) -> bool;
    fn is_hotkey_main_key_held(&self, hotkey_spec: &str) -> bool;
    fn are_any_modifiers_held(&self) -> bool;
    fn is_left_mouse_button_down(&self) -> bool;
    fn is_any_mouse_button_down(&self) -> bool;
    fn is_mouse_trigger_button_down(&self, _button: MouseTriggerButton) -> bool {
        false
    }
    fn is_accessibility_trusted(&self) -> bool;

    fn send_native_paste(&self) -> Option<Result<(), PlatformError>> {
        self.send_native_paste_with_shortcut(PasteShortcut::PrimaryV)
    }

    fn send_native_paste_with_shortcut(
        &self,
        shortcut: PasteShortcut,
    ) -> Option<Result<(), PlatformError>>;

    fn send_native_key_tap(&self, key: SimulatedKey) -> Option<Result<(), PlatformError>>;

    fn register_hotkeys(
        &self,
        toggle_spec: &str,
        compact_spec: &str,
        pause_spec: &str,
        required_slot: Option<HotkeyEventKind>,
        on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError>;

    fn register_hotkeys_with_queue(
        &self,
        toggle_spec: &str,
        compact_spec: &str,
        pause_spec: &str,
        _queue_spec: Option<&str>,
        required_slot: Option<HotkeyEventKind>,
        on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        self.register_hotkeys(
            toggle_spec,
            compact_spec,
            pause_spec,
            required_slot,
            on_issue,
        )
    }

    fn start_hotkey_capture(
        &self,
    ) -> Result<Option<Box<dyn HotkeyCaptureSubscription>>, PlatformError> {
        Ok(None)
    }

    /// Checks Accessibility trust and, when untrusted on platforms supporting an OS authorization
    /// dialog (such as macOS `AXIsProcessTrustedWithOptions`), requests the native system prompt
    /// subject to a per-process cooldown so missing permissions never fail silently.
    fn request_accessibility_permission_prompt(&self) -> bool {
        self.is_accessibility_trusted()
    }

    /// Registers the UI wakeup callback invoked whenever a passive-overlay keystroke arrives.
    fn set_passive_overlay_wakeup(&self, _wakeup: Option<PassiveOverlayWakeupCallback>) {}

    /// Enables or disables low-level keyboard routing for [`cbx_shell_fsm::PanelFocusMode::PassiveOverlay`].
    fn set_passive_overlay_key_capture(&self, _enabled: bool) {}

    /// Non-blocking poll draining the next routed keystroke while in passive-overlay mode.
    fn poll_passive_overlay_key(&self) -> Option<PassivePanelKeyEvent> {
        None
    }
}

/// Canonical parsed representation of a hotkey string compatible with `global-hotkey` and hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedGlobalHotkey {
    pub modifiers: HotkeyModifiers,
    pub code: Code,
    pub vk: u32,
}

impl ParsedGlobalHotkey {
    pub fn to_global_hotkey(self) -> HotKey {
        HotKey::new(to_global_modifiers(self.modifiers), self.code)
    }
}

fn to_global_modifiers(mods: HotkeyModifiers) -> Option<Modifiers> {
    let mut out = Modifiers::empty();
    if mods.ctrl {
        out |= Modifiers::CONTROL;
    }
    if mods.alt {
        out |= Modifiers::ALT;
    }
    if mods.shift {
        out |= Modifiers::SHIFT;
    }
    if mods.meta {
        out |= Modifiers::META;
    }
    if out.is_empty() { None } else { Some(out) }
}

pub const fn is_reserved_system_key(mods: HotkeyModifiers, vk: u32) -> bool {
    (mods.meta && vk == VK_L) || (mods.ctrl && mods.alt && vk == VK_DELETE)
}

pub fn is_reserved_system_hotkey(spec: &str) -> bool {
    parse_global_hotkey_spec(spec)
        .map(|parsed| is_reserved_system_key(parsed.modifiers, parsed.vk))
        .unwrap_or(false)
}

const fn is_function_key_vk(vk: u32) -> bool {
    matches!(vk, 0x70..=0x7B)
}

pub fn validate_hotkey_policy(
    spec: &str,
    parsed: &ParsedGlobalHotkey,
) -> Result<(), PlatformError> {
    let has_modifier = parsed.modifiers.ctrl
        || parsed.modifiers.alt
        || parsed.modifiers.shift
        || parsed.modifiers.meta;
    if !has_modifier && !is_function_key_vk(parsed.vk) {
        return Err(PlatformError::Hotkey(format!(
            "global shortcut '{spec}' requires at least one modifier key"
        )));
    }
    if is_reserved_system_key(parsed.modifiers, parsed.vk) {
        return Err(PlatformError::Hotkey(format!(
            "reserved system security shortcut '{spec}' cannot be overridden"
        )));
    }
    Ok(())
}

pub fn parse_global_hotkey_spec(spec: &str) -> Result<ParsedGlobalHotkey, PlatformError> {
    let parsed = parse_hotkey_spec(spec)
        .ok_or_else(|| PlatformError::Hotkey(format!("unsupported hotkey '{spec}'")))?;
    let code = canonical_key_to_global_code(parsed.key)
        .ok_or_else(|| PlatformError::Hotkey(format!("unsupported key in '{spec}'")))?;
    Ok(ParsedGlobalHotkey {
        modifiers: parsed.modifiers,
        code,
        vk: windows_vk_for_key(parsed.key),
    })
}

pub fn parse_hotkey(spec: &str) -> Result<HotKey, PlatformError> {
    parse_global_hotkey_spec(spec).map(ParsedGlobalHotkey::to_global_hotkey)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeySlotSpecs<'a> {
    pub toggle: &'a str,
    pub compact: &'a str,
    pub pause: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeySlotSpecsWithQueue<'a> {
    pub toggle: &'a str,
    pub compact: &'a str,
    pub pause: &'a str,
    pub queue: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannedHookBinding {
    pub event: HotkeyEventKind,
    pub modifiers: HotkeyModifiers,
    pub vk: u32,
}

pub struct SlotRegistrationPlan {
    pub toggle_id: u32,
    pub compact_id: u32,
    pub pause_id: u32,
    pub queue_id: Option<u32>,
    pub registered: Vec<HotKey>,
    pub hook_bindings: Vec<PlannedHookBinding>,
}

/// Shared pure-safe three-slot registration planner delegating to [`plan_and_register_hotkey_slots_with_queue`].
pub fn plan_and_register_hotkey_slots<R, U>(
    specs: HotkeySlotSpecs<'_>,
    required_slot: Option<HotkeyEventKind>,
    allow_windows_hook_fallback: bool,
    on_issue: &HotkeyRegistrationIssueCallback,
    register_fn: R,
    rollback_fn: U,
) -> Result<SlotRegistrationPlan, PlatformError>
where
    R: FnMut(HotKey) -> Result<(), String>,
    U: FnMut(&[HotKey]),
{
    plan_and_register_hotkey_slots_with_queue(
        HotkeySlotSpecsWithQueue {
            toggle: specs.toggle,
            compact: specs.compact,
            pause: specs.pause,
            queue: None,
        },
        required_slot,
        allow_windows_hook_fallback,
        on_issue,
        register_fn,
        rollback_fn,
    )
}

struct ValidatedHotkeySlots<'a> {
    toggle: (&'a str, ParsedGlobalHotkey, HotKey),
    compact: (&'a str, ParsedGlobalHotkey, HotKey),
    pause: (&'a str, ParsedGlobalHotkey, HotKey),
    queue: Option<(&'a str, ParsedGlobalHotkey, HotKey)>,
}

fn parse_and_validate_hotkey_slots(
    specs: HotkeySlotSpecsWithQueue<'_>,
) -> Result<ValidatedHotkeySlots<'_>, PlatformError> {
    let toggle_parsed = parse_global_hotkey_spec(specs.toggle)?;
    let compact_parsed = parse_global_hotkey_spec(specs.compact)?;
    let pause_parsed = parse_global_hotkey_spec(specs.pause)?;

    validate_hotkey_policy(specs.toggle, &toggle_parsed)?;
    validate_hotkey_policy(specs.compact, &compact_parsed)?;
    validate_hotkey_policy(specs.pause, &pause_parsed)?;

    let toggle_hk = toggle_parsed.to_global_hotkey();
    let compact_hk = compact_parsed.to_global_hotkey();
    let pause_hk = pause_parsed.to_global_hotkey();

    let queue_slot = match specs.queue.map(str::trim).filter(|s| !s.is_empty()) {
        Some(queue_spec) => {
            let queue_parsed = parse_global_hotkey_spec(queue_spec)?;
            validate_hotkey_policy(queue_spec, &queue_parsed)?;
            let queue_hk = queue_parsed.to_global_hotkey();
            Some((queue_spec, queue_parsed, queue_hk))
        }
        None => None,
    };

    let queue_id = queue_slot.map(|(_, _, hk)| hk.id());
    let has_duplicate = toggle_hk.id() == compact_hk.id()
        || toggle_hk.id() == pause_hk.id()
        || compact_hk.id() == pause_hk.id()
        || queue_id.is_some_and(|qid| {
            qid == toggle_hk.id() || qid == compact_hk.id() || qid == pause_hk.id()
        });
    if has_duplicate {
        return Err(PlatformError::Hotkey(
            "duplicate shortcut assigned to multiple actions".to_owned(),
        ));
    }

    Ok(ValidatedHotkeySlots {
        toggle: (specs.toggle, toggle_parsed, toggle_hk),
        compact: (specs.compact, compact_parsed, compact_hk),
        pause: (specs.pause, pause_parsed, pause_hk),
        queue: queue_slot,
    })
}

/// Validates syntax, OS-reserved policy, and cross-slot uniqueness across all configured hotkey
/// slots using the same canonical rules enforced by native OS hotkey registration backends.
pub fn validate_hotkey_slot_specs_with_queue(
    specs: HotkeySlotSpecsWithQueue<'_>,
) -> Result<(), PlatformError> {
    parse_and_validate_hotkey_slots(specs).map(|_| ())
}

/// Shared pure-safe four-slot registration planner used across OS hotkey implementations.
pub fn plan_and_register_hotkey_slots_with_queue<R, U>(
    specs: HotkeySlotSpecsWithQueue<'_>,
    required_slot: Option<HotkeyEventKind>,
    allow_windows_hook_fallback: bool,
    on_issue: &HotkeyRegistrationIssueCallback,
    mut register_fn: R,
    mut rollback_fn: U,
) -> Result<SlotRegistrationPlan, PlatformError>
where
    R: FnMut(HotKey) -> Result<(), String>,
    U: FnMut(&[HotKey]),
{
    let validated = parse_and_validate_hotkey_slots(specs)?;
    let (toggle_spec, toggle_parsed, toggle_hk) = validated.toggle;
    let (compact_spec, compact_parsed, compact_hk) = validated.compact;
    let (pause_spec, pause_parsed, pause_hk) = validated.pause;
    let queue_id = validated.queue.map(|(_, _, hk)| hk.id());

    let mut slots = Vec::with_capacity(4);
    slots.push((
        toggle_spec,
        toggle_parsed,
        toggle_hk,
        HotkeyEventKind::TogglePanelPressed,
    ));
    slots.push((
        compact_spec,
        compact_parsed,
        compact_hk,
        HotkeyEventKind::ToggleCompactPressed,
    ));
    slots.push((
        pause_spec,
        pause_parsed,
        pause_hk,
        HotkeyEventKind::TogglePausePressed,
    ));
    if let Some((queue_spec, queue_parsed, queue_hk)) = validated.queue {
        slots.push((
            queue_spec,
            queue_parsed,
            queue_hk,
            HotkeyEventKind::AdvancePasteQueuePressed,
        ));
    }

    let mut registered = Vec::with_capacity(slots.len());
    let mut hook_bindings = Vec::new();

    for (spec, parsed, hk, event) in slots {
        let required = required_slot == Some(event);
        match register_fn(hk) {
            Ok(()) => registered.push(hk),
            Err(err) => {
                if allow_windows_hook_fallback
                    && parsed.modifiers.meta
                    && !is_reserved_system_key(parsed.modifiers, parsed.vk)
                {
                    hook_bindings.push(PlannedHookBinding {
                        event,
                        modifiers: parsed.modifiers,
                        vk: parsed.vk,
                    });
                    continue;
                }
                if required {
                    rollback_fn(&registered);
                    return Err(PlatformError::Hotkey(format!(
                        "register {spec} failed: {err}"
                    )));
                }
                tracing::warn!(
                    shortcut = spec,
                    error = %err,
                    "secondary global hotkey already claimed by another app; skipping slot"
                );
                on_issue(HotkeyRegistrationIssue {
                    slot: Some(event),
                    shortcut: spec.to_owned(),
                    reason: err,
                });
            }
        }
    }

    Ok(SlotRegistrationPlan {
        toggle_id: toggle_hk.id(),
        compact_id: compact_hk.id(),
        pause_id: pause_hk.id(),
        queue_id,
        registered,
        hook_bindings,
    })
}

/// Pure state machine driving `Toggle`, `HoldToPeek`, and `SmartHybrid` window visibility.
#[derive(Debug, Clone)]
pub struct HotkeyTriggerStateMachine {
    visible: bool,
    pressed_at: Option<Instant>,
    hold_session_active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerOutcome {
    None,
    Show,
    Hide,
}

impl Default for HotkeyTriggerStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl HotkeyTriggerStateMachine {
    pub const fn new() -> Self {
        Self {
            visible: false,
            pressed_at: None,
            hold_session_active: false,
        }
    }

    pub const fn is_visible(&self) -> bool {
        self.visible
    }

    pub const fn needs_modifier_polling(&self) -> bool {
        self.visible && self.hold_session_active
    }

    pub fn on_hotkey_pressed(&mut self, mode: HotkeyTriggerMode, now: Instant) -> TriggerOutcome {
        if self.visible {
            if self.hold_session_active {
                return TriggerOutcome::None;
            }
            self.visible = false;
            self.pressed_at = None;
            self.hold_session_active = false;
            return TriggerOutcome::Hide;
        }

        self.visible = true;
        self.pressed_at = Some(now);
        self.hold_session_active = matches!(
            mode,
            HotkeyTriggerMode::HoldToPeek | HotkeyTriggerMode::SmartHybrid
        );
        TriggerOutcome::Show
    }

    pub fn on_modifier_tick(
        &mut self,
        mode: HotkeyTriggerMode,
        modifier_still_held: bool,
        hold_threshold_ms: u64,
        now: Instant,
    ) -> TriggerOutcome {
        if !self.visible || !self.hold_session_active || modifier_still_held {
            return TriggerOutcome::None;
        }

        match mode {
            HotkeyTriggerMode::Toggle => {
                self.hold_session_active = false;
                TriggerOutcome::None
            }
            HotkeyTriggerMode::HoldToPeek => {
                self.visible = false;
                self.hold_session_active = false;
                self.pressed_at = None;
                TriggerOutcome::Hide
            }
            HotkeyTriggerMode::SmartHybrid => {
                let held_ms = self
                    .pressed_at
                    .map(|t| now.saturating_duration_since(t).as_millis() as u64)
                    .unwrap_or(0);
                self.hold_session_active = false;
                if held_ms >= hold_threshold_ms {
                    self.visible = false;
                    self.pressed_at = None;
                    TriggerOutcome::Hide
                } else {
                    TriggerOutcome::None
                }
            }
        }
    }

    pub fn mark_hidden(&mut self) {
        self.visible = false;
        self.pressed_at = None;
        self.hold_session_active = false;
    }

    pub fn mark_shown(&mut self) {
        self.visible = true;
    }

    /// Disarms any active `HoldToPeek` / `SmartHybrid` modifier-release auto-hide session once the
    /// user explicitly interacts with the summoned panel via keyboard or pointer.
    pub fn mark_interacted(&mut self) {
        self.hold_session_active = false;
    }
}

const fn canonical_key_to_global_code(key: CanonicalKey) -> Option<Code> {
    match key {
        CanonicalKey::KeyA => Some(Code::KeyA),
        CanonicalKey::KeyB => Some(Code::KeyB),
        CanonicalKey::KeyC => Some(Code::KeyC),
        CanonicalKey::KeyD => Some(Code::KeyD),
        CanonicalKey::KeyE => Some(Code::KeyE),
        CanonicalKey::KeyF => Some(Code::KeyF),
        CanonicalKey::KeyG => Some(Code::KeyG),
        CanonicalKey::KeyH => Some(Code::KeyH),
        CanonicalKey::KeyI => Some(Code::KeyI),
        CanonicalKey::KeyJ => Some(Code::KeyJ),
        CanonicalKey::KeyK => Some(Code::KeyK),
        CanonicalKey::KeyL => Some(Code::KeyL),
        CanonicalKey::KeyM => Some(Code::KeyM),
        CanonicalKey::KeyN => Some(Code::KeyN),
        CanonicalKey::KeyO => Some(Code::KeyO),
        CanonicalKey::KeyP => Some(Code::KeyP),
        CanonicalKey::KeyQ => Some(Code::KeyQ),
        CanonicalKey::KeyR => Some(Code::KeyR),
        CanonicalKey::KeyS => Some(Code::KeyS),
        CanonicalKey::KeyT => Some(Code::KeyT),
        CanonicalKey::KeyU => Some(Code::KeyU),
        CanonicalKey::KeyV => Some(Code::KeyV),
        CanonicalKey::KeyW => Some(Code::KeyW),
        CanonicalKey::KeyX => Some(Code::KeyX),
        CanonicalKey::KeyY => Some(Code::KeyY),
        CanonicalKey::KeyZ => Some(Code::KeyZ),
        CanonicalKey::Digit0 => Some(Code::Digit0),
        CanonicalKey::Digit1 => Some(Code::Digit1),
        CanonicalKey::Digit2 => Some(Code::Digit2),
        CanonicalKey::Digit3 => Some(Code::Digit3),
        CanonicalKey::Digit4 => Some(Code::Digit4),
        CanonicalKey::Digit5 => Some(Code::Digit5),
        CanonicalKey::Digit6 => Some(Code::Digit6),
        CanonicalKey::Digit7 => Some(Code::Digit7),
        CanonicalKey::Digit8 => Some(Code::Digit8),
        CanonicalKey::Digit9 => Some(Code::Digit9),
        CanonicalKey::F1 => Some(Code::F1),
        CanonicalKey::F2 => Some(Code::F2),
        CanonicalKey::F3 => Some(Code::F3),
        CanonicalKey::F4 => Some(Code::F4),
        CanonicalKey::F5 => Some(Code::F5),
        CanonicalKey::F6 => Some(Code::F6),
        CanonicalKey::F7 => Some(Code::F7),
        CanonicalKey::F8 => Some(Code::F8),
        CanonicalKey::F9 => Some(Code::F9),
        CanonicalKey::F10 => Some(Code::F10),
        CanonicalKey::F11 => Some(Code::F11),
        CanonicalKey::F12 => Some(Code::F12),
        CanonicalKey::Space => Some(Code::Space),
        CanonicalKey::Tab => Some(Code::Tab),
        CanonicalKey::Enter => Some(Code::Enter),
        CanonicalKey::Backspace => Some(Code::Backspace),
        CanonicalKey::Escape => None,
        CanonicalKey::Insert => Some(Code::Insert),
        CanonicalKey::Delete => Some(Code::Delete),
        CanonicalKey::Home => Some(Code::Home),
        CanonicalKey::End => Some(Code::End),
        CanonicalKey::PageUp => Some(Code::PageUp),
        CanonicalKey::PageDown => Some(Code::PageDown),
        CanonicalKey::ArrowUp => Some(Code::ArrowUp),
        CanonicalKey::ArrowDown => Some(Code::ArrowDown),
        CanonicalKey::ArrowLeft => Some(Code::ArrowLeft),
        CanonicalKey::ArrowRight => Some(Code::ArrowRight),
        CanonicalKey::Backslash => Some(Code::Backslash),
        CanonicalKey::Backquote => Some(Code::Backquote),
        CanonicalKey::Minus => Some(Code::Minus),
        CanonicalKey::Equal => Some(Code::Equal),
        CanonicalKey::BracketLeft => Some(Code::BracketLeft),
        CanonicalKey::BracketRight => Some(Code::BracketRight),
        CanonicalKey::Semicolon => Some(Code::Semicolon),
        CanonicalKey::Quote => Some(Code::Quote),
        CanonicalKey::Comma => Some(Code::Comma),
        CanonicalKey::Period => Some(Code::Period),
        CanonicalKey::Slash => Some(Code::Slash),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;

    #[test]
    fn hotkey_policy_trigger_fsm_and_slot_planner_behave_accurately() -> Result<(), PlatformError> {
        assert!(is_reserved_system_hotkey("Win+L"));
        assert!(is_reserved_system_hotkey("Ctrl+Alt+Delete"));
        assert!(!is_reserved_system_hotkey("Win+V"));
        assert!(parse_hotkey("Alt+V").is_ok());

        let mut sm = HotkeyTriggerStateMachine::new();
        let t0 = Instant::now();
        assert_eq!(
            sm.on_hotkey_pressed(HotkeyTriggerMode::SmartHybrid, t0),
            TriggerOutcome::Show
        );
        assert_eq!(
            sm.on_modifier_tick(
                HotkeyTriggerMode::SmartHybrid,
                false,
                260,
                t0 + Duration::from_millis(320)
            ),
            TriggerOutcome::Hide
        );

        let issues: Arc<Mutex<Vec<HotkeyRegistrationIssue>>> = Arc::new(Mutex::new(Vec::new()));
        let issues_sink = Arc::clone(&issues);
        let cb: HotkeyRegistrationIssueCallback = Arc::new(move |issue| {
            if let Ok(mut guard) = issues_sink.lock() {
                guard.push(issue);
            }
        });

        let plan = plan_and_register_hotkey_slots(
            HotkeySlotSpecs {
                toggle: "Win+V",
                compact: "Ctrl+\\",
                pause: "Ctrl+Alt+P",
            },
            Some(HotkeyEventKind::TogglePanelPressed),
            true,
            &cb,
            |hk| {
                let win_v = parse_hotkey("Win+V").ok().map(|h| h.id());
                let pause = parse_hotkey("Ctrl+Alt+P").ok().map(|h| h.id());
                if Some(hk.id()) == win_v || Some(hk.id()) == pause {
                    Err("occupied".to_owned())
                } else {
                    Ok(())
                }
            },
            |_| {},
        )?;
        assert_eq!(plan.queue_id, None);
        assert_eq!(plan.registered.len(), 1);
        assert_eq!(plan.hook_bindings.len(), 1);
        assert_eq!(issues.lock().map(|g| g.len()).unwrap_or(0), 1);
        Ok(())
    }

    #[test]
    fn fourth_queue_hotkey_slot_validates_conflicts_degrades_gracefully_and_supports_win_hooks()
    -> Result<(), PlatformError> {
        let issues: Arc<Mutex<Vec<HotkeyRegistrationIssue>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&issues);
        let cb: HotkeyRegistrationIssueCallback = Arc::new(move |issue| {
            if let Ok(mut guard) = sink.lock() {
                guard.push(issue);
            }
        });

        let blank_plan = plan_and_register_hotkey_slots_with_queue(
            HotkeySlotSpecsWithQueue {
                toggle: "Alt+V",
                compact: "Ctrl+\\",
                pause: "Ctrl+Alt+P",
                queue: Some("   "),
            },
            Some(HotkeyEventKind::TogglePanelPressed),
            false,
            &cb,
            |_| Ok(()),
            |_| {},
        )?;
        assert_eq!(blank_plan.queue_id, None);
        assert_eq!(blank_plan.registered.len(), 3);

        let dup_err = plan_and_register_hotkey_slots_with_queue(
            HotkeySlotSpecsWithQueue {
                toggle: "Alt+V",
                compact: "Ctrl+\\",
                pause: "Ctrl+Alt+P",
                queue: Some("ctrl+alt+p"),
            },
            Some(HotkeyEventKind::TogglePanelPressed),
            false,
            &cb,
            |_| Ok(()),
            |_| {},
        );
        assert!(dup_err.is_err());

        let queue_hk_id = parse_hotkey("Ctrl+Shift+G")?.id();
        let occupied_plan = plan_and_register_hotkey_slots_with_queue(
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
                if hk.id() == queue_hk_id {
                    Err("occupied by another app".to_owned())
                } else {
                    Ok(())
                }
            },
            |_| {},
        )?;
        assert_eq!(occupied_plan.queue_id, Some(queue_hk_id));
        assert_eq!(occupied_plan.registered.len(), 3);
        let recorded = issues.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].slot,
            Some(HotkeyEventKind::AdvancePasteQueuePressed)
        );
        assert_eq!(recorded[0].shortcut, "Ctrl+Shift+G");

        let rolled_back = Arc::new(Mutex::new(0usize));
        let rb_sink = Arc::clone(&rolled_back);
        let required_fail = plan_and_register_hotkey_slots_with_queue(
            HotkeySlotSpecsWithQueue {
                toggle: "Alt+V",
                compact: "Ctrl+\\",
                pause: "Ctrl+Alt+P",
                queue: Some("Ctrl+Shift+G"),
            },
            Some(HotkeyEventKind::AdvancePasteQueuePressed),
            false,
            &cb,
            |hk| {
                if hk.id() == queue_hk_id {
                    Err("occupied".to_owned())
                } else {
                    Ok(())
                }
            },
            move |regs| {
                if let Ok(mut g) = rb_sink.lock() {
                    *g = regs.len();
                }
            },
        );
        assert!(required_fail.is_err());
        assert_eq!(rolled_back.lock().map(|g| *g).unwrap_or(0), 3);

        let win_g_id = parse_hotkey("Win+Shift+G")?.id();
        let hook_plan = plan_and_register_hotkey_slots_with_queue(
            HotkeySlotSpecsWithQueue {
                toggle: "Alt+V",
                compact: "Ctrl+\\",
                pause: "Ctrl+Alt+P",
                queue: Some("Win+Shift+G"),
            },
            Some(HotkeyEventKind::TogglePanelPressed),
            true,
            &cb,
            |hk| {
                if hk.id() == win_g_id {
                    Err("os reserved win chord".to_owned())
                } else {
                    Ok(())
                }
            },
            |_| {},
        )?;
        assert_eq!(hook_plan.queue_id, Some(win_g_id));
        assert_eq!(hook_plan.hook_bindings.len(), 1);
        assert_eq!(
            hook_plan.hook_bindings[0].event,
            HotkeyEventKind::AdvancePasteQueuePressed
        );
        Ok(())
    }

    #[test]
    fn counterexample_slow_380ms_win_v_chord_stays_open_and_user_interaction_disarms_hold_hide() {
        let default_threshold = cbx_model::AppConfig::DEFAULT_HOLD_THRESHOLD_MS;
        let t0 = Instant::now();

        // 1. A deliberate 380ms `Win+V` chord release must keep the summoned panel open instead of
        //    immediately collapsing back into standby.
        let mut slow_tap = HotkeyTriggerStateMachine::new();
        assert_eq!(
            slow_tap.on_hotkey_pressed(HotkeyTriggerMode::SmartHybrid, t0),
            TriggerOutcome::Show
        );
        assert_eq!(
            slow_tap.on_modifier_tick(
                HotkeyTriggerMode::SmartHybrid,
                false,
                default_threshold,
                t0 + Duration::from_millis(380),
            ),
            TriggerOutcome::None
        );
        assert!(slow_tap.is_visible());

        // 2. Once the user navigates or clicks inside the panel, releasing the modifier after
        //    700ms must never auto-hide the panel mid-interaction.
        let mut interacted = HotkeyTriggerStateMachine::new();
        assert_eq!(
            interacted.on_hotkey_pressed(HotkeyTriggerMode::SmartHybrid, t0),
            TriggerOutcome::Show
        );
        interacted.mark_interacted();
        assert!(!interacted.needs_modifier_polling());
        assert_eq!(
            interacted.on_modifier_tick(
                HotkeyTriggerMode::SmartHybrid,
                false,
                default_threshold,
                t0 + Duration::from_millis(700),
            ),
            TriggerOutcome::None
        );
        assert!(interacted.is_visible());

        // 3. Pure hold-to-peek (>= 500ms without interaction) still auto-hides cleanly on release.
        let mut peek = HotkeyTriggerStateMachine::new();
        assert_eq!(
            peek.on_hotkey_pressed(HotkeyTriggerMode::SmartHybrid, t0),
            TriggerOutcome::Show
        );
        assert_eq!(
            peek.on_modifier_tick(
                HotkeyTriggerMode::SmartHybrid,
                false,
                default_threshold,
                t0 + Duration::from_millis(620),
            ),
            TriggerOutcome::Hide
        );
        assert!(!peek.is_visible());
    }

    #[test]
    fn property_hotkey_trigger_fsm_smart_hybrid_monotonic_across_durations_and_interaction_states()
    {
        let t0 = Instant::now();
        for threshold_ms in [250_u64, 500, 800] {
            for interacted in [false, true] {
                for held_ms in (0_u64..=1100).step_by(50) {
                    let mut sm = HotkeyTriggerStateMachine::new();
                    assert_eq!(
                        sm.on_hotkey_pressed(HotkeyTriggerMode::SmartHybrid, t0),
                        TriggerOutcome::Show
                    );
                    if interacted {
                        sm.mark_interacted();
                    }
                    let outcome = sm.on_modifier_tick(
                        HotkeyTriggerMode::SmartHybrid,
                        false,
                        threshold_ms,
                        t0 + Duration::from_millis(held_ms),
                    );
                    let expected_hide = !interacted && held_ms >= threshold_ms;
                    assert_eq!(
                        outcome,
                        if expected_hide {
                            TriggerOutcome::Hide
                        } else {
                            TriggerOutcome::None
                        }
                    );
                    assert_eq!(sm.is_visible(), !expected_hide);
                }
            }
        }
    }

    #[test]
    fn property_hotkey_dispatch_generation_guard_tracks_latest_and_releases_only_when_empty() {
        let slot = GlobalHotkeyDispatchSlot::new();
        let active_gen = AtomicU64::new(0);
        let next_gen = AtomicU64::new(1);

        let mut live: Vec<HotkeyDispatchGenerationGuard<'_>> = Vec::new();
        let mut latest_alive = false;
        let mut seed: u64 = 0x6E12_45AB_2026_1213;

        for _ in 0..256 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let should_claim = live.is_empty() || ((seed & 1) == 0 && live.len() < 6);
            if should_claim {
                let guard = HotkeyDispatchGenerationGuard::claim(&slot, &active_gen, &next_gen);
                for older in &live {
                    assert!(!older.is_current());
                }
                assert!(guard.is_current());
                live.push(guard);
                latest_alive = true;
                assert!(!slot.ensure_single_dispatcher());
            } else {
                let idx = ((seed >> 8) as usize) % live.len();
                let was_latest = latest_alive && idx + 1 == live.len();
                let removed = live.remove(idx);
                drop(removed);
                if was_latest {
                    latest_alive = false;
                }
                if latest_alive {
                    assert!(
                        live.last()
                            .is_some_and(HotkeyDispatchGenerationGuard::is_current)
                    );
                    assert!(!slot.ensure_single_dispatcher());
                } else {
                    assert!(live.iter().all(|g| !g.is_current()));
                    assert!(slot.ensure_single_dispatcher());
                    slot.release_dispatcher();
                }
            }
        }

        while let Some(guard) = live.pop() {
            drop(guard);
        }
        assert!(slot.ensure_single_dispatcher());
        slot.release_dispatcher();
    }
}
