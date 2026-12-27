//! Checks `IDataObject::SetData` ownership using COM `punkForRelease` release counts.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cbx_platform_shared::encode_unicode_text;
use windows::core::{IUnknown, Interface};

use super::*;

const TYMED_ISTREAM: u32 = 4;

#[link(name = "ole32")]
unsafe extern "system" {
    fn CreateStreamOnHGlobal(
        hglobal: HGLOBAL,
        delete_on_release: i32,
        stream: *mut *mut c_void,
    ) -> Hresult;
}

#[repr(C)]
struct CountingUnknownVTable {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> Hresult,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct CountingReleaseUnknown {
    vtbl: *const CountingUnknownVTable,
    ref_count: AtomicUsize,
    release_calls: Arc<AtomicUsize>,
    hglobal_freed: Arc<AtomicUsize>,
    hglobal: std::sync::Mutex<Option<HGLOBAL>>,
}

static COUNTING_UNKNOWN_VTBL: CountingUnknownVTable = CountingUnknownVTable {
    query_interface: counting_unknown_qi,
    add_ref: counting_unknown_add_ref,
    release: counting_unknown_release,
};

unsafe extern "system" fn counting_unknown_qi(
    _this: *mut c_void,
    _riid: *const Guid,
    ppv: *mut *mut c_void,
) -> Hresult {
    if !ppv.is_null() {
        // SAFETY: `ppv` was checked non-null.
        unsafe {
            *ppv = null_mut();
        }
    }
    E_NOINTERFACE
}

unsafe extern "system" fn counting_unknown_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: `this` points to a live `CountingReleaseUnknown` allocated by `Box::into_raw`.
    let obj = unsafe { &*(this as *const CountingReleaseUnknown) };
    (obj.ref_count.fetch_add(1, Ordering::AcqRel) + 1) as u32
}

unsafe extern "system" fn counting_unknown_release(this: *mut c_void) -> u32 {
    // SAFETY: `this` points to a live `CountingReleaseUnknown` allocated by `Box::into_raw`.
    let obj = unsafe { &*(this as *const CountingReleaseUnknown) };
    obj.release_calls.fetch_add(1, Ordering::SeqCst);

    // Free the backing `HGLOBAL` at most once so negative double-release tests can detect
    // duplicate `Release` calls without invoking UB double-`GlobalFree`.
    if let Ok(mut slot) = obj.hglobal.lock()
        && let Some(hg) = slot.take()
    {
        obj.hglobal_freed.fetch_add(1, Ordering::SeqCst);
        // SAFETY: `hg` was uniquely owned by this fixture and is freed once.
        let _ = unsafe { GlobalFree(Some(hg)) };
    }

    let prev = obj.ref_count.load(Ordering::Acquire);
    if prev == 0 {
        return 0;
    }
    let next = obj
        .ref_count
        .fetch_sub(1, Ordering::AcqRel)
        .saturating_sub(1);
    next as u32
}

/// Ownership fixture pairing a live `TYMED_HGLOBAL` `STGMEDIUM` with a COM `punkForRelease`
/// observer whose drop reclaims the fixture box after assertions finish without double-freeing
/// the underlying `HGLOBAL`.
struct TrackedMediumFixture {
    raw_unknown: *mut CountingReleaseUnknown,
    release_calls: Arc<AtomicUsize>,
    hglobal_freed: Arc<AtomicUsize>,
    medium: StgMedium,
}

impl TrackedMediumFixture {
    fn new(bytes: &[u8]) -> Self {
        // SAFETY: Allocates a movable zeroed block sized to hold `bytes`.
        let allocated = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len().max(1)) };
        let hglobal = allocated.unwrap_or_else(|err| panic!("GlobalAlloc failed: {err}"));
        // SAFETY: `hglobal` is a live allocation uniquely owned by this fixture.
        let locked = unsafe { GlobalLock(hglobal) };
        assert!(!locked.is_null());
        // SAFETY: The block holds at least `bytes.len()` bytes while locked.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), locked.cast::<u8>(), bytes.len());
            let _ = GlobalUnlock(hglobal);
        }

        let release_calls = Arc::new(AtomicUsize::new(0));
        let hglobal_freed = Arc::new(AtomicUsize::new(0));
        let unknown = Box::new(CountingReleaseUnknown {
            vtbl: &COUNTING_UNKNOWN_VTBL,
            ref_count: AtomicUsize::new(1),
            release_calls: Arc::clone(&release_calls),
            hglobal_freed: Arc::clone(&hglobal_freed),
            hglobal: std::sync::Mutex::new(Some(hglobal)),
        });
        let raw_unknown = Box::into_raw(unknown);
        let medium = StgMedium {
            tymed: TYMED_HGLOBAL,
            hglobal: hglobal.0,
            punk_for_release: raw_unknown.cast(),
        };
        Self {
            raw_unknown,
            release_calls,
            hglobal_freed,
            medium,
        }
    }

    fn release_calls(&self) -> usize {
        self.release_calls.load(Ordering::SeqCst)
    }

    fn hglobal_freed_count(&self) -> usize {
        self.hglobal_freed.load(Ordering::SeqCst)
    }

    fn assert_released_exactly_once(&self) -> Result<(), &'static str> {
        match (self.release_calls(), self.hglobal_freed_count()) {
            (1, 1) => Ok(()),
            (0, _) => Err("leaked: medium was never released"),
            (n, _) if n > 1 => Err("double_release: medium was released more than once"),
            _ => Err("inconsistent release and backing HGLOBAL free counts"),
        }
    }

    fn release_by_caller(&mut self) {
        let mut copy = self.medium;
        // SAFETY: `copy` carries our fixture's `punk_for_release` which stays valid until `Drop`.
        unsafe {
            ReleaseStgMedium(&mut copy);
        }
    }

    fn assert_caller_retained_then_release(&mut self) {
        assert_eq!(self.release_calls(), 0);
        assert_eq!(self.hglobal_freed_count(), 0);
        self.release_by_caller();
        assert_eq!(self.assert_released_exactly_once(), Ok(()));
    }
}

