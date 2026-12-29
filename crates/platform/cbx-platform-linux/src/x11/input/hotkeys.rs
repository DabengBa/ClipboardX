//! One passive-grab connection per subscription. Closing the control socket wakes
//! the worker without polling timers or a process-wide event relay.
use std::{
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, Mutex, atomic::AtomicU64},
    thread::{self, JoinHandle},
};

use cbx_domain::{HotkeyEventKind, PlatformError};
use cbx_platform_shared::{
    CanonicalKey, GlobalHotkeyDispatchSlot, GlobalHotkeySlots, HotkeyDispatchGenerationGuard,
    HotkeyRegistrationIssueCallback, HotkeySubscription, input::TimedHotkey,
    plan_and_register_global_hotkeys, resolve_hotkey_event, x11_keysym_for_key,
};
use crossbeam_channel::Receiver;
use global_hotkey::hotkey::{HotKey, Modifiers};
use rustix::event::{PollFd, PollFlags, poll};
use x11rb::{
    connection::Connection,
    protocol::{
        Event, xkb,
        xproto::{ConnectionExt, GetKeyboardMappingReply, GrabMode, ModMask},
    },
    rust_connection::RustConnection,
};

type Wake = Arc<dyn Fn() + Send + Sync>;
static SLOT: GlobalHotkeyDispatchSlot = GlobalHotkeyDispatchSlot::new();
static ACTIVE: AtomicU64 = AtomicU64::new(0);
static NEXT: AtomicU64 = AtomicU64::new(1);

struct Subscription {
    stop: UnixStream,
    worker: Option<JoinHandle<()>>,
    events: Receiver<TimedHotkey>,
    wake: Arc<Mutex<Option<Wake>>>,
    guard: HotkeyDispatchGenerationGuard<'static>,
}

impl HotkeySubscription for Subscription {
    fn poll_event(&self) -> Option<TimedHotkey> {
        if !self.guard.is_current() {
            return None;
        }
        self.events.try_recv().ok()
    }

    fn set_wakeup_callback(&self, callback: Wake) -> bool {
        let Ok(mut slot) = self.wake.lock() else {
            return false;
        };
        *slot = Some(callback.clone());
        drop(slot);
        if !self.events.is_empty() && self.guard.is_current() {
            callback();
        }
        true
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(Shutdown::Both);
        if let Some(worker) = self.worker.take()
            && worker.thread().id() != thread::current().id()
            && worker.join().is_err()
        {
            tracing::warn!("X11 hotkey worker failed");
        }
    }
}

#[derive(Clone, Copy)]
struct Binding {
    key: u8,
    modifiers: ModMask,
    id: u32,
    pressed: bool,
}

fn mask(m: Modifiers) -> ModMask {
    let mut result = ModMask::default();
    for (flag, bit) in [
        (Modifiers::SHIFT, ModMask::SHIFT),
        (Modifiers::ALT, ModMask::M1),
        (Modifiers::CONTROL, ModMask::CONTROL),
        (Modifiers::META, ModMask::M4),
    ] {
        if m.contains(flag) {
            result |= bit;
        }
    }
    result
}

fn keycode(map: &GetKeyboardMappingReply, first: u8, hotkey: HotKey) -> Option<u8> {
    let key = CanonicalKey::parse(&hotkey.key.to_string())?;
    let sym = u32::try_from(x11_keysym_for_key(key)?).ok()?;
    let width = usize::from(map.keysyms_per_keycode);
    if width == 0 {
        return None;
    }
    let pos = map
        .keysyms
        .chunks(width)
        .position(|row| row.contains(&sym))?;
    first.checked_add(u8::try_from(pos).ok()?)
}

