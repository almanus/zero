//! Direct2D / DirectWrite resources and drawing primitives. Everything is created once in
//! `Gfx::new`; per frame only cached text layouts (rarely) and nothing else is allocated.
//! Liquid glass surfaces (see `glass`) are drawn in device pixels; their displacement maps,
//! lighting atlases and drop shadows are rebuilt only when size, DPI or look change.
use super::glass::{self, Bend, Chain, Kind, Patch, ShadowLayer, canonical, mat_scale_about};
use super::layout::{FONT_COUNT, Font, Measure, Rect};
use super::theme::{Color, Look, LookBend};
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface, IDXGISwapChain1};
use windows::core::{BOOL, HSTRING, Interface, Result, w};

const MAX_H: f32 = 4096.0;
/// Colour split of clear glass (reference: 0.2 x dispersion 0.6).
const SPLIT: f32 = 0.12;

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

/// Offscreen layers whose content is re-rendered only when its key changes.
pub const LAYER_SHEET: usize = 0;
pub const LAYER_STATS: usize = 1;
pub const LAYER_CLOCK: usize = 2;
pub const LAYER_BAR: usize = 3;
/// Soft shadow of `LAYER_BAR` (rebuilt with it).
pub const LAYER_BAR_HALO: usize = 4;
const LAYER_COUNT: usize = 5;

/// Glass surfaces: each has its own effect chain and cached map, lighting atlas and shadow.
pub const SURF_BAR: usize = 0;
pub const SURF_TOAST: usize = 1;
pub const SURF_TIP: usize = 2;
pub const SURF_SHEET: usize = 3;
pub const SURF_POPUP: usize = 4;
pub const SURF_STATS: usize = 5;
pub const SURF_CLOCK: usize = 6;
/// Hover bubbles behind the bar's icons (all the same size: one atlas).
pub const SURF_BUBBLE: usize = 7;
/// (kind, colour split) per surface. The split only shows on the bar's long rims; on the small
/// toast and tooltip it is left out (four fewer effects each).
/// The stats and stopwatch panels stay on while playing / measuring: static glass (tint and a
/// cached lighting atlas, no live backdrop), so they cost no effect work per frame.
const SURF_KINDS: [Option<(Kind, f32)>; 8] = [Some((Kind::Clear, SPLIT)), Some((Kind::Clear, 0.0)), Some((Kind::Clear, 0.0)), Some((Kind::Card, 0.0)), Some((Kind::Card, 0.0)), None, None, None];