impl Drop for TrackedMediumFixture {
    fn drop(&mut self) {
        // SAFETY: `raw_unknown` was created with `Box::into_raw` and is reclaimed solely here.
        let boxed = unsafe { Box::from_raw(self.raw_unknown) };
        if let Ok(mut slot) = boxed.hglobal.lock()
            && let Some(hg) = slot.take()
        {
            // SAFETY: Reclaims any un-released `HGLOBAL` (e.g., inside leak negative tests).
            let _ = unsafe { GlobalFree(Some(hg)) };
        }
    }
}

#[test]
fn ownership_fixture_detects_simulated_leak_and_double_release_without_double_free() {
    let payload = encode_unicode_text("negative-control");

    // Negative control 1: simulated leak (never released) is caught cleanly.
    let leaked = TrackedMediumFixture::new(&payload);
    assert_eq!(
        leaked.assert_released_exactly_once(),
        Err("leaked: medium was never released")
    );
    drop(leaked);

    // Negative control 2: simulated double release increments release count to 2 without
    // double-freeing the backing `HGLOBAL`.
    let mut doubled = TrackedMediumFixture::new(&payload);
    doubled.release_by_caller();
    doubled.release_by_caller();
    assert_eq!(doubled.release_calls(), 2);
    assert_eq!(doubled.hglobal_freed_count(), 1);
    assert_eq!(
        doubled.assert_released_exactly_once(),
        Err("double_release: medium was released more than once")
    );
}

