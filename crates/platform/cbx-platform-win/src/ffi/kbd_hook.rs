//! Win32 `WH_KEYBOARD_LL` worker thread message pump, Start-menu mask key synthesis,
//! low-level virtual-key canonicalization, power-resume hook reinstallation, and
//! deterministic `UnhookWindowsHookEx` teardown.

use std::cell::RefCell;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};

use cbx_model::{PassivePanelKeyEvent, PlatformError, SimulatedKey};
use cbx_platform_shared::{HotkeyModifiers, PassiveOverlayWakeupCallback, PasteShortcut};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThreadId, INFINITE, SetEvent, WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetLastInputInfo, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_KEYUP, LASTINPUTINFO, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU,
    VK_RETURN, VK_RWIN, VK_SHIFT, VK_TAB, VK_V,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, KillTimer, MSG, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, RegisterClassW, SetTimer, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WINDOW_EX_STYLE, WM_KEYDOWN, WM_KEYUP, WM_QUIT,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::PCWSTR;

use crate::ffi::win32_hwnd::{OwnedHandle, is_vk_down};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetTickCount64() -> u64;
}

fn current_tick_ms() -> u64 {
    // SAFETY: `GetTickCount64` is a thread-safe kernel monotonic millisecond counter.
    unsafe { GetTickCount64() }
}

const WATCHDOG_TIMER_ID: usize = 0xCB01;
const WATCHDOG_TIMER_INTERVAL_MS: u32 = 15_000;
const SILENT_UNHOOK_STALE_THRESHOLD_MS: u64 = 2_000;
const SILENT_UNHOOK_REINSTALL_COOLDOWN_MS: u64 = 10_000;

/// Pure watchdog decision determining whether `WH_KEYBOARD_LL` was silently unhooked by Windows
/// after a `LowLevelHooksTimeout` (300ms) stall.
pub(crate) const fn should_reinstall_silently_unhooked(
    keyboard_physically_active: bool,
    now_tick_ms: u64,
    last_hook_tick_ms: u64,
    last_reinstall_tick_ms: u64,
) -> bool {
    if !keyboard_physically_active {
        return false;
    }
    let since_last_hook = now_tick_ms.saturating_sub(last_hook_tick_ms);
    let since_last_reinstall = now_tick_ms.saturating_sub(last_reinstall_tick_ms);
    since_last_hook >= SILENT_UNHOOK_STALE_THRESHOLD_MS
        && since_last_reinstall >= SILENT_UNHOOK_REINSTALL_COOLDOWN_MS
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
/// contention, zero heap allocation, and linearizable safety even during overlapping hook
/// rebind transitions and concurrent consumer drains/clears.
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

    /// Lock-free producer push callable safely inside `WH_KEYBOARD_LL` with zero allocation.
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
                // Queue is full; evict one oldest item via linearizable `pop` and retry.
                let _ = self.pop();
                pos = self.write_idx.load(Ordering::Relaxed);
            } else {
                pos = self.write_idx.load(Ordering::Relaxed);
            }
        }
    }

    /// Lock-free consumer pop returning the oldest queued event, if any.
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

    /// Safely drains all currently queued events without breaking slot sequence invariants.
    pub(crate) fn clear(&self) {
        for _ in 0..PASSIVE_RING_CAPACITY {
            if self.pop().is_none() {
                break;
            }
        }
    }
}

static PASSIVE_WAKE_CALLBACK: Mutex<Option<PassiveOverlayWakeupCallback>> = Mutex::new(None);
static PASSIVE_WAKE_EVENT_RAW: AtomicUsize = AtomicUsize::new(0);
static PASSIVE_WAKE_THREAD_INIT: OnceLock<()> = OnceLock::new();

/// Ensures the background passive-overlay wakeup relay thread and its Win32 auto-reset event
/// exist before any `WH_KEYBOARD_LL` callback runs, so the hook proc never acquires locks or spawns.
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
                        .and_then(|slot| slot.clone());
                    if let Some(wake) = cb {
                        wake();
                    }
                }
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

/// Signals the passive-overlay wakeup relay from `WH_KEYBOARD_LL` with zero locks or allocations.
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