fn install(
    conn: &RustConnection,
    root: u32,
    bindings: &mut Vec<Binding>,
    key: u8,
    hk: HotKey,
) -> Result<(), String> {
    let modifiers = mask(hk.mods);
    if bindings
        .iter()
        .any(|b| b.key == key && b.modifiers == modifiers)
    {
        return Err("duplicate X11 key binding".into());
    }
    let locks = [
        ModMask::default(),
        ModMask::LOCK,
        ModMask::M2,
        ModMask::LOCK | ModMask::M2,
    ];
    for (index, extra) in locks.iter().enumerate() {
        let status = conn
            .grab_key(
                false,
                root,
                modifiers | *extra,
                key,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .map_err(|e| e.to_string())
            .and_then(|c| c.check().map_err(|e| e.to_string()));
        if let Err(err) = status {
            for acquired in &locks[..index] {
                conn.ungrab_key(key, root, modifiers | *acquired)
                    .map_err(|e| e.to_string())?
                    .check()
                    .map_err(|e| e.to_string())?;
            }
            return Err(err);
        }
    }
    bindings.push(Binding {
        key,
        modifiers,
        id: hk.id(),
        pressed: false,
    });
    Ok(())
}

fn transition(bindings: &mut [Binding], code: u8, state: u16, down: bool) -> Option<u32> {
    let relevant = u16::from(ModMask::SHIFT | ModMask::CONTROL | ModMask::M1 | ModMask::M4);
    if down && bindings.iter().any(|b| b.key == code && b.pressed) {
        return None;
    }
    let b = bindings.iter_mut().find(|b| {
        b.key == code
            && if down {
                state & relevant == u16::from(b.modifiers)
            } else {
                b.pressed
            }
    })?;
    b.pressed = down;
    Some(b.id)
}

fn listen(
    conn: RustConnection,
    stop: UnixStream,
    mut bindings: Vec<Binding>,
    mut deliver: impl FnMut(u32, bool),
) {
    let mut fds = [
        PollFd::new(conn.stream(), PollFlags::IN),
        PollFd::new(&stop, PollFlags::IN),
    ];
    loop {
        match conn.poll_for_event() {
            Ok(Some(event)) => {
                let (key, down) = match event {
                    Event::KeyPress(ev) => (ev, true),
                    Event::KeyRelease(ev) => (ev, false),
                    _ => continue,
                };
                if let Some(id) = transition(&mut bindings, key.detail, key.state.into(), down) {
                    deliver(id, down);
                }
            }
            Err(_) => break,
            Ok(None) => match poll(&mut fds, None) {
                Err(rustix::io::Errno::INTR) => continue,
                Ok(_) if fds[1].revents().is_empty() && fds[0].revents() == PollFlags::IN => {
                    continue;
                }
                _ => break,
            },
        }
    }
}

fn setup_error(e: impl std::fmt::Display) -> PlatformError {
    PlatformError::hotkey(format!("X11 hotkey setup failed: {e}"))
}

pub(super) fn register_global_hotkeys(
    slots: &GlobalHotkeySlots,
    required_slot: Option<HotkeyEventKind>,
    on_issue: HotkeyRegistrationIssueCallback,
) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
    crate::ffi::x11::init_x11_threads_if_available();
    let (conn, screen) = RustConnection::connect(None).map_err(setup_error)?;
    let root = conn.setup().roots[screen].root;
    use xkb::ConnectionExt as _;
    let ext = conn
        .xkb_use_extension(1, 0)
        .map_err(setup_error)?
        .reply()
        .map_err(setup_error)?;
    if !ext.supported {
        return Err(setup_error("XKB unavailable"));
    }
    let repeat = xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT;
    let flags = conn
        .xkb_per_client_flags(
            xkb::ID::USE_CORE_KBD.into(),
            repeat,
            repeat,
            Default::default(),
            Default::default(),
            Default::default(),
        )
        .map_err(setup_error)?
        .reply()
        .map_err(setup_error)?;
    if !flags.value.contains(repeat) {
        return Err(setup_error("detectable repeat unavailable"));
    }
    let first = conn.setup().min_keycode;
    let count = conn
        .setup()
        .max_keycode
        .checked_sub(first)
        .and_then(|n| n.checked_add(1))
        .ok_or_else(|| setup_error("invalid key range"))?;
    let mapping = conn
        .get_keyboard_mapping(first, count)
        .map_err(setup_error)?
        .reply()
        .map_err(setup_error)?;
    let mut bindings = Vec::new();
    // On a required failure the private connection drops all its grabs.
    let plan = plan_and_register_global_hotkeys(
        slots,
        required_slot,
        false,
        &on_issue,
        |hk| {
            let code = keycode(&mapping, first, hk).ok_or("unmapped X11 key")?;
            install(&conn, root, &mut bindings, code, hk)
        },
        |_| {},
    )?;
    let (stop, rx) = UnixStream::pair().map_err(setup_error)?;
    let (tx, events) = crossbeam_channel::bounded(32);
    let wake = Arc::new(Mutex::new(None::<Wake>));
    let callback = Arc::clone(&wake);
    let worker = thread::Builder::new()
        .name("cbx-x11-hotkeys".into())
        .spawn(move || {
            let mut delivery = Delivery {
                tx,
                release_due: false,
            };
            listen(conn, rx, bindings, move |id, down| {
                let Some(kind) = resolve_hotkey_event(&plan.bindings, id) else {
                    return;
                };
                if delivery.send(kind, down)
                    && let Some(callback) = callback.lock().ok().and_then(|c| c.clone())
                {
                    callback();
                }
            });
        })
        .map_err(setup_error)?;
    let guard = HotkeyDispatchGenerationGuard::claim(&SLOT, &ACTIVE, &NEXT);
    Ok(Box::new(Subscription {
        stop,
        worker: Some(worker),
        events,
        wake,
        guard,
    }))
}

