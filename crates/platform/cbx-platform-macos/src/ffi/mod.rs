//! Deduplicated macOS Objective-C runtime, AppKit, CoreFoundation, CoreGraphics,
//! ApplicationServices, Carbon, Security, and Darwin FFI bindings shared across the 8 orthogonal
//! capability modules without lateral cross-module dependencies.

pub(crate) mod appkit;
pub(crate) mod ax_cg;
pub(crate) mod capsule;
pub(crate) mod daemon_host;
pub(crate) mod memory;
pub(crate) mod objc;
pub(crate) mod pasteboard;
pub(crate) mod vision_sec;