/// Tag placed in `KEYBDINPUT::dwExtraInfo` so our hook callback ignores our own mask keyup.
const CLIPBOARDX_MASK_EXTRA_INFO: usize = 0x4342_584D;
/// Unassigned virtual key used to suppress the Start menu after intercepting `Win+*`.
const VK_WIN_MASK: u16 = 0xE8;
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

/// Win32 power-management broadcast message ID (`WM_POWERBROADCAST`).
pub(crate) const WM_POWERBROADCAST_MSG: u32 = 0x0218;
/// System resumed from sleep/hibernation with user interaction (`PBT_APMRESUMESUSPEND`).
pub(crate) const PBT_APMRESUMESUSPEND_PARAM: usize = 0x0007;
/// System resumed automatically from sleep/hibernation (`PBT_APMRESUMEAUTOMATIC`).
pub(crate) const PBT_APMRESUMEAUTOMATIC_PARAM: usize = 0x0012;

/// Returns `true` when `(msg, wparam)` represents a Windows sleep/hibernate wake event that
/// requires reinstalling `WH_KEYBOARD_LL` and clearing any latched key state.
pub(crate) const fn is_power_resume_event(msg: u32, wparam: usize) -> bool {
    msg == WM_POWERBROADCAST_MSG
        && (wparam == PBT_APMRESUMESUSPEND_PARAM || wparam == PBT_APMRESUMEAUTOMATIC_PARAM)
}

/// Normalized keyboard event extracted from a `WH_KEYBOARD_LL` `KBDLLHOOKSTRUCT` notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawKeyInput {
    pub(crate) vk: u32,
    pub(crate) is_key_down: bool,
    pub(crate) is_injected_self: bool,
    pub(crate) physical_mods: HotkeyModifiers,
}

/// Immediate disposition returned to the `WH_KEYBOARD_LL` callback after evaluating [`RawKeyInput`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LowLevelHookAction {
    pub(crate) suppress: bool,
    pub(crate) send_win_mask: bool,
}

/// Per-thread state handler invoked synchronously inside the dedicated `WH_KEYBOARD_LL` thread.
pub(crate) trait LowLevelKeyHandler: Send + 'static {
    fn on_key(&mut self, input: RawKeyInput) -> LowLevelHookAction;
    fn on_power_resume(&mut self) {}
}

