//! macOS AppKit `NSPasteboard` main-thread snapshot & atomic write FFI pipeline.
//!
//! Routes all `[NSPasteboard generalPasteboard]` operations onto the AppKit main thread whenever
//! the main runloop is active (cancelling fail-closed via a bounded claim-once timeout if the main
//! thread is busy or joining a background watcher during teardown), while keeping HTML
//! sanitization, UTF-16 decoding, and `NSBitmapImageRep` TIFF-to-PNG transcoding off the main
//! thread.

use std::any::Any;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use cbx_domain::{
    CapturedNativeFormat, ClipboardPayload, ClipboardSensitivity, ClipboardWriteBatch,
    MAX_SINGLE_NATIVE_FORMAT_BYTES, MAX_TOTAL_NATIVE_BATCH_BYTES, OsKind, PlatformError,
};
use cbx_platform_shared::{
    MACOS_FILE_URL_PASTEBOARD_TYPES, MACOS_HTML_PASTEBOARD_TYPES,
    MACOS_LEGACY_FILENAMES_PASTEBOARD_TYPES, MACOS_PLAIN_TEXT_PASTEBOARD_TYPES,
    MACOS_PNG_PASTEBOARD_TYPES, MACOS_RTF_PASTEBOARD_TYPES, MACOS_TIFF_PASTEBOARD_TYPES,
    MacosBoundedReadOutcome, NativeFormatBudgetCollector, decode_macos_utf16_pasteboard_bytes,
    is_forbidden_native_raw_format, is_macos_utf16_pasteboard_uti, is_pasteboard_change_count_torn,
    macos_emitted_confidential_markers, macos_utf16_raw_byte_budget,
    normalize_html_for_clipboard_write, plan_macos_pasteboard_read, read_first_declared_macos_uti,
    read_png_ihdr_dimensions, select_declared_macos_pasteboard_utis, should_fallback_to_macos_tiff,
    validate_macos_richtext_write_outcome,
};

use super::appkit::{dispatch_main_async, is_appkit_main_runloop_active, is_main_thread};
use super::objc::{
    AutoreleasePool, cls, is_nsarray_instance, is_nsdata_instance, is_nsstring_instance,
    msg_bool1_ptr, msg_bool2_ptr_ptr, msg_isize0, msg_property_list_from_data, msg_ptr0,
    msg_ptr1_ptr, msg_ptr1_usize, msg_ptr2_usize_ptr, msg_usize0, msg_usize1_usize, msg_void1_ptr,
    nsdata_to_vec, nsdata_to_vec_bounded, nsstring_to_rust_bounded, nsstring_to_rust_lossless,
    rust_to_nsstring, sel, slice_to_nsdata,
};
use super::objc_abi::{
    MacosPasteboardThreadRoute, MainQueueHandoffJob, plan_macos_pasteboard_thread_route,
    plan_macos_pasteboard_write, run_main_queue_handoff_bounded,
};

static GENERAL_PASTEBOARD_LOCK: Mutex<()> = Mutex::new(());

const MAIN_QUEUE_PASTEBOARD_HANDOFF_TIMEOUT: Duration = Duration::from_millis(250);
const NS_BITMAP_IMAGE_FILE_TYPE_PNG: usize = 4;
const MAX_MACOS_FILE_PATH_BYTES: usize = 32_768;

fn lock_general_pasteboard() -> MutexGuard<'static, ()> {
    match GENERAL_PASTEBOARD_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

type PasteboardJob = Arc<dyn Any + Send + Sync>;

static PASTEBOARD_JOBS: OnceLock<Mutex<HashMap<usize, PasteboardJob>>> = OnceLock::new();
static NEXT_PASTEBOARD_JOB_ID: AtomicUsize = AtomicUsize::new(1);

fn pasteboard_jobs() -> &'static Mutex<HashMap<usize, PasteboardJob>> {
    PASTEBOARD_JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

unsafe extern "C" fn execute_main_queue_pasteboard_job<F, R>(raw_ctx: *mut c_void)
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let token = raw_ctx as usize;
    let Some(job) = pasteboard_jobs()
        .lock()
        .ok()
        .and_then(|mut jobs| jobs.remove(&token))
        .and_then(|job| Arc::downcast::<MainQueueHandoffJob<F, R>>(job).ok())
    else {
        return;
    };
    job.execute_on_main(|op| {
        let _pb_lock = lock_general_pasteboard();
        let _pool = AutoreleasePool::new();
        op()
    });
}

