//! Multi-monitor work-area clamping, popup invocation positioning, DPI scale estimation,
//! drawer expand/collapse origin planning, and toolkit-agnostic logical popup bounds.

use cbx_domain::{
    AppConfig, WindowPopupPosition, compute_transient_popup_origin, select_work_area_for_point,
    work_span_bounds,
};

use crate::dock_geometry::{
    DOCK_MARGIN_LOGICAL, HOVER_CARD_GAP, LogicalRect, TRAY_MENU_HEIGHT, TRAY_MENU_WIDTH,
};

fn centered_origin_in_work_area(
    work: (i32, i32, i32, i32),
    phys_w: i32,
    phys_h: i32,
    margin: i32,
) -> (i32, i32) {
    let (wl, wt, wr, wb) = work;
    let (min_x, max_x) = work_span_bounds(wl, wr, phys_w, margin);
    let (min_y, max_y) = work_span_bounds(wt, wb, phys_h, margin);
    let cx = (i64::from(wl) + (i64::from(wr) - i64::from(wl) - i64::from(phys_w.max(0))) / 2)
        .clamp(i64::from(min_x), i64::from(max_x)) as i32;
    let cy = (i64::from(wt) + (i64::from(wb) - i64::from(wt) - i64::from(phys_h.max(0))) / 2)
        .clamp(i64::from(min_y), i64::from(max_y)) as i32;
    (cx, cy)
}

fn monitor_fits_panel(work: (i32, i32, i32, i32), phys_w: i32, phys_h: i32) -> bool {
    let w = i64::from(work.2) - i64::from(work.0);
    let h = i64::from(work.3) - i64::from(work.1);
    w >= i64::from(phys_w.max(0)) && h >= i64::from(phys_h.max(0))
}

/// Validates a persisted window origin `(rx, ry)` against all currently online monitor work areas.
///
/// - When the remembered panel rectangle still visibly intersects an online monitor (`>= 48px`
///   inside that monitor's bounds), clamps `(rx, ry)` cleanly within that monitor's work area.
/// - When the remembered monitor was unplugged or the origin lies out of bounds, recenters inside
///   an online monitor work area (`active_work_area` when online and capable of fitting the panel)
///   so the window never opens off-screen.
pub fn clamp_remembered_origin_to_online_monitors(
    remembered: (i32, i32),
    phys_w: i32,
    phys_h: i32,
    margin: i32,
    all_work_areas: &[(i32, i32, i32, i32)],
    active_work_area: (i32, i32, i32, i32),
) -> (i32, i32) {
    let (rx, ry) = remembered;
    let pad = 48_i64;
    let rx64 = i64::from(rx);
    let ry64 = i64::from(ry);
    let pw64 = i64::from(phys_w.max(0));
    let ph64 = i64::from(phys_h.max(0));
    let visible_on = |&(ml, mt, mr, mb): &(i32, i32, i32, i32)| {
        let (ml, mt, mr, mb) = (i64::from(ml), i64::from(mt), i64::from(mr), i64::from(mb));
        mr - ml > pad * 2
            && mb - mt > pad * 2
            && rx64 + pw64 > ml + pad
            && rx64 < mr - pad
            && ry64 + ph64 > mt + pad
            && ry64 < mb - pad
    };

    let any_online_fits = all_work_areas
        .iter()
        .any(|&m| monitor_fits_panel(m, phys_w, phys_h));

    let matched_online = if any_online_fits {
        all_work_areas
            .iter()
            .copied()
            .find(|m| visible_on(m) && monitor_fits_panel(*m, phys_w, phys_h))
    } else {
        all_work_areas.iter().copied().find(visible_on)
    };

    if let Some((ml, mt, mr, mb)) = matched_online {
        let (min_x, max_x) = work_span_bounds(ml, mr, phys_w, margin);
        let (min_y, max_y) = work_span_bounds(mt, mb, phys_h, margin);
        return (rx.clamp(min_x, max_x), ry.clamp(min_y, max_y));
    }

    if all_work_areas.is_empty() && visible_on(&active_work_area) {
        let (wl, wt, wr, wb) = active_work_area;
        let (min_x, max_x) = work_span_bounds(wl, wr, phys_w, margin);
        let (min_y, max_y) = work_span_bounds(wt, wb, phys_h, margin);
        return (rx.clamp(min_x, max_x), ry.clamp(min_y, max_y));
    }

    let target_work = if all_work_areas.is_empty()
        || (all_work_areas.contains(&active_work_area)
            && (!any_online_fits || monitor_fits_panel(active_work_area, phys_w, phys_h)))
    {
        active_work_area
    } else if any_online_fits {
        all_work_areas
            .iter()
            .copied()
            .find(|&m| monitor_fits_panel(m, phys_w, phys_h))
            .unwrap_or(active_work_area)
    } else {
        all_work_areas.first().copied().unwrap_or(active_work_area)
    };

    centered_origin_in_work_area(target_work, phys_w, phys_h, margin)
}

