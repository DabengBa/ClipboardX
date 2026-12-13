//! Darwin dual-allocator memory reclamation FFI (`mimalloc` `mi_collect(true)` + Apple
//! `libsystem_malloc` `malloc_zone_pressure_relief(NULL, 0)`).
//!
//! On macOS, Rust heap allocations are served by `mimalloc` v3 (which decommits purged pages via
//! Darwin `madvise(..., MADV_FREE_REUSABLE)` to deduct immediately from XNU `phys_footprint`),
//! while AppKit, CoreGraphics, CoreText, ImageIO, Metal CPU objects, and SQLite C allocations use
//! Apple's `libsystem_malloc` zones. Reclaiming both allocators together ensures idle physical
//! footprint and private memory drop promptly after heavy clipboard, preview, or window teardown.

use std::ffi::{c_char, c_void};
use std::ptr::null_mut;
use std::sync::OnceLock;

/// Darwin `<dlfcn.h>` `RTLD_DEFAULT` handle (`(void *)-2`), distinct from Linux's `NULL (0)`.
pub(crate) const DARWIN_RTLD_DEFAULT_ADDR: isize = -2;

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

type MiCollectFn = unsafe extern "C" fn(bool);
type MallocZonePressureReliefFn = unsafe extern "C" fn(*mut c_void, usize) -> usize;

fn resolve_mi_collect() -> Option<MiCollectFn> {
    static MI_COLLECT: OnceLock<Option<MiCollectFn>> = OnceLock::new();
    *MI_COLLECT.get_or_init(|| {
        let rtld_default = DARWIN_RTLD_DEFAULT_ADDR as *mut c_void;
        // SAFETY: `DARWIN_RTLD_DEFAULT_ADDR` (`-2isize`) is Darwin's documented `RTLD_DEFAULT`
        // handle and `c"mi_collect"` is a static NUL-terminated ASCII C string; the symbol is
        // probed once per process and cast to mimalloc's `void mi_collect(bool)` ABI.
        unsafe {
            let sym = dlsym(rtld_default, c"mi_collect".as_ptr());
            if sym.is_null() {
                None
            } else {
                Some(std::mem::transmute::<*mut c_void, MiCollectFn>(sym))
            }
        }
    })
}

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

/// Releases unused `mimalloc` pages on the calling thread (`MADV_FREE_REUSABLE`) and relieves all
/// Apple `libsystem_malloc` zones (`malloc_zone_pressure_relief(NULL, 0)`).
pub(crate) fn trim_allocator_caches() {
    if let Some(collect_fn) = resolve_mi_collect() {
        // SAFETY: `mi_collect(true)` is thread-safe and purges freed segments in the calling
        // thread's heap plus abandoned pages via Darwin `MADV_FREE_REUSABLE`.
        unsafe {
            collect_fn(true);
        }
    }

    if let Some(relief_fn) = resolve_malloc_zone_pressure_relief() {
        // SAFETY: `malloc_zone_pressure_relief(NULL, 0)` is thread-safe and instructs every
        // registered Apple malloc zone to release as many idle magazine pages as possible without
        // invalidating any live allocations.
        unsafe {
            let _ = relief_fn(null_mut(), 0);
        }
    }
}

/// Reclaims idle allocator pages across both `mimalloc` and Apple `libsystem_malloc` zones during
/// hidden-window or deep standby trimming.
pub(crate) fn trim_process_working_set() {
    trim_allocator_caches();
}