struct HookThreadState {
    handler: Box<dyn LowLevelKeyHandler>,
    hhook: Option<HHOOK>,
    installed_flag: Arc<AtomicBool>,
    last_hook_tick_ms: u64,
    last_reinstall_tick_ms: u64,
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
        // Pre-spawn auxiliary workers before entering `WH_KEYBOARD_LL` so callbacks never spawn.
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
                THREAD_HOOK_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(HookThreadState {
                        handler,
                        hhook: None,
                        installed_flag: Arc::clone(&worker_installed),
                        last_hook_tick_ms: now_ms,
                        last_reinstall_tick_ms: now_ms,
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
                            // SAFETY: Schedules a 15-second low-frequency silent-unhook watchdog
                            // timer on `hwnd` owned by this thread.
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

                        if let Some(hwnd) = power_hwnd {
                            // SAFETY: `hwnd` was created on this thread by `create_power_watcher_window`.
                            unsafe {
                                let _ = KillTimer(Some(hwnd), WATCHDOG_TIMER_ID);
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
            .map_err(|err| PlatformError::Hotkey(format!("spawn {label} thread failed: {err}")))?;

        let thread_id = ready_rx
            .recv()
            .map_err(|_| PlatformError::Hotkey(format!("{thread_name} thread exited before init")))?
            .map_err(PlatformError::Hotkey)?;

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
        // message queue was created via `PeekMessageW`. Posting `WM_QUIT` wakes `GetMessageW`
        // so the thread unhooks and exits cleanly.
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
    // SAFETY: `PeekMessageW` with `PM_NOREMOVE` forces Windows to materialize a thread message
    // queue before `ready_tx` publishes the thread ID for `PostThreadMessageW(WM_QUIT)`.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
}

fn install_keyboard_hook(
    proc: unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
) -> Result<HHOOK, String> {
    // SAFETY: `proc` is a valid `WH_KEYBOARD_LL` callback running on this thread's message loop.
    unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(proc), None, 0) }
        .map_err(|err| format!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {err}"))
}

fn uninstall_keyboard_hook(hhook: HHOOK) {
    // SAFETY: `hhook` was returned by `SetWindowsHookExW` on this thread and is unhooked once.
    unsafe {
        let _ = UnhookWindowsHookEx(hhook);
    }
}

fn create_power_watcher_window() -> Option<HWND> {
    // SAFETY: Registers a process-wide hidden window class once (idempotent if already
    // registered) and creates an invisible 0x0 top-level `WS_POPUP` window on the hook thread
    // so `WM_POWERBROADCAST` wake broadcasts reach `power_watcher_wndproc`.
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

fn is_any_keyboard_key_physically_down() -> bool {
    let mut lii = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `lii.cbSize` is initialized to `sizeof(LASTINPUTINFO)`.
    let has_recent_input = unsafe { GetLastInputInfo(&mut lii).as_bool() };
    if !has_recent_input {
        return false;
    }
    // Check physical state of common modifier and navigation keys so pure mouse movement never
    // triggers a false silent-unhook reinstall.
    [
        VK_CONTROL.0,
        VK_SHIFT.0,
        VK_MENU.0,
        VK_LWIN.0,
        VK_RWIN.0,
        VK_RETURN.0,
        VK_TAB.0,
        VK_V.0,
    ]
    .into_iter()
    .any(|vk| is_vk_down(i32::from(vk)))
}

fn check_silent_unhook_watchdog() {
    let keyboard_active = is_any_keyboard_key_physically_down();
    let now_ms = current_tick_ms();
    THREAD_HOOK_STATE.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return;
        };
        let Some(state) = borrow.as_mut() else {
            return;
        };
        if !should_reinstall_silently_unhooked(
            keyboard_active,
            now_ms,
            state.last_hook_tick_ms,
            state.last_reinstall_tick_ms,
        ) {
            return;
        }
        state.handler.on_power_resume();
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
        // SAFETY: Dispatches window messages (including `WM_POWERBROADCAST`) to our hidden `WndProc`.
        unsafe {
            let _ = DispatchMessageW(&msg);
        }
    }
}

fn parse_hook_input(wparam: WPARAM, lparam: LPARAM) -> Option<RawKeyInput> {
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
    let is_injected_self = kb.dwExtraInfo == CLIPBOARDX_MASK_EXTRA_INFO;
    let physical_mods = query_physical_modifiers();
    Some(RawKeyInput {
        vk: kb.vkCode,
        is_key_down,
        is_injected_self,
        physical_mods,
    })
}

fn query_physical_modifiers() -> HotkeyModifiers {
    HotkeyModifiers {
        ctrl: is_vk_down(i32::from(VK_CONTROL.0)),
        alt: is_vk_down(i32::from(VK_MENU.0)),
        shift: is_vk_down(i32::from(VK_SHIFT.0)),
        meta: is_vk_down(i32::from(VK_LWIN.0)) || is_vk_down(i32::from(VK_RWIN.0)),
    }
}

static MASK_TX: OnceLock<mpsc::SyncSender<()>> = OnceLock::new();

fn ensure_win_menu_mask_worker() -> &'static mpsc::SyncSender<()> {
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

fn schedule_win_menu_mask() {
    if let Some(tx) = MASK_TX.get() {
        let _ = tx.try_send(());
    }
}

fn build_win_menu_mask_inputs() -> [INPUT; 2] {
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

fn send_win_menu_mask() {
    let inputs = build_win_menu_mask_inputs();
    // SAFETY: `inputs` is a fully initialized paired `[KEYDOWN, KEYUP]` `INPUT_KEYBOARD` stack
    // array tagged with `CLIPBOARDX_MASK_EXTRA_INFO` so our hook passes it through while reliably
    // disarming Windows 11 Start-menu activation on `Win` key release.
    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

unsafe extern "system" fn ll_keyboard_hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code == HC_ACTION as i32
        && let Some(input) = parse_hook_input(wparam, lparam)
        && !input.is_injected_self
    {
        let now_ms = current_tick_ms();
        let action = THREAD_HOOK_STATE.with(|cell| {
            let Ok(mut borrow) = cell.try_borrow_mut() else {
                return None;
            };
            let state = borrow.as_mut()?;
            state.last_hook_tick_ms = now_ms;
            Some(state.handler.on_key(input))
        });

        if let Some(act) = action {
            if act.send_win_mask {
                schedule_win_menu_mask();
            }
            if act.suppress {
                return LRESULT(1);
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

/// Thread-affine state hosted inside [`PowerAwareMessagePump`] across `WM_HOTKEY` and
/// `WM_POWERBROADCAST` wake notifications.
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
    // SAFETY: Registers a hidden top-level window class (idempotent across calls) and creates
    // a 0x0 top-level `WS_EX_TOOLWINDOW | WS_POPUP` window (`hWndParent = None`) on the pump
    // thread so `WM_POWERBROADCAST` wake broadcasts reach `hotkey_pump_power_wndproc`.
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
/// alongside a top-level `WM_POWERBROADCAST` listener that rebinds slots after sleep/hibernate.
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
                    // SAFETY: Translates and dispatches window messages to their target `WndProc`.
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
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
            .map_err(|err| PlatformError::Hotkey(format!("spawn {label} thread failed: {err}")))?;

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
                Err(PlatformError::Hotkey(format!(
                    "{thread_name} thread exited before init"
                )))
            }
        }
    }
}

impl Drop for PowerAwareMessagePump {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            // SAFETY: `self.thread_id` belongs to our live message-pump worker thread whose
            // queue was materialized via `PeekMessageW` before publishing `thread_id`.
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

const VK_BACK_U32: u32 = 0x08;
const VK_TAB_U32: u32 = 0x09;
const VK_RETURN_U32: u32 = 0x0D;
const VK_SHIFT_U32: u32 = 0x10;
const VK_CONTROL_U32: u32 = 0x11;
const VK_MENU_U32: u32 = 0x12;
const VK_CAPITAL_U32: u32 = 0x14;
pub(crate) const VK_ESCAPE_U32: u32 = 0x1B;
const VK_SPACE_U32: u32 = 0x20;
const VK_PRIOR_U32: u32 = 0x21;
const VK_NEXT_U32: u32 = 0x22;
const VK_END_U32: u32 = 0x23;
const VK_HOME_U32: u32 = 0x24;
const VK_LEFT_U32: u32 = 0x25;
const VK_UP_U32: u32 = 0x26;
const VK_RIGHT_U32: u32 = 0x27;
const VK_DOWN_U32: u32 = 0x28;
const VK_INSERT_U32: u32 = 0x2D;
pub(crate) const VK_DELETE_U32: u32 = 0x2E;
const VK_LWIN_U32: u32 = 0x5B;
const VK_RWIN_U32: u32 = 0x5C;
pub(crate) const VK_F1_U32: u32 = 0x70;
pub(crate) const VK_F12_U32: u32 = 0x7B;
const VK_LSHIFT_U32: u32 = 0xA0;
const VK_RSHIFT_U32: u32 = 0xA1;
const VK_LCONTROL_U32: u32 = 0xA2;
const VK_RCONTROL_U32: u32 = 0xA3;
const VK_LMENU_U32: u32 = 0xA4;
const VK_RMENU_U32: u32 = 0xA5;
const VK_OEM_1_U32: u32 = 0xBA;
const VK_OEM_PLUS_U32: u32 = 0xBB;
const VK_OEM_COMMA_U32: u32 = 0xBC;
const VK_OEM_MINUS_U32: u32 = 0xBD;
const VK_OEM_PERIOD_U32: u32 = 0xBE;
const VK_OEM_2_U32: u32 = 0xBF;
const VK_OEM_3_U32: u32 = 0xC0;
const VK_OEM_4_U32: u32 = 0xDB;
const VK_OEM_5_U32: u32 = 0xDC;
const VK_OEM_6_U32: u32 = 0xDD;
const VK_OEM_7_U32: u32 = 0xDE;

/// Returns `true` when `vk` is a Win32 modifier or toggle key rather than a trigger main key.
pub(crate) const fn is_modifier_vk(vk: u32) -> bool {
    matches!(
        vk,
        VK_SHIFT_U32
            | VK_CONTROL_U32
            | VK_MENU_U32
            | VK_CAPITAL_U32
            | VK_LWIN_U32
            | VK_RWIN_U32
            | VK_LSHIFT_U32
            | VK_RSHIFT_U32
            | VK_LCONTROL_U32
            | VK_RCONTROL_U32
            | VK_LMENU_U32
            | VK_RMENU_U32
    )
}

/// Formats active [`HotkeyModifiers`] and a canonical main-key label into a `Ctrl+Alt+...` spec.
pub(crate) fn format_canonical_hotkey(mods: HotkeyModifiers, canonical_key: &str) -> String {
    let mut parts = Vec::with_capacity(5);
    if mods.ctrl {
        parts.push("Ctrl");
    }
    if mods.alt {
        parts.push("Alt");
    }
    if mods.shift {
        parts.push("Shift");
    }
    if mods.meta {
        parts.push("Win");
    }
    parts.push(canonical_key);
    parts.join("+")
}

/// Maps a Win32 virtual-key code back into its canonical ClipboardX hotkey display token.
pub(crate) fn vk_to_canonical_key(vk: u32) -> Option<&'static str> {
    match vk {
        0x41 => Some("A"),
        0x42 => Some("B"),
        0x43 => Some("C"),
        0x44 => Some("D"),
        0x45 => Some("E"),
        0x46 => Some("F"),
        0x47 => Some("G"),
        0x48 => Some("H"),
        0x49 => Some("I"),
        0x4A => Some("J"),
        0x4B => Some("K"),
        0x4C => Some("L"),
        0x4D => Some("M"),
        0x4E => Some("N"),
        0x4F => Some("O"),
        0x50 => Some("P"),
        0x51 => Some("Q"),
        0x52 => Some("R"),
        0x53 => Some("S"),
        0x54 => Some("T"),
        0x55 => Some("U"),
        0x56 => Some("V"),
        0x57 => Some("W"),
        0x58 => Some("X"),
        0x59 => Some("Y"),
        0x5A => Some("Z"),
        0x30 => Some("0"),
        0x31 => Some("1"),
        0x32 => Some("2"),
        0x33 => Some("3"),
        0x34 => Some("4"),
        0x35 => Some("5"),
        0x36 => Some("6"),
        0x37 => Some("7"),
        0x38 => Some("8"),
        0x39 => Some("9"),
        0x70 => Some("F1"),
        0x71 => Some("F2"),
        0x72 => Some("F3"),
        0x73 => Some("F4"),
        0x74 => Some("F5"),
        0x75 => Some("F6"),
        0x76 => Some("F7"),
        0x77 => Some("F8"),
        0x78 => Some("F9"),
        0x79 => Some("F10"),
        0x7A => Some("F11"),
        0x7B => Some("F12"),
        VK_SPACE_U32 => Some("Space"),
        VK_TAB_U32 => Some("Tab"),
        VK_RETURN_U32 => Some("Enter"),
        VK_BACK_U32 => Some("Backspace"),
        VK_INSERT_U32 => Some("Insert"),
        VK_DELETE_U32 => Some("Delete"),
        VK_HOME_U32 => Some("Home"),
        VK_END_U32 => Some("End"),
        VK_PRIOR_U32 => Some("PageUp"),
        VK_NEXT_U32 => Some("PageDown"),
        VK_UP_U32 => Some("Up"),
        VK_DOWN_U32 => Some("Down"),
        VK_LEFT_U32 => Some("Left"),
        VK_RIGHT_U32 => Some("Right"),
        VK_OEM_5_U32 => Some("\\"),
        VK_OEM_3_U32 => Some("`"),
        VK_OEM_MINUS_U32 => Some("-"),
        VK_OEM_PLUS_U32 => Some("="),
        VK_OEM_4_U32 => Some("["),
        VK_OEM_6_U32 => Some("]"),
        VK_OEM_1_U32 => Some(";"),
        VK_OEM_7_U32 => Some("'"),
        VK_OEM_COMMA_U32 => Some(","),
        VK_OEM_PERIOD_U32 => Some("."),
        VK_OEM_2_U32 => Some("/"),
        _ => None,
    }
}

/// Maps a Win32 virtual-key code into a normalized panel key token suitable for
/// [`cbx_model::classify_passive_overlay_key`], including `Escape`.
pub(crate) fn vk_to_panel_key(vk: u32) -> Option<&'static str> {
    if vk == VK_ESCAPE_U32 {
        Some("Escape")
    } else {
        vk_to_canonical_key(vk)
    }
}

fn make_keyboard_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if key_up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                // Tag self-synthesized inputs so `WH_KEYBOARD_LL` never swallows our own KEYUPs
                // (e.g., `V up` or `Enter up`) while a recently intercepted hotkey VK is tracked.
                dwExtraInfo: CLIPBOARDX_MASK_EXTRA_INFO,
            },
        },
    }
}

