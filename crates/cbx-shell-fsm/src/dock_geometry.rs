//! Pure 3-edge magnetic capsule docking, flick-velocity projection, and multi-monitor
//! shell geometry planning.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub use crate::popup_geometry::{
    PopupPositionInput, ResolvedPopupPlacement, TargetMonitorInput, clamp_height_to_work_area,
    clamp_remembered_origin_to_online_monitors, compute_drawer_expand_origin,
    compute_initial_popup_logical_rect, compute_initial_tray_menu_logical_rect,
    compute_initial_tray_menu_logical_rect_scaled, compute_logical_hover_popup_rect,
    compute_popup_visual_origin, compute_slim_collapse_target, estimate_display_scale_factor,
    resolve_popup_physical_placement, resolve_popup_target_work_area, tray_menu_scaled_size,
};
use cbx_domain::work_span_bounds;

/// Logical width of the vertical idle mini-capsule docked along left or right screen edges.
pub const CAPSULE_IDLE_WIDTH: f32 = 38.0;

/// Logical height of the vertical idle mini-capsule docked along left or right screen edges.
pub const CAPSULE_IDLE_HEIGHT: f32 = 58.0;

/// Logical width of the horizontal idle mini-capsule docked along the top screen edge.
pub const CAPSULE_TOP_WIDTH: f32 = 58.0;

/// Logical height of the horizontal idle mini-capsule docked along the top screen edge.
pub const CAPSULE_TOP_HEIGHT: f32 = 38.0;

/// Logical outer margin kept between the floating panel and monitor work-area edges.
pub const DOCK_MARGIN_LOGICAL: f32 = 12.0;

/// Logical gap separating the main slim panel from the external hover preview card.
pub const HOVER_CARD_GAP: f32 = 8.0;

/// Logical baseline width of the borderless tray context menu at `100%` UI scale.
pub const TRAY_MENU_WIDTH: f32 = 252.0;

/// Logical baseline height of the borderless tray context menu at `100%` UI scale.
pub const TRAY_MENU_HEIGHT: f32 = 214.0;

/// Minimum release speed (logical px/s) required before flick velocity projection activates.
const VELOCITY_FLICK_MIN_LOGICAL_PX_PER_SEC: f32 = 340.0;

/// Effective deceleration horizon (seconds) for flick-to-edge projection.
const VELOCITY_PROJECTION_HORIZON_SECS: f32 = 0.16;

/// Maximum single-axis projection travel (logical pixels) to keep flick gestures predictable.
const VELOCITY_PROJECTION_MAX_LOGICAL_PX: f32 = 360.0;

/// Toolkit-independent logical rectangle `(x, y, width, height)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogicalRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl LogicalRect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(self) -> f32 {
        self.y + self.height
    }
}

/// Axis-aligned physical screen rectangle (`left`, `top`, `right`, `bottom`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn from_tuple(r: (i32, i32, i32, i32)) -> Self {
        Self {
            left: r.0,
            top: r.1,
            right: r.2,
            bottom: r.3,
        }
    }

    pub const fn to_tuple(self) -> (i32, i32, i32, i32) {
        (self.left, self.top, self.right, self.bottom)
    }

    pub const fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    pub const fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    pub const fn center_x(self) -> i32 {
        self.left.saturating_add(self.width() / 2)
    }

    pub const fn center_y(self) -> i32 {
        self.top.saturating_add(self.height() / 2)
    }
}

/// Snaps a logical coordinate or dimension onto the exact physical display pixel grid for `scale`
/// (`round(logical * scale) / scale`), eliminating sub-pixel edge blur on fractional HiDPI screens.
#[inline]
pub fn snap_to_physical_px(logical: f32, scale: f32) -> f32 {
    if !logical.is_finite() {
        return 0.0;
    }
    let s = if scale.is_finite() {
        scale.max(0.5)
    } else {
        1.0
    };
    (logical * s).round() / s
}

/// Sliding-window pointer velocity estimator for magnetic flick-to-dock gestures.
#[derive(Debug, Clone, Default)]
pub struct DragVelocityTracker {
    samples: VecDeque<((i32, i32), Instant)>,
}

