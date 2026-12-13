//! Multi-monitor work-area clamping, popup invocation positioning, DPI scale estimation,
//! drawer expand/collapse origin planning, and toolkit-agnostic logical popup bounds.

use cbx_model::{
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
        cursor_pos,
        cursor_work_area,
        caret_rect,
        caret_work_area,
        remembered_origin,
        fallback_work_area,
        all_work_areas,
    } = input;

    let active_cursor_work = cursor_work_area
        .or_else(|| {
            cursor_pos.and_then(|(cx, cy)| select_work_area_for_point(all_work_areas, cx, cy))
        })
        .or(fallback_work_area)
        .or_else(|| all_work_areas.first().copied());

    match mode {
        WindowPopupPosition::RememberLast => {
            if let Some(rem) = remembered_origin {
                if let Some(matched) = find_monitor_for_remembered_origin(rem, all_work_areas) {
                    return Some(matched);
                }
                if all_work_areas.is_empty()
                    && let Some(active) = active_cursor_work
                    && find_monitor_for_remembered_origin(rem, &[active]).is_some()
                {
                    return Some(active);
                }
            }
            active_cursor_work
        }
        WindowPopupPosition::FollowCaret => {
            if let Some((cl, ct, cr, cb)) = caret_rect {
                let caret_match = caret_work_area
                    .filter(|area| all_work_areas.is_empty() || all_work_areas.contains(area))
                    .or_else(|| {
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
            active_cursor_work
        }
        WindowPopupPosition::AutoEdge | WindowPopupPosition::FollowCursor => active_cursor_work,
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

    let mut visual_origin = compute_popup_visual_origin(PopupPositionInput {
        mode: target_input.mode,
        phys_w,
        phys_h,
        margin: phys_margin,
        cursor_pos: target_input.cursor_pos,
        cursor_work_area: target_input.cursor_work_area,
        caret_rect: target_input.caret_rect,
        caret_work_area: initial_work,
        remembered_origin: target_input.remembered_origin,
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
    pub phys_w: i32,
    pub phys_h: i32,
    pub margin: i32,
    pub cursor_pos: Option<(i32, i32)>,
    pub cursor_work_area: Option<(i32, i32, i32, i32)>,
    pub caret_rect: Option<(i32, i32, i32, i32)>,
    pub caret_work_area: Option<(i32, i32, i32, i32)>,
    pub remembered_origin: Option<(i32, i32)>,
    pub fallback_work_area: Option<(i32, i32, i32, i32)>,
    pub all_work_areas: &'a [(i32, i32, i32, i32)],
}

/// Computes target physical visual `(x, y)` origin for invoking the main panel according to
/// `WindowPopupPosition` (`AutoEdge` / `FollowCursor` / `FollowCaret` / `RememberLast`), always
/// clamped strictly inside an active online monitor work area.
pub fn compute_popup_visual_origin(input: PopupPositionInput<'_>) -> Option<(i32, i32)> {
    let PopupPositionInput {
        mode,
        phys_w,
        phys_h,
        margin,
        cursor_pos,
        cursor_work_area,
        caret_rect,
        caret_work_area,
        remembered_origin,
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

    let work = cursor_work_area
        .filter(&is_valid_candidate)
        .or_else(|| fallback_work_area.filter(&is_valid_candidate))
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
        .or(cursor_work_area)
        .or(fallback_work_area)?;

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
        WindowPopupPosition::FollowCursor => Some(follow_cursor_or_center()),
        WindowPopupPosition::FollowCaret => {
            if let Some((cl, ct, _cr, cb)) = caret_rect {
                let cwork = caret_work_area.filter(&is_valid_candidate).unwrap_or(work);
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
            } else {
                Some(follow_cursor_or_center())
            }
        }
        WindowPopupPosition::RememberLast => {
            if let Some(remembered) = remembered_origin {
                Some(clamp_remembered_origin_to_online_monitors(
                    remembered,
                    phys_w,
                    phys_h,
                    margin,
                    all_work_areas,
                    work,
                ))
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

/// Pre-computes toolkit-agnostic logical outer window bounds for opening the custom tray context
/// menu directly beside the tray anchor `(anchor_x, anchor_y)`.
pub fn compute_initial_tray_menu_logical_rect(
    anchor_x: i32,
    anchor_y: i32,
    work_area: Option<(i32, i32, i32, i32)>,
    scale: f32,
    shadow_margin: f32,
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
    let phys_w = (TRAY_MENU_WIDTH * scale).round() as i32;
    let phys_h = (TRAY_MENU_HEIGHT * scale).round() as i32;
    let margin = (8.0 * scale).round() as i32;
    let (vis_x, vis_y) =
        compute_transient_popup_origin(anchor_x, anchor_y, phys_w, phys_h, work, margin);
    let pad = shadow * 2.0;
    Some(LogicalRect {
        x: vis_x as f32 / scale - shadow,
        y: vis_y as f32 / scale - shadow,
        width: TRAY_MENU_WIDTH + pad,
        height: TRAY_MENU_HEIGHT + pad,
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
mod tests {
    use super::*;

    #[test]
    fn tray_menu_initial_visual_bounds_stay_above_taskbar_at_all_scales() {
        for work in [(0, 0, 1920, 1040), (-1920, -1080, 0, -40)] {
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 3.0, 4.0] {
                for y in work.3..=work.3 + 40 {
                    let rect = compute_initial_tray_menu_logical_rect(
                        work.2 - 16,
                        y,
                        Some(work),
                        scale,
                        52.0,
                    );
                    assert!(
                        rect.is_some_and(|r| ((r.y + 52.0) * scale).round()
                            + (TRAY_MENU_HEIGHT * scale).round()
                            <= work.3 as f32),
                        "anchor={y}, scale={scale}, rect={rect:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn follow_caret_uses_online_monitor_when_hint_is_missing_or_stale() {
        let screens = [(-2560, 0, 0, 1440), (0, 0, 1920, 1040)];
        for caret_area in screens {
            let cursor = screens[usize::from(caret_area == screens[0])];
            for caret_work_area in [None, Some((3000, 0, 4000, 800)), Some(caret_area)] {
                let x = caret_area.0 + 110;
                let placement = resolve_popup_physical_placement(
                    TargetMonitorInput {
                        mode: WindowPopupPosition::FollowCaret,
                        cursor_pos: Some((cursor.0 + 100, 500)),
                        cursor_work_area: Some(cursor),
                        caret_rect: Some((x, 400, x + 1, 422)),
                        caret_work_area,
                        remembered_origin: None,
                        fallback_work_area: Some(cursor),
                        all_work_areas: &screens,
                    },
                    336.0,
                    440.0,
                    |work| if work == Some(screens[0]) { 2.0 } else { 1.0 },
                );
                assert_eq!(placement.target_work_area, Some(caret_area));
                assert_eq!(placement.visual_origin.map(|p| p.0), Some(x));
            }
        }
    }

    #[test]
    fn external_monitor_unplug_reclamps_remembered_origin_onto_active_work_area() {
        let primary = (0, 0, 1920, 1040);
        let online_only_primary = [primary];

        assert_eq!(
            clamp_remembered_origin_to_online_monitors(
                (2600, 300),
                680,
                420,
                12,
                &online_only_primary,
                primary,
            ),
            ((1920 - 680) / 2, (1040 - 420) / 2)
        );
        assert_eq!(
            clamp_remembered_origin_to_online_monitors(
                (-1600, 220),
                680,
                420,
                12,
                &online_only_primary,
                primary,
            ),
            ((1920 - 680) / 2, (1040 - 420) / 2)
        );
        assert_eq!(
            clamp_remembered_origin_to_online_monitors((3840, -900), 680, 420, 12, &[], primary),
            ((1920 - 680) / 2, (1040 - 420) / 2)
        );

        let dual = [primary, (1920, 0, 3840, 1040)];
        assert_eq!(
            clamp_remembered_origin_to_online_monitors((2100, 200), 680, 420, 12, &dual, primary),
            (2100, 200)
        );
        assert_eq!(
            clamp_remembered_origin_to_online_monitors((3400, 200), 680, 420, 12, &dual, primary),
            (3840 - 680 - 12, 200)
        );
    }

    #[test]
    fn popup_position_and_logical_rect_helpers_cover_all_placement_modes() {
        let work = Some((0, 0, 1920, 1040));
        let monitors = [(0, 0, 1920, 1040)];
        let edge = compute_popup_visual_origin(PopupPositionInput {
            mode: WindowPopupPosition::AutoEdge,
            phys_w: 680,
            phys_h: 420,
            margin: 12,
            cursor_pos: Some((400, 300)),
            cursor_work_area: work,
            caret_rect: None,
            caret_work_area: None,
            remembered_origin: None,
            fallback_work_area: work,
            all_work_areas: &monitors,
        });
        assert_eq!(edge, Some((1920 - 680 - 12, (1040 - 420) / 2)));

        let caret_above = compute_popup_visual_origin(PopupPositionInput {
            mode: WindowPopupPosition::FollowCaret,
            phys_w: 680,
            phys_h: 420,
            margin: 12,
            cursor_pos: Some((100, 100)),
            cursor_work_area: work,
            caret_rect: Some((420, 820, 422, 840)),
            caret_work_area: work,
            remembered_origin: None,
            fallback_work_area: work,
            all_work_areas: &monitors,
        });
        assert_eq!(caret_above, Some((420, 820 - 6 - 420)));

        let scale = estimate_display_scale_factor((0, 0, 2880, 1728), Some((1920.0, 1200.0)));
        assert!((scale - 1.5).abs() < 0.01);

        let popup_rect = compute_initial_popup_logical_rect(
            (680.0, 420.0),
            1.5,
            52.0,
            PopupPositionInput {
                mode: WindowPopupPosition::AutoEdge,
                phys_w: 1020,
                phys_h: 630,
                margin: 18,
                cursor_pos: None,
                cursor_work_area: Some((0, 0, 2880, 1728)),
                caret_rect: None,
                caret_work_area: None,
                remembered_origin: None,
                fallback_work_area: None,
                all_work_areas: &[(0, 0, 2880, 1728)],
            },
        );
        assert!(popup_rect.is_some());
        if let Some(r) = popup_rect {
            assert_eq!(r.width, 680.0 + 104.0);
            assert_eq!(r.height, 420.0 + 104.0);
        }

        let tray_rect =
            compute_initial_tray_menu_logical_rect(2600, 1700, Some((0, 0, 2880, 1728)), 1.5, 52.0);
        assert!(tray_rect.is_some());
        if let Some(tr) = tray_rect {
            assert_eq!(tr.width, TRAY_MENU_WIDTH + 104.0);
            assert_eq!(tr.height, TRAY_MENU_HEIGHT + 104.0);
        }

        let (hover_left, on_left) = compute_logical_hover_popup_rect(
            LogicalRect::new(600.0, 100.0, 432.0, 524.0),
            120.0,
            260.0,
            444.0,
            664.0,
            52.0,
        );
        assert!(on_left);
        assert_eq!(hover_left.width, 444.0);

        let (_, on_left_near_edge) = compute_logical_hover_popup_rect(
            LogicalRect::new(-40.0, 100.0, 432.0, 524.0),
            120.0,
            260.0,
            444.0,
            664.0,
            52.0,
        );
        assert!(!on_left_near_edge);
    }

    #[test]
    fn drawer_expand_collapse_and_height_clamping_preserve_edges() {
        assert_eq!(
            clamp_height_to_work_area(900.0, Some((0, 0, 1366, 720)), 1.0),
            720.0 - DOCK_MARGIN_LOGICAL * 2.0
        );

        let work = Some((0, 0, 1920, 1040));
        let flush_right_pre = (1592, 200);
        let flush_right_exp =
            compute_drawer_expand_origin(flush_right_pre, 328, 680, 420, work, 12);
        assert_eq!(flush_right_exp, (1240, 200));

        let (rx, ry, rlx, rly) = compute_slim_collapse_target(
            flush_right_exp,
            Some(flush_right_exp),
            Some(flush_right_pre),
            work,
            (680, 328, 420, 12),
            1.0,
        );
        assert_eq!((rx, ry), flush_right_pre);
        assert_eq!((rlx, rly), (352.0, 0.0));
    }

    #[test]
    fn counterexample_remember_last_on_200_dpi_screen_a_summoned_from_100_dpi_screen_b_never_squashes()
     {
        // Monitor A (primary, 200% DPI): 3840x2080 physical pixels -> logical 1920x1040.
        let screen_a = (0, 0, 3840, 2080);
        // Monitor B (secondary right, 100% DPI): 1920x1040 physical pixels.
        let screen_b = (3840, 0, 5760, 1040);
        let all = [screen_a, screen_b];

        // Remembered position sits on Monitor A (`(400, 300)`), while the user presses `Win+V`
        // with the mouse cursor resting on Monitor B (`(4500, 500)`).
        let resolved = resolve_popup_physical_placement(
            TargetMonitorInput {
                mode: WindowPopupPosition::RememberLast,
                cursor_pos: Some((4500, 500)),
                cursor_work_area: Some(screen_b),
                caret_rect: None,
                caret_work_area: None,
                remembered_origin: Some((400, 300)),
                fallback_work_area: Some(screen_b),
                all_work_areas: &all,
            },
            336.0,
            440.0,
            |work| match work {
                Some(w) if w == screen_a => 2.0,
                Some(w) if w == screen_b => 1.0,
                _ => 1.0,
            },
        );

        assert_eq!(resolved.target_work_area, Some(screen_a));
        assert!((resolved.scale - 2.0).abs() < f32::EPSILON);
        assert_eq!(resolved.phys_w, 672);
        assert_eq!(resolved.phys_h, 880);
        assert_eq!(resolved.visual_origin, Some((400, 300)));
    }

    #[test]
    fn property_heterogeneous_multi_monitor_placement_always_matches_landed_monitor_dpi() {
        let screen_left_150 = (-2880, 0, 0, 1560); // 150% DPI
        let screen_mid_200 = (0, 0, 3840, 2080); // 200% DPI
        let screen_right_100 = (3840, 0, 5760, 1040); // 100% DPI
        let monitors = [screen_left_150, screen_mid_200, screen_right_100];

        let scale_lookup = |work: Option<(i32, i32, i32, i32)>| -> f32 {
            match work {
                Some(w) if w == screen_left_150 => 1.5,
                Some(w) if w == screen_mid_200 => 2.0,
                Some(w) if w == screen_right_100 => 1.0,
                _ => 1.0,
            }
        };

        let modes = [
            WindowPopupPosition::AutoEdge,
            WindowPopupPosition::FollowCursor,
            WindowPopupPosition::FollowCaret,
            WindowPopupPosition::RememberLast,
        ];
        let cursors = [(-1400, 600), (1200, 800), (4600, 500)];
        let remembered_pts = [
            None,
            Some((-2200, 200)),
            Some((600, 400)),
            Some((4200, 180)),
            Some((99999, 99999)), // Unplugged third display -> must re-converge cleanly!
        ];
        let carets = [
            None,
            Some((-1800, 300, -1798, 324)),
            Some((900, 500, 902, 532)),
            Some((4100, 260, 4102, 280)),
        ];

        for mode in modes {
            for &(cx, cy) in &cursors {
                let c_work = select_work_area_for_point(&monitors, cx, cy);
                for &rem in &remembered_pts {
                    for &caret in &carets {
                        let caret_work = caret
                            .and_then(|(l, t, _, _)| select_work_area_for_point(&monitors, l, t));
                        for &(want_w, want_h) in &[(336.0_f32, 440.0_f32), (700.0, 520.0)] {
                            let res = resolve_popup_physical_placement(
                                TargetMonitorInput {
                                    mode,
                                    cursor_pos: Some((cx, cy)),
                                    cursor_work_area: c_work,
                                    caret_rect: caret,
                                    caret_work_area: caret_work,
                                    remembered_origin: rem,
                                    fallback_work_area: Some(screen_right_100),
                                    all_work_areas: &monitors,
                                },
                                want_w,
                                want_h,
                                scale_lookup,
                            );

                            let (ox, oy) = res.visual_origin.unwrap_or((0, 0));
                            let landed = select_work_area_for_point(
                                &monitors,
                                ox + res.phys_w / 2,
                                oy + res.phys_h / 2,
                            );
                            let expected_scale = scale_lookup(landed);
                            assert!(
                                (res.scale - expected_scale).abs() < 0.001,
                                "mode={mode:?} cursor=({cx},{cy}) rem={rem:?} caret={caret:?}: scale {} != landed monitor scale {}",
                                res.scale,
                                expected_scale
                            );
                            assert_eq!(res.phys_w, (res.logical_w * expected_scale).round() as i32);
                            assert_eq!(res.phys_h, (res.logical_h * expected_scale).round() as i32);
                            if let Some((ml, mt, mr, mb)) = landed {
                                assert!(ox >= ml && ox + res.phys_w <= mr);
                                assert!(oy >= mt && oy + res.phys_h <= mb);
                            }
                        }
                    }
                }
            }
        }
    }
}
