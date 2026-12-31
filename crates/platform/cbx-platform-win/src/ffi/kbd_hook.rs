//! Win32 `WH_KEYBOARD_LL` worker thread message pump, Start/Alt-menu mask key synthesis,
//! hook-stream logical modifier tracking, LIFO chain priority refresh, low-level virtual-key
//! canonicalization, power-resume hook reinstallation, and deterministic `UnhookWindowsHookEx`.

use std::cell::RefCell;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};

use cbx_domain::{PassivePanelKeyEvent, PlatformError};
use cbx_platform_shared::{
    HeldKey, HookStreamModifierTracker, HotkeyModifiers, ImeTextState, KeyInjectionKind,
    PassiveOverlayWakeupCallback,
};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThreadId, INFINITE, SetEvent, WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_CONTROL, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, KillTimer, LLKHF_EXTENDED, LLKHF_INJECTED, MSG, PM_NOREMOVE,
    PeekMessageW, PostMessageW, PostThreadMessageW, RegisterClassW, SetTimer, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WINDOW_EX_STYLE, WM_HOTKEY, WM_INPUT,
    WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::PCWSTR;

use crate::ffi::win32_hwnd::{OwnedHandle, is_vk_down};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetTickCount64() -> u64;
}

pub(crate) fn current_tick_ms() -> u64 {
    // SAFETY: `GetTickCount64` is a thread-safe kernel monotonic millisecond counter.
    unsafe { GetTickCount64() }
}

const WATCHDOG_TIMER_ID: usize = 0xCB01;
/// Watchdog cadence: short enough that a physical key missed by a silently unhooked low-level
/// hook is detected and repaired within a couple of seconds.
const WATCHDOG_TIMER_INTERVAL_MS: u32 = 2_000;
/// Tolerance between the raw-input notification and the low-level hook callback for the same
/// keystroke; ordering of WM_INPUT vs WH_KEYBOARD_LL delivery is not strictly guaranteed, so a
/// raw key is only treated as "missed by the hook" when it arrived clearly after the hook tick.
const SILENT_UNHOOK_RACE_TOLERANCE_MS: u64 = 250;
const SILENT_UNHOOK_REINSTALL_COOLDOWN_MS: u64 = 10_000;
const WM_APP_REFRESH_HOOK_ORDER: u32 = 0x80CB;
const WM_APP_RAW_KEYBOARD_WATCH: u32 = 0x80D0;
const HOOK_ORDER_REFRESH_COOLDOWN_MS: u64 = 2_500;
/// HID usage page/usage for generic keyboard raw input (`UsagePage.Generic`, `Usage.Keyboard`).
const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_GENERIC_KEYBOARD: u16 = 0x06;

/// Pure watchdog decision determining whether `WH_KEYBOARD_LL` was silently unhooked by Windows
/// after a `LowLevelHooksTimeout` (300ms) stall.
///
/// Evidence comes from raw keyboard input (WM_INPUT, physical keyboard usage page), not from
/// `GetLastInputInfo` which also advances for mouse movement/clicks. A reinstall is warranted
/// only when a raw keyboard event was observed clearly after the last hook callback tick
/// (`last_raw_keyboard_tick_ms > last_hook_tick_ms + tolerance`) and the cooldown has elapsed.
pub(crate) const fn should_reinstall_silently_unhooked(
    last_raw_keyboard_tick_ms: u64,
    now_tick_ms: u64,
    last_hook_tick_ms: u64,
    last_reinstall_tick_ms: u64,
) -> bool {
    if last_raw_keyboard_tick_ms == 0
        || last_raw_keyboard_tick_ms
            <= last_hook_tick_ms.saturating_add(SILENT_UNHOOK_RACE_TOLERANCE_MS)
    {
        return false;
    }
    now_tick_ms.saturating_sub(last_reinstall_tick_ms) >= SILENT_UNHOOK_REINSTALL_COOLDOWN_MS
}

/// Cooldown gate bounding on-summon `WH_KEYBOARD_LL` LIFO chain-priority refreshes.
pub(crate) const fn should_refresh_hook_order(
    now_tick_ms: u64,
    last_reinstall_tick_ms: u64,
) -> bool {
    now_tick_ms.saturating_sub(last_reinstall_tick_ms) >= HOOK_ORDER_REFRESH_COOLDOWN_MS
}

const PASSIVE_RING_CAPACITY: usize = 64;
const PASSIVE_RING_MASK: usize = PASSIVE_RING_CAPACITY - 1;
const PASSIVE_RING_MAX_PUSH_ATTEMPTS: usize = 8;

struct PassiveRingSlot {
    seq: AtomicUsize,
    val: AtomicU64,
}

/// Fixed-capacity MPMC lock-free atomic ring buffer (Vyukov sequence-stamped design) for
/// passive-overlay keystrokes captured inside `WH_KEYBOARD_LL`, guaranteeing zero mutex
/// contention, zero heap allocation, and linearizable safety.
pub(crate) struct LockFreePassiveKeyRing {
    slots: [PassiveRingSlot; PASSIVE_RING_CAPACITY],
    write_idx: AtomicUsize,
    read_idx: AtomicUsize,
}

impl LockFreePassiveKeyRing {
    pub(crate) const fn new() -> Self {
        let mut slots = [const {
            PassiveRingSlot {
                seq: AtomicUsize::new(0),
                val: AtomicU64::new(0),
            }
        }; PASSIVE_RING_CAPACITY];
        let mut i = 0;
        while i < PASSIVE_RING_CAPACITY {
            slots[i] = PassiveRingSlot {
                seq: AtomicUsize::new(i),
                val: AtomicU64::new(0),
            };
            i += 1;
        }
        Self {
            slots,
            write_idx: AtomicUsize::new(0),
            read_idx: AtomicUsize::new(0),
        }
    }

