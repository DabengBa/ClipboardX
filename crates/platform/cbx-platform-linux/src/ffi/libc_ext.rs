//! Linux C runtime, kernel filesystem, Fail-Closed `/proc/self/smaps` dual-tier working-set
//! eviction (`MADV_DONTNEED` strictly for kernel-verified zero-dirty file mappings and lossless
//! `MADV_PAGEOUT` for idle private writable and RELRO copy-on-write pages), and async-signal-safe
//! `SIGTERM` shutdown helpers.

#[cfg(target_os = "linux")]
use std::ffi::{CString, c_char, c_int, c_long, c_uint, c_void};
#[cfg(target_os = "linux")]
use std::io;
use std::io::BufRead;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::ptr::null_mut;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
#[cfg(target_os = "linux")]
use std::thread;

const DEFAULT_PAGE_ALIGN_BYTES: usize = 4_096;
const MIN_RECLAIM_SPAN_BYTES: usize = 16 * 1_024;

/// Resolves the live Linux kernel page size via `sysconf(_SC_PAGESIZE)` so `madvise(2)` spans
/// align safely on 4 KiB, 16 KiB, and 64 KiB page kernels (e.g. ARM64 / Asahi / RHEL).
#[cfg(target_os = "linux")]
fn runtime_page_size_bytes() -> usize {
    const LINUX_SC_PAGESIZE: c_int = 30;
    static PAGE_SIZE: OnceLock<usize> = OnceLock::new();
    *PAGE_SIZE.get_or_init(|| {
        // SAFETY: `sysconf(_SC_PAGESIZE)` is a thread-safe POSIX query taking no pointers.
        let raw = unsafe { sysconf(LINUX_SC_PAGESIZE) };
        if raw >= 4_096 && (raw as usize).is_power_of_two() {
            raw as usize
        } else {
            DEFAULT_PAGE_ALIGN_BYTES
        }
    })
}

/// Kernel `madvise(2)` action classified for a single `/proc/self/maps` VMA entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VmaReclaimAdvice {
    /// Drops clean file-backed `RssFile` page-table entries without mutating backing files.
    DontNeed,
    /// Losslessly ages idle private writable `RssAnon` pages into `zram`/swap when available.
    PageOut,
}

/// Page-aligned VMA span eligible for working-set reclamation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VmaReclaimSpan {
    pub(crate) addr: usize,
    pub(crate) len: usize,
    pub(crate) advice: VmaReclaimAdvice,
}

fn is_pseudo_or_device_path(path: &str) -> bool {
    path.starts_with("/dev/")
        || path.starts_with("/proc/")
        || path.starts_with("/sys/")
        || path.starts_with("/memfd:")
        || path.ends_with(" (deleted)")
}

fn is_ephemeral_runtime_path(path: &str) -> bool {
    path.starts_with("/run/") || path.starts_with("/var/run/") || path.starts_with("/tmp/")
}

/// Returns `true` when a `/proc/self/maps` entry represents a clean, non-writable, regular
/// disk-backed mapping (executable code, shared library text/rodata, system fonts, or caches)
/// whose resident `RssFile` pages can be safely dropped via `MADV_DONTNEED`.
pub(crate) fn is_reclaimable_clean_file_mapping(perms: &str, inode: u64, pathname: &str) -> bool {
    if inode == 0 {
        return false;
    }
    let path = pathname.trim();
    if !path.starts_with('/') || is_pseudo_or_device_path(path) {
        return false;
    }
    match perms {
        "r--p" | "r-xp" => true,
        "r--s" => !is_ephemeral_runtime_path(path),
        _ => false,
    }
}

