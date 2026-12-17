use std::collections::BTreeSet;
use std::fs;

use cbx_model::{DsRadius, DsType, LayoutSpec, TextTransformKind};

use crate::workspace_root;

#[test]
fn design_system_layout_tokens_and_column_arithmetic_invariants() {
    // Single-column slim width = left list (280) + horizontal outer padding (10 * 2).
    assert_eq!(LayoutSpec::LEFT_LIST_WIDTH, 280.0);
    assert_eq!(LayoutSpec::VAULT_LEFT_LIST_WIDTH, 280.0);
    assert_eq!(
        LayoutSpec::WINDOW_SLIM_WIDTH,
        LayoutSpec::LEFT_LIST_WIDTH + 20.0
    );

    // Dual-pane width = left list (280) + column gap (10) + right island (422) + outer padding (20).
    assert_eq!(LayoutSpec::DUAL_COLUMN_GAP, 10.0);
    assert_eq!(LayoutSpec::RIGHT_PREVIEW_WIDTH, 422.0);
    assert_eq!(
        LayoutSpec::WINDOW_DUAL_WIDTH,
        LayoutSpec::LEFT_LIST_WIDTH
            + LayoutSpec::DUAL_COLUMN_GAP
            + LayoutSpec::RIGHT_PREVIEW_WIDTH
            + 20.0
    );

    // Unified compact row rhythm (46px rows, 2px gap) and 26px Action Dock contract.
    assert_eq!(LayoutSpec::LIST_ROW_HEIGHT, 46.0);
    assert_eq!(LayoutSpec::LIST_ROW_SLIM_HEIGHT, 46.0);
    assert_eq!(LayoutSpec::LIST_ROW_VAULT_HEIGHT, 46.0);
    assert_eq!(LayoutSpec::LIST_ROW_GAP, 2.0);
    assert_eq!(LayoutSpec::LIST_ROW_VAULT_GAP, 2.0);
    assert_eq!(LayoutSpec::POPOVER_RADIUS, DsRadius::PANEL);
    assert_eq!(LayoutSpec::ACTION_DOCK_HEIGHT, 26.0);
    assert_eq!(LayoutSpec::ACTION_DOCK_RADIUS, DsRadius::CONTROL);
    assert_eq!(LayoutSpec::ACTION_DOCK_TIER_COMPACT_MAX, 372.0);
    assert_eq!(LayoutSpec::ACTION_DOCK_TIER_WIDE_MIN, 500.0);

    // Typography & corner radius ladders remain strictly ordered integers.
    let type_sizes = [
        DsType::MICRO_PX,
        DsType::CAPTION_PX,
        DsType::SUB_PX,
        DsType::BODY_PX,
        DsType::TITLE_PX,
        DsType::DISPLAY_PX,
    ];
    for pair in type_sizes.windows(2) {
        assert!(pair[0] < pair[1], "DsType sizes must strictly ascend");
        assert_eq!(pair[0].fract(), 0.0);
    }
    let radii = [
        DsRadius::KEYCAP,
        DsRadius::MICRO_BTN,
        DsRadius::PILL,
        DsRadius::CONTROL,
        DsRadius::ROW,
        DsRadius::CARD,
        DsRadius::PANEL,
        DsRadius::WINDOW,
    ];
    for pair in radii.windows(2) {
        assert!(pair[0] < pair[1], "DsRadius scale must strictly ascend");
        assert_eq!(pair[0].fract(), 0.0);
    }
}

#[test]
fn design_system_text_transforms_and_thin_stroke_svg_invariants() {
    assert_eq!(TextTransformKind::ALL.len(), 14);
    assert_eq!(TextTransformKind::BASIC_CLEANING.len(), 4);
    assert_eq!(TextTransformKind::SYMBOL_AND_PATH.len(), 5);
    assert_eq!(TextTransformKind::DEVELOPER_NAMING.len(), 5);

    let mut seen = BTreeSet::new();
    for kind in TextTransformKind::BASIC_CLEANING
        .iter()
        .chain(TextTransformKind::SYMBOL_AND_PATH.iter())
        .chain(TextTransformKind::DEVELOPER_NAMING.iter())
    {
        assert!(
            seen.insert(kind.i18n_key()),
            "duplicate TextTransformKind across clean groups: {kind:?}"
        );
    }
    assert_eq!(seen.len(), TextTransformKind::ALL.len());
    for kind in TextTransformKind::ALL {
        assert!(
            seen.contains(kind.i18n_key()),
            "TextTransformKind missing from grouped clean matrix: {kind:?}"
        );
    }

    let root = workspace_root();
    for rel in [
        "assets/icons/sliders.svg",
        "assets/icons/expand_sidebar.svg",
        "assets/icons/collapse_sidebar.svg",
        "assets/icons/search.svg",
        "assets/icons/settings.svg",
        "assets/icons/close.svg",
        "assets/icons/kit/pin.svg",
        "assets/icons/kit/star.svg",
    ] {
        let path = root.join(rel);
        let raw = fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!("missing unified thin-stroke SVG icon `{rel}`: {e}");
        });
        assert!(
            raw.contains("viewBox=\"0 0 14 14\""),
            "SVG `{rel}` must declare normalized 14x14 viewBox"
        );
        assert!(
            raw.contains("stroke=\"currentColor\""),
            "SVG `{rel}` must inherit theme ink via stroke=\"currentColor\""
        );
        assert!(
            !raw.contains('#'),
            "SVG `{rel}` must not hardcode literal hex colors"
        );
    }
}
