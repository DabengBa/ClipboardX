//! Self-contained `IDataObject` COM vtable and `DragDataObject` payload store used by the
//! Windows drag source. Split out of `ffi/ole.rs` to keep the OLE primitives and data-object
//! implementation in separate fault-isolated files; behavior is unchanged.

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering, fence};

use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};

use super::{
    DATA_S_SAMEFORMATETC, DATADIR_GET, DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED,
    DVASPECT_CONTENT, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, FormatEtc,
    FormatEtcEnumerator, Guid, Hresult, IID_IDATAOBJECT, IID_IUNKNOWN, OLE_E_ADVISENOTSUPPORTED,
    ReleaseStgMedium, S_OK, STG_E_MEDIUMFULL, StgMedium, TYMED_HGLOBAL,
};

#[repr(C)]
pub(crate) struct DataObjectVTable {
    pub(crate) query_interface:
        unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> Hresult,
    pub(crate) add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    pub(crate) release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub(crate) get_data:
        unsafe extern "system" fn(*mut c_void, *const FormatEtc, *mut StgMedium) -> Hresult,
    pub(crate) get_data_here:
        unsafe extern "system" fn(*mut c_void, *const FormatEtc, *mut StgMedium) -> Hresult,
    pub(crate) query_get_data: unsafe extern "system" fn(*mut c_void, *const FormatEtc) -> Hresult,
    pub(crate) get_canonical_format_etc:
        unsafe extern "system" fn(*mut c_void, *const FormatEtc, *mut FormatEtc) -> Hresult,
    pub(crate) set_data:
        unsafe extern "system" fn(*mut c_void, *const FormatEtc, *const StgMedium, i32) -> Hresult,
    pub(crate) enum_format_etc:
        unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> Hresult,
    pub(crate) d_advise: unsafe extern "system" fn(
        *mut c_void,
        *const FormatEtc,
        u32,
        *mut c_void,
        *mut u32,
    ) -> Hresult,
    pub(crate) d_unadvise: unsafe extern "system" fn(*mut c_void, u32) -> Hresult,
    pub(crate) enum_d_advise: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hresult,
}

#[repr(C)]
pub(crate) struct DragDataObject {
    vtable: &'static DataObjectVTable,
    ref_count: AtomicU32,
    pub(crate) entries: Mutex<Vec<(u16, Vec<u8>)>>,
}

static DATA_OBJECT_VTABLE: DataObjectVTable = DataObjectVTable {
    query_interface: data_obj_query_interface,
    add_ref: data_obj_add_ref,
    release: data_obj_release,
    get_data: data_obj_get_data,
    get_data_here: data_obj_get_data_here,
    query_get_data: data_obj_query_get_data,
    get_canonical_format_etc: data_obj_get_canonical_format_etc,
    set_data: data_obj_set_data,
    enum_format_etc: data_obj_enum_format_etc,
    d_advise: data_obj_d_advise,
    d_unadvise: data_obj_d_unadvise,
    enum_d_advise: data_obj_enum_d_advise,
};

impl DragDataObject {
    pub(crate) fn new_raw(entries: Vec<(u16, Vec<u8>)>) -> *mut Self {
        Box::into_raw(Box::new(Self {
            vtable: &DATA_OBJECT_VTABLE,
            ref_count: AtomicU32::new(1),
            entries: Mutex::new(entries),
        }))
    }

    fn validate_format_meta(fmt: &FormatEtc) -> Result<(), Hresult> {
        if fmt.dw_aspect != DVASPECT_CONTENT && fmt.dw_aspect != 0 {
            return Err(DV_E_DVASPECT);
        }
        if fmt.lindex != -1 && fmt.lindex != 0 {
            return Err(DV_E_LINDEX);
        }
        if (fmt.tymed & TYMED_HGLOBAL) == 0 {
            return Err(DV_E_TYMED);
        }
        Ok(())
    }

    fn clone_payload(&self, fmt: &FormatEtc) -> Result<Vec<u8>, Hresult> {
        let guard = self.entries.lock().map_err(|_| E_OUTOFMEMORY)?;
        let Some((_, payload)) = guard.iter().find(|(cf, _)| *cf == fmt.cf_format) else {
            return Err(DV_E_FORMATETC);
        };
        Self::validate_format_meta(fmt)?;
        Ok(payload.clone())
    }

    fn has_payload(&self, fmt: &FormatEtc) -> Result<(), Hresult> {
        let guard = self.entries.lock().map_err(|_| E_OUTOFMEMORY)?;
        if !guard.iter().any(|(cf, _)| *cf == fmt.cf_format) {
            return Err(DV_E_FORMATETC);
        }
        Self::validate_format_meta(fmt)
    }

    fn upsert_payload(&self, cf_format: u16, bytes: Vec<u8>) -> Result<(), Hresult> {
        let mut guard = self.entries.lock().map_err(|_| E_OUTOFMEMORY)?;
        if let Some((_, existing)) = guard.iter_mut().find(|(cf, _)| *cf == cf_format) {
            *existing = bytes;
        } else {
            guard.push((cf_format, bytes));
        }
        Ok(())
    }