    pub(crate) fn push(&self, ev: PassivePanelKeyEvent) {
        let encoded = ev.to_non_zero_u64();
        let mut pos = self.write_idx.load(Ordering::Relaxed);
        for _ in 0..PASSIVE_RING_MAX_PUSH_ATTEMPTS {
            let slot = &self.slots[pos & PASSIVE_RING_MASK];
            let seq = slot.seq.load(Ordering::Acquire);
            let diff = seq.wrapping_sub(pos) as isize;
            if diff == 0 {
                match self.write_idx.compare_exchange_weak(
                    pos,
                    pos.wrapping_add(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        slot.val.store(encoded, Ordering::Relaxed);
                        slot.seq.store(pos.wrapping_add(1), Ordering::Release);
                        return;
                    }
                    Err(next) => pos = next,
                }
            } else if diff < 0 {
                let _ = self.pop();
                pos = self.write_idx.load(Ordering::Relaxed);
            } else {
                pos = self.write_idx.load(Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn pop(&self) -> Option<PassivePanelKeyEvent> {
        let mut pos = self.read_idx.load(Ordering::Relaxed);
        loop {
            let slot = &self.slots[pos & PASSIVE_RING_MASK];
            let seq = slot.seq.load(Ordering::Acquire);
            let diff = seq.wrapping_sub(pos.wrapping_add(1)) as isize;
            if diff == 0 {
                match self.read_idx.compare_exchange_weak(
                    pos,
                    pos.wrapping_add(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        let encoded = slot.val.load(Ordering::Relaxed);
                        slot.seq
                            .store(pos.wrapping_add(PASSIVE_RING_CAPACITY), Ordering::Release);
                        return PassivePanelKeyEvent::from_non_zero_u64(encoded);
                    }
                    Err(next) => pos = next,
                }
            } else if diff < 0 {
                return None;
            } else {
                pos = self.read_idx.load(Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn clear(&self) {
        for _ in 0..PASSIVE_RING_CAPACITY {
            if self.pop().is_none() {
                break;
            }
        }
    }
}

static PASSIVE_WAKE_CALLBACK: Mutex<Option<PassiveOverlayWakeupCallback>> = Mutex::new(None);
static HOTKEY_WAKE_CALLBACK: Mutex<Option<PassiveOverlayWakeupCallback>> = Mutex::new(None);
static PASSIVE_WAKE_EVENT_RAW: AtomicUsize = AtomicUsize::new(0);
static PASSIVE_WAKE_THREAD_INIT: OnceLock<()> = OnceLock::new();
pub(super) static RUNTIME_HOOK_CONTROL_HWND: AtomicUsize = AtomicUsize::new(0);

/// Ensures the background passive-overlay / global-hotkey wakeup relay thread and its Win32
/// auto-reset event exist before any `WH_KEYBOARD_LL` or `WM_HOTKEY` pump runs.
pub(crate) fn ensure_passive_wake_relay() {
    PASSIVE_WAKE_THREAD_INIT.get_or_init(|| {
        // SAFETY: Creates an unnamed auto-reset Win32 event kept alive by the relay thread.
        let Ok(raw_event) = (unsafe { CreateEventW(None, false, false, None) }) else {
            return;
        };
        let raw_addr = raw_event.0 as usize;
        if raw_addr == 0 {
            return;
        }
        PASSIVE_WAKE_EVENT_RAW.store(raw_addr, Ordering::Release);
        let spawned = thread::Builder::new()
            .name("clipboardx-passive-wake".to_owned())
            .spawn(move || {
                let raw_handle =
                    windows::Win32::Foundation::HANDLE(raw_addr as *mut std::ffi::c_void);
                let Some(owned) = OwnedHandle::from_raw(raw_handle) else {
                    return;
                };
                loop {
                    // SAFETY: Blocks at 0% CPU until `signal_passive_wake_lock_free` calls `SetEvent`.
                    let wait = unsafe { WaitForSingleObject(owned.as_raw(), INFINITE) };
                    if wait.0 != 0 {
                        break;
                    }
                    let cb = PASSIVE_WAKE_CALLBACK
                        .lock()
                        .ok()
                        .and_then(|slot| slot.clone())
                        .or_else(|| {
                            HOTKEY_WAKE_CALLBACK
                                .lock()
                                .ok()
                                .and_then(|slot| slot.clone())
                        });
                    if let Some(wake) = cb {
                        wake();
                    }
                }
                let _ = PASSIVE_WAKE_EVENT_RAW.compare_exchange(
                    raw_addr,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            });
        if spawned.is_err() {
            PASSIVE_WAKE_EVENT_RAW.store(0, Ordering::Release);
            let _ = OwnedHandle::from_raw(raw_event);
        }
    });
}

pub(crate) fn set_passive_wake_callback(cb: Option<PassiveOverlayWakeupCallback>) {
    ensure_passive_wake_relay();
    if let Ok(mut slot) = PASSIVE_WAKE_CALLBACK.lock() {
        *slot = cb;
    }
}

pub(crate) fn set_hotkey_wake_callback(cb: Option<PassiveOverlayWakeupCallback>) {
    ensure_passive_wake_relay();
    if let Ok(mut slot) = HOTKEY_WAKE_CALLBACK.lock() {
        *slot = cb;
    }
}

/// Signals the wakeup relay from `WH_KEYBOARD_LL` or `WM_HOTKEY` with zero locks or allocations.
pub(crate) fn signal_passive_wake_lock_free() {
    let raw = PASSIVE_WAKE_EVENT_RAW.load(Ordering::Acquire);
    if raw != 0 {
        let handle = windows::Win32::Foundation::HANDLE(raw as *mut std::ffi::c_void);
        // SAFETY: `handle` is the process-lifetime auto-reset event created by `ensure_passive_wake_relay`.
        unsafe {
            let _ = SetEvent(handle);
        }
    }
}

/// Asynchronously requests the runtime `WH_KEYBOARD_LL` thread to re-anchor itself at the top of
/// Windows' LIFO hook chain ahead of third-party keyboard remapping utilities.
pub(crate) fn request_runtime_hook_chain_refresh() {
    let raw = RUNTIME_HOOK_CONTROL_HWND.load(Ordering::Acquire);
    if raw != 0 {
        let hwnd = HWND(raw as *mut core::ffi::c_void);
        // SAFETY: `PostMessageW` is thread-safe and ignores stale HWNDs gracefully without blocking.
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_APP_REFRESH_HOOK_ORDER, WPARAM(0), LPARAM(0));
        }
    }
}

/// Tag placed in `KEYBDINPUT::dwExtraInfo` so our hook callback ignores our own synthesized keys.
pub(crate) const CLIPBOARDX_MASK_EXTRA_INFO: usize = 0x4342_584D;
/// Unassigned virtual key used to suppress Start-menu and `Alt` menu-bar focus activation.
pub(super) const VK_WIN_MASK: u16 = 0xE8;
const POWER_WATCHER_CLASS_UTF16: &[u16] = &[
    b'C' as u16,
    b'l' as u16,
    b'i' as u16,
    b'p' as u16,
    b'b' as u16,
    b'o' as u16,
    b'a' as u16,
    b'r' as u16,
    b'd' as u16,
    b'X' as u16,
    b'H' as u16,
    b'o' as u16,
    b'o' as u16,
    b'k' as u16,
    b'P' as u16,
    b'w' as u16,
    b'r' as u16,
    0,
];

pub(crate) const WM_POWERBROADCAST_MSG: u32 = 0x0218;
pub(crate) const PBT_APMRESUMESUSPEND_PARAM: usize = 0x0007;
pub(crate) const PBT_APMRESUMEAUTOMATIC_PARAM: usize = 0x0012;

pub(crate) const fn is_power_resume_event(msg: u32, wparam: usize) -> bool {
    msg == WM_POWERBROADCAST_MSG
        && (wparam == PBT_APMRESUMESUSPEND_PARAM || wparam == PBT_APMRESUMEAUTOMATIC_PARAM)
}

/// Classifies `KBDLLHOOKSTRUCT` `(flags, dwExtraInfo)` into hardware, external remapper, or self.
pub(crate) const fn classify_hook_injection(flags_raw: u32, extra_info: usize) -> KeyInjectionKind {
    if extra_info == CLIPBOARDX_MASK_EXTRA_INFO
        || (flags_raw & LLKHF_INJECTED.0 != 0 && handoff::is_replay_tag(extra_info))
    {
        KeyInjectionKind::SelfSynthesized
    } else if (flags_raw & LLKHF_INJECTED.0) != 0 {
        KeyInjectionKind::ExternalInjected
    } else {
        KeyInjectionKind::Hardware
    }
}

/// Normalized keyboard event extracted from a `WH_KEYBOARD_LL` `KBDLLHOOKSTRUCT` notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawKeyInput {
    pub(crate) vk: u32,
    pub(crate) is_key_down: bool,
    pub(crate) injection: KeyInjectionKind,
    pub(crate) logical_mods: HotkeyModifiers,
}

/// Asks the hook to start holding keys for a text-input hand-off, beginning with the current
/// key; the panel must reach `wanted` (the external app's input-method state) first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TextHandoffRequest {
    pub(crate) wanted: Option<ImeTextState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LowLevelHookAction {
    pub(crate) suppress: bool,
    pub(crate) send_win_mask: bool,
    pub(crate) text_handoff: Option<TextHandoffRequest>,
}

pub(crate) trait LowLevelKeyHandler: Send + 'static {
    fn on_key(&mut self, input: RawKeyInput) -> LowLevelHookAction;
    fn on_power_resume(&mut self) {}
    /// Notify the panel only after the gate owns the first key.
    fn on_text_handoff_started(&mut self) {}
    /// Every key held for a text-input hand-off reached the panel.
    fn on_text_handoff_settled(&mut self) {}
    /// The hand-off was released without the panel taking focus; `held` are the keys it held,
    /// in order, for the handler to deliver another way.
    fn on_text_handoff_released(&mut self, _held: &[HeldKey]) {}
}

struct HookThreadState {
    handler: Box<dyn LowLevelKeyHandler>,
    hhook: Option<HHOOK>,
    installed_flag: Arc<AtomicBool>,
    mod_tracker: HookStreamModifierTracker,
    last_hook_tick_ms: u64,
    last_reinstall_tick_ms: u64,
    /// Tick of the most recent physical keyboard `WM_INPUT` observed on the watcher window.
    /// Independent of `WH_KEYBOARD_LL`, so a silently unhooked hook leaves this advancing while
    /// `last_hook_tick_ms` stalls — the only reliable evidence of a missed keystroke.
    last_raw_keyboard_tick_ms: u64,
    /// Set when raw input reports a physical keyboard event whose matching hook callback never
    /// arrived within the race tolerance; consumed by the watchdog tick.
    raw_keyboard_since_hook_tick: bool,
}

thread_local! {
    static THREAD_HOOK_STATE: RefCell<Option<HookThreadState>> = const { RefCell::new(None) };
}

/// Dedicated Win32 `WH_KEYBOARD_LL` thread that unhooks cleanly via `WM_QUIT` on drop.
pub(crate) struct LowLevelKeyboardHook {
    thread_id: u32,
    installed_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl LowLevelKeyboardHook {
    pub(crate) fn is_installed(&self) -> bool {
        self.installed_flag.load(Ordering::Acquire)
    }

    pub(crate) fn start(
        thread_name: &str,
        watch_power_resume: bool,
        handler: Box<dyn LowLevelKeyHandler>,
    ) -> Result<Self, PlatformError> {
        ensure_win_menu_mask_worker();
        ensure_passive_wake_relay();

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let label = thread_name.to_owned();
        let installed_flag = Arc::new(AtomicBool::new(false));
        let worker_installed = Arc::clone(&installed_flag);

        let handle = thread::Builder::new()
            .name(label.clone())
            .spawn(move || {
                ensure_message_queue();
                let now_ms = current_tick_ms();
                let mut mod_tracker = HookStreamModifierTracker::new();
                mod_tracker.reset_from_hardware(query_physical_modifiers());
                THREAD_HOOK_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(HookThreadState {
                        handler,
                        hhook: None,
                        installed_flag: Arc::clone(&worker_installed),
                        mod_tracker,
                        last_hook_tick_ms: now_ms,
                        last_reinstall_tick_ms: now_ms,
                        last_raw_keyboard_tick_ms: 0,
                        raw_keyboard_since_hook_tick: false,
                    });
                });

                match install_keyboard_hook(ll_keyboard_hook_proc) {
                    Ok(h) => {
                        worker_installed.store(true, Ordering::Release);
                        THREAD_HOOK_STATE.with(|cell| {
                            if let Some(state) = cell.borrow_mut().as_mut() {
                                state.hhook = Some(h);
                            }
                        });
                        let power_hwnd = if watch_power_resume {
                            create_power_watcher_window()
                        } else {
                            None
                        };
                        if let Some(hwnd) = power_hwnd {
                            RUNTIME_HOOK_CONTROL_HWND.store(hwnd.0 as usize, Ordering::Release);
                            set_raw_keyboard_watch(hwnd, true);
                            // SAFETY: Schedules the silent-unhook watchdog timer on `hwnd`.
                            unsafe {
                                let _ = SetTimer(
                                    Some(hwnd),
                                    WATCHDOG_TIMER_ID,
                                    WATCHDOG_TIMER_INTERVAL_MS,
                                    None,
                                );
                            }
                        }
                        // SAFETY: `GetCurrentThreadId` has no preconditions.
                        let tid = unsafe { GetCurrentThreadId() };
                        let _ = ready_tx.send(Ok(tid));

                        run_message_loop();

                        handoff::reset();
                        if let Some(hwnd) = power_hwnd {
                            set_raw_keyboard_watch(hwnd, false);
                            let _ = RUNTIME_HOOK_CONTROL_HWND.compare_exchange(
                                hwnd.0 as usize,
                                0,
                                Ordering::AcqRel,
                                Ordering::Relaxed,
                            );
                            // SAFETY: `hwnd` was created on this thread by `create_power_watcher_window`.
                            unsafe {
                                let _ = KillTimer(Some(hwnd), WATCHDOG_TIMER_ID);
                                let _ = KillTimer(Some(hwnd), handoff::HANDOFF_LIVENESS_TIMER_ID);
                                let _ = DestroyWindow(hwnd);
                            }
                        }
                        worker_installed.store(false, Ordering::Release);
                        let active_hook = THREAD_HOOK_STATE.with(|cell| {
                            cell.borrow_mut()
                                .take()
                                .and_then(|mut state| state.hhook.take())
                        });
                        if let Some(hhook) = active_hook {
                            uninstall_keyboard_hook(hhook);
                        }
                    }
                    Err(err) => {
                        worker_installed.store(false, Ordering::Release);
                        THREAD_HOOK_STATE.with(|cell| {
                            *cell.borrow_mut() = None;
                        });
                        let _ = ready_tx.send(Err(err));
                    }
                }
            })
            .map_err(|err| PlatformError::hotkey(format!("spawn {label} thread failed: {err}")))?;

        let thread_id = ready_rx
            .recv()
            .map_err(|_| PlatformError::hotkey(format!("{thread_name} thread exited before init")))?
            .map_err(PlatformError::hotkey)?;

        Ok(Self {
            thread_id,
            installed_flag,
            join_handle: Some(handle),
        })
    }
}

impl Drop for LowLevelKeyboardHook {
    fn drop(&mut self) {
        // SAFETY: `self.thread_id` was captured from the live hook worker thread after its
        // message queue was created via `PeekMessageW`.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

fn ensure_message_queue() {
    let mut msg = MSG::default();
    // SAFETY: `PeekMessageW` with `PM_NOREMOVE` materializes the thread message queue.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
}

static ACTIVE_LL_HOOK_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Returns whether at least one live `WH_KEYBOARD_LL` hook is currently installed in this process.
pub(crate) fn has_active_keyboard_hook() -> bool {
    ACTIVE_LL_HOOK_COUNT.load(Ordering::Acquire) > 0
}

fn install_keyboard_hook(
    proc: unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
) -> Result<HHOOK, String> {
    // SAFETY: `proc` is a valid `WH_KEYBOARD_LL` callback running on this thread's message loop.
    let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(proc), None, 0) }
        .map_err(|err| format!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {err}"))?;
    ACTIVE_LL_HOOK_COUNT.fetch_add(1, Ordering::AcqRel);
    Ok(hook)
}

fn uninstall_keyboard_hook(hhook: HHOOK) {
    // SAFETY: `hhook` was returned by `SetWindowsHookExW` on this thread and is unhooked once.
    unsafe {
        let _ = UnhookWindowsHookEx(hhook);
    }
    let mut current = ACTIVE_LL_HOOK_COUNT.load(Ordering::Acquire);
    while current > 0 {
        match ACTIVE_LL_HOOK_COUNT.compare_exchange_weak(
            current,
            current - 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
}

fn create_power_watcher_window() -> Option<HWND> {
    // SAFETY: Registers a hidden 0x0 top-level `WS_POPUP` window on the hook thread so
    // `WM_POWERBROADCAST`, `WM_TIMER`, and `WM_APP_REFRESH_HOOK_ORDER` reach `power_watcher_wndproc`.
    unsafe {
        let hmodule = GetModuleHandleW(None).ok()?;
        let hinstance = HINSTANCE(hmodule.0);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(power_watcher_wndproc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(POWER_WATCHER_CLASS_UTF16.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(POWER_WATCHER_CLASS_UTF16.as_ptr()),
            PCWSTR(POWER_WATCHER_CLASS_UTF16.as_ptr()),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
        .ok()
    }
}

fn reinstall_hook_on_power_resume() {
    THREAD_HOOK_STATE.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return;
        };
        let Some(state) = borrow.as_mut() else {
            return;
        };
        let now_ms = current_tick_ms();
        state.handler.on_power_resume();
        state
            .mod_tracker
            .reset_from_hardware(query_physical_modifiers());
        if let Some(old_hook) = state.hhook.take() {
            uninstall_keyboard_hook(old_hook);
        }
        match install_keyboard_hook(ll_keyboard_hook_proc) {
            Ok(new_hook) => {
                state.hhook = Some(new_hook);
                state.last_hook_tick_ms = now_ms;
                state.last_reinstall_tick_ms = now_ms;
                state.installed_flag.store(true, Ordering::Release);
                tracing::debug!("reinstalled Windows WH_KEYBOARD_LL hook after power resume");
            }
            Err(err) => {
                state.installed_flag.store(false, Ordering::Release);
                tracing::warn!(
                    error = %err,
                    "failed to reinstall Windows WH_KEYBOARD_LL hook after power resume"
                );
            }
        }
    });
}

/// Zero-gap LIFO top-of-chain re-anchor: installs `new_hook` BEFORE unhooking `old_hook` so no
/// keystroke is ever missed and any active summon-key `swallowed_vks` latch remains intact.
fn refresh_hook_order_if_cooled_down() {
    let now_ms = current_tick_ms();
    THREAD_HOOK_STATE.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return;
        };
        let Some(state) = borrow.as_mut() else {
            return;
        };
        if !should_refresh_hook_order(now_ms, state.last_reinstall_tick_ms) {
            return;
        }
        if let Ok(new_hook) = install_keyboard_hook(ll_keyboard_hook_proc) {
            let prev = state.hhook.replace(new_hook);
            state.last_reinstall_tick_ms = now_ms;
            state.installed_flag.store(true, Ordering::Release);
            if let Some(old_hook) = prev {
                uninstall_keyboard_hook(old_hook);
            }
        }
    });
}

/// Registers (or removes) raw keyboard input on the watcher window: WM_INPUT gives the silent-
/// unhook watchdog evidence of physical keys independent of `WH_KEYBOARD_LL`.
///
/// While this process has raw keyboard input registered, Windows skips the whole low-level
/// keyboard hook chain for a moment when one of its windows first takes the foreground (measured:
/// three consecutive keys never reached any `WH_KEYBOARD_LL` hook). A passive panel session hands
/// keys over across exactly such a switch, so the watch is suspended for the session; the hook is
/// re-anchored at every summon anyway.
fn set_raw_keyboard_watch(hwnd: HWND, on: bool) {
    let rid = RAWINPUTDEVICE {
        usUsagePage: HID_USAGE_PAGE_GENERIC,
        usUsage: HID_USAGE_GENERIC_KEYBOARD,
        dwFlags: if on { RIDEV_INPUTSINK } else { RIDEV_REMOVE },
        hwndTarget: if on { hwnd } else { HWND::default() },
    };
    // SAFETY: `rid` is a valid RAWINPUTDEVICE for the generic keyboard usage page; failure is
    // non-fatal (the watchdog simply lacks raw-input evidence).
    let _ = unsafe { RegisterRawInputDevices(&[rid], size_of::<RAWINPUTDEVICE>() as u32) };
    THREAD_HOOK_STATE.with(|cell| {
        if let Ok(mut borrow) = cell.try_borrow_mut()
            && let Some(state) = borrow.as_mut()
        {
            state.raw_keyboard_since_hook_tick = false;
        }
    });
}

/// Suspends (`false`) or resumes (`true`) the raw keyboard watch from any thread.
pub(crate) fn set_raw_keyboard_watch_from_any_thread(on: bool) {
    let raw = RUNTIME_HOOK_CONTROL_HWND.load(Ordering::Acquire);
    if raw != 0 {
        let hwnd = HWND(raw as *mut core::ffi::c_void);
        // SAFETY: `PostMessageW` is thread-safe and ignores a destroyed window.
        unsafe {
            let _ = PostMessageW(
                Some(hwnd),
                WM_APP_RAW_KEYBOARD_WATCH,
                WPARAM(usize::from(on)),
                LPARAM(0),
            );
        }
    }
}

/// Returns `true` when a `WM_INPUT` packet describes a physical keyboard event (not mouse/HID
/// noise, not an injected `SendInput` event whose `hDevice` is null, and not the 0xFF overrun
/// sentinel make code).
pub(crate) const fn is_physical_keyboard_raw_input(
    raw_type: u32,
    device_is_null: bool,
    make_code: u16,
    vkey: u16,
) -> bool {
    const KEYBOARD_OVERRUN_MAKE_CODE: u16 = 0xFF;
    raw_type == RIM_TYPEKEYBOARD.0
        && !device_is_null
        && vkey != 0
        && make_code != KEYBOARD_OVERRUN_MAKE_CODE
}

/// Handles `WM_INPUT` on the watcher window: records physical keyboard activity independent of
/// the low-level hook so the watchdog can tell a live-but-idle hook from a silently removed one.
unsafe fn handle_raw_keyboard_input(lparam: LPARAM) -> bool {
    let mut raw = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    // SAFETY: `raw` is a valid writable RAWINPUT buffer of `size` bytes and `lparam` is the
    // HRAWINPUT handle supplied by WM_INPUT.
    let read = unsafe {
        GetRawInputData(
            HRAWINPUT(lparam.0 as *mut core::ffi::c_void),
            RID_INPUT,
            Some((&mut raw as *mut RAWINPUT).cast::<core::ffi::c_void>()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    let min_bytes =
        (size_of::<RAWINPUTHEADER>() + size_of::<windows::Win32::UI::Input::RAWKEYBOARD>()) as u32;
    if read == u32::MAX || read < min_bytes || raw.header.dwType != RIM_TYPEKEYBOARD.0 {
        return false;
    }
    let device_is_null = raw.header.hDevice.0.is_null();
    // SAFETY: `raw.header.dwType == RIM_TYPEKEYBOARD.0` and `read >= min_bytes` guarantee that
    // the `keyboard` union variant is initialized.
    let (make_code, vkey) = unsafe { (raw.data.keyboard.MakeCode, raw.data.keyboard.VKey) };
    is_physical_keyboard_raw_input(raw.header.dwType, device_is_null, make_code, vkey)
}

fn check_silent_unhook_watchdog() {
    let now_ms = current_tick_ms();
    THREAD_HOOK_STATE.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return;
        };
        let Some(state) = borrow.as_mut() else {
            return;
        };
        let raw_evidence = if state.raw_keyboard_since_hook_tick {
            state.last_raw_keyboard_tick_ms
        } else {
            0
        };
        if !should_reinstall_silently_unhooked(
            raw_evidence,
            now_ms,
            state.last_hook_tick_ms,
            state.last_reinstall_tick_ms,
        ) {
            // Consume stale evidence so a key already served by the hook does not accumulate.
            state.raw_keyboard_since_hook_tick = false;
            return;
        }
        state.raw_keyboard_since_hook_tick = false;
        state.handler.on_power_resume();
        state
            .mod_tracker
            .reset_from_hardware(query_physical_modifiers());
        if let Some(old_hook) = state.hhook.take() {
            uninstall_keyboard_hook(old_hook);
        }
        match install_keyboard_hook(ll_keyboard_hook_proc) {
            Ok(new_hook) => {
                state.hhook = Some(new_hook);
                state.last_hook_tick_ms = now_ms;
                state.last_reinstall_tick_ms = now_ms;
                state.installed_flag.store(true, Ordering::Release);
                tracing::warn!(
                    "reinstalled Windows WH_KEYBOARD_LL hook after silent OS unhook detection"
                );
            }
            Err(err) => {
                state.installed_flag.store(false, Ordering::Release);
                tracing::warn!(
                    error = %err,
                    "failed to reinstall silently unhooked Windows WH_KEYBOARD_LL"
                );
            }
        }
    });
}

unsafe extern "system" fn power_watcher_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if is_power_resume_event(msg, wparam.0) {
        reinstall_hook_on_power_resume();
    } else if msg == WM_TIMER && wparam.0 == WATCHDOG_TIMER_ID {
        check_silent_unhook_watchdog();
    } else if msg == WM_INPUT {
        // SAFETY: WM_INPUT lparam is the HRAWINPUT handle owned by the message.
        if unsafe { handle_raw_keyboard_input(lparam) } {
            let now_ms = current_tick_ms();
            THREAD_HOOK_STATE.with(|cell| {
                if let Ok(mut borrow) = cell.try_borrow_mut()
                    && let Some(state) = borrow.as_mut()
                {
                    state.last_raw_keyboard_tick_ms = now_ms;
                    state.raw_keyboard_since_hook_tick = true;
                }
            });
        }
        return LRESULT(0);
    } else if msg == WM_APP_REFRESH_HOOK_ORDER {
        refresh_hook_order_if_cooled_down();
        return LRESULT(0);
    } else if msg == WM_APP_RAW_KEYBOARD_WATCH {
        set_raw_keyboard_watch(hwnd, wparam.0 != 0);
        return LRESULT(0);
    } else if msg == handoff::WM_APP_HANDOFF_DRAIN {
        match handoff::drain(wparam.0, lparam.0 as usize) {
            handoff::HandoffOutcome::None => {}
            handoff::HandoffOutcome::Settled => {
                with_hook_handler(|handler| handler.on_text_handoff_settled());
            }
            handoff::HandoffOutcome::Released(held) => {
                with_hook_handler(|handler| handler.on_text_handoff_released(&held));
            }
        }
        return LRESULT(0);
    } else if msg == handoff::WM_APP_HANDOFF_ABORT {
        if let Some(held) = handoff::abort_pending(wparam.0) {
            with_hook_handler(|handler| handler.on_text_handoff_released(&held));
        }
        return LRESULT(0);
    } else if msg == handoff::WM_APP_HANDOFF_RESET {
        handoff::sync_session();
        return LRESULT(0);
    } else if msg == handoff::WM_APP_HANDOFF_TYPED_KEY {
        if handoff::sync_session() != lparam.0 as usize {
            return LRESULT(0);
        }
        let keys = handoff::typed_key_sequence(wparam.0, u32::from(VK_LSHIFT.0), LSHIFT_SCAN_CODE);
        let session = lparam.0 as usize;
        if handoff::begin(&keys, None) {
            handoff::request_editor_paint();
        } else {
            // Return only the unsubmitted suffix, in order, with a single settlement.
            let mut held = handoff::abort();
            held.extend(keys);
            if handoff::sync_session() == session {
                with_hook_handler(|handler| handler.on_text_handoff_released(&held));
            }
        }
        return LRESULT(0);
    } else if msg == WM_TIMER && wparam.0 == handoff::HANDOFF_LIVENESS_TIMER_ID {
        match handoff::on_liveness_timeout() {
            handoff::HandoffOutcome::None => {}
            handoff::HandoffOutcome::Settled => {
                with_hook_handler(|handler| handler.on_text_handoff_settled());
            }
            handoff::HandoffOutcome::Released(held) => {
                with_hook_handler(|handler| handler.on_text_handoff_released(&held));
            }
        }
        return LRESULT(0);
    }
    // SAFETY: Delegates default message handling to `DefWindowProcW`.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn run_message_loop() {
    let mut msg = MSG::default();
    loop {
        // SAFETY: `GetMessageW` blocks until a message or `WM_QUIT` arrives for this thread.
        let res = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if res.0 <= 0 {
            break;
        }
        // SAFETY: Dispatches window messages to our hidden `WndProc`.
        unsafe {
            let _ = DispatchMessageW(&msg);
        }
    }
}

/// Key event fields the hook callback needs from one `KBDLLHOOKSTRUCT`.
#[derive(Debug, Clone, Copy)]
struct HookPacket {
    vk: u32,
    scan: u32,
    extended: bool,
    is_key_down: bool,
    extra_info: usize,
    injection: KeyInjectionKind,
}

const LSHIFT_SCAN_CODE: u32 = 0x2A;

fn with_hook_handler(f: impl FnOnce(&mut dyn LowLevelKeyHandler)) {
    THREAD_HOOK_STATE.with(|cell| {
        if let Ok(mut borrow) = cell.try_borrow_mut()
            && let Some(state) = borrow.as_mut()
        {
            f(state.handler.as_mut());
        }
    });
}

fn parse_raw_hook_packet(wparam: WPARAM, lparam: LPARAM) -> Option<HookPacket> {
    let msg = wparam.0 as u32;
    let is_key_down = match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return None,
    };
    if lparam.0 == 0 {
        return None;
    }
    // SAFETY: For `WH_KEYBOARD_LL` with `nCode == HC_ACTION`, Windows guarantees `lparam`
    // points to a valid `KBDLLHOOKSTRUCT` for the duration of the hook callback.
    let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    Some(HookPacket {
        vk: kb.vkCode,
        scan: kb.scanCode,
        extended: (kb.flags.0 & LLKHF_EXTENDED.0) != 0,
        is_key_down,
        extra_info: kb.dwExtraInfo,
        injection: classify_hook_injection(kb.flags.0, kb.dwExtraInfo),
    })
}

pub(crate) use super::kbd_hook_release::watch_hotkey_release;

pub(crate) fn query_physical_modifiers() -> HotkeyModifiers {
    HotkeyModifiers {
        ctrl: is_vk_down(i32::from(VK_CONTROL.0)),
        alt: is_vk_down(i32::from(VK_MENU.0)),
        shift: is_vk_down(i32::from(VK_SHIFT.0)),
        meta: is_vk_down(i32::from(VK_LWIN.0)) || is_vk_down(i32::from(VK_RWIN.0)),
    }
}

unsafe extern "system" fn ll_keyboard_hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code == HC_ACTION as i32
        && let Some(packet) = parse_raw_hook_packet(wparam, lparam)
    {
        if packet.injection.is_self_synthesized() && handoff::is_replay_tag(packet.extra_info) {
            if handoff::on_replayed_key(packet.extra_info) {
                with_hook_handler(|handler| handler.on_text_handoff_settled());
            }
        } else if !packet.injection.is_self_synthesized() {
            let held = HeldKey {
                vk: packet.vk,
                scan: packet.scan,
                extended: packet.extended,
                key_up: !packet.is_key_down,
            };
            let hw_mods = query_physical_modifiers();
            if !packet.is_key_down {
                super::kbd_hook_release::maybe_notify_hotkey_release(packet.vk, hw_mods);
            }
            let now_ms = current_tick_ms();
            let action = THREAD_HOOK_STATE.with(|cell| {
                let Ok(mut borrow) = cell.try_borrow_mut() else {
                    return None;
                };
                let state = borrow.as_mut()?;
                state.last_hook_tick_ms = now_ms;
                let logical_mods = state.mod_tracker.observe_key(
                    packet.vk,
                    packet.is_key_down,
                    packet.injection,
                    hw_mods,
                );
                // Keys held for a text hand-off keep their order; nothing else may see them.
                match handoff::route_real_key(held) {
                    handoff::GateRoute::Hold => {
                        return Some(LowLevelHookAction {
                            suppress: true,
                            send_win_mask: false,
                            text_handoff: None,
                        });
                    }
                    handoff::GateRoute::OverflowPass => {
                        return None;
                    }
                    handoff::GateRoute::Pass => {}
                }
                Some(state.handler.on_key(RawKeyInput {
                    vk: packet.vk,
                    is_key_down: packet.is_key_down,
                    injection: packet.injection,
                    logical_mods,
                }))
            });

            if let Some(act) = action {
                if let Some(request) = act.text_handoff {
                    let armed = handoff::begin(&[held], request.wanted);
                    with_hook_handler(|handler| handler.on_text_handoff_started());
                    if !armed {
                        with_hook_handler(|handler| handler.on_text_handoff_released(&[held]));
                    }
                    return LRESULT(1);
                }
                if act.send_win_mask {
                    schedule_win_menu_mask();
                }
                if act.suppress {
                    return LRESULT(1);
                }
            }
        }
    }
    // SAFETY: Forwarding unhandled hook events to `CallNextHookEx` is required by Win32.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

const HOTKEY_PUMP_CLASS_UTF16: &[u16] = &[
    b'C' as u16,
    b'l' as u16,
    b'i' as u16,
    b'p' as u16,
    b'b' as u16,
    b'o' as u16,
    b'a' as u16,
    b'r' as u16,
    b'd' as u16,
    b'X' as u16,
    b'H' as u16,
    b'k' as u16,
    b'P' as u16,
    b'u' as u16,
    b'm' as u16,
    b'p' as u16,
    0,
];

pub(crate) trait PowerResumePumpState {
    fn on_power_resume(&mut self);
    fn teardown(&mut self);
}

thread_local! {
    static THREAD_PUMP_STATE: RefCell<Option<Box<dyn PowerResumePumpState>>> =
        const { RefCell::new(None) };
}

unsafe extern "system" fn hotkey_pump_power_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if is_power_resume_event(msg, wparam.0) {
        THREAD_PUMP_STATE.with(|cell| {
            if let Ok(mut borrow) = cell.try_borrow_mut()
                && let Some(state) = borrow.as_mut()
            {
                state.on_power_resume();
            }
        });
    }
    // SAFETY: Delegates default message processing to `DefWindowProcW`.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_hotkey_pump_power_window() -> Option<HWND> {
    // SAFETY: Creates a 0x0 top-level `WS_EX_TOOLWINDOW | WS_POPUP` window on the pump thread.
    unsafe {
        let hmodule = GetModuleHandleW(None).ok()?;
        let hinstance = HINSTANCE(hmodule.0);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(hotkey_pump_power_wndproc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(HOTKEY_PUMP_CLASS_UTF16.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            PCWSTR(HOTKEY_PUMP_CLASS_UTF16.as_ptr()),
            PCWSTR(HOTKEY_PUMP_CLASS_UTF16.as_ptr()),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
        .ok()
    }
}

/// Dedicated Win32 message-pump worker hosting thread-affine `RegisterHotKey` registrations
/// alongside immediate zero-latency wakeup signaling on `WM_HOTKEY`.
pub(crate) struct PowerAwareMessagePump {
    thread_id: u32,
    join_handle: Option<JoinHandle<()>>,
}

impl PowerAwareMessagePump {
    pub(crate) fn start<T, F>(
        thread_name: &str,
        init_on_thread: F,
    ) -> Result<(Self, T), PlatformError>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<(Box<dyn PowerResumePumpState>, T), PlatformError> + Send + 'static,
    {
        ensure_passive_wake_relay();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(u32, T), PlatformError>>(1);
        let label = thread_name.to_owned();

        let handle = thread::Builder::new()
            .name(label.clone())
            .spawn(move || {
                ensure_message_queue();
                let (state, meta) = match init_on_thread() {
                    Ok(pair) => pair,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                let power_hwnd = create_hotkey_pump_power_window();
                THREAD_PUMP_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(state);
                });

                // SAFETY: `GetCurrentThreadId` has no preconditions.
                let tid = unsafe { GetCurrentThreadId() };
                let _ = ready_tx.send(Ok((tid, meta)));

                let mut msg = MSG::default();
                loop {
                    // SAFETY: `None` pumps all thread messages (`WM_HOTKEY` and `WM_POWERBROADCAST`).
                    let res = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                    if res.0 <= 0 {
                        break;
                    }
                    let is_wm_hotkey = msg.message == WM_HOTKEY;
                    // SAFETY: Translates and dispatches window messages to their target `WndProc`.
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    if is_wm_hotkey {
                        signal_passive_wake_lock_free();
                    }
                }

                if let Some(hwnd) = power_hwnd {
                    // SAFETY: `hwnd` was created on this pump thread.
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                if let Some(mut state) = THREAD_PUMP_STATE.with(|cell| cell.borrow_mut().take()) {
                    state.teardown();
                }
            })
            .map_err(|err| PlatformError::hotkey(format!("spawn {label} thread failed: {err}")))?;

        match ready_rx.recv() {
            Ok(Ok((thread_id, meta))) => Ok((
                Self {
                    thread_id,
                    join_handle: Some(handle),
                },
                meta,
            )),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(PlatformError::hotkey(format!(
                    "{thread_name} thread exited before init"
                )))
            }
        }
    }
}

impl Drop for PowerAwareMessagePump {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            // SAFETY: `self.thread_id` belongs to our live message-pump worker thread.
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            self.thread_id = 0;
        }
        if let Some(handle) = self.join_handle.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

#[path = "kbd_hook_inject.rs"]
mod inject;
#[cfg(test)]
use inject::recovery_inputs_after_partial_send;
#[cfg(test)]
use inject::{build_key_tap_inputs, build_paste_inputs_for_state, build_win_menu_mask_inputs};
use inject::{ensure_win_menu_mask_worker, schedule_win_menu_mask};
pub(crate) use inject::{sample_held_modifier_keys, send_native_key_tap, send_native_paste_chord};

#[path = "kbd_hook_handoff.rs"]
mod handoff;
pub(crate) use handoff::{
    check_panel_text_ready, request_abort as request_text_handoff_abort,
    request_reset as request_text_handoff_reset, request_typed_key_handoff, waiting_for_panel,
};

#[path = "kbd_hook_keymap.rs"]
mod kbd_hook_keymap;
#[cfg(test)]
pub(crate) use kbd_hook_keymap::VK_DELETE_U32;
pub(crate) use kbd_hook_keymap::{
    VK_ESCAPE_U32, VK_F1_U32, VK_F12_U32, format_canonical_hotkey, is_modifier_vk,
    is_text_candidate_vk, vk_to_canonical_key, vk_to_panel_key,
};

#[cfg(test)]
#[path = "kbd_hook_tests.rs"]
mod send_input_tests;
