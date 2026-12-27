//! Unit tests for the OLE COM data-object, drop-source and enumerator vtables.

use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};

use cbx_platform_shared::encode_unicode_text;

use super::*;

#[test]
fn windows_com_data_object_and_drop_source_satisfy_ole_contract() {
    let encoded = encode_unicode_text("ClipboardX 拖出");
    let encoded_cf_text = encode_cf_text("ClipboardX 拖出");
    let data_ptr = DragDataObject::new_raw(vec![
        (CF_UNICODETEXT, encoded.clone()),
        (CF_TEXT, encoded_cf_text),
    ])
    .cast::<c_void>();
    let drop_ptr = SimpleDropSource::new_raw().cast::<c_void>();

    // SAFETY: Exercises our own COM vtables (`IUnknown`, `IDataObject`, `IEnumFORMATETC`,
    // `IDropSource`) and releases every interface and `HGLOBAL` before returning.
    unsafe {
        let data_vtbl = &*(*(data_ptr as *const *const DataObjectVTable));
        let mut qi_out: *mut c_void = null_mut();
        assert_eq!(
            (data_vtbl.query_interface)(data_ptr, &IID_IDATAOBJECT, &mut qi_out),
            S_OK
        );
        assert_eq!(qi_out, data_ptr);
        assert_eq!((data_vtbl.release)(qi_out), 1);

        let text_fmt = FormatEtc {
            cf_format: CF_UNICODETEXT,
            ptd: null_mut(),
            dw_aspect: DVASPECT_CONTENT,
            lindex: -1,
            tymed: TYMED_HGLOBAL,
        };
        assert_eq!((data_vtbl.query_get_data)(data_ptr, &text_fmt), S_OK);

        let lindex_zero_fmt = FormatEtc {
            lindex: 0,
            ..text_fmt
        };
        assert_eq!((data_vtbl.query_get_data)(data_ptr, &lindex_zero_fmt), S_OK);

        let bad_lindex_fmt = FormatEtc {
            lindex: 1,
            ..text_fmt
        };
        assert_eq!(
            (data_vtbl.query_get_data)(data_ptr, &bad_lindex_fmt),
            DV_E_LINDEX
        );

        let wrong_fmt = FormatEtc {
            cf_format: CF_HDROP,
            ..text_fmt
        };
        assert_eq!(
            (data_vtbl.query_get_data)(data_ptr, &wrong_fmt),
            DV_E_FORMATETC
        );

        let mut medium = StgMedium::empty();
        assert_eq!((data_vtbl.get_data)(data_ptr, &text_fmt, &mut medium), S_OK);
        assert_eq!(medium.tymed, TYMED_HGLOBAL);
        assert!(!medium.hglobal.is_null());

        let hglobal = HGLOBAL(medium.hglobal);
        let locked = GlobalLock(hglobal);
        assert!(!locked.is_null());
        let slice = std::slice::from_raw_parts(locked.cast::<u8>(), encoded.len());
        assert_eq!(slice, encoded.as_slice());
        let _ = GlobalUnlock(hglobal);
        let _ = GlobalFree(Some(hglobal));

        let mut enum_ptr: *mut c_void = null_mut();
        assert_eq!(
            (data_vtbl.enum_format_etc)(data_ptr, DATADIR_GET, &mut enum_ptr),
            S_OK
        );
        assert!(!enum_ptr.is_null());
        let enum_vtbl = &*(*(enum_ptr as *const *const EnumFormatEtcVTable));
        let mut fetched_fmt = wrong_fmt;
        let mut fetched = 0u32;
        assert_eq!(
            (enum_vtbl.next)(enum_ptr, 1, &mut fetched_fmt, &mut fetched),
            S_OK
        );
        assert_eq!(fetched, 1);
        assert_eq!(fetched_fmt.cf_format, CF_UNICODETEXT);
        assert_eq!(
            (enum_vtbl.next)(enum_ptr, 1, &mut fetched_fmt, &mut fetched),
            S_OK
        );
        assert_eq!(fetched, 1);
        assert_eq!(fetched_fmt.cf_format, CF_TEXT);
        assert_eq!(
            (enum_vtbl.next)(enum_ptr, 1, &mut fetched_fmt, &mut fetched),
            S_FALSE
        );
        assert_eq!(fetched, 0);
        assert_eq!((enum_vtbl.reset)(enum_ptr), S_OK);
        assert_eq!(
            (enum_vtbl.next)(enum_ptr, 1, &mut fetched_fmt, &mut fetched),
            S_OK
        );
        assert_eq!(fetched, 1);
        assert_eq!((enum_vtbl.release)(enum_ptr), 0);

        let mut canonical = FormatEtc {
            cf_format: 0,
            ptd: data_ptr,
            dw_aspect: 0,
            lindex: 0,
            tymed: 0,
        };
        assert_eq!(
            (data_vtbl.get_canonical_format_etc)(data_ptr, std::ptr::null(), &mut canonical),
            E_INVALIDARG
        );
        assert_eq!(
            (data_vtbl.get_canonical_format_etc)(data_ptr, &text_fmt, &mut canonical),
            DATA_S_SAMEFORMATETC
        );
        assert_eq!(canonical.cf_format, CF_UNICODETEXT);
        assert!(canonical.ptd.is_null());

        let here_hglobal = alloc_hglobal_copy(&vec![0u8; encoded.len() + 8]);
        assert!(here_hglobal.is_ok());
        if let Ok(raw_here) = here_hglobal {
            let mut here_medium = StgMedium {
                tymed: TYMED_HGLOBAL,
                hglobal: raw_here,
                punk_for_release: null_mut(),
            };
            assert_eq!(
                (data_vtbl.get_data_here)(data_ptr, &text_fmt, &mut here_medium),
                S_OK
            );
            let hg = HGLOBAL(raw_here);
            let locked = GlobalLock(hg);
            assert!(!locked.is_null());
            let slice = std::slice::from_raw_parts(locked.cast::<u8>(), encoded.len());
            assert_eq!(slice, encoded.as_slice());
            let _ = GlobalUnlock(hg);
            let _ = GlobalFree(Some(hg));
        }

        let custom_cf: u16 = 0xC123;
        let custom_bytes = [1u8, 2, 3, 4];
        let set_hglobal = alloc_hglobal_copy(&custom_bytes);
        assert!(set_hglobal.is_ok());
        if let Ok(raw_set) = set_hglobal {
            let custom_fmt = FormatEtc {
                cf_format: custom_cf,
                ..text_fmt
            };
            let set_medium = StgMedium {
                tymed: TYMED_HGLOBAL,
                hglobal: raw_set,
                punk_for_release: null_mut(),
            };
            assert_eq!(
                (data_vtbl.set_data)(data_ptr, &custom_fmt, &set_medium, 1),
                S_OK
            );
            assert_eq!((data_vtbl.query_get_data)(data_ptr, &custom_fmt), S_OK);
            let mut read_back = StgMedium::empty();
            assert_eq!(
                (data_vtbl.get_data)(data_ptr, &custom_fmt, &mut read_back),
                S_OK
            );
            let hg = HGLOBAL(read_back.hglobal);
            let locked = GlobalLock(hg);
            assert!(!locked.is_null());
            let slice = std::slice::from_raw_parts(locked.cast::<u8>(), custom_bytes.len());
            assert_eq!(slice, &custom_bytes);
            let _ = GlobalUnlock(hg);
            let _ = GlobalFree(Some(hg));
        }

        assert_drop_source_query_contract(drop_ptr);
        assert_eq!((data_vtbl.release)(data_ptr), 0);
    }
}

