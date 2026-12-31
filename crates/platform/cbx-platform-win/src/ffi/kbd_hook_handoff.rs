//! Text-input hand-off from the runtime `WH_KEYBOARD_LL` hook to the panel taking OS focus.
//!
//! The ordered gate ([`KeystrokeHandoffGate`]) lives on the hook thread. Other threads talk to
//! it only through messages posted to the hook control window: the panel's UI thread reports
//! readiness (focus plus a matching input-method context), the activation path reports a
//! refused activation, and session teardown resets it. Re-injection happens on the hook thread,
//! so the hook callbacks for re-injected keys run on the same thread that counts them.

use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use cbx_platform_shared::{
    DrainProgress, HandoffPhase, HeldKey, HeldVerdict, ImeTextState, KeystrokeHandoffGate,
    orphaned_modifier_keyups, panel_text_input_ready,
};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GUITHREADINFO, GetGUIThreadInfo, KillTimer, PostMessageW, SetTimer,
};

use super::{CLIPBOARDX_MASK_EXTRA_INFO, RUNTIME_HOOK_CONTROL_HWND};
use crate::ffi::ime_text::{current_layout_is_cjk, own_window_ime_state};
use crate::ffi::win32_hwnd::resolve_registered_main_hwnd;

// Reserve a distinct range per batch, including keys refused by the injector.
const SERIAL_MASK: usize = usize::MAX >> (usize::BITS / 2);
const REPLAY_PREFIX: usize = (0x4342_5852 & SERIAL_MASK) << (usize::BITS / 2);
static NEXT_SERIAL: AtomicUsize = AtomicUsize::new(1);

pub(super) const fn is_replay_tag(tag: usize) -> bool {
    tag & !SERIAL_MASK == REPLAY_PREFIX
}

pub(super) const fn replay_tag(serial: usize) -> usize {
    REPLAY_PREFIX | (serial & SERIAL_MASK)
}

fn reserve_receipts(count: usize) -> usize {
    let first = NEXT_SERIAL.fetch_add(count, Ordering::Relaxed);
    EXPECTED_RECEIPT.set(Some(first));
    first
}
pub(super) const WM_APP_HANDOFF_DRAIN: u32 = 0x80CC;
pub(super) const WM_APP_HANDOFF_ABORT: u32 = 0x80CD;
pub(super) const WM_APP_HANDOFF_RESET: u32 = 0x80CE;
pub(super) const WM_APP_HANDOFF_TYPED_KEY: u32 = 0x80CF;
pub(super) const HANDOFF_LIVENESS_TIMER_ID: usize = 0xCB02;
/// Return held keys to the passive session if the editor never acknowledges readiness.
const HANDOFF_LIVENESS_MS: u32 = 800;

const WANTED_ANY: u8 = 0;
const WANTED_FLAG: u8 = 0b100;
const WANTED_OPEN: u8 = 0b010;
const WANTED_NATIVE: u8 = 0b001;

/// Only the paint for the current generation may claim a pending hand-off.
static AWAITING_PANEL: AtomicUsize = AtomicUsize::new(0);
/// Input-method state the panel must reach, encoded by [`encode_wanted`].
static WANTED_STATE: AtomicU8 = AtomicU8::new(WANTED_ANY);
/// Every new gate or cancellation retires the preceding paint and replay sequence.
static HANDOFF_GEN: AtomicUsize = AtomicUsize::new(1);
// Multiple typed keys may queue before the first key starts a replay generation.
static PANEL_SESSION: AtomicUsize = AtomicUsize::new(1);

thread_local! {
    static HOOK_SESSION: Cell<usize> = const { Cell::new(1) };
    static TIMER_STARTED: Cell<Option<Instant>> = const { Cell::new(None) };
    static REPLAY: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    static EXPECTED_RECEIPT: Cell<Option<usize>> = const { Cell::new(None) };
    static GATE: RefCell<KeystrokeHandoffGate> = const { RefCell::new(KeystrokeHandoffGate::new()) };
}

