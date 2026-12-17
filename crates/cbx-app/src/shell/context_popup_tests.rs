//! Unit, counterexample, and property tests for external context menu origin clamping,
//! fixed dual-slot cascading submenu geometry, transparent hit-rect passthrough, and focus rules.

use std::time::Duration;

use super::*;

#[test]
fn cascading_submenu_opens_beside_main_menu_without_moving_main_origin() {
    let work = (0, 0, 1920, 1040);
    let right_layout =
        compute_cascading_submenu_layout((400, 200), (208, 268), (288, 267), work, 6, 8, false);
    assert!(!right_layout.submenu_on_left);
    assert_eq!(right_layout.window_x, 400);
    assert_eq!(right_layout.window_y, 200);
    assert_eq!(right_layout.window_w, 208 + 6 + 288);
    assert_eq!(right_layout.main_offset_x, 0);
    assert_eq!(right_layout.main_offset_y, 0);

    // Near the right monitor edge, the submenu flips cleanly to the left while keeping
    // the main menu pinned at screen X = 1700.
    let left_layout =
        compute_cascading_submenu_layout((1700, 200), (208, 268), (288, 267), work, 6, 8, false);
    assert!(left_layout.submenu_on_left);
    assert_eq!(left_layout.window_x, 1700 - 6 - 288);
    assert_eq!(left_layout.window_x + left_layout.main_offset_x, 1700);
    assert_eq!(left_layout.window_w, 288 + 6 + 208);
}

#[test]
fn counterexample_right_docked_slim_panel_cascading_submenu_expands_further_left_away_from_panel() {
    let work = (0, 0, 1920, 1040);
    // Slim panel docked near the right screen edge.
    let panel_rect = (1600, 120, 1900, 560);
    let (mx, my, placed_on_left) =
        compute_external_context_menu_origin(panel_rect, 260, 208, 268, work, 6, 8);
    assert!(placed_on_left);
    assert_eq!(mx, 1600 - 6 - 208);

    // Hovering "Clean & Transform" must expand the submenu to the LEFT of the main context
    // menu so it never covers the right-docked slim panel.
    let sub = compute_cascading_submenu_layout(
        (mx, my),
        (208, 268),
        (288, 267),
        work,
        6,
        8,
        placed_on_left,
    );
    assert!(sub.submenu_on_left);
    assert_eq!(sub.window_x, mx - 6 - 288);
    assert_eq!(sub.window_x + sub.window_w, mx + 208);
    assert_eq!(sub.window_x + sub.main_offset_x, mx);
    assert_eq!(sub.window_y + sub.main_offset_y, my);

    // Fixed dual-slot canvas keeps main_card pixel-locked at (mx, my) with exact 6px gap from
    // panel_rect.0 while passing clicks through the collapsed submenu slot.
    let (closed_main, closed_sub) = sub.hit_rects(208, 268, 288, 267, false);
    let (open_main, open_sub) = sub.hit_rects(208, 268, 288, 267, true);
    assert_eq!(closed_main, (mx, my, mx + 208, my + 268));
    assert_eq!(open_main, closed_main);
    assert_eq!(panel_rect.0 - open_main.2, 6);
    assert!(closed_sub.is_none());
    assert_eq!(open_sub, Some((mx - 6 - 288, my, mx, my + 268)));
    assert!(
        sub.window_x + sub.window_w <= panel_rect.0 - 6,
        "cascading submenu overlay [{}, {}] must stay completely clear of panel [{}, {}]",
        sub.window_x,
        sub.window_x + sub.window_w,
        panel_rect.0,
        panel_rect.2
    );
}

