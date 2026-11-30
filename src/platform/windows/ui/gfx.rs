//! Direct2D / DirectWrite resources and drawing primitives. Everything is created once in
//! `Gfx::new`; per frame only cached text layouts (rarely) and nothing else is allocated.
use super::layout::{FONT_COUNT, Font, Measure, Rect};
use super::theme::Color;
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface, IDXGISwapChain1};
use windows::core::{BOOL, HSTRING, Interface, Result, w};

/// Blur strength (Gaussian standard deviation, DIPs) of the frosted materials.
pub const BAR_SIGMA: f32 = 18.0;
pub const SHEET_SIGMA: f32 = 28.0;
/// Colour boost applied to the blurred video (Apple's materials are slightly vibrant).
const SATURATION: f32 = 1.5;
const MAX_H: f32 = 4096.0;

/// `windows_numerics::Vector2` without a direct dependency on that crate: the target type is
/// inferred at the call site and has the same `repr(C)` layout as `[f32; 2]`.
#[inline]
pub fn v2<T: Copy>(x: f32, y: f32) -> T {
    const { assert!(size_of::<T>() == 8) };
    unsafe { std::mem::transmute_copy(&[x, y]) }
}

/// `windows_numerics::Matrix3x2` (row-major M11 M12 M21 M22 M31 M32).
#[inline]
pub fn m3x2<T: Copy>(m: [f32; 6]) -> T {
    const { assert!(size_of::<T>() == 24) };
    unsafe { std::mem::transmute_copy(&m) }
}

#[inline]
pub fn rectf(r: Rect) -> D2D_RECT_F {
    D2D_RECT_F { left: r.x, top: r.y, right: r.x + r.w, bottom: r.y + r.h }
}

#[inline]
fn colf(c: Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: c.r, g: c.g, b: c.b, a: c.a }
}

