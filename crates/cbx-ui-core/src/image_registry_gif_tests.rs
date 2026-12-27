use super::*;

#[gpui_kit::test]
fn encoded_release_cancels_pending_decode_and_preserves_gif_frames(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::prelude::*;
    use gpui_kit::{Render, VisualTestContext, div, img, px, size};
    use image::codecs::gif::GifEncoder;

    struct Surface(Option<CachedGpuImage>);
    impl Render for Surface {
        fn render(
            &mut self,
            _: &mut gpui_kit::Window,
            _: &mut gpui_kit::Context<'_, Self>,
        ) -> impl gpui_kit::IntoElement {
            div().children(self.0.clone().map(|image| img(image.into_image_source())))
        }
    }

    let mut bytes = Vec::new();
    GifEncoder::new(&mut bytes)
        .encode_frames(
            [0, 255]
                .map(|red| Frame::new(RgbaImage::from_pixel(1, 1, image::Rgba([red, 0, 0, 255])))),
        )
        .expect("encode GIF fixture");
    let image = CachedGpuImage::from_encoded_bytes(ImageFormat::Gif, bytes);
    let CachedGpuImage::Encoded(encoded) = &image else {
        panic!("expected encoded fixture");
    };
    let window = cx.open_window(size(px(100.), px(100.)), |_, _| Surface(None));
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.update(|window, cx| {
        release_gpu_image(image.clone(), Some(window), cx);
        assert!(!encoded.image.is_asset_cached(cx));
    });
    window
        .update(cx, |surface, _, cx| {
            surface.0 = Some(image.clone());
            cx.notify();
        })
        .expect("window remains open");
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(encoded.image.is_asset_cached(cx));
    });
    window
        .update(cx, |surface, window, cx| {
            surface.0 = None;
            cx.notify();
            release_gpu_image(image.clone(), Some(window), cx);
            assert!(!encoded.image.is_asset_cached(cx));
        })
        .expect("window remains open");
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(!encoded.image.is_asset_cached(cx));
        assert!(encoded.rendered().is_none());
    });
    let second = cx.open_window(size(px(100.), px(100.)), |_, _| {
        Surface(Some(image.clone()))
    });
    let first: gpui_kit::AnyWindowHandle = window.into();
    let mut second_vcx = VisualTestContext::from_window(second.into(), cx);
    second_vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(encoded.image.is_asset_cached(cx));
        assert!(encoded.rendered().is_none());
        first
            .update(cx, |_, retiring, cx| {
                release_gpu_image(image.clone(), Some(retiring), cx);
                assert!(
                    encoded.image.is_asset_cached(cx),
                    "a peer still awaits this decode"
                );
            })
            .expect("first window remains open");
    });
    second_vcx.run_until_parked();
    assert!(
        encoded.rendered().is_some(),
        "the peer's existing decode publishes on redraw"
    );
    window
        .update(cx, |surface, _, cx| {
            surface.0 = Some(image.clone());
            cx.notify();
        })
        .expect("window remains open");
    vcx.run_until_parked();
    let rendered = vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let gif = encoded.rendered().expect("decoded GIF");
        assert_eq!(gif.frame_count(), 2);
        release_gpu_image(image.clone(), Some(window), cx);
        assert!(!encoded.image.is_asset_cached(cx));
        Arc::downgrade(&gif)
    });
    second_vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!encoded.image.is_asset_cached(cx));
        assert!(std::sync::Weak::ptr_eq(
            &rendered,
            &Arc::downgrade(&encoded.rendered().expect("second window shares GIF"),)
        ));
    });
    for handle in [window, second] {
        handle
            .update(cx, |surface, _, cx| {
                surface.0 = None;
                cx.notify();
            })
            .expect("window remains open");
    }
    drop(image);
    vcx.run_until_parked();
    assert!(rendered.upgrade().is_none());
}
