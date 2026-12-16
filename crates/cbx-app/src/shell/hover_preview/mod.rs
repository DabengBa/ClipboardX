//! Non-activating pooled hover preview popup view supporting click-to-select silent copying
//! and smooth mouse-wheel zoom scaling across every clipboard and vault card subtype.

mod smart_cards;
pub mod spec;
mod view;

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use cbx_model::{
    ClipItem, ClipItemId, ClipKind, ClipRowMeta, ClipboardPayload, HoverPopupPlacement,
    SmartSubtype,
};
use cbx_ui_primitives::{
    MotionSpec, ThemePalette, ThemeSignature, ease_out_expo_cubic, lerp_f32,
    reset_blind_drag_click_guard, sync_readonly_textarea,
};
use gpui_kit::component::input::TextareaState;
use gpui_kit::prelude::*;
use gpui_kit::{
    Context, Entity, Focusable, MouseButton, MouseDownEvent, Render, ScrollDelta, ScrollEvent,
    SharedString, Task, Window, div, px,
};

use crate::focus_driver::focus_raw_handle;
use crate::history::HoverPreviewContent;
use crate::history::preview::PreparedPreview;
use crate::image_registry::{CachedGpuImage, preview_gpu_bucket_for_physical_extent};
use crate::platform_bridge::{
    hover_popup_canvas_size, hover_popup_shadow_margin, uses_custom_hover_popup_shadow,
    uses_fixed_hover_popup_canvas,
};
use crate::runtime::AppRuntime;
use crate::shell::effect_executor::{
    schedule_hover_popup_activate, schedule_hover_popup_position,
    schedule_hover_popup_restore_main_focus,
};

use self::spec::extract_hover_selectable_text;
pub use self::spec::{
    HOVER_CARD_GAP, HOVER_CARD_RADIUS, HOVER_IMAGE_CARD_PADDING, HOVER_IMAGE_CARD_RADIUS,
    HOVER_IMAGE_INNER_RADIUS, HOVER_IMG_DEFAULT_HEIGHT, HOVER_IMG_MAX_HEIGHT, HOVER_IMG_MAX_WIDTH,
    HOVER_IMG_MIN_SIDE, HOVER_IMG_MIN_WIDTH, HOVER_POPUP_CANVAS_HEIGHT, HOVER_POPUP_CANVAS_WIDTH,
    HOVER_ZOOM_STEP_MAX, HOVER_ZOOM_STEP_MIN, HoverCardGeometry, HoverPreviewSpec,
    clamp_hover_zoom_steps, compute_hover_image_geometry, compute_spec_geometry,
    compute_spec_geometry_for_scale, compute_spec_geometry_with_zoom, effective_hover_ui_scale,
    hover_zoom_percent, hover_zoom_ui_scale,
};

/// Minimum cursor travel (physical pixels) required to release a post-wheel-zoom guard causally.
const HOVER_RESIZE_POINTER_DEADZONE_PX: f32 = 6.0;
/// Short fallback duration used only when global OS cursor coordinates are unavailable.
const HOVER_RESIZE_FALLBACK_GUARD: Duration = Duration::from_millis(180);

/// Returns whether a post-wheel-zoom pointer guard is still active for `cursor_pos` at `now`.
pub(crate) fn is_hover_resize_guard_active(
    guard: Option<(Option<(i32, i32)>, Instant)>,
    cursor_pos: Option<(i32, i32)>,
    now: Instant,
) -> bool {
    let Some((anchor, armed_at)) = guard else {
        return false;
    };
    if let (Some((ax, ay)), Some((cx, cy))) = (anchor, cursor_pos) {
        let dist = ((cx - ax) as f32).hypot((cy - ay) as f32);
        return dist < HOVER_RESIZE_POINTER_DEADZONE_PX;
    }
    now.saturating_duration_since(armed_at) < HOVER_RESIZE_FALLBACK_GUARD
}

