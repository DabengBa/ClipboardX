//! macOS AppKit `NSPasteboard` atomic read/write FFI helpers.
//!
//! Uses `prepareForNewContentsWithOptions:` (with `NSPasteboardContentsCurrentHostOnly` for
//! confidential payloads so Universal Clipboard Handoff never leaks secrets across devices)
//! without following up with `clearContents`, and packs all canonical UTIs, custom native
//! formats, and privacy markers into a single `NSPasteboardItem` committed atomically via
//! `writeObjects:`.

use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard};

use cbx_model::{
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

use super::objc::{
    AutoreleasePool, cls, is_nsarray_instance, is_nsdata_instance, is_nsstring_instance,
    msg_bool1_ptr, msg_bool2_ptr_ptr, msg_isize0, msg_property_list_from_data, msg_ptr0,
    msg_ptr1_ptr, msg_ptr1_usize, msg_ptr2_usize_ptr, msg_usize0, msg_usize1_usize, msg_void0,
    msg_void1_ptr, nsdata_to_vec, nsdata_to_vec_bounded, nsstring_to_rust_bounded,
    nsstring_to_rust_lossless, rust_to_nsstring, sel, slice_to_nsdata,
};

/// Serializes all process-wide access to `[NSPasteboard generalPasteboard]` so background
/// clipboard monitoring never races with main-thread or autofill pasteboard writes.
static GENERAL_PASTEBOARD_LOCK: Mutex<()> = Mutex::new(());

fn lock_general_pasteboard() -> MutexGuard<'static, ()> {
    match GENERAL_PASTEBOARD_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// `NSPasteboardContentsOptions`: empty options (allow standard Universal Clipboard sync).
pub(crate) const NS_PASTEBOARD_CONTENTS_OPTIONS_NONE: usize = 0;
/// `NSPasteboardContentsCurrentHostOnly` (`1 << 0`): confines contents to the local Mac so
/// Universal Clipboard Handoff never transmits vault secrets to nearby Apple devices.
pub(crate) const NS_PASTEBOARD_CONTENTS_CURRENT_HOST_ONLY: usize = 1 << 0;

const NS_BITMAP_IMAGE_FILE_TYPE_PNG: usize = 4;
const MAX_MACOS_FILE_PATH_BYTES: usize = 32_768;

/// Pure planning structure describing how a macOS pasteboard write transaction should prepare
/// `NSPasteboard` options and whether it commits atomically via a single `NSPasteboardItem`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MacosPasteboardWritePlan {
    pub(crate) prepare_options: usize,
    pub(crate) call_clear_contents_after_prepare: bool,
    pub(crate) use_single_pasteboard_item: bool,
    pub(crate) attach_confidential_markers: bool,
}

