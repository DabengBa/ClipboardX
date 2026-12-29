//! Pure-safe platform contract for zero-`enigo` synthetic paste/key injection, physical key/pointer
//! state queries, global hotkey registration, and `Toggle`/`HoldToPeek`/`SmartHybrid` trigger FSM.

pub mod handoff;
pub mod keymap;
pub mod passive_session;
pub mod paste_chord;
pub mod quirks;
mod trigger_fsm;

use cbx_domain::HotkeyCaptureSubscription;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use cbx_domain::{
    AppConfig, CapabilitySet, ForegroundWindowToken, HotkeyEventKind, MouseTriggerButton, OsKind,
    PassivePanelKeyEvent, PlatformError, QuickPasteHotkeyPrefix, ScreenPoint, SimulatedKey,
};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};

use crate::window_identity::NativeWindowHandle;
pub use handoff::{
    DrainProgress, HANDOFF_QUEUE_CAP, HandoffPhase, HeldKey, HeldVerdict, ImeTextState,
    KeystrokeHandoffGate, orphaned_modifier_keyups, panel_text_input_ready,
    requires_native_text_input,
};
pub use keymap::{
    CanonicalKey, HotkeyModifiers, MACOS_VK_ANSI_V, MACOS_VK_ESCAPE, MACOS_VK_RETURN,
    MACOS_VK_SPACE, MACOS_VK_TAB, ParsedHotkeySpec, PasteShortcut, XK_ALT_L, XK_ALT_R,
    XK_CONTROL_L, XK_CONTROL_R, XK_SHIFT_L, XK_SHIFT_R, XK_SUPER_L, XK_SUPER_R,
    macos_virtual_keycode, parse_hotkey_spec, preferred_paste_shortcut_for_app, split_hotkey_spec,
    windows_vk_for_key, x11_keymap_has_keycode, x11_keysym_for_key,
};
pub use passive_session::{
    HookStreamModifierTracker, PASSIVE_SUMMON_VISIBILITY_GRACE_MS, PassiveHookSessionEval,
    PassiveOverlayEpoch, PassiveOverlaySession, PassiveSessionPhase,
    RECENT_SUMMON_MODIFIER_INHERIT_MS, decode_hotkey_modifiers, encode_hotkey_modifiers,
};
pub use paste_chord::{
    ChordKey, ChordKeyStep, HeldModifierKeys, has_conflicting_paste_modifiers,
    plan_modifier_aware_paste_steps,
};
pub use quirks::{
    BUILTIN_CTRL_SHIFT_V_TERMINALS, QuirkAction, QuirkEngine, QuirkOsFilter, QuirkPlan, QuirkRule,
    is_safe_posix_override_mode, normalize_quirk_app_id, resolve_user_app_paste_format,
    user_pattern_matches_app,
};
pub use trigger_fsm::{HotkeyTriggerStateMachine, TriggerOutcome, TriggerSessionId};

const VK_DELETE: u32 = 0x2E;
const VK_H: u32 = 0x48;
const VK_L: u32 = 0x4C;
const VK_M: u32 = 0x4D;
const VK_Q: u32 = 0x51;
const VK_SPACE: u32 = 0x20;
const VK_TAB: u32 = 0x09;
const VK_W: u32 = 0x57;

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

/// Physical pointer button reported by [`InputBackend::watch_pointer_buttons`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

impl PointerButton {
    /// Pointer button that drives a mouse-hold summon trigger.
    pub const fn for_trigger(trigger: MouseTriggerButton) -> Option<Self> {
        match trigger {
            MouseTriggerButton::Disabled => None,
            MouseTriggerButton::MiddleClickHold => Some(Self::Middle),
            MouseTriggerButton::SideBackHold => Some(Self::Back),
            MouseTriggerButton::SideForwardHold => Some(Self::Forward),
        }
    }
}

/// A desktop-wide pointer button press or release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerButtonEvent {
    /// When the button changed state (not when it was delivered).
    pub occurred_at: Instant,
    pub button: PointerButton,
    pub pressed: bool,
    /// Physical screen position of the pointer.
    pub position: ScreenPoint,
    /// The pointer is over one of this process's windows.
    pub over_own_window: bool,
}

/// Receives [`PointerButtonEvent`]s on a platform thread; must return without blocking.
pub type PointerButtonSink = Arc<dyn Fn(PointerButtonEvent) + Send + Sync + 'static>;

