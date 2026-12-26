//! Pure-Rust Linux [`DesktopBackend`] implementation.
//!
//! Provides kernel-backed per-user single-instance file locking, AppImage-aware XDG autostart
//! synchronization, and a pure-Rust D-Bus StatusNotifierItem system tray powered by `ksni`
//! (`assume_sni_available(true)`) with zero GTK, `libappindicator`, or `tray-icon` dependency.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cbx_domain::{NativeTrayLabels, OsKind, PlatformError, SingleInstanceWakeup, TrayAction};
use cbx_platform_shared::{
    BRAND_TRAY_ICON_PNG, DesktopBackend, DesktopCapabilityChangeSink,
    DesktopCapabilitySubscription, FileSingleInstanceLock, ShutdownFlushHook, ShutdownFlushSlot,
    ShutdownHookGuard, TrayCallbackDispatchSlot, TrayController, sync_launch_at_startup_for_os,
};

static LINUX_SHUTDOWN_SLOT: ShutdownFlushSlot = ShutdownFlushSlot::new();

#[cfg(target_os = "linux")]
fn run_registered_linux_shutdown_flush() {
    LINUX_SHUTDOWN_SLOT.invoke_lock_free();
}

/// Isolated Linux desktop lifecycle, autostart, and KSNI D-Bus system tray backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxDesktopBackend;

impl LinuxDesktopBackend {
    pub const fn new() -> Self {
        Self
    }
}

/// Platform-neutral representation of a native Linux tray context-menu entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayMenuEntrySpec {
    Action { label: String, action: TrayAction },
    Separator,
}

/// Builds the ordered 5-action + separator context-menu specification for `labels`.
pub fn build_tray_menu_specs(labels: &NativeTrayLabels) -> Vec<TrayMenuEntrySpec> {
    vec![
        TrayMenuEntrySpec::Action {
            label: labels.show_hide.clone(),
            action: TrayAction::ShowOrHide,
        },
        TrayMenuEntrySpec::Action {
            label: labels.pause_toggle.clone(),
            action: TrayAction::TogglePause,
        },
        TrayMenuEntrySpec::Action {
            label: labels.ignore_next_copy.clone(),
            action: TrayAction::IgnoreNextCopy,
        },
        TrayMenuEntrySpec::Action {
            label: labels.settings.clone(),
            action: TrayAction::OpenSettings,
        },
        TrayMenuEntrySpec::Separator,
        TrayMenuEntrySpec::Action {
            label: labels.quit.clone(),
            action: TrayAction::Quit,
        },
    ]
}

/// Converts raw RGBA8 pixel bytes (`[R, G, B, A]`) into KSNI ARGB32 network-byte-order pixels
/// (`[A, R, G, B]`).
pub fn rgba_to_argb32_network_order(rgba: &[u8]) -> Vec<u8> {
    let pixels = rgba.as_chunks::<4>().0;
    let mut out = Vec::with_capacity(pixels.len() * 4);
    for &[r, g, b, a] in pixels {
        out.extend_from_slice(&[a, r, g, b]);
    }
    out
}

/// Decodes [`BRAND_TRAY_ICON_PNG`] into `(width, height, argb32_network_bytes)`.
pub fn decode_brand_tray_icon_argb32() -> Result<(i32, i32, Vec<u8>), PlatformError> {
    let rgba = image::load_from_memory(BRAND_TRAY_ICON_PNG)
        .map_err(|err| PlatformError::tray(format!("decode brand tray icon failed: {err}")))?
        .to_rgba8();
    let (raw_w, raw_h) = rgba.dimensions();
    let width = i32::try_from(raw_w)
        .map_err(|_| PlatformError::tray("invalid tray icon width".to_owned()))?;
    let height = i32::try_from(raw_h)
        .map_err(|_| PlatformError::tray("invalid tray icon height".to_owned()))?;
    let argb = rgba_to_argb32_network_order(rgba.as_raw());
    Ok((width, height, argb))
}