impl DragVelocityTracker {
    const WINDOW_MS: u64 = 90;
    const STALE_MS: u64 = 110;
    const MAX_SAMPLES: usize = 12;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.samples.clear();
    }

    /// Records a physical screen cursor sample at `now`.
    pub fn record(&mut self, pos: (i32, i32), now: Instant) {
        let cutoff = Duration::from_millis(Self::WINDOW_MS);
        while let Some(&(_, ts)) = self.samples.front() {
            if now.saturating_duration_since(ts) > cutoff {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        if self.samples.len() >= Self::MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((pos, now));
    }

    /// Computes release velocity `(vx, vy)` in physical pixels per second, returning `(0.0, 0.0)`
    /// if the pointer paused before release or lacked sufficient motion history.
    pub fn velocity_px_per_sec(&self, now: Instant) -> (f32, f32) {
        let (Some(&((x0, y0), t0)), Some(&((x1, y1), t1))) =
            (self.samples.front(), self.samples.back())
        else {
            return (0.0, 0.0);
        };
        if now.saturating_duration_since(t1) > Duration::from_millis(Self::STALE_MS) {
            return (0.0, 0.0);
        }
        let dt = t1.saturating_duration_since(t0).as_secs_f32();
        if dt < 0.004 {
            return (0.0, 0.0);
        }
        (
            (i64::from(x1) - i64::from(x0)) as f32 / dt,
            (i64::from(y1) - i64::from(y0)) as f32 / dt,
        )
    }
}

/// Projects `cur_rect` forward along `velocity_px_per_sec` to determine the resting drop zone of
/// a flick gesture. Returns `cur_rect` unchanged when release speed is below the flick threshold.
pub fn project_drag_rect(
    cur_rect: ScreenRect,
    velocity_px_per_sec: (f32, f32),
    scale: f32,
) -> ScreenRect {
    let (vx, vy) = velocity_px_per_sec;
    if !vx.is_finite() || !vy.is_finite() {
        return cur_rect;
    }
    let s = if scale.is_finite() {
        scale.max(0.5)
    } else {
        1.0
    };
    let speed = vx.hypot(vy);
    if speed < VELOCITY_FLICK_MIN_LOGICAL_PX_PER_SEC * s {
        return cur_rect;
    }
    let max_shift = VELOCITY_PROJECTION_MAX_LOGICAL_PX * s;
    let dx = (vx * VELOCITY_PROJECTION_HORIZON_SECS)
        .clamp(-max_shift, max_shift)
        .round() as i32;
    let dy = (vy * VELOCITY_PROJECTION_HORIZON_SECS)
        .clamp(-max_shift, max_shift)
        .round() as i32;
    ScreenRect {
        left: cur_rect.left.saturating_add(dx),
        top: cur_rect.top.saturating_add(dy),
        right: cur_rect.right.saturating_add(dx),
        bottom: cur_rect.bottom.saturating_add(dy),
    }
}

/// Screen edge to which the mini-capsule can magnetically dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DockEdge {
    Left,
    Right,
    Top,
}

impl DockEdge {
    /// Returns the logical `(width, height)` of the capsule for this edge:
    /// vertical pill (`38x58`) along left/right edges, horizontal pill (`58x38`) along the top edge.
    pub const fn capsule_logical_size(self) -> (f32, f32) {
        match self {
            Self::Left | Self::Right => (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_HEIGHT),
            Self::Top => (CAPSULE_TOP_WIDTH, CAPSULE_TOP_HEIGHT),
        }
    }

    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::Top)
    }
}

/// Placement state of the mini-capsule across dock, expand, and drag cycles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CapsulePlacement {
    /// Magnetically docked to `edge`, remembering its center along the edge axis
    /// (`center_y` for `Left`/`Right`; `center_x` for `Top`).
    Docked {
        edge: DockEdge,
        anchor_center: Option<i32>,
    },
    /// Freely positioned anywhere inside the monitor work area.
    Free { vis_x: i32, vis_y: i32 },
}

impl Default for CapsulePlacement {
    fn default() -> Self {
        Self::Docked {
            edge: DockEdge::Right,
            anchor_center: None,
        }
    }
}

impl CapsulePlacement {
    /// Logical `(width, height)` of the idle mini-capsule for this placement.
    pub const fn capsule_logical_size(self) -> (f32, f32) {
        match self {
            Self::Docked { edge, .. } => edge.capsule_logical_size(),
            Self::Free { .. } => (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_HEIGHT),
        }
    }

    /// Physical `(width, height)` rounded cleanly for the active display scale factor.
    pub fn capsule_physical_size(self, scale: f32) -> (i32, i32) {
        let (lw, lh) = self.capsule_logical_size();
        let s = if scale.is_finite() {
            scale.max(0.5)
        } else {
            1.0
        };
        ((lw * s).round() as i32, (lh * s).round() as i32)
    }

    pub const fn is_horizontal(self) -> bool {
        match self {
            Self::Docked { edge, .. } => edge.is_horizontal(),
            Self::Free { .. } => false,
        }
    }
}

/// Settled physical target after releasing a mini-capsule drag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapsuleSnapOutcome {
    pub vis_x: i32,
    pub vis_y: i32,
    pub phys_w: i32,
    pub phys_h: i32,
    pub placement: CapsulePlacement,
}