/// Input parameters for determining which monitor will host the invoked main panel BEFORE
/// converting logical panel dimensions into physical pixels.
#[derive(Debug, Clone, Copy)]
pub struct TargetMonitorInput<'a> {
    pub mode: WindowPopupPosition,
    pub follow_cursor_monitor: bool,
    pub cursor_pos: Option<(i32, i32)>,
    pub cursor_work_area: Option<(i32, i32, i32, i32)>,
    pub caret_rect: Option<(i32, i32, i32, i32)>,
    pub caret_work_area: Option<(i32, i32, i32, i32)>,
    pub remembered_origin: Option<(i32, i32)>,
    pub fallback_work_area: Option<(i32, i32, i32, i32)>,
    pub all_work_areas: &'a [(i32, i32, i32, i32)],
}

fn sanitize_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale >= 0.5 {
        scale.clamp(0.5, 8.0)
    } else {
        1.0
    }
}

fn find_monitor_for_remembered_origin(
    remembered: (i32, i32),
    all_work_areas: &[(i32, i32, i32, i32)],
) -> Option<(i32, i32, i32, i32)> {
    let (rx, ry) = remembered;
    // Direct containment of the remembered top-left visual origin.
    if let Some(exact) = all_work_areas
        .iter()
        .copied()
        .find(|&(ml, mt, mr, mb)| rx >= ml && rx < mr && ry >= mt && ry < mb)
    {
        return Some(exact);
    }
    // Check whether a minimum 280x320 visual footprint anchored at `(rx, ry)` visibly intersects
    // an online monitor (`>= 48px` inside bounds, matching `clamp_remembered_origin_to_online_monitors`).
    let pad = 48_i64;
    let probe_w = 280_i64;
    let probe_h = 320_i64;
    let rx64 = i64::from(rx);
    let ry64 = i64::from(ry);
    all_work_areas.iter().copied().find(|&(ml, mt, mr, mb)| {
        let (ml, mt, mr, mb) = (i64::from(ml), i64::from(mt), i64::from(mr), i64::from(mb));
        mr - ml > pad * 2
            && mb - mt > pad * 2
            && rx64 + probe_w > ml + pad
            && rx64 < mr - pad
            && ry64 + probe_h > mt + pad
            && ry64 < mb - pad
    })
}

