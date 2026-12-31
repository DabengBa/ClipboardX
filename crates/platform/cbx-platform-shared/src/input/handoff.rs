//! Ordered keystroke hand-off from a low-level keyboard hook to a panel that is about to own
//! native text input (OS focus plus an attached IME).
//!
//! The hook thread holds every key from the first one that needs the system input method until
//! the panel is ready, then re-injects the held keys in their original order. Keys typed while
//! the re-injected batch is still travelling through the input queue are held too, so the panel
//! receives one gap-free, in-order stream. The gate is pure; the platform layer owns the hook,
//! the injection and the readiness signal.

/// A key event held by the gate, exactly as the hook observed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldKey {
    pub vk: u32,
    pub scan: u32,
    pub extended: bool,
    pub key_up: bool,
}

/// Open/conversion state of a system input method context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImeTextState {
    /// The input method is switched on.
    pub open: bool,
    /// The input method composes native text (Chinese, kana, hangul) rather than Latin letters.
    pub native: bool,
}

impl ImeTextState {
    /// Whether letters typed in this state are composed by the input method.
    pub const fn composes_letters(self) -> bool {
        self.open && self.native
    }
}

/// Whether a text key typed into the external app's context needs the system input method,
/// given its keyboard layout language and, when readable, its input method state. An unreadable
/// state on a CJK layout is treated as composing so letters are never typed past an IME.
pub const fn requires_native_text_input(cjk_layout: bool, ime: Option<ImeTextState>) -> bool {
    if !cjk_layout {
        return false;
    }
    match ime {
        Some(state) => state.composes_letters(),
        None => true,
    }
}

/// Whether the panel's own input context is ready to compose the held keys. `wanted` is the
/// external app's state captured when the hand-off began; `None` means any attached context.
pub const fn panel_text_input_ready(
    wanted: Option<ImeTextState>,
    panel: Option<ImeTextState>,
) -> bool {
    match (wanted, panel) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(want), Some(have)) => {
            want.open == have.open && (!want.open || want.native == have.native)
        }
    }
}

/// Upper bound of held keys; beyond it further keys are passed through untouched.
pub const HANDOFF_QUEUE_CAP: usize = 256;

/// Observable gate phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffPhase {
    /// Not interfering: keys follow their normal path.
    Open,
    /// Holding keys until the panel is ready.
    Holding,
    /// `pending` re-injected keys have not passed the hook yet.
    Draining { pending: usize },
}

/// What the hook does with a real (not re-injected) key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldVerdict {
    /// The key belongs to the normal path.
    Pass,
    /// The gate holds the key; the hook must swallow it.
    Hold,
    /// The gate queue reached [`HANDOFF_QUEUE_CAP`]; pass the key straight through to the OS.
    OverflowPass,
}

/// Returns modifier `key_up` events from `dropped` that had no matching modifier `key_down`
/// earlier in the same slice (meaning the modifier was pressed before the gate engaged and
/// swallowing its release would leave it stuck in the OS).
pub fn orphaned_modifier_keyups(dropped: &[HeldKey]) -> Vec<HeldKey> {
    let mut pressed_in_gate = Vec::new();
    let mut orphans = Vec::new();
    for &key in dropped {
        if !is_win_modifier_vk(key.vk) {
            continue;
        }
        if !key.key_up {
            pressed_in_gate.push(key.vk);
        } else if let Some(pos) = pressed_in_gate.iter().position(|&vk| vk == key.vk) {
            pressed_in_gate.remove(pos);
        } else {
            orphans.push(key);
        }
    }
    orphans
}

const fn is_win_modifier_vk(vk: u32) -> bool {
    matches!(
        vk,
        0x10 | 0x11 | 0x12 | 0xA0 | 0xA1 | 0xA2 | 0xA3 | 0xA4 | 0xA5 | 0x5B | 0x5C
    )
}

/// Progress after one re-injected key passed the hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainProgress {
    /// More re-injected keys are still in flight.
    InFlight,
    /// The batch arrived but keys typed meanwhile are held: re-inject them next.
    DrainAgain,
    /// Every held key has been delivered; the gate is open again.
    Settled,
    /// The gate was not draining; the key is not ours to count.
    Ignored,
}

