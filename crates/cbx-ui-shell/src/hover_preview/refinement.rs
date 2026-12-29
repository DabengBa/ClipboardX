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
        if let Some(next) = self.pending_thumbnail.take()
            && let Some(previous) = image.replace(next)
        {
            release_gpu_image(previous, Some(window), cx);
        }
        if self.refinement.is_some() {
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