/// Resolves the destination monitor work area that will host the summoned panel BEFORE computing
/// DPI-scaled physical pixel dimensions.
pub fn resolve_popup_target_work_area(
    input: TargetMonitorInput<'_>,
) -> Option<(i32, i32, i32, i32)> {
    let TargetMonitorInput {
        mode,
        follow_cursor_monitor,
        cursor_pos,
        cursor_work_area,
        caret_rect,
        caret_work_area,
        remembered_origin,
        fallback_work_area,
        all_work_areas,
    } = input;

    let is_online =
        |cand: &(i32, i32, i32, i32)| all_work_areas.is_empty() || all_work_areas.contains(cand);
    let cursor_monitor = cursor_work_area
        .filter(is_online)
        .or_else(|| {
            cursor_pos.and_then(|(cx, cy)| select_work_area_for_point(all_work_areas, cx, cy))
        })
        .or_else(|| cursor_work_area.filter(|_| all_work_areas.is_empty()));
    let stationary_monitor = fallback_work_area
        .filter(is_online)
        .or_else(|| all_work_areas.first().copied())
        .or(fallback_work_area)
        .or(cursor_monitor);
    let active_cursor_work = cursor_monitor
        .or_else(|| fallback_work_area.filter(is_online))
        .or_else(|| all_work_areas.first().copied())
        .or(fallback_work_area);
    let preferred_work = if follow_cursor_monitor {
        active_cursor_work
    } else {
        stationary_monitor
    };

    match mode {
        WindowPopupPosition::RememberLast => {
            if follow_cursor_monitor && cursor_monitor.is_some() {
                return cursor_monitor;
            }
            if let Some(rem) = remembered_origin {
                if let Some(matched) = find_monitor_for_remembered_origin(rem, all_work_areas) {
                    return Some(matched);
                }
                if all_work_areas.is_empty()
                    && let Some(active) = preferred_work
                    && find_monitor_for_remembered_origin(rem, &[active]).is_some()
                {
                    return Some(active);
                }
            }
            preferred_work
        }
        WindowPopupPosition::FollowCaret => {
            if let Some((cl, ct, cr, cb)) = caret_rect {
                let caret_match = caret_work_area.filter(is_online).or_else(|| {
                    select_work_area_for_point(
                        all_work_areas,
                        cl.saturating_add(cr.saturating_sub(cl) / 2),
                        ct.saturating_add(cb.saturating_sub(ct) / 2),
                    )
                });
                if caret_match.is_some() {
                    return caret_match;
                }
            }
            preferred_work
        }
        WindowPopupPosition::FollowCursor => active_cursor_work,
        WindowPopupPosition::AutoEdge | WindowPopupPosition::ScreenCenter => preferred_work,
    }
}

/// Fully converged target-monitor physical placement for summoning or expanding the main panel
/// across heterogeneous mixed-DPI monitor setups.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedPopupPlacement {
    pub target_work_area: Option<(i32, i32, i32, i32)>,
    pub scale: f32,
    pub logical_w: f32,
    pub logical_h: f32,
    pub phys_w: i32,
    pub phys_h: i32,
    pub phys_margin: i32,
    pub visual_origin: Option<(i32, i32)>,
}

/// Two-pass target-monitor-first physical popup placement solver.
///
/// 1. Resolves the destination monitor FIRST (for example Monitor A at 200% DPI under
///    `RememberLast`, even when the mouse cursor is currently on Monitor B at 100% DPI).
/// 2. Queries `scale_for_work_area` on that destination monitor to compute `logical_h`,
///    `phys_w`, `phys_h`, and `phys_margin` in the destination monitor's true physical space.
/// 3. Verifies the landed panel center against `all_work_areas` and re-converges once if monitor
///    fit/clamping shifted the window onto a neighbor display with a different DPI scale factor.
pub fn resolve_popup_physical_placement<F>(
    target_input: TargetMonitorInput<'_>,
    desired_logical_w: f32,
    desired_logical_h: f32,
    mut scale_for_work_area: F,
) -> ResolvedPopupPlacement
where
    F: FnMut(Option<(i32, i32, i32, i32)>) -> f32,
{
    let logical_w = desired_logical_w.max(24.0);
    let initial_work = resolve_popup_target_work_area(target_input);
    let mut scale = sanitize_scale(scale_for_work_area(initial_work));
    let mut target_work = initial_work;
    let mut logical_h = clamp_height_to_work_area(desired_logical_h, target_work, scale);
    let mut phys_w = (logical_w * scale).round() as i32;
    let mut phys_h = (logical_h * scale).round() as i32;
    let mut phys_margin = (DOCK_MARGIN_LOGICAL * scale).round() as i32;

    let remembered_source_metrics = if target_input.mode == WindowPopupPosition::RememberLast
        && target_input.follow_cursor_monitor
        && let Some(rem) = target_input.remembered_origin
        && let Some(src_work) = find_monitor_for_remembered_origin(rem, target_input.all_work_areas)
        && Some(src_work) != target_work
    {
        let src_scale = sanitize_scale(scale_for_work_area(Some(src_work)));
        let src_log_h = clamp_height_to_work_area(desired_logical_h, Some(src_work), src_scale);
        Some((
            (logical_w * src_scale).round() as i32,
            (src_log_h * src_scale).round() as i32,
            (DOCK_MARGIN_LOGICAL * src_scale).round() as i32,
        ))
    } else {
        None
    };

    let mut visual_origin = compute_popup_visual_origin(PopupPositionInput {
        mode: target_input.mode,
        follow_cursor_monitor: target_input.follow_cursor_monitor,
        phys_w,
        phys_h,
        margin: phys_margin,
        cursor_pos: target_input.cursor_pos,
        cursor_work_area: target_input.cursor_work_area,
        caret_rect: target_input.caret_rect,
        caret_work_area: initial_work,
        remembered_origin: target_input.remembered_origin,
        remembered_source_metrics,
        fallback_work_area: target_work.or(target_input.fallback_work_area),
        all_work_areas: target_input.all_work_areas,
    });

    if let Some((ox, oy)) = visual_origin
        && !target_input.all_work_areas.is_empty()
    {
        let center_x = ox.saturating_add(phys_w / 2);
        let center_y = oy.saturating_add(phys_h / 2);
        if let Some(landed_work) =
            select_work_area_for_point(target_input.all_work_areas, center_x, center_y)
            && Some(landed_work) != target_work
        {
            let landed_scale = sanitize_scale(scale_for_work_area(Some(landed_work)));
            target_work = Some(landed_work);
            if (landed_scale - scale).abs() > 0.005 {
                scale = landed_scale;
                logical_h = clamp_height_to_work_area(desired_logical_h, target_work, scale);
                phys_w = (logical_w * scale).round() as i32;
                phys_h = (logical_h * scale).round() as i32;
                phys_margin = (DOCK_MARGIN_LOGICAL * scale).round() as i32;
                let (min_x, max_x) =
                    work_span_bounds(landed_work.0, landed_work.2, phys_w, phys_margin);
                let (min_y, max_y) =
                    work_span_bounds(landed_work.1, landed_work.3, phys_h, phys_margin);
                visual_origin = Some((ox.clamp(min_x, max_x), oy.clamp(min_y, max_y)));
            }
        }
    }

    ResolvedPopupPlacement {
        target_work_area: target_work,
        scale,
        logical_w,
        logical_h,
        phys_w,
        phys_h,
        phys_margin,
        visual_origin,
    }
}

