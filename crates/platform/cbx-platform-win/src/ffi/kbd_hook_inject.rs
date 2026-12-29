//! Synthesized keyboard input: the Start/Alt menu-bar mask tap, modifier-aware paste chords,
//! single key taps, and partial-`SendInput` recovery that never leaves a key stuck.

use std::mem::size_of;
use std::sync::atomic::Ordering;
use std::sync::{OnceLock, mpsc};
use std::thread;

use cbx_domain::{PlatformError, SimulatedKey};
use cbx_platform_shared::{
    ChordKey, HeldModifierKeys, PasteShortcut, plan_modifier_aware_paste_steps,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN,
    VK_RCONTROL, VK_RETURN, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_TAB, VK_V,
};

use super::{CLIPBOARDX_MASK_EXTRA_INFO, VK_WIN_MASK};
use crate::ffi::win32_hwnd::is_vk_down;

static MASK_TX: OnceLock<mpsc::SyncSender<()>> = OnceLock::new();

pub(super) fn ensure_win_menu_mask_worker() -> &'static mpsc::SyncSender<()> {
    MASK_TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<()>(8);
        let _ = thread::Builder::new()
            .name("clipboardx-win-mask".to_owned())
            .spawn(move || {
                while rx.recv().is_ok() {
                    send_win_menu_mask();
                }
            });
        tx
    })
}

pub(super) fn schedule_win_menu_mask() {
    if let Some(tx) = MASK_TX.get() {
        let _ = tx.try_send(());
    }
}

pub(super) fn build_win_menu_mask_inputs() -> [INPUT; 2] {
    [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(VK_WIN_MASK),
                    wScan: 0,
                    dwFlags: KEYBD_EVENT_FLAGS(0),
                    time: 0,
                    dwExtraInfo: CLIPBOARDX_MASK_EXTRA_INFO,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(VK_WIN_MASK),
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: CLIPBOARDX_MASK_EXTRA_INFO,
                },
            },
        },
    ]
}

static MENU_MASK_SEND_FAILURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn send_win_menu_mask() {
    let inputs = build_win_menu_mask_inputs();
    if let Err(sent) = send_batch_recovering_on_partial(&inputs) {
        let failures = MENU_MASK_SEND_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
        tracing::debug!(
            sent,
            expected = inputs.len(),
            failures,
            "Win32 SendInput did not inject full menu-mask sequence"
        );
    }
}

/// Final key state each virtual key is left in by `inputs`: `None` when untouched, otherwise
/// `true` for held down and `false` for released.
fn final_key_states(inputs: &[INPUT]) -> [Option<bool>; 256] {
    let mut states = [None; 256];
    for input in inputs {
        if input.r#type != INPUT_KEYBOARD {
            continue;
        }
        // SAFETY: `r#type == INPUT_KEYBOARD`, so `Anonymous` holds an initialized `KEYBDINPUT`.
        let ki = unsafe { input.Anonymous.ki };
        let vk = ki.wVk.0 as usize;
        if (1..=0xFF).contains(&vk) {
            states[vk] = Some((ki.dwFlags & KEYEVENTF_KEYUP).0 == 0);
        }
    }
    states
}

/// Recovery events needed after Windows injected only `inputs[..sent]`: for every key whose
/// state after the truncated prefix differs from the state the complete batch would have left,
/// one event restores the intended state. A paste chord that stops after releasing the user's
/// held `Shift` therefore presses it again, and one that stops after pressing `V` releases it,
/// instead of leaving modifiers stuck or permanently released.
pub(crate) fn recovery_inputs_after_partial_send(inputs: &[INPUT], sent: usize) -> Vec<INPUT> {
    let intended = final_key_states(inputs);
    let actual = final_key_states(&inputs[..sent.min(inputs.len())]);
    (1usize..=0xFF)
        .filter_map(|vk| match (actual[vk], intended[vk]) {
            (Some(actual), Some(intended)) if actual != intended => {
                Some(make_keyboard_input(VIRTUAL_KEY(vk as u16), !intended))
            }
            _ => None,
        })
        .collect()
}