/// Receives desktop-wide physical pointer coordinates during short-lived gestures (mouse hold,
/// active hover corridor) on a platform thread; must return without blocking.
pub type PointerMotionSink = Arc<dyn Fn(ScreenPoint) + Send + Sync + 'static>;

/// Physical release snapshot for a watched global hotkey chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyReleaseEvent {
    pub occurred_at: Instant,
    /// Whether the chord's primary (non-modifier) key is still physically held down.
    pub main_key_held: bool,
    /// Whether all required modifier keys of the chord are still physically held down.
    pub modifier_held: bool,
}

/// Receives [`HotkeyReleaseEvent`]s from an on-demand OS key-up observer; must not block.
pub type HotkeyReleaseSink = Arc<dyn Fn(HotkeyReleaseEvent) + Send + Sync + 'static>;

/// Timestamp the transition before queueing it for the UI thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimedHotkey {
    pub kind: HotkeyEventKind,
    pub occurred_at: Instant,
}

impl TimedHotkey {
    pub fn observed(kind: HotkeyEventKind) -> Self {
        Self {
            kind,
            occurred_at: Instant::now(),
        }
    }
}

/// Active global hotkey subscription handle (unregisters OS shortcuts when dropped).
pub trait HotkeySubscription {
    /// Non-blocking poll for global hotkey events.
    fn poll_event(&self) -> Option<TimedHotkey>;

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

/// Canonical global hotkey specification bundle shared across all platform backends.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GlobalHotkeySlots {
    pub toggle: String,
    pub compact: Option<String>,
    pub pause: Option<String>,
    pub queue_paste: Option<String>,
    pub quick_paste_prefix: QuickPasteHotkeyPrefix,
}

impl GlobalHotkeySlots {
    /// Builds the full global hotkey slot table from persistent application configuration.
    pub fn from_config(cfg: &AppConfig) -> Self {
        let opt = |raw: &str| {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        Self {
            toggle: cfg.portable.toggle_hotkey.trim().to_owned(),
            compact: opt(&cfg.portable.compact_hotkey),
            pause: opt(&cfg.portable.pause_hotkey),
            queue_paste: opt(&cfg.portable.queue_paste_hotkey),
            quick_paste_prefix: cfg.portable.quick_paste_hotkey_prefix,
        }
    }

    /// Returns the non-empty primary `(kind, spec)` entries excluding expanded `1..=9` slots.
    pub fn core_entries(&self) -> Vec<(HotkeyEventKind, &str)> {
        let mut out = Vec::with_capacity(4);
        if !self.toggle.trim().is_empty() {
            out.push((HotkeyEventKind::TogglePanelPressed, self.toggle.trim()));
        }
        if let Some(spec) = self
            .compact
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push((HotkeyEventKind::ToggleCompactPressed, spec));
        }
        if let Some(spec) = self
            .pause
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push((HotkeyEventKind::TogglePausePressed, spec));
        }
        if let Some(spec) = self
            .queue_paste
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push((HotkeyEventKind::AdvancePasteQueuePressed, spec));
        }
        out
    }

    /// Returns all active `(kind, spec)` entries in canonical registration order, including
    /// expanded `QuickPasteSlot(1..=9)` bindings when [`Self::quick_paste_prefix`] is enabled.
    pub fn configured_entries(&self) -> Vec<(HotkeyEventKind, String)> {
        let quick_slots = self.quick_paste_prefix.expand_slot_specs();
        let mut out = Vec::with_capacity(4 + quick_slots.len());
        for (kind, spec) in self.core_entries() {
            out.push((kind, spec.to_owned()));
        }
        for (slot, spec) in quick_slots {
            out.push((HotkeyEventKind::QuickPasteSlot(slot), spec));
        }
        out
    }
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

/// Runs a prepared ordinary paste while checking that its clipboard contents may be injected.
pub type OrdinaryPasteDispatch<'a> =
    dyn Fn(&mut dyn FnMut() -> Result<(), PlatformError>) -> Result<(), PlatformError> + 'a;

/// Platform backend contract for physical input queries, synthetic paste, and global hotkeys.
pub trait InputBackend: Send + Sync {
    fn is_hotkey_modifier_held(&self, hotkey_spec: &str) -> bool;
    fn is_hotkey_main_key_held(&self, hotkey_spec: &str) -> bool;
    fn are_any_modifiers_held(&self) -> bool;

