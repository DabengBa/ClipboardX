//! Order-preserving multi-selection state, row-icon drag pin reordering, and cross-application
//! OS-native drag-out (temporary PNG / file paths / text) for [`HistoryPanel`].

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use cbx_model::{ClipItemId, ClipKind, RgbHex, SmartSubtype};
use cbx_platform::{NativeDragData, NativeDragOutcome, write_temp_drag_png};
use cbx_platform_shared::NativeDragBadgeVisual;
use cbx_ui_primitives::{ThemePalette, extract_color_swatch_hsla};
use gpui_kit::{Context, Hsla, MouseButton, MouseMoveEvent, MouseUpEvent, Rgba, Window};

use crate::history::preview::extract_file_paths_from_item;

use super::{HistoryPanel, NativeDragFlightGuard, PanelRequest, RowEntry};

pub(crate) fn should_activate_pressed_clip(
    pressed: Option<ClipItemId>,
    released: ClipItemId,
) -> bool {
    pressed == Some(released)
}

/// Concatenates non-empty text slices from multi-selected clips using `separator`.
pub(crate) fn merge_clip_texts(texts: &[String], separator: &str) -> String {
    texts
        .iter()
        .filter(|text| !text.is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(separator)
}

/// Tracks multi-selected clipboard history items (`Ctrl/Cmd+Click` and `Shift+Arrow`)
/// while preserving selection order for deterministic merge-paste output.
#[derive(Debug, Default, Clone)]
pub(crate) struct MultiSelection {
    ids: HashSet<ClipItemId>,
    order: Vec<ClipItemId>,
    anchor_index: Option<usize>,
}

impl MultiSelection {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.ids.len()
    }

    /// Returns `true` when at least 1 clip item is explicitly checked in the multi-selection set.
    pub(crate) fn has_selection(&self) -> bool {
        !self.ids.is_empty()
    }

    /// Returns `true` when a clip row is neither top-pinned nor starred as a favorite,
    /// making it eligible for `Select All Unpinned` and `Clear Unpinned` bulk operations.
    pub(crate) fn is_clip_unprotected(summary: &cbx_model::ClipRowMeta) -> bool {
        !summary.is_pinned && !summary.is_top_pinned()
    }

    /// Counts how many clip rows in `rows` are neither top-pinned nor favorited.
    pub(crate) fn count_unprotected_clips(rows: &[RowEntry]) -> usize {
        rows.iter()
            .filter(|row| matches!(row, RowEntry::Clip(s) if Self::is_clip_unprotected(s)))
            .count()
    }

    /// Returns `true` when `rows` contains at least one unprotected clip and every unprotected
    /// clip in `rows` is currently selected.
    pub(crate) fn are_all_unprotected_selected(&self, rows: &[RowEntry]) -> bool {
        let mut saw_unprotected = false;
        for row in rows {
            if let RowEntry::Clip(summary) = row
                && Self::is_clip_unprotected(summary)
            {
                saw_unprotected = true;
                if !self.ids.contains(&summary.id) {
                    return false;
                }
            }
        }
        saw_unprotected
    }

    /// Selects every unprotected (non-pinned, non-favorited) clip in `rows`, or clears the
    /// selection when all unprotected clips are already selected.
    pub(crate) fn toggle_all_unprotected(&mut self, rows: &[RowEntry]) -> usize {
        if self.are_all_unprotected_selected(rows) {
            self.clear();
            return 0;
        }
        self.clear();
        let mut first_ix = None;
        for (ix, row) in rows.iter().enumerate() {
            if let RowEntry::Clip(summary) = row
                && Self::is_clip_unprotected(summary)
                && self.ids.insert(summary.id)
            {
                self.order.push(summary.id);
                if first_ix.is_none() {
                    first_ix = Some(ix);
                }
            }
        }
        self.anchor_index = first_ix;
        self.ids.len()
    }

    /// Extends the selection across `[anchor..=target_index]` on `Shift+Click`, preserving any
    /// previously checked items while keeping insertion order deterministic.
    pub(crate) fn extend_click_range(
        &mut self,
        rows: &[RowEntry],
        fallback_anchor: Option<usize>,
        target_index: usize,
    ) {
        if rows.is_empty() {
            return;
        }
        let max_ix = rows.len() - 1;
        let clamped_target = target_index.min(max_ix);
        let anchor = self
            .anchor_index
            .or(fallback_anchor)
            .unwrap_or(clamped_target)
            .min(max_ix);
        self.anchor_index = Some(anchor);
        let (lo, hi) = if anchor <= clamped_target {
            (anchor, clamped_target)
        } else {
            (clamped_target, anchor)
        };
        for row in &rows[lo..=hi] {
            if let RowEntry::Clip(summary) = row
                && self.ids.insert(summary.id)
            {
                self.order.push(summary.id);
            }
        }
    }

    pub(crate) fn contains(&self, id: ClipItemId) -> bool {
        self.ids.contains(&id)
    }

    pub(crate) fn ordered_ids(&self) -> &[ClipItemId] {
        &self.order
    }

    pub(crate) fn clear(&mut self) -> bool {
        let had = !self.ids.is_empty() || self.anchor_index.is_some();
        self.ids.clear();
        self.order.clear();
        self.anchor_index = None;
        had
    }

    /// Toggles membership of `id` in the multi-selection set, recording `row_index` as the latest anchor.
    pub(crate) fn toggle(&mut self, id: ClipItemId, row_index: usize) {
        if self.ids.remove(&id) {
            self.order.retain(|existing| *existing != id);
            if self.ids.is_empty() {
                self.anchor_index = None;
            }
        } else {
            self.ids.insert(id);
            self.order.push(id);
            self.anchor_index = Some(row_index);
        }
    }

    /// Extends a contiguous `Shift+Up`/`Shift+Down` range selection from `anchor` through `target`
    /// across clip rows in `rows`.
    pub(crate) fn select_range(&mut self, rows: &[RowEntry], anchor: usize, target: usize) {
        if rows.is_empty() {
            return;
        }
        let max_ix = rows.len() - 1;
        let start_anchor = self.anchor_index.unwrap_or(anchor).min(max_ix);
        self.anchor_index = Some(start_anchor);
        let clamped_target = target.min(max_ix);
        let (lo, hi) = if start_anchor <= clamped_target {
            (start_anchor, clamped_target)
        } else {
            (clamped_target, start_anchor)
        };
        self.ids.clear();
        self.order.clear();
        for row in &rows[lo..=hi] {
            if let RowEntry::Clip(summary) = row
                && self.ids.insert(summary.id)
            {
                self.order.push(summary.id);
            }
        }
    }

    /// Drops any selected clip IDs that are no longer present in the refreshed list rows.
    pub(crate) fn retain_in_rows(&mut self, rows: &[RowEntry]) {
        if self.ids.is_empty() {
            return;
        }
        let live: HashSet<ClipItemId> = rows
            .iter()
            .filter_map(|row| match row {
                RowEntry::Clip(summary) => Some(summary.id),
                RowEntry::Vault(_) => None,
            })
            .collect();
        self.ids.retain(|id| live.contains(id));
        self.order.retain(|id| live.contains(id));
        if self.ids.is_empty() {
            self.anchor_index = None;
        }
    }
}