// A single producer reserves a matching release before admitting a toggle.
struct Delivery {
    tx: crossbeam_channel::Sender<TimedHotkey>,
    release_due: bool,
}

impl Delivery {
    fn send(&mut self, kind: HotkeyEventKind, down: bool) -> bool {
        use HotkeyEventKind::{TogglePanelPressed, TogglePanelReleased};
        let toggle = kind == TogglePanelPressed;
        let event = if !down {
            if !toggle || !self.release_due {
                return false;
            }
            TogglePanelReleased
        } else {
            if toggle && self.release_due {
                return false;
            }
            let reserve = usize::from(toggle || self.release_due);
            if self.tx.len() + reserve >= self.tx.capacity().unwrap_or(0) {
                return false;
            }
            kind
        };
        if self.tx.try_send(TimedHotkey::observed(event)).is_err() {
            return false;
        }
        if toggle {
            self.release_due = down;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use HotkeyEventKind::{AdvancePasteQueuePressed, TogglePanelPressed, TogglePanelReleased};
    use cbx_platform_shared::parse_hotkey;

    #[test]
    fn lock_masks_repeat_and_reordered_modifier_release_keep_a_single_pair() {
        let ctrl = Binding {
            key: 32,
            modifiers: ModMask::CONTROL,
            id: 3,
            pressed: false,
        };
        let mut bindings = [
            ctrl,
            Binding {
                modifiers: ModMask::M1,
                id: 4,
                ..ctrl
            },
        ];
        assert_eq!(transition(&mut bindings, 32, 0, true), None);
        assert_eq!(
            transition(
                &mut bindings,
                32,
                u16::from(ModMask::CONTROL | ModMask::M2 | ModMask::LOCK),
                true
            ),
            Some(3)
        );
        assert_eq!(
            transition(&mut bindings, 32, u16::from(ModMask::M1), true),
            None
        );
        assert_eq!(transition(&mut bindings, 32, 0, false), Some(3));
        assert_eq!(transition(&mut bindings, 32, 0, false), None);
        assert_eq!(
            transition(&mut bindings, 32, u16::from(ModMask::M1), true),
            Some(4)
        );
    }

    #[test]
    fn full_queue_cannot_strand_a_toggle_or_deliver_an_orphan_release()
    -> Result<(), Box<dyn std::error::Error>> {
        let (tx, rx) = crossbeam_channel::bounded(3);
        let mut q = Delivery {
            tx,
            release_due: false,
        };
        assert!(q.send(TogglePanelPressed, true));
        assert!(q.send(AdvancePasteQueuePressed, true));
        assert!(!q.send(AdvancePasteQueuePressed, true));
        assert!(!q.send(AdvancePasteQueuePressed, false));
        assert!(q.send(TogglePanelPressed, false));
        assert_eq!(rx.try_recv()?.kind, TogglePanelPressed);
        assert!(!q.send(TogglePanelPressed, true));
        assert_eq!(rx.try_recv()?.kind, AdvancePasteQueuePressed);
        assert_eq!(rx.try_recv()?.kind, TogglePanelReleased);
        assert!(!q.send(TogglePanelPressed, false));
        assert!(rx.is_empty());
        Ok(())
    }

    #[test]
    fn keymap_resolves_secondary_groups_and_rejects_invalid_width() -> Result<(), PlatformError> {
        let mut map = GetKeyboardMappingReply {
            sequence: 0,
            keysyms_per_keycode: 2,
            keysyms: vec![0, 0, 0, 0x60, 0xffc6, 0],
        };
        let tick = parse_hotkey("Ctrl+`")?;
        assert_eq!(keycode(&map, 8, tick), Some(9));
        assert_eq!(
            keycode(&map, 8, parse_hotkey("Ctrl+Alt+Shift+F9")?),
            Some(10)
        );
        assert_eq!(keycode(&map, 8, parse_hotkey("Ctrl+V")?), None);
        map.keysyms_per_keycode = 0;
        assert_eq!(keycode(&map, 8, tick), None);
        Ok(())
    }
}
