//! Pure-Rust display geometry, rounded-box hit testing, multi-monitor work-area clamping,
//! hover/tray popup placement, DPI conversion, and heterogeneous per-screen Cocoa coordinate math.

use std::collections::VecDeque;

/// Global physical screen point `(x, y)` in top-left origin coordinates.
pub type ScreenPoint = (i32, i32);

/// Global physical screen rectangle `(left, top, right, bottom)` as a half-open box `[l, r) × [t, b)`.
pub type ScreenRect = (i32, i32, i32, i32);

/// Metadata describing the currently focused foreground desktop application.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveWindowInfo {
    pub app_name: Option<String>,
    pub app_id: Option<String>,
    pub window_title: Option<String>,
}

/// Eight-directional resize handle edge for borderless floating windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowResizeEdge {
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
    TopLeft,
}

/// Geometry parameters for positioning and hit-testing the non-activating hover preview popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoverPopupPlacement {
    pub phys_canvas_w: i32,
    pub phys_canvas_h: i32,
    pub phys_card_w: i32,
    pub phys_card_h: i32,
    pub phys_card_radius: i32,
    pub phys_shadow_margin: i32,
    pub phys_row_center_y: i32,
    pub gap_phys: i32,
}

/// Standard 100% reference DPI (96 DPI on Windows/X11).
pub const BASE_DPI: u32 = 96;

/// Converts a physical pixel length at `dpi` into fixed-point logical pixels (`× 100`).
pub const fn phys_to_logical_x100(phys: i32, dpi: u32) -> i32 {
    let safe_dpi = if dpi == 0 {
        BASE_DPI as i64
    } else {
        dpi as i64
    };
    let non_neg = if phys < 0 { 0i64 } else { phys as i64 };
    let numer = non_neg * (BASE_DPI as i64) * 100 + safe_dpi / 2;
    (numer / safe_dpi) as i32
}

/// Converts a fixed-point logical length (`× 100`) back into physical pixels at `dpi`.
pub const fn logical_x100_to_phys(logical_x100: i32, dpi: u32) -> i32 {
    let safe_dpi = if dpi == 0 {
        BASE_DPI as i64
    } else {
        dpi as i64
    };
    let denom = (BASE_DPI as i64) * 100;
    let non_neg = if logical_x100 < 0 {
        0i64
    } else {
        logical_x100 as i64
    };
    let numer = non_neg * safe_dpi + denom / 2;
    (numer / denom) as i32
}

/// Returns `true` when `(px, py)` falls inside the half-open screen rectangle `(l, t, r, b)`.
pub const fn point_in_rect(rect: ScreenRect, px: i32, py: i32) -> bool {
    px >= rect.0 && px < rect.2 && py >= rect.1 && py < rect.3
}

/// Returns `true` when `window` covers the entire `display` bounds within `tolerance` pixels.
pub const fn rect_covers_display(window: ScreenRect, display: ScreenRect, tolerance: i32) -> bool {
    let dw = display.2.saturating_sub(display.0);
    let dh = display.3.saturating_sub(display.1);
    let ww = window.2.saturating_sub(window.0);
    let wh = window.3.saturating_sub(window.1);
    if dw <= 0 || dh <= 0 || ww <= 0 || wh <= 0 {
        return false;
    }
    let tol = if tolerance < 0 { 0 } else { tolerance };
    window.0 <= display.0.saturating_add(tol)
        && window.1 <= display.1.saturating_add(tol)
        && window.2 >= display.2.saturating_sub(tol)
        && window.3 >= display.3.saturating_sub(tol)
}

/// Axis-aligned screen box with uniform corner radius for hit-testing custom transparent windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundedBox {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub radius: i32,
}

impl RoundedBox {
    pub const fn from_rect(rect: ScreenRect, radius: i32) -> Self {
        Self {
            left: rect.0,
            top: rect.1,
            right: rect.2,
            bottom: rect.3,
            radius,
        }
    }