/// Borderless smart hover preview window:
/// - Positioned without stealing OS foreground focus so scrubbing list rows keeps search typing active;
/// - Pre-activates on pointer entry while ClipboardX is foreground so drag-to-select highlights cleanly
///   and `Ctrl`/`Cmd+C` copies selected snippets silently without polluting clipboard history;
/// - Supports smooth mouse-wheel zoom in/out across all card types with middle-click / pill reset.
pub struct HoverPreviewPopupView {
    pub(super) runtime: Rc<AppRuntime>,
    pub(super) spec: HoverPreviewSpec,
    pub(super) selectable_text: Entity<TextareaState>,
    hover_op_gen: Rc<Cell<u64>>,
    cached_theme_sig: ThemeSignature,
    cached_palette: ThemePalette,
    entrance_started_at: Option<Instant>,
    pointer_inside: bool,
    pub(super) zoom_steps: i32,
    resize_pointer_guard: Option<(Option<(i32, i32)>, Instant)>,
    copied_feedback: Option<(SharedString, Instant)>,
    feedback_clear_task: Option<Task<()>>,
}

impl HoverPreviewPopupView {
    pub fn new(
        runtime: Rc<AppRuntime>,
        spec: HoverPreviewSpec,
        hover_op_gen: Rc<Cell<u64>>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let cfg = runtime.snapshot_config();
        let theme_sig = ThemeSignature::from_config(&cfg, window.appearance());
        let palette = ThemePalette::resolve_for_config(&cfg, window.appearance());
        let initial_text = extract_hover_selectable_text(&spec, cfg.mask_sensitive_preview);
        let selectable_text = cx.new(|cx| {
            TextareaState::new(window, cx)
                .soft_wrap(true)
                .default_value(initial_text)
        });
        // Pre-focus the read-only textarea inside this popup window (in-window logical focus only)
        // so the very first pointer drag selects text immediately.
        let text_focus = selectable_text.read(cx).focus_handle(cx);
        focus_raw_handle(&text_focus, window, cx);
        cx.notify();
        Self {
            runtime,
            spec,
            selectable_text,
            hover_op_gen,
            cached_theme_sig: theme_sig,
            cached_palette: palette,
            entrance_started_at: Some(Instant::now()),
            pointer_inside: false,
            zoom_steps: 0,
            resize_pointer_guard: None,
            copied_feedback: None,
            feedback_clear_task: None,
        }
    }

    pub fn current_zoom_steps(&self) -> i32 {
        self.zoom_steps
    }

    pub(super) fn effective_ui_scale(&self) -> f32 {
        let global_scale = self.runtime.snapshot_config().ui_scale_factor();
        effective_hover_ui_scale(global_scale, self.zoom_steps)
    }

    fn upgrade_hover_image_bucket_if_needed(&mut self, window: &Window) {
        let scale = window.scale_factor().max(0.5);
        let geom = self.spec.geometry;
        let desired_edge = preview_gpu_bucket_for_physical_extent(geom.card_w, geom.card_h, scale);
        if let HoverPreviewContent::Clip {
            item,
            image,
            image_orig_dims,
            ..
        } = &mut self.spec.content
            && item.summary.kind == cbx_model::ClipKind::Image
            && let Some(upgraded) = self
                .runtime
                .get_or_load_image_for_bucket(item.summary.id, desired_edge)
        {
            *image = Some(upgraded.image);
            if upgraded.orig_w > 0 && upgraded.orig_h > 0 {
                *image_orig_dims = (upgraded.orig_w, upgraded.orig_h);
            }
        }
    }

    pub fn update_spec(
        &mut self,
        mut spec: HoverPreviewSpec,
        animate_entrance: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let cfg = self.runtime.snapshot_config();
        let next_sig = ThemeSignature::from_config(&cfg, window.appearance());
        if next_sig != self.cached_theme_sig {
            self.cached_theme_sig = next_sig;
            self.cached_palette = ThemePalette::resolve_for_config(&cfg, window.appearance());
        }
        if animate_entrance {
            self.zoom_steps = 0;
        }
        spec.geometry =
            compute_spec_geometry_for_scale(&spec.content, cfg.ui_scale_factor(), self.zoom_steps);
        let next_text = extract_hover_selectable_text(&spec, cfg.mask_sensitive_preview);
        sync_readonly_textarea(&self.selectable_text, &next_text, window, cx);
        let text_focus = self.selectable_text.read(cx).focus_handle(cx);
        focus_raw_handle(&text_focus, window, cx);
        self.spec = spec;
        self.upgrade_hover_image_bucket_if_needed(window);
        self.resize_pointer_guard = None;
        self.copied_feedback = None;
        self.feedback_clear_task = None;
        if animate_entrance {
            self.entrance_started_at = Some(Instant::now());
        } else {
            self.entrance_started_at = None;
        }
        cx.notify();
    }

