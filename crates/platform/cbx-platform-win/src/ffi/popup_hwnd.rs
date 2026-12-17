//! Win32 role-bound transient popup and hover-preview HWND registration, positioning,
//! transparent shadow hit-test subclassing, and cursor hit-test helpers.

/// Resolves whether a transient popup window must be excluded from OS screen capture.
///
/// Always honors explicit caller exclusion (such as the color-loupe magnifier) and additionally
/// inherits the global privacy screen-capture protection switch so context menus and tray popups
/// never leak secrets during screen sharing.
pub(crate) const fn effective_popup_capture_exclusion(
    explicit_exclude: bool,
    global_hide_from_capture: bool,
) -> bool {
    explicit_exclude || global_hide_from_capture
}

#[cfg(target_os = "windows")]
mod imp {
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};

    use cbx_model::{
        HoverPopupPlacement, RoundedBox, WindowRole, compute_transient_popup_origin,
        global_subclass_chain_table, global_window_chrome, global_window_roles,
        main_window_interactive_box,
    };
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, SetActiveWindow};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, EnumWindows, GWL_EXSTYLE, GetCursorPos, GetForegroundWindow,
        GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HTTRANSPARENT, HWND_TOPMOST,
        IsWindow, IsWindowVisible, MA_NOACTIVATE, SW_HIDE, SWP_NOACTIVATE, SWP_NOCOPYBITS,
        SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
        SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_ERASEBKGND,
        WM_MOUSEACTIVATE, WM_NCHITTEST, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    };
    use windows::core::BOOL;

    use super::super::win32_hwnd::{
        ThreadInputAttachGuard, apply_capture_protection_to_hwnd,
        compute_visual_rect_for_main_hwnd, corner_radius_for_hwnd, forward_to_original_wndproc,
        install_wndproc_subclass, is_hwnd_live, is_layered_window, is_no_activate_click_mode,
        is_substantial_hidden_popup_hwnd, is_substantial_visible_hwnd, monitor_work_area_at_point,
        monitor_work_area_for_window, non_client_size_delta, resize_hit_slop_for_hwnd,
        resolve_registered_main_hwnd, shadow_margin_for_hwnd, suppress_dwm_frame_and_shadow,
    };

    static TRANSIENT_POPUP_NO_ACTIVATE: AtomicBool = AtomicBool::new(false);

    unsafe extern "system" fn transient_popup_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_ERASEBKGND {
            return LRESULT(1);
        }
        if msg == WM_MOUSEACTIVATE
            && (TRANSIENT_POPUP_NO_ACTIVATE.load(Ordering::Acquire) || is_no_activate_click_mode())
        {
            return LRESULT(MA_NOACTIVATE as isize);
        }
        if msg == WM_NCHITTEST {
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            if let Some(hit) = global_window_chrome().is_point_in_transient_popup_hit_rects(sx, sy)
                && !hit
            {
                return LRESULT(HTTRANSPARENT as isize);
            }
        }
        // SAFETY: Forwards the message to the original toolkit `WNDPROC` and retires on `WM_NCDESTROY`.
        unsafe { forward_to_original_wndproc(hwnd, msg, wparam, lparam) }
    }

    static CONFIGURED_PREVIEW_HWND: AtomicUsize = AtomicUsize::new(0);
    static PREVIEW_CARD_REL_L: AtomicI32 = AtomicI32::new(0);
    static PREVIEW_CARD_REL_T: AtomicI32 = AtomicI32::new(0);
    static PREVIEW_CARD_REL_R: AtomicI32 = AtomicI32::new(0);
    static PREVIEW_CARD_REL_B: AtomicI32 = AtomicI32::new(0);
    static PREVIEW_CARD_RADIUS_PHYS: AtomicI32 = AtomicI32::new(10);

    fn resolve_or_register_role_popup_hwnd(target_role: WindowRole) -> Option<HWND> {
        let roles = global_window_roles();
        let cached = roles.get(target_role);
        if cached != 0 {
            if !roles.is_reserved_for_other_role(cached, target_role) && is_hwnd_live(cached) {
                return Some(HWND(cached as *mut core::ffi::c_void));
            }
            roles.unregister(target_role);
        }

        let self_pid = std::process::id();

        // SAFETY: Checks active/foreground window first, then falls back to `EnumWindows`,
        // consulting `roles.is_reserved_for_other_role` so no other role is matched.
        unsafe {
            let mut candidate = GetActiveWindow();
            if candidate.0.is_null() && target_role == WindowRole::TrayMenu {
                candidate = GetForegroundWindow();
            }
            if !candidate.0.is_null() {
                let raw = candidate.0 as usize;
                let mut pid: u32 = 0;
                GetWindowThreadProcessId(candidate, Some(&mut pid));
                let size_ok = target_role == WindowRole::TrayMenu
                    || is_substantial_visible_hwnd(candidate).is_some();
                if pid == self_pid
                    && !is_layered_window(candidate)
                    && !roles.is_reserved_for_other_role(raw, target_role)
                    && size_ok
                {
                    roles.register(target_role, raw);
                    return Some(candidate);
                }
            }

            struct PopupFinder {
                self_pid: u32,
                target_role: WindowRole,
                found_visible: usize,
                found_hidden: usize,
            }
            unsafe extern "system" fn enum_popup(h: HWND, lp: LPARAM) -> BOOL {
                // SAFETY: `lp` points to stack-pinned `PopupFinder` during `EnumWindows`.
                let f = unsafe { &mut *(lp.0 as *mut PopupFinder) };
                let raw = h.0 as usize;
                if global_window_roles().is_reserved_for_other_role(raw, f.target_role) {
                    return BOOL(1);
                }
                let mut pid: u32 = 0;
                // SAFETY: `pid` is a valid stack mutable u32.
                unsafe {
                    GetWindowThreadProcessId(h, Some(&mut pid));
                }
                if pid == f.self_pid && !is_layered_window(h) {
                    if is_substantial_visible_hwnd(h).is_some() {
                        f.found_visible = raw;
                        return BOOL(0);
                    }
                    if f.found_hidden == 0 && is_substantial_hidden_popup_hwnd(h).is_some() {
                        f.found_hidden = raw;
                    }
                }
                BOOL(1)
            }
            let mut finder = PopupFinder {
                self_pid,
                target_role,
                found_visible: 0,
                found_hidden: 0,
            };
            let _ = EnumWindows(
                Some(enum_popup),
                LPARAM(&mut finder as *mut PopupFinder as isize),
            );
            let found = if finder.found_visible != 0 {
                finder.found_visible
            } else {
                finder.found_hidden
            };
            if found != 0 {
                roles.register(target_role, found);
                Some(HWND(found as *mut core::ffi::c_void))
            } else {
                None
            }
        }
    }

    pub(crate) fn register_tray_popup_window() {
        let _ = resolve_or_register_role_popup_hwnd(WindowRole::TrayMenu);
    }

    pub(crate) fn reset_tray_popup_window() {
        global_window_roles().unregister(WindowRole::TrayMenu);
        global_window_chrome().set_tray_shadow_margin_phys(0);
        global_window_chrome().set_transient_popup_hit_rects_phys(None);
    }

    /// Promotes a transient tray popup to the OS foreground even when opened from the taskbar.
    ///
    /// # Safety
    /// `hwnd` must be a live Win32 window handle belonging to the current process.
    unsafe fn force_foreground_popup(hwnd: HWND) {
        // SAFETY: Caller guarantees `hwnd` is live; `SetForegroundWindow` is tried first and
        // thread input attachment is always unwound by `ThreadInputAttachGuard`.
        unsafe {
            if SetForegroundWindow(hwnd).as_bool() {
                let _ = SetActiveWindow(hwnd);
                return;
            }
            let fg = GetForegroundWindow();
            let cur_tid = GetCurrentThreadId();
            let fg_tid = if fg.0.is_null() {
                0
            } else {
                GetWindowThreadProcessId(fg, None)
            };
            let _attach = ThreadInputAttachGuard::try_attach(cur_tid, fg_tid);
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetActiveWindow(hwnd);
        }
    }

    pub(crate) fn configure_transient_popup_window(
        phys_anchor_x: i32,
        phys_anchor_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
    ) {
        let Some(hwnd) = resolve_or_register_role_popup_hwnd(WindowRole::TrayMenu) else {
            return;
        };

        // SAFETY: `hwnd` was resolved and registered under `WindowRole::TrayMenu` after validating
        // process ownership and role exclusivity; disables DWM frame, clamps to monitor work area,
        // and promotes the popup to the foreground.
        unsafe {
            TRANSIENT_POPUP_NO_ACTIVATE.store(false, Ordering::Release);
            global_window_chrome().set_transient_popup_hit_rects_phys(None);
            suppress_dwm_frame_and_shadow(hwnd);
            let wrapper_addr = transient_popup_wndproc as *const () as usize as isize;
            install_wndproc_subclass(hwnd, wrapper_addr);
            if global_window_chrome().desired_capture_protection() {
                let _ = apply_capture_protection_to_hwnd(hwnd, true);
            }

            let shadow_pad = phys_shadow_margin.max(0);
            global_window_chrome().set_tray_shadow_margin_phys(shadow_pad);
            let (nc_w, nc_h) = non_client_size_delta(hwnd);
            let vis_w = phys_visual_w.max(120);
            let vis_h = phys_visual_h.max(80);
            let total_w = vis_w + shadow_pad * 2 + nc_w;
            let total_h = vis_h + shadow_pad * 2 + nc_h;

            let (vis_x, vis_y) =
                if let Some(work_area) = monitor_work_area_at_point(phys_anchor_x, phys_anchor_y) {
                    compute_transient_popup_origin(
                        phys_anchor_x,
                        phys_anchor_y,
                        vis_w,
                        vis_h,
                        work_area,
                        8,
                    )
                } else {
                    (phys_anchor_x - vis_w, phys_anchor_y - vis_h)
                };

            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                vis_x - shadow_pad,
                vis_y - shadow_pad,
                total_w,
                total_h,
                SWP_NOOWNERZORDER,
            );
            force_foreground_popup(hwnd);
        }
    }

    pub(crate) fn place_transient_popup_exact(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
        activate: bool,
        exclude_from_capture: bool,
    ) -> bool {
        let Some(hwnd) = resolve_or_register_role_popup_hwnd(WindowRole::TrayMenu) else {
            return false;
        };

        // SAFETY: `hwnd` was resolved and registered under `WindowRole::TrayMenu` after validating
        // process ownership and role exclusivity; suppresses DWM chrome, applies optional capture
        // exclusion, and positions the popup at exact physical screen coordinates.
        unsafe {
            TRANSIENT_POPUP_NO_ACTIVATE.store(!activate, Ordering::Release);
            suppress_dwm_frame_and_shadow(hwnd);
            let wrapper_addr = transient_popup_wndproc as *const () as usize as isize;
            install_wndproc_subclass(hwnd, wrapper_addr);
            let effective_exclude = super::effective_popup_capture_exclusion(
                exclude_from_capture,
                global_window_chrome().desired_capture_protection(),
            );
            let excluded = if effective_exclude {
                apply_capture_protection_to_hwnd(hwnd, true)
            } else {
                let _ = apply_capture_protection_to_hwnd(hwnd, false);
                false
            };

            let shadow_pad = phys_shadow_margin.max(0);
            global_window_chrome().set_tray_shadow_margin_phys(shadow_pad);
            let (nc_w, nc_h) = non_client_size_delta(hwnd);
            let vis_w = phys_visual_w.max(64);
            let vis_h = phys_visual_h.max(64);
            let total_w = vis_w + shadow_pad * 2 + nc_w;
            let total_h = vis_h + shadow_pad * 2 + nc_h;
            let flags = if activate {
                SWP_NOOWNERZORDER
            } else {
                SWP_NOOWNERZORDER | SWP_NOACTIVATE
            };

            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                phys_vis_x - shadow_pad,
                phys_vis_y - shadow_pad,
                total_w,
                total_h,
                flags,
            );
            if activate {
                force_foreground_popup(hwnd);
            }
            excluded
        }
    }

    pub(crate) fn register_hover_preview_window() {
        let _ = resolve_or_register_role_popup_hwnd(WindowRole::HoverPreview);
    }

    pub(crate) fn reset_hover_preview_window() {
        // Unregister only the active role and preview hit-test state; keep pending-destroy HWND
        // entries in `global_subclass_chain_table()` until `WM_NCDESTROY` completes.
        global_window_roles().unregister(WindowRole::HoverPreview);
        global_window_chrome().set_hover_card_rect_phys(None);
        CONFIGURED_PREVIEW_HWND.store(0, Ordering::Release);
    }

    fn point_inside_preview_card_rect(rect: &RECT, screen_x: i32, screen_y: i32) -> bool {
        let rel_l = PREVIEW_CARD_REL_L.load(Ordering::Acquire);
        let rel_t = PREVIEW_CARD_REL_T.load(Ordering::Acquire);
        let rel_r = PREVIEW_CARD_REL_R.load(Ordering::Acquire);
        let rel_b = PREVIEW_CARD_REL_B.load(Ordering::Acquire);
        RoundedBox {
            left: rect.left + rel_l,
            top: rect.top + rel_t,
            right: rect.left + rel_r,
            bottom: rect.top + rel_b,
            radius: PREVIEW_CARD_RADIUS_PHYS.load(Ordering::Acquire),
        }
        .contains_point(screen_x, screen_y, false)
    }

    unsafe extern "system" fn preview_passthrough_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_ERASEBKGND {
            return LRESULT(1);
        }
        if msg == WM_MOUSEACTIVATE {
            return LRESULT(MA_NOACTIVATE as isize);
        }
        if msg == WM_NCHITTEST {
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut rect = RECT::default();
            // SAFETY: `GetWindowRect` is a read-only Win32 query on the live preview `hwnd`.
            if unsafe { GetWindowRect(hwnd, &mut rect).is_ok() }
                && !point_inside_preview_card_rect(&rect, sx, sy)
            {
                return LRESULT(HTTRANSPARENT as isize);
            }
        }
        // SAFETY: Forwards the message to the original toolkit `WNDPROC` and retires on `WM_NCDESTROY`.
        unsafe { forward_to_original_wndproc(hwnd, msg, wparam, lparam) }
    }

    pub(crate) fn position_hover_preview_popup(placement: HoverPopupPlacement) -> bool {
        let Some(preview_hwnd) = resolve_or_register_role_popup_hwnd(WindowRole::HoverPreview)
        else {
            return true;
        };
        let Some(registered_main_hwnd) = resolve_registered_main_hwnd() else {
            return true;
        };
        let Some((main_l, main_t, main_r, main_b)) =
            compute_visual_rect_for_main_hwnd(registered_main_hwnd)
        else {
            return true;
        };
        let shadow_pad = placement.phys_shadow_margin.max(0);
        let (nc_w, nc_h) = non_client_size_delta(preview_hwnd);
        let canvas_w = placement.phys_canvas_w.max(24);
        let canvas_h = placement.phys_canvas_h.max(24);
        let card_w = placement.phys_card_w.clamp(24, canvas_w);
        let card_h = placement.phys_card_h.clamp(24, canvas_h);
        let card_radius = placement.phys_card_radius.max(0);
        let total_w = canvas_w + shadow_pad * 2 + nc_w;
        let total_h = canvas_h + shadow_pad * 2 + nc_h;
        let gap = placement.gap_phys.max(0);

        // SAFETY: `preview_hwnd` was validated by `IsWindow`; disables DWM frame once per HWND,
        // installs `preview_passthrough_wndproc`, and positions beside the main panel with `SWP_NOACTIVATE`.
        unsafe {
            let preview_raw = preview_hwnd.0 as usize;
            let wrapper_addr = preview_passthrough_wndproc as *const () as usize as isize;
            global_subclass_chain_table().register_wrapper_proc(wrapper_addr);

            if CONFIGURED_PREVIEW_HWND.load(Ordering::Acquire) != preview_raw {
                suppress_dwm_frame_and_shadow(preview_hwnd);
                let cur_ex = GetWindowLongPtrW(preview_hwnd, GWL_EXSTYLE);
                let desired_ex =
                    (cur_ex & !(WS_EX_TRANSPARENT.0 as isize) & !(WS_EX_NOACTIVATE.0 as isize))
                        | (WS_EX_TOOLWINDOW.0 as isize);
                if desired_ex != cur_ex {
                    let _ = SetWindowLongPtrW(preview_hwnd, GWL_EXSTYLE, desired_ex);
                }
                install_wndproc_subclass(preview_hwnd, wrapper_addr);
                CONFIGURED_PREVIEW_HWND.store(preview_raw, Ordering::Release);
            }
            let _ = apply_capture_protection_to_hwnd(
                preview_hwnd,
                global_window_chrome().desired_capture_protection(),
            );

            let pad_y = (canvas_h - card_h).max(0) / 2;
            let (vis_x, vis_y, on_left) = if let Some((wl, wt, wr, wb)) =
                monitor_work_area_for_window(registered_main_hwnd)
            {
                let fits_left = main_l - gap - card_w >= wl + 4;
                let fits_right = main_r + gap + card_w <= wr - 4;
                let on_left = fits_left || !fits_right;
                let x = if on_left {
                    main_l - gap - canvas_w
                } else {
                    main_r + gap
                };
                let anchor_y = placement.phys_row_center_y.clamp(main_t, main_b);
                let min_vis_y = wt + 6 - pad_y;
                let max_vis_y = (wb - 6 - pad_y - card_h).max(min_vis_y);
                let y = (anchor_y - canvas_h / 2).clamp(min_vis_y, max_vis_y);
                (x, y, on_left)
            } else {
                (
                    main_l - gap - canvas_w,
                    placement.phys_row_center_y - canvas_h / 2,
                    true,
                )
            };

            let rel_l = if on_left {
                shadow_pad + (canvas_w - card_w)
            } else {
                shadow_pad
            };
            let rel_t = shadow_pad + pad_y;
            PREVIEW_CARD_REL_L.store(rel_l, Ordering::Release);
            PREVIEW_CARD_REL_T.store(rel_t, Ordering::Release);
            PREVIEW_CARD_REL_R.store(rel_l + card_w, Ordering::Release);
            PREVIEW_CARD_REL_B.store(rel_t + card_h, Ordering::Release);
            PREVIEW_CARD_RADIUS_PHYS.store(card_radius, Ordering::Release);

            let target_x = vis_x - shadow_pad;
            let target_y = vis_y - shadow_pad;
            global_window_chrome().set_hover_card_rect_phys(Some((
                target_x + rel_l,
                target_y + rel_t,
                target_x + rel_l + card_w,
                target_y + rel_t + card_h,
            )));

            let already_visible = IsWindowVisible(preview_hwnd).as_bool();
            let mut cur_rect = RECT::default();
            let got_rect = GetWindowRect(preview_hwnd, &mut cur_rect).is_ok();
            let same_size = got_rect
                && (cur_rect.right - cur_rect.left) == total_w
                && (cur_rect.bottom - cur_rect.top) == total_h;
            let same_pos = got_rect && cur_rect.left == target_x && cur_rect.top == target_y;
            if !(already_visible && same_size && same_pos) {
                let mut flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOCOPYBITS;
                if same_size {
                    flags |= SWP_NOSIZE;
                }
                if same_pos {
                    flags |= SWP_NOMOVE;
                }
                if already_visible {
                    flags |= SWP_NOZORDER;
                } else {
                    flags |= SWP_SHOWWINDOW;
                }
                let _ = SetWindowPos(
                    preview_hwnd,
                    if already_visible {
                        None
                    } else {
                        Some(HWND_TOPMOST)
                    },
                    target_x,
                    target_y,
                    total_w,
                    total_h,
                    flags,
                );
            }
            on_left
        }
    }

    pub(crate) fn activate_hover_preview_popup(own_process_foreground: bool) {
        if !own_process_foreground {
            return;
        }
        let roles = global_window_roles();
        let cached = roles.get(WindowRole::HoverPreview);
        if cached == 0 || roles.is_reserved_for_other_role(cached, WindowRole::HoverPreview) {
            return;
        }
        let hwnd = HWND(cached as *mut core::ffi::c_void);
        // SAFETY: `IsWindow` and `IsWindowVisible` validate `hwnd`; `SetForegroundWindow` activates
        // the visible same-process popup in-place without changing its bounds or Z-order.
        unsafe {
            if IsWindow(Some(hwnd)).as_bool()
                && IsWindowVisible(hwnd).as_bool()
                && GetForegroundWindow() != hwnd
            {
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }

    pub(crate) fn restore_main_window_focus_from_hover_preview() {
        let preview_cached = global_window_roles().get(WindowRole::HoverPreview);
        if preview_cached == 0 {
            return;
        }
        let Some(main_hwnd) = resolve_registered_main_hwnd() else {
            return;
        };
        // SAFETY: `GetForegroundWindow` is read-only; only transfers activation back to `main_hwnd`
        // when the hover preview popup itself currently holds foreground activation.
        unsafe {
            let fg = GetForegroundWindow();
            if fg.0 as usize == preview_cached
                && IsWindow(Some(main_hwnd)).as_bool()
                && IsWindowVisible(main_hwnd).as_bool()
            {
                let _ = SetForegroundWindow(main_hwnd);
            }
        }
    }

    pub(crate) fn hide_hover_preview_popup() {
        restore_main_window_focus_from_hover_preview();
        let roles = global_window_roles();
        let cached = roles.get(WindowRole::HoverPreview);
        if cached == 0 {
            return;
        }
        if roles.is_reserved_for_other_role(cached, WindowRole::HoverPreview) {
            roles.unregister(WindowRole::HoverPreview);
            return;
        }
        let hwnd = HWND(cached as *mut core::ffi::c_void);
        // SAFETY: `IsWindow` validates the cached HWND before hiding it via `ShowWindow(SW_HIDE)`.
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = ShowWindow(hwnd, SW_HIDE);
            } else {
                roles.unregister(WindowRole::HoverPreview);
            }
        }
    }

    pub(crate) fn is_cursor_over_main_window() -> Option<bool> {
        let hwnd = resolve_registered_main_hwnd()?;
        let margin = shadow_margin_for_hwnd(hwnd);
        let radius = corner_radius_for_hwnd(hwnd);
        let slop = resize_hit_slop_for_hwnd(hwnd);
        // SAFETY: `hwnd` was validated by `IsWindow`; `GetCursorPos` and `GetWindowRect`
        // are read-only Win32 queries populating stack structs.
        unsafe {
            let mut pt = POINT::default();
            let mut rect = RECT::default();
            if GetCursorPos(&mut pt).is_ok() && GetWindowRect(hwnd, &mut rect).is_ok() {
                let visual_rect = (
                    rect.left + margin,
                    rect.top + margin,
                    rect.right - margin,
                    rect.bottom - margin,
                );
                let hit = main_window_interactive_box(visual_rect, radius, slop)
                    .contains_point(pt.x, pt.y, true);
                Some(hit)
            } else {
                None
            }
        }
    }

    pub(crate) fn is_cursor_over_hover_preview() -> Option<bool> {
        let cached = global_window_roles().get(WindowRole::HoverPreview);
        if cached == 0 {
            return Some(false);
        }
        let hwnd = HWND(cached as *mut core::ffi::c_void);
        // SAFETY: Validates `hwnd` and visibility before querying cursor and window rects.
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
                return Some(false);
            }
            let mut pt = POINT::default();
            let mut rect = RECT::default();
            if GetCursorPos(&mut pt).is_ok() && GetWindowRect(hwnd, &mut rect).is_ok() {
                Some(point_inside_preview_card_rect(&rect, pt.x, pt.y))
            } else {
                None
            }
        }
    }

    pub(crate) fn is_cursor_over_tray_menu() -> Option<bool> {
        let hwnd = resolve_or_register_role_popup_hwnd(WindowRole::TrayMenu)?;
        // SAFETY: Validates `hwnd` liveness and visibility before reading cursor and window rects.
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
                return None;
            }
            let mut pt = POINT::default();
            let mut rect = RECT::default();
            if GetCursorPos(&mut pt).is_ok() {
                if let Some(hit) =
                    global_window_chrome().is_point_in_transient_popup_hit_rects(pt.x, pt.y)
                {
                    return Some(hit);
                }
                if GetWindowRect(hwnd, &mut rect).is_ok() {
                    let shadow_pad = global_window_chrome().tray_shadow_margin_phys().max(0);
                    let (nc_w, nc_h) = non_client_size_delta(hwnd);
                    let left = rect.left + shadow_pad;
                    let top = rect.top + shadow_pad;
                    let right = rect.right - shadow_pad - nc_w;
                    let bottom = rect.bottom - shadow_pad - nc_h;
                    return Some(pt.x >= left && pt.x < right && pt.y >= top && pt.y < bottom);
                }
            }
            None
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn preview_card_hit_test_uses_shared_rounded_box_geometry() {
            PREVIEW_CARD_REL_L.store(20, Ordering::Release);
            PREVIEW_CARD_REL_T.store(10, Ordering::Release);
            PREVIEW_CARD_REL_R.store(120, Ordering::Release);
            PREVIEW_CARD_REL_B.store(110, Ordering::Release);
            PREVIEW_CARD_RADIUS_PHYS.store(14, Ordering::Release);

            let rect = RECT {
                left: 100,
                top: 200,
                right: 260,
                bottom: 340,
            };
            assert!(point_inside_preview_card_rect(&rect, 170, 260));
            assert!(!point_inside_preview_card_rect(&rect, 110, 260));
            assert!(!point_inside_preview_card_rect(&rect, 120, 210));
        }

        #[test]
        fn tray_and_preview_reset_clears_roles_without_touching_subclass_entries() {
            let wrapper_addr = preview_passthrough_wndproc as *const () as usize as isize;
            let table = global_subclass_chain_table();
            table.register_wrapper_proc(wrapper_addr);

            global_window_chrome().set_tray_shadow_margin_phys(24);
            reset_tray_popup_window();
            assert_eq!(global_window_chrome().tray_shadow_margin_phys(), 0);
            assert_eq!(global_window_roles().get(WindowRole::TrayMenu), 0);

            reset_hover_preview_window();
            assert_eq!(global_window_roles().get(WindowRole::HoverPreview), 0);
            assert_eq!(global_window_chrome().hover_card_rect_phys(), None);
            assert_eq!(is_cursor_over_hover_preview(), Some(false));
        }

        #[test]
        fn counterexample_global_capture_protection_shields_context_popup_even_without_explicit_flag()
         {
            assert!(super::super::effective_popup_capture_exclusion(false, true));
            assert!(super::super::effective_popup_capture_exclusion(true, false));
            assert!(super::super::effective_popup_capture_exclusion(true, true));
            assert!(!super::super::effective_popup_capture_exclusion(
                false, false
            ));
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) use imp::*;