/// Injects the whole batch, or when Windows accepts only a prefix, injects the recovery events
/// above and reports how many events were accepted.
pub(super) fn send_batch_recovering_on_partial(inputs: &[INPUT]) -> Result<(), u32> {
    // SAFETY: `inputs` is a contiguous slice of fully initialized `INPUT_KEYBOARD` structs.
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() {
        return Ok(());
    }
    let recovery = recovery_inputs_after_partial_send(inputs, sent as usize);
    if !recovery.is_empty() {
        // SAFETY: The recovery slice holds initialized `INPUT_KEYBOARD` structs for keys our own
        // truncated prefix changed.
        unsafe {
            let _ = SendInput(&recovery, size_of::<INPUT>() as i32);
        }
    }
    Err(sent)
}

fn make_keyboard_input_with_flags(vk: VIRTUAL_KEY, key_up: bool, extended: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: CLIPBOARDX_MASK_EXTRA_INFO,
            },
        },
    }
}

fn make_keyboard_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    make_keyboard_input_with_flags(vk, key_up, false)
}

pub(crate) fn sample_held_modifier_keys() -> HeldModifierKeys {
    HeldModifierKeys {
        left_ctrl: is_vk_down(i32::from(VK_LCONTROL.0)),
        right_ctrl: is_vk_down(i32::from(VK_RCONTROL.0)),
        left_shift: is_vk_down(i32::from(VK_LSHIFT.0)),
        right_shift: is_vk_down(i32::from(VK_RSHIFT.0)),
        left_alt: is_vk_down(i32::from(VK_LMENU.0)),
        right_alt: is_vk_down(i32::from(VK_RMENU.0)),
        left_meta: is_vk_down(i32::from(VK_LWIN.0)),
        right_meta: is_vk_down(i32::from(VK_RWIN.0)),
    }
}

fn chord_key_to_win32_vk(key: ChordKey) -> (VIRTUAL_KEY, bool) {
    match key {
        ChordKey::LeftCtrl => (VK_LCONTROL, false),
        ChordKey::RightCtrl => (VK_RCONTROL, true),
        ChordKey::LeftShift => (VK_LSHIFT, false),
        ChordKey::RightShift => (VK_RSHIFT, false),
        ChordKey::LeftAlt => (VK_LMENU, false),
        ChordKey::RightAlt => (VK_RMENU, true),
        ChordKey::LeftMeta => (VK_LWIN, true),
        ChordKey::RightMeta => (VK_RWIN, true),
        ChordKey::KeyV => (VK_V, false),
    }
}

pub(super) fn build_paste_inputs_for_state(
    shortcut: PasteShortcut,
    held: HeldModifierKeys,
) -> Vec<INPUT> {
    plan_modifier_aware_paste_steps(shortcut, held)
        .into_iter()
        .map(|step| {
            let (vk, extended) = chord_key_to_win32_vk(step.key);
            make_keyboard_input_with_flags(vk, !step.press, extended)
        })
        .collect()
}

pub(super) fn build_key_tap_inputs(key: SimulatedKey) -> [INPUT; 2] {
    let vk = match key {
        SimulatedKey::Tab => VK_TAB,
        SimulatedKey::Enter => VK_RETURN,
    };
    [
        make_keyboard_input(vk, false),
        make_keyboard_input(vk, true),
    ]
}

/// Synthesizes an atomic modifier-preserving Win32 `Ctrl+V` or `Ctrl+Shift+V` paste chord via
/// `SendInput`, temporarily releasing conflicting held modifiers and restoring them afterward so
/// physically held hotkey chords (such as `Ctrl+Shift+G`) stay armed across consecutive taps.
pub(crate) fn send_native_paste_chord(shortcut: PasteShortcut) -> Result<(), PlatformError> {
    let inputs = build_paste_inputs_for_state(shortcut, sample_held_modifier_keys());
    if let Err(sent) = send_batch_recovering_on_partial(&inputs) {
        return Err(PlatformError::input_simulation(format!(
            "SendInput({shortcut:?}) injected {sent}/{} events",
            inputs.len()
        )));
    }
    Ok(())
}

/// Synthesizes an atomic Win32 `Tab` or `Enter` key tap via `SendInput`.
pub(crate) fn send_native_key_tap(key: SimulatedKey) -> Result<(), PlatformError> {
    let inputs = build_key_tap_inputs(key);
    if let Err(sent) = send_batch_recovering_on_partial(&inputs) {
        return Err(PlatformError::input_simulation(format!(
            "SendInput({key:?}) injected {sent}/{} events",
            inputs.len()
        )));
    }
    Ok(())
}