/// Outcome of a hook-thread drain or timeout step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HandoffOutcome {
    None,
    Settled,
    Released(Vec<HeldKey>),
}

const fn encode_wanted(wanted: Option<ImeTextState>) -> u8 {
    match wanted {
        None => WANTED_ANY,
        Some(state) => {
            WANTED_FLAG
                | if state.open { WANTED_OPEN } else { 0 }
                | if state.native { WANTED_NATIVE } else { 0 }
        }
    }
}

const fn decode_wanted(raw: u8) -> Option<ImeTextState> {
    if raw & WANTED_FLAG == 0 {
        None
    } else {
        Some(ImeTextState {
            open: raw & WANTED_OPEN != 0,
            native: raw & WANTED_NATIVE != 0,
        })
    }
}

/// What the hook callback does with a key while a hand-off may be active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GateRoute {
    /// Normal routing.
    Pass,
    /// Held by the gate: swallow.
    Hold,
    /// Gate queue full: forward straight to the OS without re-entering passive overlay routing.
    OverflowPass,
}

fn control_hwnd() -> Option<HWND> {
    let raw = RUNTIME_HOOK_CONTROL_HWND.load(Ordering::Acquire);
    (raw != 0).then_some(HWND(raw as *mut core::ffi::c_void))
}

fn post_control(msg: u32, wparam: usize, target: usize) -> bool {
    let Some(hwnd) = control_hwnd() else {
        return false;
    };
    // SAFETY: `PostMessageW` is thread-safe and ignores a destroyed window.
    unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(target as isize)).is_ok() }
}

fn arm_liveness_timer() -> bool {
    let Some(hwnd) = control_hwnd() else {
        return false;
    };
    let started = Instant::now();
    // SAFETY: The hook thread owns this control window and timer.
    let timer = unsafe {
        SetTimer(
            Some(hwnd),
            HANDOFF_LIVENESS_TIMER_ID,
            HANDOFF_LIVENESS_MS,
            None,
        )
    };
    if timer == 0 {
        return false;
    }
    TIMER_STARTED.set(Some(started));
    true
}

fn disarm_liveness_timer() {
    EXPECTED_RECEIPT.set(None);
    TIMER_STARTED.set(None);
    if let Some(hwnd) = control_hwnd() {
        // SAFETY: Runs on the hook thread that owns the control window.
        unsafe {
            let _ = KillTimer(Some(hwnd), HANDOFF_LIVENESS_TIMER_ID);
        }
    }
}

/// Hook thread: reserve the entire key sequence before publishing readiness.
pub(super) fn begin(keys: &[HeldKey], wanted: Option<ImeTextState>) -> bool {
    let started = GATE.with(|gate| !gate.borrow().is_engaged());
    if started && !arm_liveness_timer() {
        return false;
    }
    if !GATE.with(|gate| gate.borrow_mut().try_hold_sequence(keys)) {
        if started {
            disarm_liveness_timer();
        }
        return false;
    }
    if !started {
        return true;
    }
    let generation = next_generation();
    REPLAY.set((generation, 0));
    WANTED_STATE.store(encode_wanted(wanted), Ordering::Release);
    AWAITING_PANEL.store(generation, Ordering::Release);
    true
}

/// A reset message is only a wakeup. Its delivery may trail input for a new panel.
pub(super) fn sync_session() -> usize {
    let live = PANEL_SESSION.load(Ordering::Acquire);
    if HOOK_SESSION.replace(live) != live {
        reset();
    }
    live
}

pub(super) fn abort_pending(expected: usize) -> Option<Vec<HeldKey>> {
    sync_session();
    if expected == 0 || REPLAY.get() != (expected, 0) {
        return None;
    }
    Some(abort())
}

/// Hook thread: routes a real key while the gate may be engaged.
pub(super) fn route_real_key(key: HeldKey) -> GateRoute {
    sync_session();
    GATE.with(|gate| match gate.borrow_mut().on_real_key(key) {
        HeldVerdict::Hold => GateRoute::Hold,
        HeldVerdict::Pass => GateRoute::Pass,
        HeldVerdict::OverflowPass => GateRoute::OverflowPass,
    })
}