/// Computes the settled capsule placement and physical bounds after dragging the mini-capsule,
/// applying flick velocity projection (`velocity_px_per_sec`) when `snap_threshold > 0` so a
/// quick toss toward `Left`, `Right`, or `Top` docks magnetically even when released mid-flight.
pub fn compute_capsule_snap_after_drag_with_velocity(
    cur_rect: ScreenRect,
    work: ScreenRect,
    edge_margin: i32,
    snap_threshold: i32,
    scale: f32,
    velocity_px_per_sec: (f32, f32),
) -> CapsuleSnapOutcome {
    let margin = edge_margin.max(0);
    let threshold = snap_threshold.max(0);
    let projected = if threshold > 0 {
        project_drag_rect(cur_rect, velocity_px_per_sec, scale)
    } else {
        cur_rect
    };

    let (vert_w, vert_h) = CapsulePlacement::Docked {
        edge: DockEdge::Right,
        anchor_center: None,
    }
    .capsule_physical_size(scale);
    let (horiz_w, horiz_h) = CapsulePlacement::Docked {
        edge: DockEdge::Top,
        anchor_center: None,
    }
    .capsule_physical_size(scale);

    let dist_left = projected
        .left
        .saturating_sub(work.left.saturating_add(margin))
        .max(0);
    let dist_right = work
        .right
        .saturating_sub(margin)
        .saturating_sub(projected.right)
        .max(0);
    let dist_top = projected
        .top
        .saturating_sub(work.top.saturating_add(margin))
        .max(0);

    let detected_edge = if threshold > 0 {
        let mut best: Option<(DockEdge, i32)> = None;
        for (edge, dist) in [
            (DockEdge::Top, dist_top),
            (DockEdge::Right, dist_right),
            (DockEdge::Left, dist_left),
        ] {
            if dist <= threshold && best.is_none_or(|(_, best_d)| dist < best_d) {
                best = Some((edge, dist));
            }
        }
        best.map(|(edge, _)| edge)
    } else {
        const FLUSH_TOLERANCE: i32 = 3;
        if dist_top <= FLUSH_TOLERANCE && dist_top <= dist_left && dist_top <= dist_right {
            Some(DockEdge::Top)
        } else if dist_right <= FLUSH_TOLERANCE && dist_right <= dist_left {
            Some(DockEdge::Right)
        } else if dist_left <= FLUSH_TOLERANCE {
            Some(DockEdge::Left)
        } else {
            None
        }
    };

    match detected_edge {
        Some(DockEdge::Top) => {
            let cx = projected.center_x();
            let (min_x, max_x) = work_span_bounds(work.left, work.right, horiz_w, margin);
            let vis_x = cx.saturating_sub(horiz_w / 2).clamp(min_x, max_x);
            let (min_y, _) = work_span_bounds(work.top, work.bottom, horiz_h, margin);
            let vis_y = min_y;
            CapsuleSnapOutcome {
                vis_x,
                vis_y,
                phys_w: horiz_w,
                phys_h: horiz_h,
                placement: CapsulePlacement::Docked {
                    edge: DockEdge::Top,
                    anchor_center: Some(vis_x.saturating_add(horiz_w / 2)),
                },
            }
        }
        Some(edge @ (DockEdge::Left | DockEdge::Right)) => {
            let cy = projected.center_y();
            let (min_x, max_x) = work_span_bounds(work.left, work.right, vert_w, margin);
            let (min_y, max_y) = work_span_bounds(work.top, work.bottom, vert_h, margin);
            let vis_x = if edge == DockEdge::Right {
                max_x
            } else {
                min_x
            };
            let clamped_y = cy.saturating_sub(vert_h / 2).clamp(min_y, max_y);
            let vis_y =
                if threshold > 0 && max_y.saturating_sub(clamped_y).saturating_abs() <= threshold {
                    max_y
                } else {
                    clamped_y
                };
            CapsuleSnapOutcome {
                vis_x,
                vis_y,
                phys_w: vert_w,
                phys_h: vert_h,
                placement: CapsulePlacement::Docked {
                    edge,
                    anchor_center: Some(vis_y.saturating_add(vert_h / 2)),
                },
            }
        }
        None => {
            let cx = cur_rect.center_x();
            let cy = cur_rect.center_y();
            let (min_x, max_x) = work_span_bounds(work.left, work.right, vert_w, 0);
            let (min_y, max_y) = work_span_bounds(work.top, work.bottom, vert_h, 0);
            let safe_x = cx.saturating_sub(vert_w / 2).clamp(min_x, max_x);
            let safe_y = cy.saturating_sub(vert_h / 2).clamp(min_y, max_y);
            CapsuleSnapOutcome {
                vis_x: safe_x,
                vis_y: safe_y,
                phys_w: vert_w,
                phys_h: vert_h,
                placement: CapsulePlacement::Free {
                    vis_x: safe_x,
                    vis_y: safe_y,
                },
            }
        }
    }
}

/// Updates capsule docking preference after the user finishes dragging the full floating panel.
pub fn update_placement_after_panel_drag(
    panel_rect: ScreenRect,
    work: Option<ScreenRect>,
    prev_placement: CapsulePlacement,
    prev_free_offset: Option<(i32, i32)>,
    scale: f32,
    snap_threshold: i32,
) -> (CapsulePlacement, Option<(i32, i32)>) {
    match prev_placement {
        CapsulePlacement::Docked {
            edge: prev_edge, ..
        } => {
            let next_edge = if let Some(w) = work {
                let dist_left = panel_rect.left.saturating_sub(w.left).max(0);
                let dist_right = w.right.saturating_sub(panel_rect.right).max(0);
                let dist_top = panel_rect.top.saturating_sub(w.top).max(0);
                // Panel intent spans a wider band than the small capsule's magnetic snap.
                let band = (w.height() / 8).min((144.0 * scale) as i32);
                let top_zone = snap_threshold.max((36.0 * scale) as i32).max(band);
                if dist_top <= top_zone && dist_top <= dist_left && dist_top <= dist_right {
                    DockEdge::Top
                } else if panel_rect.center_x() >= w.center_x() {
                    DockEdge::Right
                } else {
                    DockEdge::Left
                }
            } else {
                prev_edge
            };
            let anchor_center = match next_edge {
                DockEdge::Top => Some(panel_rect.center_x()),
                DockEdge::Left | DockEdge::Right => Some(panel_rect.center_y()),
            };
            (
                CapsulePlacement::Docked {
                    edge: next_edge,
                    anchor_center,
                },
                None,
            )
        }
        CapsulePlacement::Free { .. } => {
            let (cap_w, cap_h) = prev_placement.capsule_physical_size(scale);
            let pw = panel_rect.width().max(1);
            let ph = panel_rect.height().max(1);
            let (ox, oy) = prev_free_offset
                .unwrap_or((pw.saturating_sub(cap_w) / 2, ph.saturating_sub(cap_h) / 2));
            let clamped_ox = ox.clamp(0, pw.saturating_sub(cap_w).max(0));
            let clamped_oy = oy.clamp(0, ph.saturating_sub(cap_h).max(0));
            (
                CapsulePlacement::Free {
                    vis_x: panel_rect.left.saturating_add(clamped_ox),
                    vis_y: panel_rect.top.saturating_add(clamped_oy),
                },
                Some((clamped_ox, clamped_oy)),
            )
        }
    }
}