    pub fn set_opened_on_left(&mut self, on_left: bool, cx: &mut Context<'_, Self>) {
        if self.spec.opened_on_left != on_left {
            self.spec.opened_on_left = on_left;
            cx.notify();
        }
    }

    pub fn is_pointer_inside(&self) -> bool {
        self.pointer_inside || self.is_resize_guard_active()
    }

    /// Returns `true` while the cursor remains stationary after a scroll-wheel zoom resize so
    /// shrinking a card under an unmoved cursor never prematurely dismisses the popup, while
    /// deliberate cursor movement (`>= 6px`) releases the guard with zero delay.
    pub fn is_resize_guard_active(&self) -> bool {
        let cursor = self.runtime.platform.display.cursor_screen_pos();
        is_hover_resize_guard_active(self.resize_pointer_guard, cursor, Instant::now())
    }

    pub fn holds_vault_content(&self) -> bool {
        matches!(self.spec.content, HoverPreviewContent::Vault(_))
    }

    pub fn clear_pointer_inside(&mut self) {
        self.pointer_inside = false;
        self.zoom_steps = 0;
        self.resize_pointer_guard = None;
    }

    /// Scrubs all preview text, vault metadata, and GPU image references held by this pooled
    /// hover preview window when entering standby, locking the vault, or tearing down the popup,
    /// returning any detached [`CachedGpuImage`] so the caller can evict it from the window atlas.
    pub fn clear_for_standby_or_lock(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<CachedGpuImage> {
        self.pointer_inside = false;
        self.zoom_steps = 0;
        self.resize_pointer_guard = None;
        self.copied_feedback = None;
        self.feedback_clear_task = None;
        sync_readonly_textarea(&self.selectable_text, "", window, cx);
        let placeholder = empty_hover_preview_content();
        let previous = std::mem::replace(&mut self.spec.content, placeholder);
        cx.notify();
        match previous {
            HoverPreviewContent::Clip { image, .. } => image,
            HoverPreviewContent::Vault(_) => None,
        }
    }

    fn sync_popup_hitbox(&self, window: &Window, cx: &mut Context<'_, Self>) {
        let scale = window.scale_factor().max(0.5);
        let geom = self.spec.geometry;
        let (canvas_w, canvas_h) = hover_popup_canvas_size(
            geom.card_w,
            geom.card_h,
            HOVER_POPUP_CANVAS_WIDTH,
            HOVER_POPUP_CANVAS_HEIGHT,
        );
        let placement = HoverPopupPlacement {
            phys_canvas_w: (canvas_w * scale).round() as i32,
            phys_canvas_h: (canvas_h * scale).round() as i32,
            phys_card_w: (geom.card_w * scale).round() as i32,
            phys_card_h: (geom.card_h * scale).round() as i32,
            phys_card_radius: (geom.card_radius * scale).round() as i32,
            phys_shadow_margin: (hover_popup_shadow_margin() * scale).round() as i32,
            phys_row_center_y: self.spec.anchor_row_center_y,
            gap_phys: (HOVER_CARD_GAP * scale).round() as i32,
        };
        schedule_hover_popup_position(&self.hover_op_gen, placement, cx);
    }

    pub(super) fn reset_zoom(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.zoom_steps != 0 {
            self.zoom_steps = 0;
            let cursor = self.runtime.platform.display.cursor_screen_pos();
            self.resize_pointer_guard = Some((cursor, Instant::now()));
            let global_scale = self.runtime.snapshot_config().ui_scale_factor();
            self.spec.geometry =
                compute_spec_geometry_for_scale(&self.spec.content, global_scale, 0);
            self.sync_popup_hitbox(window, cx);
            cx.notify();
        }
    }

    fn handle_scroll_wheel(
        &mut self,
        ev: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if ev.modifiers.shift {
            // Allow `Shift + wheel` to scroll long inner text/file lists without changing card zoom.
            return;
        }
        let dy = match ev.delta {
            ScrollDelta::Lines(p) => p.y,
            ScrollDelta::Pixels(p) => f32::from(p.y) / 36.0,
        };
        if dy.abs() < 0.01 {
            return;
        }
        cx.stop_propagation();
        let delta_step = if dy > 0.0 { 1 } else { -1 };
        let next_steps = clamp_hover_zoom_steps(self.zoom_steps + delta_step);
        if next_steps != self.zoom_steps {
            self.zoom_steps = next_steps;
            let cursor = self.runtime.platform.display.cursor_screen_pos();
            self.resize_pointer_guard = Some((cursor, Instant::now()));
            let global_scale = self.runtime.snapshot_config().ui_scale_factor();
            self.spec.geometry =
                compute_spec_geometry_for_scale(&self.spec.content, global_scale, next_steps);
            self.upgrade_hover_image_bucket_if_needed(window);
            self.sync_popup_hitbox(window, cx);
            cx.notify();
        }
    }

    pub(super) fn copy_text_with_feedback(
        &mut self,
        key: impl Into<SharedString>,
        text: String,
        cx: &mut Context<'_, Self>,
    ) {
        let payload = ClipboardPayload::Text { plain: text };
        let _ = self.runtime.write_clipboard_with_copy_cue(&payload);
        let key_shared: SharedString = key.into();
        self.copied_feedback = Some((key_shared, Instant::now()));
        cx.notify();

        self.feedback_clear_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1550))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view
                    .copied_feedback
                    .as_ref()
                    .is_some_and(|(_, at)| at.elapsed() >= Duration::from_millis(1500))
                {
                    view.copied_feedback = None;
                    cx.notify();
                }
            });
        }));
    }

    fn active_copied_key(&mut self) -> Option<SharedString> {
        if let Some((key, at)) = &self.copied_feedback {
            if at.elapsed() < Duration::from_millis(1500) {
                return Some(key.clone());
            }
            self.copied_feedback = None;
        }
        None
    }
}