    pub(crate) fn list_formats(&self) -> Vec<u16> {
        self.entries
            .lock()
            .map(|g| g.iter().map(|(cf, _)| *cf).collect())
            .unwrap_or_default()
    }
}

pub(crate) fn alloc_hglobal_copy(bytes: &[u8]) -> Result<*mut c_void, Hresult> {
    let alloc_size = bytes.len().max(1);
    // SAFETY: `GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, alloc_size)` allocates a zeroed Win32
    // movable global block suitable for transferring ownership inside `STGMEDIUM::hGlobal`.
    let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, alloc_size) }
        .map_err(|_| E_OUTOFMEMORY)?;
    // SAFETY: `hglobal` is a valid newly allocated handle from `GlobalAlloc`.
    let locked = unsafe { GlobalLock(hglobal) };
    if locked.is_null() {
        // SAFETY: Reclaim `hglobal` on lock failure so no global memory leaks.
        unsafe {
            let _ = GlobalFree(Some(hglobal));
        }
        return Err(E_OUTOFMEMORY);
    }
    if !bytes.is_empty() {
        // SAFETY: `locked` points to `alloc_size >= bytes.len()` writable bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), locked.cast::<u8>(), bytes.len());
        }
    }
    // SAFETY: Balances `GlobalLock(hglobal)` before transferring `hglobal` to the caller.
    unsafe {
        let _ = GlobalUnlock(hglobal);
    }
    Ok(hglobal.0)
}

unsafe extern "system" fn data_obj_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> Hresult {
    if ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: `ppv` was checked non-null.
    unsafe {
        *ppv = null_mut();
    }
    if this.is_null() || riid.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `riid` is a valid non-null GUID pointer.
    let iid = unsafe { *riid };
    if iid == IID_IUNKNOWN || iid == IID_IDATAOBJECT {
        // SAFETY: `this` is a valid `DragDataObject`.
        unsafe {
            data_obj_add_ref(this);
            *ppv = this;
        }
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn data_obj_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` points to a live `DragDataObject`.
    let obj = unsafe { &*(this as *const DragDataObject) };
    obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

pub(crate) unsafe extern "system" fn data_obj_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` points to a live `DragDataObject`.
    let remaining = unsafe {
        let obj = &*(this as *const DragDataObject);
        obj.ref_count.fetch_sub(1, Ordering::AcqRel) - 1
    };
    if remaining == 0 {
        fence(Ordering::Acquire);
        // SAFETY: Refcount reached 0; reclaim `Box` allocation cleanly.
        unsafe {
            drop(Box::from_raw(this as *mut DragDataObject));
        }
    }
    remaining
}

unsafe extern "system" fn data_obj_get_data(
    this: *mut c_void,
    pformatetc: *const FormatEtc,
    pmedium: *mut StgMedium,
) -> Hresult {
    if this.is_null() || pformatetc.is_null() || pmedium.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `pmedium` was checked non-null; initialize out-struct before writing.
    unsafe {
        *pmedium = StgMedium::empty();
    }
    // SAFETY: `this` and `pformatetc` were checked non-null.
    let (obj, fmt) = unsafe { (&*(this as *const DragDataObject), &*pformatetc) };
    let payload = match obj.clone_payload(fmt) {
        Ok(bytes) => bytes,
        Err(status) => return status,
    };
    match alloc_hglobal_copy(&payload) {
        Ok(hglobal) => {
            // SAFETY: `pmedium` is valid; transfers ownership of `hglobal` with `pUnkForRelease = NULL`.
            unsafe {
                *pmedium = StgMedium {
                    tymed: TYMED_HGLOBAL,
                    hglobal,
                    punk_for_release: null_mut(),
                };
            }
            S_OK
        }
        Err(hr) => hr,
    }
}

unsafe extern "system" fn data_obj_get_data_here(
    this: *mut c_void,
    pformatetc: *const FormatEtc,
    pmedium: *mut StgMedium,
) -> Hresult {
    if this.is_null() || pformatetc.is_null() || pmedium.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: All three pointers were checked non-null.
    let (obj, fmt, medium) =
        unsafe { (&*(this as *const DragDataObject), &*pformatetc, &*pmedium) };
    if medium.tymed != TYMED_HGLOBAL || medium.hglobal.is_null() {
        return DV_E_TYMED;
    }
    let payload = match obj.clone_payload(fmt) {
        Ok(bytes) => bytes,
        Err(status) => return status,
    };
    let hglobal = HGLOBAL(medium.hglobal);
    // SAFETY: `hglobal` is a caller-supplied non-null `TYMED_HGLOBAL` block.
    let cap = unsafe { GlobalSize(hglobal) };
    if cap < payload.len() {
        return STG_E_MEDIUMFULL;
    }
    // SAFETY: Locks `hglobal` to copy `payload.len() <= cap` bytes into caller storage.
    let locked = unsafe { GlobalLock(hglobal) };
    if locked.is_null() {
        return E_OUTOFMEMORY;
    }
    if !payload.is_empty() {
        // SAFETY: `locked` has at least `payload.len()` writable bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(payload.as_ptr(), locked.cast::<u8>(), payload.len());
        }
    }
    // SAFETY: Pairs `GlobalLock(hglobal)` without freeing caller-owned handle.
    unsafe {
        let _ = GlobalUnlock(hglobal);
    }
    S_OK
}