#[derive(Default)]
struct Surface {
    chain: Option<Chain>,
    atlas: Option<Patch>,
    shadow: Option<Patch>,
}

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
    surfs: Vec<Surface>,
    f16_maps: bool,
    shadow_fx: ID2D1Effect,
    halo_fx: ID2D1Effect,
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

            // Captured back buffer -> border (clamp) -> one effect chain per glass surface.
            let border = ctx.CreateEffect(&CLSID_D2D1Border)?;
            glass::set_enum(&border, D2D1_BORDER_PROP_EDGE_MODE_X.0 as u32, D2D1_BORDER_EDGE_MODE_CLAMP.0 as u32)?;
            glass::set_enum(&border, D2D1_BORDER_PROP_EDGE_MODE_Y.0 as u32, D2D1_BORDER_EDGE_MODE_CLAMP.0 as u32)?;
            let border_out = border.GetOutput()?;
            let f16_maps = ctx.IsDxgiFormatSupported(windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT).as_bool();
            let mut surfs = Vec::with_capacity(SURF_KINDS.len());
            for k in SURF_KINDS {
                let chain = match k {
                    Some((k, split)) => Some(Chain::new(&ctx, &border_out, k, 1.5, split, f16_maps)?),
                    None => None,
                };
                surfs.push(Surface { chain, atlas: None, shadow: None });
            }
            let shadow_fx = ctx.CreateEffect(&CLSID_D2D1Shadow)?;
            glass::set_enum(&shadow_fx, D2D1_SHADOW_PROP_OPTIMIZATION.0 as u32, D2D1_SHADOW_OPTIMIZATION_QUALITY.0 as u32)?;
            let halo_fx = ctx.CreateEffect(&CLSID_D2D1Shadow)?;
            Ok(Gfx {
                _factory: factory,
                _device: d2d_device,
                ctx,
                dwrite,
                formats,
                families,
                brush,
                border,
                surfs,
                f16_maps,
                shadow_fx,
                halo_fx,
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

    /// Full-size bitmap the video under the glass is copied into (device pixels: 96 dpi, the
    /// glass is drawn with the context at 96 dpi too).
    fn ensure_snapshot(&mut self) -> Result<()> {
        let (w, h) = self.target_size;
        let dpi = 96.0f32;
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

    /// Execute the drawing recorded so far (before re-capturing a region that was drawn over).
    pub fn flush(&self) {
        unsafe {
            let _ = self.ctx.Flush(None, None);
        }
    }

    /// Px rect of a DIP rect (glass is drawn in device pixels).
    fn to_px(&self, r: Rect) -> Rect {
        let k = self.px;
        let x0 = (r.x * k).round();
        let y0 = (r.y * k).round();
        Rect::new(x0, y0, ((r.right() * k).round() - x0).max(1.0), ((r.bottom() * k).round() - y0).max(1.0))
    }

    /// Liquid glass surface `slot` over `r` (DIPs, corner radius `rad`), at `alpha`, scaled by
    /// `scale` about its centre (spring). Shadow, bent/frosted/vivid backdrop, tint, light.
    #[allow(clippy::too_many_arguments)]
    pub fn glass(&mut self, slot: usize, r: Rect, rad: f32, alpha: f32, scale: f32, look: &Look) {
        if alpha <= 0.0 || r.is_empty() || slot >= self.surfs.len() {
            return;
        }
        let k = self.px;
        let rp = self.to_px(r);
        let radp = (rad * k).min(rp.w * 0.5).min(rp.h * 0.5).max(0.0);
        let short = rp.w.min(rp.h);
        unsafe { self.ctx.SetDpi(96.0, 96.0) };
        self.reset_transform();

        // Drop shadow: a nine-patch rendered once per size (the D2D Shadow effect, shape cut out).
        let layers = look.shadow.map(|l| ShadowLayer { dy: l.dy * k, sigma: l.sigma * k, alpha: l.alpha });
        if layers.iter().any(|l| l.alpha > 0.0) {
            let reach = layers.iter().map(|l| 3.0 * l.sigma + l.dy.abs()).fold(0.0f32, f32::max);
            let c = radp + reach + 1.0;
            let (w0, h0) = (canonical(rp.w, c), canonical(rp.h, c));
            let mut h = Hasher::default();
            for v in [w0, h0, radp] {
                h.f32(v);
            }
            for l in &layers {
                for v in [l.dy, l.sigma, l.alpha] {
                    h.f32(v);
                }
            }
            let key = h.finish();
            if self.surfs[slot].shadow.as_ref().map(|p| p.key) != Some(key) {
                self.surfs[slot].shadow = glass::shadow_patch(&self.ctx, &self.shadow_fx, &self.brush, w0, h0, radp, &layers, key).ok();
                if let Some(t) = &self.target {
                    unsafe { self.ctx.SetTarget(t) };
                }
            }
        } else {
            self.surfs[slot].shadow = None;
        }

        // Lighting atlas: a nine-patch of the canonical shape, built on the CPU once per size.
        let l = look.light;
        let bevel = (look.bevel * short).max(2.0);
        let deep = if l.inner > 0.0 { 0.97 * bevel } else { 0.0 }.max(if l.caustic > 0.0 { 0.35 * bevel } else { 0.0 }).max(4.0 + l.line_w * k + 1.8 * k);
        let c = radp.max(deep) + 2.0;
        let w0 = canonical(rp.w, c);
        // The top reflection varies over the whole height: no vertical stretching then.
        let h0 = if l.top > 0.0 { rp.h } else { canonical(rp.h, c) };
        let mut h = Hasher::default();
        for v in [w0, h0, radp, k, bevel, l.inner, l.rim, l.shine, l.top, l.caustic, l.line, l.line_w, l.outline] {
            h.f32(v);
        }
        let key = h.finish();
        if self.surfs[slot].atlas.as_ref().map(|p| p.key) != Some(key) {
            let a = glass::build_atlas(w0, h0, radp, k, bevel, &l, 2);
            self.surfs[slot].atlas = glass::atlas_patch(&self.ctx, &a, w0, h0, key).ok();
        }

        let world = if (scale - 1.0).abs() > 1e-4 { mat_scale_about(scale, rp.cx(), rp.cy()) } else { [1.0, 0.0, 0.0, 1.0, 0.0, 0.0] };
        self.transform(world);
        unsafe { self.ctx.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED) };
        if let Some(p) = &self.surfs[slot].shadow {
            glass::draw_patch(&self.ctx, p, rp, alpha);
        }
        unsafe { self.ctx.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };

        // Backdrop: bent, frosted and vivid video; then the tint.
        let mut drawn = false;
        if look.backdrop && self.snapshot.is_some() {
            let (tw, th) = self.target_size;
            let bend = match look.bend {
                LookBend::None => Bend::None,
                LookBend::Bezel { refraction } => {
                    let bevel = (0.3 * short).min(36.0 * k);
                    Bend::Bezel { bevel, pull: refraction * 0.5 * bevel }
                }
                LookBend::Radial { frac, depth, curve } => Bend::Radial { x: frac * tw as f32, y: frac * th as f32, band: depth * short * 0.5, curve },
            };
            let margin = (3.0 * look.blur * k).ceil() as u32 + 4;
            let mut h = Hasher::default();
            for v in [rp.w, rp.h, radp, margin as f32] {
                h.f32(v);
            }
            match bend {
                Bend::None => h.u64(0),
                Bend::Bezel { bevel, pull } => {
                    h.u64(1);
                    h.f32(bevel);
                    h.f32(pull);
                }
                Bend::Radial { x, y, band, curve } => {
                    h.u64(2);
                    for v in [x, y, band, curve] {
                        h.f32(v);
                    }
                }
            }
            h.u64(self.f16_maps as u64);
            let key = h.finish();
            let f16 = self.f16_maps;
            if let Some(ch) = self.surfs[slot].chain.as_mut() {
                let ok = ch.ensure_map(&self.ctx, f16, rp.w, rp.h, radp, bend, margin, key);
                if ok {
                    ch.set_saturation(look.saturation);
                    if let Some((a0, a1)) = look.adapt {
                        ch.set_adapt(look.tint, a0, a1, look.adapt_blur * k);
                    }
                    ch.fill(&self.ctx, rp, radp, alpha, look.blur * k, world);
                    drawn = true;
                }
            }
            if drawn && look.adapt.is_none() {
                self.fill_rrect(rp, radp, look.tint.mul_a(alpha));
            }
        }
        if !drawn {
            // No backdrop (by design, or the capture failed): the tint alone, denser for glass.
            let mut t = look.tint;
            if let Some((a0, a1)) = look.adapt {
                t.a = a0.max(a1);
            }
            if look.backdrop {
                t.a = t.a.max(0.9);
            }
            self.fill_rrect(rp, radp, t.mul_a(alpha));
        }

        unsafe { self.ctx.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED) };
        if let Some(p) = &self.surfs[slot].atlas {
            glass::draw_patch(&self.ctx, p, rp, alpha);
        }
        unsafe {
            self.ctx.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            self.ctx.SetDpi(96.0 * k, 96.0 * k);
        }
        self.reset_transform();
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
        self.layer_draw_scaled(i, alpha, 1.0, (0.0, 0.0));
    }

    /// `layer_draw` scaled by `scale` about `c` (DIPs), for spring animations.
    pub fn layer_draw_scaled(&self, i: usize, alpha: f32, scale: f32, c: (f32, f32)) {
        let l = &self.layers[i];
        let Some(b) = &l.bmp else { return };
        if alpha <= 0.0 {
            return;
        }
        let r = Rect::new(l.origin.0, l.origin.1, l.size.0 as f32 / self.px, l.size.1 as f32 / self.px);
        let scaled = (scale - 1.0).abs() > 1e-4;
        if scaled {
            self.transform(mat_scale_about(scale, c.0, c.1));
        }
        let mode = if scaled { D2D1_INTERPOLATION_MODE_LINEAR } else { D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR };
        unsafe { self.ctx.DrawBitmap(b, Some(&rectf(r)), alpha.min(1.0), mode, None, None) };
        if scaled {
            self.reset_transform();
        }
    }

    /// Render a soft shadow of layer `src` (as last rendered) into layer `dst`: a halo that keeps
    /// text and icons legible over bright video. Call right after `layer_end` of `src`.
    pub fn layer_halo(&mut self, src: usize, dst: usize, sigma: f32, c: Color) {
        let Some(sb) = self.layers[src].bmp.clone() else { return };
        let (size, dpi_bits, origin) = (self.layers[src].size, self.layers[src].dpi_bits, self.layers[src].origin);
        let d = &mut self.layers[dst];
        d.origin = origin;
        if d.bmp.is_none() || d.size != size || d.dpi_bits != dpi_bits {
            d.bmp = None;
            let dpi = f32::from_bits(dpi_bits);
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                colorContext: ManuallyDrop::new(None),
            };
            match unsafe { self.ctx.CreateBitmap(D2D_SIZE_U { width: size.0, height: size.1 }, None, 0, &props) } {
                Ok(b) => {
                    d.bmp = Some(b);
                    d.size = size;
                    d.dpi_bits = dpi_bits;
                }
                Err(_) => return,
            }
        }
        let db = d.bmp.clone().unwrap();
        unsafe {
            self.ctx.SetTarget(&db);
            self.ctx.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
            self.reset_transform();
            self.halo_fx.SetInput(0, &sb, true);
            let _ = glass::set_f32(&self.halo_fx, D2D1_SHADOW_PROP_BLUR_STANDARD_DEVIATION.0 as u32, sigma);
            let col = [c.r, c.g, c.b, c.a];
            let mut bytes = [0u8; 16];
            for (k, v) in col.iter().enumerate() {
                bytes[k * 4..k * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
            let _ = self.halo_fx.SetValue(D2D1_SHADOW_PROP_COLOR.0 as u32, D2D1_PROPERTY_TYPE_VECTOR4, &bytes);
            if let Ok(out) = self.halo_fx.GetOutput() {
                self.ctx.DrawImage(&out, None, None, D2D1_INTERPOLATION_MODE_LINEAR, D2D1_COMPOSITE_MODE_SOURCE_OVER);
            }
            self.halo_fx.SetInput(0, None::<&ID2D1Image>, false);
        }
        self.layer_end();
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