impl Render for HoverPreviewPopupView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let palette = self.cached_palette.clone();
        let geom = self.spec.geometry;
        let copied_key = self.active_copied_key();

        let p = if let Some(started_at) = self.entrance_started_at {
            let raw = (started_at.elapsed().as_secs_f32() * 1000.0
                / MotionSpec::IMAGE_HOVER_ENTER_MS)
                .clamp(0.0, 1.0);
            if raw < 1.0 {
                window.request_animation_frame();
                ease_out_expo_cubic(raw)
            } else {
                self.entrance_started_at = None;
                1.0
            }
        } else {
            1.0
        };

        let fixed_canvas = uses_fixed_hover_popup_canvas();
        let custom_shadow = uses_custom_hover_popup_shadow();
        let on_left = self.spec.opened_on_left;
        let slide_from = if on_left {
            MotionSpec::IMAGE_HOVER_SLIDE_X
        } else {
            -MotionSpec::IMAGE_HOVER_SLIDE_X
        };
        // Offset horizontally only inside a fixed oversized canvas so card-fitted windows never
        // clip card edges or shadows against tight outer bounds.
        let slide_x = if fixed_canvas {
            lerp_f32(slide_from, 0.0, p)
        } else {
            0.0
        };
        let cur_opacity = lerp_f32(0.72, 1.0, p);
        let interior = self.render_card_interior(copied_key.as_deref(), &palette, cx);

        div()
            .id("hover-preview-host")
            .size_full()
            .p(px(hover_popup_shadow_margin()))
            .bg(gpui_kit::transparent_black())
            .on_mouse_down(MouseButton::Left, |_, _, _| {
                reset_blind_drag_click_guard();
            })
            .flex()
            .items_center()
            .when(on_left, |d| d.justify_end())
            .when(!on_left, |d| d.justify_start())
            .child(
                div()
                    .id("hover-preview-card")
                    .on_scroll(cx.listener(Self::handle_scroll_wheel))
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(|this, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.reset_zoom(window, cx);
                        }),
                    )
                    .on_hover(cx.listener(|this, hovered, window, cx| {
                        let platform = &this.runtime.platform;
                        if *hovered {
                            if !window.is_window_active()
                                && platform.window_focus.is_own_process_foreground()
                            {
                                schedule_hover_popup_activate(&this.hover_op_gen, cx);
                            }
                            let text_focus = this.selectable_text.read(cx).focus_handle(cx);
                            if !text_focus.is_focused(window) {
                                focus_raw_handle(&text_focus, window, cx);
                            }
                        } else if !platform.input.is_left_mouse_button_down()
                            && platform.window_focus.is_cursor_over_main_window() == Some(true)
                        {
                            schedule_hover_popup_restore_main_focus(&this.hover_op_gen, cx);
                        }
                        if this.pointer_inside != *hovered {
                            this.pointer_inside = *hovered;
                            if *hovered {
                                this.resize_pointer_guard = None;
                            }
                            cx.notify();
                        }
                    }))
                    .relative()
                    .left(px(slide_x))
                    .w(px(geom.card_w))
                    .h(px(geom.card_h))
                    .opacity(cur_opacity)
                    .rounded(px(geom.card_radius))
                    .bg(palette.bg_window)
                    .when(custom_shadow, |d| d.shadow(palette.popover_shadows()))
                    .child(
                        div()
                            .size_full()
                            .rounded(px(geom.card_radius))
                            .overflow_hidden()
                            .child(interior),
                    ),
            )
    }
}

