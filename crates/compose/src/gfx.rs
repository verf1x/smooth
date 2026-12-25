//! Devices shared by the whole process, and surfaces to paint on.
use crate::painter::{Painter, Shared};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use windows::core::*;
use windows::Foundation::Size;
use windows::Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat};
use windows::Win32::Foundation::{HMODULE, POINT};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::WinRT::Composition::*;
use windows::UI::Composition::*;
use windows_numerics::{Matrix3x2, Vector2};

pub struct Gfx {
    pub compositor: Compositor,
    pub factory: ID2D1Factory1,
    device: RefCell<ID2D1Device>,
    d3d: RefCell<ID3D11Device>,
    surfaces: CompositionGraphicsDevice,
    pub shared: Rc<Shared>,
    /// Bumped when the graphics device is replaced; every surface must be painted again.
    generation: Cell<u64>,
}

/// Painting happens on the processor: a page is a few milliseconds of work, once, and every
/// movement after that belongs to the system compositor. A device on the graphics card paints no
/// faster and costs some 80 MB of driver memory, a dozen threads, and on laptops an awake card.
fn d3d_device() -> Result<ID3D11Device> {
    unsafe {
        let mut dev = None;
        let mut last = Error::empty();
        for kind in [D3D_DRIVER_TYPE_WARP, D3D_DRIVER_TYPE_HARDWARE] {
            match D3D11CreateDevice(None, kind, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, None) {
                Ok(()) => break,
                Err(e) => last = e,
            }
        }
        dev.ok_or(last)
    }
}

impl Gfx {
    /// The calling thread needs a dispatcher queue.
    pub fn new() -> Result<Rc<Gfx>> {
        unsafe {
            let compositor = Compositor::new()?;
            let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d3d = d3d_device()?;
            let device = factory.CreateDevice(&d3d.cast::<IDXGIDevice>()?)?;
            let surfaces = compositor.cast::<ICompositorInterop>()?.CreateGraphicsDevice(&device)?;
            Ok(Rc::new(Gfx { compositor, shared: Rc::new(Shared::new(&factory)?), factory, device: RefCell::new(device), d3d: RefCell::new(d3d), surfaces, generation: Cell::new(1) }))
        }
    }
    /// Only what is needed to measure text.
    pub fn fonts() -> Result<Shared> {
        unsafe { Shared::new(&D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?) }
    }
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }
    /// Call when the display changes or painting fails. Returns true when everything must be repainted.
    pub fn recover(&self) -> bool {
        unsafe {
            if self.d3d.borrow().GetDeviceRemovedReason().is_ok() {
                return false;
            }
            let made = (|| -> Result<()> {
                let d3d = d3d_device()?;
                let device = self.factory.CreateDevice(&d3d.cast::<IDXGIDevice>()?)?;
                self.surfaces.cast::<ICompositionGraphicsDeviceInterop>()?.SetRenderingDevice(&device)?;
                *self.d3d.borrow_mut() = d3d;
                *self.device.borrow_mut() = device;
                Ok(())
            })();
            if made.is_ok() {
                self.generation.set(self.generation.get() + 1);
            }
            made.is_ok()
        }
    }
    /// Give back memory kept for speed; called when nothing is open.
    pub fn trim(&self) {
        unsafe {
            self.device.borrow().ClearResources(0);
            if let Ok(d) = self.d3d.borrow().cast::<IDXGIDevice3>() {
                d.Trim();
            }
        }
    }
    pub fn layer(self: &Rc<Self>) -> Result<Layer> {
        Ok(Layer {
            visual: self.compositor.CreateSpriteVisual()?,
            brush: self.compositor.CreateSurfaceBrush()?,
            gfx: self.clone(),
            surface: RefCell::new(None),
            size: Cell::new((0, 0)),
            painted: Cell::new(0),
            lens_cache: Default::default(),
        })
    }
    /// Paint into memory instead of on screen. Pixels are premultiplied BGRA.
    pub fn offscreen(&self, w: u32, h: u32, scale: f32, draw: impl FnOnce(&mut Painter)) -> Result<Vec<u8>> {
        unsafe {
            let dc = self.device.borrow().CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let format = D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED };
            let mut props = D2D1_BITMAP_PROPERTIES1 { pixelFormat: format, dpiX: 96.0, dpiY: 96.0, bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET, ..Default::default() };
            let size = D2D_SIZE_U { width: w, height: h };
            let target = dc.CreateBitmap(size, None, 0, &props)?;
            props.bitmapOptions = D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW;
            let read = dc.CreateBitmap(size, None, 0, &props)?;
            dc.SetTarget(&target);
            dc.BeginDraw();
            dc.Clear(None);
            let base = Matrix3x2 { M11: scale, M12: 0.0, M21: 0.0, M22: scale, M31: 0.0, M32: 0.0 };
            draw(&mut Painter::new(&dc, self, base, scale, (w as f32 / scale, h as f32 / scale)));
            dc.EndDraw(None, None)?;
            read.CopyFromBitmap(None, &target, None)?;
            let m = read.Map(D2D1_MAP_OPTIONS_READ)?;
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h as usize {
                out.extend_from_slice(std::slice::from_raw_parts(m.bits.add(y * m.pitch as usize), w as usize * 4));
            }
            read.Unmap()?;
            Ok(out)
        }
    }
}

