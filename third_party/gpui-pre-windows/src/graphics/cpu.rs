//! Per-window software presentation with an opt-in D3D11 session.
use crate::direct_write::FontRenderingParams;
use anyhow::{Context, Result, ensure};
use gpui::{DevicePixels, GpuSpecs, PlatformAtlas, Scene, Size, WindowBackgroundAppearance};
#[cfg(feature = "d3d11")]
use gpui_d3d11::{D3D11Renderer, D3D11Session};
use std::sync::Arc;
use swrast::{CpuAtlas, SceneRasterizer};
use windows::Win32::{Foundation::*, Graphics::Gdi::*, UI::WindowsAndMessaging::*};

#[derive(Clone)]
pub(crate) enum GraphicsSession {
    #[cfg(feature = "d3d11")]
    Gpu(D3D11Session),
    Cpu,
}
impl GraphicsSession {
    pub(crate) fn new(_disable: bool) -> Result<Self> {
        #[cfg(feature = "d3d11")]
        if gpui::requested_gpu().unwrap_or_else(|| {
            std::env::var("GPUI_WINDOWS_RENDERER")
                .is_ok_and(|v| v.trim().eq_ignore_ascii_case("d3d11"))
        }) {
            match D3D11Session::new(_disable) {
                Ok(session) => return Ok(Self::Gpu(session)),
                Err(error) => {
                    gpui::reject_gpu();
                    log::warn!("D3D11 unavailable, using software rendering: {error}");
                }
            }
        }
        Ok(Self::Cpu)
    }
    pub(crate) fn is_cpu(&self) -> bool {
        matches!(self, Self::Cpu)
    }
    pub(crate) fn uses_direct_composition(&self) -> bool {
        match self {
            Self::Cpu => false,
            #[cfg(feature = "d3d11")]
            Self::Gpu(session) => session.uses_direct_composition(),
        }
    }
    #[cfg(feature = "d3d11")]
    pub(crate) fn same_session(&self, other: &Self) -> bool {
        matches!((self, other), (Self::Gpu(a), Self::Gpu(b)) if a.same_session(b))
    }
    pub(crate) fn device_monitor(
        &self,
        _callback: impl Fn(&Self) + Send + 'static,
    ) -> Box<dyn FnMut() -> Result<()> + Send> {
        match self {
            Self::Cpu => Box::new(|| Ok(())),
            #[cfg(feature = "d3d11")]
            Self::Gpu(g) => {
                Box::new(g.device_monitor(move |next| _callback(&Self::Gpu(next.clone()))))
            }
        }
    }
    #[cfg(feature = "d3d11")]
    pub(crate) fn recover_renderer(&self, r: &mut GraphicsRenderer) -> Result<()> {
        match (self, &mut r.backend) {
            (Self::Gpu(g), Backend::Gpu(x)) => g.recover_renderer(x),
            _ => anyhow::bail!("unexpected renderer recovery"),
        }
    }
    pub(crate) fn create_renderer(
        &self,
        hwnd: HWND,
        font: &FontRenderingParams,
    ) -> Result<GraphicsRenderer> {
        let backend = match self {
            #[cfg(feature = "d3d11")]
            Self::Gpu(g) => Backend::Gpu(Box::new(g.create_renderer(hwnd, font.into())?)),
            Self::Cpu => {
                let mut raster = SceneRasterizer::new();
                raster.set_subpixel_layout(font.is_bgr);
                Backend::Cpu(Box::new(Cpu {
                    hwnd,
                    atlas: Arc::new(CpuAtlas::new()),
                    raster,
                    surface: None,
                }))
            }
        };
        Ok(GraphicsRenderer { backend })
    }
}

struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    size: SIZE,
    count: usize,
    viewport: (usize, usize, usize, usize),
}
impl Surface {
    fn new(w: i32, h: i32) -> Result<Self> {
        ensure!(w > 0 && h > 0 && w <= 16384 && h <= 16384, "invalid size");
        let size = SIZE { cx: w, cy: h };
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: A top-down 32-bit DIB owns exactly w*h aligned pixels, selected into one private DC.
        unsafe {
            let dc = CreateCompatibleDC(None);
            ensure!(!dc.is_invalid(), "memory DC");
            let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            {
                Ok(b) => b,
                Err(e) => {
                    let _ = DeleteDC(dc);
                    return Err(e.into());
                }
            };
            let old = SelectObject(dc, bitmap.into());
            if old.is_invalid() || bits.is_null() {
                let _ = DeleteDC(dc);
                let _ = DeleteObject(bitmap.into());
                anyhow::bail!("DIB selection");
            }
            std::ptr::write_bytes(bits.cast::<u32>(), 0, w as usize * h as usize);
            Ok(Self {
                dc,
                bitmap,
                old,
                bits: bits.cast(),
                count: w as usize * h as usize,
                viewport: (0, 0, 0, 0),
                size,
            })
        }
    }
    fn pixels(&mut self) -> &mut [u32] {
        // SAFETY: The DC is thread-local, prior GDI use completed, and the exclusive borrow bounds the slice.
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.count) }
    }
}
impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: Restore the previous bitmap before disposing the owned bitmap and DC.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}
struct Cpu {
    hwnd: HWND,
    atlas: Arc<CpuAtlas>,
    raster: SceneRasterizer,
    surface: Option<Surface>,
}
impl Cpu {
    fn rasterize(&mut self, scene: &Scene, bg: WindowBackgroundAppearance) -> Result<&mut Surface> {
        let mut r = RECT::default();
        // SAFETY: The renderer belongs to the live window and r is writable.
        unsafe {
            GetWindowRect(self.hwnd, &mut r)?;
        }
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if self
            .surface
            .as_ref()
            .is_none_or(|s| s.size.cx != w || s.size.cy != h)
        {
            self.surface = Some(Surface::new(w, h)?);
            self.raster.reset_frame_cache();
        }
        let s = self.surface.as_mut().context("missing DIB")?;
        let mut client = RECT::default();
        let mut point = POINT::default();
        // SAFETY: Both output buffers are local to this call and the HWND belongs to this renderer.
        unsafe {
            GetClientRect(self.hwnd, &mut client)?;
            ensure!(
                ClientToScreen(self.hwnd, &mut point).as_bool(),
                "missing client origin"
            );
        }
        let (left, top) = (point.x - r.left, point.y - r.top);
        let (cw, ch) = (client.right, client.bottom);
        ensure!(
            cw > 0 && ch > 0 && left >= 0 && top >= 0 && left <= w - cw && top <= h - ch,
            "invalid client viewport"
        );
        let bounds = (left as usize, top as usize, cw as usize, ch as usize);
        if s.viewport != bounds {
            // A fresh DIB is already zeroed. Only a moved viewport can leave stale borders.
            if s.viewport.2 != 0 {
                s.pixels().fill(0);
            }
            s.viewport = bounds;
            self.raster.reset_frame_cache();
        }
        let size = Size {
            width: DevicePixels(cw),
            height: DevicePixels(ch),
        };
        let transparent = !matches!(bg, WindowBackgroundAppearance::Opaque);
        let diff = self
            .raster
            .plan_scene_diff(scene, &self.atlas, size, transparent);
        let stride = w as usize;
        let offset = top as usize * stride + left as usize;
        let pixels = &mut s.pixels()[offset..];
        match diff {
            swrast::SceneDiff::Unchanged => {}
            swrast::SceneDiff::Partial(dirty) => self.raster.draw_scene_strided_in_rect(
                scene,
                &self.atlas,
                swrast::StridedTarget {
                    pixels,
                    size,
                    stride_pixels: stride,
                },
                transparent,
                dirty,
            ),
            swrast::SceneDiff::Full => self.raster.draw_scene_strided(
                scene,
                &self.atlas,
                pixels,
                size,
                stride,
                transparent,
            ),
        }
        Ok(s)
    }
    fn draw(&mut self, scene: &Scene, bg: WindowBackgroundAppearance) -> Result<()> {
        let hwnd = self.hwnd;
        let s = self.rasterize(scene, bg)?;
        let blend = BLENDFUNCTION {
            BlendOp: 0,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: 1,
        };
        // SAFETY: The source is the selected premultiplied DIB and all parameters outlive the call.
        unsafe {
            let presented = UpdateLayeredWindow(
                hwnd,
                None,
                None,
                Some(&s.size),
                Some(s.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            ensure!(GdiFlush().as_bool(), "GDI flush");
            presented?;
        }
        self.raster.commit_planned_frame();
        Ok(())
    }
}
enum Backend {
    #[cfg(feature = "d3d11")]
    Gpu(Box<D3D11Renderer>),
    Cpu(Box<Cpu>),
}
pub(crate) struct GraphicsRenderer {
    backend: Backend,
}
impl GraphicsRenderer {
    pub(crate) fn resize(&mut self, _size: Size<DevicePixels>) {
        #[cfg(feature = "d3d11")]
        if let Backend::Gpu(r) = &mut self.backend {
            r.resize(_size)
        }
    }
    pub(crate) fn mark_drawable(&mut self) {
        #[cfg(feature = "d3d11")]
        if let Backend::Gpu(r) = &mut self.backend {
            r.mark_drawable()
        }
    }
    pub(crate) fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        match &self.backend {
            #[cfg(feature = "d3d11")]
            Backend::Gpu(r) => r.sprite_atlas(),
            Backend::Cpu(r) => r.atlas.clone(),
        }
    }
    pub(crate) fn gpu_specs(&self) -> Result<GpuSpecs> {
        match &self.backend {
            #[cfg(feature = "d3d11")]
            Backend::Gpu(r) => r.gpu_specs(),
            Backend::Cpu(_) => Ok(GpuSpecs {
                is_software_emulated: true,
                device_name: "CPU".into(),
                driver_name: "GDI".into(),
                driver_info: "swrast".into(),
            }),
        }
    }
    #[cfg(feature = "test-support")]
    pub(crate) fn render_to_image(
        &mut self,
        scene: &Scene,
        bg: WindowBackgroundAppearance,
    ) -> Result<image::RgbaImage> {
        match &mut self.backend {
            #[cfg(feature = "d3d11")]
            Backend::Gpu(r) => r.render_to_image(scene, bg),
            Backend::Cpu(r) => {
                let s = r.rasterize(scene, bg)?;
                let (x, y, w, h) = s.viewport;
                let stride = s.size.cx as usize;
                let bytes = s
                    .pixels()
                    .chunks(stride)
                    .skip(y)
                    .take(h)
                    .flat_map(|row| row[x..x + w].iter())
                    .flat_map(|p| {
                        let [b, g, r, a] = p.to_le_bytes();
                        [r, g, b, a]
                    })
                    .collect();
                image::RgbaImage::from_raw(w as u32, h as u32, bytes).context("bad pixels")
            }
        }
    }
    pub(crate) fn draw(&mut self, scene: &Scene, bg: WindowBackgroundAppearance) -> Result<()> {
        match &mut self.backend {
            #[cfg(feature = "d3d11")]
            Backend::Gpu(r) => r.draw(scene, bg),
            Backend::Cpu(r) => {
                let result = r.draw(scene, bg);
                if result.is_err() {
                    // The next draw must repair any partial rasterization or failed upload.
                    r.raster.reset_frame_cache();
                }
                result
            }
        }
    }
}