/// Computes the deterministic AppKit write plan for `(payload, sensitivity)`.
///
/// Confidential payloads always set `NSPasteboardContentsCurrentHostOnly` and never invoke
/// `clearContents` afterwards (which would reset `prepareForNewContentsWithOptions:`). Non-file
/// payloads always bundle every representation and privacy marker into a single `NSPasteboardItem`
/// so observers see all UTIs atomically in one `changeCount` increment.
pub(crate) const fn plan_macos_pasteboard_write(
    is_file_list: bool,
    sensitivity: ClipboardSensitivity,
) -> MacosPasteboardWritePlan {
    let confidential = sensitivity.is_confidential();
    MacosPasteboardWritePlan {
        prepare_options: if confidential {
            NS_PASTEBOARD_CONTENTS_CURRENT_HOST_ONLY
        } else {
            NS_PASTEBOARD_CONTENTS_OPTIONS_NONE
        },
        call_clear_contents_after_prepare: false,
        use_single_pasteboard_item: !is_file_list,
        attach_confidential_markers: confidential,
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

pub(crate) fn general_pasteboard_change_count() -> Option<u64> {
    let _pb_lock = lock_general_pasteboard();
    let _pool = AutoreleasePool::new();
    // SAFETY: Queries `[[NSPasteboard generalPasteboard] changeCount]` (`NSInteger`).
    let count = unsafe {
        let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
        if pb.is_null() {
            return None;
        }
        msg_isize0(pb, sel(c"changeCount"))
    };
    u64::try_from(count).ok()
}

/// Queries macOS 15.4+ / Tahoe `[[NSPasteboard generalPasteboard] accessBehavior]`, returning
/// `None` on earlier macOS releases where the selector is absent.
pub(crate) fn query_general_pasteboard_access_behavior() -> Option<isize> {
    let _pb_lock = lock_general_pasteboard();
    let _pool = AutoreleasePool::new();
    // SAFETY: Guards `accessBehavior` behind `respondsToSelector:` so older AppKit runtimes never
    // raise an unrecognized-selector exception.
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
}

pub(crate) fn read_general_pasteboard_types() -> Vec<String> {
    let _pb_lock = lock_general_pasteboard();
    let _pool = AutoreleasePool::new();
    // SAFETY: Reads `[NSPasteboard generalPasteboard].types` inside an active autorelease pool.
    unsafe {
        let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
        if pb.is_null() {
            return Vec::new();
        }
        read_types_from_pasteboard_ptr(pb)
    }
}

unsafe fn read_types_from_pasteboard_ptr(pb: *mut c_void) -> Vec<String> {
    // SAFETY: Caller guarantees `pb` is a live `NSPasteboard*` within an autorelease pool.
    unsafe {
        let types = msg_ptr0(pb, sel(c"types"));
        if !is_nsarray_instance(types) {
            return Vec::new();
        }
        let count = msg_usize0(types, sel(c"count"));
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

pub(crate) fn read_pasteboard_raw(
    check_confidential: bool,
    max_text_bytes: usize,
    max_image_bytes: usize,
    collect_native_raw: bool,
) -> MacosPasteboardReadResult {
    let _pb_lock = lock_general_pasteboard();
    let _pool = AutoreleasePool::new();
    // SAFETY: Reads `NSPasteboard.generalPasteboard` types, changeCount, items, strings, and data
    // buffers within a single autorelease pool scope on this thread.
    unsafe {
        let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
        if pb.is_null() {
            return MacosPasteboardReadResult::Unavailable;
        }
        let change_sel = sel(c"changeCount");
        let change_before = u64::try_from(msg_isize0(pb, change_sel)).ok();
        let formats = read_types_from_pasteboard_ptr(pb);
        let plan = plan_macos_pasteboard_read(&formats, check_confidential, collect_native_raw);
        if plan.block_confidential {
            return MacosPasteboardReadResult::ConfidentialBlocked;
        }

        let mut files = Vec::new();
        if plan.read_files {
            if let Some(&file_uti_name) =
                select_declared_macos_pasteboard_utis(&formats, MACOS_FILE_URL_PASTEBOARD_TYPES)
                    .first()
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
                            nsstring_to_rust_bounded(path_ns, MAX_MACOS_FILE_PATH_BYTES)
                                .into_ready()
                            && !p.trim().is_empty()
                        {
                            files.push(p);
                        }
                    }
                }
            }
            if files.is_empty()
                && let Some(&legacy_uti_name) = select_declared_macos_pasteboard_utis(
                    &formats,
                    MACOS_LEGACY_FILENAMES_PASTEBOARD_TYPES,
                )
                .first()
                && let Some(legacy_uti) = rust_to_nsstring(legacy_uti_name)
            {
                let raw_plist_data =
                    msg_ptr1_ptr(pb, sel(c"dataForType:"), legacy_uti.cast_const());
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
        }

        let str_for_type = sel(c"stringForType:");
        let data_for_type = sel(c"dataForType:");

        let read_first_string =
            |candidates: &[&str], limit: usize| -> MacosBoundedReadOutcome<String> {
                read_first_declared_macos_uti(&formats, candidates, |uti_name| {
                    let Some(uti) = rust_to_nsstring(uti_name) else {
                        return MacosBoundedReadOutcome::EmptyOrInvalid;
                    };
                    let str_outcome = nsstring_to_rust_bounded(
                        msg_ptr1_ptr(pb, str_for_type, uti.cast_const()),
                        limit,
                    );
                    if !matches!(str_outcome, MacosBoundedReadOutcome::EmptyOrInvalid)
                        || !is_macos_utf16_pasteboard_uti(uti_name)
                    {
                        return str_outcome;
                    }
                    match nsdata_to_vec_bounded(
                        msg_ptr1_ptr(pb, data_for_type, uti.cast_const()),
                        macos_utf16_raw_byte_budget(limit),
                    ) {
                        MacosBoundedReadOutcome::Ready(raw) => {
                            decode_macos_utf16_pasteboard_bytes(uti_name, &raw, limit)
                        }
                        MacosBoundedReadOutcome::Oversized => MacosBoundedReadOutcome::Oversized,
                        MacosBoundedReadOutcome::EmptyOrInvalid => {
                            MacosBoundedReadOutcome::EmptyOrInvalid
                        }
                    }
                })
            };

        let read_first_data =
            |candidates: &[&str], limit: usize| -> MacosBoundedReadOutcome<Vec<u8>> {
                read_first_declared_macos_uti(&formats, candidates, |uti_name| {
                    let Some(uti) = rust_to_nsstring(uti_name) else {
                        return MacosBoundedReadOutcome::EmptyOrInvalid;
                    };
                    nsdata_to_vec_bounded(msg_ptr1_ptr(pb, data_for_type, uti.cast_const()), limit)
                })
            };

        let plain_text = if plan.read_plain_text {
            read_first_string(MACOS_PLAIN_TEXT_PASTEBOARD_TYPES, max_text_bytes).into_ready()
        } else {
            None
        };

        let html = if plan.read_html {
            read_first_string(MACOS_HTML_PASTEBOARD_TYPES, max_text_bytes).into_ready()
        } else {
            None
        };

        let rtf = if plan.read_rtf {
            read_first_data(MACOS_RTF_PASTEBOARD_TYPES, max_text_bytes)
                .into_ready()
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        let png_outcome = if plan.read_png {
            read_first_data(MACOS_PNG_PASTEBOARD_TYPES, max_image_bytes)
        } else {
            MacosBoundedReadOutcome::EmptyOrInvalid
        };

        let raw_tiff = if should_fallback_to_macos_tiff(plan.allow_tiff_fallback, &png_outcome) {
            read_first_data(MACOS_TIFF_PASTEBOARD_TYPES, max_image_bytes).into_ready()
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
            return MacosPasteboardReadResult::TornChangeCount;
        }

        MacosPasteboardReadResult::Ready(MacosRawPasteboard {
            formats,
            os_confidential: plan.os_confidential,
            deferred_word_link_object: plan.deferred_word_link_object,
            files,
            plain_text,
            html,
            rtf,
            native_png,
            raw_tiff,
            native_formats: collector.finish(),
        })
    }
}

pub(crate) fn convert_tiff_to_png_with_dims(
    tiff_bytes: &[u8],
    max_image_bytes: usize,
) -> Option<(Vec<u8>, u32, u32)> {
    let _pool = AutoreleasePool::new();
    // SAFETY: Converts `NSData` TIFF bytes via AppKit `NSBitmapImageRep` into PNG bytes.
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
    let _pb_lock = lock_general_pasteboard();
    let _pool = AutoreleasePool::new();
    // SAFETY: Invokes `[[NSPasteboard generalPasteboard] clearContents]`.
    unsafe {
        let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
        if pb.is_null() {
            return Err(PlatformError::Clipboard(
                "NSPasteboard.generalPasteboard unavailable".to_owned(),
            ));
        }
        let _ = msg_isize0(pb, sel(c"clearContents"));
    }
    Ok(())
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

unsafe fn populate_native_formats_on_target(
    target: *mut c_void,
    set_data: *mut c_void,
    native_formats: &[CapturedNativeFormat],
) {
    let mut seen_types: Vec<&str> = Vec::new();
    let mut total_written: usize = 0;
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
        // SAFETY: Caller supplies a live `NSPasteboardItem*` or `NSPasteboard*` responding to
        // `setData:forType:` inside an active autorelease pool.
        unsafe {
            if let (Some(ns_raw), Some(ns_uti)) =
                (slice_to_nsdata(&nf.bytes), rust_to_nsstring(trimmed))
            {
                let _ = msg_bool2_ptr_ptr(target, set_data, ns_raw, ns_uti);
                seen_types.push(trimmed);
                total_written = next_total;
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
        // onto the target `NSPasteboardItem` / `NSPasteboard`.
        unsafe {
            let ns_data = slice_to_nsdata(marker.payload).ok_or_else(|| {
                PlatformError::Clipboard(format!(
                    "encode NSData for macOS privacy UTI `{}` failed",
                    marker.format_name
                ))
            })?;
            let ns_uti = rust_to_nsstring(marker.format_name).ok_or_else(|| {
                PlatformError::Clipboard(format!(
                    "encode macOS privacy UTI `{}` failed",
                    marker.format_name
                ))
            })?;
            if !msg_bool2_ptr_ptr(target, set_data, ns_data, ns_uti) {
                return Err(PlatformError::Clipboard(format!(
                    "NSPasteboard setData:forType: `{}` failed",
                    marker.format_name
                )));
            }
        }
    }
    Ok(())
}

fn write_pasteboard_transaction(
    payload: &ClipboardPayload,
    native_formats: &[CapturedNativeFormat],
    staged_file_paths: &[String],
    sensitivity: ClipboardSensitivity,
) -> Result<(), PlatformError> {
    let _pb_lock = lock_general_pasteboard();
    let _pool = AutoreleasePool::new();
    let write_plan = plan_macos_pasteboard_write(
        matches!(payload, ClipboardPayload::Files { .. }),
        sensitivity,
    );
    debug_assert!(!write_plan.call_clear_contents_after_prepare);

    // SAFETY: Prepares `NSPasteboard.generalPasteboard` with `prepareForNewContentsWithOptions:`
    // (setting `NSPasteboardContentsCurrentHostOnly` for confidential payloads) and commits all
    // representations and privacy markers atomically via `writeObjects:`.
    unsafe {
        let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
        if pb.is_null() {
            return Err(PlatformError::Clipboard(
                "NSPasteboard.generalPasteboard unavailable".to_owned(),
            ));
        }
        prepare_pasteboard_for_write(pb, write_plan.prepare_options);

        let set_str = sel(c"setString:forType:");
        let set_data = sel(c"setData:forType:");

        if let ClipboardPayload::Files { paths } = payload {
            // Pack each file URL into an `NSPasteboardItem` (carrying `public.file-url`), and
            // attach custom native formats + confidential privacy markers directly onto the first
            // item so a single atomic `writeObjects:` publishes all UTIs without an unprotected
            // intermediate pasteboard state or undeclared-type `setData:forType:` failure.
            let arr = msg_ptr0(cls(c"NSMutableArray"), sel(c"array"));
            let add_obj = sel(c"addObject:");
            let url_cls = cls(c"NSURL");
            let file_url_sel = sel(c"fileURLWithPath:");
            let abs_str_sel = sel(c"absoluteString");
            let pb_item_cls = cls(c"NSPasteboardItem");
            let alloc_sel = sel(c"alloc");
            let init_sel = sel(c"init");
            let autorelease_sel = sel(c"autorelease");
            let file_url_uti = rust_to_nsstring("public.file-url")
                .ok_or_else(|| PlatformError::Clipboard("encode file-url UTI failed".to_owned()))?;
            let mut first_item: *mut c_void = std::ptr::null_mut();

            for p in paths {
                let trimmed = p.trim();
                if trimmed.is_empty() {
                    continue;
                }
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
                return Err(PlatformError::Clipboard(
                    "NSPasteboard writeObjects: no valid file URLs to write".to_owned(),
                ));
            }
            populate_native_formats_on_target(first_item, set_data, native_formats);
            if write_plan.attach_confidential_markers {
                populate_confidential_markers_on_target(first_item, set_data)?;
            }
            if !msg_bool1_ptr(pb, sel(c"writeObjects:"), arr) {
                return Err(PlatformError::Clipboard(
                    "NSPasteboard writeObjects: file items failed".to_owned(),
                ));
            }
            return Ok(());
        }

        // Pack primary payload, custom native UTIs, and confidential privacy markers onto one
        // `NSPasteboardItem` so `writeObjects:` publishes all UTIs in a single atomic transaction.
        let item_alloc = msg_ptr0(cls(c"NSPasteboardItem"), sel(c"alloc"));
        let item = msg_ptr0(msg_ptr0(item_alloc, sel(c"init")), sel(c"autorelease"));
        if item.is_null() {
            return Err(PlatformError::Clipboard(
                "allocate NSPasteboardItem failed".to_owned(),
            ));
        }

        match payload {
            ClipboardPayload::Text { plain } => {
                let ns_str = rust_to_nsstring(plain).ok_or_else(|| {
                    PlatformError::Clipboard("encode UTF-8 text failed".to_owned())
                })?;
                let uti = rust_to_nsstring("public.utf8-plain-text")
                    .ok_or_else(|| PlatformError::Clipboard("encode UTI failed".to_owned()))?;
                if !msg_bool2_ptr_ptr(item, set_str, ns_str, uti) {
                    return Err(PlatformError::Clipboard(
                        "NSPasteboardItem setString:forType: failed".to_owned(),
                    ));
                }
            }
            ClipboardPayload::RichText { plain, html, rtf } => {
                let mut wrote_plain = false;
                let mut wrote_html = false;
                let mut wrote_rtf = false;
                if let (Some(ns_str), Some(uti)) = (
                    rust_to_nsstring(plain),
                    rust_to_nsstring("public.utf8-plain-text"),
                ) {
                    wrote_plain = msg_bool2_ptr_ptr(item, set_str, ns_str, uti);
                }
                if let Some(h) = html {
                    let clean_html = normalize_html_for_clipboard_write(h);
                    if !clean_html.is_empty()
                        && let (Some(ns_html), Some(uti)) = (
                            rust_to_nsstring(&clean_html),
                            rust_to_nsstring("public.html"),
                        )
                    {
                        wrote_html = msg_bool2_ptr_ptr(item, set_str, ns_html, uti);
                    }
                }
                if let Some(r) = rtf
                    && !r.is_empty()
                    && let (Some(ns_rtf), Some(uti)) = (
                        slice_to_nsdata(r.as_bytes()),
                        rust_to_nsstring("public.rtf"),
                    )
                {
                    wrote_rtf = msg_bool2_ptr_ptr(item, set_data, ns_rtf, uti);
                }
                validate_macos_richtext_write_outcome(wrote_plain, wrote_html, wrote_rtf)?;
            }
            ClipboardPayload::Image { png_bytes, .. } => {
                let ns_png = slice_to_nsdata(png_bytes)
                    .ok_or_else(|| PlatformError::Clipboard("encode NSData failed".to_owned()))?;
                let uti = rust_to_nsstring("public.png")
                    .ok_or_else(|| PlatformError::Clipboard("encode PNG UTI failed".to_owned()))?;
                if !msg_bool2_ptr_ptr(item, set_data, ns_png, uti) {
                    return Err(PlatformError::Clipboard(
                        "NSPasteboardItem setData:forType: public.png failed".to_owned(),
                    ));
                }
                if let Some(first_path) = staged_file_paths
                    .iter()
                    .map(|p| p.trim())
                    .find(|p| !p.is_empty())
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
            ClipboardPayload::Files { .. } => {}
        }

        populate_native_formats_on_target(item, set_data, native_formats);
        if write_plan.attach_confidential_markers {
            populate_confidential_markers_on_target(item, set_data)?;
        }

        let arr = msg_ptr1_ptr(cls(c"NSArray"), sel(c"arrayWithObject:"), item.cast_const());
        if arr.is_null() || !msg_bool1_ptr(pb, sel(c"writeObjects:"), arr) {
            return Err(PlatformError::Clipboard(
                "NSPasteboard writeObjects: single item failed".to_owned(),
            ));
        }
        // Keep `item` alive until after `writeObjects:` has returned (already autoreleased).
        let _ = msg_void0;
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use cbx_model::ClipboardSensitivity;

    use super::{
        NS_PASTEBOARD_CONTENTS_CURRENT_HOST_ONLY, NS_PASTEBOARD_CONTENTS_OPTIONS_NONE,
        plan_macos_pasteboard_write,
    };

    #[test]
    fn counterexample_confidential_macos_write_uses_current_host_only_and_single_atomic_item() {
        let secret = plan_macos_pasteboard_write(false, ClipboardSensitivity::Confidential);
        assert_eq!(
            secret.prepare_options,
            NS_PASTEBOARD_CONTENTS_CURRENT_HOST_ONLY
        );
        assert!(!secret.call_clear_contents_after_prepare);
        assert!(secret.use_single_pasteboard_item);
        assert!(secret.attach_confidential_markers);

        let standard = plan_macos_pasteboard_write(false, ClipboardSensitivity::Standard);
        assert_eq!(
            standard.prepare_options,
            NS_PASTEBOARD_CONTENTS_OPTIONS_NONE
        );
        assert!(!standard.call_clear_contents_after_prepare);
        assert!(standard.use_single_pasteboard_item);
        assert!(!standard.attach_confidential_markers);
    }

    #[test]
    fn property_macos_pasteboard_write_never_follows_prepare_with_clear_contents() {
        for is_file_list in [false, true] {
            for sensitivity in [
                ClipboardSensitivity::Standard,
                ClipboardSensitivity::Confidential,
            ] {
                let plan = plan_macos_pasteboard_write(is_file_list, sensitivity);
                assert!(!plan.call_clear_contents_after_prepare);
                assert_eq!(plan.use_single_pasteboard_item, !is_file_list);
                assert_eq!(
                    plan.attach_confidential_markers,
                    sensitivity.is_confidential()
                );
                assert_eq!(
                    plan.prepare_options,
                    if sensitivity.is_confidential() {
                        NS_PASTEBOARD_CONTENTS_CURRENT_HOST_ONLY
                    } else {
                        NS_PASTEBOARD_CONTENTS_OPTIONS_NONE
                    }
                );
            }
        }
    }
}