/// A piece of painted content: one visual, one surface.
pub struct Layer {
    pub visual: SpriteVisual,
    brush: CompositionSurfaceBrush,
    gfx: Rc<Gfx>,
    surface: RefCell<Option<CompositionDrawingSurface>>,
    size: Cell<(i32, i32)>,
    painted: Cell<u64>,
    lens_cache: RefCell<LensCache>,
}

impl Layer {
    /// Paint `w`×`h` DIPs at `scale`. The surface is reused while the size stays the same.
    pub fn paint(&self, w: f32, h: f32, scale: f32, draw: impl FnOnce(&mut Painter)) -> Result<()> {
        let px = ((w * scale).ceil().max(1.0) as i32, (h * scale).ceil().max(1.0) as i32);
        unsafe {
            let mut slot = self.surface.borrow_mut();
            if slot.is_none() {
                let s = self.gfx.surfaces.CreateDrawingSurface(Size { Width: px.0 as f32, Height: px.1 as f32 }, DirectXPixelFormat::B8G8R8A8UIntNormalized, DirectXAlphaMode::Premultiplied)?;
                self.brush.SetSurface(&s)?;
                self.brush.SetStretch(CompositionStretch::None)?;
                self.brush.SetHorizontalAlignmentRatio(0.0)?;
                self.brush.SetVerticalAlignmentRatio(0.0)?;
                self.visual.SetBrush(&self.brush)?;
                *slot = Some(s);
                self.size.set(px);
            }
            let interop: ICompositionDrawingSurfaceInterop = slot.as_ref().unwrap().cast()?;
            if self.size.get() != px {
                interop.Resize(windows::Win32::Foundation::SIZE { cx: px.0, cy: px.1 })?;
                self.size.set(px);
            }
            self.visual.SetSize(Vector2 { X: px.0 as f32, Y: px.1 as f32 })?;
            let mut at = POINT::default();
            let dc: ID2D1DeviceContext = interop.BeginDraw(None, &mut at)?;
            dc.SetDpi(96.0, 96.0);
            let base = Matrix3x2 { M11: scale, M12: 0.0, M21: 0.0, M22: scale, M31: at.x as f32, M32: at.y as f32 };
            dc.SetTransform(&base);
            dc.Clear(None);
            draw(&mut Painter::new(&dc, &self.gfx, base, scale, (w, h)));
            interop.EndDraw()?;
            self.painted.set(self.gfx.generation());
            self.lens_cache.replace(LensCache::default());
            Ok(())
        }
    }
    /// Pixels that scale with the visual, for things that get magnified.
    pub fn stretch(&self) -> Result<()> {
        self.brush.SetStretch(CompositionStretch::Fill)
    }
    /// The device was replaced since this was painted.
    pub fn stale(&self) -> bool {
        self.painted.get() != self.gfx.generation()
    }
    pub fn brush(&self) -> &CompositionSurfaceBrush {
        &self.brush
    }
}

