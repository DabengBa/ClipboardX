use super::*;

#[test]
fn capture_protection_maps_to_nswindow_sharing_types() {
    assert_eq!(
        sharing_type_for_capture_protection(true),
        NS_WINDOW_SHARING_NONE
    );
    assert_eq!(
        sharing_type_for_capture_protection(false),
        NS_WINDOW_SHARING_READ_ONLY
    );
}

#[test]
fn logical_corner_radius_converts_retina_and_handles_invalid_scale() {
    assert_eq!(logical_corner_radius(24, 2.0), 12.0);
    assert_eq!(logical_corner_radius(12, 1.0), 12.0);
    assert_eq!(logical_corner_radius(12, 0.0), 12.0);
    assert_eq!(logical_corner_radius(-8, 2.0), 0.0);
}

#[test]
fn space_collection_behavior_toggles_cleanly_between_hidden_and_visible_states() {
    let hidden = main_window_collection_behavior(false);
    let visible = main_window_collection_behavior(true);

    assert_eq!(hidden, MAIN_WINDOW_HIDDEN_COLLECTION_BEHAVIOR);
    assert_eq!(visible, MAIN_WINDOW_VISIBLE_COLLECTION_BEHAVIOR);
    assert_ne!(hidden, visible);

    assert_ne!(hidden & NS_WINDOW_COLLECTION_BEHAVIOR_STATIONARY, 0);
    assert_ne!(
        hidden & NS_WINDOW_COLLECTION_BEHAVIOR_MOVE_TO_ACTIVE_SPACE,
        0
    );
    assert_ne!(
        hidden & NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY,
        0
    );
    assert_eq!(
        hidden & NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES,
        0,
        "AppKit forbids combining MoveToActiveSpace with CanJoinAllSpaces"
    );

    assert_ne!(visible & NS_WINDOW_COLLECTION_BEHAVIOR_STATIONARY, 0);
    assert_ne!(
        visible & NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES,
        0
    );
    assert_ne!(
        visible & NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY,
        0
    );
    assert_eq!(
        visible & NS_WINDOW_COLLECTION_BEHAVIOR_MOVE_TO_ACTIVE_SPACE,
        0,
        "AppKit forbids combining CanJoinAllSpaces with MoveToActiveSpace"
    );

    let backend = MacosWindowFrameBackend::new();
    assert!(
        backend
            .begin_atomic_window_transition(0, 0, 320, 480, false)
            .is_none()
    );
}

#[test]
fn content_min_size_points_accounts_for_custom_shadow_margins_across_stages() {
    assert_eq!(content_min_size_points(38.0, 38.0, 14.0), (66.0, 66.0));
    assert_eq!(content_min_size_points(280.0, 320.0, 14.0), (308.0, 348.0));
    assert_eq!(content_min_size_points(560.0, 320.0, 14.0), (588.0, 348.0));
    assert_eq!(content_min_size_points(f32::NAN, -10.0, -5.0), (38.0, 24.0));
    assert_eq!(
        content_max_size_points(640.0, 1400.0, 14.0),
        (668.0, 1428.0)
    );
    assert_eq!(
        content_max_size_points(f32::NAN, f32::INFINITY, -2.0),
        (1280.0, 1400.0)
    );
}

#[test]
fn counterexample_cocoa_y_up_top_and_bottom_resize_edges_do_not_invert() {
    let start = CocoaFrameRect {
        x: 200.0,
        y: 300.0,
        width: 728.0,
        height: 468.0,
    };
    let min_outer = (588.0, 368.0);
    let max_outer = (1308.0, 1428.0);

    // Cocoa +Y points upward: dragging Top upward (+80) expands height while bottom stays 300.
    let top_grown = compute_cocoa_resize_frame(
        start,
        (500.0, 768.0),
        (500.0, 848.0),
        WindowResizeEdge::Top,
        min_outer,
        max_outer,
    );
    assert_eq!(top_grown.x, start.x);
    assert_eq!(top_grown.width, start.width);
    assert_eq!(top_grown.y, 300.0);
    assert_eq!(top_grown.height, 548.0);

    // Dragging Bottom downward (-80) expands height while top edge (300 + 468 = 768) stays fixed.
    let bottom_grown = compute_cocoa_resize_frame(
        start,
        (500.0, 300.0),
        (500.0, 220.0),
        WindowResizeEdge::Bottom,
        min_outer,
        max_outer,
    );
    assert_eq!(bottom_grown.x, start.x);
    assert_eq!(bottom_grown.width, start.width);
    assert_eq!(bottom_grown.y, 220.0);
    assert_eq!(bottom_grown.height, 548.0);
    assert_eq!(bottom_grown.y + bottom_grown.height, start.y + start.height);

    // Dragging Left far past minimum width must clamp without pushing the pinned right edge.
    let left_clamped = compute_cocoa_resize_frame(
        start,
        (200.0, 500.0),
        (900.0, 500.0),
        WindowResizeEdge::Left,
        min_outer,
        max_outer,
    );
    assert_eq!(left_clamped.width, min_outer.0);
    assert_eq!(left_clamped.x + left_clamped.width, start.x + start.width);
    assert_eq!(left_clamped.y, start.y);
    assert_eq!(left_clamped.height, start.height);

    // Non-finite pointer samples must fail closed and leave the frame unchanged.
    let invalid = compute_cocoa_resize_frame(
        start,
        (200.0, 500.0),
        (f64::NAN, f64::INFINITY),
        WindowResizeEdge::TopLeft,
        min_outer,
        max_outer,
    );
    assert_eq!(invalid, start);
}

