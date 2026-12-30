//! Bind short-lived foreground references to the native window owner.
use std::collections::VecDeque;
use std::sync::Mutex;

use cbx_domain::ForegroundWindowToken;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

const MAX_TARGETS: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Target {
    pub(crate) raw: usize,
    pub(crate) process: u32,
    pub(crate) thread: u32,
}

impl Target {
    pub(crate) fn hwnd(self) -> HWND {
        HWND(self.raw as *mut _)
    }

    pub(crate) fn read(hwnd: HWND) -> Option<Self> {
        if hwnd.0.is_null() {
            return None;
        }
        let mut process = 0;
        // SAFETY: The window is only queried and the output points to writable local storage.
        let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process)) };
        (thread != 0 && process != 0).then_some(Self {
            raw: hwnd.0 as usize,
            process,
            thread,
        })
    }
}

struct Targets {
    next: isize,
    entries: VecDeque<(ForegroundWindowToken, Target)>,
}

impl Targets {
    const fn new() -> Self {
        Self {
            next: -1,
            entries: VecDeque::new(),
        }
    }

    fn remember(&mut self, target: Target) -> Option<ForegroundWindowToken> {
        if let Some(index) = self
            .entries
            .iter()
            .position(|(_, old)| old.raw == target.raw)
        {
            let entry = self.entries.remove(index)?;
            if entry.1 == target {
                self.entries.push_front(entry);
                return Some(entry.0);
            }
        }
        self.next = self.next.checked_sub(1)?;
        let token = ForegroundWindowToken(self.next);
        if self.entries.len() == MAX_TARGETS {
            self.entries.pop_back();
        }
        self.entries.push_front((token, target));
        Some(token)
    }

    fn destroyed(&mut self, raw: usize) {
        self.entries.retain(|(_, target)| target.raw != raw);
    }

    fn lookup(&self, token: ForegroundWindowToken) -> Option<Target> {
        self.entries
            .iter()
            .find(|(id, _)| *id == token)
            .map(|(_, value)| *value)
    }

    fn confirm(&mut self, token: ForegroundWindowToken, live: Option<Target>) -> Option<Target> {
        let expected = self.lookup(token)?;
        if live != Some(expected) {
            self.entries.retain(|(id, _)| *id != token);
            return None;
        }
        Some(expected)
    }
}

static TARGETS: Mutex<Targets> = Mutex::new(Targets::new());

pub(crate) fn remember(target: Target) -> Option<ForegroundWindowToken> {
    if target.process == std::process::id() {
        return None;
    }
    TARGETS.lock().ok()?.remember(target)
}

pub(crate) fn destroyed(hwnd: HWND) {
    if let Ok(mut targets) = TARGETS.lock() {
        targets.destroyed(hwnd.0 as usize);
    }
}

pub(crate) fn resolve(token: ForegroundWindowToken) -> Option<Target> {
    let expected = TARGETS.lock().ok()?.lookup(token)?;
    let live = Target::read(expected.hwnd());
    TARGETS.lock().ok()?.confirm(token, live)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: Target = Target {
        raw: 42,
        process: 5,
        thread: 6,
    };

    #[test]
    fn reused_handle_or_disappearance_invalidates_the_old_reference_permanently() {
        for live in [
            None,
            Some(Target {
                process: 9,
                ..FIRST
            }),
            Some(Target {
                thread: 11,
                ..FIRST
            }),
        ] {
            let mut table = Targets::new();
            let first = table.remember(FIRST).expect("reference");
            assert_eq!(table.remember(FIRST), Some(first));
            assert_eq!(table.confirm(first, live), None);
            assert_eq!(table.confirm(first, Some(FIRST)), None);
            assert_ne!(table.remember(FIRST), Some(first));
        }
    }

    #[test]
    fn late_validation_never_retires_a_new_owner_and_evicted_tokens_stay_invalid() {
        let mut table = Targets::new();
        let old = table.remember(FIRST).expect("reference");
        let other = Target {
            process: 7,
            ..FIRST
        };
        let new = table.remember(other).expect("replacement");
        assert_ne!(new, old);
        assert_eq!(table.confirm(old, Some(FIRST)), None);
        assert_eq!(table.confirm(new, Some(other)), Some(other));
        for i in 1..=MAX_TARGETS {
            assert!(
                table
                    .remember(Target {
                        raw: FIRST.raw + i,
                        ..FIRST
                    })
                    .is_some()
            );
        }
        assert_eq!(table.entries.len(), MAX_TARGETS);
        assert_eq!(table.lookup(new), None);
        assert_eq!(
            table.lookup(ForegroundWindowToken(FIRST.raw as isize)),
            None
        );
    }

    #[test]
    fn destruction_retires_same_thread_reuse_without_disturbing_siblings() {
        let mut table = Targets::new();
        let sibling = Target { raw: 43, ..FIRST };
        let old = table.remember(FIRST).expect("original");
        let other = table.remember(sibling).expect("sibling");
        table.destroyed(FIRST.raw);
        let new = table.remember(FIRST).expect("recreated");
        assert_ne!(old, new);
        assert_eq!(table.confirm(old, Some(FIRST)), None);
        assert_eq!(table.confirm(new, Some(FIRST)), Some(FIRST));
        assert_eq!(table.confirm(other, Some(sibling)), Some(sibling));
    }
}