// Preserve the unmodified pixels while a pointer moves over the surface.
// Only the union of the old and new lens footprints is uploaded each frame.
type LensPoint = (f32, f32, f32);
#[derive(Default)]
struct LensCache {
    clean: Vec<u8>,
    last: Option<LensPoint>,
}

/// Radial dispersion on premultiplied BGRA, with a neutral centre and rim.
#[inline]
pub fn prism(src: &[u8], w: usize, h: usize, i: usize, j: usize, dx: f32, dy: f32, r2: f32, power: f32, strength: f32) -> [u8; 4] {
    let split = strength * r2 * (1.0 - r2);
    let mut channels = [0.0f32; 3];
    let mut coverage = [0.0f32; 3];
    let mut alpha = 0.0f32;
    for c in 0..3 {
        let factor = power + (1.0 - c as f32) * split;
        let u = (i as f32 - dx * factor).clamp(0.0, (w - 1) as f32);
        let v = (j as f32 - dy * factor).clamp(0.0, (h - 1) as f32);
        let (a, b) = (u as usize, v as usize);
        let (fx, fy) = (u.fract(), v.fract());
        let p = (b * w + a) * 4;
        let q = (b * w + (a + 1).min(w - 1)) * 4;
        let step = if b + 1 < h { w * 4 } else { 0 };
        let sample = |n: usize| {
            let row = |s: usize| src[p + s + n] as f32 * (1.0 - fx) + src[q + s + n] as f32 * fx;
            row(0) * (1.0 - fy) + row(step) * fy
        };
        channels[c] = sample(c);
        coverage[c] = sample(3);
        alpha = alpha.max(coverage[c]);
    }
    // A single coverage value is shared by all three bands in the compositor.
    let mut out = [0; 4];
    for c in 0..3 {
        out[c] = (channels[c] + (alpha - coverage[c]) * 0.47).min(alpha).round() as u8;
    }
    out[3] = alpha.round() as u8;
    out
}

fn lens_pixels(src: &[u8], stride: usize, height: usize, bounds: (usize, usize, usize, usize), lens: Option<LensPoint>) -> Vec<u8> {
    let (left, top, right, bottom) = bounds;
    let mut dst = Vec::with_capacity((right - left) * (bottom - top) * 4);
    for j in top..bottom {
        let start = (j * stride + left) * 4;
        dst.extend_from_slice(&src[start..start + (right - left) * 4]);
        let Some((x, y, r)) = lens else { continue };
        let dy = j as f32 + 0.5 - y;
        if dy.abs() >= r {
            continue;
        }
        for i in left.max((x - r) as usize)..right.min((x + r).ceil() as usize) {
            let dx = i as f32 + 0.5 - x;
            let r2 = (dx * dx + dy * dy) / (r * r);
            if r2 >= 1.0 {
                continue;
            }
            // Keep the text legible at the centre, with a continuous return at the rim.
            let power = (1.0 - r2) * (0.30 + 0.39 * r2);
            let offset = ((j - top) * (right - left) + i - left) * 4;
            let pixel = prism(src, stride, height, i, j, dx, dy, r2, power, 0.43);
            dst[offset..offset + 4].copy_from_slice(&pixel);
        }
    }
    dst
}