/// Hook thread: counts a re-injected key. Returns `true` when every held key has reached the
/// panel.
pub(super) fn on_replayed_key(tag: usize) -> bool {
    // The pending reset owns cleanup outside this re-entrant callback.
    if HOOK_SESSION.get() != PANEL_SESSION.load(Ordering::Acquire) {
        return false;
    }
    let Some(expected) = EXPECTED_RECEIPT.get() else {
        return false;
    };
    if tag != replay_tag(expected) {
        return false;
    }
    let progress = GATE.with(|gate| gate.borrow_mut().on_replayed_key());
    EXPECTED_RECEIPT.set((progress == DrainProgress::InFlight).then_some(expected.wrapping_add(1)));
    match progress {
        DrainProgress::DrainAgain => {
            // Never inject from inside the hook callback: the next batch goes out from the
            // hook thread's message loop.
            let (generation, target) = REPLAY.get();
            let _ = post_control(WM_APP_HANDOFF_DRAIN, generation, target);
            false
        }
        DrainProgress::Settled => {
            disarm_liveness_timer();
            true
        }
        DrainProgress::InFlight | DrainProgress::Ignored => false,
    }
}

fn replay_input_with_extra(key: HeldKey, extra_info: usize) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if key.extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key.key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(key.vk as u16),
                wScan: key.scan as u16,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: extra_info,
            },
        },
    }
}

fn release_orphaned_modifiers(dropped: &[HeldKey]) {
    let orphans = orphaned_modifier_keyups(dropped);
    if orphans.is_empty() {
        return;
    }
    let inputs: Vec<INPUT> = orphans
        .into_iter()
        .map(|k| replay_input_with_extra(k, CLIPBOARDX_MASK_EXTRA_INFO))
        .collect();
    // SAFETY: `inputs` holds fully initialized `INPUT_KEYBOARD` key-up structs for modifiers
    // whose physical release was swallowed while the gate was engaged.
    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

fn admit_replay(
    (generation, bound): (usize, usize),
    (expected, target): (usize, usize),
    live: usize,
) -> bool {
    generation != 0
        && generation == expected
        && generation == live
        && target != 0
        && (bound == 0 || bound == target)
}

#[derive(Debug, PartialEq, Eq)]
enum ShortSend {
    Literal(Vec<HeldKey>),
    Progress(DrainProgress),
}

/// Only a completely refused first batch can fall back to literal search text.
/// An accepted prefix may have already started composition in the editor.
fn reconcile_short_send(
    gate: &mut KeystrokeHandoffGate,
    mut batch: Vec<HeldKey>,
    sent: usize,
    first: bool,
) -> ShortSend {
    if first
        && sent == 0
        && gate.phase()
            == (HandoffPhase::Draining {
                pending: batch.len(),
            })
    {
        batch.extend(gate.abort());
        return ShortSend::Literal(batch);
    }
    ShortSend::Progress(gate.on_batch_injected(batch.len(), sent))
}

/// Hook thread: re-injects the held keys in order. The hook callbacks for the injected keys run
/// re-entrantly on this thread and are counted by [`on_replayed_key`].
pub(super) fn drain(expected_gen: usize, target: usize) -> HandoffOutcome {
    let session = sync_session();
    let first = REPLAY.get().1 == 0;
    if !admit_replay(
        REPLAY.get(),
        (expected_gen, target),
        HANDOFF_GEN.load(Ordering::Acquire),
    ) || !GATE.with(|gate| gate.borrow().phase() == HandoffPhase::Holding)
    {
        // A duplicate drain must not disarm the watchdog for an in-flight batch.
        return HandoffOutcome::None;
    }
    if !has_keyboard_focus(HWND(target as *mut core::ffi::c_void)) {
        return release_held();
    }
    REPLAY.set((expected_gen, target));
    if !arm_liveness_timer() {
        return release_held();
    }
    let Some(batch) = GATE.with(|gate| gate.borrow_mut().take_batch()) else {
        disarm_liveness_timer();
        return HandoffOutcome::None;
    };
    let first_serial = reserve_receipts(batch.len());
    let inputs: Vec<INPUT> = batch
        .iter()
        .copied()
        .enumerate()
        .map(|(index, key)| {
            replay_input_with_extra(key, replay_tag(first_serial.wrapping_add(index)))
        })
        .collect();
    // SAFETY: `inputs` holds fully initialized `INPUT_KEYBOARD` structs.
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) } as usize;
    if sent < inputs.len() {
        tracing::warn!(
            sent,
            expected = inputs.len(),
            "SendInput accepted only part of the text hand-off batch"
        );
        // Release only unpaired modifier ups in the unsent suffix. Never retry text.
        if sent != 0 || !first {
            release_orphaned_modifiers(&batch[sent..]);
        }
        if sync_session() != session || REPLAY.get() != (expected_gen, target) {
            if first && sent == 0 {
                release_orphaned_modifiers(&batch);
            }
            return HandoffOutcome::None;
        }
        let progress =
            GATE.with(|gate| reconcile_short_send(&mut gate.borrow_mut(), batch, sent, first));
        match progress {
            ShortSend::Literal(held) => {
                disarm_liveness_timer();
                REPLAY.set((0, 0));
                release_orphaned_modifiers(&held);
                return if sync_session() == session {
                    HandoffOutcome::Released(held)
                } else {
                    HandoffOutcome::None
                };
            }
            ShortSend::Progress(DrainProgress::Settled) => {
                disarm_liveness_timer();
                return HandoffOutcome::Settled;
            }
            ShortSend::Progress(DrainProgress::DrainAgain) => {
                if sent == 0 {
                    reset();
                    return HandoffOutcome::Settled;
                }
                let (generation, target) = REPLAY.get();
                let _ = post_control(WM_APP_HANDOFF_DRAIN, generation, target);
            }
            ShortSend::Progress(DrainProgress::InFlight | DrainProgress::Ignored) => {}
        }
    }
    HandoffOutcome::None
}