/// Input parameters for resolving main panel invocation coordinates across monitor layouts.
#[derive(Debug, Clone, Copy)]
pub struct PopupPositionInput<'a> {
    pub mode: WindowPopupPosition,
    pub follow_cursor_monitor: bool,
    pub phys_w: i32,
    pub phys_h: i32,
    pub margin: i32,
    pub cursor_pos: Option<(i32, i32)>,
    pub cursor_work_area: Option<(i32, i32, i32, i32)>,
    pub caret_rect: Option<(i32, i32, i32, i32)>,
    pub caret_work_area: Option<(i32, i32, i32, i32)>,
    pub remembered_origin: Option<(i32, i32)>,
    pub remembered_source_metrics: Option<(i32, i32, i32)>,
    pub fallback_work_area: Option<(i32, i32, i32, i32)>,
    pub all_work_areas: &'a [(i32, i32, i32, i32)],
}

fn map_remembered_origin_to_target_work_area(
    remembered: (i32, i32),
    src_work: (i32, i32, i32, i32),
    src_metrics: (i32, i32, i32),
    dst_work: (i32, i32, i32, i32),
    dst_metrics: (i32, i32, i32),
) -> (i32, i32) {
    let (rx, ry) = remembered;
    let (src_w, src_h, src_m) = src_metrics;
    let (dst_w, dst_h, dst_m) = dst_metrics;
    let (smin_x, smax_x) = work_span_bounds(src_work.0, src_work.2, src_w, src_m);
    let (smin_y, smax_y) = work_span_bounds(src_work.1, src_work.3, src_h, src_m);
    let (dmin_x, dmax_x) = work_span_bounds(dst_work.0, dst_work.2, dst_w, dst_m);
    let (dmin_y, dmax_y) = work_span_bounds(dst_work.1, dst_work.3, dst_h, dst_m);

    let project_axis = |val: i32, smin: i32, smax: i32, dmin: i32, dmax: i32| -> i32 {
        let s_span = i64::from(smax) - i64::from(smin);
        let d_span = i64::from(dmax) - i64::from(dmin);
        if d_span <= 0 {
            return dmin;
        }
        if s_span <= 0 {
            return (i64::from(dmin) + d_span / 2) as i32;
        }
        let clamped = i64::from(val).clamp(i64::from(smin), i64::from(smax));
        let ratio = (clamped - i64::from(smin)) as f64 / s_span as f64;
        (i64::from(dmin) + (ratio * d_span as f64).round() as i64)
            .clamp(i64::from(dmin), i64::from(dmax)) as i32
    };

    (
        project_axis(rx, smin_x, smax_x, dmin_x, dmax_x),
        project_axis(ry, smin_y, smax_y, dmin_y, dmax_y),
    )
}