/// Decodes [`BRAND_TRAY_ICON_PNG`] into a multi-resolution set of ARGB32 icon bitmaps
/// (`22x22`, `32x32`, and `64x64`) so KDE Plasma, GNOME AppIndicator, and Waybar pick crisp
/// native DPI assets without blur.
pub fn decode_brand_tray_icons_argb32() -> Result<Vec<(i32, i32, Vec<u8>)>, PlatformError> {
    let base = image::load_from_memory(BRAND_TRAY_ICON_PNG)
        .map_err(|err| PlatformError::tray(format!("decode brand tray icon failed: {err}")))?;
    let mut icons = Vec::with_capacity(3);
    for side in [22u32, 32u32, 64u32] {
        let resized = if base.width() == side && base.height() == side {
            base.to_rgba8()
        } else {
            image::imageops::resize(
                &base.to_rgba8(),
                side,
                side,
                image::imageops::FilterType::Lanczos3,
            )
        };
        let (w, h) = resized.dimensions();
        let wi = i32::try_from(w)
            .map_err(|_| PlatformError::tray("invalid tray icon width".to_owned()))?;
        let hi = i32::try_from(h)
            .map_err(|_| PlatformError::tray("invalid tray icon height".to_owned()))?;
        icons.push((wi, hi, rgba_to_argb32_network_order(resized.as_raw())));
    }
    Ok(icons)
}

/// Generation-tracked RAII guard over a [`TrayCallbackDispatchSlot`] ensuring that dropping a
/// superseded tray instance never releases the dispatcher slot or suppresses a newer instance.
pub struct TrayDispatchGenerationGuard<'a> {
    slot: &'a TrayCallbackDispatchSlot,
    active_gen: &'a AtomicU64,
    generation: u64,
}

impl<'a> TrayDispatchGenerationGuard<'a> {
    pub fn claim(
        slot: &'a TrayCallbackDispatchSlot,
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

impl Drop for TrayDispatchGenerationGuard<'_> {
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

#[cfg(target_os = "linux")]
mod ksni_imp {
    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex};

    use cbx_domain::{NativeTrayLabels, PlatformError, TrayAction};
    use cbx_platform_shared::{
        TRAY_APP_TITLE, TRAY_ICON_ID, TrayCallbackDispatchSlot, TrayController,
    };
    use ksni::blocking::{Handle, TrayMethods};

    use super::{
        TrayDispatchGenerationGuard, TrayMenuEntrySpec, build_tray_menu_specs,
        decode_brand_tray_icons_argb32,
    };

    type WakeupSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync + 'static>>>>;

    static TRAY_DISPATCH_SLOT: TrayCallbackDispatchSlot = TrayCallbackDispatchSlot::new();
    static ACTIVE_TRAY_GEN: AtomicU64 = AtomicU64::new(0);
    static NEXT_TRAY_GEN: AtomicU64 = AtomicU64::new(1);

    fn trigger_wakeup(slot: &WakeupSlot) {
        let cb = slot.lock().ok().and_then(|g| g.clone());
        if let Some(cb) = cb {
            cb();
        }
    }

    struct KsniClipboardTray {
        labels: NativeTrayLabels,
        icons: Vec<ksni::Icon>,
        tx: Sender<TrayAction>,
        wakeup: WakeupSlot,
    }

    impl ksni::Tray for KsniClipboardTray {
        fn id(&self) -> String {
            TRAY_ICON_ID.to_owned()
        }

        fn title(&self) -> String {
            TRAY_APP_TITLE.to_owned()
        }

        fn category(&self) -> ksni::Category {
            ksni::Category::ApplicationStatus
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            self.icons.clone()
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                icon_name: String::new(),
                icon_pixmap: self.icons.clone(),
                title: TRAY_APP_TITLE.to_owned(),
                description: String::new(),
            }
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            let _ = self.tx.send(TrayAction::ShowOrHide);
            trigger_wakeup(&self.wakeup);
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            build_tray_menu_specs(&self.labels)
                .into_iter()
                .map(|entry| match entry {
                    TrayMenuEntrySpec::Action { label, action } => {
                        ksni::MenuItem::Standard(ksni::menu::StandardItem {
                            label,
                            activate: Box::new(move |tray: &mut Self| {
                                let _ = tray.tx.send(action);
                                trigger_wakeup(&tray.wakeup);
                            }),
                            ..Default::default()
                        })
                    }
                    TrayMenuEntrySpec::Separator => ksni::MenuItem::Separator,
                })
                .collect()
        }
    }

    struct KsniTrayController {
        handle: Handle<KsniClipboardTray>,
        rx: Receiver<TrayAction>,
        wakeup: WakeupSlot,
        guard: TrayDispatchGenerationGuard<'static>,
    }

    impl TrayController for KsniTrayController {
        fn poll_action(&self) -> Option<TrayAction> {
            if !self.guard.is_current() {
                return None;
            }
            self.rx.try_recv().ok()
        }