/// Hook thread: gives the held keys back (the panel cannot take focus).
pub(super) fn abort() -> Vec<HeldKey> {
    disarm_liveness_timer();
    REPLAY.set((0, 0));
    AWAITING_PANEL.store(0, Ordering::Release);
    let dropped = GATE.with(|gate| gate.borrow_mut().abort());
    release_orphaned_modifiers(&dropped);
    dropped
}

/// Hook thread: drops all hand-off state.
pub(super) fn reset() {
    drop(abort());
}

fn next_generation() -> usize {
    loop {
        let generation = HANDOFF_GEN.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        if generation != 0 {
            return generation;
        }
    }
}

fn release_held() -> HandoffOutcome {
    let held = abort();
    if held.is_empty() {
        HandoffOutcome::Settled
    } else {
        HandoffOutcome::Released(held)
    }
}

fn timer_due(started: Option<Instant>, now: Instant) -> bool {
    started.is_some_and(|start| {
        now.saturating_duration_since(start)
            >= Duration::from_millis(u64::from(HANDOFF_LIVENESS_MS))
    })
}

pub(super) fn on_liveness_timeout() -> HandoffOutcome {
    sync_session();
    if !timer_due(TIMER_STARTED.get(), Instant::now()) {
        return HandoffOutcome::None;
    }
    disarm_liveness_timer();
    let phase = GATE.with(|gate| gate.borrow().phase());
    if phase == HandoffPhase::Open {
        return HandoffOutcome::None;
    }
    tracing::warn!("text hand-off reached its liveness bound");
    timeout_outcome(phase, abort())
}

// A partially injected batch cannot safely be replayed as literal text.
fn timeout_outcome(phase: HandoffPhase, held: Vec<HeldKey>) -> HandoffOutcome {
    if phase == HandoffPhase::Holding && !held.is_empty() {
        HandoffOutcome::Released(held)
    } else {
        HandoffOutcome::Settled
    }
}

pub(crate) fn waiting_for_panel() -> bool {
    AWAITING_PANEL.load(Ordering::Acquire) != 0
}