/// Pure ordered hand-off gate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeystrokeHandoffGate {
    phase: GateState,
    queue: Vec<HeldKey>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum GateState {
    #[default]
    Open,
    Holding,
    Draining(usize),
}

impl KeystrokeHandoffGate {
    pub const fn new() -> Self {
        Self {
            phase: GateState::Open,
            queue: Vec::new(),
        }
    }

    pub const fn phase(&self) -> HandoffPhase {
        match self.phase {
            GateState::Open => HandoffPhase::Open,
            GateState::Holding => HandoffPhase::Holding,
            GateState::Draining(pending) => HandoffPhase::Draining { pending },
        }
    }

    /// Whether the gate currently decides the fate of real keys.
    pub const fn is_engaged(&self) -> bool {
        !matches!(self.phase, GateState::Open)
    }

    /// Starts holding with `first`, the key that asked for native text input. A gate that is
    /// already engaged keeps its order and simply holds `first` behind the queued keys.
    pub fn begin(&mut self, first: HeldKey) {
        self.try_hold_sequence(&[first]);
    }

    /// Admit a complete synthetic chord or leave the current queue and phase untouched.
    pub fn try_hold_sequence(&mut self, keys: &[HeldKey]) -> bool {
        if keys.is_empty() || keys.len() > HANDOFF_QUEUE_CAP.saturating_sub(self.queue.len()) {
            return false;
        }
        if matches!(self.phase, GateState::Open) {
            self.phase = GateState::Holding;
        }
        self.queue.extend_from_slice(keys);
        true
    }

    /// Routes a real key observed by the hook.
    pub fn on_real_key(&mut self, key: HeldKey) -> HeldVerdict {
        if !self.is_engaged() {
            return HeldVerdict::Pass;
        }
        if self.queue.len() >= HANDOFF_QUEUE_CAP {
            return HeldVerdict::OverflowPass;
        }
        self.queue.push(key);
        HeldVerdict::Hold
    }

    /// Takes the batch to re-inject once the panel is ready. Returns `None` when not holding;
    /// an empty hold opens the gate.
    pub fn take_batch(&mut self) -> Option<Vec<HeldKey>> {
        if !matches!(self.phase, GateState::Holding) {
            return None;
        }
        if self.queue.is_empty() {
            self.phase = GateState::Open;
            return None;
        }
        let batch = std::mem::take(&mut self.queue);
        self.phase = GateState::Draining(batch.len());
        Some(batch)
    }

    /// Records that the injector delivered only `sent` out of `batch_len` keys in the last batch.
    /// Re-entrant hook callbacks for the `sent` prefix may already have decremented `pending`, so
    /// only the `batch_len - sent` unsent keys are subtracted from `pending`.
    pub fn on_batch_injected(&mut self, batch_len: usize, sent: usize) -> DrainProgress {
        let GateState::Draining(pending) = self.phase else {
            return DrainProgress::Ignored;
        };
        let unsent = batch_len.saturating_sub(sent);
        let left = pending.saturating_sub(unsent);
        if left > 0 {
            self.phase = GateState::Draining(left);
            return DrainProgress::InFlight;
        }
        if self.queue.is_empty() {
            self.phase = GateState::Open;
            DrainProgress::Settled
        } else {
            self.phase = GateState::Holding;
            DrainProgress::DrainAgain
        }
    }

    /// Counts one re-injected key passing the hook.
    pub fn on_replayed_key(&mut self) -> DrainProgress {
        let GateState::Draining(pending) = self.phase else {
            return DrainProgress::Ignored;
        };
        let left = pending.saturating_sub(1);
        if left > 0 {
            self.phase = GateState::Draining(left);
            return DrainProgress::InFlight;
        }
        if self.queue.is_empty() {
            self.phase = GateState::Open;
            DrainProgress::Settled
        } else {
            self.phase = GateState::Holding;
            DrainProgress::DrainAgain
        }
    }

    /// Gives the held keys back in order (the panel could not take focus) and opens the gate.
    /// Keys already re-injected are not returned: they are on their way.
    pub fn abort(&mut self) -> Vec<HeldKey> {
        self.phase = GateState::Open;
        std::mem::take(&mut self.queue)
    }