    pub const fn contains_point(
        self,
        screen_x: i32,
        screen_y: i32,
        degenerate_result: bool,
    ) -> bool {
        if self.right <= self.left || self.bottom <= self.top {
            return degenerate_result;
        }
        if screen_x < self.left
            || screen_x >= self.right
            || screen_y < self.top
            || screen_y >= self.bottom
        {
            return false;
        }
        let w = self.right - self.left;
        let h = self.bottom - self.top;
        let max_r = if w / 2 < h / 2 { w / 2 } else { h / 2 };
        let r = if self.radius <= 0 {
            0
        } else if self.radius > max_r {
            max_r
        } else {
            self.radius
        };
        if r <= 0 {
            return true;
        }
        let lx = screen_x - self.left;
        let ly = screen_y - self.top;
        let dx = if lx < r {
            r - lx
        } else if lx >= w - r {
            lx - (w - r) + 1
        } else {
            0
        };
        let dy = if ly < r {
            r - ly
        } else if ly >= h - r {
            ly - (h - r) + 1
        } else {
            0
        };
        if dx == 0 || dy == 0 {
            return true;
        }
        let dx64 = dx as i64;
        let dy64 = dy as i64;
        let r64 = r as i64;
        (dx64 * dx64 + dy64 * dy64) <= (r64 * r64)
    }
}

/// Picks the monitor work area containing `(px, py)`, or the nearest monitor by Manhattan distance.
pub fn select_work_area_for_point(areas: &[ScreenRect], px: i32, py: i32) -> Option<ScreenRect> {
    if let Some(&hit) = areas.iter().find(|&&r| point_in_rect(r, px, py)) {
        return Some(hit);
    }
    areas.iter().copied().min_by_key(|&(l, t, r, b)| {
        let cx = px.clamp(l, r.saturating_sub(1).max(l));
        let cy = py.clamp(t, b.saturating_sub(1).max(t));
        u64::from(px.abs_diff(cx)) + u64::from(py.abs_diff(cy))
    })
}

/// Computes overflow-safe `(min_pos, max_pos)` bounds along a single monitor work-area axis.
///
/// Automatically scales down `margin` when `span_end - span_start` can fit `size` without the full
/// two-sided margin, guaranteeing that `pos >= span_start` and `pos + size <= span_end` whenever
/// the monitor span is at least `size`.
pub fn work_span_bounds(span_start: i32, span_end: i32, size: i32, margin: i32) -> (i32, i32) {
    let start = i64::from(span_start);
    let end = i64::from(span_end);
    let sz = i64::from(size.max(0));
    let m = i64::from(margin.max(0));
    let avail = end - start - sz;
    if avail <= 0 {
        (span_start, span_start)
    } else {
        let eff_m = m.min(avail / 2);
        let min_pos = start + eff_m;
        let max_pos = (end - sz - eff_m).max(min_pos);
        (min_pos as i32, max_pos as i32)
    }
}

/// Clamps a desired `(visual_w, visual_h)` visual origin strictly within `work_area` with `edge_margin`.
pub fn clamp_origin_in_work_area(
    work_area: ScreenRect,
    visual_w: i32,
    visual_h: i32,
    preferred: ScreenPoint,
    edge_margin: i32,
) -> ScreenPoint {
    let (wl, wt, wr, wb) = work_area;
    let (min_x, max_x) = work_span_bounds(wl, wr, visual_w, edge_margin);
    let (min_y, max_y) = work_span_bounds(wt, wb, visual_h, edge_margin);
    (
        preferred.0.clamp(min_x, max_x),
        preferred.1.clamp(min_y, max_y),
    )
}

/// Intersects an individual monitor rectangle with a global work area (e.g. X11 `_NET_WORKAREA`).
pub fn intersect_monitor_with_workarea(monitor: ScreenRect, workarea: ScreenRect) -> ScreenRect {
    let l = monitor.0.max(workarea.0);
    let t = monitor.1.max(workarea.1);
    let r = monitor.2.min(workarea.2);
    let b = monitor.3.min(workarea.3);
    if r > l && b > t {
        (l, t, r, b)
    } else {
        monitor
    }
}

