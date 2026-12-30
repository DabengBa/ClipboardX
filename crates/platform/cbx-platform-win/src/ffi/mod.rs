//! Shared low-level Win32, DWM, GDI, OLE, and keyboard-hook FFI primitives deduplicated across
//! orthogonal Windows capability modules.

#[cfg(target_os = "windows")]
pub(crate) mod audio;
#[cfg(target_os = "windows")]
pub(crate) mod desktop_capabilities;
pub(crate) mod event_thread;
#[cfg(target_os = "windows")]
pub(crate) mod foreground_target;
pub(crate) mod ime_text;
#[cfg(target_os = "windows")]
pub(crate) mod input_access;
pub(crate) mod kbd_hook;
pub(crate) mod kbd_hook_release;
pub(crate) mod layered_curtain;
pub(crate) mod ole;
pub(crate) mod popup_hwnd;
pub(crate) mod subclass_table;
pub(crate) mod win32_clip;
pub(crate) mod win32_hwnd;