/// Returns `true` when a `/proc/self/maps` entry represents an idle private writable non-executable
/// mapping (`rw-p` anonymous heaps, allocator segments, or copy-on-write library data sections) that
/// can be losslessly paged out via `MADV_PAGEOUT`.
pub(crate) fn is_reclaimable_private_writable_mapping(
    perms: &str,
    inode: u64,
    pathname: &str,
) -> bool {
    if perms != "rw-p" {
        return false;
    }
    let path = pathname.trim();
    if path == "[stack]" || path.starts_with("[stack:") {
        return false;
    }
    if path.is_empty() || path == "[heap]" || path.starts_with("[anon:") {
        return true;
    }
    inode > 0
        && path.starts_with('/')
        && !is_pseudo_or_device_path(path)
        && !is_ephemeral_runtime_path(path)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) const fn span_contains_any_addr(
    start: usize,
    len: usize,
    excluded_addrs: &[usize],
) -> bool {
    let end = start.saturating_add(len);
    let mut i = 0;
    while i < excluded_addrs.len() {
        let addr = excluded_addrs[i];
        if addr >= start && addr < end {
            return true;
        }
        i += 1;
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedVmaHeader {
    addr: usize,
    len: usize,
    perms: String,
    inode: u64,
    pathname: String,
}

/// Per-VMA resident and copy-on-write dirty counters parsed from `/proc/self/smaps`.
///
/// Missing counters stay `None` (fail-closed) so destructive `MADV_DONTNEED` is never issued unless
/// the kernel explicitly proves `Private_Dirty == 0` and `Anonymous == 0` (excluding ELF Full RELRO
/// `.data.rel.ro` `r--p` mappings that contain linker-written GOT/vtable relocations).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SmapsVmaCounters {
    pub(crate) rss_kb: Option<u64>,
    pub(crate) private_dirty_kb: Option<u64>,
    pub(crate) anonymous_kb: Option<u64>,
    pub(crate) locked_kb: Option<u64>,
    pub(crate) has_unsafe_vm_flags: bool,
}

fn parse_smaps_kb_value(rest: &str) -> Option<u64> {
    rest.split_ascii_whitespace().next()?.parse::<u64>().ok()
}

fn has_unsafe_smaps_vm_flags(rest: &str) -> bool {
    rest.split_ascii_whitespace()
        .any(|flag| matches!(flag, "lo" | "io" | "pf" | "ht"))
}

fn parse_vma_header_line(line: &str, page_align: usize) -> Option<ParsedVmaHeader> {
    let align = if page_align >= 4_096 && page_align.is_power_of_two() {
        page_align
    } else {
        DEFAULT_PAGE_ALIGN_BYTES
    };
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut fields = trimmed.split_ascii_whitespace();
    let range = fields.next()?;
    let (start_hex, end_hex) = range.split_once('-')?;
    let raw_start = usize::from_str_radix(start_hex, 16).ok()?;
    let raw_end = usize::from_str_radix(end_hex, 16).ok()?;
    let perms = fields.next()?;
    let _offset = fields.next()?;
    let _dev = fields.next()?;
    let inode = fields.next()?.parse::<u64>().ok()?;

    if raw_end <= raw_start {
        return None;
    }
    let rem = raw_start % align;
    let aligned_start = if rem == 0 {
        raw_start
    } else {
        raw_start.checked_add(align - rem)?
    };
    let aligned_end = raw_end - (raw_end % align);
    if aligned_end <= aligned_start {
        return None;
    }

    // Extract the remainder after the 5th whitespace-delimited token so file paths containing
    // spaces (e.g. `/usr/share/fonts/Noto Sans CJK.ttc`) remain intact.
    let mut cursor = trimmed;
    for _ in 0..5 {
        cursor = cursor.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let tok_len = cursor
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(cursor.len());
        cursor = &cursor[tok_len..];
    }

    Some(ParsedVmaHeader {
        addr: aligned_start,
        len: aligned_end - aligned_start,
        perms: perms.to_owned(),
        inode,
        pathname: cursor.trim().to_owned(),
    })
}

fn is_dirty_private_relro_mapping(
    perms: &str,
    inode: u64,
    pathname: &str,
    counters: &SmapsVmaCounters,
) -> bool {
    perms == "r--p"
        && inode > 0
        && pathname.starts_with('/')
        && !is_pseudo_or_device_path(pathname)
        && !is_ephemeral_runtime_path(pathname)
        && (counters.private_dirty_kb.unwrap_or(0) > 0 || counters.anonymous_kb.unwrap_or(0) > 0)
}

fn classify_smaps_vma(
    header: &ParsedVmaHeader,
    counters: &SmapsVmaCounters,
    excluded_pageout_addrs: &[usize],
) -> Option<VmaReclaimSpan> {
    if header.len < MIN_RECLAIM_SPAN_BYTES
        || counters.has_unsafe_vm_flags
        || counters.locked_kb.unwrap_or(0) > 0
        || counters.rss_kb == Some(0)
    {
        return None;
    }

    let path = header.pathname.as_str();
    let perms = header.perms.as_str();
    let kernel_verified_zero_dirty =
        counters.private_dirty_kb == Some(0) && counters.anonymous_kb == Some(0);

    if kernel_verified_zero_dirty && is_reclaimable_clean_file_mapping(perms, header.inode, path) {
        return Some(VmaReclaimSpan {
            addr: header.addr,
            len: header.len,
            advice: VmaReclaimAdvice::DontNeed,
        });
    }

    if (is_reclaimable_private_writable_mapping(perms, header.inode, path)
        || is_dirty_private_relro_mapping(perms, header.inode, path, counters))
        && !span_contains_any_addr(header.addr, header.len, excluded_pageout_addrs)
    {
        return Some(VmaReclaimSpan {
            addr: header.addr,
            len: header.len,
            advice: VmaReclaimAdvice::PageOut,
        });
    }

    None
}

/// Streams `/proc/self/smaps` content using a 4 KiB default page alignment and classifies
/// page-aligned spans safe for lossless working-set reclamation.
#[cfg(test)]
pub(crate) fn collect_smaps_reclaim_spans<R: BufRead>(
    reader: R,
    excluded_pageout_addrs: &[usize],
) -> Vec<VmaReclaimSpan> {
    collect_smaps_reclaim_spans_with_page_size(
        reader,
        excluded_pageout_addrs,
        DEFAULT_PAGE_ALIGN_BYTES,
    )
}

/// Streams `/proc/self/smaps` content using an explicit kernel `page_size` and classifies
/// page-aligned spans safe for lossless working-set reclamation.
pub(crate) fn collect_smaps_reclaim_spans_with_page_size<R: BufRead>(
    mut reader: R,
    excluded_pageout_addrs: &[usize],
    page_size: usize,
) -> Vec<VmaReclaimSpan> {
    let mut line = String::with_capacity(256);
    let mut spans = Vec::with_capacity(256);
    let mut current: Option<(ParsedVmaHeader, SmapsVmaCounters)> = None;

    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        let trimmed = line.trim();
        if let Some(header) = parse_vma_header_line(trimmed, page_size) {
            if let Some((prev_header, prev_counters)) = current.take()
                && let Some(span) =
                    classify_smaps_vma(&prev_header, &prev_counters, excluded_pageout_addrs)
            {
                spans.push(span);
            }
            current = Some((header, SmapsVmaCounters::default()));
        } else if let Some((_, ref mut counters)) = current {
            if let Some(rest) = trimmed.strip_prefix("Rss:") {
                counters.rss_kb = parse_smaps_kb_value(rest);
            } else if let Some(rest) = trimmed.strip_prefix("Private_Dirty:") {
                counters.private_dirty_kb = parse_smaps_kb_value(rest);
            } else if let Some(rest) = trimmed.strip_prefix("Anonymous:") {
                counters.anonymous_kb = parse_smaps_kb_value(rest);
            } else if let Some(rest) = trimmed.strip_prefix("Locked:") {
                counters.locked_kb = parse_smaps_kb_value(rest);
            } else if let Some(rest) = trimmed.strip_prefix("VmFlags:")
                && has_unsafe_smaps_vm_flags(rest)
            {
                counters.has_unsafe_vm_flags = true;
            }
        }
        line.clear();
    }

    if let Some((prev_header, prev_counters)) = current
        && let Some(span) = classify_smaps_vma(&prev_header, &prev_counters, excluded_pageout_addrs)
    {
        spans.push(span);
    }

    spans
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct LinuxTimespec {
    tv_sec: c_long,
    tv_nsec: c_long,
}

#[cfg(target_os = "linux")]
const LINUX_CLOCK_MONOTONIC: c_int = 1;

/// Converts a POSIX `(tv_sec, tv_nsec)` pair into saturated monotonic microseconds.
pub(crate) const fn timespec_to_micros(tv_sec: i128, tv_nsec: i128) -> u64 {
    if tv_sec < 0 {
        return 0;
    }
    let nsec_us = if tv_nsec <= 0 { 0 } else { tv_nsec / 1_000 };
    let total = tv_sec.saturating_mul(1_000_000).saturating_add(nsec_us);
    if total >= u64::MAX as i128 {
        u64::MAX
    } else {
        total as u64
    }
}

/// Samples Linux `CLOCK_MONOTONIC` in microseconds as required by the `libei` / `EIS`
/// `ei_device.frame` timestamp specification.
#[cfg(target_os = "linux")]
pub(crate) fn monotonic_clock_micros() -> u64 {
    let mut ts = LinuxTimespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid stack `timespec` populated by `clock_gettime(CLOCK_MONOTONIC, ...)`.
    let rc = unsafe { clock_gettime(LINUX_CLOCK_MONOTONIC, &raw mut ts) };
    if rc != 0 {
        return 0;
    }
    timespec_to_micros(i128::from(ts.tv_sec), i128::from(ts.tv_nsec))
}

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn clock_gettime(clk_id: c_int, tp: *mut LinuxTimespec) -> c_int;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn raise(sig: c_int) -> c_int;
    fn pipe2(fds: *mut c_int, flags: c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn madvise(addr: *mut c_void, len: usize, advice: c_int) -> c_int;
    fn sysconf(name: c_int) -> c_long;
}

#[cfg(target_os = "linux")]
const LINUX_SIGTERM: c_int = 15;
#[cfg(target_os = "linux")]
const LINUX_SIG_DFL: usize = 0;
#[cfg(target_os = "linux")]
const LINUX_SIG_ERR: usize = usize::MAX;
#[cfg(target_os = "linux")]
const LINUX_F_GETFL: c_int = 3;
#[cfg(target_os = "linux")]
const LINUX_F_SETFL: c_int = 4;
#[cfg(target_os = "linux")]
const LINUX_O_CLOEXEC: c_int = 0x8_0000;
#[cfg(target_os = "linux")]
const LINUX_O_NONBLOCK: c_int = 0x800;
#[cfg(target_os = "linux")]
const LINUX_EINTR: i32 = 4;

#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "x86",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    )
))]
const LINUX_MADV_DONTNEED: c_int = 4;
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "x86",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    )
))]
const LINUX_MADV_PAGEOUT: c_int = 21;