/// Executes an `NSPasteboard.generalPasteboard` closure on the AppKit main thread whenever the
/// main runloop is active, failing closed (`None`) on timeout so non-thread-safe AppKit pasteboard
/// APIs are never invoked off the main thread while still preventing shutdown `join()` deadlocks.
fn run_pasteboard_transaction<R, F>(op: F) -> Option<R>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    match plan_macos_pasteboard_thread_route(is_main_thread(), is_appkit_main_runloop_active()) {
        MacosPasteboardThreadRoute::ExecuteInlineOnMainThread
        | MacosPasteboardThreadRoute::ExecuteSerializedNoRunLoop => {
            let _pb_lock = lock_general_pasteboard();
            let _pool = AutoreleasePool::new();
            Some(op())
        }
        MacosPasteboardThreadRoute::DispatchToMainQueueBounded => {
            let token_slot = Arc::new(AtomicUsize::new(0));
            let enqueue_token = Arc::clone(&token_slot);
            let result = run_main_queue_handoff_bounded(
                MAIN_QUEUE_PASTEBOARD_HANDOFF_TIMEOUT,
                op,
                move |job| {
                    let token = NEXT_PASTEBOARD_JOB_ID.fetch_add(1, Ordering::AcqRel);
                    enqueue_token.store(token, Ordering::Release);
                    if let Ok(mut jobs) = pasteboard_jobs().lock() {
                        jobs.insert(token, job);
                    }
                    dispatch_main_async(
                        token as *mut c_void,
                        execute_main_queue_pasteboard_job::<F, R>,
                    );
                },
            );
            if result.is_none() {
                let token = token_slot.load(Ordering::Acquire);
                if token != 0
                    && let Ok(mut jobs) = pasteboard_jobs().lock()
                {
                    jobs.remove(&token);
                }
            }
            result
        }
    }
}

pub(crate) struct MacosRawPasteboard {
    pub(crate) formats: Vec<String>,
    pub(crate) os_confidential: bool,
    pub(crate) deferred_word_link_object: bool,
    pub(crate) files: Vec<String>,
    pub(crate) plain_text: Option<String>,
    pub(crate) html: Option<String>,
    pub(crate) rtf: Option<String>,
    pub(crate) native_png: Option<Vec<u8>>,
    pub(crate) raw_tiff: Option<Vec<u8>>,
    pub(crate) native_formats: Vec<CapturedNativeFormat>,
}

pub(crate) enum MacosPasteboardReadResult {
    Ready(MacosRawPasteboard),
    ConfidentialBlocked,
    TornChangeCount,
    Unavailable,
}

enum CapturedTextField {
    Decoded(String),
    RawUtf16 {
        uti_name: &'static str,
        bytes: Vec<u8>,
    },
}

impl CapturedTextField {
    fn decode_off_main_thread(self, limit: usize) -> Option<String> {
        match self {
            Self::Decoded(s) => Some(s),
            Self::RawUtf16 { uti_name, bytes } => {
                decode_macos_utf16_pasteboard_bytes(uti_name, &bytes, limit).into_ready()
            }
        }
    }
}

struct RawMainThreadSnapshot {
    formats: Vec<String>,
    os_confidential: bool,
    deferred_word_link_object: bool,
    files: Vec<String>,
    plain_text: Option<CapturedTextField>,
    html: Option<CapturedTextField>,
    rtf_bytes: Option<Vec<u8>>,
    native_png: Option<Vec<u8>>,
    raw_tiff: Option<Vec<u8>>,
    native_formats: Vec<CapturedNativeFormat>,
}

enum RawMainThreadReadError {
    ConfidentialBlocked,
    TornChangeCount,
    Unavailable,
}

pub(crate) fn general_pasteboard_change_count() -> Option<u64> {
    run_pasteboard_transaction(|| {
        // SAFETY: Queries `[[NSPasteboard generalPasteboard] changeCount]` (`NSInteger`) on the
        // AppKit main thread inside an active autorelease pool.
        let count = unsafe {
            let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
            if pb.is_null() {
                return None;
            }
            msg_isize0(pb, sel(c"changeCount"))
        };
        u64::try_from(count).ok()
    })
    .flatten()
}

/// Queries macOS 15.4+ / Tahoe `[[NSPasteboard generalPasteboard] accessBehavior]`, returning
/// `None` on earlier macOS releases where the selector is absent.
pub(crate) fn query_general_pasteboard_access_behavior() -> Option<isize> {
    run_pasteboard_transaction(|| {
        // SAFETY: Guards `accessBehavior` behind `respondsToSelector:` on the AppKit main thread.
        unsafe {
            let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
            if pb.is_null() {
                return None;
            }
            let access_sel = sel(c"accessBehavior");
            if !msg_bool1_ptr(pb, sel(c"respondsToSelector:"), access_sel) {
                return None;
            }
            Some(msg_isize0(pb, access_sel))
        }
    })
    .flatten()
}