fn empty_hover_preview_content() -> HoverPreviewContent {
    let item = ClipItem {
        summary: ClipRowMeta {
            id: ClipItemId(0),
            content_hash: String::new(),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: String::new(),
            alias: String::new(),
            ocr_text: String::new(),
            thumb_ref: None,
            source_app_name: None,
            is_pinned: false,
            pin_order: None,
            group_id: None,
            use_count: 0,
            byte_size: 0,
            meta_json: "{}".to_owned(),
            created_at_ms: 0,
            updated_at_ms: 0,
            sync_uuid: String::new(),
            derived_text: None,
            has_native_formats: false,
            tags: Vec::new(),
            match_snippet: None,
        },
        full_text: String::new(),
        payload_inline: None,
        blob_ref: None,
        formats: Vec::new(),
    };
    let prepared = PreparedPreview::from_item(&item);
    HoverPreviewContent::Clip {
        item: Rc::new(item),
        prepared: Rc::new(prepared),
        image: None,
        image_orig_dims: (0, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_empty_hover_preview_content_holds_no_text_or_image() {
        let content = empty_hover_preview_content();
        match content {
            HoverPreviewContent::Clip {
                item,
                image,
                image_orig_dims,
                ..
            } => {
                assert!(item.full_text.is_empty());
                assert!(item.summary.preview_text.is_empty());
                assert!(item.summary.ocr_text.is_empty());
                assert!(image.is_none());
                assert_eq!(image_orig_dims, (0, 0));
            }
            HoverPreviewContent::Vault(_) => panic!("placeholder must not hold vault metadata"),
        }
    }

    #[test]
    fn counterexample_hover_resize_guard_releases_immediately_on_6px_move_and_protects_stationary()
    {
        let t0 = Instant::now();
        let guard = Some((Some((300, 300)), t0));
        // Stationary cursor remains protected even long after wheel zoom.
        assert!(is_hover_resize_guard_active(
            guard,
            Some((302, 303)),
            t0 + Duration::from_secs(3)
        ));
        // Deliberate movement >= 6px unlocks with zero wait.
        assert!(!is_hover_resize_guard_active(guard, Some((306, 300)), t0));
        // Missing global coordinates fall back cleanly to short 180ms grace.
        let fallback = Some((None, t0));
        assert!(is_hover_resize_guard_active(
            fallback,
            None,
            t0 + Duration::from_millis(120)
        ));
        assert!(!is_hover_resize_guard_active(
            fallback,
            None,
            t0 + Duration::from_millis(180)
        ));
    }
}