fn hsla_to_rgb24(color: Hsla) -> u32 {
    let rgba = Rgba::from(color);
    let r = (rgba.r.clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (rgba.g.clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (rgba.b.clamp(0.0, 1.0) * 255.0).round() as u32;
    (r << 16) | (g << 8) | b
}

fn code_language_badge_label(detected_lang: Option<&str>) -> &'static str {
    let Some(raw) = detected_lang.map(str::trim).filter(|s| !s.is_empty()) else {
        return "COD";
    };
    match raw.to_ascii_lowercase().as_str() {
        "rust" | "rs" => "RS",
        "sql" => "SQL",
        "python" | "py" => "PY",
        "typescript" | "ts" | "tsx" => "TS",
        "javascript" | "js" | "jsx" => "JS",
        "json" => "JSN",
        "html" | "htm" => "HTM",
        "css" | "scss" | "less" => "CSS",
        "go" | "golang" => "GO",
        "c" | "cpp" | "c++" | "cxx" | "cc" => "CPP",
        "csharp" | "c#" | "cs" => "C#",
        "java" => "JAV",
        "kotlin" | "kt" => "KT",
        "swift" => "SWF",
        "shell" | "bash" | "sh" | "zsh" | "powershell" | "ps1" => "SH",
        "toml" => "TML",
        "yaml" | "yml" => "YML",
        "xml" => "XML",
        "markdown" | "md" => "MD",
        _ => "COD",
    }
}

/// Resolves the 2–3 character uppercase `28×28` floating drag badge visual matching the dragged
/// item's content kind, smart subtype, detected language, and active theme palette.
pub(crate) fn build_native_drag_badge(
    kind: ClipKind,
    subtype: SmartSubtype,
    detected_lang: Option<&str>,
    preview_text: &str,
    meta_json: &str,
    palette: &ThemePalette,
) -> NativeDragBadgeVisual {
    match kind {
        ClipKind::Image => NativeDragBadgeVisual::new(
            "IMG",
            hsla_to_rgb24(palette.accent_green_soft),
            hsla_to_rgb24(palette.accent_green),
        ),
        ClipKind::Files => NativeDragBadgeVisual::new(
            "FIL",
            hsla_to_rgb24(palette.accent_amber_soft),
            hsla_to_rgb24(palette.accent_amber),
        ),
        ClipKind::Text | ClipKind::RichText => match subtype {
            SmartSubtype::Url => NativeDragBadgeVisual::new(
                "URL",
                hsla_to_rgb24(palette.accent_blue_soft),
                hsla_to_rgb24(palette.accent_blue),
            ),
            SmartSubtype::Color => {
                if let Some(swatch) = extract_color_swatch_hsla(preview_text, meta_json) {
                    let bg_rgb = hsla_to_rgb24(swatch);
                    let fg_rgb = if RgbHex(bg_rgb).is_dark() {
                        0xFFFFFF
                    } else {
                        0x0F172A
                    };
                    NativeDragBadgeVisual::new("HEX", bg_rgb, fg_rgb)
                } else {
                    NativeDragBadgeVisual::new(
                        "HEX",
                        hsla_to_rgb24(palette.accent_purple_soft),
                        hsla_to_rgb24(palette.accent_purple),
                    )
                }
            }
            SmartSubtype::Json => NativeDragBadgeVisual::new(
                "JSN",
                hsla_to_rgb24(palette.accent_purple_soft),
                hsla_to_rgb24(palette.accent_purple),
            ),
            SmartSubtype::Jwt => NativeDragBadgeVisual::new(
                "JWT",
                hsla_to_rgb24(palette.accent_purple_soft),
                hsla_to_rgb24(palette.accent_purple),
            ),
            SmartSubtype::Code => NativeDragBadgeVisual::new(
                code_language_badge_label(detected_lang),
                hsla_to_rgb24(palette.accent_purple_soft),
                hsla_to_rgb24(palette.accent_purple),
            ),
            SmartSubtype::Timestamp => NativeDragBadgeVisual::new(
                "TS",
                hsla_to_rgb24(palette.accent_amber_soft),
                hsla_to_rgb24(palette.accent_amber),
            ),
            SmartSubtype::Base64 => NativeDragBadgeVisual::new(
                "B64",
                hsla_to_rgb24(palette.accent_amber_soft),
                hsla_to_rgb24(palette.accent_amber),
            ),
            SmartSubtype::Plain => {
                let label = if kind == ClipKind::RichText {
                    "RTF"
                } else {
                    "TXT"
                };
                NativeDragBadgeVisual::new(
                    label,
                    hsla_to_rgb24(palette.accent_blue_soft),
                    hsla_to_rgb24(palette.accent_blue),
                )
            }
        },
    }
}

/// Filters file paths for native drag-out, retaining remote UNC paths without synchronous
/// SMB `exists()` probes so dragging a network share entry never stalls the UI thread.
fn filter_draggable_file_paths(raw_paths: Vec<String>) -> Vec<PathBuf> {
    raw_paths
        .into_iter()
        .filter_map(|raw| {
            if cbx_model::is_network_unc_path(&raw) {
                Some(PathBuf::from(raw))
            } else {
                let p = PathBuf::from(raw);
                p.exists().then_some(p)
            }
        })
        .collect()
}

impl HistoryPanel {
    pub(super) fn pinned_clip_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|row| matches!(row, RowEntry::Clip(s) if s.is_top_pinned()))
            .count()
    }

    pub(super) fn build_native_drag_payload(
        &self,
        id: ClipItemId,
    ) -> Option<(NativeDragData, NativeDragBadgeVisual)> {
        let item = self.runtime.engine.load_cold_clip(id).ok()?;
        let badge = build_native_drag_badge(
            item.summary.kind,
            item.summary.subtype,
            item.summary.detected_lang.as_deref(),
            &item.summary.preview_text,
            &item.summary.meta_json,
            &self.palette,
        );
        let data = match item.summary.kind {
            ClipKind::Files => {
                let existing = filter_draggable_file_paths(extract_file_paths_from_item(&item));
                if existing.is_empty() {
                    NativeDragData::Text(item.full_text)
                } else {
                    NativeDragData::Files(existing)
                }
            }
            ClipKind::Image => {
                let hash = item
                    .blob_ref
                    .as_deref()
                    .or(item.summary.thumb_ref.as_deref())?;
                let png_bytes = self.runtime.engine.load_blob_png(hash).ok()?;
                let temp_path = write_temp_drag_png(&png_bytes, &format!("clip-{}", id.0)).ok()?;
                NativeDragData::Files(vec![temp_path])
            }
            ClipKind::Text | ClipKind::RichText => NativeDragData::Text(item.full_text),
        };
        Some((data, badge))
    }

    pub(super) fn launch_native_drag_for_clip(
        &mut self,
        id: ClipItemId,
        cx: &mut Context<'_, Self>,
    ) {
        self.row_icon_drag = None;
        self.pressed_clip_id = None;
        (self.on_request)(PanelRequest::HoverPreview(None));
        let Some(guard) = NativeDragFlightGuard::try_acquire(&self.native_drag_in_flight) else {
            cx.notify();
            return;
        };
        let Some((drag_data, badge)) = self.build_native_drag_payload(id) else {
            drop(guard);
            cx.notify();
            return;
        };
        let drag_backend = Arc::clone(&self.runtime.platform.drag);
        let runtime_for_drag = std::rc::Rc::clone(&self.runtime);
        cx.notify();
        // Defer modal OS native drag execution to the top-level foreground executor tick so it
        // runs outside GPUI's `AppCell`/`Entity` mutable borrow stack and prevents re-entrancy.
        cx.foreground_executor()
            .spawn(async move {
                let _guard = guard;
                if drag_backend.start_native_drag_with_badge(&drag_data, Some(&badge))
                    == NativeDragOutcome::Dropped
                {
                    runtime_for_drag.commit_clip_usage(id);
                    runtime_for_drag.emit_paste_sound_cue_if_enabled();
                }
            })
            .detach();
    }

    pub(super) fn handle_row_icon_drag_move(
        &mut self,
        ev: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(mut drag) = self.row_icon_drag else {
            return;
        };
        if ev.pressed_button != Some(MouseButton::Left) {
            self.row_icon_drag = None;
            cx.notify();
            return;
        }
        let dx = f32::from(ev.position.x - drag.start_pos.x);
        let dy = f32::from(ev.position.y - drag.start_pos.y);
        if !drag.active {
            if dx.hypot(dy) < 5.0 {
                return;
            }
            drag.active = true;
            self.pressed_clip_id = None;
            (self.on_request)(PanelRequest::HoverPreview(None));
        }

        let horizontal_pull_out = dx.abs() >= 36.0 && dx.abs() > dy.abs() * 1.35;
        let outside_panel = self
            .runtime
            .platform
            .window_focus
            .is_cursor_over_main_window()
            == Some(false);
        if !drag.is_top_pinned || outside_panel || horizontal_pull_out {
            self.launch_native_drag_for_clip(drag.item_id, cx);
            return;
        }

        let pinned_count = self.pinned_clip_count();
        if pinned_count > 1 {
            let cfg = self.runtime.snapshot_config();
            let stride = self.current_list_row_stride(&cfg).max(20.0);
            let delta_rows = (dy / stride).round() as isize;
            let base_pin_idx = self
                .rows
                .iter()
                .take(drag.source_row_index)
                .filter(|r| matches!(r, RowEntry::Clip(s) if s.is_top_pinned()))
                .count() as isize;
            let clamped = (base_pin_idx + delta_rows).clamp(0, (pinned_count - 1) as isize);
            drag.target_pinned_index = Some(clamped as usize);
        }
        self.row_icon_drag = Some(drag);
        cx.notify();
    }

    pub(super) fn handle_row_icon_drag_end(
        &mut self,
        ev: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(drag) = self.row_icon_drag.take() else {
            return;
        };
        if !drag.active {
            self.activate_clip_by_id(drag.item_id, ev.modifiers.shift, cx);
            return;
        }

        if drag.is_top_pinned
            && let Some(target_idx) = drag.target_pinned_index
            && self
                .runtime
                .engine
                .move_pinned_to(drag.item_id, target_idx)
                .is_ok()
        {
            self.item_cache.clear();
            self.refresh_items(cx);
            self.select_clip_by_id(drag.item_id, cx);
            return;
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use cbx_model::{ClipRowMeta, SmartSubtype};

    use super::*;

    fn row_clip(id: i64) -> RowEntry {
        RowEntry::Clip(Box::new(ClipRowMeta {
            id: ClipItemId(id),
            content_hash: format!("h-{id}"),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: format!("item-{id}"),
            alias: String::new(),
            ocr_text: String::new(),
            thumb_ref: None,
            source_app_name: None,
            is_pinned: false,
            pin_order: None,
            group_id: None,
            use_count: 1,
            byte_size: 6,
            meta_json: String::new(),
            created_at_ms: 0,
            updated_at_ms: 0,
            sync_uuid: String::new(),
            derived_text: None,
            has_native_formats: false,
            tags: Vec::new(),
            match_snippet: None,
        }))
    }

    #[test]
    fn resolve_paste_plain_mode_truth_table() {
        // Default off: Enter -> rich, Shift+Enter -> plain.
        assert!(!crate::runtime::AppRuntime::resolve_paste_plain_mode(
            false, false
        ));
        assert!(crate::runtime::AppRuntime::resolve_paste_plain_mode(
            false, true
        ));
        // Default on: Enter -> plain, Shift+Enter -> rich (inverted).
        assert!(crate::runtime::AppRuntime::resolve_paste_plain_mode(
            true, false
        ));
        assert!(!crate::runtime::AppRuntime::resolve_paste_plain_mode(
            true, true
        ));
    }

    #[test]
    fn clip_row_activation_requires_matching_pressed_and_released_item_id() {
        let a = ClipItemId(10);
        let b = ClipItemId(11);
        assert!(should_activate_pressed_clip(Some(a), a));
        assert!(!should_activate_pressed_clip(Some(a), b));
        assert!(!should_activate_pressed_clip(None, a));
    }

    #[test]
    fn multi_selection_toggle_range_and_merge_paste_order() {
        let rows = vec![row_clip(1), row_clip(2), row_clip(3), row_clip(4)];
        let mut sel = MultiSelection::new();
        assert!(sel.is_empty());
        assert!(!sel.has_selection());

        // Secondary-modifier click preserves selection order.
        sel.toggle(ClipItemId(3), 2);
        assert_eq!(sel.len(), 1);
        assert!(sel.has_selection());

        sel.toggle(ClipItemId(1), 0);
        assert_eq!(sel.len(), 2);
        assert!(sel.has_selection());
        assert_eq!(sel.ordered_ids(), &[ClipItemId(3), ClipItemId(1)]);

        // Toggling an existing ID removes it.
        sel.toggle(ClipItemId(3), 2);
        assert_eq!(sel.ordered_ids(), &[ClipItemId(1)]);
        assert!(sel.has_selection());

        // Shift+Arrow range selection from anchor 1 to 3 selects rows 1..=3.
        sel.clear();
        sel.select_range(&rows, 1, 3);
        assert_eq!(
            sel.ordered_ids(),
            &[ClipItemId(2), ClipItemId(3), ClipItemId(4)]
        );
        assert!(sel.has_selection());

        // Retaining against a filtered list drops vanished rows cleanly.
        let filtered = vec![row_clip(2), row_clip(4)];
        sel.retain_in_rows(&filtered);
        assert_eq!(sel.ordered_ids(), &[ClipItemId(2), ClipItemId(4)]);

        // Merge paste joins non-empty items cleanly by newline or space.
        let parts = vec!["alpha".to_owned(), String::new(), "beta".to_owned()];
        assert_eq!(merge_clip_texts(&parts, "\n"), "alpha\nbeta");
        assert_eq!(merge_clip_texts(&parts, " "), "alpha beta");
    }

    #[test]
    fn counterexample_select_all_unprotected_skips_pinned_and_favorited_while_manual_toggle_allows_them()
     {
        let mut fav = match row_clip(10) {
            RowEntry::Clip(c) => c,
            RowEntry::Vault(_) => unreachable!(),
        };
        fav.is_pinned = true;
        let mut top_pin = match row_clip(20) {
            RowEntry::Clip(c) => c,
            RowEntry::Vault(_) => unreachable!(),
        };
        top_pin.pin_order = Some(0);
        let rows = vec![
            RowEntry::Clip(top_pin),
            row_clip(21),
            RowEntry::Clip(fav),
            row_clip(22),
        ];

        assert_eq!(MultiSelection::count_unprotected_clips(&rows), 2);

        let mut sel = MultiSelection::new();
        assert_eq!(sel.toggle_all_unprotected(&rows), 2);
        assert!(sel.are_all_unprotected_selected(&rows));
        assert_eq!(sel.ordered_ids(), &[ClipItemId(21), ClipItemId(22)]);
        assert!(!sel.contains(ClipItemId(10)));
        assert!(!sel.contains(ClipItemId(20)));

        // Manual click on a favorited or top-pinned row is still permitted when explicitly chosen.
        sel.toggle(ClipItemId(10), 2);
        assert!(sel.contains(ClipItemId(10)));
        assert_eq!(sel.len(), 3);

        // Toggling `Select All` again when all unprotected clips are already checked clears all.
        assert_eq!(sel.toggle_all_unprotected(&rows), 0);
        assert!(sel.is_empty());
    }

    #[test]
    fn property_extend_click_range_preserves_uniqueness_and_spans_both_directions() {
        let rows: Vec<RowEntry> = (1..=8).map(row_clip).collect();
        for anchor in 0..rows.len() {
            for target in 0..rows.len() {
                let mut sel = MultiSelection::new();
                sel.toggle(ClipItemId((anchor + 1) as i64), anchor);
                sel.extend_click_range(&rows, None, target);
                let expected_len = anchor.abs_diff(target) + 1;
                assert_eq!(sel.len(), expected_len);
                assert_eq!(sel.ordered_ids().len(), expected_len);
                let (lo, hi) = if anchor <= target {
                    (anchor, target)
                } else {
                    (target, anchor)
                };
                for ix in lo..=hi {
                    assert!(sel.contains(ClipItemId((ix + 1) as i64)));
                }
            }
        }
    }

    #[test]
    fn native_drag_badge_maps_types_languages_and_active_theme_colors() {
        let dark = ThemePalette::from_theme_id(cbx_model::ThemeId::ZedOneDark);
        let light = ThemePalette::from_theme_id(cbx_model::ThemeId::MinimalLight);

        let cases = [
            (ClipKind::Image, SmartSubtype::Plain, None, "", "IMG"),
            (ClipKind::Files, SmartSubtype::Plain, None, "", "FIL"),
            (
                ClipKind::Text,
                SmartSubtype::Url,
                None,
                "https://example.com",
                "URL",
            ),
            (ClipKind::Text, SmartSubtype::Color, None, "#1E293B", "HEX"),
            (ClipKind::Text, SmartSubtype::Json, None, "{}", "JSN"),
            (
                ClipKind::Text,
                SmartSubtype::Code,
                Some("rust"),
                "fn main() {}",
                "RS",
            ),
            (
                ClipKind::Text,
                SmartSubtype::Code,
                Some("SQL"),
                "SELECT 1;",
                "SQL",
            ),
            (ClipKind::Text, SmartSubtype::Plain, None, "hello", "TXT"),
            (ClipKind::RichText, SmartSubtype::Plain, None, "rich", "RTF"),
        ];

        for (kind, subtype, lang, preview, expected_label) in cases {
            let dark_badge = build_native_drag_badge(kind, subtype, lang, preview, "", &dark);
            let light_badge = build_native_drag_badge(kind, subtype, lang, preview, "", &light);
            assert_eq!(dark_badge.label, expected_label);
            assert_eq!(light_badge.label, expected_label);
            assert!((2..=3).contains(&dark_badge.label.len()));
            assert!(
                dark_badge
                    .label
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '#')
            );
            assert_ne!(dark_badge.bg_rgb, dark_badge.fg_rgb);
            assert_ne!(light_badge.bg_rgb, light_badge.fg_rgb);
            if subtype != SmartSubtype::Color {
                assert_ne!(dark_badge.bg_rgb, light_badge.bg_rgb);
            } else {
                assert_eq!(dark_badge.bg_rgb, 0x1E293B);
                assert_eq!(dark_badge.fg_rgb, 0xFFFFFF);
            }
        }
    }

    #[test]
    fn draggable_file_path_filter_retains_unc_paths_without_blocking_disk_probe() {
        let filtered = filter_draggable_file_paths(vec![
            r"\\nas-offline\share\spec.pdf".to_owned(),
            r"C:\nonexistent_cbx_drag_test_998877\missing.pdf".to_owned(),
        ]);
        assert_eq!(
            filtered,
            vec![PathBuf::from(r"\\nas-offline\share\spec.pdf")]
        );
    }
}