fn same_panel(target: usize, registered: usize, active: usize, focus: usize) -> bool {
    target != 0 && target == registered && target == active && target == focus
}

fn has_keyboard_focus(hwnd: HWND) -> bool {
    let Some(registered) = resolve_registered_main_hwnd() else {
        return false;
    };
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: Read-only foreground thread snapshot with a correctly sized output buffer.
    unsafe {
        GetGUIThreadInfo(0, &mut info).is_ok()
            && same_panel(
                hwnd.0 as usize,
                registered.0 as usize,
                info.hwndActive.0 as usize,
                info.hwndFocus.0 as usize,
            )
    }
}

fn claim_paint(pending: &AtomicUsize, generation: usize) -> bool {
    generation != 0
        && pending
            .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
}

/// Run after toolkit paint. Activation alone does not establish editor or IME readiness.
pub(crate) fn check_panel_text_ready(hwnd: HWND) {
    let generation = AWAITING_PANEL.load(Ordering::Acquire);
    if generation == 0 || !has_keyboard_focus(hwnd) {
        return;
    }
    let wanted = decode_wanted(WANTED_STATE.load(Ordering::Acquire));
    let ready = if wanted.is_none() && !current_layout_is_cjk() {
        true
    } else {
        panel_text_input_ready(wanted, own_window_ime_state(hwnd))
    };
    if ready
        && generation == HANDOFF_GEN.load(Ordering::Acquire)
        && claim_paint(&AWAITING_PANEL, generation)
    {
        let _ = post_control(WM_APP_HANDOFF_DRAIN, generation, hwnd.0 as usize);
    }
}

/// Any thread: the panel could not take the foreground; return the held keys as text.
pub(crate) fn request_abort() {
    let generation = AWAITING_PANEL.swap(0, Ordering::AcqRel);
    if generation != 0 {
        let _ = post_control(WM_APP_HANDOFF_ABORT, generation, 0);
    }
}

/// Any thread: the input session ended; drop any hand-off state.
pub(crate) fn request_reset() {
    AWAITING_PANEL.store(0, Ordering::Release);
    PANEL_SESSION.fetch_add(1, Ordering::AcqRel);
    let _ = post_control(WM_APP_HANDOFF_RESET, 0, 0);
}

/// Any thread: hand a key the focused panel already received over to the gate, packed as
/// `vk | shift << 16`; the hook thread starts holding with it.
pub(crate) fn request_typed_key_handoff(vk: u32, shift: bool) -> bool {
    let packed = (vk as usize & 0xFFFF) | (usize::from(shift) << 16);
    post_control(
        WM_APP_HANDOFF_TYPED_KEY,
        packed,
        PANEL_SESSION.load(Ordering::Acquire),
    )
}

/// The focused editor may have painted before the hook received the typed key.
pub(super) fn request_editor_paint() {
    use windows::Win32::Graphics::Gdi::{RDW_INVALIDATE, RedrawWindow};
    if waiting_for_panel()
        && let Some(hwnd) = resolve_registered_main_hwnd()
    {
        // SAFETY: Invalidate only the registered panel without synchronously entering its UI thread.
        unsafe {
            let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE);
        }
    }
}