#[test]
fn property_cascading_submenu_stays_outward_from_panel_and_preserves_main_origin() {
    let mut seed: u64 = 0xCAFE_BEEF_2026_1217;
    let mut next_u32 = || -> u32 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed & 0xFFFF_FFFF) as u32
    };

    let work = (0, 0, 1920, 1040);
    let (mw, mh) = (208, 268);
    let (sw, sh) = (288, 267);
    for _ in 0..256 {
        let panel_x = 16 + (next_u32() % (1920 - 300 - 32)) as i32;
        let panel_y = 40 + (next_u32() % 420) as i32;
        let panel_rect = (panel_x, panel_y, panel_x + 300, panel_y + 440);
        let row_top_y = panel_y + 60 + (next_u32() % 340) as i32;

        let (mx, my, on_left) =
            compute_external_context_menu_origin(panel_rect, row_top_y, mw, mh, work, 6, 8);
        let sub =
            compute_cascading_submenu_layout((mx, my), (mw, mh), (sw, sh), work, 6, 8, on_left);

        // Overlay stays inside monitor work area.
        assert!(sub.window_x >= work.0 + 8 && sub.window_x + sub.window_w <= work.2 - 8);
        assert!(sub.window_y >= work.1 + 8 && sub.window_y + sub.window_h <= work.3 - 8);

        // Main menu stays pinned at its exact screen coordinates across collapsed/expanded states.
        assert_eq!(sub.window_x + sub.main_offset_x, mx);
        assert_eq!(sub.window_y + sub.main_offset_y, my);
        let (closed_main, closed_sub) = sub.hit_rects(mw, mh, sw, sh, false);
        let (open_main, open_sub) = sub.hit_rects(mw, mh, sw, sh, true);
        assert_eq!(closed_main, (mx, my, mx + mw, my + mh));
        assert_eq!(open_main, closed_main);
        assert!(closed_sub.is_none());
        assert!(open_sub.is_some());

        // Main card never overflows the right/bottom boundary of the fixed canvas.
        assert!(sub.main_offset_x + mw <= sub.window_w);
        assert!(sub.main_offset_y + mh <= sub.window_h);
        assert!(sub.sub_offset_x + sw <= sub.window_w);
        assert!(sub.sub_offset_y + sh <= sub.window_h);

        // Whenever outward room exists on the side away from the panel, the submenu expands
        // outward and never overlaps the main panel horizontally.
        if on_left && mx - 6 - sw >= work.0 + 8 {
            assert!(sub.submenu_on_left);
            assert!(sub.window_x + sub.window_w <= panel_rect.0 - 6);
        } else if !on_left && mx + mw + 6 + sw <= work.2 - 8 {
            assert!(!sub.submenu_on_left);
            assert!(sub.window_x >= panel_rect.2 + 6);
        }
    }
}

#[test]
fn counterexample_right_docked_slim_panel_flips_context_menu_to_left_side_at_row_top() {
    let work_area = (0, 0, 1920, 1040);
    let main_rect = (1612, 120, 1912, 560);
    let row_top_y = 216;
    let (vis_x, vis_y, on_left) =
        compute_external_context_menu_origin(main_rect, row_top_y, 208, 268, work_area, 6, 8);
    assert!(
        on_left,
        "context menu must flip to the left side when right-edge space is insufficient"
    );
    assert_eq!(vis_x, 1612 - 6 - 208);
    assert_eq!(
        vis_y, row_top_y,
        "context menu top must align directly with the hovered row start Y"
    );
}

#[test]
fn property_external_context_menu_stays_outside_panel_and_inside_work_area() {
    let mut seed: u64 = 0x5EED_C0DE_2026_1208;
    let mut next_u32 = || -> u32 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed & 0xFFFF_FFFF) as u32
    };

    let work = (-1920, 0, 1920, 1080);
    for _ in 0..256 {
        let panel_w = 300;
        let panel_x = work.0 + (next_u32() % ((work.2 - work.0 - panel_w) as u32)) as i32;
        let panel_y = 40 + (next_u32() % 500) as i32;
        let main_rect = (panel_x, panel_y, panel_x + panel_w, panel_y + 440);
        let row_top_y = panel_y + 60 + (next_u32() % 360) as i32;
        let menu_w = 200 + (next_u32() % 90) as i32;
        let menu_h = 180 + (next_u32() % 180) as i32;

        let (x, y, on_left) =
            compute_external_context_menu_origin(main_rect, row_top_y, menu_w, menu_h, work, 6, 8);
        assert!(x >= work.0 + 8 && x + menu_w <= work.2 - 8);
        assert!(y >= work.1 + 8 && y + menu_h <= work.3 - 8);
        if on_left {
            assert!(x + menu_w <= main_rect.0 - 6);
        } else {
            assert!(x >= main_rect.2 + 6);
        }
        if row_top_y + menu_h <= work.3 - 8 && row_top_y >= work.1 + 8 {
            assert_eq!(y, row_top_y);
        }
    }
}

