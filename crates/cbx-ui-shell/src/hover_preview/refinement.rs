//! A slim popup owns the active fit texture until retarget or hide.
use super::*;
use cbx_ui_core::image_decode::FitPreview;
impl HoverPreviewPopupView {
    #[cfg(test)]
    pub(crate) fn test_texture_width(&self) -> Option<i32> {
        match &self.spec.content {
            HoverPreviewContent::Clip {
                image: Some(CachedGpuImage::Render(img)),
                ..
            } => Some(img.size(0).width.0),
            _ => None,
        }
    }

    pub(super) fn refine_visible_image(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(query) = &self.image_query else {
            return;
        };
        let HoverPreviewContent::Clip {
            item,
            image,
            image_orig_dims,
            ..
        } = &mut self.spec.content
        else {
            return;
        };
        let embedded_ready =
            self.pending_thumbnail.is_some() && item.summary.subtype == SmartSubtype::Base64;
        if let Some(next) = self.pending_thumbnail.take()
            && let Some(previous) = image.replace(next)
        {
            release_gpu_image(previous, Some(window), cx);
        }
        if self.refinement.is_some() {
            if embedded_ready {
                self.spec.geometry = compute_spec_geometry_for_scale(
                    &self.spec.content,
                    self.port.snapshot_config().ui_scale_factor(),
                    self.zoom_steps,
                );
                self.sync_popup_hitbox(window, cx);
            }
            return;
        }
        if cbx_ui_history::preview_cache::is_embedded_image_preview(item) {
            self.refinement = Some(FitPreview::schedule_embedded(
                &item.summary,
                query.clone(),
                cx,
                |text| {
                    cbx_ui_history::preview_cache::load_data_uri_image(
                        text,
                        cbx_ui_core::image_registry::PREVIEW_FIT_MAX_EDGE,
                    )
                    .map(|(image, _, _)| image)
                },
                |view, image| view.pending_thumbnail = Some(image),
            ));
            return;
        }
        self.refinement = FitPreview::schedule(
            &item.summary,
            *image_orig_dims,
            query.clone(),
            None,
            cx,
            |view, next| {
                view.pending_thumbnail = Some(next.image);
            },
        );
    }
}