    /// Returns `true` when `send_native_paste_with_shortcut` handles held physical modifiers
    /// atomically (e.g. via [`plan_modifier_aware_paste_steps`]) so ordinary paste can proceed
    /// without cancelling when the user keeps a shortcut modifier pressed.
    fn supports_modifier_aware_paste(&self) -> bool {
        false
    }

    /// Returns `true` when any currently held physical modifier conflicts with `shortcut`.
    fn has_conflicting_modifiers_held(&self, _shortcut: PasteShortcut) -> bool {
        self.are_any_modifiers_held()
    }
    fn is_left_mouse_button_down(&self) -> bool;
    fn is_any_mouse_button_down(&self) -> bool;
    fn is_mouse_trigger_button_down(&self, _button: MouseTriggerButton) -> bool {
        false
    }
    fn is_accessibility_trusted(&self) -> bool;

    /// Observes whether the backend can inject credentials into a verifiable target. Must not
    /// request authorization, create a portal session, or use a previous observation.
    fn probe_sensitive_input(&self, _target: Option<ForegroundWindowToken>) -> CapabilitySet {
        CapabilitySet::unprobed()
    }

    fn send_native_paste(&self) -> Option<Result<(), PlatformError>> {
        self.send_native_paste_with_shortcut(PasteShortcut::PrimaryV, None)
    }

    fn send_native_paste_with_shortcut(
        &self,
        shortcut: PasteShortcut,
        target: Option<cbx_domain::ForegroundWindowToken>,
    ) -> Option<Result<(), PlatformError>>;

    /// Dispatches ordinary paste close to the OS send, after preparation or permission waits.
    fn send_native_ordinary_paste(
        &self,
        shortcut: PasteShortcut,
        target: Option<cbx_domain::ForegroundWindowToken>,
        dispatch: &OrdinaryPasteDispatch<'_>,
    ) -> Result<(), PlatformError> {
        dispatch(&mut || {
            self.send_native_paste_with_shortcut(shortcut, target)
                .ok_or_else(|| PlatformError::unsupported("native OS paste backend unavailable"))?
        })
    }

    fn send_native_key_tap(&self, key: SimulatedKey) -> Option<Result<(), PlatformError>>;

    /// Starts (`Some`) or stops (`None`) reporting desktop-wide pointer button presses and
    /// releases to `sink`, replacing any previous sink. Platforms install their global pointer
    /// observer only while a sink is set. Returns `false` when the platform cannot observe the
    /// pointer outside its own windows (Wayland).
    fn watch_pointer_buttons(&self, _sink: Option<PointerButtonSink>) -> bool {
        false
    }

    /// Starts (`Some`) or stops (`None`) reporting desktop-wide pointer motion coordinates to
    /// `sink`. Installed only during active gestures or visible hover surfaces and disarmed in
    /// standby so idle sessions receive zero motion traffic.
    fn watch_pointer_motion(&self, _sink: Option<PointerMotionSink>) -> bool {
        false
    }

    /// Starts (`Some((hotkey_spec, sink))`) or stops (`None`) on-demand observation of key-up
    /// transitions for `hotkey_spec` while a hold session or physical main-key hold is active.
    /// Returns `true` when the platform pushes release events without requiring periodic polling.
    fn watch_hotkey_release(&self, _watch: Option<(&str, HotkeyReleaseSink)>) -> bool {
        false
    }

    /// The focused panel received `ch` while focus sat on an element without text input, and the
    /// search box is taking focus now. Returns `true` when the platform takes over delivery: it
    /// holds `ch` and every key typed after it, then re-injects them in order once the search
    /// box has an attached input method, so the system IME composes them. `false` means the
    /// caller inserts `ch` literally.
    fn hand_off_typed_char(&self, _ch: char) -> bool {
        false
    }

