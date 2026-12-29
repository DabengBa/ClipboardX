//! Heterogeneous per-display Cocoa coordinate space math stitching mixed Retina (2x) and
//! standard (1x) `NSScreen` displays into seamless physical coordinates without drift or overlap.

use std::collections::VecDeque;

use cbx_domain::{ScreenPoint, ScreenRect, point_in_rect};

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

    pub fn max_scale_factor(&self) -> Option<f64> {
        self.screens
            .iter()
            .map(|s| s.scale)
            .filter(|scale| scale.is_finite() && *scale >= 0.5)
            .reduce(f64::max)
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
    fn property_cocoa_adjacent_displays_stitch_without_physical_overlap() {
        let scales = [1.0, 1.5, 2.0];
        let mut seed = 0x517C_C1B7_2722_0A95u64;
        for _ in 0..64 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let w1 = 800 + ((seed >> 8) as i32).rem_euclid(1760);
            let h1 = 600 + ((seed >> 20) as i32).rem_euclid(1000);
            let w2 = 800 + ((seed >> 32) as i32).rem_euclid(1760);
            let h2 = 600 + ((seed >> 44) as i32).rem_euclid(1000);
            let s1 = scales[((seed >> 4) as usize) % scales.len()];
            let s2 = scales[((seed >> 6) as usize) % scales.len()];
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
            assert_eq!(frames.len(), 2);
            assert_eq!(frames[0].2, frames[1].0);
        }
    }
}
