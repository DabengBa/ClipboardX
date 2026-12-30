//! Keep one stable font namespace without loading DirectWrite during tray-only startup.

use super::DirectWriteTextSystem;
use anyhow::{Context as _, Result};
use gpui::*;
use gpui_util::ResultExt as _;
use parking_lot::Mutex;
use std::{borrow::Cow, sync::OnceLock};

#[derive(Default)]
pub(crate) struct DeferredDirectWrite {
    backend: OnceLock<DirectWriteTextSystem>,
    initialization: Mutex<()>,
}

impl DeferredDirectWrite {
    pub(crate) fn ensure_ready(&self) -> Result<&DirectWriteTextSystem> {
        if let Some(backend) = self.backend.get() {
            return Ok(backend);
        }
        let _guard = self.initialization.lock();
        if let Some(backend) = self.backend.get() {
            return Ok(backend);
        }
        // Publish only after successful construction so a later open can retry.
        let backend = DirectWriteTextSystem::new()?;
        Ok(self.backend.get_or_init(|| backend))
    }

    pub(crate) fn release_layout_buffers(&self) {
        if let Some(backend) = self.backend.get() {
            backend.release_layout_buffers();
        }
    }

    fn initialized(&self) -> Result<&DirectWriteTextSystem> {
        self.backend
            .get()
            .context("No DirectWrite font has been selected")
    }
}

impl PlatformTextSystem for DeferredDirectWrite {
    fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
        if fonts.is_empty() {
            return Ok(());
        }
        self.ensure_ready()?.add_fonts(fonts)
    }

    fn all_font_names(&self) -> Vec<String> {
        self.ensure_ready()
            .log_err()
            .map_or_else(Vec::new, |backend| backend.all_font_names())
    }

    fn font_id(&self, font: &Font) -> Result<FontId> {
        self.ensure_ready()?.font_id(font)
    }

    fn font_metrics(&self, font_id: FontId) -> FontMetrics {
        // Real font IDs are issued only after successful initialization.
        match self.backend.get() {
            Some(backend) => backend.font_metrics(font_id),
            None => NoopTextSystem::new().font_metrics(font_id),
        }
    }

    fn typographic_bounds(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Bounds<f32>> {
        self.initialized()?.typographic_bounds(font_id, glyph_id)
    }

    fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Size<f32>> {
        self.initialized()?.advance(font_id, glyph_id)
    }

    fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
        self.backend.get()?.glyph_for_char(font_id, ch)
    }

    fn glyph_raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
        self.initialized()?.glyph_raster_bounds(params)
    }

    fn rasterize_glyph(
        &self,
        params: &RenderGlyphParams,
        bounds: Bounds<DevicePixels>,
    ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
        self.initialized()?.rasterize_glyph(params, bounds)
    }

    fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
        match self.ensure_ready().log_err() {
            Some(backend) => backend.layout_line(text, font_size, runs),
            None => LineLayout {
                font_size,
                ..Default::default()
            },
        }
    }

    fn recommended_rendering_mode(&self, font_id: FontId, font_size: Pixels) -> TextRenderingMode {
        self.backend
            .get()
            .map_or(TextRenderingMode::Grayscale, |backend| {
                backend.recommended_rendering_mode(font_id, font_size)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::DeferredDirectWrite;
    use anyhow::Result;
    use gpui::{Font, FontRun, PlatformTextSystem, px};

    #[test]
    fn idle_cleanup_is_lazy_and_reopening_preserves_multilingual_layout() -> Result<()> {
        let fonts = DeferredDirectWrite::default();
        fonts.release_layout_buffers();
        fonts.add_fonts(Vec::new())?;
        assert!(fonts.backend.get().is_none());
        let font = Font {
            family: "Segoe UI".into(),
            ..Default::default()
        };
        let font_id = fonts.font_id(&font)?;
        let text = "abc\t\u{4e2d}\u{6587} e\u{301}";
        let runs = [FontRun {
            font_id,
            len: text.len(),
        }];
        let first = fonts.layout_line(text, px(14.0), &runs);
        assert!(first.width > px(0.0));
        fonts.release_layout_buffers();
        assert_eq!(font_id, fonts.font_id(&font)?);
        assert_eq!(first.width, fonts.layout_line(text, px(14.0), &runs).width);
        Ok(())
    }
}