#[cfg(target_os = "linux")]
static SIGTERM_RECEIVED: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "linux")]
static SIGTERM_WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

#[cfg(target_os = "linux")]
extern "C" fn sigterm_signal_handler(_sig: c_int) {
    SIGTERM_RECEIVED.store(true, Ordering::Release);
    let fd = SIGTERM_WAKE_WRITE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte: u8 = 1;
        // SAFETY: `write(2)` on a pre-opened pipe descriptor with a 1-byte stack value is
        // POSIX async-signal-safe and wakes the shutdown flush daemon with zero lock or heap use.
        unsafe {
            let _ = write(fd, (&byte as *const u8).cast::<c_void>(), 1);
        }
    }
}

/// Installs an async-signal-safe `SIGTERM` handler once per process.
///
/// The signal handler exclusively sets an [`AtomicBool`] and writes 1 wake byte to a private
/// `FD_CLOEXEC` pipe; a lightweight daemon thread wakes up, invokes `on_sigterm` lock-free, and
/// then restores `SIG_DFL` and re-raises `SIGTERM`.
#[cfg(target_os = "linux")]
pub(crate) fn install_sigterm_flush_watcher(on_sigterm: fn()) {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let mut fds = [-1 as c_int; 2];
        // SAFETY: `pipe2` atomically marks both descriptors `O_CLOEXEC` so no child process
        // can inherit them even across concurrent `fork`/`exec`.
        if unsafe { pipe2(fds.as_mut_ptr(), LINUX_O_CLOEXEC) } != 0 {
            return;
        }
        let read_fd = fds[0];
        let write_fd = fds[1];
        // SAFETY: Sets `O_NONBLOCK` on `write_fd` so `sigterm_signal_handler` can never block
        // inside async signal context while keeping `read_fd` blocking at 0% CPU.
        unsafe {
            let flags = fcntl(write_fd, LINUX_F_GETFL, 0);
            if flags >= 0 {
                let _ = fcntl(write_fd, LINUX_F_SETFL, flags | LINUX_O_NONBLOCK);
            }
        }
        SIGTERM_WAKE_WRITE_FD.store(write_fd, Ordering::Release);

        let handler_addr = sigterm_signal_handler as *const () as usize;
        // SAFETY: Registers an async-signal-safe `extern "C"` handler for `SIGTERM`.
        let prev = unsafe { signal(LINUX_SIGTERM, handler_addr) };
        if prev == LINUX_SIG_ERR {
            SIGTERM_WAKE_WRITE_FD.store(-1, Ordering::Release);
            // SAFETY: Closes both pipe FDs on signal registration failure.
            unsafe {
                let _ = close(read_fd);
                let _ = close(write_fd);
            }
            return;
        }

        if thread::Builder::new()
            .name("cbx-linux-sigterm-flush".to_owned())
            .spawn(move || {
                let mut buf = [0u8; 8];
                loop {
                    // SAFETY: Blocks on the private wake pipe `read_fd` using zero idle CPU.
                    let n = unsafe { read(read_fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
                    if n > 0 || SIGTERM_RECEIVED.load(Ordering::Acquire) {
                        break;
                    }
                    if n == 0 {
                        return;
                    }
                    if io::Error::last_os_error().raw_os_error() != Some(LINUX_EINTR) {
                        return;
                    }
                }
                if SIGTERM_RECEIVED.load(Ordering::Acquire) {
                    on_sigterm();
                    // SAFETY: Restores default `SIGTERM` disposition and re-raises `SIGTERM`
                    // after synchronous persistence flushing finishes.
                    unsafe {
                        let _ = signal(LINUX_SIGTERM, LINUX_SIG_DFL);
                        let _ = raise(LINUX_SIGTERM);
                    }
                }
            })
            .is_err()
        {
            SIGTERM_WAKE_WRITE_FD.store(-1, Ordering::Release);
            // SAFETY: Restores previous `SIGTERM` handler and closes pipe FDs when thread spawn fails.
            unsafe {
                let _ = signal(LINUX_SIGTERM, prev);
                let _ = close(read_fd);
                let _ = close(write_fd);
            }
        }
    });
}

