//! Restores panel and capsule geometry independently of input activation.
use crate::{CapsulePlacement, DockEdge, ScreenRect};
use cbx_domain::{AppConfig, SavedCapsule, SavedCapsuleAnchor, WindowPopupPosition};

pub const CAPSULE_DOCK_MARGIN_LOGICAL: f32 = 10.0;
pub const CAPSULE_SNAP_THRESHOLD_LOGICAL: f32 = 42.0;
pub fn uses_popup_policy(
    mode: WindowPopupPosition,
    hover: bool,
    remembered: Option<(i32, i32)>,
) -> bool {
    if hover {
        mode == WindowPopupPosition::RememberLast && remembered.is_some()
    } else {
        mode != WindowPopupPosition::AutoEdge
    }
}

pub fn saved_capsule(
    placement: CapsulePlacement,
    origin: (i32, i32),
    work: (i32, i32, i32, i32),
) -> SavedCapsule {
    let anchor = match placement {
        CapsulePlacement::Docked {
            edge,
            anchor_center,
        } => match edge {
            DockEdge::Top => SavedCapsuleAnchor::Top(anchor_center.unwrap_or(origin.0)),
            DockEdge::Left => SavedCapsuleAnchor::Left(anchor_center.unwrap_or(origin.1)),
            DockEdge::Right => SavedCapsuleAnchor::Right(anchor_center.unwrap_or(origin.1)),
        },
        CapsulePlacement::Free { .. } => SavedCapsuleAnchor::Free,
    };
    SavedCapsule {
        anchor,
        origin,
        work,
    }
}

pub fn remembered_capsule(
    cfg: &AppConfig,
    work: ScreenRect,
    scale: f32,
    panel: Option<ScreenRect>,
) -> Option<CapsulePlacement> {
    if cfg.portable.popup_position != WindowPopupPosition::RememberLast {
        return None;
    }
    let (x, y) = cfg.window.remembered_window_origin?;
    if let (Some(anchor), Some(area), Some((vis_x, vis_y))) = (
        cfg.window.capsule_anchor,
        cfg.window.capsule_work_area,
        cfg.window.remembered_capsule_origin,
    ) && area.0 < area.2
        && area.1 < area.3
    {
        let placement = match anchor {
            SavedCapsuleAnchor::Top(c) => CapsulePlacement::Docked {
                edge: DockEdge::Top,
                anchor_center: Some(c),
            },
            SavedCapsuleAnchor::Left(c) => CapsulePlacement::Docked {
                edge: DockEdge::Left,
                anchor_center: Some(c),
            },
            SavedCapsuleAnchor::Right(c) => CapsulePlacement::Docked {
                edge: DockEdge::Right,
                anchor_center: Some(c),
            },
            SavedCapsuleAnchor::Free => CapsulePlacement::Free { vis_x, vis_y },
        };
        let source = ScreenRect::from_tuple(area);
        return Some(if source == work {
            placement
        } else {
            crate::migrate_capsule_placement_to_monitor(
                placement,
                Some(source),
                work,
                (CAPSULE_DOCK_MARGIN_LOGICAL * scale).round() as i32,
                scale,
            )
            .1
        });
    }
    let panel = panel.unwrap_or_else(|| {
        let width = if cfg.window.is_compact_mode {
            cfg.effective_slim_width()
        } else {
            cfg.effective_dual_width()
        };
        ScreenRect::new(
            x,
            y,
            x.saturating_add((width * scale).round() as i32),
            y.saturating_add((cfg.effective_window_height() * scale).round() as i32),
        )
    });
    if panel.right <= work.left
        || panel.left >= work.right
        || panel.bottom <= work.top
        || panel.top >= work.bottom
    {
        return None;
    }
    Some(
        crate::update_placement_after_panel_drag(
            panel,
            Some(work),
            CapsulePlacement::default(),
            None,
            scale,
            (CAPSULE_SNAP_THRESHOLD_LOGICAL * scale).round() as i32,
        )
        .0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    const WORK: ScreenRect = ScreenRect::new(0, 0, 1920, 1080);

    #[test]
    fn hover_and_keyboard_share_the_saved_panel_without_changing_auto_edge() {
        for hover in [false, true] {
            assert!(uses_popup_policy(
                WindowPopupPosition::RememberLast,
                hover,
                Some((600, 88))
            ));
            assert!(!uses_popup_policy(
                WindowPopupPosition::AutoEdge,
                hover,
                Some((600, 88))
            ));
        }
        assert!(!uses_popup_policy(
            WindowPopupPosition::RememberLast,
            true,
            None
        ));
    }

    #[test]
    fn legacy_panel_reconstructs_top_anchor_and_manual_capsule_wins() {
        let mut cfg = AppConfig::default();
        cfg.portable.popup_position = WindowPopupPosition::RememberLast;
        cfg.window.remembered_window_origin = Some((600, 88));
        let panel = ScreenRect::new(600, 88, 1280, 508);
        for rect in [None, Some(panel)] {
            assert!(matches!(
                remembered_capsule(&cfg, WORK, 1.0, rect),
                Some(CapsulePlacement::Docked {
                    edge: DockEdge::Top,
                    ..
                })
            ));
        }
        for position in [
            CapsulePlacement::Free {
                vis_x: 300,
                vis_y: 200,
            },
            CapsulePlacement::Docked {
                edge: DockEdge::Left,
                anchor_center: Some(229),
            },
            CapsulePlacement::Docked {
                edge: DockEdge::Top,
                anchor_center: Some(900),
            },
            CapsulePlacement::Docked {
                edge: DockEdge::Right,
                anchor_center: Some(229),
            },
        ] {
            let saved = saved_capsule(position, (300, 200), WORK.to_tuple());
            cfg.window.capsule_anchor = Some(saved.anchor);
            cfg.window.capsule_work_area = Some(saved.work);
            cfg.window.remembered_capsule_origin = Some(saved.origin);
            assert_eq!(remembered_capsule(&cfg, WORK, 1.0, None), Some(position));
            let next = ScreenRect::new(-1280, 0, 0, 720);
            let migrated = remembered_capsule(&cfg, next, 1.0, None);
            let (x, y, w, h, _) =
                crate::compute_resting_capsule_bounds(next, migrated.unwrap_or_default(), 10, 1.0);
            assert!(migrated.is_some() && x >= next.left && y >= 0 && x + w <= 0 && y + h <= 720);
        }
        cfg.portable.popup_position = WindowPopupPosition::AutoEdge;
        assert_eq!(remembered_capsule(&cfg, WORK, 1.0, None), None);
    }
}
