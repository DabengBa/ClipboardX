//! Match server-generated release/press pairs before the input method filters events.

use std::collections::VecDeque;

// Window, physical keycode and X server timestamp survive asynchronous XIM forwarding.
type Stamp = (u32, u8, u32);

#[derive(Default)]
pub(crate) struct KeyRepeat {
    released: Option<Stamp>,
    forwarded: VecDeque<Stamp>,
}

impl KeyRepeat {
    /// Suppress only the synthetic release. Retain its identity across poll boundaries.
    pub(crate) fn release(&mut self, key: Stamp, next_press: Option<Stamp>) -> bool {
        self.released = Some(key);
        next_press == Some(key)
    }

    pub(crate) fn press(&mut self, key: Stamp) {
        if self.released.take() == Some(key) {
            // XIM can consume a press without forwarding it. Bound unclaimed receipts.
            if self.forwarded.len() == 128 {
                self.forwarded.pop_front();
            }
            self.forwarded.push_back(key);
        }
    }

    pub(crate) fn take(&mut self, key: Stamp) -> bool {
        let Some(index) = self.forwarded.iter().position(|entry| *entry == key) else {
            return false;
        };
        self.forwarded.remove(index);
        true
    }

    pub(crate) fn clear(&mut self) {
        self.released = None;
        self.forwarded.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_return_then_two_fast_presses_preserves_three_confirmations() {
        let mut state = KeyRepeat::default();
        let mut fresh = 0;
        for gap in [
            None,
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(268),
            Some(6),
        ] {
            let key = (12, 36, 500);
            if let Some(gap) = gap {
                assert_eq!(state.release((12, 36, 500 - gap), Some(key)), gap == 0);
            }
            state.press(key);
            fresh += usize::from(!state.take(key));
        }
        assert_eq!(fresh, 3);
    }

    #[test]
    fn split_batches_and_out_of_order_input_method_replies_keep_exact_identity() {
        let mut state = KeyRepeat::default();
        let a = (12, 36, 500);
        let b = (12, 116, 525);
        assert!(!state.release(a, None));
        state.press(a);
        assert!(state.release(b, Some(b)));
        state.press(b);
        assert!(!state.take((13, 36, 500)));
        assert!(state.take(b));
        assert!(state.take(a));
        assert!(!state.take(a));
    }

    #[test]
    fn distinct_keys_windows_wraparound_and_focus_changes_do_not_repeat() {
        let mut state = KeyRepeat::default();
        let a = (1, 36, u32::MAX);
        for b in [(2, 36, u32::MAX), (1, 37, u32::MAX), (1, 36, 0)] {
            assert!(!state.release(a, Some(b)));
            state.press(b);
            assert!(!state.take(b));
        }
        for time in 0..256 {
            let key = (1, 36, time);
            assert!(state.release(key, Some(key)));
            state.press(key);
        }
        assert_eq!(state.forwarded.len(), 128);
        state.release(a, None);
        state.clear();
        state.press(a);
        assert!(!state.take(a));
        assert!(!state.take((1, 36, 255)));
    }
}