#[test]
fn counterexample_set_data_transfers_medium_only_on_success_with_release_flag() {
    let payload = encode_unicode_text("set-data-payload");
    let fmt = FormatEtc {
        cf_format: CF_UNICODETEXT,
        ptd: null_mut(),
        dw_aspect: DVASPECT_CONTENT,
        lindex: -1,
        tymed: TYMED_HGLOBAL,
    };

    // SAFETY: Exercises ClipboardX's own `IDataObject` vtable; every object is released below.
    unsafe {
        // Insertion failure leaves the medium with the caller even when fRelease is true.
        let poisoned_ptr = DragDataObject::new_raw(Vec::new());
        let poisoned = &*poisoned_ptr;
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = poisoned.entries.lock().unwrap_or_else(|p| p.into_inner());
            std::panic::resume_unwind(Box::new("poison entries"));
        }));
        assert!(
            poisoned.entries.lock().is_err(),
            "payload store must be poisoned"
        );
        let mut fail_fixture = TrackedMediumFixture::new(&payload);
        let vtbl = &*(*(poisoned_ptr as *const *const DataObjectVTable));
        assert_eq!(
            (vtbl.set_data)(poisoned_ptr.cast(), &fmt, &fail_fixture.medium, 1),
            E_OUTOFMEMORY
        );
        fail_fixture.assert_caller_retained_then_release();
        let _ = (vtbl.release)(poisoned_ptr.cast());

        // 2. Successful SetData with fRelease = 1 stores the bytes and releases the medium once.
        let ok_ptr = DragDataObject::new_raw(Vec::new());
        let ok_fixture = TrackedMediumFixture::new(&payload);
        let vtbl = &*(*(ok_ptr as *const *const DataObjectVTable));
        assert_eq!(
            (vtbl.set_data)(ok_ptr.cast(), &fmt, &ok_fixture.medium, 1),
            S_OK
        );
        assert_eq!(ok_fixture.assert_released_exactly_once(), Ok(()));
        let stored = (*ok_ptr).list_formats();
        assert_eq!(stored, vec![CF_UNICODETEXT]);
        let mut out = StgMedium::empty();
        assert_eq!((vtbl.get_data)(ok_ptr.cast(), &fmt, &mut out), S_OK);
        assert!(!out.hglobal.is_null());
        let _ = GlobalFree(Some(HGLOBAL(out.hglobal)));
        let _ = (vtbl.release)(ok_ptr.cast());

        // 3. fRelease = 0 keeps ownership with the caller: callee does not release it, and the
        //    caller releases it exactly once afterward.
        let keep_ptr = DragDataObject::new_raw(Vec::new());
        let mut keep_fixture = TrackedMediumFixture::new(&payload);
        let vtbl = &*(*(keep_ptr as *const *const DataObjectVTable));
        assert_eq!(
            (vtbl.set_data)(keep_ptr.cast(), &fmt, &keep_fixture.medium, 0),
            S_OK
        );
        keep_fixture.assert_caller_retained_then_release();
        let _ = (vtbl.release)(keep_ptr.cast());

        // Rejected arguments leave caller ownership intact.
        let null_fmt_ptr = DragDataObject::new_raw(Vec::new());
        let mut arg_fixture = TrackedMediumFixture::new(&payload);
        let vtbl = &*(*(null_fmt_ptr as *const *const DataObjectVTable));
        assert_eq!(
            (vtbl.set_data)(
                null_fmt_ptr.cast(),
                null_mut::<FormatEtc>(),
                &arg_fixture.medium,
                1,
            ),
            E_INVALIDARG
        );
        arg_fixture.assert_caller_retained_then_release();
        let _ = (vtbl.release)(null_fmt_ptr.cast());

        let bad_tymed_ptr = DragDataObject::new_raw(Vec::new());
        let mut tymed_fixture = TrackedMediumFixture::new(&payload);
        tymed_fixture.medium.tymed = 0;
        let vtbl = &*(*(bad_tymed_ptr as *const *const DataObjectVTable));
        assert_eq!(
            (vtbl.set_data)(bad_tymed_ptr.cast(), &fmt, &tymed_fixture.medium, 1),
            DV_E_TYMED
        );
        tymed_fixture.assert_caller_retained_then_release();
        let _ = (vtbl.release)(bad_tymed_ptr.cast());

        // 5. Direct `punk_for_release == NULL` path with fRelease = 1 stores payload cleanly
        //    without performing any post-free `GlobalSize` probe on the freed `HGLOBAL`.
        let null_unk_ptr = DragDataObject::new_raw(Vec::new());
        let allocated = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, payload.len().max(1))
            .unwrap_or_else(|err| panic!("GlobalAlloc failed: {err}"));
        let locked = GlobalLock(allocated);
        assert!(!locked.is_null());
        std::ptr::copy_nonoverlapping(payload.as_ptr(), locked.cast::<u8>(), payload.len());
        let _ = GlobalUnlock(allocated);
        let direct_medium = StgMedium {
            tymed: TYMED_HGLOBAL,
            hglobal: allocated.0,
            punk_for_release: null_mut(),
        };
        let vtbl = &*(*(null_unk_ptr as *const *const DataObjectVTable));
        assert_eq!(
            (vtbl.set_data)(null_unk_ptr.cast(), &fmt, &direct_medium, 1),
            S_OK
        );
        assert_eq!((*null_unk_ptr).list_formats(), vec![CF_UNICODETEXT]);
        let _ = (vtbl.release)(null_unk_ptr.cast());
    }
}

#[test]
fn counterexample_rejected_shell_stream_stays_owned_by_caller() {
    let _ole = OleInitGuard::enter().expect("OLE STA initialization");
    let mut stream_ptr = null_mut();
    // SAFETY: The null HGLOBAL requests a new in-memory stream. The out pointer is writable,
    // and the stream frees its backing allocation when the last reference is released.
    assert_eq!(
        unsafe { CreateStreamOnHGlobal(HGLOBAL(null_mut()), 1, &mut stream_ptr) },
        S_OK
    );
    assert!(!stream_ptr.is_null());
    // SAFETY: The returned IStream reference has an IUnknown prefix and is owned by this test.
    let stream = unsafe { IUnknown::from_raw(stream_ptr) };

    let data_obj = ComHandle {
        ptr: DragDataObject::new_raw(Vec::new()).cast(),
        release_fn: data_obj_release,
    };
    let mut fixture = TrackedMediumFixture::new(b"stream release observer");
    fixture.medium.tymed = TYMED_ISTREAM;
    fixture.medium.hglobal = stream.into_raw();
    let fmt = FormatEtc {
        cf_format: CF_UNICODETEXT,
        ptd: null_mut(),
        dw_aspect: DVASPECT_CONTENT,
        lindex: -1,
        tymed: TYMED_ISTREAM,
    };
    // SAFETY: The data object, stream, release observer and descriptors remain live.
    let status = unsafe {
        let vtbl = &*(*(data_obj.ptr as *const *const DataObjectVTable));
        (vtbl.set_data)(data_obj.ptr, &fmt, &fixture.medium, 1)
    };
    assert_eq!(status, DV_E_TYMED);
    fixture.assert_caller_retained_then_release();
}