/// Computes hover-preview popup outer visual origin `(x, y)`, `on_left` orientation, and
/// interactive card screen rectangle `(l, t, r, b)` relative to the main panel and monitor bounds.
pub fn compute_hover_popup_layout(
    main_rect: ScreenRect,
    work_area: ScreenRect,
    placement: HoverPopupPlacement,
) -> (ScreenPoint, bool, ScreenRect) {
    let (ml, mt, mr, mb) = main_rect;
    let (wl, wt, wr, wb) = work_area;
    let gap = placement.gap_phys.max(0);
    let card_w = placement
        .phys_card_w
        .clamp(24, placement.phys_canvas_w.max(24));
    let card_h = placement
        .phys_card_h
        .clamp(24, placement.phys_canvas_h.max(24));
    let canvas_w = placement.phys_canvas_w.max(card_w);
    let canvas_h = placement.phys_canvas_h.max(card_h);

    let space_left = ml - wl - gap;
    let space_right = wr - mr - gap;
    let on_left = if space_left >= card_w {
        true
    } else if space_right >= card_w {
        false
    } else {
        space_left >= space_right
    };

    let card_l = if on_left {
        (ml - gap - card_w).max(wl + 4)
    } else {
        (mr + gap).min((wr - card_w - 4).max(wl + 4))
    };
    let anchor_y = placement.phys_row_center_y.clamp(mt, mb.max(mt));
    let min_card_t = wt + 4;
    let max_card_t = (wb - card_h - 4).max(min_card_t);
    let card_t = (anchor_y - card_h / 2).clamp(min_card_t, max_card_t);

    let canvas_x = if on_left {
        card_l + card_w - canvas_w
    } else {
        card_l
    };
    let canvas_y = card_t - (canvas_h - card_h) / 2;

    (
        (canvas_x, canvas_y),
        on_left,
        (card_l, card_t, card_l + card_w, card_t + card_h),
    )
}

/// Computes transient popup (tray menu) top-left visual origin beside `(anchor_x, anchor_y)`.
pub fn compute_transient_popup_origin(
    anchor_x: i32,
    anchor_y: i32,
    visual_w: i32,
    visual_h: i32,
    work_area: ScreenRect,
    margin: i32,
) -> ScreenPoint {
    let (wl, wt, wr, wb) = work_area;
    let margin = margin.max(4);
    let (min_x, max_x) = work_span_bounds(wl, wr, visual_w, margin);
    let (min_y, max_y) = work_span_bounds(wt, wb, visual_h, margin);
    let x = anchor_x.saturating_sub(visual_w / 2).clamp(min_x, max_x);
    let above = i64::from(anchor_y) - i64::from(visual_h) - i64::from(margin);
    let y = if above >= i64::from(min_y) {
        above.min(i64::from(max_y)) as i32
    } else {
        anchor_y.saturating_add(margin).clamp(min_y, max_y)
    };
    (x, y)
}

/// Converts a Cocoa bottom-left-origin rect `(x, y, w, h)` into global top-left logical coordinates.
pub fn cocoa_rect_to_top_left(
    primary_h: f64,
    origin_x: f64,
    origin_y: f64,
    width: f64,
    height: f64,
) -> ScreenRect {
    let left = origin_x.round() as i32;
    let top = (primary_h - (origin_y + height)).round() as i32;
    let right = (origin_x + width).round() as i32;
    let bottom = (primary_h - origin_y).round() as i32;
    (left, top, right, bottom)
}

/// Converts a top-left logical origin `(x, y)` and `height` back into Cocoa bottom-left `(x, y)`.
pub fn top_left_to_cocoa_origin(primary_h: f64, x: i32, y: i32, height: i32) -> (f64, f64) {
    (f64::from(x), primary_h - f64::from(y + height))
}

/// Sanitizes a per-display macOS `backingScaleFactor`, clamping invalid/extreme values to `1.0`.
pub fn sanitize_backing_scale(raw_scale: f64) -> f64 {
    if raw_scale.is_finite() && (0.5..=8.0).contains(&raw_scale) {
        raw_scale
    } else {
        1.0
    }
}