/// Evicts clean file/code `RssFile` residency via `MADV_DONTNEED` and losslessly ages idle
/// private writable `RssAnon` pages into `zram`/swap via `MADV_PAGEOUT` without unmapping VMAs.
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "x86",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    )
))]
fn evict_cold_working_set_mappings() {
    let stack_anchor: usize = 0;
    let stack_addr = (&stack_anchor as *const usize) as usize;
    let Ok(file) = std::fs::File::open("/proc/self/smaps") else {
        return;
    };
    let reader = io::BufReader::new(file);
    let page_size = runtime_page_size_bytes();
    let spans = collect_smaps_reclaim_spans_with_page_size(reader, &[stack_addr], page_size);

    let spans_buf_addr = spans.as_ptr() as usize;
    let active_addrs = [stack_addr, spans_buf_addr];

    for span in spans {
        let advice = match span.advice {
            VmaReclaimAdvice::DontNeed => LINUX_MADV_DONTNEED,
            VmaReclaimAdvice::PageOut => {
                if span_contains_any_addr(span.addr, span.len, &active_addrs) {
                    continue;
                }
                LINUX_MADV_PAGEOUT
            }
        };
        // SAFETY: `span` is page-aligned from `/proc/self/smaps`. `MADV_DONTNEED` is issued only on
        // non-writable regular disk mappings where the kernel explicitly reported `Private_Dirty: 0`
        // and `Anonymous: 0`, guaranteeing zero linker RELRO/GOT/TEXTREL CoW data loss.
        // `MADV_PAGEOUT` is lossless on private writable and RELRO CoW pages outside the active
        // stack and span buffer; kernels older than Linux 5.4 safely ignore it with `EINVAL`.
        unsafe {
            let _ = madvise(span.addr as *mut c_void, span.len, advice);
        }
    }
}