/// Computes target physical panel origin `(px_x, px_y)` and updated free offset when expanding
/// from the mini-capsule (`cap_rect`) so the initial morph frame matches exact physical capsule
/// coordinates across `Left`, `Right`, `Top`, and `Free` placements.
pub fn compute_panel_bounds_from_capsule(
    cap_rect: ScreenRect,
    work: ScreenRect,
    placement: CapsulePlacement,
    saved_free_offset: Option<(i32, i32)>,
    phys_panel_w: i32,
    phys_panel_h: i32,
    phys_panel_margin: i32,
) -> (i32, i32, Option<(i32, i32)>) {
    let margin = phys_panel_margin.max(0);
    let (min_x, max_x) = work_span_bounds(work.left, work.right, phys_panel_w, margin);
    let (min_y, max_y) = work_span_bounds(work.top, work.bottom, phys_panel_h, margin);

    match placement {
        CapsulePlacement::Docked {
            edge: DockEdge::Right,
            anchor_center,
        } => {
            let cy = anchor_center.unwrap_or(cap_rect.center_y());
            let px_y = cy.saturating_sub(phys_panel_h / 2).clamp(min_y, max_y);
            (max_x, px_y, None)
        }
        CapsulePlacement::Docked {
            edge: DockEdge::Left,
            anchor_center,
        } => {
            let cy = anchor_center.unwrap_or(cap_rect.center_y());
            let px_y = cy.saturating_sub(phys_panel_h / 2).clamp(min_y, max_y);
            (min_x, px_y, None)
        }
        CapsulePlacement::Docked {
            edge: DockEdge::Top,
            anchor_center,
        } => {
            let cx = anchor_center.unwrap_or(cap_rect.center_x());
            let px_x = cx.saturating_sub(phys_panel_w / 2).clamp(min_x, max_x);
            (px_x, min_y, None)
        }
        CapsulePlacement::Free { .. } => {
            let (raw_x, raw_y) = if let Some((ox, oy)) = saved_free_offset {
                (
                    cap_rect.left.saturating_sub(ox),
                    cap_rect.top.saturating_sub(oy),
                )
            } else {
                (
                    cap_rect.center_x().saturating_sub(phys_panel_w / 2),
                    cap_rect.center_y().saturating_sub(phys_panel_h / 2),
                )
            };
            let mut px_x = raw_x.clamp(min_x, max_x);
            let mut px_y = raw_y.clamp(min_y, max_y);

            let contain_min_x = cap_rect.right.saturating_sub(phys_panel_w);
            let contain_max_x = cap_rect.left;
            if contain_min_x <= contain_max_x {
                px_x = px_x.clamp(contain_min_x, contain_max_x);
            }
            let contain_min_y = cap_rect.bottom.saturating_sub(phys_panel_h);
            let contain_max_y = cap_rect.top;
            if contain_min_y <= contain_max_y {
                px_y = px_y.clamp(contain_min_y, contain_max_y);
            }

            let (wmin_x, wmax_x) = work_span_bounds(work.left, work.right, phys_panel_w, 0);
            let (wmin_y, wmax_y) = work_span_bounds(work.top, work.bottom, phys_panel_h, 0);
            px_x = px_x.clamp(wmin_x, wmax_x);
            px_y = px_y.clamp(wmin_y, wmax_y);
            (
                px_x,
                px_y,
                Some((
                    cap_rect.left.saturating_sub(px_x),
                    cap_rect.top.saturating_sub(px_y),
                )),
            )
        }
    }
}

/// Complete collapse trajectory from a full floating panel into the mini-capsule.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CapsuleCollapsePlan {
    pub cap_x: i32,
    pub cap_y: i32,
    pub cap_logical_w: f32,
    pub cap_logical_h: f32,
    pub to_local_x: f32,
    pub to_local_y: f32,
    pub glide_window: Option<((i32, i32), (i32, i32))>,
    pub updated_placement: CapsulePlacement,
}

