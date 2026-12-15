//! Darwin Apple `libsystem_malloc` memory reclamation FFI
//! (`malloc_zone_pressure_relief(NULL, 0)`).
//!
//! On macOS, ClipboardX uses `std::alloc::System` so both Rust heap allocations and native
//! AppKit/CoreGraphics/CoreText/ImageIO/Metal/SQLite C allocations share Apple's
//! `libsystem_malloc` zones. Relieving all zones instructs Darwin to return idle magazine pages
//! promptly after heavy clipboard, preview, or window teardown.

use std::ffi::{c_char, c_void};
use std::ptr::null_mut;
use std::sync::OnceLock;

/// Darwin `<dlfcn.h>` `RTLD_DEFAULT` handle (`(void *)-2`), distinct from Linux's `NULL (0)`.
pub(crate) const DARWIN_RTLD_DEFAULT_ADDR: isize = -2;

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

type MallocZonePressureReliefFn = unsafe extern "C" fn(*mut c_void, usize) -> usize;

fn resolve_malloc_zone_pressure_relief() -> Option<MallocZonePressureReliefFn> {
    static PRESSURE_RELIEF: OnceLock<Option<MallocZonePressureReliefFn>> = OnceLock::new();
    *PRESSURE_RELIEF.get_or_init(|| {
        let rtld_default = DARWIN_RTLD_DEFAULT_ADDR as *mut c_void;
        // SAFETY: `DARWIN_RTLD_DEFAULT_ADDR` (`-2isize`) searches loaded Darwin system images
        // including `libSystem.B.dylib` (`libsystem_malloc.dylib`) for
        // `size_t malloc_zone_pressure_relief(malloc_zone_t *zone, size_t goal)`.
        unsafe {
            let sym = dlsym(rtld_default, c"malloc_zone_pressure_relief".as_ptr());
            if sym.is_null() {
                None
            } else {
                Some(std::mem::transmute::<*mut c_void, MallocZonePressureReliefFn>(sym))
            }
        }
    })
}

/// Relieves all Apple `libsystem_malloc` zones (`malloc_zone_pressure_relief(NULL, 0)`).
pub(crate) fn trim_allocator_caches() {
    if let Some(relief_fn) = resolve_malloc_zone_pressure_relief() {
        // SAFETY: `malloc_zone_pressure_relief(NULL, 0)` is thread-safe and instructs every
        // registered Apple malloc zone to release as many idle magazine pages as possible without
        // invalidating any live allocations.
        unsafe {
            let _ = relief_fn(null_mut(), 0);
        }
    }
}

/// Reclaims idle allocator pages across all Apple `libsystem_malloc` zones during hidden-window
/// or deep standby trimming.
pub(crate) fn trim_process_working_set() {
    trim_allocator_caches();
}