/// Computes target physical visual `(x, y)` origin for invoking the main panel according to
/// `WindowPopupPosition` (`AutoEdge` / `ScreenCenter` / `FollowCursor` / `FollowCaret` /
/// `RememberLast`) and `follow_cursor_monitor`, always clamped strictly inside an active online
/// monitor work area.
pub fn compute_popup_visual_origin(input: PopupPositionInput<'_>) -> Option<(i32, i32)> {
    let PopupPositionInput {
        mode,
        follow_cursor_monitor,
        phys_w,
        phys_h,
        margin,
        cursor_pos,
        cursor_work_area,
        caret_rect,
        caret_work_area,
        remembered_origin,
        remembered_source_metrics,
        fallback_work_area,
        all_work_areas,
    } = input;

    let any_online_fits = all_work_areas
        .iter()
        .any(|&m| monitor_fits_panel(m, phys_w, phys_h));
    let is_valid_candidate = |cand: &(i32, i32, i32, i32)| {
        (all_work_areas.is_empty() || all_work_areas.contains(cand))
            && (!any_online_fits || monitor_fits_panel(*cand, phys_w, phys_h))
    };

    let prefer_cursor_display = mode == WindowPopupPosition::FollowCursor || follow_cursor_monitor;
    let resolved_cursor_work = cursor_work_area.filter(is_valid_candidate).or_else(|| {
        cursor_pos
            .and_then(|(cx, cy)| select_work_area_for_point(all_work_areas, cx, cy))
            .filter(is_valid_candidate)
    });
    let resolved_fallback_work = fallback_work_area.filter(is_valid_candidate);
    let (primary_work, secondary_work) = if prefer_cursor_display {
        (resolved_cursor_work, resolved_fallback_work)
    } else {
        (resolved_fallback_work, resolved_cursor_work)
    };

    let work = primary_work
        .or(secondary_work)
        .or_else(|| {
            if any_online_fits {
                all_work_areas
                    .iter()
                    .copied()
                    .find(|&m| monitor_fits_panel(m, phys_w, phys_h))
            } else {
                all_work_areas.first().copied()
            }
        })
        .or(if prefer_cursor_display {
            cursor_work_area.or(fallback_work_area)
        } else {
            fallback_work_area.or(cursor_work_area)
        })?;

    let (wl, wt, wr, wb) = work;
    let (min_x, max_x) = work_span_bounds(wl, wr, phys_w, margin);
    let (min_y, max_y) = work_span_bounds(wt, wb, phys_h, margin);

    let follow_cursor_or_center = || {
        if let Some((cx, cy)) = cursor_pos {
            let offset = margin.clamp(8, 18) + 6;
            let x = cx.saturating_add(offset).clamp(min_x, max_x);
            let y = cy.saturating_add(offset).clamp(min_y, max_y);
            (x, y)
        } else {
            centered_origin_in_work_area(work, phys_w, phys_h, margin)
        }
    };

    match mode {
        WindowPopupPosition::AutoEdge => {
            let (_, cy) = centered_origin_in_work_area(work, phys_w, phys_h, margin);
            Some((max_x, cy))
        }
        WindowPopupPosition::ScreenCenter => {
            Some(centered_origin_in_work_area(work, phys_w, phys_h, margin))
        }
        WindowPopupPosition::FollowCursor => Some(follow_cursor_or_center()),
        WindowPopupPosition::FollowCaret => {
            if let Some((cl, ct, _cr, cb)) = caret_rect {
                let cwork = caret_work_area.filter(is_valid_candidate).unwrap_or(work);
                let (cwl, cwt, cwr, cwb) = cwork;
                let (cmin_x, cmax_x) = work_span_bounds(cwl, cwr, phys_w, margin);
                let (cmin_y, cmax_y) = work_span_bounds(cwt, cwb, phys_h, margin);
                let gap = (margin.max(0) / 2).clamp(6, 14);
                let x = cl.clamp(cmin_x, cmax_x);
                let below = i64::from(cb) + i64::from(gap);
                let above = i64::from(ct) - i64::from(gap) - i64::from(phys_h.max(0));
                let eff_m = i64::from(margin.max(0));
                let y = if below + i64::from(phys_h.max(0)) <= i64::from(cwb) - eff_m {
                    below.clamp(i64::from(cmin_y), i64::from(cmax_y)) as i32
                } else if above >= i64::from(cwt) + eff_m {
                    above.clamp(i64::from(cmin_y), i64::from(cmax_y)) as i32
                } else {
                    below.clamp(i64::from(cmin_y), i64::from(cmax_y)) as i32
                };
                Some((x, y))
            } else if follow_cursor_monitor {
                Some(follow_cursor_or_center())
            } else {
                Some(centered_origin_in_work_area(work, phys_w, phys_h, margin))
            }
        }
        WindowPopupPosition::RememberLast => {
            if let Some(remembered) = remembered_origin {
                if follow_cursor_monitor {
                    if find_monitor_for_remembered_origin(remembered, &[work]).is_some() {
                        Some((
                            remembered.0.clamp(min_x, max_x),
                            remembered.1.clamp(min_y, max_y),
                        ))
                    } else if let Some(src_work) =
                        find_monitor_for_remembered_origin(remembered, all_work_areas)
                    {
                        let src_metrics =
                            remembered_source_metrics.unwrap_or((phys_w, phys_h, margin));
                        Some(map_remembered_origin_to_target_work_area(
                            remembered,
                            src_work,
                            src_metrics,
                            work,
                            (phys_w, phys_h, margin),
                        ))
                    } else {
                        Some(centered_origin_in_work_area(work, phys_w, phys_h, margin))
                    }
                } else {
                    Some(clamp_remembered_origin_to_online_monitors(
                        remembered,
                        phys_w,
                        phys_h,
                        margin,
                        all_work_areas,
                        work,
                    ))
                }
            } else {
                Some(centered_origin_in_work_area(work, phys_w, phys_h, margin))
            }
        }
    }
}

