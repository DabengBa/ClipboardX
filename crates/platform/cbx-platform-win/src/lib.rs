#![allow(unsafe_code)]

//! Consolidated Windows native platform crate implementing all eight orthogonal desktop capability
//! contracts (`clipboard`, `desktop`, `display`, `drag`, `focus`, `input`, `system`, `window`)
//! atop a deduplicated Win32/DWM/OLE/WinRT FFI foundation (`ffi`).

#[cfg(target_os = "windows")]
pub(crate) mod ffi;

pub mod clipboard;
pub mod desktop;
pub mod display;
pub mod drag;
pub mod focus;
pub mod input;
pub mod system;
pub mod window;

pub use clipboard::{WinClipboardBackend, encode_win32_dropfiles_wide, filter_valid_hdrop_paths};
pub use desktop::WinDesktopBackend;
pub use display::WinDisplayBackend;
pub use drag::WinDragBackend;
pub use focus::WinWindowFocusBackend;
pub use input::WinInputBackend;
pub use system::{WinSystemBackend, WindowsNativeOcrProvider};
pub use window::WinWindowFrameBackend;

/// Platform global allocator for Windows GUI binaries (`mimalloc::MiMalloc` when `gui-allocator`
/// is enabled, falling back to `std::alloc::System` for thin headless daemons).
#[cfg(all(target_os = "windows", feature = "gui-allocator"))]
pub type PlatformAllocator = mimalloc::MiMalloc;

#[cfg(not(all(target_os = "windows", feature = "gui-allocator")))]
pub type PlatformAllocator = std::alloc::System;

/// Constructs the Windows [`PlatformAllocator`] instance.
#[cfg(all(target_os = "windows", feature = "gui-allocator"))]
pub const fn platform_allocator() -> PlatformAllocator {
    mimalloc::MiMalloc
}

/// Constructs the Windows [`PlatformAllocator`] instance.
#[cfg(not(all(target_os = "windows", feature = "gui-allocator")))]
pub const fn platform_allocator() -> PlatformAllocator {
    std::alloc::System
}