fn build_ctrl_v_inputs() -> [INPUT; 4] {
    [
        make_keyboard_input(VK_CONTROL, false),
        make_keyboard_input(VK_V, false),
        make_keyboard_input(VK_V, true),
        make_keyboard_input(VK_CONTROL, true),
    ]
}

fn build_ctrl_shift_v_inputs() -> [INPUT; 6] {
    [
        make_keyboard_input(VK_CONTROL, false),
        make_keyboard_input(VK_SHIFT, false),
        make_keyboard_input(VK_V, false),
        make_keyboard_input(VK_V, true),
        make_keyboard_input(VK_SHIFT, true),
        make_keyboard_input(VK_CONTROL, true),
    ]
}

fn build_key_tap_inputs(key: SimulatedKey) -> [INPUT; 2] {
    let vk = match key {
        SimulatedKey::Tab => VK_TAB,
        SimulatedKey::Enter => VK_RETURN,
    };
    [
        make_keyboard_input(vk, false),
        make_keyboard_input(vk, true),
    ]
}

/// Synthesizes an atomic Win32 `Ctrl+V` or `Ctrl+Shift+V` paste chord via `SendInput`.
pub(crate) fn send_native_paste_chord(shortcut: PasteShortcut) -> Result<(), PlatformError> {
    match shortcut {
        PasteShortcut::PrimaryV => {
            let inputs = build_ctrl_v_inputs();
            // SAFETY: `inputs` is a fully initialized 4-element `INPUT_KEYBOARD` stack array whose
            // element size matches `size_of::<INPUT>()`; atomic injection guarantees paired keydown/keyup.
            let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
            if sent != inputs.len() as u32 {
                return Err(PlatformError::InputSimulation(format!(
                    "SendInput(Ctrl+V) injected {sent}/{} events",
                    inputs.len()
                )));
            }
            Ok(())
        }
        PasteShortcut::CtrlShiftV => {
            let inputs = build_ctrl_shift_v_inputs();
            // SAFETY: `inputs` is a fully initialized 6-element `INPUT_KEYBOARD` stack array whose
            // element size matches `size_of::<INPUT>()`; atomic injection guarantees paired keydown/keyup
            // in strict LIFO release order (V -> Shift -> Control).
            let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
            if sent != inputs.len() as u32 {
                return Err(PlatformError::InputSimulation(format!(
                    "SendInput(Ctrl+Shift+V) injected {sent}/{} events",
                    inputs.len()
                )));
            }
            Ok(())
        }
    }
}