/// Verifies the `IDropSource` vtable query-continue, feedback, and release contract.
unsafe fn assert_drop_source_query_contract(drop_ptr: *mut c_void) {
    // SAFETY: Caller provides a valid live `SimpleDropSource` COM pointer for this test.
    unsafe {
        let drop_vtbl = &*(*(drop_ptr as *const *const DropSourceVTable));
        assert_eq!(
            (drop_vtbl.query_continue_drag)(drop_ptr, 1, MK_LBUTTON),
            DRAGDROP_S_CANCEL
        );
        assert_eq!(
            (drop_vtbl.query_continue_drag)(drop_ptr, 0, MK_LBUTTON | MK_RBUTTON),
            DRAGDROP_S_CANCEL
        );
        assert_eq!(
            (drop_vtbl.query_continue_drag)(drop_ptr, 0, 0),
            DRAGDROP_S_DROP
        );
        assert_eq!(
            (drop_vtbl.query_continue_drag)(drop_ptr, 0, MK_LBUTTON),
            S_OK
        );
        assert_eq!(
            (drop_vtbl.give_feedback)(drop_ptr, DROPEFFECT_COPY),
            DRAGDROP_S_USEDEFAULTCURSORS
        );

        assert_eq!((drop_vtbl.release)(drop_ptr), 0);
    }
}