        fn sync_labels(&self, labels: &NativeTrayLabels) {
            if !self.guard.is_current() {
                return;
            }
            let updated = labels.clone();
            let _ = self.handle.update(move |tray| {
                if tray.labels != updated {
                    tray.labels = updated;
                }
            });
        }

        fn set_wakeup_callback(&self, callback: Arc<dyn Fn() + Send + Sync + 'static>) -> bool {
            if let Ok(mut slot) = self.wakeup.lock() {
                *slot = Some(callback);
                true
            } else {
                false
            }
        }
    }

    impl Drop for KsniTrayController {
        fn drop(&mut self) {
            let _ = self.handle.shutdown();
        }
    }

    pub(super) fn create_ksni_tray(
        initial_labels: &NativeTrayLabels,
    ) -> Result<Box<dyn TrayController>, PlatformError> {
        let icons: Vec<ksni::Icon> = decode_brand_tray_icons_argb32()?
            .into_iter()
            .map(|(width, height, data)| ksni::Icon {
                width,
                height,
                data,
            })
            .collect();
        let watcher_live = crate::ffi::dbus::probe_status_notifier_watcher();
        let (tx, rx) = mpsc::channel();
        let wakeup: WakeupSlot = Arc::new(Mutex::new(None));
        let tray = KsniClipboardTray {
            labels: initial_labels.clone(),
            icons,
            tx,
            wakeup: Arc::clone(&wakeup),
        };
        let handle = tray
            .assume_sni_available(!watcher_live)
            .spawn()
            .map_err(|err| PlatformError::tray(format!("spawn ksni tray failed: {err}")))?;
        let guard = TrayDispatchGenerationGuard::claim(
            &TRAY_DISPATCH_SLOT,
            &ACTIVE_TRAY_GEN,
            &NEXT_TRAY_GEN,
        );
        Ok(Box::new(KsniTrayController {
            handle,
            rx,
            wakeup,
            guard,
        }))
    }
}

/// Computes the per-user Unix domain socket path for sub-millisecond CLI wakeup delivery.
pub fn wakeup_socket_path_for(base_dir: &Path, user_tag: &str) -> PathBuf {
    wakeup_socket_path_for_data_dir(base_dir, user_tag, None)
}

/// Computes the per-user, per-data-directory Unix domain socket path so secondary `--data-dir`
/// instances never collide with the default profile's wakeup channel.
pub fn wakeup_socket_path_for_data_dir(
    base_dir: &Path,
    user_tag: &str,
    data_dir: Option<&Path>,
) -> PathBuf {
    let safe_user: String = user_tag
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect();
    let suffix = if safe_user.is_empty() {
        "user"
    } else {
        safe_user.as_str()
    };
    if let Some(dir) = data_dir.filter(|p| !p.as_os_str().is_empty()) {
        let norm = dir.to_string_lossy();
        let trimmed = norm.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for b in trimmed.as_bytes() {
                hash ^= u64::from(*b);
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
            return base_dir.join(format!("clipboardx-wakeup-{suffix}-{hash:016x}.sock"));
        }
    }
    base_dir.join(format!("clipboardx-wakeup-{suffix}.sock"))
}

/// Encodes a [`SingleInstanceWakeup`] into its 1-byte Unix socket wire opcode.
pub const fn encode_wakeup_byte(signal: SingleInstanceWakeup) -> Option<u8> {
    match signal {
        SingleInstanceWakeup::Toggle => Some(b'T'),
        SingleInstanceWakeup::Wake => Some(b'W'),
        SingleInstanceWakeup::PasteSlot(slot @ 1..=9) => Some(b'0' + slot),
        SingleInstanceWakeup::PasteSlot(_) => None,
    }
}