/// Synthesizes an atomic Win32 `Tab` or `Enter` key tap via `SendInput`.
pub(crate) fn send_native_key_tap(key: SimulatedKey) -> Result<(), PlatformError> {
    let inputs = build_key_tap_inputs(key);
    // SAFETY: `inputs` is a fully initialized 2-element `INPUT_KEYBOARD` stack array whose
    // element size matches `size_of::<INPUT>()`; atomic injection guarantees paired keydown/keyup.
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        return Err(PlatformError::InputSimulation(format!(
            "SendInput({key:?}) injected {sent}/{} events",
            inputs.len()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod send_input_tests {
    use super::*;

    #[test]
    fn native_ctrl_v_input_batch_is_atomic_and_uses_vk_codes() {
        let inputs = build_ctrl_v_inputs();
        assert_eq!(inputs.len(), 4);
        // SAFETY: `build_ctrl_v_inputs` initializes all 4 entries as `INPUT_KEYBOARD` (`ki`).
        unsafe {
            for input in &inputs {
                assert_eq!(input.Anonymous.ki.dwExtraInfo, CLIPBOARDX_MASK_EXTRA_INFO);
            }
            assert_eq!(inputs[0].Anonymous.ki.wVk, VK_CONTROL);
            assert_eq!(inputs[0].Anonymous.ki.dwFlags, KEYBD_EVENT_FLAGS(0));
            assert_eq!(inputs[1].Anonymous.ki.wVk, VK_V);
            assert_eq!(inputs[1].Anonymous.ki.dwFlags, KEYBD_EVENT_FLAGS(0));
            assert_eq!(inputs[2].Anonymous.ki.wVk, VK_V);
            assert_eq!(inputs[2].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
            assert_eq!(inputs[3].Anonymous.ki.wVk, VK_CONTROL);
            assert_eq!(inputs[3].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
        }
    }

    #[test]
    fn native_ctrl_shift_v_input_batch_releases_modifiers_in_reverse_order() {
        let inputs = build_ctrl_shift_v_inputs();
        assert_eq!(inputs.len(), 6);
        // SAFETY: `build_ctrl_shift_v_inputs` initializes all 6 entries as `INPUT_KEYBOARD` (`ki`).
        unsafe {
            assert_eq!(inputs[0].Anonymous.ki.wVk, VK_CONTROL);
            assert_eq!(inputs[0].Anonymous.ki.dwFlags, KEYBD_EVENT_FLAGS(0));
            assert_eq!(inputs[1].Anonymous.ki.wVk, VK_SHIFT);
            assert_eq!(inputs[1].Anonymous.ki.dwFlags, KEYBD_EVENT_FLAGS(0));
            assert_eq!(inputs[2].Anonymous.ki.wVk, VK_V);
            assert_eq!(inputs[2].Anonymous.ki.dwFlags, KEYBD_EVENT_FLAGS(0));
            assert_eq!(inputs[3].Anonymous.ki.wVk, VK_V);
            assert_eq!(inputs[3].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
            assert_eq!(inputs[4].Anonymous.ki.wVk, VK_SHIFT);
            assert_eq!(inputs[4].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
            assert_eq!(inputs[5].Anonymous.ki.wVk, VK_CONTROL);
            assert_eq!(inputs[5].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
        }
    }

    #[test]
    fn native_key_tap_input_batch_is_atomic_for_tab_and_enter() {
        for (key, expected_vk) in [
            (SimulatedKey::Tab, VK_TAB),
            (SimulatedKey::Enter, VK_RETURN),
        ] {
            let inputs = build_key_tap_inputs(key);
            assert_eq!(inputs.len(), 2);
            // SAFETY: `build_key_tap_inputs` initializes both entries as `INPUT_KEYBOARD` (`ki`).
            unsafe {
                assert_eq!(
                    inputs[0].Anonymous.ki.dwExtraInfo,
                    CLIPBOARDX_MASK_EXTRA_INFO
                );
                assert_eq!(
                    inputs[1].Anonymous.ki.dwExtraInfo,
                    CLIPBOARDX_MASK_EXTRA_INFO
                );
                assert_eq!(inputs[0].Anonymous.ki.wVk, expected_vk);
                assert_eq!(inputs[0].Anonymous.ki.dwFlags, KEYBD_EVENT_FLAGS(0));
                assert_eq!(inputs[1].Anonymous.ki.wVk, expected_vk);
                assert_eq!(inputs[1].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
            }
        }
    }

    #[test]
    fn win_menu_mask_synthesizes_paired_keydown_and_keyup_with_self_tag() {
        let inputs = build_win_menu_mask_inputs();
        assert_eq!(inputs.len(), 2);
        // SAFETY: `build_win_menu_mask_inputs` initializes both entries as `INPUT_KEYBOARD` (`ki`).
        unsafe {
            assert_eq!(inputs[0].Anonymous.ki.wVk, VIRTUAL_KEY(VK_WIN_MASK));
            assert_eq!(inputs[0].Anonymous.ki.dwFlags, KEYBD_EVENT_FLAGS(0));
            assert_eq!(
                inputs[0].Anonymous.ki.dwExtraInfo,
                CLIPBOARDX_MASK_EXTRA_INFO
            );
            assert_eq!(inputs[1].Anonymous.ki.wVk, VIRTUAL_KEY(VK_WIN_MASK));
            assert_eq!(inputs[1].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
            assert_eq!(
                inputs[1].Anonymous.ki.dwExtraInfo,
                CLIPBOARDX_MASK_EXTRA_INFO
            );
        }
    }

    #[test]
    fn property_lock_free_passive_key_ring_roundtrips_fifo_and_handles_overflow_without_blocking() {
        let ring = LockFreePassiveKeyRing::new();
        assert_eq!(ring.pop(), None);

        let sample = [
            PassivePanelKeyEvent::Action(cbx_model::ShortcutAction::SelectNext),
            PassivePanelKeyEvent::Action(cbx_model::ShortcutAction::QuickPasteIndex(3)),
            PassivePanelKeyEvent::TypeToSearch('a'),
            PassivePanelKeyEvent::TypeToSearch('中'),
        ];
        for ev in sample {
            ring.push(ev);
        }
        for expected in sample {
            assert_eq!(ring.pop(), Some(expected));
        }
        assert_eq!(ring.pop(), None);

        // Overfilling past 64 slots drops oldest entries without panicking or losing recent events.
        for i in 0..80u32 {
            let ch = char::from_u32(('a' as u32) + (i % 26)).unwrap_or('x');
            ring.push(PassivePanelKeyEvent::TypeToSearch(ch));
        }
        let mut drained = 0usize;
        while ring.pop().is_some() {
            drained += 1;
        }
        assert!(drained > 0 && drained <= PASSIVE_RING_CAPACITY);
    }

    #[test]
    fn property_lock_free_passive_key_ring_mpmc_concurrent_push_pop_clear_never_corrupts() {
        let ring = Arc::new(LockFreePassiveKeyRing::new());
        let done = Arc::new(AtomicBool::new(false));
        let mut producers = Vec::new();
        for tid in 0..4u32 {
            let r = Arc::clone(&ring);
            producers.push(thread::spawn(move || {
                for step in 0..400u32 {
                    let ch = char::from_u32(('a' as u32) + ((tid + step) % 26)).unwrap_or('a');
                    r.push(PassivePanelKeyEvent::TypeToSearch(ch));
                }
            }));
        }
        let r_clear = Arc::clone(&ring);
        let d_clear = Arc::clone(&done);
        let clearer = thread::spawn(move || {
            while !d_clear.load(Ordering::Acquire) {
                r_clear.clear();
                thread::yield_now();
            }
        });
        let r_cons = Arc::clone(&ring);
        let d_cons = Arc::clone(&done);
        let consumer = thread::spawn(move || {
            let mut valid = 0usize;
            while !d_cons.load(Ordering::Acquire) {
                if let Some(ev) = r_cons.pop() {
                    assert!(
                        matches!(ev, PassivePanelKeyEvent::TypeToSearch(c) if c.is_ascii_lowercase())
                    );
                    valid += 1;
                } else {
                    thread::yield_now();
                }
            }
            valid
        });
        for handle in producers {
            assert!(handle.join().is_ok());
        }
        done.store(true, Ordering::Release);
        assert!(clearer.join().is_ok());
        assert!(consumer.join().is_ok());
        ring.clear();
        assert_eq!(ring.pop(), None);
        ring.push(PassivePanelKeyEvent::TypeToSearch('z'));
        assert_eq!(ring.pop(), Some(PassivePanelKeyEvent::TypeToSearch('z')));
    }

    #[test]
    fn counterexample_silent_unhook_watchdog_requires_active_keyboard_stale_hook_and_cooldown() {
        // Pure mouse activity (`keyboard_physically_active == false`) must never trigger reinstall.
        assert!(!should_reinstall_silently_unhooked(false, 50_000, 1_000, 0));
        // Healthy hook updated recently must not reinstall.
        assert!(!should_reinstall_silently_unhooked(true, 50_000, 49_500, 0));
        // Cooldown protects against thrashing reinstall loops.
        assert!(!should_reinstall_silently_unhooked(
            true, 50_000, 40_000, 45_000
        ));
        // Keyboard physically pressed while hook callback stayed silent >2s triggers self-heal.
        assert!(should_reinstall_silently_unhooked(
            true, 50_000, 47_000, 30_000
        ));
    }
}