    /// Drops everything and opens the gate (the session ended).
    pub fn reset(&mut self) {
        self.phase = GateState::Open;
        self.queue.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shifted_sequences_are_atomic_even_while_a_prior_batch_is_draining() {
        let chord = [
            key(0xa0, false),
            key(65, false),
            key(65, true),
            key(0xa0, true),
        ];
        for draining in [false, true] {
            for free in 0..=chord.len() {
                let mut gate = KeystrokeHandoffGate::new();
                assert!(!gate.try_hold_sequence(&[]));
                assert!(!gate.try_hold_sequence(&vec![key(1, false); HANDOFF_QUEUE_CAP + 1]));
                assert!(!gate.is_engaged());
                if draining {
                    gate.begin(key(1, false));
                    assert!(gate.take_batch().is_some());
                }
                let mut expected = vec![key(2, false); HANDOFF_QUEUE_CAP - free];
                assert!(gate.try_hold_sequence(&expected));
                let phase = gate.phase();
                assert_eq!(gate.try_hold_sequence(&chord), free == chord.len());
                assert_eq!(gate.phase(), phase);
                if free == chord.len() {
                    expected.extend(chord);
                }
                if draining {
                    assert_eq!(gate.on_replayed_key(), DrainProgress::DrainAgain);
                }
                assert_eq!(gate.take_batch(), Some(expected));
            }
        }
    }

    const fn key(vk: u32, key_up: bool) -> HeldKey {
        HeldKey {
            vk,
            scan: vk,
            extended: false,
            key_up,
        }
    }

    #[test]
    fn holds_from_the_first_key_and_drains_in_order_until_settled() {
        let mut gate = KeystrokeHandoffGate::new();
        assert_eq!(gate.on_real_key(key(1, false)), HeldVerdict::Pass);
        gate.begin(key(0x4E, false));
        assert_eq!(gate.on_real_key(key(0x4E, true)), HeldVerdict::Hold);
        assert_eq!(gate.on_real_key(key(0x49, false)), HeldVerdict::Hold);
        let batch = gate.take_batch().unwrap_or_default();
        assert_eq!(
            batch,
            vec![key(0x4E, false), key(0x4E, true), key(0x49, false)]
        );
        assert_eq!(gate.phase(), HandoffPhase::Draining { pending: 3 });
        // A key typed while the batch is in flight is held behind it.
        assert_eq!(gate.on_real_key(key(0x49, true)), HeldVerdict::Hold);
        assert_eq!(gate.on_replayed_key(), DrainProgress::InFlight);
        assert_eq!(gate.on_replayed_key(), DrainProgress::InFlight);
        assert_eq!(gate.on_replayed_key(), DrainProgress::DrainAgain);
        assert_eq!(gate.take_batch(), Some(vec![key(0x49, true)]));
        assert_eq!(gate.on_replayed_key(), DrainProgress::Settled);
        assert_eq!(gate.phase(), HandoffPhase::Open);
        assert_eq!(gate.on_real_key(key(0x48, false)), HeldVerdict::Pass);
    }

    #[test]
    fn partial_injection_stops_waiting_for_keys_that_never_entered_the_queue() {
        let mut gate = KeystrokeHandoffGate::new();
        gate.begin(key(1, false));
        let _ = gate.on_real_key(key(2, false));
        let batch = gate.take_batch().unwrap_or_default();
        assert_eq!(
            gate.on_batch_injected(batch.len(), 1),
            DrainProgress::InFlight
        );
        assert_eq!(gate.on_replayed_key(), DrainProgress::Settled);

        // Counterexample: SendInput re-enters the hook for the `sent` prefix BEFORE returning.
        let mut reentrant = KeystrokeHandoffGate::new();
        reentrant.begin(key(1, false));
        let _ = reentrant.on_real_key(key(2, false));
        let _ = reentrant.on_real_key(key(3, false));
        let _ = reentrant.on_real_key(key(4, false));
        let batch = reentrant.take_batch().unwrap_or_default();
        assert_eq!(batch.len(), 4);
        assert_eq!(reentrant.on_replayed_key(), DrainProgress::InFlight);
        assert_eq!(reentrant.on_replayed_key(), DrainProgress::InFlight);
        assert_eq!(
            reentrant.on_batch_injected(4, 2),
            DrainProgress::Settled,
            "re-entrant partial send must settle once the 2 unsent keys are subtracted"
        );
        assert_eq!(reentrant.phase(), HandoffPhase::Open);

        let mut empty = KeystrokeHandoffGate::new();
        empty.begin(key(1, false));
        let _ = empty.take_batch();
        assert_eq!(empty.on_batch_injected(1, 0), DrainProgress::Settled);
        assert_eq!(empty.phase(), HandoffPhase::Open);
    }

    #[test]
    fn counterexample_orphaned_modifier_keyups_returns_only_unpaired_releases() {
        let dropped = [
            key(0xA0, true),
            key(0xA2, false),
            key(0x41, false),
            key(0xA2, true),
            key(0xA4, true),
        ];
        assert_eq!(
            orphaned_modifier_keyups(&dropped),
            vec![key(0xA0, true), key(0xA4, true)]
        );
    }

    #[test]
    fn property_partial_reentrant_injection_always_settles_with_exact_remaining_count() {
        for batch_len in 1usize..=8 {
            for sent in 0usize..=batch_len {
                for already_replayed in 0usize..=sent {
                    let mut gate = KeystrokeHandoffGate::new();
                    gate.begin(key(0, false));
                    for idx in 1..batch_len {
                        assert_eq!(gate.on_real_key(key(idx as u32, false)), HeldVerdict::Hold);
                    }
                    let taken = gate.take_batch().unwrap_or_default();
                    assert_eq!(taken.len(), batch_len);
                    for _ in 0..already_replayed {
                        let _ = gate.on_replayed_key();
                    }
                    let mut progress = gate.on_batch_injected(batch_len, sent);
                    for _ in already_replayed..sent {
                        assert_eq!(progress, DrainProgress::InFlight);
                        progress = gate.on_replayed_key();
                    }
                    if sent == batch_len && already_replayed == batch_len {
                        assert_eq!(gate.phase(), HandoffPhase::Open);
                    } else {
                        assert_eq!(progress, DrainProgress::Settled);
                        assert_eq!(gate.phase(), HandoffPhase::Open);
                    }
                }
            }
        }
    }

    #[test]
    fn abort_returns_held_keys_and_reset_drops_them() {
        let mut gate = KeystrokeHandoffGate::new();
        gate.begin(key(1, false));
        let _ = gate.on_real_key(key(1, true));
        assert_eq!(gate.abort(), vec![key(1, false), key(1, true)]);
        assert!(!gate.is_engaged());
        gate.begin(key(2, false));
        gate.reset();
        assert_eq!(gate.take_batch(), None);
        assert_eq!(gate.on_replayed_key(), DrainProgress::Ignored);
    }

    #[test]
    fn queue_cap_passes_overflow_through() {
        let mut gate = KeystrokeHandoffGate::new();
        gate.begin(key(0, false));
        for vk in 1..HANDOFF_QUEUE_CAP as u32 {
            assert_eq!(gate.on_real_key(key(vk, false)), HeldVerdict::Hold);
        }
        assert_eq!(gate.on_real_key(key(999, false)), HeldVerdict::OverflowPass);
    }

    #[test]
    fn native_text_input_and_readiness_rules() {
        let chinese = ImeTextState {
            open: true,
            native: true,
        };
        let english_sub_mode = ImeTextState {
            open: true,
            native: false,
        };
        let closed = ImeTextState {
            open: false,
            native: true,
        };
        assert!(requires_native_text_input(true, Some(chinese)));
        assert!(!requires_native_text_input(true, Some(english_sub_mode)));
        assert!(!requires_native_text_input(true, Some(closed)));
        assert!(requires_native_text_input(true, None));
        assert!(!requires_native_text_input(false, Some(chinese)));

        assert!(panel_text_input_ready(Some(chinese), Some(chinese)));
        assert!(!panel_text_input_ready(Some(chinese), Some(closed)));
        assert!(!panel_text_input_ready(Some(chinese), None));
        assert!(!panel_text_input_ready(
            Some(closed),
            Some(english_sub_mode)
        ));
        assert!(panel_text_input_ready(
            Some(closed),
            Some(ImeTextState {
                open: false,
                native: false
            })
        ));
        assert!(panel_text_input_ready(None, Some(english_sub_mode)));
    }
}