#[test]
fn prop_cocoa_resize_preserves_anchor_edges_and_size_bounds() {
    let edges = [
        WindowResizeEdge::Top,
        WindowResizeEdge::TopRight,
        WindowResizeEdge::Right,
        WindowResizeEdge::BottomRight,
        WindowResizeEdge::Bottom,
        WindowResizeEdge::BottomLeft,
        WindowResizeEdge::Left,
        WindowResizeEdge::TopLeft,
    ];
    for edge in edges {
        let encoded = encode_resize_edge(edge);
        assert_eq!(decode_resize_edge(encoded), Some(edge));
    }
    assert_eq!(decode_resize_edge(0), None);
    assert_eq!(decode_resize_edge(9), None);

    let mut seed: u64 = 0x5EED_C0CA_2026_1213;
    let mut next_u64 = || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        seed
    };
    let mut next_range = |lo: f64, hi: f64| -> f64 {
        let unit = (next_u64() >> 11) as f64 / ((1u64 << 53) as f64);
        lo + (hi - lo) * unit
    };

    for _ in 0..600 {
        let min_w = next_range(280.0, 620.0);
        let min_h = next_range(340.0, 520.0);
        let max_w = min_w + next_range(0.0, 900.0);
        let max_h = min_h + next_range(0.0, 900.0);
        let start = CocoaFrameRect {
            x: next_range(-1920.0, 3840.0),
            y: next_range(-1080.0, 2160.0),
            width: next_range(min_w, max_w),
            height: next_range(min_h, max_h),
        };
        let start_mouse = (next_range(-1920.0, 3840.0), next_range(-1080.0, 2160.0));
        let dx = next_range(-1600.0, 1600.0);
        let dy = next_range(-1600.0, 1600.0);
        let cur_mouse = (start_mouse.0 + dx, start_mouse.1 + dy);

        for edge in edges {
            // Zero-delta invariant: initial click never snaps or shifts the window.
            let zero = compute_cocoa_resize_frame(
                start,
                start_mouse,
                start_mouse,
                edge,
                (min_w, min_h),
                (max_w, max_h),
            );
            assert_eq!(zero, start);

            let next = compute_cocoa_resize_frame(
                start,
                start_mouse,
                cur_mouse,
                edge,
                (min_w, min_h),
                (max_w, max_h),
            );
            assert!(next.width >= min_w - 1e-6 && next.width <= max_w + 1e-6);
            assert!(next.height >= min_h - 1e-6 && next.height <= max_h + 1e-6);

            match edge {
                WindowResizeEdge::Right
                | WindowResizeEdge::TopRight
                | WindowResizeEdge::BottomRight => {
                    assert!((next.x - start.x).abs() < 1e-6);
                }
                WindowResizeEdge::Left
                | WindowResizeEdge::TopLeft
                | WindowResizeEdge::BottomLeft => {
                    let start_right = start.x + start.width;
                    let next_right = next.x + next.width;
                    assert!((next_right - start_right).abs() < 1e-6);
                }
                WindowResizeEdge::Top | WindowResizeEdge::Bottom => {
                    assert_eq!(next.x, start.x);
                    assert_eq!(next.width, start.width);
                }
            }

            match edge {
                WindowResizeEdge::Top | WindowResizeEdge::TopLeft | WindowResizeEdge::TopRight => {
                    assert!((next.y - start.y).abs() < 1e-6);
                }
                WindowResizeEdge::Bottom
                | WindowResizeEdge::BottomLeft
                | WindowResizeEdge::BottomRight => {
                    let start_top = start.y + start.height;
                    let next_top = next.y + next.height;
                    assert!((next_top - start_top).abs() < 1e-6);
                }
                WindowResizeEdge::Left | WindowResizeEdge::Right => {
                    assert_eq!(next.y, start.y);
                    assert_eq!(next.height, start.height);
                }
            }
        }
    }
}