impl Layer {
    pub fn clear_lens(&self) -> Result<()> {
        self.lens(None, 1.0, false, |_| {})
    }
    pub fn lens(&self, point: Option<LensPoint>, k: f32, shine: bool, draw: impl FnOnce(&mut Painter)) -> Result<()> {
        use smooth_shapes::{color::Color, rect};
        use windows::Win32::Foundation::RECT;
        let (w, h) = self.size.get();
        if w < 1 || h < 1 || self.stale() {
            return Ok(());
        }
        let mut cache = self.lens_cache.borrow_mut();
        let point = point.filter(|&(x, y, r)| r > 0.0 && x + r > 0.0 && y + r > 0.0 && x - r < w as f32 && y - r < h as f32);
        if point == cache.last {
            return Ok(());
        }
        let mut area = RECT { left: w, top: h, right: 0, bottom: 0 };
        for (x, y, r) in [cache.last, point].into_iter().flatten() {
            area.left = area.left.min((x - r - 2.0).floor() as i32).max(0);
            area.top = area.top.min((y - r - 2.0).floor() as i32).max(0);
            area.right = area.right.max((x + r + 2.0).ceil() as i32).min(w);
            area.bottom = area.bottom.max((y + r + 2.0).ceil() as i32).min(h);
        }
        let (pw, ph) = ((area.right - area.left) as u32, (area.bottom - area.top) as u32);
        if cache.clean.is_empty() {
            cache.clean = self.gfx.offscreen(w as u32, h as u32, k, draw)?;
        }
        let pixels = lens_pixels(&cache.clean, w as usize, h as usize, (area.left as usize, area.top as usize, area.right as usize, area.bottom as usize), point);
        let slot = self.surface.borrow();
        let Some(surface) = slot.as_ref() else { return Ok(()) };
        let interop: ICompositionDrawingSurfaceInterop = surface.cast()?;
        unsafe {
            let mut at = POINT::default();
            let dc: ID2D1DeviceContext = interop.BeginDraw(Some(&area), &mut at)?;
            dc.SetDpi(96.0, 96.0);
            let m = Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: at.x as f32, M32: at.y as f32 };
            {
                let mut p = Painter::new(&dc, &self.gfx, m, 1.0, (pw as f32, ph as f32));
                p.clip(p.area());
                dc.Clear(None);
                p.raw(pw, ph, &pixels);
                if let Some((x, y, r)) = point.filter(|_| shine) {
                    let circle = rect(x - r - area.left as f32, y - r - area.top as f32, 2.0 * r, 2.0 * r);
                    let white = Color::WHITE;
                    p.fill_gradient(circle, r, &[(0.0, white.alpha(0.105)), (0.38, white.alpha(0.012)), (0.75, white.alpha(0.0)), (1.0, white.alpha(0.058))], false);
                    p.stroke(circle, r, 0.6, white.alpha(0.24));
                }
            }
            interop.EndDraw()?;
        }
        cache.last = point;
        if point.is_none() {
            cache.clean.clear();
        }
        Ok(())
    }
}

#[cfg(test)]
mod lens_tests {
    use super::lens_pixels;

    #[test]
    fn lens_separates_colors_only_inside_the_circle() {
        let src: Vec<u8> = (0..64 * 64).flat_map(|i| if i % 12 < 5 { [255; 4] } else { [0; 4] }).collect();
        let dst = lens_pixels(&src, 64, 64, (0, 0, 64, 64), Some((32.5, 32.5, 28.0)));
        let mut colored = false;
        for (i, p) in dst.chunks_exact(4).enumerate() {
            let (x, y) = ((i % 64) as i32 - 32, (i / 64) as i32 - 32);
            if x * x + y * y >= 28 * 28 || (x, y) == (0, 0) {
                assert_eq!(p, &src[i * 4..i * 4 + 4]);
            }
            assert!(p[..3].iter().all(|&v| v <= p[3]));
            colored |= p[0] != p[2];
        }
        assert!(colored);
    }

    #[test]
    fn leaving_a_scrolled_tile_restores_its_original_pixels() {
        let src: Vec<u8> = (0..128).collect();
        let dst = lens_pixels(&src, 8, 4, (2, 1, 6, 3), None);
        assert_eq!(dst, [&src[40..56], &src[72..88]].concat());
    }
}