/// Decodes a 1-byte Unix socket wakeup opcode into [`SingleInstanceWakeup`].
pub const fn decode_wakeup_byte(byte: u8) -> Option<SingleInstanceWakeup> {
    match byte {
        b'T' | b't' => Some(SingleInstanceWakeup::Toggle),
        b'W' | b'w' => Some(SingleInstanceWakeup::Wake),
        b'1'..=b'9' => Some(SingleInstanceWakeup::PasteSlot(byte - b'0')),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
mod unix_wakeup {
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use cbx_domain::SingleInstanceWakeup;

    use super::{decode_wakeup_byte, encode_wakeup_byte, wakeup_socket_path_for_data_dir};

    const STOP_OPCODE: u8 = b'Q';

    fn wakeup_socket_path_for_instance(data_dir: &Path) -> PathBuf {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let user_tag = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "user".to_owned());
        let canonical = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
        wakeup_socket_path_for_data_dir(&base, &user_tag, Some(&canonical))
    }

    pub(super) fn send_fast(data_dir: &Path, signal: SingleInstanceWakeup) -> bool {
        let path = wakeup_socket_path_for_instance(data_dir);
        let Ok(mut stream) = UnixStream::connect(&path) else {
            return false;
        };
        let Some(opcode) = encode_wakeup_byte(signal) else {
            return false;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
        stream.write_all(&[opcode]).is_ok()
    }

    struct UnixWakeupListenerGuard {
        path: PathBuf,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl Drop for UnixWakeupListenerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Ok(mut stream) = UnixStream::connect(&self.path) {
                let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
                let _ = stream.write_all(&[STOP_OPCODE]);
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            let _ = fs::remove_file(&self.path);
        }
    }

    pub(super) fn start_listener(
        data_dir: &Path,
        on_wakeup: Arc<dyn Fn(SingleInstanceWakeup) + Send + Sync>,
    ) -> Option<Box<dyn Send>> {
        let path = wakeup_socket_path_for_instance(data_dir);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path).ok()?;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("clipboardx-wakeup-sock".to_owned())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(mut stream) = incoming else {
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut buf = [0u8; 1];
                    if stream.read_exact(&mut buf).is_ok() {
                        if stop_flag.load(Ordering::Acquire) {
                            break;
                        }
                        if buf[0] == STOP_OPCODE {
                            // Ignore unauthenticated external STOP_OPCODE probes unless our own
                            // Drop guard armed `stop_flag`.
                            continue;
                        }
                        if let Some(signal) = decode_wakeup_byte(buf[0]) {
                            on_wakeup(signal);
                        }
                    }
                }
            })
            .ok()?;

        Some(Box::new(UnixWakeupListenerGuard {
            path,
            stop,
            handle: Some(handle),
        }))
    }
}

impl DesktopBackend for LinuxDesktopBackend {
    fn watch_capability_changes(
        &self,
        on_change: DesktopCapabilityChangeSink,
    ) -> Result<Option<DesktopCapabilitySubscription>, PlatformError> {
        #[cfg(target_os = "linux")]
        {
            if !cbx_platform_shared::should_use_linux_wayland_backends_from_process() {
                return Ok(crate::ffi::x11_desktop_events::watch_randr_changes(
                    on_change,
                ));
            }
        }
        // Native Wayland and logind need an event source with an owned executor.
        let _ = on_change;
        Ok(None)
    }

    fn try_acquire_single_instance(&self) -> Option<Box<dyn Send>> {
        FileSingleInstanceLock::try_acquire_for_os(OsKind::Linux)
            .ok()
            .flatten()
            .map(|lock| Box::new(lock) as Box<dyn Send>)
    }

    fn try_acquire_single_instance_checked(
        &self,
    ) -> Result<Option<Box<dyn Send>>, cbx_platform_shared::SingleInstanceLockError> {
        FileSingleInstanceLock::acquire_for_os(OsKind::Linux)
            .map(|lock| lock.map(|guard| Box::new(guard) as Box<dyn Send>))
    }

    fn send_wakeup_fast(&self, data_dir: &Path, signal: SingleInstanceWakeup) -> bool {
        #[cfg(target_os = "linux")]
        {
            unix_wakeup::send_fast(data_dir, signal)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (data_dir, signal);
            false
        }
    }

    fn start_wakeup_listener(
        &self,
        data_dir: &Path,
        on_wakeup: Arc<dyn Fn(SingleInstanceWakeup) + Send + Sync>,
    ) -> Option<Box<dyn Send>> {
        #[cfg(target_os = "linux")]
        {
            unix_wakeup::start_listener(data_dir, on_wakeup)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (data_dir, on_wakeup);
            None
        }
    }

    fn sync_launch_at_startup(&self, enabled: bool) -> Result<(), PlatformError> {
        sync_launch_at_startup_for_os(OsKind::Linux, enabled)
    }