#[test]
fn counterexample_macos_resize_stays_active_when_cg_button_lags_appkit_mask() {
    // Reproduces macOS VM (`usb-tablet`) / three-finger drag sessions where
    // `CGEventSourceButtonState(..., 0)` briefly reports `false` while AppKit's
    // `[NSEvent pressedMouseButtons]` bit 0 is set.
    assert!(is_primary_mouse_button_held(0b0001, false));
    assert!(is_primary_mouse_button_held(0b0000, true));
    assert!(!is_primary_mouse_button_held(0b0010, false));
    assert!(!is_primary_mouse_button_held(0b0000, false));
    const {
        assert!(
            RESIZE_TRACKING_POLL_INTERVAL_SECS > 0.0 && RESIZE_TRACKING_POLL_INTERVAL_SECS <= 0.016
        );
    }
}

#[test]
fn property_primary_mouse_button_held_matches_bit0_or_cg_signal() {
    for mask in 0_usize..64 {
        let bit0 = (mask & 1) != 0;
        assert_eq!(is_primary_mouse_button_held(mask, false), bit0);
        assert!(is_primary_mouse_button_held(mask, true));
    }
}

#[test]
fn counterexample_macos_window_drag_guards_perform_drag_against_non_mousedown_events() {
    // Async GPUI dispatch often arrives when `[NSApp currentEvent]` is `LeftMouseDragged` (6),
    // `MouseMoved` (5), `AppKitDefined` (13), `nil`, or belongs to a different window; passing
    // those to `performWindowDragWithEvent:` raises an AppKit ObjC exception or drags the
    // wrong surface.
    assert_eq!(
        select_macos_window_drag_strategy(true, Some(NS_EVENT_TYPE_LEFT_MOUSE_DOWN), true),
        MacosWindowDragStrategy::NativePerformDrag
    );
    assert_eq!(
        select_macos_window_drag_strategy(true, Some(NS_EVENT_TYPE_LEFT_MOUSE_DOWN), false),
        MacosWindowDragStrategy::ManualTrackingFallback
    );
    for non_down in [None, Some(2), Some(5), Some(6), Some(13)] {
        assert_eq!(
            select_macos_window_drag_strategy(true, non_down, true),
            MacosWindowDragStrategy::ManualTrackingFallback
        );
    }
    assert_eq!(
        select_macos_window_drag_strategy(false, Some(NS_EVENT_TYPE_LEFT_MOUSE_DOWN), true),
        MacosWindowDragStrategy::Abort
    );
    assert_eq!(
        select_macos_window_drag_strategy(false, None, false),
        MacosWindowDragStrategy::Abort
    );

    let start = CocoaFrameRect {
        x: 120.0,
        y: 340.0,
        width: 420.0,
        height: 600.0,
    };
    assert_eq!(
        compute_cocoa_drag_frame(start, (200.0, 500.0), (245.5, 470.0)),
        CocoaFrameRect {
            x: 165.5,
            y: 310.0,
            width: 420.0,
            height: 600.0,
        }
    );
    assert_eq!(
        compute_cocoa_drag_frame(start, (200.0, 500.0), (f64::NAN, 470.0)),
        start
    );
}

#[test]
fn property_macos_window_drag_strategy_and_translation_preserve_size_and_safety() {
    for ev_type in 0_usize..=40 {
        for same_win in [false, true] {
            assert_eq!(
                select_macos_window_drag_strategy(false, Some(ev_type), same_win),
                MacosWindowDragStrategy::Abort
            );
            let expected = if ev_type == NS_EVENT_TYPE_LEFT_MOUSE_DOWN && same_win {
                MacosWindowDragStrategy::NativePerformDrag
            } else {
                MacosWindowDragStrategy::ManualTrackingFallback
            };
            assert_eq!(
                select_macos_window_drag_strategy(true, Some(ev_type), same_win),
                expected
            );
        }
    }

    let start = CocoaFrameRect {
        x: -1440.0,
        y: 120.0,
        width: 480.0,
        height: 640.0,
    };
    let mut seed: u64 = 0xD2A6_2026_1213_0001;
    for _ in 0..256 {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let dx = ((seed & 0xFFFF) as i16) as f64 / 16.0;
        let dy = (((seed >> 16) & 0xFFFF) as i16) as f64 / 16.0;
        let origin_mouse = (300.0, 400.0);
        let moved = compute_cocoa_drag_frame(
            start,
            origin_mouse,
            (origin_mouse.0 + dx, origin_mouse.1 + dy),
        );
        assert_eq!(moved.width, start.width);
        assert_eq!(moved.height, start.height);
        assert!((moved.x - (start.x + dx)).abs() < 1e-9);
        assert!((moved.y - (start.y + dy)).abs() < 1e-9);
        let back = compute_cocoa_drag_frame(
            moved,
            (origin_mouse.0 + dx, origin_mouse.1 + dy),
            origin_mouse,
        );
        assert!((back.x - start.x).abs() < 1e-9);
        assert!((back.y - start.y).abs() < 1e-9);
    }
}