/// Resolves the resting physical capsule origin, dimensions, and normalized placement
/// `(cap_x, cap_y, phys_cap_w, phys_cap_h, updated_placement)` inside `work` without requiring
/// an expanded panel rectangle (used both during panel collapse planning and when silently
/// restoring a docked mini-capsule after a fullscreen or screen-capture overlay exits).
pub fn compute_resting_capsule_bounds(
    work: ScreenRect,
    placement: CapsulePlacement,
    phys_cap_margin: i32,
    scale: f32,
) -> (i32, i32, i32, i32, CapsulePlacement) {
    let (phys_cap_w, phys_cap_h) = placement.capsule_physical_size(scale);
    let margin = phys_cap_margin.max(0);

    let (cap_x, cap_y, updated_placement) = match placement {
        CapsulePlacement::Docked {
            edge: edge @ (DockEdge::Left | DockEdge::Right),
            anchor_center,
        } => {
            let (min_x, max_x) = work_span_bounds(work.left, work.right, phys_cap_w, margin);
            let (min_y, max_y) = work_span_bounds(work.top, work.bottom, phys_cap_h, margin);
            let cx = if edge == DockEdge::Right {
                max_x
            } else {
                min_x
            };
            let cy_mid = anchor_center.unwrap_or(work.center_y());
            let cy = cy_mid.saturating_sub(phys_cap_h / 2).clamp(min_y, max_y);
            (
                cx,
                cy,
                CapsulePlacement::Docked {
                    edge,
                    anchor_center: Some(cy.saturating_add(phys_cap_h / 2)),
                },
            )
        }
        CapsulePlacement::Docked {
            edge: DockEdge::Top,
            anchor_center,
        } => {
            let (min_x, max_x) = work_span_bounds(work.left, work.right, phys_cap_w, margin);
            let (min_y, _) = work_span_bounds(work.top, work.bottom, phys_cap_h, margin);
            let cx_mid = anchor_center.unwrap_or(work.center_x());
            let cx = cx_mid.saturating_sub(phys_cap_w / 2).clamp(min_x, max_x);
            let cy = min_y;
            (
                cx,
                cy,
                CapsulePlacement::Docked {
                    edge: DockEdge::Top,
                    anchor_center: Some(cx.saturating_add(phys_cap_w / 2)),
                },
            )
        }
        CapsulePlacement::Free { vis_x, vis_y } => {
            let (min_x, max_x) = work_span_bounds(work.left, work.right, phys_cap_w, 0);
            let (min_y, max_y) = work_span_bounds(work.top, work.bottom, phys_cap_h, 0);
            let cx = vis_x.clamp(min_x, max_x);
            let cy = vis_y.clamp(min_y, max_y);
            (
                cx,
                cy,
                CapsulePlacement::Free {
                    vis_x: cx,
                    vis_y: cy,
                },
            )
        }
    };

    (cap_x, cap_y, phys_cap_w, phys_cap_h, updated_placement)
}

fn map_coord_across_spans(
    val: i32,
    src_start: i32,
    src_end: i32,
    dst_start: i32,
    dst_end: i32,
) -> i32 {
    let src_span = i64::from(src_end) - i64::from(src_start);
    let dst_span = i64::from(dst_end) - i64::from(dst_start);
    if src_span <= 0 || dst_span <= 0 {
        return dst_start.saturating_add((dst_span.max(0) / 2) as i32);
    }
    let clamped = i64::from(val).clamp(i64::from(src_start), i64::from(src_end));
    let ratio = (clamped - i64::from(src_start)) as f64 / src_span as f64;
    (i64::from(dst_start) + (ratio * dst_span as f64).round() as i64)
        .clamp(i64::from(dst_start), i64::from(dst_end)) as i32
}

/// Migrates `placement` from `prev_work` onto `next_work` at `scale`, returning the resting
/// physical capsule rectangle on `next_work` alongside the updated [`CapsulePlacement`] so
/// cross-monitor hotkey summons preserve the user's docked edge or relative free position without
/// snapping to corners or bouncing back to the previous display on collapse.
pub fn migrate_capsule_placement_to_monitor(
    placement: CapsulePlacement,
    prev_work: Option<ScreenRect>,
    next_work: ScreenRect,
    phys_cap_margin: i32,
    scale: f32,
) -> (ScreenRect, CapsulePlacement) {
    let translated = match placement {
        CapsulePlacement::Docked {
            edge: edge @ (DockEdge::Left | DockEdge::Right),
            anchor_center,
        } => {
            let next_anchor = match (anchor_center, prev_work) {
                (Some(ac), Some(pw)) => Some(map_coord_across_spans(
                    ac,
                    pw.top,
                    pw.bottom,
                    next_work.top,
                    next_work.bottom,
                )),
                _ => None,
            };
            CapsulePlacement::Docked {
                edge,
                anchor_center: next_anchor,
            }
        }
        CapsulePlacement::Docked {
            edge: DockEdge::Top,
            anchor_center,
        } => {
            let next_anchor = match (anchor_center, prev_work) {
                (Some(ac), Some(pw)) => Some(map_coord_across_spans(
                    ac,
                    pw.left,
                    pw.right,
                    next_work.left,
                    next_work.right,
                )),
                _ => None,
            };
            CapsulePlacement::Docked {
                edge: DockEdge::Top,
                anchor_center: next_anchor,
            }
        }
        CapsulePlacement::Free { vis_x, vis_y } => {
            let (phys_cap_w, phys_cap_h) = placement.capsule_physical_size(scale);
            let (nx, ny) = if let Some(pw) = prev_work {
                (
                    map_coord_across_spans(
                        vis_x,
                        pw.left,
                        pw.right.saturating_sub(phys_cap_w).max(pw.left),
                        next_work.left,
                        next_work
                            .right
                            .saturating_sub(phys_cap_w)
                            .max(next_work.left),
                    ),
                    map_coord_across_spans(
                        vis_y,
                        pw.top,
                        pw.bottom.saturating_sub(phys_cap_h).max(pw.top),
                        next_work.top,
                        next_work
                            .bottom
                            .saturating_sub(phys_cap_h)
                            .max(next_work.top),
                    ),
                )
            } else {
                (
                    next_work.center_x().saturating_sub(phys_cap_w / 2),
                    next_work.center_y().saturating_sub(phys_cap_h / 2),
                )
            };
            CapsulePlacement::Free {
                vis_x: nx,
                vis_y: ny,
            }
        }
    };
    let (cap_x, cap_y, phys_w, phys_h, updated) =
        compute_resting_capsule_bounds(next_work, translated, phys_cap_margin, scale);
    (
        ScreenRect::new(
            cap_x,
            cap_y,
            cap_x.saturating_add(phys_w),
            cap_y.saturating_add(phys_h),
        ),
        updated,
    )
}