    fn register_global_hotkeys(
        &self,
        slots: &GlobalHotkeySlots,
        required_slot: Option<HotkeyEventKind>,
        on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError>;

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

    /// Registers the UI wakeup callback invoked with zero latency whenever a passive-overlay
    /// keystroke or global hotkey event is queued from a background input thread.
    fn set_passive_overlay_wakeup(&self, _wakeup: Option<PassiveOverlayWakeupCallback>) {}

    /// Arms low-level passive-overlay keyboard capture for a newly initiated panel summon or
    /// capsule expansion, returning a monotonic session epoch that survives summon-key release
    /// while asynchronous native window creation/showing completes and optionally refreshing
    /// `WH_KEYBOARD_LL` chain priority against third-party keyboard remapping utilities.
    fn arm_passive_overlay_summon(&self) -> PassiveOverlayEpoch {
        0
    }

    /// Commits that the native panel window `main_handle` for `epoch` is now visible on screen,
    /// binding lock-free visibility verification directly to `main_handle`.
    fn commit_passive_overlay_visible(
        &self,
        _epoch: PassiveOverlayEpoch,
        _main_handle: Option<NativeWindowHandle>,
    ) {
    }

    /// Immediately disarms passive-overlay keyboard capture and drains any unread queued keys.
    fn disarm_passive_overlay_capture(&self) {}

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

/// OS-aware system shortcut reservation check. Rejects universal OS-reserved chords plus macOS
/// single-Command application/system chords (`Cmd+Q/Tab/H/W/M/Space`).
pub const fn is_reserved_system_key_for_os(os: OsKind, mods: HotkeyModifiers, vk: u32) -> bool {
    if is_reserved_system_key(mods, vk) {
        return true;
    }
    if matches!(os, OsKind::MacOs)
        && mods.meta
        && !mods.ctrl
        && !mods.alt
        && !mods.shift
        && matches!(vk, VK_Q | VK_TAB | VK_H | VK_W | VK_M | VK_SPACE)
    {
        return true;
    }
    false
}

pub fn is_reserved_system_hotkey(spec: &str) -> bool {
    parse_global_hotkey_spec(spec)
        .map(|parsed| is_reserved_system_key(parsed.modifiers, parsed.vk))
        .unwrap_or(false)
}

pub fn is_reserved_system_hotkey_for_os(os: OsKind, spec: &str) -> bool {
    parse_global_hotkey_spec(spec)
        .map(|parsed| is_reserved_system_key_for_os(os, parsed.modifiers, parsed.vk))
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
        return Err(PlatformError::hotkey(format!(
            "global shortcut '{spec}' requires at least one modifier key"
        )));
    }
    if is_reserved_system_key(parsed.modifiers, parsed.vk) {
        return Err(PlatformError::hotkey(format!(
            "reserved system security shortcut '{spec}' cannot be overridden"
        )));
    }
    Ok(())
}

pub fn parse_global_hotkey_spec(spec: &str) -> Result<ParsedGlobalHotkey, PlatformError> {
    let parsed = parse_hotkey_spec(spec)
        .ok_or_else(|| PlatformError::hotkey(format!("unsupported hotkey '{spec}'")))?;
    let code = canonical_key_to_global_code(parsed.key)
        .ok_or_else(|| PlatformError::hotkey(format!("unsupported key in '{spec}'")))?;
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
pub struct PlannedHookBinding {
    pub event: HotkeyEventKind,
    pub modifiers: HotkeyModifiers,
    pub vk: u32,
}

/// Table-driven registration result mapping OS hotkey IDs and hook bindings to domain events.
pub struct SlotRegistrationPlan {
    pub bindings: Vec<(u32, HotkeyEventKind)>,
    pub registered: Vec<HotKey>,
    pub hook_bindings: Vec<PlannedHookBinding>,
}

/// Resolves an OS hotkey registration `id` to its bound [`HotkeyEventKind`].
pub fn resolve_hotkey_event(
    bindings: &[(u32, HotkeyEventKind)],
    id: u32,
) -> Option<HotkeyEventKind> {
    bindings
        .iter()
        .find_map(|&(bound_id, event)| (bound_id == id).then_some(event))
}

struct ParsedSlotEntry {
    event: HotkeyEventKind,
    spec: String,
    parsed: ParsedGlobalHotkey,
    hotkey: HotKey,
}

fn parse_and_validate_core_slots(
    slots: &GlobalHotkeySlots,
) -> Result<Vec<ParsedSlotEntry>, PlatformError> {
    if slots.toggle.trim().is_empty() {
        return Err(PlatformError::hotkey(
            "toggle shortcut cannot be empty".to_owned(),
        ));
    }
    let mut validated = Vec::with_capacity(4);
    for (event, spec) in slots.core_entries() {
        let parsed = parse_global_hotkey_spec(spec)?;
        validate_hotkey_policy(spec, &parsed)?;
        let hotkey = parsed.to_global_hotkey();
        if validated
            .iter()
            .any(|existing: &ParsedSlotEntry| existing.hotkey.id() == hotkey.id())
        {
            return Err(PlatformError::hotkey(
                "duplicate shortcut assigned to multiple actions".to_owned(),
            ));
        }
        validated.push(ParsedSlotEntry {
            event,
            spec: spec.to_owned(),
            parsed,
            hotkey,
        });
    }
    Ok(validated)
}

/// Validates syntax, OS-reserved policy, and cross-slot uniqueness across all configured hotkey
/// slots using the same canonical rules enforced by native OS hotkey registration backends.
pub fn validate_global_hotkey_slots(slots: &GlobalHotkeySlots) -> Result<(), PlatformError> {
    let _ = parse_and_validate_core_slots(slots)?;
    for (_slot, spec) in slots.quick_paste_prefix.expand_slot_specs() {
        let parsed = parse_global_hotkey_spec(&spec)?;
        validate_hotkey_policy(&spec, &parsed)?;
    }
    Ok(())
}

/// Shared pure-safe table-driven registration planner used across OS hotkey implementations.
pub fn plan_and_register_global_hotkeys<R, U>(
    slots: &GlobalHotkeySlots,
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
    let core_entries = parse_and_validate_core_slots(slots)?;
    let quick_specs = slots.quick_paste_prefix.expand_slot_specs();

    let mut entries = Vec::with_capacity(core_entries.len() + quick_specs.len());
    entries.extend(core_entries);

    for (slot, spec) in quick_specs {
        let event = HotkeyEventKind::QuickPasteSlot(slot);
        let parsed = parse_global_hotkey_spec(&spec)?;
        validate_hotkey_policy(&spec, &parsed)?;
        let hotkey = parsed.to_global_hotkey();
        if entries
            .iter()
            .any(|existing| existing.hotkey.id() == hotkey.id())
        {
            tracing::warn!(
                shortcut = %spec,
                slot,
                "quick-paste slot duplicates an existing primary hotkey; skipping slot"
            );
            on_issue(HotkeyRegistrationIssue {
                slot: Some(event),
                shortcut: spec,
                reason: "duplicate shortcut with primary action".to_owned(),
            });
            continue;
        }
        entries.push(ParsedSlotEntry {
            event,
            spec,
            parsed,
            hotkey,
        });
    }

    let mut bindings = Vec::with_capacity(entries.len());
    let mut registered = Vec::with_capacity(entries.len());
    let mut hook_bindings = Vec::new();

    for entry in entries {
        let required = required_slot == Some(entry.event);
        match register_fn(entry.hotkey) {
            Ok(()) => {
                registered.push(entry.hotkey);
                bindings.push((entry.hotkey.id(), entry.event));
            }
            Err(err) => {
                if allow_windows_hook_fallback
                    && entry.parsed.modifiers.meta
                    && !is_reserved_system_key(entry.parsed.modifiers, entry.parsed.vk)
                {
                    hook_bindings.push(PlannedHookBinding {
                        event: entry.event,
                        modifiers: entry.parsed.modifiers,
                        vk: entry.parsed.vk,
                    });
                    continue;
                }
                if required {
                    rollback_fn(&registered);
                    return Err(PlatformError::hotkey(format!(
                        "register {} failed: {err}",
                        entry.spec
                    )));
                }
                tracing::warn!(
                    shortcut = %entry.spec,
                    error = %err,
                    "secondary global hotkey already claimed by another app; skipping slot"
                );
                on_issue(HotkeyRegistrationIssue {
                    slot: Some(entry.event),
                    shortcut: entry.spec,
                    reason: err,
                });
            }
        }
    }

    Ok(SlotRegistrationPlan {
        bindings,
        registered,
        hook_bindings,
    })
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

    use cbx_domain::HotkeyTriggerMode;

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

        let plan = plan_and_register_global_hotkeys(
            &GlobalHotkeySlots {
                toggle: "Win+V".to_owned(),
                compact: Some("Ctrl+\\".to_owned()),
                pause: Some("Ctrl+Alt+P".to_owned()),
                queue_paste: None,
                quick_paste_prefix: QuickPasteHotkeyPrefix::Disabled,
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
        assert_eq!(plan.registered.len(), 1);
        assert_eq!(plan.bindings.len(), 1);
        assert_eq!(
            resolve_hotkey_event(&plan.bindings, parse_hotkey("Ctrl+\\")?.id()),
            Some(HotkeyEventKind::ToggleCompactPressed)
        );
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

        let blank_plan = plan_and_register_global_hotkeys(
            &GlobalHotkeySlots {
                toggle: "Alt+V".to_owned(),
                compact: Some("Ctrl+\\".to_owned()),
                pause: Some("Ctrl+Alt+P".to_owned()),
                queue_paste: Some("   ".to_owned()),
                quick_paste_prefix: QuickPasteHotkeyPrefix::Disabled,
            },
            Some(HotkeyEventKind::TogglePanelPressed),
            false,
            &cb,
            |_| Ok(()),
            |_| {},
        )?;
        assert_eq!(blank_plan.registered.len(), 3);
        assert_eq!(blank_plan.bindings.len(), 3);

        let dup_err = plan_and_register_global_hotkeys(
            &GlobalHotkeySlots {
                toggle: "Alt+V".to_owned(),
                compact: Some("Ctrl+\\".to_owned()),
                pause: Some("Ctrl+Alt+P".to_owned()),
                queue_paste: Some("ctrl+alt+p".to_owned()),
                quick_paste_prefix: QuickPasteHotkeyPrefix::Disabled,
            },
            Some(HotkeyEventKind::TogglePanelPressed),
            false,
            &cb,
            |_| Ok(()),
            |_| {},
        );
        assert!(dup_err.is_err());

        let queue_hk_id = parse_hotkey("Ctrl+Shift+G")?.id();
        let occupied_plan = plan_and_register_global_hotkeys(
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
                if hk.id() == queue_hk_id {
                    Err("occupied by another app".to_owned())
                } else {
                    Ok(())
                }
            },
            |_| {},
        )?;
        assert_eq!(
            resolve_hotkey_event(&occupied_plan.bindings, queue_hk_id),
            None
        );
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
        let required_fail = plan_and_register_global_hotkeys(
            &GlobalHotkeySlots {
                toggle: "Alt+V".to_owned(),
                compact: Some("Ctrl+\\".to_owned()),
                pause: Some("Ctrl+Alt+P".to_owned()),
                queue_paste: Some("Ctrl+Shift+G".to_owned()),
                quick_paste_prefix: QuickPasteHotkeyPrefix::Disabled,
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
        let hook_plan = plan_and_register_global_hotkeys(
            &GlobalHotkeySlots {
                toggle: "Alt+V".to_owned(),
                compact: Some("Ctrl+\\".to_owned()),
                pause: Some("Ctrl+Alt+P".to_owned()),
                queue_paste: Some("Win+Shift+G".to_owned()),
                quick_paste_prefix: QuickPasteHotkeyPrefix::Disabled,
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
        assert_eq!(resolve_hotkey_event(&hook_plan.bindings, win_g_id), None);
        assert_eq!(hook_plan.hook_bindings.len(), 1);
        assert_eq!(
            hook_plan.hook_bindings[0].event,
            HotkeyEventKind::AdvancePasteQueuePressed
        );
        Ok(())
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

    #[test]
    fn counterexample_macos_reserved_cmd_shortcuts_are_rejected_while_safe_cmd_combos_pass() {
        for reserved in [
            "Cmd+Q",
            "Cmd+Tab",
            "Cmd+H",
            "Cmd+W",
            "Cmd+M",
            "Cmd+Space",
            "Win+L",
            "Ctrl+Alt+Delete",
        ] {
            assert!(
                is_reserved_system_hotkey_for_os(OsKind::MacOs, reserved),
                "{reserved} must be rejected on macOS"
            );
        }
        for allowed in ["Cmd+Shift+V", "Cmd+Alt+V", "Alt+V", "Ctrl+Shift+V"] {
            assert!(
                !is_reserved_system_hotkey_for_os(OsKind::MacOs, allowed),
                "{allowed} must stay allowed on macOS"
            );
        }
        assert!(is_reserved_system_hotkey_for_os(OsKind::Windows, "Win+L"));
        assert!(is_reserved_system_hotkey_for_os(
            OsKind::Linux,
            "Ctrl+Alt+Delete"
        ));
    }
}