pub(crate) fn read_general_pasteboard_types() -> Vec<String> {
    run_pasteboard_transaction(|| {
        // SAFETY: Reads `[NSPasteboard generalPasteboard].types` on the AppKit main thread.
        unsafe {
            let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
            if pb.is_null() {
                return Vec::new();
            }
            read_types_from_pasteboard_ptr(pb)
        }
    })
    .unwrap_or_default()
}

unsafe fn read_types_from_pasteboard_ptr(pb: *mut c_void) -> Vec<String> {
    // SAFETY: Caller guarantees `pb` is a live `NSPasteboard*` within an autorelease pool.
    unsafe {
        let types = msg_ptr0(pb, sel(c"types"));
        if !is_nsarray_instance(types) {
            return Vec::new();
        }
        let count = msg_usize0(types, sel(c"count")).min(512);
        let obj_at = sel(c"objectAtIndex:");
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let item = msg_ptr1_usize(types, obj_at, i);
            if let Some(name) = nsstring_to_rust_lossless(item) {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_owned());
                }
            }
        }
        out
    }
}

/// Reads file URLs (or legacy filename plists) from the live `NSPasteboard*` on the main thread.
unsafe fn read_pasteboard_files(
    pb: *mut c_void,
    formats: &[String],
    read_files: bool,
) -> Vec<String> {
    if !read_files {
        return Vec::new();
    }
    // SAFETY: Caller guarantees `pb` is a live `NSPasteboard*` and `formats` are its type names.
    unsafe {
        let mut files = Vec::new();
        if let Some(&file_uti_name) =
            select_declared_macos_pasteboard_utis(formats, MACOS_FILE_URL_PASTEBOARD_TYPES).first()
            && let Some(file_uti) = rust_to_nsstring(file_uti_name)
        {
            let items = msg_ptr0(pb, sel(c"pasteboardItems"));
            if is_nsarray_instance(items) {
                let item_count = msg_usize0(items, sel(c"count")).min(4_096);
                let obj_at = sel(c"objectAtIndex:");
                let str_for_type = sel(c"stringForType:");
                let url_cls = cls(c"NSURL");
                let url_with_str = sel(c"URLWithString:");
                let file_path_url_sel = sel(c"filePathURL");
                let path_sel = sel(c"path");

                for i in 0..item_count {
                    let pb_item = msg_ptr1_usize(items, obj_at, i);
                    let url_ns_str = msg_ptr1_ptr(pb_item, str_for_type, file_uti.cast_const());
                    if !is_nsstring_instance(url_ns_str) {
                        continue;
                    }
                    let ns_url = msg_ptr1_ptr(url_cls, url_with_str, url_ns_str.cast_const());
                    if ns_url.is_null() {
                        continue;
                    }
                    let resolved_url = {
                        let fp = msg_ptr0(ns_url, file_path_url_sel);
                        if fp.is_null() { ns_url } else { fp }
                    };
                    let path_ns = msg_ptr0(resolved_url, path_sel);
                    if let Some(p) =
                        nsstring_to_rust_bounded(path_ns, MAX_MACOS_FILE_PATH_BYTES).into_ready()
                        && !p.trim().is_empty()
                    {
                        files.push(p);
                    }
                }
            }
        }
        if files.is_empty()
            && let Some(&legacy_uti_name) = select_declared_macos_pasteboard_utis(
                formats,
                MACOS_LEGACY_FILENAMES_PASTEBOARD_TYPES,
            )
            .first()
            && let Some(legacy_uti) = rust_to_nsstring(legacy_uti_name)
        {
            let raw_plist_data = msg_ptr1_ptr(pb, sel(c"dataForType:"), legacy_uti.cast_const());
            let plist = if is_nsdata_instance(raw_plist_data) {
                msg_property_list_from_data(raw_plist_data)
            } else {
                std::ptr::null_mut()
            };
            if is_nsarray_instance(plist) {
                let count = msg_usize0(plist, sel(c"count")).min(4_096);
                let obj_at = sel(c"objectAtIndex:");
                for i in 0..count {
                    let elem = msg_ptr1_usize(plist, obj_at, i);
                    if let Some(p) =
                        nsstring_to_rust_bounded(elem, MAX_MACOS_FILE_PATH_BYTES).into_ready()
                        && !p.trim().is_empty()
                    {
                        files.push(p);
                    }
                }
            }
        }

        files
    }
}