/// Computes the exact collapse trajectory from `panel_rect` into the mini-capsule across
/// `Left`, `Right`, `Top`, and `Free` placements: collapses in-place whenever the target capsule
/// lies inside the panel bounds, or glides the OS window smoothly when folding a distant panel.
pub fn compute_capsule_collapse_plan(
    panel_rect: ScreenRect,
    work: ScreenRect,
    placement: CapsulePlacement,
    phys_cap_margin: i32,
    phys_overhang_allowance: i32,
    scale: f32,
) -> CapsuleCollapsePlan {
    let (cap_logical_w, cap_logical_h) = placement.capsule_logical_size();
    let (cap_x, cap_y, phys_cap_w, phys_cap_h, updated_placement) =
        compute_resting_capsule_bounds(work, placement, phys_cap_margin, scale);
    let pw = panel_rect.width().max(phys_cap_w);
    let ph = panel_rect.height().max(phys_cap_h);

    let allow = phys_overhang_allowance.max(0);
    let inside_x = i64::from(cap_x) >= i64::from(panel_rect.left) - i64::from(allow)
        && i64::from(cap_x) + i64::from(phys_cap_w)
            <= i64::from(panel_rect.right) + i64::from(allow);
    let inside_y = i64::from(cap_y) >= i64::from(panel_rect.top) - i64::from(allow)
        && i64::from(cap_y) + i64::from(phys_cap_h)
            <= i64::from(panel_rect.bottom) + i64::from(allow);
    let safe_scale = if scale.is_finite() {
        scale.max(0.5)
    } else {
        1.0
    };
    let inv_scale = 1.0 / safe_scale;

    if inside_x && inside_y {
        CapsuleCollapsePlan {
            cap_x,
            cap_y,
            cap_logical_w,
            cap_logical_h,
            to_local_x: (i64::from(cap_x) - i64::from(panel_rect.left)) as f32 * inv_scale,
            to_local_y: (i64::from(cap_y) - i64::from(panel_rect.top)) as f32 * inv_scale,
            glide_window: None,
            updated_placement,
        }
    } else {
        let local_px_x = cap_x
            .saturating_sub(panel_rect.left)
            .clamp(0, pw.saturating_sub(phys_cap_w).max(0));
        let local_px_y = cap_y
            .saturating_sub(panel_rect.top)
            .clamp(0, ph.saturating_sub(phys_cap_h).max(0));
        let end_win_x = cap_x.saturating_sub(local_px_x);
        let end_win_y = cap_y.saturating_sub(local_px_y);
        CapsuleCollapsePlan {
            cap_x,
            cap_y,
            cap_logical_w,
            cap_logical_h,
            to_local_x: local_px_x as f32 * inv_scale,
            to_local_y: local_px_y as f32 * inv_scale,
            glide_window: Some(((panel_rect.left, panel_rect.top), (end_win_x, end_win_y))),
            updated_placement,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK_1080P: ScreenRect = ScreenRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };

    #[test]
    fn capsule_snap_supports_top_left_right_and_free_orientation_switching() {
        let near_top = ScreenRect::new(920, 22, 958, 80);
        let top_res = compute_capsule_snap_after_drag_with_velocity(
            near_top,
            WORK_1080P,
            10,
            42,
            1.0,
            (0.0, 0.0),
        );
        assert_eq!((top_res.phys_w, top_res.phys_h), (58, 38));
        assert_eq!(top_res.vis_y, 10);
        assert!(matches!(
            top_res.placement,
            CapsulePlacement::Docked {
                edge: DockEdge::Top,
                ..
            }
        ));

        let middle = ScreenRect::new(880, 400, 938, 438);
        let free_res = compute_capsule_snap_after_drag_with_velocity(
            middle,
            WORK_1080P,
            10,
            42,
            1.0,
            (0.0, 0.0),
        );
        assert_eq!((free_res.phys_w, free_res.phys_h), (38, 58));
        assert!(matches!(free_res.placement, CapsulePlacement::Free { .. }));

        let near_left = ScreenRect::new(24, 300, 62, 358);
        let left_res = compute_capsule_snap_after_drag_with_velocity(
            near_left,
            WORK_1080P,
            10,
            42,
            1.0,
            (0.0, 0.0),
        );
        assert_eq!((left_res.phys_w, left_res.phys_h), (38, 58));
        assert_eq!(left_res.vis_x, 10);
        assert!(matches!(
            left_res.placement,
            CapsulePlacement::Docked {
                edge: DockEdge::Left,
                ..
            }
        ));

        let near_right = ScreenRect::new(1860, 300, 1898, 358);
        let right_res = compute_capsule_snap_after_drag_with_velocity(
            near_right,
            WORK_1080P,
            10,
            42,
            1.0,
            (0.0, 0.0),
        );
        assert_eq!((right_res.phys_w, right_res.phys_h), (38, 58));
        assert_eq!(right_res.vis_x, 1920 - 38 - 10);
        assert!(matches!(
            right_res.placement,
            CapsulePlacement::Docked {
                edge: DockEdge::Right,
                ..
            }
        ));
    }

    #[test]
    fn top_docked_capsule_expands_downward_and_collapses_back_in_place() {
        let cap_rect = ScreenRect::new(931, 10, 989, 48);
        let placement = CapsulePlacement::Docked {
            edge: DockEdge::Top,
            anchor_center: Some(960),
        };
        let (px_x, px_y, offset) =
            compute_panel_bounds_from_capsule(cap_rect, WORK_1080P, placement, None, 680, 420, 12);
        assert_eq!((px_x, px_y), (620, 12));
        assert!(offset.is_none());

        let panel_rect = ScreenRect::new(px_x, px_y, px_x + 680, px_y + 420);
        let plan = compute_capsule_collapse_plan(panel_rect, WORK_1080P, placement, 10, 16, 1.0);
        assert_eq!((plan.cap_x, plan.cap_y), (931, 10));
        assert_eq!((plan.cap_logical_w, plan.cap_logical_h), (58.0, 38.0));
        assert!(plan.glide_window.is_none());
        assert_eq!(plan.to_local_x, (931 - 620) as f32);
        assert_eq!(plan.to_local_y, (10 - 12) as f32);
    }

    #[test]
    fn top_band_tracks_work_area_without_stealing_corner_or_center_drags() {
        for (scale, work, panel, expected) in [
            (
                1.0,
                WORK_1080P,
                ScreenRect::new(600, 88, 1280, 508),
                DockEdge::Top,
            ),
            (
                2.0,
                ScreenRect::new(-3840, 0, 0, 2160),
                ScreenRect::new(-2640, 176, -1280, 1016),
                DockEdge::Top,
            ),
            (
                1.0,
                WORK_1080P,
                ScreenRect::new(12, 88, 692, 508),
                DockEdge::Left,
            ),
            (
                1.0,
                WORK_1080P,
                ScreenRect::new(660, 320, 1340, 740),
                DockEdge::Right,
            ),
        ] {
            let (next, _) = update_placement_after_panel_drag(
                panel,
                Some(work),
                CapsulePlacement::default(),
                None,
                scale,
                (42.0 * scale) as i32,
            );
            assert!(
                matches!(next, CapsulePlacement::Docked { edge, .. } if edge == expected),
                "{next:?}"
            );
        }
    }

    #[test]
    fn panel_drag_near_top_switches_dock_edge_to_top() {
        let near_top_panel = ScreenRect::new(600, 14, 1280, 434);
        let (next, free_off) = update_placement_after_panel_drag(
            near_top_panel,
            Some(WORK_1080P),
            CapsulePlacement::default(),
            None,
            1.0,
            42,
        );
        assert!(free_off.is_none());
        assert_eq!(
            next,
            CapsulePlacement::Docked {
                edge: DockEdge::Top,
                anchor_center: Some(940),
            }
        );
    }

    #[test]
    fn snap_to_physical_px_aligns_fractional_hidpi_coordinates() {
        let s125 = snap_to_physical_px(10.3, 1.25);
        assert!((s125 * 1.25 - 13.0).abs() < 1e-4);

        let s150 = snap_to_physical_px(10.1, 1.5);
        assert!((s150 * 1.5 - 15.0).abs() < 1e-4);

        let s200 = snap_to_physical_px(10.26, 2.0);
        assert!((s200 - 10.5).abs() < 1e-4);

        assert_eq!(snap_to_physical_px(f32::NAN, 1.5), 0.0);
    }

    #[test]
    fn velocity_projection_flicks_capsule_to_left_right_and_top_edges() {
        let left_mid = ScreenRect::new(180, 400, 218, 458);
        let left_snap = compute_capsule_snap_after_drag_with_velocity(
            left_mid,
            WORK_1080P,
            10,
            42,
            1.0,
            (-1200.0, 0.0),
        );
        assert!(matches!(
            left_snap.placement,
            CapsulePlacement::Docked {
                edge: DockEdge::Left,
                ..
            }
        ));
        assert_eq!(left_snap.vis_x, 10);

        let right_mid = ScreenRect::new(1700, 400, 1738, 458);
        let right_snap = compute_capsule_snap_after_drag_with_velocity(
            right_mid,
            WORK_1080P,
            10,
            42,
            1.0,
            (1300.0, 0.0),
        );
        assert!(matches!(
            right_snap.placement,
            CapsulePlacement::Docked {
                edge: DockEdge::Right,
                ..
            }
        ));
        assert_eq!(right_snap.vis_x, 1920 - 38 - 10);

        let top_mid = ScreenRect::new(900, 160, 938, 218);
        let top_snap = compute_capsule_snap_after_drag_with_velocity(
            top_mid,
            WORK_1080P,
            10,
            42,
            1.0,
            (0.0, -1100.0),
        );
        assert!(matches!(
            top_snap.placement,
            CapsulePlacement::Docked {
                edge: DockEdge::Top,
                ..
            }
        ));
        assert_eq!((top_snap.phys_w, top_snap.phys_h), (58, 38));

        let slow_free = compute_capsule_snap_after_drag_with_velocity(
            left_mid,
            WORK_1080P,
            10,
            42,
            1.0,
            (-120.0, 40.0),
        );
        assert_eq!(
            slow_free.placement,
            CapsulePlacement::Free {
                vis_x: 180,
                vis_y: 400
            }
        );
    }

    #[test]
    fn drag_velocity_tracker_computes_recent_speed_and_clears_after_pause() {
        let mut tracker = DragVelocityTracker::new();
        let t0 = Instant::now();
        tracker.record((500, 300), t0);
        tracker.record((460, 300), t0 + Duration::from_millis(20));
        tracker.record((400, 300), t0 + Duration::from_millis(40));

        let (vx, vy) = tracker.velocity_px_per_sec(t0 + Duration::from_millis(45));
        assert!(vx < -2000.0 && vx > -3000.0);
        assert!(vy.abs() < 1.0);

        assert_eq!(
            tracker.velocity_px_per_sec(t0 + Duration::from_millis(200)),
            (0.0, 0.0)
        );
    }

    #[test]
    fn resting_capsule_bounds_clamps_docked_and_free_placements_within_work_area() {
        let (rx, ry, rw, rh, r_place) =
            compute_resting_capsule_bounds(WORK_1080P, CapsulePlacement::default(), 10, 1.0);
        assert_eq!((rx, rw, rh), (1920 - 38 - 10, 38, 58));
        assert!(ry >= 10 && ry + rh <= 1040 - 10);
        assert!(matches!(
            r_place,
            CapsulePlacement::Docked {
                edge: DockEdge::Right,
                anchor_center: Some(_),
            }
        ));

        let (tx, ty, tw, th, _) = compute_resting_capsule_bounds(
            WORK_1080P,
            CapsulePlacement::Docked {
                edge: DockEdge::Top,
                anchor_center: Some(9000),
            },
            10,
            1.0,
        );
        assert_eq!((tx, ty, tw, th), (1920 - 58 - 10, 10, 58, 38));

        let (fx, fy, fw, fh, f_place) = compute_resting_capsule_bounds(
            WORK_1080P,
            CapsulePlacement::Free {
                vis_x: -500,
                vis_y: 5000,
            },
            10,
            1.0,
        );
        assert_eq!((fx, fy, fw, fh), (0, 1040 - 58, 38, 58));
        assert_eq!(
            f_place,
            CapsulePlacement::Free {
                vis_x: 0,
                vis_y: 1040 - 58,
            }
        );
    }

    #[test]
    fn cross_monitor_capsule_migration_preserves_edge_and_proportional_anchor_without_corner_clamping()
     {
        let screen_a = ScreenRect::new(0, 0, 1920, 1080);
        let screen_b_above_right = ScreenRect::new(1920, -1080, 3840, 0);

        let top_on_a = CapsulePlacement::Docked {
            edge: DockEdge::Top,
            anchor_center: Some(960),
        };
        let (top_rect_b, top_place_b) = migrate_capsule_placement_to_monitor(
            top_on_a,
            Some(screen_a),
            screen_b_above_right,
            10,
            1.0,
        );
        assert_eq!(top_rect_b.top, -1070);
        assert_eq!(top_rect_b.center_x(), 1920 + 960);
        assert!(matches!(
            top_place_b,
            CapsulePlacement::Docked {
                edge: DockEdge::Top,
                anchor_center: Some(2880),
            }
        ));

        let right_on_a = CapsulePlacement::Docked {
            edge: DockEdge::Right,
            anchor_center: Some(540),
        };
        let (right_rect_b, right_place_b) = migrate_capsule_placement_to_monitor(
            right_on_a,
            Some(screen_a),
            screen_b_above_right,
            10,
            1.0,
        );
        assert_eq!(right_rect_b.left, 3840 - 38 - 10);
        assert_eq!(right_rect_b.center_y(), -540);
        assert!(matches!(
            right_place_b,
            CapsulePlacement::Docked {
                edge: DockEdge::Right,
                anchor_center: Some(-540),
            }
        ));

        // Free placement preserves relative position across monitors instead of clamping to a corner.
        let free_on_a = CapsulePlacement::Free {
            vis_x: (1920 - 38) / 2,
            vis_y: (1080 - 58) / 2,
        };
        let (free_rect_b, free_place_b) = migrate_capsule_placement_to_monitor(
            free_on_a,
            Some(screen_a),
            screen_b_above_right,
            10,
            1.0,
        );
        assert_eq!(free_rect_b.left, 1920 + (1920 - 38) / 2);
        assert_eq!(free_rect_b.top, -1080 + (1080 - 58) / 2);
        assert_eq!(
            free_place_b,
            CapsulePlacement::Free {
                vis_x: 1920 + (1920 - 38) / 2,
                vis_y: -1080 + (1080 - 58) / 2,
            }
        );
    }
}