/// Unpacks [`request_typed_key_handoff`] into the held press/release sequence.
pub(super) fn typed_key_sequence(packed: usize, shift_vk: u32, shift_scan: u32) -> Vec<HeldKey> {
    let vk = (packed & 0xFFFF) as u32;
    let shift = packed & (1 << 16) != 0;
    let press = |vk: u32, scan: u32, key_up: bool| HeldKey {
        vk,
        scan,
        extended: false,
        key_up,
    };
    let mut keys = Vec::with_capacity(4);
    if shift {
        keys.push(press(shift_vk, shift_scan, false));
    }
    keys.push(press(vk, 0, false));
    keys.push(press(vk, 0, true));
    if shift {
        keys.push(press(shift_vk, shift_scan, true));
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_duplicate_and_early_receipts_never_advance_the_next_batch() {
        let previous = HOOK_SESSION.replace(PANEL_SESSION.load(Ordering::Acquire));
        let old = reserve_receipts(4);
        let fresh = reserve_receipts(2);
        let keys = typed_key_sequence(0x41, 0xa0, 0x2a);
        GATE.with(|gate| {
            let mut gate = gate.borrow_mut();
            assert!(gate.try_hold_sequence(&keys));
            assert_eq!(gate.take_batch(), Some(keys.clone()));
        });
        let second = fresh.wrapping_add(1);
        for serial in [old, old.wrapping_add(3), second] {
            assert!(!on_replayed_key(replay_tag(serial)));
            assert_eq!(EXPECTED_RECEIPT.get(), Some(fresh));
        }
        assert!(!on_replayed_key(replay_tag(fresh)));
        assert!(!on_replayed_key(replay_tag(fresh)));
        assert_eq!(EXPECTED_RECEIPT.get(), Some(second));
        assert!(on_replayed_key(replay_tag(second)));
        assert!(!on_replayed_key(replay_tag(second)));
        assert_eq!(EXPECTED_RECEIPT.get(), None);
        assert!(GATE.with(|gate| !gate.borrow().is_engaged()));
        HOOK_SESSION.set(previous);
    }

    #[test]
    fn late_replay_receipt_cannot_finish_a_retired_session() {
        let previous = HOOK_SESSION.replace(PANEL_SESSION.load(Ordering::Acquire).wrapping_sub(1));
        GATE.with(|gate| {
            let mut gate = gate.borrow_mut();
            gate.begin(typed_key_sequence(0x41, 0xa0, 0x2a)[0]);
            assert!(gate.take_batch().is_some());
        });
        let first = reserve_receipts(1);
        let accepted = on_replayed_key(replay_tag(first));
        assert_eq!(EXPECTED_RECEIPT.take(), Some(first));
        HOOK_SESSION.set(previous);
        assert!(!accepted);
        GATE.with(|gate| {
            assert_eq!(gate.borrow().phase(), HandoffPhase::Draining { pending: 1 });
            gate.borrow_mut().reset();
        });
    }

    #[test]
    fn refused_first_batch_preserves_order_and_settles_only_once() {
        let mut gate = KeystrokeHandoffGate::new();
        let mut expected = typed_key_sequence(0x41 | (1 << 16), 0xa0, 0x2a);
        for &key in &expected {
            gate.begin(key);
        }
        let batch = gate.take_batch().unwrap();
        for key in typed_key_sequence(0x42, 0xa0, 0x2a) {
            assert_eq!(gate.on_real_key(key), HeldVerdict::Hold);
            expected.push(key);
        }
        assert_eq!(
            reconcile_short_send(&mut gate, batch.clone(), 0, true),
            ShortSend::Literal(expected)
        );
        assert!(!gate.is_engaged());
        assert!(gate.abort().is_empty());
        assert_eq!(
            reconcile_short_send(&mut gate, batch, 0, true),
            ShortSend::Progress(DrainProgress::Ignored)
        );
    }

    #[test]
    fn partial_shifted_batch_never_repeats_text_or_loses_modifier_cleanup() {
        let keys = typed_key_sequence(0x41 | (1 << 16), 0xa0, 0x2a);
        for sent in 0..keys.len() {
            for observed in 0..=sent {
                let mut gate = KeystrokeHandoffGate::new();
                for &key in &keys {
                    gate.begin(key);
                }
                let batch = gate.take_batch().unwrap();
                for _ in 0..observed {
                    assert_eq!(gate.on_replayed_key(), DrainProgress::InFlight);
                }
                let orphans = orphaned_modifier_keyups(&batch[sent..]);
                if sent > 0 {
                    assert_eq!(orphans, [keys[3]]);
                } else {
                    assert!(orphans.is_empty());
                }
                let expected = if sent == observed {
                    DrainProgress::Settled
                } else {
                    DrainProgress::InFlight
                };
                assert_eq!(
                    reconcile_short_send(&mut gate, batch, sent, sent != 0),
                    ShortSend::Progress(expected)
                );
                for _ in observed..sent {
                    gate.on_replayed_key();
                }
                assert!(!gate.is_engaged());
                assert!(gate.abort().is_empty());
            }
        }
    }

    #[test]
    fn delayed_timer_cannot_expire_a_rearmed_gate() {
        let now = Instant::now();
        let interval = Duration::from_millis(u64::from(HANDOFF_LIVENESS_MS));
        assert!(!timer_due(None, now));
        assert!(!timer_due(
            Some(now),
            now + interval - Duration::from_millis(1)
        ));
        assert!(timer_due(Some(now), now + interval));
    }

    #[test]
    fn stale_abort_and_duplicate_reset_leave_current_keys_held() {
        let session = sync_session();
        let key = typed_key_sequence(0x41, 0xa0, 0x2a)[0];
        GATE.with(|gate| gate.borrow_mut().begin(key));
        REPLAY.set((7, 0));
        assert_eq!(sync_session(), session);
        assert_eq!(abort_pending(6), None);
        assert_eq!(abort_pending(7), Some(vec![key]));
        assert_eq!(abort_pending(7), None);
    }

    #[test]
    fn timeout_returns_unconfirmed_text_once_and_never_repeats_an_inflight_batch() {
        let mut gate = KeystrokeHandoffGate::new();
        let keys = typed_key_sequence(0x41, 0xa0, 0x2a);
        gate.begin(keys[0]);
        gate.begin(keys[1]);
        assert_eq!(
            timeout_outcome(gate.phase(), gate.abort()),
            HandoffOutcome::Released(keys.clone())
        );
        assert!(gate.abort().is_empty());
        gate.begin(keys[0]);
        assert!(gate.take_batch().is_some());
        gate.begin(keys[1]);
        assert_eq!(
            timeout_outcome(gate.phase(), gate.abort()),
            HandoffOutcome::Settled
        );
    }

    #[test]
    fn followup_replay_is_bound_to_the_original_session_and_window() {
        assert!(admit_replay((7, 0), (7, 42), 7));
        assert!(admit_replay((7, 42), (7, 42), 7));
        assert!(!admit_replay((7, 42), (7, 43), 7));
        assert!(!admit_replay((7, 42), (7, 42), 8));
        assert!(!admit_replay((7, 42), (8, 42), 8));
        assert!(!admit_replay((0, 0), (0, 42), 0));
    }

    #[test]
    fn stale_paint_cannot_release_a_newer_handoff_or_replay_twice() {
        let pending = AtomicUsize::new(7);
        assert!(!claim_paint(&pending, 6));
        assert!(claim_paint(&pending, 7));
        assert!(!claim_paint(&pending, 7));
        assert!(!claim_paint(&pending, 0));
    }

    #[test]
    fn replay_requires_same_registered_active_and_keyboard_window() {
        assert!(same_panel(4, 4, 4, 4));
        assert!(!same_panel(4, 4, 5, 5));
        assert!(!same_panel(4, 4, 4, 5));
        assert!(!same_panel(4, 5, 4, 4));
        assert!(!same_panel(0, 0, 0, 0));
    }

    #[test]
    fn wanted_state_round_trips() {
        for wanted in [
            None,
            Some(ImeTextState {
                open: true,
                native: true,
            }),
            Some(ImeTextState {
                open: true,
                native: false,
            }),
            Some(ImeTextState {
                open: false,
                native: false,
            }),
        ] {
            assert_eq!(decode_wanted(encode_wanted(wanted)), wanted);
        }
    }

    #[test]
    fn typed_key_sequence_wraps_shift_only_when_needed() {
        let plain = typed_key_sequence(0x41, 0xA0, 0x2A);
        assert_eq!(plain.len(), 2);
        assert!(!plain[0].key_up && plain[1].key_up);
        let shifted = typed_key_sequence(0x41 | (1 << 16), 0xA0, 0x2A);
        assert_eq!(
            shifted.iter().map(|k| (k.vk, k.key_up)).collect::<Vec<_>>(),
            vec![(0xA0, false), (0x41, false), (0x41, true), (0xA0, true)]
        );
    }
}