#[test]
fn owned_gdi_bitmap_validates_dimensions_and_reclaims_or_attaches_cleanly() {
    use cbx_domain::NativeDragBadgeVisual;
    use cbx_platform_shared::{DRAG_BADGE_BITMAP_DIM, rasterize_drag_badge_bgra};
    use windows::Win32::Graphics::Gdi::{BITMAP, GetObjectType, GetObjectW, OBJ_BITMAP};

    assert!(OwnedGdiBitmap::create_top_down_bgra32(0, 28, &[]).is_none());
    assert!(OwnedGdiBitmap::create_top_down_bgra32(28, 28, &[0u8; 16]).is_none());

    let badge = NativeDragBadgeVisual::new("TXT", 0x1E293B, 0xF8FAFC);
    let bgra = rasterize_drag_badge_bgra(&badge);
    let dim = DRAG_BADGE_BITMAP_DIM as i32;

    {
        let mut bmp = OwnedGdiBitmap::create_top_down_bgra32(dim, dim, &bgra);
        assert!(bmp.is_some());
        if let Some(ref mut guard) = bmp {
            let ptr = guard.as_raw_ptr();
            assert!(!ptr.is_null());
            // SAFETY: `GetObjectType` and `GetObjectW` query the live DIB handle owned by `guard`.
            unsafe {
                assert_eq!(GetObjectType(HBITMAP(ptr).into()), OBJ_BITMAP.0 as u32);
                let mut info = BITMAP::default();
                let bytes = GetObjectW(
                    HBITMAP(ptr).into(),
                    std::mem::size_of::<BITMAP>() as i32,
                    Some((&mut info as *mut BITMAP).cast()),
                );
                assert_eq!(bytes as usize, std::mem::size_of::<BITMAP>());
                assert_eq!(info.bmWidth, dim);
                assert_eq!(info.bmHeight, dim);
            }
            assert!(guard.delete_now());
            assert!(!guard.delete_now());
        }
    }

    // Verify implicit Drop also deletes the GDI handle cleanly.
    let dropped_ptr = {
        let bmp = OwnedGdiBitmap::create_top_down_bgra32(dim, dim, &bgra);
        let ptr = bmp.as_ref().map_or(null_mut(), OwnedGdiBitmap::as_raw_ptr);
        assert!(!ptr.is_null());
        ptr
    };
    // SAFETY: Attempting `GetObjectW` on an already-deleted GDI handle safely fails with 0.
    let post_drop_bytes = unsafe {
        let mut info = BITMAP::default();
        GetObjectW(
            HBITMAP(dropped_ptr).into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&mut info as *mut BITMAP).cast()),
        )
    };
    assert_eq!(post_drop_bytes, 0);

    assert!(!attach_drag_badge_to_data_object(
        null_mut(),
        dim,
        dim,
        &bgra
    ));

    let _ole = OleInitGuard::enter().expect("OLE STA initialization");
    let data_obj = ComHandle {
        ptr: DragDataObject::new_raw(vec![(CF_UNICODETEXT, encode_unicode_text("badge"))]).cast(),
        release_fn: data_obj_release,
    };
    // The Shell may request a medium this data object cannot store; either result must return.
    let _ = attach_drag_badge_to_data_object(data_obj.ptr, dim, dim, &bgra);
}