#[test]
fn counterexample_non_activating_context_menu_stays_open_while_extension_popup_holds_focus() {
    assert!(!should_close_external_context_menu(
        ExternalContextMenuCloseInput {
            elapsed: Duration::from_millis(800),
            non_activating: true,
            transient_target_alive: true,
            strict_os_fg: true,
            os_fg: false,
            popup_active: false,
            main_active: false,
            mouse_just_pressed: false,
            cursor_over_popup: None,
        }
    ));
    assert!(should_close_external_context_menu(
        ExternalContextMenuCloseInput {
            elapsed: Duration::from_millis(800),
            non_activating: true,
            transient_target_alive: true,
            strict_os_fg: true,
            os_fg: false,
            popup_active: false,
            main_active: false,
            mouse_just_pressed: true,
            cursor_over_popup: Some(false),
        }
    ));
    assert!(should_close_external_context_menu(
        ExternalContextMenuCloseInput {
            elapsed: Duration::from_millis(400),
            non_activating: true,
            transient_target_alive: false,
            strict_os_fg: true,
            os_fg: false,
            popup_active: false,
            main_active: false,
            mouse_just_pressed: false,
            cursor_over_popup: None,
        }
    ));
}

#[test]
fn counterexample_slim_external_context_menu_stays_open_across_focus_polls_while_cursor_rests_on_main_panel()
 {
    use cbx_shell_fsm::{
        ExternalContextHoverTracker, merge_panel_cursor_coverage,
        should_restore_main_focus_from_hover_preview,
    };

    for hover_visible in [false, true] {
        assert!(
            !should_restore_main_focus_from_hover_preview(
                false,
                true,
                hover_visible,
                false,
                true,
                false,
                Some(true),
            ),
            "context_popup_active must block hover-preview focus restoration"
        );
    }
    assert!(
        !should_restore_main_focus_from_hover_preview(
            false,
            true,
            false,
            false,
            false,
            false,
            Some(true),
        ),
        "hover-preview focus restoration must not run when no hover preview is visible"
    );

    for elapsed_ms in [0_u64, 16, 60, 120, 220, 300, 600, 2000] {
        assert!(
            !should_close_external_context_menu(ExternalContextMenuCloseInput {
                elapsed: Duration::from_millis(elapsed_ms),
                non_activating: false,
                transient_target_alive: false,
                strict_os_fg: true,
                os_fg: true,
                popup_active: false,
                main_active: true,
                mouse_just_pressed: false,
                cursor_over_popup: Some(false),
            }),
            "activating slim context menu must stay open at {elapsed_ms}ms while companion main panel holds focus"
        );
        assert!(
            !should_close_external_context_menu(ExternalContextMenuCloseInput {
                elapsed: Duration::from_millis(elapsed_ms),
                non_activating: true,
                transient_target_alive: false,
                strict_os_fg: true,
                os_fg: true,
                popup_active: false,
                main_active: true,
                mouse_just_pressed: false,
                cursor_over_popup: Some(false),
            }),
            "non-activating slim context menu must not self-dismiss at {elapsed_ms}ms while ClipboardX owns foreground"
        );
    }

    assert!(!should_close_external_context_menu(
        ExternalContextMenuCloseInput {
            elapsed: Duration::from_millis(30),
            non_activating: true,
            transient_target_alive: true,
            strict_os_fg: true,
            os_fg: true,
            popup_active: false,
            main_active: true,
            mouse_just_pressed: true,
            cursor_over_popup: Some(false),
        }
    ));

    assert!(should_close_external_context_menu(
        ExternalContextMenuCloseInput {
            elapsed: Duration::from_millis(300),
            non_activating: false,
            transient_target_alive: false,
            strict_os_fg: true,
            os_fg: false,
            popup_active: false,
            main_active: false,
            mouse_just_pressed: false,
            cursor_over_popup: None,
        }
    ));

    assert_eq!(
        merge_panel_cursor_coverage(Some(false), false, true),
        Some(true)
    );
    let mut tracker = ExternalContextHoverTracker::new();
    let card = HoverCardRect::from_i32(1308, 216, 1516, 484, true);
    tracker.open(0, Some(card), Some((1620, 240)), Instant::now());
    assert_eq!(
        tracker.is_cursor_over_menu_card(Some((1400, 300))),
        Some(true)
    );
    assert!(
        tracker.is_cursor_over_menu_or_bridge(Some((1519, 240)), 24.0),
        "pointer crossing the 6px gap between main panel and left-docked context menu must remain protected"
    );
}