/// Estimates DPI scale factor by matching physical monitor work-area bounds against logical display size.
pub fn estimate_display_scale_factor(
    work_area_phys: (i32, i32, i32, i32),
    logical_display_size: Option<(f32, f32)>,
) -> f32 {
    let Some((log_w, log_h)) = logical_display_size else {
        return 1.0;
    };
    if !log_w.is_finite() || !log_h.is_finite() || log_w <= 1.0 || log_h <= 1.0 {
        return 1.0;
    }
    let phys_w = (i64::from(work_area_phys.2) - i64::from(work_area_phys.0)).max(1) as f32;
    let phys_h = (i64::from(work_area_phys.3) - i64::from(work_area_phys.1)).max(1) as f32;
    let raw = (phys_w / log_w).max(phys_h / log_h);
    if raw.is_finite() {
        raw.clamp(1.0, 4.0)
    } else {
        1.0
    }
}

/// Gently clamps a desired logical panel height inside the active monitor's physical work area
/// so a tall remembered height never overflows when moving to a smaller secondary screen.
pub fn clamp_height_to_work_area(
    desired_logical_h: f32,
    work_area_phys: Option<(i32, i32, i32, i32)>,
    scale: f32,
) -> f32 {
    let clamped = AppConfig::clamp_window_height(desired_logical_h);
    let Some((_, wt, _, wb)) = work_area_phys else {
        return clamped;
    };
    let s = if scale.is_finite() {
        scale.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let work_h = (i64::from(wb) - i64::from(wt)).max(0) as f32;
    let max_logical_h = (work_h / s - DOCK_MARGIN_LOGICAL * 2.0).max(AppConfig::WINDOW_HEIGHT_MIN);
    clamped.min(max_logical_h).round()
}

/// Computes the target physical visual `(x, y)` origin when expanding a slim panel (`cur_w`)
/// into a wider dual-pane or settings panel (`target_w`) inside `work_area`.
pub fn compute_drawer_expand_origin(
    pre_origin: (i32, i32),
    cur_w: i32,
    target_w: i32,
    cur_h: i32,
    work_area: Option<(i32, i32, i32, i32)>,
    dock_margin: i32,
) -> (i32, i32) {
    let (pre_x, pre_y) = pre_origin;
    let Some((wl, wt, wr, wb)) = work_area else {
        return (pre_x, pre_y);
    };
    let margin = dock_margin.max(0);
    let eff_left_margin = pre_x.saturating_sub(wl).clamp(0, margin);
    let eff_right_margin = wr
        .saturating_sub(pre_x.saturating_add(cur_w))
        .clamp(0, margin);
    let max_x = wr
        .saturating_sub(eff_right_margin)
        .saturating_sub(target_w)
        .max(wl);
    let min_x = wl.saturating_add(eff_left_margin).min(max_x);
    let target_x = pre_x.clamp(min_x, max_x);

    let target_y =
        if pre_y.saturating_add(cur_h) <= wt.saturating_add(24) || pre_y >= wb.saturating_sub(24) {
            let max_y = wb.saturating_sub(margin).saturating_sub(cur_h).max(wt);
            let min_y = wt.saturating_add(margin).min(max_y);
            pre_y.clamp(min_y, max_y)
        } else {
            pre_y
        };

    (target_x, target_y)
}

/// Computes the exact target origin `(target_x, target_y)` and local morph offset `(to_x, to_y)`
/// when collapsing a wider panel (`phys_dual_w`) down to a narrower panel (`phys_slim_w`).
pub fn compute_slim_collapse_target(
    cur_origin: (i32, i32),
    settled_expand_origin: Option<(i32, i32)>,
    pre_expand_origin: Option<(i32, i32)>,
    work_area: Option<(i32, i32, i32, i32)>,
    panel_metrics: (i32, i32, i32, i32),
    scale: f32,
) -> (i32, i32, f32, f32) {
    let (phys_dual_w, phys_slim_w, _phys_h, phys_margin) = panel_metrics;
    let (cur_x, cur_y) = cur_origin;
    let unmoved = settled_expand_origin.is_some_and(|(sx, sy)| {
        cur_x.saturating_sub(sx).saturating_abs() <= 4
            && cur_y.saturating_sub(sy).saturating_abs() <= 4
    });
    let mut tx = match pre_expand_origin {
        Some((px_x, _)) if unmoved => px_x,
        _ => {
            let near_right = work_area.is_some_and(|(_, _, wr, _)| {
                wr.saturating_sub(cur_x.saturating_add(phys_dual_w))
                    <= phys_margin.saturating_add(8)
            });
            if near_right {
                cur_x.saturating_add(phys_dual_w.saturating_sub(phys_slim_w).max(0))
            } else {
                cur_x
            }
        }
    };

    if let Some((wl, _, wr, _)) = work_area {
        let margin = phys_margin.max(0);
        let eff_left_margin = cur_x.saturating_sub(wl).clamp(0, margin);
        let eff_right_margin = wr
            .saturating_sub(cur_x.saturating_add(phys_dual_w))
            .clamp(0, margin);
        let max_x = wr
            .saturating_sub(eff_right_margin)
            .saturating_sub(phys_slim_w)
            .max(wl);
        let min_x = wl.saturating_add(eff_left_margin).min(max_x);
        tx = tx.clamp(min_x, max_x);
    }

    let max_span_x = phys_dual_w.saturating_sub(phys_slim_w).max(0);
    tx = tx.clamp(cur_x, cur_x.saturating_add(max_span_x));
    let ty = cur_y;

    let safe_scale = if scale.is_finite() {
        scale.max(0.5)
    } else {
        1.0
    };
    let inv_scale = 1.0 / safe_scale;
    let to_local_x = (i64::from(tx) - i64::from(cur_x)) as f32 * inv_scale;
    let to_local_y = 0.0;
    (tx, ty, to_local_x, to_local_y)
}

/// Pre-computes toolkit-agnostic logical outer window bounds for opening the main floating panel
/// directly at its target popup origin without first-frame centered flashing.
pub fn compute_initial_popup_logical_rect(
    visual_size: (f32, f32),
    scale: f32,
    shadow_margin: f32,
    input: PopupPositionInput<'_>,
) -> Option<LogicalRect> {
    let (visual_w, visual_h) = visual_size;
    let scale = if scale.is_finite() {
        scale.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let shadow = if shadow_margin.is_finite() {
        shadow_margin.max(0.0)
    } else {
        0.0
    };
    let (px_x, px_y) = compute_popup_visual_origin(input)?;
    let pad = shadow * 2.0;
    Some(LogicalRect {
        x: px_x as f32 / scale - shadow,
        y: px_y as f32 / scale - shadow,
        width: visual_w + pad,
        height: visual_h + pad,
    })
}

/// Resolves the logical `(width, height)` of the custom tray context menu scaled by `ui_scale`.
pub fn tray_menu_scaled_size(ui_scale: f32) -> (f32, f32) {
    let factor = if ui_scale.is_finite() {
        ui_scale.clamp(
            f32::from(AppConfig::UI_SCALE_MIN) / 100.0,
            f32::from(AppConfig::UI_SCALE_MAX) / 100.0,
        )
    } else {
        1.0
    };
    (
        (TRAY_MENU_WIDTH * factor).round(),
        (TRAY_MENU_HEIGHT * factor).round(),
    )
}

/// Pre-computes toolkit-agnostic logical outer window bounds for opening the custom tray context
/// menu directly beside the tray anchor `(anchor_x, anchor_y)` at `100%` UI scale.
pub fn compute_initial_tray_menu_logical_rect(
    anchor_x: i32,
    anchor_y: i32,
    work_area: Option<(i32, i32, i32, i32)>,
    scale: f32,
    shadow_margin: f32,
) -> Option<LogicalRect> {
    compute_initial_tray_menu_logical_rect_scaled(
        anchor_x,
        anchor_y,
        work_area,
        scale,
        shadow_margin,
        1.0,
    )
}

/// Pre-computes toolkit-agnostic logical outer window bounds for opening the custom tray context
/// menu directly beside `(anchor_x, anchor_y)`, scaling visual dimensions by `ui_scale`.
pub fn compute_initial_tray_menu_logical_rect_scaled(
    anchor_x: i32,
    anchor_y: i32,
    work_area: Option<(i32, i32, i32, i32)>,
    scale: f32,
    shadow_margin: f32,
    ui_scale: f32,
) -> Option<LogicalRect> {
    let work = work_area?;
    let scale = if scale.is_finite() {
        scale.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let shadow = if shadow_margin.is_finite() {
        shadow_margin.max(0.0)
    } else {
        0.0
    };
    let (menu_w, menu_h) = tray_menu_scaled_size(ui_scale);
    let phys_w = (menu_w * scale).round() as i32;
    let phys_h = (menu_h * scale).round() as i32;
    let margin = (8.0 * scale).round() as i32;
    let (vis_x, vis_y) =
        compute_transient_popup_origin(anchor_x, anchor_y, phys_w, phys_h, work, margin);
    let pad = shadow * 2.0;
    Some(LogicalRect {
        x: vis_x as f32 / scale - shadow,
        y: vis_y as f32 / scale - shadow,
        width: menu_w + pad,
        height: menu_h + pad,
    })
}

/// Computes logical hover-preview popup outer bounds and `on_left` orientation beside the main
/// panel on sessions without physical screen rect introspection.
pub fn compute_logical_hover_popup_rect(
    main_bounds: LogicalRect,
    row_visual_center_y: f32,
    card_w: f32,
    total_w: f32,
    total_h: f32,
    shadow_margin: f32,
) -> (LogicalRect, bool) {
    let margin = if shadow_margin.is_finite() {
        shadow_margin.max(0.0)
    } else {
        0.0
    };
    let canvas_w = (total_w - margin * 2.0).max(card_w);
    let canvas_h = (total_h - margin * 2.0).max(24.0);
    let main_vis_x = main_bounds.x + margin;
    let main_vis_y = main_bounds.y + margin;
    let main_vis_r = main_bounds.x + main_bounds.width - margin;
    let fits_left = main_vis_x - HOVER_CARD_GAP - card_w >= 4.0;
    let (vis_x, on_left) = if fits_left {
        (main_vis_x - HOVER_CARD_GAP - canvas_w, true)
    } else {
        (main_vis_r + HOVER_CARD_GAP, false)
    };
    let anchor_y = main_vis_y + row_visual_center_y;
    let vis_y = (anchor_y - canvas_h * 0.5).max(4.0);
    (
        LogicalRect {
            x: vis_x - margin,
            y: vis_y - margin,
            width: total_w,
            height: total_h,
        },
        on_left,
    )
}

#[cfg(test)]
#[path = "popup_geometry_tests.rs"]
mod tests;