#[cfg(all(
    target_os = "linux",
    not(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "x86",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    ))
))]
fn evict_cold_working_set_mappings() {}

/// Releases unused heap arenas from `mimalloc` (when statically linked for GUI builds) and GNU
/// `libc` (`malloc_trim(0)`) without paging out active UI working-set mappings.
#[cfg(target_os = "linux")]
pub(crate) fn trim_allocator_only() {
    #[cfg(feature = "gui-allocator")]
    {
        unsafe extern "C" {
            fn mi_collect(force: bool);
        }
        // SAFETY: `mi_collect(true)` is statically linked via `mimalloc` when `gui-allocator` is
        // enabled and is thread-safe, instructing mimalloc to purge abandoned and unused segment
        // pages back to the OS kernel via `madvise(..., MADV_DONTNEED)` even when release builds
        // strip dynamic symbol tables.
        unsafe {
            mi_collect(true);
        }
    }

    #[cfg(target_env = "gnu")]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: `malloc_trim(0)` is a thread-safe glibc allocator extension that releases
        // unused top-of-heap memory pages back to the kernel without invalidating live allocations.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}

/// Reclaims unused allocator arenas and unconditionally evicts cold file/code and idle private
/// writable VMA mappings back to the Linux kernel during startup trim or standby.
#[cfg(target_os = "linux")]
pub(crate) fn trim_glibc_working_set() {
    trim_allocator_only();
    evict_cold_working_set_mappings();
}

/// Attempts a kernel-atomic directory swap via `renameat2(..., RENAME_EXCHANGE)`.
#[cfg(target_os = "linux")]
pub(crate) fn try_renameat2_exchange(a: &Path, b: &Path) -> io::Result<bool> {
    const AT_FDCWD: c_int = -100;
    const RENAME_EXCHANGE: c_uint = 2;

    type RenameAt2Fn =
        unsafe extern "C" fn(c_int, *const c_char, c_int, *const c_char, c_uint) -> c_int;
    static RENAMEAT2: OnceLock<Option<RenameAt2Fn>> = OnceLock::new();

    let Some(renameat2_fn) = *RENAMEAT2.get_or_init(|| {
        // SAFETY: Resolves optional `renameat2` symbol from `RTLD_DEFAULT` (`NULL`) once.
        unsafe {
            let sym = dlsym(null_mut(), c"renameat2".as_ptr());
            if sym.is_null() {
                None
            } else {
                Some(std::mem::transmute::<*mut c_void, RenameAt2Fn>(sym))
            }
        }
    }) else {
        return Ok(false);
    };

    let Ok(a_cstr) = CString::new(a.as_os_str().as_encoded_bytes()) else {
        return Ok(false);
    };
    let Ok(b_cstr) = CString::new(b.as_os_str().as_encoded_bytes()) else {
        return Ok(false);
    };

    // SAFETY: `a_cstr` and `b_cstr` are valid NUL-terminated filesystem path strings.
    let rc = unsafe {
        renameat2_fn(
            AT_FDCWD,
            a_cstr.as_ptr(),
            AT_FDCWD,
            b_cstr.as_ptr(),
            RENAME_EXCHANGE,
        )
    };
    if rc == 0 {
        return Ok(true);
    }

    let err = io::Error::last_os_error();
    match err.kind() {
        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput => Ok(false),
        _ if matches!(err.raw_os_error(), Some(22 | 38 | 95)) => Ok(false),
        _ => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn format_smaps_entry(
        header: &str,
        rss_kb: Option<u64>,
        private_dirty_kb: Option<u64>,
        anonymous_kb: Option<u64>,
        locked_kb: Option<u64>,
        vm_flags: Option<&str>,
    ) -> String {
        let mut out = format!("{header}\nSize:               1024 kB\n");
        if let Some(v) = rss_kb {
            out.push_str(&format!("Rss:                {v} kB\n"));
        }
        if let Some(v) = private_dirty_kb {
            out.push_str(&format!("Private_Dirty:      {v} kB\n"));
        }
        if let Some(v) = anonymous_kb {
            out.push_str(&format!("Anonymous:          {v} kB\n"));
        }
        if let Some(v) = locked_kb {
            out.push_str(&format!("Locked:             {v} kB\n"));
        }
        if let Some(flags) = vm_flags {
            out.push_str(&format!("VmFlags: {flags}\n"));
        }
        out
    }

    #[test]
    fn timespec_to_micros_handles_bounds_and_negative_values() {
        assert_eq!(timespec_to_micros(-1, 500_000), 0);
        assert_eq!(timespec_to_micros(0, -100), 0);
        assert_eq!(timespec_to_micros(12, 345_678), 12_000_345);
        assert_eq!(
            timespec_to_micros(i128::from(i64::MAX), 999_999_999),
            u64::MAX
        );
    }

    #[test]
    fn counterexample_elf_full_relro_readonly_dirty_vma_never_receives_madv_dontneed() {
        let active_stack_ptr: usize = 0x7fff_1001_2340;
        let excluded = [active_stack_ptr];

        let mut smaps = String::new();
        // Clean `libLLVM.so` `.text` (`r-xp`) and CJK font (`r--p`) with kernel-verified zero
        // dirty/anonymous pages safely receive `MADV_DONTNEED`.
        smaps.push_str(&format_smaps_entry(
            "7f8a00000000-7f8a05800000 r-xp 00100000 103:02 221011 /usr/lib/libLLVM.so.19.1",
            Some(42_000),
            Some(0),
            Some(0),
            Some(0),
            Some("rd ex mr mw me sd"),
        ));
        smaps.push_str(&format_smaps_entry(
            "7f8a10000000-7f8a11280000 r--p 00000000 103:02 1842901                   /usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            Some(18_944),
            Some(0),
            Some(0),
            Some(0),
            Some("rd mr mw me sd"),
        ));
        // ELF Full RELRO `.data.rel.ro` (`r--p` after `mprotect`, containing linker-written GOT /
        // vtable CoW pages) MUST NEVER receive destructive `MADV_DONTNEED` — only lossless PageOut.
        smaps.push_str(&format_smaps_entry(
            "7f8a05800000-7f8a05a00000 r--p 05900000 103:02 221011 /usr/lib/libLLVM.so.19.1",
            Some(2_048),
            Some(2_048),
            Some(2_048),
            Some(0),
            Some("rd mr mw me ac sd"),
        ));
        // Rare TEXTREL executable segment (`r-xp` with `Private_Dirty > 0`) must be skipped.
        smaps.push_str(&format_smaps_entry(
            "7f8a05a00000-7f8a05b00000 r-xp 00000000 103:02 998877 /usr/lib/legacy_textrel.so",
            Some(128),
            Some(4),
            Some(4),
            Some(0),
            Some("rd ex mr mw me"),
        ));
        // Truncated smaps entry missing `Private_Dirty`/`Anonymous` fails closed (never DontNeed).
        smaps.push_str(&format_smaps_entry(
            "7f8a05c00000-7f8a05d00000 r--p 00000000 103:02 221012 /usr/lib/unknown_lib.so",
            Some(512),
            None,
            None,
            Some(0),
            Some("rd mr mw me"),
        ));
        // Idle anonymous heap (`rw-p`) uses lossless `MADV_PAGEOUT`.
        smaps.push_str(&format_smaps_entry(
            "7f8a40000000-7f8a42000000 rw-p 00000000 00:00 0",
            Some(12_000),
            Some(12_000),
            Some(12_000),
            Some(0),
            Some("rd wr mr mw me ac"),
        ));
        // Zero-RSS, active stack, locked VMA, IO/PFNMAP DRM buffer, and SQLite `-shm` are skipped.
        smaps.push_str(&format_smaps_entry(
            "7f8a50000000-7f8a50200000 r-xp 00000000 103:02 221013 /usr/lib/already_evicted.so",
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some("rd ex mr mw me"),
        ));
        smaps.push_str(&format_smaps_entry(
            "7fff10000000-7fff10021000 rw-p 00000000 00:00 0",
            Some(64),
            Some(64),
            Some(64),
            Some(0),
            Some("rd wr mr mw me ac"),
        ));
        smaps.push_str(&format_smaps_entry(
            "7f8a60000000-7f8a60100000 rw-p 00000000 00:00 0",
            Some(64),
            Some(64),
            Some(64),
            Some(64),
            Some("rd wr lo mr mw me"),
        ));
        smaps.push_str(&format_smaps_entry(
            "7f8a70000000-7f8a71000000 rw-s 100000000 00:06 412 /dev/dri/renderD128",
            Some(4_096),
            Some(0),
            Some(0),
            Some(0),
            Some("rd wr sh mr mw me io pf"),
        ));
        smaps.push_str(&format_smaps_entry(
            "7f8a75000000-7f8a75008000 rw-s 00000000 103:02 88811 /home/alice/.local/share/clipboardx/history.db-shm",
            Some(32),
            Some(0),
            Some(0),
            Some(0),
            Some("rd wr sh mr mw me"),
        ));

        let spans = collect_smaps_reclaim_spans(Cursor::new(smaps.as_bytes()), &excluded);
        assert_eq!(
            spans,
            vec![
                VmaReclaimSpan {
                    addr: 0x7f8a_0000_0000,
                    len: 0x0580_0000,
                    advice: VmaReclaimAdvice::DontNeed,
                },
                VmaReclaimSpan {
                    addr: 0x7f8a_1000_0000,
                    len: 0x0128_0000,
                    advice: VmaReclaimAdvice::DontNeed,
                },
                VmaReclaimSpan {
                    addr: 0x7f8a_0580_0000,
                    len: 0x0020_0000,
                    advice: VmaReclaimAdvice::PageOut,
                },
                VmaReclaimSpan {
                    addr: 0x7f8a_4000_0000,
                    len: 0x0200_0000,
                    advice: VmaReclaimAdvice::PageOut,
                },
            ]
        );
    }

    #[test]
    fn property_smaps_classifier_never_issues_dontneed_on_any_dirty_anonymous_or_relro_vma() {
        const PERMS: &[&str] = &[
            "r--p", "r--s", "r-xp", "rw-p", "rw-s", "rwxp", "---p", "-w-p",
        ];
        const PATHS: &[&str] = &[
            "",
            "[heap]",
            "[anon:mimalloc]",
            "[stack]",
            "[vdso]",
            "anon_inode:dmabuf",
            "/usr/bin/clipboardx",
            "/usr/lib/libLLVM.so.19.1",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/dev/dri/renderD128",
            "/run/user/1000/wayland-shm",
            "/memfd:wayland-cursor (deleted)",
        ];

        let active_addr = 0x7f00_0002_0500_usize;
        let mut seed: u64 = 0x2026_1211_5A45_1234;
        for _ in 0..1_024 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let perm = PERMS[(seed as usize) % PERMS.len()];
            let path = PATHS[((seed >> 8) as usize) % PATHS.len()];
            let inode = if (seed & 0x10000) == 0 {
                0
            } else {
                ((seed >> 20) & 0xFFFFF).max(1)
            };
            let pages = ((seed >> 32) & 0x3F) as usize;
            let start = 0x7f00_0000_0000_usize
                + (((seed >> 40) as usize) & 0x3F) * DEFAULT_PAGE_ALIGN_BYTES;
            let end = start + pages * DEFAULT_PAGE_ALIGN_BYTES;
            let header = if path.is_empty() {
                format!("{start:x}-{end:x} {perm} 00000000 00:00 {inode}")
            } else {
                format!("{start:x}-{end:x} {perm} 00000000 103:01 {inode} {path}")
            };

            let rss_kb = match (seed >> 48) & 3 {
                0 => Some(0),
                1 => None,
                _ => Some(256),
            };
            let private_dirty_kb = match (seed >> 50) & 3 {
                0 => Some(0),
                1 => None,
                _ => Some(64),
            };
            let anonymous_kb = match (seed >> 52) & 3 {
                0 => Some(0),
                1 => None,
                _ => Some(64),
            };
            let locked_kb = if ((seed >> 54) & 7) == 0 {
                Some(16)
            } else {
                Some(0)
            };
            let vm_flags = if ((seed >> 57) & 7) == 0 {
                Some("rd mr mw io")
            } else {
                Some("rd mr mw me")
            };

            let doc = format_smaps_entry(
                &header,
                rss_kb,
                private_dirty_kb,
                anonymous_kb,
                locked_kb,
                vm_flags,
            );
            let spans = collect_smaps_reclaim_spans(Cursor::new(doc.as_bytes()), &[active_addr]);
            for span in spans {
                assert_eq!(span.addr % DEFAULT_PAGE_ALIGN_BYTES, 0);
                assert_eq!(span.len % DEFAULT_PAGE_ALIGN_BYTES, 0);
                assert!(span.len >= MIN_RECLAIM_SPAN_BYTES);
                assert_ne!(rss_kb, Some(0));
                assert_eq!(locked_kb.unwrap_or(0), 0);
                assert_ne!(vm_flags, Some("rd mr mw io"));
                match span.advice {
                    VmaReclaimAdvice::DontNeed => {
                        // Invariant: `MADV_DONTNEED` is strictly forbidden unless the kernel proves
                        // zero private dirty and zero anonymous CoW pages.
                        assert_eq!(private_dirty_kb, Some(0));
                        assert_eq!(anonymous_kb, Some(0));
                        assert!(!perm.contains('w'));
                        assert!(inode > 0);
                        assert!(path.starts_with('/'));
                    }
                    VmaReclaimAdvice::PageOut => {
                        assert!(perm == "rw-p" || perm == "r--p");
                        assert!(!span_contains_any_addr(span.addr, span.len, &[active_addr]));
                        if perm == "r--p" {
                            assert!(
                                private_dirty_kb.unwrap_or(0) > 0 || anonymous_kb.unwrap_or(0) > 0
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn counterexample_smaps_skips_worker_stacks_and_aligns_to_64k_pages() {
        assert!(!is_reclaimable_private_writable_mapping(
            "rw-p", 0, "[stack]"
        ));
        assert!(!is_reclaimable_private_writable_mapping(
            "rw-p",
            0,
            "[stack:12345]"
        ));

        // Non-64KiB-aligned VMA boundaries on a 64 KiB ARM64 kernel must align inward cleanly.
        let unaligned_heap = format_smaps_entry(
            "7f000001000-7f000031000 rw-p 00000000 00:00 0 [heap]",
            Some(128),
            Some(128),
            Some(128),
            Some(0),
            Some("rd wr mr mw"),
        );
        let worker_stack = format_smaps_entry(
            "7f000100000-7f000200000 rw-p 00000000 00:00 0 [stack:7788]",
            Some(64),
            Some(64),
            Some(64),
            Some(0),
            Some("rd wr mr mw"),
        );
        let combined = format!("{unaligned_heap}{worker_stack}");
        let spans = collect_smaps_reclaim_spans_with_page_size(
            Cursor::new(combined.as_bytes()),
            &[],
            65_536,
        );
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].addr % 65_536, 0);
        assert_eq!(spans[0].len % 65_536, 0);
        assert_eq!(spans[0].advice, VmaReclaimAdvice::PageOut);
    }
}