unsafe extern "system" fn data_obj_query_get_data(
    this: *mut c_void,
    pformatetc: *const FormatEtc,
) -> Hresult {
    if this.is_null() || pformatetc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `this` and `pformatetc` were checked non-null.
    let (obj, fmt) = unsafe { (&*(this as *const DragDataObject), &*pformatetc) };
    match obj.has_payload(fmt) {
        Ok(()) => S_OK,
        Err(status) => status,
    }
}

unsafe extern "system" fn data_obj_get_canonical_format_etc(
    _this: *mut c_void,
    pformatetc_in: *const FormatEtc,
    pformatetc_out: *mut FormatEtc,
) -> Hresult {
    if pformatetc_out.is_null() {
        return E_POINTER;
    }
    if pformatetc_in.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: Both descriptors were checked non-null; copies input and clears `ptd` per COM spec.
    unsafe {
        *pformatetc_out = *pformatetc_in;
        (*pformatetc_out).ptd = null_mut();
    }
    DATA_S_SAMEFORMATETC
}

unsafe extern "system" fn data_obj_set_data(
    this: *mut c_void,
    pformatetc: *const FormatEtc,
    pmedium: *const StgMedium,
    frelease: i32,
) -> Hresult {
    if this.is_null() || pformatetc.is_null() || pmedium.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: All pointers were checked non-null.
    let (obj, fmt, medium) =
        unsafe { (&*(this as *const DragDataObject), &*pformatetc, &*pmedium) };
    if medium.tymed != TYMED_HGLOBAL || medium.hglobal.is_null() {
        return DV_E_TYMED;
    }
    let hglobal = HGLOBAL(medium.hglobal);
    // SAFETY: `hglobal` is a non-null `TYMED_HGLOBAL` provided by the caller.
    let size = unsafe { GlobalSize(hglobal) };
    let mut copied = Vec::with_capacity(size);
    if size > 0 {
        // SAFETY: Lock `hglobal` to snapshot its bytes before releasing or returning.
        let locked = unsafe { GlobalLock(hglobal) };
        if locked.is_null() {
            return E_OUTOFMEMORY;
        }
        // SAFETY: `locked` exposes `size` readable bytes while locked.
        let slice = unsafe { std::slice::from_raw_parts(locked.cast::<u8>(), size) };
        copied.extend_from_slice(slice);
        // SAFETY: Pairs `GlobalLock(hglobal)`.
        unsafe {
            let _ = GlobalUnlock(hglobal);
        }
    }
    if let Err(hr) = obj.upsert_payload(fmt.cf_format, copied) {
        return hr;
    }
    if frelease != 0 {
        let mut transferred = *medium;
        // SAFETY: Successful SetData with fRelease takes ownership of the medium. The payload
        // store holds a byte copy, so ReleaseStgMedium can reclaim the transferred storage now.
        unsafe { ReleaseStgMedium(&mut transferred) };
    }
    S_OK
}

unsafe extern "system" fn data_obj_enum_format_etc(
    this: *mut c_void,
    dw_direction: u32,
    ppenum: *mut *mut c_void,
) -> Hresult {
    if ppenum.is_null() {
        return E_POINTER;
    }
    // SAFETY: `ppenum` was checked non-null.
    unsafe {
        *ppenum = null_mut();
    }
    if this.is_null() {
        return E_INVALIDARG;
    }
    if dw_direction != DATADIR_GET {
        return E_NOTIMPL;
    }
    // SAFETY: `this` points to a live `DragDataObject`.
    let obj = unsafe { &*(this as *const DragDataObject) };
    let cfs = obj.list_formats();
    let enumerator = FormatEtcEnumerator::new_raw(&cfs, 0);
    // SAFETY: `ppenum` is valid and receives a newly refcounted `IEnumFORMATETC`.
    unsafe {
        *ppenum = enumerator.cast();
    }
    S_OK
}

unsafe extern "system" fn data_obj_d_advise(
    _this: *mut c_void,
    _pformatetc: *const FormatEtc,
    _advf: u32,
    _p_adv_sink: *mut c_void,
    _pdw_connection: *mut u32,
) -> Hresult {
    OLE_E_ADVISENOTSUPPORTED
}

unsafe extern "system" fn data_obj_d_unadvise(_this: *mut c_void, _dw_connection: u32) -> Hresult {
    OLE_E_ADVISENOTSUPPORTED
}

unsafe extern "system" fn data_obj_enum_d_advise(
    _this: *mut c_void,
    ppenum: *mut *mut c_void,
) -> Hresult {
    if !ppenum.is_null() {
        // SAFETY: `ppenum` was checked non-null.
        unsafe {
            *ppenum = null_mut();
        }
    }
    OLE_E_ADVISENOTSUPPORTED
}