#[inline]
fn rrect(r: Rect, rad: f32) -> D2D1_ROUNDED_RECT {
    let rad = rad.min(r.w * 0.5).min(r.h * 0.5).max(0.0);
    D2D1_ROUNDED_RECT { rect: rectf(r), radiusX: rad, radiusY: rad }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Blur {
    Bar,
    Sheet,
}

/// Offscreen layers whose content is re-rendered only when its key changes.
pub const LAYER_SHEET: usize = 0;
pub const LAYER_STATS: usize = 1;
pub const LAYER_CLOCK: usize = 2;
pub const LAYER_BAR: usize = 3;
const LAYER_COUNT: usize = 4;

#[derive(Default)]
struct Layer {
    bmp: Option<ID2D1Bitmap1>,
    size: (u32, u32),
    dpi_bits: u32,
    key: u64,
    origin: (f32, f32),
}

/// FNV-1a, for cache keys.
pub struct Hasher(u64);

impl Default for Hasher {
    fn default() -> Self {
        Hasher(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher {
    #[inline]
    pub fn bytes(&mut self, b: &[u8]) {
        for &x in b {
            self.0 ^= x as u64;
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
    #[inline]
    pub fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
        self.bytes(&[0xff]);
    }
    #[inline]
    pub fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes());
    }
    #[inline]
    pub fn f32(&mut self, v: f32) {
        self.bytes(&v.to_bits().to_le_bytes());
    }
    pub fn finish(&self) -> u64 {
        self.0
    }
}

pub struct TextRun {
    pub layout: IDWriteTextLayout,
    pub w: f32,
    pub h: f32,
}

struct CacheEntry {
    layout: IDWriteTextLayout,
    w: f32,
    h: f32,
    used: u32,
}

pub struct Gfx {
    _factory: ID2D1Factory1,
    _device: ID2D1Device,
    pub ctx: ID2D1DeviceContext,
    dwrite: IDWriteFactory,
    formats: Vec<IDWriteTextFormat>,
    pub families: [String; 4],
    brush: ID2D1SolidColorBrush,
    border: ID2D1Effect,
    _blurs: [ID2D1Effect; 2],
    _sats: [ID2D1Effect; 2],
    blur_brushes: [ID2D1ImageBrush; 2],
    snapshot: Option<ID2D1Bitmap1>,
    snapshot_key: (u32, u32, u32),
    target: Option<ID2D1Bitmap1>,
    target_key: (usize, u32, u32),
    target_size: (u32, u32),
    target_format: DXGI_FORMAT,
    layers: [Layer; LAYER_COUNT],
    cache: HashMap<u64, CacheEntry>,
    frame: u32,
    wbuf: Vec<u16>,
    /// Pixel size of one DIP (dpi scale) for the current frame.
    pub px: f32,
    /// How many times a cached layer had to be re-rendered (diagnostics).
    pub layer_renders: u64,
}

fn pick_family(coll: &IDWriteFontCollection, names: &[&str]) -> String {
    for n in names {
        let h = HSTRING::from(*n);
        let mut idx = 0u32;
        let mut exists = BOOL(0);
        if unsafe { coll.FindFamilyName(&h, &mut idx, &mut exists) }.is_ok() && exists.as_bool() {
            return n.to_string();
        }
    }
    names.last().map(|s| s.to_string()).unwrap_or_default()
}

struct FmtSpec {
    family: usize,
    weight: DWRITE_FONT_WEIGHT,
    size: f32,
    wrap: bool,
    center: bool,
    ellipsis: bool,
}

fn font_spec(f: Font) -> FmtSpec {
    // family: 0 text, 1 display, 2 icons, 3 mono
    let s = |family, weight, size, wrap, center, ellipsis| FmtSpec { family, weight, size, wrap, center, ellipsis };
    match f {
        Font::Body => s(0, DWRITE_FONT_WEIGHT_REGULAR, 13.0, false, false, true),
        Font::BodyBold => s(0, DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.0, false, true, true),
        Font::Small => s(0, DWRITE_FONT_WEIGHT_REGULAR, 12.0, false, true, true),
        Font::Caption => s(0, DWRITE_FONT_WEIGHT_REGULAR, 11.0, true, false, false),
        Font::Section => s(0, DWRITE_FONT_WEIGHT_SEMI_BOLD, 11.0, false, false, true),
        Font::Title => s(1, DWRITE_FONT_WEIGHT_SEMI_BOLD, 20.0, false, false, true),
        Font::Icon => s(2, DWRITE_FONT_WEIGHT_REGULAR, 16.0, false, true, false),
        Font::IconSmall => s(2, DWRITE_FONT_WEIGHT_REGULAR, 11.0, false, true, false),
        Font::Mono => s(3, DWRITE_FONT_WEIGHT_REGULAR, 12.0, false, false, false),
        Font::Clock => s(3, DWRITE_FONT_WEIGHT_BOLD, 100.0, false, false, false),
        Font::Tiny => s(0, DWRITE_FONT_WEIGHT_SEMI_BOLD, 10.0, false, true, false),
    }
}

const ALL_FONTS: [Font; FONT_COUNT] = [
    Font::Body,
    Font::BodyBold,
    Font::Small,
    Font::Caption,
    Font::Section,
    Font::Title,
    Font::Icon,
    Font::IconSmall,
    Font::Mono,
    Font::Clock,
    Font::Tiny,
];

fn set_f32(e: &ID2D1Effect, idx: u32, v: f32) -> Result<()> {
    unsafe { e.SetValue(idx, D2D1_PROPERTY_TYPE_FLOAT, &v.to_le_bytes()) }
}
fn set_enum(e: &ID2D1Effect, idx: u32, v: u32) -> Result<()> {
    unsafe { e.SetValue(idx, D2D1_PROPERTY_TYPE_ENUM, &v.to_le_bytes()) }
}

fn saturation_matrix(s: f32) -> [u8; 80] {
    let (lr, lg, lb) = (0.2126f32, 0.7152f32, 0.0722f32);
    let i = 1.0 - s;
    // Row-major 5x4: rows are input R, G, B, A, offset; columns output R, G, B, A.
    let m: [f32; 20] = [
        lr * i + s,
        lr * i,
        lr * i,
        0.0,
        lg * i,
        lg * i + s,
        lg * i,
        0.0,
        lb * i,
        lb * i,
        lb * i + s,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
        0.0,
        0.0,
        0.0,
        0.0,
    ];
    let mut out = [0u8; 80];
    for (k, v) in m.iter().enumerate() {
        out[k * 4..k * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

impl Gfx {
    pub fn new(device: &ID3D11Device) -> Result<Gfx> {
        unsafe {
            let opts = D2D1_FACTORY_OPTIONS { debugLevel: D2D1_DEBUG_LEVEL_NONE };
            let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, Some(&opts))?;
            let dxgi: IDXGIDevice = device.cast()?;
            let d2d_device = factory.CreateDevice(&dxgi)?;
            let ctx = d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            ctx.SetUnitMode(D2D1_UNIT_MODE_DIPS);
            ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);

            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let mut coll: Option<IDWriteFontCollection> = None;
            dwrite.GetSystemFontCollection(&mut coll, false)?;
            let coll = coll.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
            let families = [
                pick_family(&coll, &["Segoe UI Variable Text", "Segoe UI"]),
                pick_family(&coll, &["Segoe UI Variable Display", "Segoe UI Variable Text", "Segoe UI"]),
                pick_family(&coll, &["Segoe Fluent Icons", "Segoe MDL2 Assets"]),
                pick_family(&coll, &["Cascadia Mono", "Consolas"]),
            ];
            let hfam: Vec<HSTRING> = families.iter().map(|f| HSTRING::from(f.as_str())).collect();
            let mut formats = Vec::with_capacity(FONT_COUNT);
            for f in ALL_FONTS {
                let sp = font_spec(f);
                let tf = dwrite.CreateTextFormat(&hfam[sp.family], None, sp.weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, sp.size, w!("en-us"))?;
                tf.SetWordWrapping(if sp.wrap { DWRITE_WORD_WRAPPING_WRAP } else { DWRITE_WORD_WRAPPING_NO_WRAP })?;
                if sp.center {
                    tf.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
                    tf.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                }
                if sp.ellipsis {
                    let sign = dwrite.CreateEllipsisTrimmingSign(&tf)?;
                    let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
                    tf.SetTrimming(&trim, &sign)?;
                }
                formats.push(tf);
            }

            let brush = ctx.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 }, None)?;

            // snapshot -> border(clamp) -> gaussian blur -> colour matrix (saturation) -> image brush
            let border = ctx.CreateEffect(&CLSID_D2D1Border)?;
            set_enum(&border, D2D1_BORDER_PROP_EDGE_MODE_X.0 as u32, D2D1_BORDER_EDGE_MODE_CLAMP.0 as u32)?;
            set_enum(&border, D2D1_BORDER_PROP_EDGE_MODE_Y.0 as u32, D2D1_BORDER_EDGE_MODE_CLAMP.0 as u32)?;
            let border_out = border.GetOutput()?;
            let sat_m = saturation_matrix(SATURATION);
            let mut blurs = Vec::new();
            let mut sats = Vec::new();
            let mut brushes = Vec::new();
            for sigma in [BAR_SIGMA, SHEET_SIGMA] {
                let blur = ctx.CreateEffect(&CLSID_D2D1GaussianBlur)?;
                set_f32(&blur, D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32, sigma)?;
                set_enum(&blur, D2D1_GAUSSIANBLUR_PROP_OPTIMIZATION.0 as u32, D2D1_GAUSSIANBLUR_OPTIMIZATION_SPEED.0 as u32)?;
                set_enum(&blur, D2D1_GAUSSIANBLUR_PROP_BORDER_MODE.0 as u32, D2D1_BORDER_MODE_HARD.0 as u32)?;
                blur.SetInput(0, &border_out, true);
                let sat = ctx.CreateEffect(&CLSID_D2D1ColorMatrix)?;
                sat.SetValue(D2D1_COLORMATRIX_PROP_COLOR_MATRIX.0 as u32, D2D1_PROPERTY_TYPE_MATRIX_5X4, &sat_m)?;
                sat.SetValue(D2D1_COLORMATRIX_PROP_CLAMP_OUTPUT.0 as u32, D2D1_PROPERTY_TYPE_BOOL, &1u32.to_le_bytes())?;
                sat.SetInput(0, &blur.GetOutput()?, true);
                let props = D2D1_IMAGE_BRUSH_PROPERTIES {
                    sourceRectangle: D2D_RECT_F { left: 0.0, top: 0.0, right: 1.0, bottom: 1.0 },
                    extendModeX: D2D1_EXTEND_MODE_CLAMP,
                    extendModeY: D2D1_EXTEND_MODE_CLAMP,
                    interpolationMode: D2D1_INTERPOLATION_MODE_LINEAR,
                };
                let ib = ctx.CreateImageBrush(&sat.GetOutput()?, &props, None)?;
                blurs.push(blur);
                sats.push(sat);
                brushes.push(ib);
            }
            let to2 = |v: Vec<ID2D1Effect>| -> [ID2D1Effect; 2] { [v[0].clone(), v[1].clone()] };
            Ok(Gfx {
                _factory: factory,
                _device: d2d_device,
                ctx,
                dwrite,
                formats,
                families,
                brush,
                border,
                _blurs: to2(blurs),
                _sats: to2(sats),
                blur_brushes: [brushes[0].clone(), brushes[1].clone()],
                snapshot: None,
                snapshot_key: (0, 0, 0),
                target: None,
                target_key: (0, 0, 0),
                target_size: (0, 0),
                target_format: DXGI_FORMAT(0),
                layers: Default::default(),
                cache: HashMap::with_capacity(256),
                frame: 0,
                wbuf: Vec::with_capacity(256),
                px: 1.0,
                layer_renders: 0,
            })
        }
    }

    /// Drop every reference to the swap chain's buffers (before ResizeBuffers / swap chain release).
    pub fn release_target(&mut self) {
        unsafe { self.ctx.SetTarget(None::<&ID2D1Image>) };
        self.target = None;
        self.target_key = (0, 0, 0);
    }

    /// Wrap the swap chain's current back buffer (cached; with the flip model in D3D11 buffer 0
    /// always aliases the current back buffer). Returns its pixel size.
    pub fn ensure_target(&mut self, sc: &IDXGISwapChain1) -> Result<(u32, u32)> {
        let desc = unsafe { sc.GetDesc1()? };
        let key = (sc.as_raw() as usize, desc.Width, desc.Height);
        if self.target.is_none() || self.target_key != key {
            self.release_target();
            let surface: IDXGISurface = unsafe { sc.GetBuffer(0)? };
            let sd = unsafe { surface.GetDesc()? };
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: sd.Format, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                colorContext: ManuallyDrop::new(None),
            };
            let bmp = unsafe { self.ctx.CreateBitmapFromDxgiSurface(&surface, Some(&props))? };
            self.target = Some(bmp);
            self.target_key = key;
            self.target_size = (sd.Width, sd.Height);
            self.target_format = sd.Format;
        }
        Ok(self.target_size)
    }

    /// Full-size bitmap the video under the materials is copied into before blurring.
    fn ensure_snapshot(&mut self) -> Result<()> {
        let (w, h) = self.target_size;
        let dpi = 96.0 * self.px;
        let key = (w, h, dpi.to_bits());
        if self.snapshot.is_some() && self.snapshot_key == key {
            return Ok(());
        }
        self.snapshot = None;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: self.target_format, alphaMode: D2D1_ALPHA_MODE_IGNORE },
            dpiX: dpi,
            dpiY: dpi,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: ManuallyDrop::new(None),
        };
        let bmp = unsafe { self.ctx.CreateBitmap(D2D_SIZE_U { width: w.max(1), height: h.max(1) }, None, 0, &props)? };
        unsafe { self.border.SetInput(0, &bmp, true) };
        self.snapshot = Some(bmp);
        self.snapshot_key = key;
        Ok(())
    }

    /// Start a frame on the current target. `px` = dpi scale.
    pub fn begin(&mut self, px: f32) -> Result<()> {
        self.px = px;
        self.frame = self.frame.wrapping_add(1);
        if self.frame.is_multiple_of(64) && self.cache.len() > 192 {
            let f = self.frame;
            self.cache.retain(|_, e| f.wrapping_sub(e.used) < 600);
        }
        if self.cache.len() > 4096 {
            self.cache.clear();
        }
        let Some(t) = self.target.clone() else { return Err(windows::Win32::Foundation::E_UNEXPECTED.into()) };
        // A failed snapshot only costs the blur (materials fall back to a denser tint).
        let _ = self.ensure_snapshot();
        unsafe {
            self.ctx.SetTarget(&t);
            self.ctx.SetDpi(96.0 * px, 96.0 * px);
            self.ctx.BeginDraw();
            self.ctx.SetTransform(&m3x2([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]));
            self.ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        }
        Ok(())
    }

    pub fn end(&mut self) -> Result<()> {
        let r = unsafe { self.ctx.EndDraw(None, None) };
        unsafe { self.ctx.SetTarget(None::<&ID2D1Image>) };
        r
    }

    /// Copy the back-buffer pixels under `r` (DIPs) plus a blur margin into the snapshot.
    pub fn capture(&mut self, r: Rect, margin: f32) {
        let (Some(snap), Some(t)) = (&self.snapshot, &self.target) else { return };
        let s = self.px;
        let (tw, th) = self.target_size;
        let r = r.inflate(margin, margin);
        let x0 = (r.x * s).floor().max(0.0) as u32;
        let y0 = (r.y * s).floor().max(0.0) as u32;
        let x1 = ((r.right() * s).ceil().max(0.0) as u32).min(tw);
        let y1 = ((r.bottom() * s).ceil().max(0.0) as u32).min(th);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let dst = D2D_POINT_2U { x: x0, y: y0 };
        let src = D2D_RECT_U { left: x0, top: y0, right: x1, bottom: y1 };
        if unsafe { snap.CopyFromBitmap(Some(&dst), t, Some(&src)) }.is_err() {
            self.snapshot = None;
        }
    }

    /// Snap a DIP rect to whole device pixels.
    pub fn snap(&self, r: Rect) -> Rect {
        let s = self.px;
        let x0 = (r.x * s).round() / s;
        let y0 = (r.y * s).round() / s;
        let x1 = (r.right() * s).round() / s;
        let y1 = (r.bottom() * s).round() / s;
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }

    #[inline]
    pub fn hairline(&self) -> f32 {
        1.0 / self.px
    }

    #[inline]
    fn color(&self, c: Color) {
        unsafe { self.brush.SetColor(&colf(c)) };
    }

    pub fn fill_rect(&self, r: Rect, c: Color) {
        if c.a <= 0.0 {
            return;
        }
        self.color(c);
        unsafe { self.ctx.FillRectangle(&rectf(r), &self.brush) };
    }

    pub fn fill_rrect(&self, r: Rect, rad: f32, c: Color) {
        if c.a <= 0.0 || r.is_empty() {
            return;
        }
        self.color(c);
        unsafe { self.ctx.FillRoundedRectangle(&rrect(r, rad), &self.brush) };
    }

    /// 1-device-pixel border drawn just inside `r`.
    pub fn stroke_rrect(&self, r: Rect, rad: f32, c: Color) {
        if c.a <= 0.0 || r.is_empty() {
            return;
        }
        let hw = self.hairline() * 0.5;
        self.color(c);
        unsafe { self.ctx.DrawRoundedRectangle(&rrect(r.inflate(-hw, -hw), (rad - hw).max(0.0)), &self.brush, self.hairline(), None) };
    }

    pub fn fill_circle(&self, cx: f32, cy: f32, rad: f32, c: Color) {
        if c.a <= 0.0 {
            return;
        }
        self.color(c);
        let e = D2D1_ELLIPSE { point: v2(cx, cy), radiusX: rad, radiusY: rad };
        unsafe { self.ctx.FillEllipse(&e, &self.brush) };
    }

    /// Horizontal hairline at `y` (snapped to a device pixel).
    pub fn hline(&self, x0: f32, x1: f32, y: f32, c: Color) {
        let s = self.px;
        let y = (y * s).floor() / s;
        self.fill_rect(Rect::new(x0, y, x1 - x0, 1.0 / s), c);
    }

    /// Soft drop shadow imitation: a few expanding translucent rounded rects.
    pub fn shadow(&self, r: Rect, rad: f32, strength: f32) {
        if strength <= 0.0 {
            return;
        }
        const N: usize = 4;
        for i in (1..=N).rev() {
            let d = i as f32 * 4.5;
            let rr = r.inflate(d, d).offset(0.0, d * 0.45);
            self.fill_rrect(rr, rad + d, super::theme::BLACK.mul_a(strength / N as f32 * 0.55));
        }
    }

    /// Frosted material: blurred, slightly saturated video under `r`, tint and hairline border.
    pub fn material(&self, which: Blur, r: Rect, rad: f32, tint: Color, border: Color, alpha: f32) {
        if alpha <= 0.0 {
            return;
        }
        let rr = rrect(r, rad);
        let mut tint = tint;
        if self.snapshot.is_some() {
            let b = &self.blur_brushes[which as usize];
            unsafe {
                // An image brush maps the top-left of its source rectangle to the brush-space
                // origin, so translate it back to where that region sits on screen.
                let sr = r.inflate(2.0, 2.0);
                b.SetSourceRectangle(&rectf(sr));
                b.SetTransform(&m3x2([1.0, 0.0, 0.0, 1.0, sr.x, sr.y]));
                b.SetOpacity(alpha);
                self.ctx.FillRoundedRectangle(&rr, b);
            }
        } else {
            tint.a = tint.a.max(0.9);
        }
        self.fill_rrect(r, rad, tint.mul_a(alpha));
        self.stroke_rrect(r, rad, border.mul_a(alpha));
    }

    pub fn clip(&self, r: Rect) {
        unsafe { self.ctx.PushAxisAlignedClip(&rectf(r), D2D1_ANTIALIAS_MODE_ALIASED) };
    }

    pub fn unclip(&self) {
        unsafe { self.ctx.PopAxisAlignedClip() };
    }

    pub fn transform(&self, m: [f32; 6]) {
        unsafe { self.ctx.SetTransform(&m3x2(m)) };
    }

    pub fn reset_transform(&self) {
        self.transform([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    }

    // ------------------------------------------------------------ text

    fn key(font: Font, text: &str, max_w: f32, max_h: f32) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut eat = |b: u8| {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        };
        eat(font as u8);
        for b in text.bytes() {
            eat(b);
        }
        for b in max_w.to_bits().to_le_bytes() {
            eat(b);
        }
        for b in max_h.to_bits().to_le_bytes() {
            eat(b);
        }
        h
    }

    /// Cached text layout. New layouts are only created when the text/size changes.
    pub fn run(&mut self, font: Font, text: &str, max_w: f32, max_h: f32) -> Option<TextRun> {
        let max_w = max_w.max(1.0);
        let max_h = max_h.max(1.0);
        let k = Self::key(font, text, max_w, max_h);
        if let Some(e) = self.cache.get_mut(&k) {
            e.used = self.frame;
            return Some(TextRun { layout: e.layout.clone(), w: e.w, h: e.h });
        }
        self.wbuf.clear();
        self.wbuf.extend(text.encode_utf16());
        let layout = unsafe { self.dwrite.CreateTextLayout(&self.wbuf, &self.formats[font as usize], max_w, max_h) }.ok()?;
        let mut m = DWRITE_TEXT_METRICS::default();
        unsafe { layout.GetMetrics(&mut m) }.ok()?;
        self.cache.insert(k, CacheEntry { layout: layout.clone(), w: m.width, h: m.height, used: self.frame });
        Some(TextRun { layout, w: m.width, h: m.height })
    }

    fn draw_run(&self, run: &TextRun, x: f32, y: f32, c: Color) {
        self.color(c);
        unsafe { self.ctx.DrawTextLayout(v2(x, y), &run.layout, &self.brush, D2D1_DRAW_TEXT_OPTIONS_NONE) };
    }

    /// Left-aligned text with its top-left at (x, y). Returns (w, h).
    pub fn text_at(&mut self, font: Font, text: &str, x: f32, y: f32, max_w: f32, c: Color) -> (f32, f32) {
        match self.run(font, text, max_w, MAX_H) {
            Some(r) => {
                if c.a > 0.0 {
                    self.draw_run(&r, x, y, c);
                }
                (r.w, r.h)
            }
            None => (0.0, 0.0),
        }
    }

    /// Left-aligned single-line text vertically centred on `cy`.
    pub fn text_vc(&mut self, font: Font, text: &str, x: f32, cy: f32, max_w: f32, c: Color) -> (f32, f32) {
        match self.run(font, text, max_w, MAX_H) {
            Some(r) => {
                let y = ((cy - r.h * 0.5) * self.px).round() / self.px;
                if c.a > 0.0 {
                    self.draw_run(&r, x, y, c);
                }
                (r.w, r.h)
            }
            None => (0.0, 0.0),
        }
    }

    /// Right-aligned single-line text ending at `right`, vertically centred on `cy`.
    pub fn text_right(&mut self, font: Font, text: &str, right: f32, cy: f32, max_w: f32, c: Color) -> f32 {
        match self.run(font, text, max_w, MAX_H) {
            Some(r) => {
                let y = ((cy - r.h * 0.5) * self.px).round() / self.px;
                if c.a > 0.0 {
                    self.draw_run(&r, right - r.w, y, c);
                }
                r.w
            }
            None => 0.0,
        }
    }

    /// Text centred in `r` (fonts with centred alignment: BodyBold, Small, Icon*, Tiny).
    pub fn text_in(&mut self, font: Font, text: &str, r: Rect, c: Color) {
        if c.a <= 0.0 {
            return;
        }
        if let Some(run) = self.run(font, text, r.w, r.h) {
            self.draw_run(&run, r.x, r.y, c);
        }
    }

    // ------------------------------------------------------------ cached layers

    /// Prepare cached layer `i` covering `r` (DIPs, snapped to device pixels). Returns true when
    /// its content must be redrawn: the target is then the (cleared) layer bitmap with a
    /// transform, so callers keep drawing in screen DIPs, and must call `layer_end` afterwards.
    /// Returns false (nothing to do) when `key` matches the cached content.
    pub fn layer_begin(&mut self, i: usize, r: Rect, key: u64) -> bool {
        let rp = self.snap(r);
        let w = (rp.w * self.px).round().max(1.0) as u32;
        let h = (rp.h * self.px).round().max(1.0) as u32;
        let dpi = 96.0 * self.px;
        let l = &mut self.layers[i];
        l.origin = (rp.x, rp.y);
        if l.bmp.is_none() || l.size != (w, h) || l.dpi_bits != dpi.to_bits() {
            l.bmp = None;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                colorContext: ManuallyDrop::new(None),
            };
            match unsafe { self.ctx.CreateBitmap(D2D_SIZE_U { width: w, height: h }, None, 0, &props) } {
                Ok(b) => {
                    l.bmp = Some(b);
                    l.size = (w, h);
                    l.dpi_bits = dpi.to_bits();
                    l.key = !key;
                }
                Err(_) => return false,
            }
        }
        if l.key == key {
            return false;
        }
        l.key = key;
        self.layer_renders += 1;
        let bmp = l.bmp.clone().unwrap();
        unsafe {
            self.ctx.SetTarget(&bmp);
            self.ctx.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
        }
        self.transform([1.0, 0.0, 0.0, 1.0, -rp.x, -rp.y]);
        true
    }

    /// Back to the swap chain target after `layer_begin` returned true.
    pub fn layer_end(&mut self) {
        if let Some(t) = &self.target {
            unsafe { self.ctx.SetTarget(t) };
        }
        self.reset_transform();
    }

    /// Composite cached layer `i` at the position given to the last `layer_begin`.
    pub fn layer_draw(&self, i: usize, alpha: f32) {
        let l = &self.layers[i];
        let Some(b) = &l.bmp else { return };
        if alpha <= 0.0 {
            return;
        }
        let r = Rect::new(l.origin.0, l.origin.1, l.size.0 as f32 / self.px, l.size.1 as f32 / self.px);
        unsafe { self.ctx.DrawBitmap(b, Some(&rectf(r)), alpha.min(1.0), D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None) };
    }

    pub fn font_family(&self, i: usize) -> &str {
        &self.families[i]
    }

    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }
}

impl Measure for Gfx {
    fn measure(&mut self, font: Font, text: &str, max_w: f32) -> (f32, f32) {
        self.run(font, text, max_w, MAX_H).map(|r| (r.w, r.h)).unwrap_or((0.0, 0.0))
    }
}