/// Snapshots raw pasteboard formats, file URLs, text/data fields, and native formats on the main thread.
unsafe fn snapshot_pasteboard_main_thread(
    expected_revision: Option<u64>,
    check_confidential: bool,
    max_text_bytes: usize,
    max_image_bytes: usize,
    collect_native_raw: bool,
) -> Result<RawMainThreadSnapshot, RawMainThreadReadError> {
    // SAFETY: Snapshots raw pasteboard pointers/bytes on the AppKit main thread inside a
    // fresh autorelease pool; UTF-16/lossy text decoding runs after returning to the worker.
    unsafe {
        let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
        if pb.is_null() {
            return Err(RawMainThreadReadError::Unavailable);
        }
        let change_sel = sel(c"changeCount");
        let change_before = u64::try_from(msg_isize0(pb, change_sel)).ok();
        if expected_revision.is_some() && change_before != expected_revision {
            return Err(RawMainThreadReadError::TornChangeCount);
        }
        let formats = read_types_from_pasteboard_ptr(pb);
        let plan = plan_macos_pasteboard_read(&formats, check_confidential, collect_native_raw);
        if plan.block_confidential {
            return Err(RawMainThreadReadError::ConfidentialBlocked);
        }

        let files = read_pasteboard_files(pb, &formats, plan.read_files);

        let str_for_type = sel(c"stringForType:");
        let data_for_type = sel(c"dataForType:");

        let snapshot_first_text = |candidates: &[&'static str],
                                   limit: usize|
         -> MacosBoundedReadOutcome<CapturedTextField> {
            for &candidate in candidates {
                if !formats.iter().any(|f| f.eq_ignore_ascii_case(candidate)) {
                    continue;
                }
                let Some(uti) = rust_to_nsstring(candidate) else {
                    continue;
                };
                match nsstring_to_rust_bounded(
                    msg_ptr1_ptr(pb, str_for_type, uti.cast_const()),
                    limit,
                ) {
                    MacosBoundedReadOutcome::Ready(s) => {
                        return MacosBoundedReadOutcome::Ready(CapturedTextField::Decoded(s));
                    }
                    MacosBoundedReadOutcome::Oversized => {
                        return MacosBoundedReadOutcome::Oversized;
                    }
                    MacosBoundedReadOutcome::EmptyOrInvalid => {
                        if !is_macos_utf16_pasteboard_uti(candidate) {
                            continue;
                        }
                        match nsdata_to_vec_bounded(
                            msg_ptr1_ptr(pb, data_for_type, uti.cast_const()),
                            macos_utf16_raw_byte_budget(limit),
                        ) {
                            MacosBoundedReadOutcome::Ready(bytes) => {
                                return MacosBoundedReadOutcome::Ready(
                                    CapturedTextField::RawUtf16 {
                                        uti_name: candidate,
                                        bytes,
                                    },
                                );
                            }
                            MacosBoundedReadOutcome::Oversized => {
                                return MacosBoundedReadOutcome::Oversized;
                            }
                            MacosBoundedReadOutcome::EmptyOrInvalid => {}
                        }
                    }
                }
            }
            MacosBoundedReadOutcome::EmptyOrInvalid
        };

        let snapshot_first_data =
            |candidates: &[&str], limit: usize| -> MacosBoundedReadOutcome<Vec<u8>> {
                read_first_declared_macos_uti(&formats, candidates, |uti_name| {
                    let Some(uti) = rust_to_nsstring(uti_name) else {
                        return MacosBoundedReadOutcome::EmptyOrInvalid;
                    };
                    nsdata_to_vec_bounded(msg_ptr1_ptr(pb, data_for_type, uti.cast_const()), limit)
                })
            };

        let plain_text = if plan.read_plain_text {
            snapshot_first_text(MACOS_PLAIN_TEXT_PASTEBOARD_TYPES, max_text_bytes).into_ready()
        } else {
            None
        };

        let html = if plan.read_html {
            snapshot_first_text(MACOS_HTML_PASTEBOARD_TYPES, max_text_bytes).into_ready()
        } else {
            None
        };

        let rtf_bytes = if plan.read_rtf {
            snapshot_first_data(MACOS_RTF_PASTEBOARD_TYPES, max_text_bytes).into_ready()
        } else {
            None
        };

        let png_outcome = if plan.read_png {
            snapshot_first_data(MACOS_PNG_PASTEBOARD_TYPES, max_image_bytes)
        } else {
            MacosBoundedReadOutcome::EmptyOrInvalid
        };

        let raw_tiff = if should_fallback_to_macos_tiff(plan.allow_tiff_fallback, &png_outcome) {
            snapshot_first_data(MACOS_TIFF_PASTEBOARD_TYPES, max_image_bytes).into_ready()
        } else {
            None
        };
        let native_png = png_outcome.into_ready();

        let mut collector = NativeFormatBudgetCollector::new(OsKind::MacOs);
        if plan.collect_native_raw {
            let length_sel = sel(c"length");
            for fmt in &formats {
                let remaining = collector.remaining_budget_bytes();
                if remaining == 0 || !collector.can_accept_name(fmt) {
                    continue;
                }
                let Some(ns_uti) = rust_to_nsstring(fmt) else {
                    continue;
                };
                let ns_data = msg_ptr1_ptr(pb, data_for_type, ns_uti.cast_const());
                if !is_nsdata_instance(ns_data) {
                    continue;
                }
                let byte_len = msg_usize0(ns_data, length_sel);
                if !collector.can_accept_len(byte_len) {
                    continue;
                }
                let limit = remaining.min(MAX_SINGLE_NATIVE_FORMAT_BYTES);
                if let Some(bytes) = nsdata_to_vec(ns_data, limit) {
                    let _ = collector.try_push(fmt.clone(), bytes);
                }
            }
        }

        let change_after = u64::try_from(msg_isize0(pb, change_sel)).ok();
        if is_pasteboard_change_count_torn(change_before, change_after) {
            return Err(RawMainThreadReadError::TornChangeCount);
        }

        Ok(RawMainThreadSnapshot {
            formats,
            os_confidential: plan.os_confidential,
            deferred_word_link_object: plan.deferred_word_link_object,
            files,
            plain_text,
            html,
            rtf_bytes,
            native_png,
            raw_tiff,
            native_formats: collector.finish(),
        })
    }
}

pub(crate) fn read_pasteboard_raw(
    expected_revision: Option<u64>,
    check_confidential: bool,
    max_text_bytes: usize,
    max_image_bytes: usize,
    collect_native_raw: bool,
) -> MacosPasteboardReadResult {
    let outcome = run_pasteboard_transaction(move || {
        // SAFETY: Snapshots raw pasteboard pointers/bytes on the AppKit main thread inside a
        // fresh autorelease pool; UTF-16/lossy text decoding runs after returning to the worker.
        unsafe {
            snapshot_pasteboard_main_thread(
                expected_revision,
                check_confidential,
                max_text_bytes,
                max_image_bytes,
                collect_native_raw,
            )
        }
    })
    .unwrap_or(Err(RawMainThreadReadError::Unavailable));

    match outcome {
        Err(RawMainThreadReadError::Unavailable) => MacosPasteboardReadResult::Unavailable,
        Err(RawMainThreadReadError::ConfidentialBlocked) => {
            MacosPasteboardReadResult::ConfidentialBlocked
        }
        Err(RawMainThreadReadError::TornChangeCount) => MacosPasteboardReadResult::TornChangeCount,
        Ok(snap) => {
            // Decode UTF-16 fallbacks and RTF UTF-8 off the AppKit main thread.
            let plain_text = snap
                .plain_text
                .and_then(|field| field.decode_off_main_thread(max_text_bytes));
            let html = snap
                .html
                .and_then(|field| field.decode_off_main_thread(max_text_bytes));
            let rtf = snap
                .rtf_bytes
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .filter(|s| !s.is_empty());

            MacosPasteboardReadResult::Ready(MacosRawPasteboard {
                formats: snap.formats,
                os_confidential: snap.os_confidential,
                deferred_word_link_object: snap.deferred_word_link_object,
                files: snap.files,
                plain_text,
                html,
                rtf,
                native_png: snap.native_png,
                raw_tiff: snap.raw_tiff,
                native_formats: snap.native_formats,
            })
        }
    }
}

pub(crate) fn convert_tiff_to_png_with_dims(
    tiff_bytes: &[u8],
    max_image_bytes: usize,
) -> Option<(Vec<u8>, u32, u32)> {
    let _pool = AutoreleasePool::new();
    // SAFETY: Converts detached `NSData` TIFF bytes via `NSBitmapImageRep` into PNG bytes on the
    // worker thread without touching `NSPasteboard`.
    let png_bytes = unsafe {
        let tiff_data = slice_to_nsdata(tiff_bytes)?;
        let rep = msg_ptr1_ptr(
            cls(c"NSBitmapImageRep"),
            sel(c"imageRepWithData:"),
            tiff_data.cast_const(),
        );
        if rep.is_null() {
            return None;
        }
        let empty_dict = msg_ptr0(cls(c"NSDictionary"), sel(c"dictionary"));
        let png_data = msg_ptr2_usize_ptr(
            rep,
            sel(c"representationUsingType:properties:"),
            NS_BITMAP_IMAGE_FILE_TYPE_PNG,
            empty_dict,
        );
        nsdata_to_vec(png_data, max_image_bytes)?
    };
    let (w, h) = read_png_ihdr_dimensions(&png_bytes)?;
    Some((png_bytes, w, h))
}

pub(crate) fn clear_general_pasteboard() -> Result<(), PlatformError> {
    run_pasteboard_transaction(|| {
        // SAFETY: Invokes `[[NSPasteboard generalPasteboard] clearContents]` on the AppKit main thread.
        unsafe {
            let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
            if pb.is_null() {
                return Err(PlatformError::clipboard(
                    "NSPasteboard.generalPasteboard unavailable".to_owned(),
                ));
            }
            let _ = msg_isize0(pb, sel(c"clearContents"));
        }
        Ok(())
    })
    .unwrap_or_else(|| {
        Err(PlatformError::clipboard(
            "main-queue pasteboard clear handoff aborted".to_owned(),
        ))
    })
}

unsafe fn prepare_pasteboard_for_write(pb: *mut c_void, options: usize) {
    // SAFETY: Calls `prepareForNewContentsWithOptions:` (macOS 10.12+) without following up with
    // `clearContents`, falling back to `clearContents` only if the selector is unavailable.
    unsafe {
        let prepare_sel = sel(c"prepareForNewContentsWithOptions:");
        if msg_bool1_ptr(pb, sel(c"respondsToSelector:"), prepare_sel) {
            let _ = msg_usize1_usize(pb, prepare_sel, options);
        } else {
            let _ = msg_isize0(pb, sel(c"clearContents"));
        }
    }
}

fn filter_macos_native_formats_off_main_thread(
    native_formats: &[CapturedNativeFormat],
) -> Vec<(String, Vec<u8>)> {
    let mut seen_types: Vec<String> = Vec::new();
    let mut total_written: usize = 0;
    let mut filtered = Vec::new();

    for nf in native_formats {
        if nf.os_kind != OsKind::MacOs {
            continue;
        }
        let trimmed = nf.format_name.trim();
        if trimmed.is_empty()
            || nf.bytes.is_empty()
            || nf.bytes.len() > MAX_SINGLE_NATIVE_FORMAT_BYTES
            || is_forbidden_native_raw_format(trimmed)
            || seen_types
                .iter()
                .any(|prev| prev.eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        let Some(next_total) = total_written.checked_add(nf.bytes.len()) else {
            continue;
        };
        if next_total > MAX_TOTAL_NATIVE_BATCH_BYTES {
            continue;
        }
        seen_types.push(trimmed.to_owned());
        total_written = next_total;
        filtered.push((trimmed.to_owned(), nf.bytes.clone()));
    }
    filtered
}

unsafe fn populate_filtered_native_formats_on_target(
    target: *mut c_void,
    set_data: *mut c_void,
    filtered_formats: &[(String, Vec<u8>)],
) {
    for (uti_name, bytes) in filtered_formats {
        // SAFETY: Caller supplies a live `NSPasteboardItem*` inside an active autorelease pool.
        unsafe {
            if let (Some(ns_raw), Some(ns_uti)) =
                (slice_to_nsdata(bytes), rust_to_nsstring(uti_name))
            {
                let _ = msg_bool2_ptr_ptr(target, set_data, ns_raw, ns_uti);
            }
        }
    }
}

unsafe fn populate_confidential_markers_on_target(
    target: *mut c_void,
    set_data: *mut c_void,
) -> Result<(), PlatformError> {
    for marker in macos_emitted_confidential_markers() {
        // SAFETY: Encodes marker bytes and UTI inside an active autorelease pool and writes them
        // onto the target `NSPasteboardItem`.
        unsafe {
            let ns_data = slice_to_nsdata(marker.payload).ok_or_else(|| {
                PlatformError::clipboard(format!(
                    "encode NSData for macOS privacy UTI `{}` failed",
                    marker.format_name
                ))
            })?;
            let ns_uti = rust_to_nsstring(marker.format_name).ok_or_else(|| {
                PlatformError::clipboard(format!(
                    "encode macOS privacy UTI `{}` failed",
                    marker.format_name
                ))
            })?;
            if !msg_bool2_ptr_ptr(target, set_data, ns_data, ns_uti) {
                return Err(PlatformError::clipboard(format!(
                    "NSPasteboard setData:forType: `{}` failed",
                    marker.format_name
                )));
            }
        }
    }
    Ok(())
}

enum PreparedWritePrimary {
    Text(String),
    RichText {
        plain: String,
        clean_html: Option<String>,
        rtf: Option<String>,
    },
    Image {
        png_bytes: Vec<u8>,
        first_staged_path: Option<String>,
    },
    Files(Vec<String>),
}

fn prepare_write_primary_off_main_thread(
    payload: &ClipboardPayload,
    staged_file_paths: &[String],
) -> PreparedWritePrimary {
    match payload {
        ClipboardPayload::Text { plain } => PreparedWritePrimary::Text(plain.clone()),
        ClipboardPayload::RichText { plain, html, rtf } => {
            let clean_html = html
                .as_deref()
                .map(normalize_html_for_clipboard_write)
                .filter(|s| !s.is_empty());
            let clean_rtf = rtf.as_ref().filter(|s| !s.is_empty()).cloned();
            PreparedWritePrimary::RichText {
                plain: plain.clone(),
                clean_html,
                rtf: clean_rtf,
            }
        }
        ClipboardPayload::Image { png_bytes, .. } => {
            let first_staged_path = staged_file_paths
                .iter()
                .map(|p| p.trim())
                .find(|p| !p.is_empty())
                .map(str::to_owned);
            PreparedWritePrimary::Image {
                png_bytes: png_bytes.clone(),
                first_staged_path,
            }
        }
        ClipboardPayload::Files { paths } => {
            let valid_paths = paths
                .iter()
                .map(|p| p.trim())
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect();
            PreparedWritePrimary::Files(valid_paths)
        }
    }
}

fn write_pasteboard_transaction(
    payload: &ClipboardPayload,
    native_formats: &[CapturedNativeFormat],
    staged_file_paths: &[String],
    sensitivity: ClipboardSensitivity,
) -> Result<(), PlatformError> {
    // Perform HTML normalization and native-format budget filtering before entering the main thread.
    let prepared = prepare_write_primary_off_main_thread(payload, staged_file_paths);
    let filtered_native = filter_macos_native_formats_off_main_thread(native_formats);
    let write_plan = plan_macos_pasteboard_write(
        matches!(prepared, PreparedWritePrimary::Files(_)),
        sensitivity,
    );
    debug_assert!(!write_plan.call_clear_contents_after_prepare);

    run_pasteboard_transaction(move || {
        // SAFETY: Commits prepared pasteboard representations and privacy markers atomically via
        // `writeObjects:` on the AppKit main thread inside an active autorelease pool.
        unsafe {
            let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
            if pb.is_null() {
                return Err(PlatformError::clipboard(
                    "NSPasteboard.generalPasteboard unavailable".to_owned(),
                ));
            }
            let set_str = sel(c"setString:forType:");
            let set_data = sel(c"setData:forType:");

            if let PreparedWritePrimary::Files(paths) = &prepared {
                let arr = msg_ptr0(cls(c"NSMutableArray"), sel(c"array"));
                let add_obj = sel(c"addObject:");
                let url_cls = cls(c"NSURL");
                let file_url_sel = sel(c"fileURLWithPath:");
                let abs_str_sel = sel(c"absoluteString");
                let pb_item_cls = cls(c"NSPasteboardItem");
                let alloc_sel = sel(c"alloc");
                let init_sel = sel(c"init");
                let autorelease_sel = sel(c"autorelease");
                let file_url_uti = rust_to_nsstring("public.file-url").ok_or_else(|| {
                    PlatformError::clipboard("encode file-url UTI failed".to_owned())
                })?;
                let mut first_item: *mut c_void = std::ptr::null_mut();

                for trimmed in paths {
                    let Some(ns_path) = rust_to_nsstring(trimmed) else {
                        continue;
                    };
                    let ns_url = msg_ptr1_ptr(url_cls, file_url_sel, ns_path.cast_const());
                    if ns_url.is_null() {
                        continue;
                    }
                    let abs_str = msg_ptr0(ns_url, abs_str_sel);
                    if abs_str.is_null() {
                        continue;
                    }
                    let pb_item = msg_ptr0(
                        msg_ptr0(msg_ptr0(pb_item_cls, alloc_sel), init_sel),
                        autorelease_sel,
                    );
                    if pb_item.is_null() {
                        continue;
                    }
                    if msg_bool2_ptr_ptr(pb_item, set_str, abs_str, file_url_uti) {
                        if first_item.is_null() {
                            first_item = pb_item;
                        }
                        msg_void1_ptr(arr, add_obj, pb_item);
                    }
                }

                if first_item.is_null() || msg_usize0(arr, sel(c"count")) == 0 {
                    return Err(PlatformError::clipboard(
                        "NSPasteboard writeObjects: no valid file URLs to write".to_owned(),
                    ));
                }
                populate_filtered_native_formats_on_target(first_item, set_data, &filtered_native);
                if write_plan.attach_confidential_markers {
                    populate_confidential_markers_on_target(first_item, set_data)?;
                }
                prepare_pasteboard_for_write(pb, write_plan.prepare_options);
                if !msg_bool1_ptr(pb, sel(c"writeObjects:"), arr) {
                    return Err(PlatformError::clipboard(
                        "NSPasteboard writeObjects: file items failed".to_owned(),
                    ));
                }
                return Ok(());
            }

            let item_alloc = msg_ptr0(cls(c"NSPasteboardItem"), sel(c"alloc"));
            let item = msg_ptr0(msg_ptr0(item_alloc, sel(c"init")), sel(c"autorelease"));
            if item.is_null() {
                return Err(PlatformError::clipboard(
                    "allocate NSPasteboardItem failed".to_owned(),
                ));
            }

            match &prepared {
                PreparedWritePrimary::Text(plain) => {
                    let ns_str = rust_to_nsstring(plain).ok_or_else(|| {
                        PlatformError::clipboard("encode UTF-8 text failed".to_owned())
                    })?;
                    let uti = rust_to_nsstring("public.utf8-plain-text")
                        .ok_or_else(|| PlatformError::clipboard("encode UTI failed".to_owned()))?;
                    if !msg_bool2_ptr_ptr(item, set_str, ns_str, uti) {
                        return Err(PlatformError::clipboard(
                            "NSPasteboardItem setString:forType: failed".to_owned(),
                        ));
                    }
                }
                PreparedWritePrimary::RichText {
                    plain,
                    clean_html,
                    rtf,
                } => {
                    let mut wrote_plain = false;
                    let mut wrote_html = false;
                    let mut wrote_rtf = false;
                    if let (Some(ns_str), Some(uti)) = (
                        rust_to_nsstring(plain),
                        rust_to_nsstring("public.utf8-plain-text"),
                    ) {
                        wrote_plain = msg_bool2_ptr_ptr(item, set_str, ns_str, uti);
                    }
                    if let Some(clean) = clean_html
                        && let (Some(ns_html), Some(uti)) =
                            (rust_to_nsstring(clean), rust_to_nsstring("public.html"))
                    {
                        wrote_html = msg_bool2_ptr_ptr(item, set_str, ns_html, uti);
                    }
                    if let Some(r) = rtf
                        && let (Some(ns_rtf), Some(uti)) = (
                            slice_to_nsdata(r.as_bytes()),
                            rust_to_nsstring("public.rtf"),
                        )
                    {
                        wrote_rtf = msg_bool2_ptr_ptr(item, set_data, ns_rtf, uti);
                    }
                    validate_macos_richtext_write_outcome(wrote_plain, wrote_html, wrote_rtf)?;
                }
                PreparedWritePrimary::Image {
                    png_bytes,
                    first_staged_path,
                } => {
                    let ns_png = slice_to_nsdata(png_bytes).ok_or_else(|| {
                        PlatformError::clipboard("encode NSData failed".to_owned())
                    })?;
                    let uti = rust_to_nsstring("public.png").ok_or_else(|| {
                        PlatformError::clipboard("encode PNG UTI failed".to_owned())
                    })?;
                    if !msg_bool2_ptr_ptr(item, set_data, ns_png, uti) {
                        return Err(PlatformError::clipboard(
                            "NSPasteboardItem setData:forType: public.png failed".to_owned(),
                        ));
                    }
                    if let Some(first_path) = first_staged_path
                        && let Some(ns_path) = rust_to_nsstring(first_path)
                    {
                        let ns_url = msg_ptr1_ptr(
                            cls(c"NSURL"),
                            sel(c"fileURLWithPath:"),
                            ns_path.cast_const(),
                        );
                        if !ns_url.is_null() {
                            let abs_url_str = msg_ptr0(ns_url, sel(c"absoluteString"));
                            if !abs_url_str.is_null()
                                && let Some(file_uti) = rust_to_nsstring("public.file-url")
                            {
                                let _ = msg_bool2_ptr_ptr(item, set_str, abs_url_str, file_uti);
                            }
                        }
                    }
                }
                PreparedWritePrimary::Files(_) => {}
            }

            populate_filtered_native_formats_on_target(item, set_data, &filtered_native);
            if write_plan.attach_confidential_markers {
                populate_confidential_markers_on_target(item, set_data)?;
            }

            let arr = msg_ptr1_ptr(cls(c"NSArray"), sel(c"arrayWithObject:"), item.cast_const());
            prepare_pasteboard_for_write(pb, write_plan.prepare_options);
            if arr.is_null() || !msg_bool1_ptr(pb, sel(c"writeObjects:"), arr) {
                return Err(PlatformError::clipboard(
                    "NSPasteboard writeObjects: single item failed".to_owned(),
                ));
            }
        }
        Ok(())
    })
    .unwrap_or_else(|| {
        Err(PlatformError::clipboard(
            "main-queue pasteboard write handoff aborted".to_owned(),
        ))
    })
}

pub(crate) fn write_pasteboard_payload(payload: &ClipboardPayload) -> Result<(), PlatformError> {
    write_pasteboard_transaction(payload, &[], &[], ClipboardSensitivity::Standard)
}

pub(crate) fn write_pasteboard_batch(batch: &ClipboardWriteBatch) -> Result<(), PlatformError> {
    write_pasteboard_transaction(
        &batch.primary,
        &batch.native_formats,
        &batch.staged_file_paths,
        batch.sensitivity,
    )
}