    fn has_tray_session_bus(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            crate::ffi::dbus::has_live_dbus_session_bus()
        }
        #[cfg(not(target_os = "linux"))]
        {
            let dbus_addr = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok();
            let xdg_runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok();
            crate::ffi::dbus::has_dbus_session_bus_with(
                dbus_addr.as_deref(),
                xdg_runtime_dir.as_deref(),
                |path| path.exists(),
            )
        }
    }

    fn register_shutdown_flush(&self, hook: ShutdownFlushHook) -> ShutdownHookGuard {
        #[cfg(target_os = "linux")]
        {
            crate::ffi::libc_ext::install_sigterm_flush_watcher(
                run_registered_linux_shutdown_flush,
            );
        }
        LINUX_SHUTDOWN_SLOT.register(hook)
    }

    fn create_tray(
        &self,
        initial_labels: &NativeTrayLabels,
    ) -> Result<Box<dyn TrayController>, PlatformError> {
        #[cfg(target_os = "linux")]
        {
            ksni_imp::create_ksni_tray(initial_labels)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = initial_labels;
            let _ = decode_brand_tray_icon_argb32()?;
            Err(PlatformError::unsupported(
                "Linux KSNI D-Bus system tray is only available on Linux".to_owned(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_en_labels() -> NativeTrayLabels {
        NativeTrayLabels {
            show_hide: "Show / Hide".to_owned(),
            pause_toggle: "Pause Monitoring".to_owned(),
            ignore_next_copy: "Ignore Next Copy".to_owned(),
            settings: "Settings".to_owned(),
            quit: "Quit".to_owned(),
        }
    }

    #[test]
    fn rgba_to_argb32_converts_pixels_into_network_byte_order() {
        let rgba = [
            0x12, 0x34, 0x56, 0xFF, // Opaque pixel
            0xAA, 0xBB, 0xCC, 0x80, // Translucent pixel
            0x99, // Trailing incomplete byte ignored cleanly
        ];
        let argb = rgba_to_argb32_network_order(&rgba);
        assert_eq!(argb, vec![0xFF, 0x12, 0x34, 0x56, 0x80, 0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn brand_tray_icon_decodes_to_64x64_argb32_buffer() -> Result<(), PlatformError> {
        let (w, h, data) = decode_brand_tray_icon_argb32()?;
        assert_eq!((w, h), (64, 64));
        assert_eq!(data.len(), 64 * 64 * 4);
        Ok(())
    }

    #[test]
    fn menu_specs_preserve_five_actions_separator_and_dynamic_label_updates() {
        let mut labels = sample_en_labels();
        let initial_specs = build_tray_menu_specs(&labels);
        assert_eq!(
            initial_specs,
            vec![
                TrayMenuEntrySpec::Action {
                    label: "Show / Hide".to_owned(),
                    action: TrayAction::ShowOrHide,
                },
                TrayMenuEntrySpec::Action {
                    label: "Pause Monitoring".to_owned(),
                    action: TrayAction::TogglePause,
                },
                TrayMenuEntrySpec::Action {
                    label: "Ignore Next Copy".to_owned(),
                    action: TrayAction::IgnoreNextCopy,
                },
                TrayMenuEntrySpec::Action {
                    label: "Settings".to_owned(),
                    action: TrayAction::OpenSettings,
                },
                TrayMenuEntrySpec::Separator,
                TrayMenuEntrySpec::Action {
                    label: "Quit".to_owned(),
                    action: TrayAction::Quit,
                },
            ]
        );

        labels = NativeTrayLabels {
            show_hide: "显示 / 隐藏 ClipboardX".to_owned(),
            pause_toggle: "恢复剪贴板监听".to_owned(),
            ignore_next_copy: "将跳过下一次复制".to_owned(),
            settings: "打开设置".to_owned(),
            quit: "退出 ClipboardX".to_owned(),
        };
        let updated_specs = build_tray_menu_specs(&labels);
        assert_eq!(
            updated_specs[1],
            TrayMenuEntrySpec::Action {
                label: "恢复剪贴板监听".to_owned(),
                action: TrayAction::TogglePause,
            }
        );
        assert_eq!(updated_specs[4], TrayMenuEntrySpec::Separator);
        assert_eq!(
            updated_specs[5],
            TrayMenuEntrySpec::Action {
                label: "退出 ClipboardX".to_owned(),
                action: TrayAction::Quit,
            }
        );
    }

    #[test]
    fn tray_generation_guard_prevents_old_instance_drop_from_evicting_new_instance() {
        let slot = TrayCallbackDispatchSlot::new();
        let active_gen = AtomicU64::new(0);
        let next_gen = AtomicU64::new(1);

        let old_guard = TrayDispatchGenerationGuard::claim(&slot, &active_gen, &next_gen);
        assert!(old_guard.is_current());
        assert!(!slot.ensure_single_dispatcher());

        let new_guard = TrayDispatchGenerationGuard::claim(&slot, &active_gen, &next_gen);
        assert!(!old_guard.is_current());
        assert!(new_guard.is_current());

        drop(old_guard);
        assert!(new_guard.is_current());
        assert!(!slot.ensure_single_dispatcher());

        drop(new_guard);
        assert!(slot.ensure_single_dispatcher());
        slot.release_dispatcher();
    }

    #[test]
    fn shutdown_flush_slot_executes_lock_free_and_unregisters_cleanly() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        static TEST_SLOT: ShutdownFlushSlot = ShutdownFlushSlot::new();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let guard = TEST_SLOT.register(Arc::new(move || {
            hits_clone.fetch_add(1, Ordering::AcqRel);
            let _nested = TEST_SLOT.register(Arc::new(|| {}));
        }));
        TEST_SLOT.invoke_lock_free();
        assert_eq!(hits.load(Ordering::Acquire), 1);
        drop(guard);
        TEST_SLOT.invoke_lock_free();
        assert_eq!(hits.load(Ordering::Acquire), 1);
    }

    #[test]
    fn unix_wakeup_socket_path_and_opcodes_roundtrip_safely() {
        let path = wakeup_socket_path_for(Path::new("/run/user/1000"), "alice/../../bad");
        assert_eq!(
            path,
            PathBuf::from("/run/user/1000/clipboardx-wakeup-alicebad.sock")
        );
        assert_eq!(
            encode_wakeup_byte(SingleInstanceWakeup::Toggle).and_then(decode_wakeup_byte),
            Some(SingleInstanceWakeup::Toggle)
        );
        assert_eq!(
            encode_wakeup_byte(SingleInstanceWakeup::Wake).and_then(decode_wakeup_byte),
            Some(SingleInstanceWakeup::Wake)
        );
        for slot in 1u8..=9 {
            let signal = SingleInstanceWakeup::PasteSlot(slot);
            assert_eq!(
                encode_wakeup_byte(signal).and_then(decode_wakeup_byte),
                Some(signal)
            );
        }
        assert_eq!(encode_wakeup_byte(SingleInstanceWakeup::PasteSlot(0)), None);
        assert_eq!(
            encode_wakeup_byte(SingleInstanceWakeup::PasteSlot(10)),
            None
        );
        assert_eq!(decode_wakeup_byte(b'0'), None);
        assert_eq!(decode_wakeup_byte(b'Q'), None);
        for byte in 0u8..=255 {
            let decoded = decode_wakeup_byte(byte);
            let expected = match byte {
                b'T' | b't' => Some(SingleInstanceWakeup::Toggle),
                b'W' | b'w' => Some(SingleInstanceWakeup::Wake),
                b'1'..=b'9' => Some(SingleInstanceWakeup::PasteSlot(byte - b'0')),
                _ => None,
            };
            assert_eq!(decoded, expected);
        }
    }

    #[test]
    fn counterexample_wakeup_socket_isolates_data_dirs_and_tray_renders_multi_sizes() {
        let base = Path::new("/run/user/1000");
        let dir_a = wakeup_socket_path_for_data_dir(base, "alice", Some(Path::new("/tmp/cbx_a")));
        let dir_a_slash =
            wakeup_socket_path_for_data_dir(base, "alice", Some(Path::new("/tmp/cbx_a/")));
        let dir_b = wakeup_socket_path_for_data_dir(base, "alice", Some(Path::new("/tmp/cbx_b")));
        let default_sock = wakeup_socket_path_for_data_dir(base, "alice", None);
        assert_eq!(dir_a, dir_a_slash);
        assert_ne!(dir_a, dir_b);
        assert_ne!(dir_a, default_sock);

        let icons = decode_brand_tray_icons_argb32();
        assert!(icons.is_ok());
        if let Ok(list) = icons {
            let dims: Vec<(i32, i32)> = list.iter().map(|(w, h, _)| (*w, *h)).collect();
            assert_eq!(dims, vec![(22, 22), (32, 32), (64, 64)]);
            for (w, h, data) in list {
                assert_eq!(data.len(), (w as usize) * (h as usize) * 4);
            }
        }
    }
}