/// Per-display Cocoa logical point metrics paired with that display's own `backingScaleFactor`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CocoaScreenMetrics {
    pub frame_pts: ScreenRect,
    pub visible_frame_pts: ScreenRect,
    pub backing_scale: f64,
}

impl CocoaScreenMetrics {
    pub fn from_cocoa_frames(
        primary_h: f64,
        frame: (f64, f64, f64, f64),
        visible_frame: (f64, f64, f64, f64),
        backing_scale: f64,
    ) -> Self {
        Self {
            frame_pts: cocoa_rect_to_top_left(primary_h, frame.0, frame.1, frame.2, frame.3),
            visible_frame_pts: cocoa_rect_to_top_left(
                primary_h,
                visible_frame.0,
                visible_frame.1,
                visible_frame.2,
                visible_frame.3,
            ),
            backing_scale: sanitize_backing_scale(backing_scale),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct MappedCocoaScreen {
    frame_pts: ScreenRect,
    scale: f64,
    frame_phys: ScreenRect,
    visible_frame_phys: ScreenRect,
}

impl MappedCocoaScreen {
    fn map_point_pts_to_phys(&self, pt_x: f64, pt_y: f64) -> ScreenPoint {
        let px =
            self.frame_phys.0 + ((pt_x - f64::from(self.frame_pts.0)) * self.scale).round() as i32;
        let py =
            self.frame_phys.1 + ((pt_y - f64::from(self.frame_pts.1)) * self.scale).round() as i32;
        (px, py)
    }

    fn map_point_phys_to_pts(&self, phys_x: i32, phys_y: i32) -> (f64, f64) {
        let pt_x = f64::from(self.frame_pts.0) + f64::from(phys_x - self.frame_phys.0) / self.scale;
        let pt_y = f64::from(self.frame_pts.1) + f64::from(phys_y - self.frame_phys.1) / self.scale;
        (pt_x, pt_y)
    }
}

fn intervals_overlap_or_touch(a0: i32, a1: i32, b0: i32, b1: i32) -> bool {
    a0 <= b1 && b0 <= a1
}

fn rect_distance_sq_i64(a: ScreenRect, b: ScreenRect) -> i64 {
    let dx = if a.2 < b.0 {
        i64::from(b.0 - a.2)
    } else if b.2 < a.0 {
        i64::from(a.0 - b.2)
    } else {
        0
    };
    let dy = if a.3 < b.1 {
        i64::from(b.1 - a.3)
    } else if b.3 < a.1 {
        i64::from(a.1 - b.3)
    } else {
        0
    };
    dx * dx + dy * dy
}

fn place_screen_with_origin(
    src: &CocoaScreenMetrics,
    scale: f64,
    phys_origin_x: i32,
    phys_origin_y: i32,
) -> MappedCocoaScreen {
    let w_pts = (src.frame_pts.2 - src.frame_pts.0).max(1);
    let h_pts = (src.frame_pts.3 - src.frame_pts.1).max(1);
    let phys_w = (f64::from(w_pts) * scale).round().max(1.0) as i32;
    let phys_h = (f64::from(h_pts) * scale).round().max(1.0) as i32;

    let vl = phys_origin_x
        + (f64::from(src.visible_frame_pts.0 - src.frame_pts.0) * scale).round() as i32;
    let vt = phys_origin_y
        + (f64::from(src.visible_frame_pts.1 - src.frame_pts.1) * scale).round() as i32;
    let vr = phys_origin_x
        + (f64::from(src.visible_frame_pts.2 - src.frame_pts.0) * scale).round() as i32;
    let vb = phys_origin_y
        + (f64::from(src.visible_frame_pts.3 - src.frame_pts.1) * scale).round() as i32;

    MappedCocoaScreen {
        frame_pts: src.frame_pts,
        scale,
        frame_phys: (
            phys_origin_x,
            phys_origin_y,
            phys_origin_x + phys_w,
            phys_origin_y + phys_h,
        ),
        visible_frame_phys: (vl, vt, vr.max(vl + 1), vb.max(vt + 1)),
    }
}

/// Heterogeneous multi-display coordinate space for macOS where every `NSScreen` preserves its own
/// `backingScaleFactor` while stitching displays seamlessly without overlap or 2x/1x drift.
#[derive(Debug, Clone, Default)]
pub struct CocoaMultiDisplaySpace {
    screens: Vec<MappedCocoaScreen>,
}

impl CocoaMultiDisplaySpace {
    pub fn new(raw_screens: &[CocoaScreenMetrics]) -> Self {
        if raw_screens.is_empty() {
            return Self {
                screens: Vec::new(),
            };
        }

        let primary_idx = raw_screens
            .iter()
            .position(|s| point_in_rect(s.frame_pts, 0, 0))
            .unwrap_or(0);

        let mut placed: Vec<Option<MappedCocoaScreen>> = vec![None; raw_screens.len()];
        let primary = &raw_screens[primary_idx];
        let primary_scale = sanitize_backing_scale(primary.backing_scale);
        let primary_origin_x = (f64::from(primary.frame_pts.0) * primary_scale).round() as i32;
        let primary_origin_y = (f64::from(primary.frame_pts.1) * primary_scale).round() as i32;
        placed[primary_idx] = Some(place_screen_with_origin(
            primary,
            primary_scale,
            primary_origin_x,
            primary_origin_y,
        ));

        let mut queue = VecDeque::new();
        queue.push_back(primary_idx);

        while let Some(anchor_idx) = queue.pop_front() {
            let Some(anchor) = placed[anchor_idx] else {
                continue;
            };
            for (idx, candidate) in raw_screens.iter().enumerate() {
                if placed[idx].is_some() {
                    continue;
                }
                let scale = sanitize_backing_scale(candidate.backing_scale);
                let cand_w_phys =
                    (f64::from((candidate.frame_pts.2 - candidate.frame_pts.0).max(1)) * scale)
                        .round()
                        .max(1.0) as i32;
                let cand_h_phys =
                    (f64::from((candidate.frame_pts.3 - candidate.frame_pts.1).max(1)) * scale)
                        .round()
                        .max(1.0) as i32;

                let origin = if candidate.frame_pts.0.abs_diff(anchor.frame_pts.2) <= 1
                    && intervals_overlap_or_touch(
                        candidate.frame_pts.1,
                        candidate.frame_pts.3,
                        anchor.frame_pts.1,
                        anchor.frame_pts.3,
                    ) {
                    let py = anchor.frame_phys.1
                        + (f64::from(candidate.frame_pts.1 - anchor.frame_pts.1) * anchor.scale)
                            .round() as i32;
                    Some((anchor.frame_phys.2, py))
                } else if candidate.frame_pts.2.abs_diff(anchor.frame_pts.0) <= 1
                    && intervals_overlap_or_touch(
                        candidate.frame_pts.1,
                        candidate.frame_pts.3,
                        anchor.frame_pts.1,
                        anchor.frame_pts.3,
                    )
                {
                    let py = anchor.frame_phys.1
                        + (f64::from(candidate.frame_pts.1 - anchor.frame_pts.1) * anchor.scale)
                            .round() as i32;
                    Some((anchor.frame_phys.0 - cand_w_phys, py))
                } else if candidate.frame_pts.1.abs_diff(anchor.frame_pts.3) <= 1
                    && intervals_overlap_or_touch(
                        candidate.frame_pts.0,
                        candidate.frame_pts.2,
                        anchor.frame_pts.0,
                        anchor.frame_pts.2,
                    )
                {
                    let px = anchor.frame_phys.0
                        + (f64::from(candidate.frame_pts.0 - anchor.frame_pts.0) * anchor.scale)
                            .round() as i32;
                    Some((px, anchor.frame_phys.3))
                } else if candidate.frame_pts.3.abs_diff(anchor.frame_pts.1) <= 1
                    && intervals_overlap_or_touch(
                        candidate.frame_pts.0,
                        candidate.frame_pts.2,
                        anchor.frame_pts.0,
                        anchor.frame_pts.2,
                    )
                {
                    let px = anchor.frame_phys.0
                        + (f64::from(candidate.frame_pts.0 - anchor.frame_pts.0) * anchor.scale)
                            .round() as i32;
                    Some((px, anchor.frame_phys.1 - cand_h_phys))
                } else {
                    None
                };

                if let Some((ox, oy)) = origin {
                    placed[idx] = Some(place_screen_with_origin(candidate, scale, ox, oy));
                    queue.push_back(idx);
                }
            }
        }

        for (idx, candidate) in raw_screens.iter().enumerate() {
            if placed[idx].is_some() {
                continue;
            }
            let scale = sanitize_backing_scale(candidate.backing_scale);
            let nearest = placed
                .iter()
                .flatten()
                .min_by_key(|anchor| rect_distance_sq_i64(candidate.frame_pts, anchor.frame_pts))
                .copied();
            let (ox, oy) = if let Some(anchor) = nearest {
                let px = anchor.frame_phys.0
                    + (f64::from(candidate.frame_pts.0 - anchor.frame_pts.0) * anchor.scale).round()
                        as i32;
                let py = anchor.frame_phys.1
                    + (f64::from(candidate.frame_pts.1 - anchor.frame_pts.1) * anchor.scale).round()
                        as i32;
                (px, py)
            } else {
                (
                    (f64::from(candidate.frame_pts.0) * scale).round() as i32,
                    (f64::from(candidate.frame_pts.1) * scale).round() as i32,
                )
            };
            placed[idx] = Some(place_screen_with_origin(candidate, scale, ox, oy));
        }

        Self {
            screens: placed.into_iter().flatten().collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.screens.is_empty()
    }

    pub fn all_work_areas_phys(&self) -> Vec<ScreenRect> {
        self.screens.iter().map(|s| s.visible_frame_phys).collect()
    }

    pub fn all_frames_phys(&self) -> Vec<ScreenRect> {
        self.screens.iter().map(|s| s.frame_phys).collect()
    }

    pub fn all_frames_pts(&self) -> Vec<ScreenRect> {
        self.screens.iter().map(|s| s.frame_pts).collect()
    }

    fn screen_for_point_pts(&self, pt_x: f64, pt_y: f64) -> Option<&MappedCocoaScreen> {
        let rx = pt_x.round() as i32;
        let ry = pt_y.round() as i32;
        if let Some(hit) = self
            .screens
            .iter()
            .find(|s| point_in_rect(s.frame_pts, rx, ry))
        {
            return Some(hit);
        }
        self.screens.iter().min_by_key(|s| {
            let (l, t, r, b) = s.frame_pts;
            let cx = rx.clamp(l, r.max(l));
            let cy = ry.clamp(t, b.max(t));
            i64::from((rx - cx).abs()) + i64::from((ry - cy).abs())
        })
    }

    fn screen_for_point_phys(&self, phys_x: i32, phys_y: i32) -> Option<&MappedCocoaScreen> {
        if let Some(hit) = self
            .screens
            .iter()
            .find(|s| point_in_rect(s.frame_phys, phys_x, phys_y))
        {
            return Some(hit);
        }
        self.screens.iter().min_by_key(|s| {
            let (l, t, r, b) = s.frame_phys;
            let cx = phys_x.clamp(l, r.max(l));
            let cy = phys_y.clamp(t, b.max(t));
            i64::from((phys_x - cx).abs()) + i64::from((phys_y - cy).abs())
        })
    }

    pub fn scale_for_point_pts(&self, pt_x: f64, pt_y: f64) -> f64 {
        self.screen_for_point_pts(pt_x, pt_y)
            .map(|s| s.scale)
            .unwrap_or(1.0)
    }

    pub fn scale_for_point_phys(&self, phys_x: i32, phys_y: i32) -> f64 {
        self.screen_for_point_phys(phys_x, phys_y)
            .map(|s| s.scale)
            .unwrap_or(1.0)
    }

    pub fn point_pts_to_phys(&self, pt_x: f64, pt_y: f64) -> Option<ScreenPoint> {
        let scr = self.screen_for_point_pts(pt_x, pt_y)?;
        Some(scr.map_point_pts_to_phys(pt_x, pt_y))
    }

    pub fn point_phys_to_pts(&self, phys_x: i32, phys_y: i32) -> Option<(f64, f64)> {
        let scr = self.screen_for_point_phys(phys_x, phys_y)?;
        Some(scr.map_point_phys_to_pts(phys_x, phys_y))
    }

    pub fn rect_pts_to_phys(&self, rect_pts: ScreenRect) -> Option<ScreenRect> {
        let center_x = f64::from(rect_pts.0) + f64::from(rect_pts.2 - rect_pts.0) * 0.5;
        let center_y = f64::from(rect_pts.1) + f64::from(rect_pts.3 - rect_pts.1) * 0.5;
        let scr = self.screen_for_point_pts(center_x, center_y)?;
        let (pl, pt) = scr.map_point_pts_to_phys(f64::from(rect_pts.0), f64::from(rect_pts.1));
        let pw = (f64::from(rect_pts.2 - rect_pts.0) * scr.scale).round() as i32;
        let ph = (f64::from(rect_pts.3 - rect_pts.1) * scr.scale).round() as i32;
        Some((pl, pt, pl + pw, pt + ph))
    }

    /// Maps a floating-point top-left Cocoa/AX caret rectangle `(x, y, w, h)` into stitched
    /// physical screen coordinates without premature integer truncation.
    pub fn top_left_float_rect_to_phys(
        &self,
        pt_x: f64,
        pt_y: f64,
        pt_w: f64,
        pt_h: f64,
    ) -> Option<ScreenRect> {
        if !pt_x.is_finite() || !pt_y.is_finite() || !pt_w.is_finite() || !pt_h.is_finite() {
            return None;
        }
        let safe_w = pt_w.max(0.0);
        let safe_h = pt_h.max(0.0);
        let scr = self.screen_for_point_pts(pt_x + safe_w * 0.5, pt_y + safe_h * 0.5)?;
        let (pl, pt) = scr.map_point_pts_to_phys(pt_x, pt_y);
        let pw = (safe_w * scr.scale).round().max(1.0) as i32;
        let ph = (safe_h * scr.scale).round().max(1.0) as i32;
        Some((pl, pt, pl + pw, pt + ph))
    }

    pub fn rect_phys_to_pts(
        &self,
        phys_x: i32,
        phys_y: i32,
        phys_w: i32,
        phys_h: i32,
    ) -> Option<(f64, f64, f64, f64)> {
        let center_x = phys_x + phys_w / 2;
        let center_y = phys_y + phys_h / 2;
        let scr = self.screen_for_point_phys(center_x, center_y)?;
        let (pt_x, pt_y) = scr.map_point_phys_to_pts(phys_x, phys_y);
        let pt_w = f64::from(phys_w) / scr.scale;
        let pt_h = f64::from(phys_h) / scr.scale;
        Some((pt_x, pt_y, pt_w, pt_h))
    }

    pub fn rect_phys_to_cocoa_frame(
        &self,
        primary_h: f64,
        phys_x: i32,
        phys_y: i32,
        phys_w: i32,
        phys_h: i32,
    ) -> Option<(f64, f64, f64, f64)> {
        let (pt_x, pt_y, pt_w, pt_h) = self.rect_phys_to_pts(phys_x, phys_y, phys_w, phys_h)?;
        let cocoa_y = primary_h - (pt_y + pt_h);
        Some((pt_x, cocoa_y, pt_w, pt_h))
    }

    pub fn work_area_at_phys(&self, phys_x: i32, phys_y: i32) -> Option<ScreenRect> {
        self.screen_for_point_phys(phys_x, phys_y)
            .map(|s| s.visible_frame_phys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_work_area_matches_minimum_pixel_distance_at_coordinate_limits() {
        let areas = [(-8, -3, -4, 3), (0, 0, 5, 5), (6, 0, 10, 5)];
        for x in (-10..14).chain([i32::MIN, i32::MAX]) {
            for y in [i32::MIN, -4, 0, 3, 5, i32::MAX] {
                let nearest = areas.iter().copied().min_by_key(|&(l, t, r, b)| {
                    (l..r)
                        .flat_map(|u| {
                            (t..b).map(move |v| u64::from(x.abs_diff(u)) + u64::from(y.abs_diff(v)))
                        })
                        .min()
                });
                assert_eq!(
                    select_work_area_for_point(&areas, x, y),
                    nearest,
                    "{x}, {y}"
                );
            }
        }
    }

    #[test]
    fn fitting_popups_keep_as_much_margin_as_the_work_area_allows() {
        assert_eq!(
            clamp_origin_in_work_area((0, 0, 320, 240), 100, 226, (0, 0), 8),
            (8, 7)
        );
        for extra in 0..=24 {
            let work = (-204 - extra, -210 - extra, 0, 0);
            for p in [0, i32::MIN, i32::MAX] {
                for margin in [8, i32::MAX] {
                    let pad = margin.min(extra / 2);
                    for (x, y) in [
                        clamp_origin_in_work_area(work, 204, 210, (p, p), margin),
                        compute_transient_popup_origin(p, p, 204, 210, work, margin),
                    ] {
                        assert!((work.0 + pad..=-204 - pad).contains(&x), "{x}, {work:?}");
                        assert!((work.1 + pad..=-210 - pad).contains(&y), "{y}, {work:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn dpi_logical_shadow_margin_converts_accurately_across_monitors() {
        let logical_margin = phys_to_logical_x100(78, 144);
        assert_eq!(logical_margin, 5200);
        assert_eq!(logical_x100_to_phys(logical_margin, 96), 52);
        assert_eq!(logical_x100_to_phys(logical_margin, 120), 65);
        assert_eq!(logical_x100_to_phys(logical_margin, 144), 78);
        assert_eq!(logical_x100_to_phys(logical_margin, 192), 104);
        assert_eq!(phys_to_logical_x100(52, 0), 5200);
        assert_eq!(logical_x100_to_phys(5200, 0), 52);
    }

    #[test]
    fn rounded_box_hit_test_passes_through_corner_exterior_and_hits_interior() {
        let rbox = RoundedBox::from_rect((10, 10, 110, 110), 14);
        assert!(rbox.contains_point(60, 60, true));
        assert!(!rbox.contains_point(9, 60, true));
        assert!(!rbox.contains_point(110, 60, true));
        assert!(!rbox.contains_point(10, 10, true));
        assert!(!rbox.contains_point(109, 109, true));
        assert!(rbox.contains_point(24, 10, true));
        assert!(rbox.contains_point(10, 24, true));
    }

    #[test]
    fn cocoa_heterogeneous_retina_2x_and_external_1x_stitch_without_overlap_or_drift() {
        let primary = CocoaScreenMetrics {
            frame_pts: (0, 0, 1440, 900),
            visible_frame_pts: (0, 25, 1440, 845),
            backing_scale: 2.0,
        };
        let external = CocoaScreenMetrics {
            frame_pts: (1440, 0, 3360, 1080),
            visible_frame_pts: (1440, 25, 3360, 1080),
            backing_scale: 1.0,
        };

        let space = CocoaMultiDisplaySpace::new(&[primary, external]);
        assert_eq!(
            space.all_frames_phys(),
            vec![(0, 0, 2880, 1800), (2880, 0, 4800, 1080)]
        );
        assert_eq!(
            space.rect_pts_to_phys((1540, 100, 2220, 520)),
            Some((2980, 100, 3660, 520))
        );
        assert_eq!(
            space.top_left_float_rect_to_phys(100.5, 50.0, 2.0, 18.0),
            Some((201, 100, 205, 136))
        );
    }

    #[test]
    fn rect_covers_display_matches_fullscreen_within_tolerance() {
        let display = (0, 0, 1920, 1080);
        assert!(rect_covers_display((0, 0, 1920, 1080), display, 2));
        assert!(!rect_covers_display((0, 0, 1920, 1040), display, 2));
        assert!(!rect_covers_display((0, 0, 0, 0), display, 2));
    }
}
