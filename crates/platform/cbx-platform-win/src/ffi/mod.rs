//! Shared low-level Win32, DWM, GDI, OLE, and keyboard-hook FFI primitives deduplicated across
//! orthogonal Windows capability modules.

#[cfg(target_os = "windows")]
pub(crate) mod audio;
pub(crate) mod kbd_hook;
pub(crate) mod layered_curtain;
pub(crate) mod ole;
pub(crate) mod popup_hwnd;
pub(crate) mod win32_clip;
pub(crate) mod win32_hwnd;
