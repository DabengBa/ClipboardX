//! Property-based invariants for `cbx-model` domain types, theme color math,
//! multi-monitor display geometry, configuration clamping, and window input arbitration.

use cbx_model::{
    AppConfig, BlindDragOrigin, CocoaMultiDisplaySpace, CocoaScreenMetrics, RgbHex, RoundedBox,
    WindowInputArbiter, WindowInputPhase, clamp_origin_in_work_area, logical_x100_to_phys,
    phys_to_logical_x100,
};
use proptest::prelude::*;

proptest! {
    #[test]
    fn rgb_hex_format_and_parse_roundtrip_and_wcag_bounds(
        raw in 0u32..=0x00FF_FFFFu32,
        other in 0u32..=0x00FF_FFFFu32,
        t in -0.5f32..=1.5f32,
    ) {
        let color = RgbHex(raw);
        let hex = color.to_hex_string();
        prop_assert_eq!(RgbHex::parse_hex(&hex), Some(color));

        let lum = color.relative_luminance();
        prop_assert!((0.0..=1.0).contains(&lum));

        let ratio = color.contrast_ratio(RgbHex(other));
        prop_assert!((1.0..=21.0001).contains(&ratio));

        let mixed = color.mix(RgbHex(other), t);
        prop_assert!(mixed.0 <= 0x00FF_FFFF);
    }

    #[test]
    fn app_config_scale_and_dimension_clamps_stay_finite_and_in_bounds(
        raw_scale in 0u16..=500u16,
        delta in -200i16..=200i16,
        raw_h in -5000.0f32..=5000.0f32,
        raw_slim_w in -5000.0f32..=5000.0f32,
        raw_dual_w in -5000.0f32..=5000.0f32,
        raw_hover_h in -5000.0f32..=5000.0f32,
    ) {
        let cfg = AppConfig {
            ui_scale_percent: raw_scale,
            remembered_window_height: Some(raw_h),
            remembered_slim_width: Some(raw_slim_w),
            remembered_dual_width: Some(raw_dual_w),
            hover_preview_height: Some(raw_hover_h),
            ..Default::default()
        };

        let norm = cfg.normalized_ui_scale_percent();
        prop_assert!((AppConfig::UI_SCALE_MIN..=AppConfig::UI_SCALE_MAX).contains(&norm));

        let stepped = AppConfig::step_ui_scale(raw_scale, delta);
        prop_assert!((AppConfig::UI_SCALE_MIN..=AppConfig::UI_SCALE_MAX).contains(&stepped));

        let eff_h = cfg.effective_window_height();
        prop_assert!((AppConfig::WINDOW_HEIGHT_MIN..=AppConfig::WINDOW_HEIGHT_MAX).contains(&eff_h));

        let eff_slim = cfg.effective_slim_width();
        prop_assert!((AppConfig::SLIM_WIDTH_MIN..=AppConfig::SLIM_WIDTH_MAX).contains(&eff_slim));

        let eff_dual = cfg.effective_dual_width();
        prop_assert!((AppConfig::DUAL_WIDTH_MIN..=AppConfig::DUAL_WIDTH_MAX).contains(&eff_dual));

        let clamped_hover = AppConfig::clamp_hover_preview_height(raw_hover_h);
        prop_assert!(
            (AppConfig::HOVER_PREVIEW_HEIGHT_MIN..=AppConfig::HOVER_PREVIEW_HEIGHT_MAX)
                .contains(&clamped_hover)
        );
    }

    #[test]
    fn dpi_and_work_area_clamping_never_underflow_or_escape_monitor(
        phys in 0i32..=16_000i32,
        dpi in 72u32..=384u32,
        wl in -3840i32..=3840i32,
        wt in -2160i32..=2160i32,
        ww in 320i32..=7680i32,
        wh in 240i32..=4320i32,
        vw in 100i32..=1200i32,
        vh in 100i32..=1000i32,
        px in -8000i32..=8000i32,
        py in -8000i32..=8000i32,
    ) {
        let logical = phys_to_logical_x100(phys, dpi);
        let back = logical_x100_to_phys(logical, dpi);
        prop_assert!((back - phys).abs() <= 2);

        let work = (wl, wt, wl + ww, wt + wh);
        let (cx, cy) = clamp_origin_in_work_area(work, vw, vh, (px, py), 8);
        for (pos, start, span, size, requested) in [(cx, wl, ww, vw, px), (cy, wt, wh, vh, py)] {
            if size > span {
                prop_assert_eq!(pos, start);
            } else {
                let padding = 8.min((span - size) / 2);
                prop_assert!(pos >= start + padding);
                prop_assert!(pos + size <= start + span - padding);
                prop_assert_eq!(pos, requested.clamp(start + padding, start + span - padding - size));
            }
        }
    }

    #[test]
    fn rounded_box_center_always_hits_and_exterior_never_hits(
        l in -1000i32..=1000i32,
        t in -1000i32..=1000i32,
        w in 4i32..=1200i32,
        h in 4i32..=1200i32,
        r in 0i32..=200i32,
    ) {
        let rbox = RoundedBox::from_rect((l, t, l + w, t + h), r);
        prop_assert!(rbox.contains_point(l + w / 2, t + h / 2, false));
        prop_assert!(!rbox.contains_point(l - 1, t + h / 2, true));
        prop_assert!(!rbox.contains_point(l + w, t + h / 2, true));
        prop_assert!(!rbox.contains_point(l + w / 2, t - 1, true));
        prop_assert!(!rbox.contains_point(l + w / 2, t + h, true));
    }

    #[test]
    fn cocoa_adjacent_displays_stitch_without_physical_overlap(
        w1 in 800i32..=2560i32,
        h1 in 600i32..=1600i32,
        w2 in 800i32..=2560i32,
        h2 in 600i32..=1600i32,
        s1_idx in 0usize..3usize,
        s2_idx in 0usize..3usize,
    ) {
        let scales = [1.0, 1.5, 2.0];
        let s1 = scales[s1_idx];
        let s2 = scales[s2_idx];
        let primary = CocoaScreenMetrics {
            frame_pts: (0, 0, w1, h1),
            visible_frame_pts: (0, 24, w1, h1),
            backing_scale: s1,
        };
        let right = CocoaScreenMetrics {
            frame_pts: (w1, 0, w1 + w2, h2),
            visible_frame_pts: (w1, 24, w1 + w2, h2),
            backing_scale: s2,
        };
        let space = CocoaMultiDisplaySpace::new(&[primary, right]);
        let frames = space.all_frames_phys();
        prop_assert_eq!(frames.len(), 2);
        prop_assert_eq!(frames[0].2, frames[1].0);
    }

    #[test]
    fn window_input_arbiter_always_converges_to_idle_on_standby(
        ops in prop::collection::vec(0u8..7u8, 1..40),
    ) {
        let mut arbiter = WindowInputArbiter::new();
        for op in ops {
            match op {
                0 => {
                    let _ = arbiter.arm_hotkey_hold("Alt+V");
                }
                1 => {
                    let _ = arbiter.on_key_down("v");
                }
                2 => {
                    let _ = arbiter.on_key_down("a");
                }
                3 => {
                    let _ = arbiter.on_hotkey_physical_poll(false);
                }
                4 => {
                    arbiter.on_text_input_mouse_down();
                }
                5 => {
                    arbiter.on_shell_mouse_down(BlindDragOrigin {
                        window_x: 20.0,
                        window_y: 20.0,
                        screen_cursor: Some((100, 100)),
                        visual_origin: Some((80, 80)),
                        scale_factor: 1.5,
                    });
                    let _ = arbiter.on_pointer_move(true, 40.0, 40.0, Some((130, 130)));
                }
                _ => {
                    let _ = arbiter.on_pointer_up();
                }
            }
        }
        arbiter.on_window_hidden_or_standby();
        prop_assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        prop_assert!(arbiter.allows_search_focus());
        prop_assert!(!arbiter.was_blind_drag_consumed());
    }
}
