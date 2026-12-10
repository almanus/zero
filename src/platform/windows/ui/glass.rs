//! Liquid glass, after the MIT reference github.com/bilalgursen/liquid-glass (its fragment
//! shader, `engine.ts`): CPU-built displacement maps and lighting atlases (pure functions, unit
//! tested) and the Direct2D effect chains that bend, frost, tint and light the video under a shape.
//!
//! * Clear glass (bar, toast, tooltip; the reference's `bent()` + "bezel bend", Glisse's optics as
//!   iOS draws it): within `bevel` of the rim the backdrop is read from further in along the
//!   inward normal, `pull * (1 - sqrt((2 - x) x))` px with x = depth / bevel, so the rim shows a
//!   squeezed, mirrored strip of what lies further in. Red, green and blue are read at
//!   (1 + split), 1 and (1 - split) times that pull (three DisplacementMap passes, one channel
//!   each, summed). A mild blur, vibrancy (saturation > 1) and a tint whose density follows the
//!   local brightness of the backdrop keep text legible. Rim light, bezel shine, inner shading,
//!   top reflection and a warm caustic are a cached lighting atlas.
//! * Card glass (settings sheet, popup, stats; the reference's GlassCard): the rim pulls the
//!   backdrop towards the centre by 6.5 % of the window, falling off as (1 - d / (0.7 half))^12,
//!   then a 3 px frost, saturation 1.5 and a dense tint, a white line just inside the rim, a faint
//!   outline and a two-layer soft drop shadow.
//!
//! Everything here works in device pixels (the caller sets the context DPI to 96 around it).
//! Maps, atlases and shadows are rebuilt only when their size, DPI or look changes; per frame
//! only effect properties and a few draw calls are issued.
use super::layout::Rect;
use super::theme::Color;
use std::mem::ManuallyDrop;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Result;

// ------------------------------------------------------------------ shape maths (px)

#[inline]
pub fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The reference darkens linear colour; on sRGB values the same factor is k^(1/2.2).
#[inline]
fn dim(k: f32) -> f32 {
    k.clamp(0.0, 1.0).powf(1.0 / 2.2)
}

/// Signed distance from (x, y) to the rounded rect [0, w] x [0, h] with corner radius `r`
/// (negative inside) and the outward unit normal there.
pub fn sd_rrect(x: f32, y: f32, w: f32, h: f32, r: f32) -> (f32, f32, f32) {
    let (hx, hy) = (w * 0.5, h * 0.5);
    let r = r.clamp(0.0, hx.min(hy));
    let (px, py) = (x - hx, y - hy);
    let (qx, qy) = (px.abs() - hx + r, py.abs() - hy + r);
    let (d, nx, ny) = if qx > 0.0 && qy > 0.0 {
        let l = (qx * qx + qy * qy).sqrt();
        (l - r, qx / l, qy / l)
    } else if qx > qy {
        (qx - r, 1.0, 0.0)
    } else {
        (qy - r, 0.0, 1.0)
    };
    (d, if px < 0.0 { -nx } else { nx }, if py < 0.0 { -ny } else { ny })
}

/// How the glass bends what lies behind it (all lengths in px).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Bend {
    None,
    /// Clear glass: within `bevel` of the rim the backdrop is read `pull * (1 - sqrt((2 - x) x))`
    /// further in (x = depth / bevel) along the inward normal of a shape whose corners are at
    /// least as round as the bevel is wide.
    Bezel { bevel: f32, pull: f32 },
    /// Card glass: pulled towards the centre by up to (`x`, `y`) at the rim, fading as
    /// (1 - depth / band)^curve. Outside the shape it keeps the rim's pull, so a frost applied
    /// after the bend sees no seam.
    Radial { x: f32, y: f32, band: f32, curve: f32 },
}

impl Bend {
    pub fn max_pull(&self) -> f32 {
        match *self {
            Bend::None => 0.0,
            Bend::Bezel { pull, .. } => pull.abs(),
            Bend::Radial { x, y, .. } => x.abs().max(y.abs()),
        }
    }

    /// Offset (px) at which the backdrop is read for point (x, y) of a w x h rounded rect.
    pub fn at(&self, x: f32, y: f32, w: f32, h: f32, r: f32) -> (f32, f32) {
        match *self {
            Bend::None => (0.0, 0.0),
            Bend::Bezel { bevel, pull } => {
                let (d, nx, ny) = sd_rrect(x, y, w, h, r);
                let rf = r.max(bevel).min(w.min(h) * 0.5);
                let (nx, ny) = if rf > r + 1e-3 {
                    let (_, a, b) = sd_rrect(x, y, w, h, rf);
                    (a, b)
                } else {
                    (nx, ny)
                };
                let t = (-d / bevel.max(1e-3)).clamp(0.0, 1.0);
                let p = pull * (1.0 - ((2.0 - t) * t).sqrt());
                (-nx * p, -ny * p)
            }
            Bend::Radial { x: kx, y: ky, band, curve } => {
                let (d, _, _) = sd_rrect(x, y, w, h, r);
                let base = (1.0 + d.min(0.0) / band.max(1e-3)).clamp(0.0, 1.0);
                if base <= 0.0 {
                    return (0.0, 0.0);
                }
                let k = if curve == curve.round() && curve.abs() < 32.0 { base.powi(curve as i32) } else { base.powf(curve) };
                let (cx, cy) = (x - w * 0.5, y - h * 0.5);
                let l = (cx * cx + cy * cy).sqrt().max(1e-4);
                (-cx / l * k * kx, -cy / l * k * ky)
            }
        }
    }
}

/// A displacement map for D2D's DisplacementMap effect, laid over a w x h shape.
pub struct MapData {
    pub tw: u32,
    pub th: u32,
    /// Shape pixels per texel (cards: the bend is smooth, a coarser map is enough).
    pub k: u32,
    /// Texel (0, 0) starts `margin` px above and left of the shape.
    pub margin: u32,
    /// Channel value v means an offset of (v - 0.5) * scale px.
    pub scale: f32,
    /// Encoded (x, y) per texel, row-major, each 0..1.
    pub texels: Vec<[f32; 2]>,
}

/// Build the map of `bend` for a w x h rounded rect (radius r), covering `margin` px around it.
pub fn build_map(w: f32, h: f32, r: f32, bend: Bend, margin: u32, k: u32) -> MapData {
    let k = k.max(1);
    let m = margin as f32;
    let tw = ((w + 2.0 * m) / k as f32).ceil().max(1.0) as u32;
    let th = ((h + 2.0 * m) / k as f32).ceil().max(1.0) as u32;
    let scale = 2.0 * bend.max_pull() + 2.0;
    let enc = |d: f32| (0.5 + d / scale).clamp(0.0, 1.0);
    let mut texels = vec![[0.5f32, 0.5f32]; (tw * th) as usize];
    // Along the straight part of a bezel the bend depends on y only: one value per row.
    let straight = match bend {
        Bend::Bezel { bevel, .. } => {
            let rf = r.max(bevel).min(w.min(h) * 0.5);
            Some((rf + 1.0, w - rf - 1.0))
        }
        _ => None,
    };
    for j in 0..th {
        let y = (j as f32 + 0.5) * k as f32 - m;
        let row = &mut texels[(j * tw) as usize..((j + 1) * tw) as usize];
        let mut fill: Option<[f32; 2]> = None;
        for (i, t) in row.iter_mut().enumerate() {
            let x = (i as f32 + 0.5) * k as f32 - m;
            if let Some((a, b)) = straight
                && x > a
                && x < b
            {
                if let Some(v) = fill {
                    *t = v;
                    continue;
                }
                let (dx, dy) = bend.at(x, y, w, h, r);
                let v = [enc(dx), enc(dy)];
                fill = Some(v);
                *t = v;
                continue;
            }
            let (dx, dy) = bend.at(x, y, w, h, r);
            *t = [enc(dx), enc(dy)];
        }
    }
    MapData { tw, th, k, margin, scale, texels }
}

/// Strengths of the lighting baked into an atlas (0 = off).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Light {
    /// Inner shading: a dark band just inside the rim, heavier on top/left (reference 0.1).
    pub inner: f32,
    /// Rim light: a ~1 device px line just inside the edge, lit from the top left (reference 0.55).
    pub rim: f32,
    /// Bezel shine: white at the very edge, gone 1.22 DIP in, fading over the unlit corners.
    pub shine: f32,
    /// Top reflection: whiter towards the top (additive).
    pub top: f32,
    /// Warm caustic inside the bottom edge.
    pub caustic: f32,
    /// White line just inside the rim (cards), alpha, and its width in DIPs.
    pub line: f32,
    pub line_w: f32,
    /// Black hairline just outside the rim, alpha.
    pub outline: f32,
}

/// One lighting atlas: a canonical w0 x h0 version of the shape (its middle row and column
/// lie on straight edges, so it can be stretched as a nine-patch) with `margin` px around it.
pub struct AtlasData {
    pub aw: u32,
    pub ah: u32,
    pub margin: u32,
    /// Premultiplied BGRA. Colour may exceed alpha: that is additive light.
    pub bgra: Vec<u8>,
}

/// Canonical size along one axis for a nine-patch whose corner zones reach `c` px in.
pub fn canonical(len: f32, c: f32) -> f32 {
    len.min(2.0 * c.ceil() + 1.0).max(1.0)
}

/// Lighting overlay for a w0 x h0 shape (radius r, px). `dip` = px per DIP, `bevel` = shading
/// bevel (px). Result per pixel: glass * (1 - a) + c, i.e. multiply-and-add in one blend.
pub fn build_atlas(w0: f32, h0: f32, r: f32, dip: f32, bevel: f32, l: &Light, margin: u32) -> AtlasData {
    let m = margin as f32;
    let aw = (w0 + 2.0 * m) as u32;
    let ah = (h0 + 2.0 * m) as u32;
    let mut bgra = vec![0u8; (aw * ah * 4) as usize];
    let bevel = bevel.max(1.0);
    // Light from the upper left.
    let (lx, ly) = (-std::f32::consts::FRAC_1_SQRT_2, -std::f32::consts::FRAC_1_SQRT_2);
    let rim_w = 1.1; // device px, as the reference
    let warm = [1.0f32, 0.92, 0.86];
    for j in 0..ah {
        let y = j as f32 + 0.5 - m;
        for i in 0..aw {
            let x = i as f32 + 0.5 - m;
            let (d, nx, ny) = sd_rrect(x, y, w0, h0, r);
            if d > 1.5 {
                continue;
            }
            let cov = (0.5 - d).clamp(0.0, 1.0);
            let cov_out = ((1.5 - d).clamp(0.0, 1.0) - cov).max(0.0);
            let (up, down, left, right) = ((-ny).max(0.0), ny.max(0.0), (-nx).max(0.0), nx.max(0.0));
            let mut k = 1.0f32;
            let mut c = [0.0f32; 3];
            if cov > 0.0 {
                if l.inner > 0.0 {
                    let band = smoothstep(-0.19 * bevel, -0.024 * bevel, d);
                    k *= dim(1.0 - band * (up + left * 0.6 + right * 0.3 + down * 0.15) * l.inner * 2.2);
                    let deep = smoothstep(-0.73 * bevel, -0.13 * bevel, d);
                    k *= dim(1.0 - deep * left * l.inner * 2.0);
                    let hx = (d + bevel * 0.45) / (bevel * 0.26);
                    let ring = (-hx * hx).exp();
                    k *= dim(1.0 - ring * (right * 0.9 + up * 0.5 + left * 0.4 + down * 0.3) * l.inner * 1.5);
                }
                if l.top > 0.0 {
                    let nyg = (y - h0 * 0.5) / (h0 * 0.5).max(1.0);
                    let t = (1.0 - smoothstep(-0.05, 0.75, nyg)) * l.top;
                    c.iter_mut().for_each(|v| *v += t);
                }
                if l.rim > 0.0 {
                    let line = 1.0 - smoothstep(0.0, rim_w * 1.6, (d + rim_w * 1.8).abs());
                    let cos = nx * lx + ny * ly;
                    let (facing, away) = (cos.max(0.0), (-cos).max(0.0));
                    let w = facing * facing * 0.9 + away * away * 0.55;
                    let v = line * w * l.rim;
                    // The far side is lit by what bounces back: a touch warmer.
                    for (ch, wv) in c.iter_mut().zip([1.0f32, 0.97, 0.94]) {
                        *ch += v * if cos < 0.0 { wv } else { 1.0 };
                    }
                }
                if l.caustic > 0.0 {
                    let z = smoothstep(-0.32 * bevel, -0.06 * bevel, d) * (1.0 - smoothstep(-0.06 * bevel, 0.0, d) * 0.5);
                    let v = z * down * down * l.caustic;
                    for (ch, wv) in c.iter_mut().zip(warm) {
                        *ch += v * wv;
                    }
                }
                if l.line > 0.0 {
                    let lw = (l.line_w * dip).max(0.5);
                    // Coverage of the band [-lw, 0] relative to the shape's own coverage.
                    let inner_cov = (0.5 - (d + lw)).clamp(0.0, 1.0);
                    let t = ((cov - inner_cov) / cov).clamp(0.0, 1.0) * l.line;
                    k *= 1.0 - t;
                    c.iter_mut().for_each(|v| *v = *v * (1.0 - t) + t);
                }
                if l.shine > 0.0 {
                    let to_light = (nx + ny).abs();
                    let along = (-d).max(0.0) / (1.22 * dip * to_light.max(1.0).sqrt());
                    if along < 1.0 {
                        let echo = if nx + ny > 0.0 { 0.75 } else { 1.0 };
                        let t = (l.shine * to_light.min(1.0).powf(1.5) * (1.0 - along.powf(1.5)) * echo).clamp(0.0, 1.0);
                        k *= 1.0 - t;
                        c.iter_mut().for_each(|v| *v = *v * (1.0 - t) + t);
                    }
                }
            }
            let a = ((1.0 - k) * cov + l.outline * cov_out).clamp(0.0, 1.0);
            let px = ((j * aw + i) * 4) as usize;
            let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            bgra[px] = q(c[2] * cov);
            bgra[px + 1] = q(c[1] * cov);
            bgra[px + 2] = q(c[0] * cov);
            bgra[px + 3] = q(a);
        }
    }
    AtlasData { aw, ah, margin, bgra }
}

/// f32 in [0, 1] (no NaN/Inf) to IEEE half bits.
pub fn f16(v: f32) -> u16 {
    let b = v.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xff) as i32 - 127 + 15;
    let mant = b & 0x7f_ffff;
    if exp <= 0 {
        if exp < -10 {
            return sign;
        }
        let m = (mant | 0x80_0000) >> (1 - exp);
        return sign | ((m + 0x1000) >> 13) as u16;
    }
    if exp >= 31 {
        return sign | 0x7c00;
    }
    let h = ((exp as u32) << 10) | (mant >> 13);
    sign | (h + ((mant >> 12) & 1)) as u16
}

// ------------------------------------------------------------------ Direct2D

pub fn set_f32(e: &ID2D1Effect, idx: u32, v: f32) -> Result<()> {
    unsafe { e.SetValue(idx, D2D1_PROPERTY_TYPE_FLOAT, &v.to_le_bytes()) }
}
pub fn set_enum(e: &ID2D1Effect, idx: u32, v: u32) -> Result<()> {
    unsafe { e.SetValue(idx, D2D1_PROPERTY_TYPE_ENUM, &v.to_le_bytes()) }
}
fn set_matrix(e: &ID2D1Effect, m: &[f32; 20]) -> Result<()> {
    let mut out = [0u8; 80];
    for (k, v) in m.iter().enumerate() {
        out[k * 4..k * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    unsafe { e.SetValue(D2D1_COLORMATRIX_PROP_COLOR_MATRIX.0 as u32, D2D1_PROPERTY_TYPE_MATRIX_5X4, &out) }
}
fn set_m3x2(e: &ID2D1Effect, idx: u32, m: [f32; 6]) -> Result<()> {
    let mut out = [0u8; 24];
    for (k, v) in m.iter().enumerate() {
        out[k * 4..k * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    unsafe { e.SetValue(idx, D2D1_PROPERTY_TYPE_MATRIX_3X2, &out) }
}
fn set_color4(e: &ID2D1Effect, idx: u32, c: [f32; 4]) -> Result<()> {
    let mut out = [0u8; 16];
    for (k, v) in c.iter().enumerate() {
        out[k * 4..k * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    unsafe { e.SetValue(idx, D2D1_PROPERTY_TYPE_VECTOR4, &out) }
}

const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];

/// Vibrancy: mix(luma, rgb, s). Row-major 5x4 (rows: input R, G, B, A, offset; columns: output R, G, B, A).
pub fn saturation_matrix(s: f32) -> [f32; 20] {
    let i = 1.0 - s;
    let mut m = [0.0f32; 20];
    for row in 0..3 {
        for col in 0..3 {
            m[row * 4 + col] = LUMA[row] * i + if row == col { s } else { 0.0 };
        }
    }
    m[15] = 1.0;
    m
}

/// Output channel `c` of the saturation matrix only; alpha 1 on the red pass, 0 on the others,
/// so the three passes add up to one opaque picture.
fn channel_matrix(s: f32, c: usize) -> [f32; 20] {
    let full = saturation_matrix(s);
    let mut m = [0.0f32; 20];
    for row in 0..3 {
        m[row * 4 + c] = full[row * 4 + c];
    }
    m[19] = if c == 0 { 1.0 } else { 0.0 };
    m
}

/// Tint whose alpha follows the backdrop's luma: `a0` over black, `a1` over white.
fn adapt_matrix(tint: Color, a0: f32, a1: f32) -> [f32; 20] {
    let mut m = [0.0f32; 20];
    for (row, w) in LUMA.iter().enumerate() {
        m[row * 4 + 3] = (a1 - a0) * w;
    }
    m[16] = tint.r;
    m[17] = tint.g;
    m[18] = tint.b;
    m[19] = a0;
    m
}

fn effect(ctx: &ID2D1DeviceContext, clsid: &windows::core::GUID) -> Result<ID2D1Effect> {
    unsafe { ctx.CreateEffect(clsid) }
}

fn gaussian(ctx: &ID2D1DeviceContext, input: &ID2D1Image) -> Result<ID2D1Effect> {
    let b = effect(ctx, &CLSID_D2D1GaussianBlur)?;
    set_enum(&b, D2D1_GAUSSIANBLUR_PROP_OPTIMIZATION.0 as u32, D2D1_GAUSSIANBLUR_OPTIMIZATION_SPEED.0 as u32)?;
    set_enum(&b, D2D1_GAUSSIANBLUR_PROP_BORDER_MODE.0 as u32, D2D1_BORDER_MODE_HARD.0 as u32)?;
    unsafe { b.SetInput(0, input, true) };
    Ok(b)
}

fn image_brush(ctx: &ID2D1DeviceContext, img: &ID2D1Image) -> Result<ID2D1ImageBrush> {
    let props = D2D1_IMAGE_BRUSH_PROPERTIES {
        sourceRectangle: D2D_RECT_F { left: 0.0, top: 0.0, right: 1.0, bottom: 1.0 },
        extendModeX: D2D1_EXTEND_MODE_CLAMP,
        extendModeY: D2D1_EXTEND_MODE_CLAMP,
        interpolationMode: D2D1_INTERPOLATION_MODE_LINEAR,
    };
    unsafe { ctx.CreateImageBrush(img, &props, None) }
}

fn displacement(ctx: &ID2D1DeviceContext, input: &ID2D1Image, map: &ID2D1Image) -> Result<ID2D1Effect> {
    let d = effect(ctx, &CLSID_D2D1DisplacementMap)?;
    set_enum(&d, D2D1_DISPLACEMENTMAP_PROP_X_CHANNEL_SELECT.0 as u32, D2D1_CHANNEL_SELECTOR_R.0 as u32)?;
    set_enum(&d, D2D1_DISPLACEMENTMAP_PROP_Y_CHANNEL_SELECT.0 as u32, D2D1_CHANNEL_SELECTOR_G.0 as u32)?;
    unsafe {
        d.SetInput(0, input, true);
        d.SetInput(1, map, true);
    }
    Ok(d)
}

/// Matrix3x2 helpers (row vectors: p' = p * M; [m11 m12 m21 m22 dx dy]).
pub fn mat_scale_about(s: f32, cx: f32, cy: f32) -> [f32; 6] {
    [s, 0.0, 0.0, s, cx * (1.0 - s), cy * (1.0 - s)]
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Bezel bend with colour split, mild blur, adaptive tint.
    Clear,
    /// Radial bend, frost after the bend, fixed tint.
    Card,
}

/// A nine-patch bitmap (lighting atlas or drop shadow) and the canonical shape it was built for.
pub struct Patch {
    pub bmp: ID2D1Bitmap1,
    pub key: u64,
    pub aw: f32,
    pub ah: f32,
    pub w0: f32,
    pub h0: f32,
    /// Offset of the canonical shape's top-left inside the atlas (its margin).
    pub ox: f32,
    pub oy: f32,
}

/// Draw a nine-patch so that its canonical shape covers `r` (px). Needs aliased antialiasing
/// on the context so the pieces abut without seams.
pub fn draw_patch(ctx: &ID2D1DeviceContext, p: &Patch, r: Rect, opacity: f32) {
    if opacity <= 0.0 {
        return;
    }
    let sx = (r.w - p.w0 + 1.0).max(1.0);
    let sy = (r.h - p.h0 + 1.0).max(1.0);
    let cx = p.ox + (p.w0 * 0.5).floor();
    let cy = p.oy + (p.h0 * 0.5).floor();
    let x0 = r.x - p.ox;
    let y0 = r.y - p.oy;
    // (src start, src end, dst start, dst end) per column / row; one piece when nothing stretches.
    let cols: [(f32, f32, f32, f32); 3] = if sx <= 1.0 {
        [(0.0, p.aw, x0, x0 + p.aw), (0.0, 0.0, 0.0, 0.0), (0.0, 0.0, 0.0, 0.0)]
    } else {
        [(0.0, cx, x0, x0 + cx), (cx, cx + 1.0, x0 + cx, x0 + cx + sx), (cx + 1.0, p.aw, x0 + cx + sx, x0 + sx - 1.0 + p.aw)]
    };
    let rows: [(f32, f32, f32, f32); 3] = if sy <= 1.0 {
        [(0.0, p.ah, y0, y0 + p.ah), (0.0, 0.0, 0.0, 0.0), (0.0, 0.0, 0.0, 0.0)]
    } else {
        [(0.0, cy, y0, y0 + cy), (cy, cy + 1.0, y0 + cy, y0 + cy + sy), (cy + 1.0, p.ah, y0 + cy + sy, y0 + sy - 1.0 + p.ah)]
    };
    for row in rows {
        if row.1 <= row.0 {
            continue;
        }
        for col in cols {
            if col.1 <= col.0 {
                continue;
            }
            let src = D2D_RECT_F { left: col.0, top: row.0, right: col.1, bottom: row.1 };
            let dst = D2D_RECT_F { left: col.2, top: row.2, right: col.3, bottom: row.3 };
            unsafe { ctx.DrawBitmap(&p.bmp, Some(&dst), opacity, D2D1_INTERPOLATION_MODE_LINEAR, Some(&src), None) };
        }
    }
}

fn bitmap_props(format: DXGI_FORMAT, target: bool) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: if target { D2D1_BITMAP_OPTIONS_TARGET } else { D2D1_BITMAP_OPTIONS_NONE },
        colorContext: ManuallyDrop::new(None),
    }
}

/// Upload a lighting atlas built by `build_atlas`.
pub fn atlas_patch(ctx: &ID2D1DeviceContext, a: &AtlasData, w0: f32, h0: f32, key: u64) -> Result<Patch> {
    let bmp = unsafe { ctx.CreateBitmap(D2D_SIZE_U { width: a.aw, height: a.ah }, Some(a.bgra.as_ptr() as _), a.aw * 4, &bitmap_props(DXGI_FORMAT_B8G8R8A8_UNORM, false))? };
    let m = a.margin as f32;
    Ok(Patch { bmp, key, aw: a.aw as f32, ah: a.ah as f32, w0, h0, ox: m, oy: m })
}

/// One drop-shadow layer: vertical offset, Gaussian sigma (px) and black alpha.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct ShadowLayer {
    pub dy: f32,
    pub sigma: f32,
    pub alpha: f32,
}

/// Render the drop shadow of a w0 x h0 rounded rect (px) into a nine-patch, the shape itself
/// cut out (an outer shadow never paints inside its own box). Switches the target; the caller
/// restores it. World transform must be identity.
#[allow(clippy::too_many_arguments)]
pub fn shadow_patch(ctx: &ID2D1DeviceContext, fx: &ID2D1Effect, brush: &ID2D1SolidColorBrush, w0: f32, h0: f32, r: f32, layers: &[ShadowLayer], key: u64) -> Result<Patch> {
    let reach = layers.iter().map(|l| 3.0 * l.sigma + l.dy.abs()).fold(0.0f32, f32::max);
    let m = (reach + 2.0).ceil();
    let aw = (w0 + 2.0 * m) as u32;
    let ah = (h0 + 2.0 * m) as u32;
    let size = D2D_SIZE_U { width: aw, height: ah };
    let shape = unsafe { ctx.CreateBitmap(size, None, 0, &bitmap_props(DXGI_FORMAT_B8G8R8A8_UNORM, true))? };
    let bmp = unsafe { ctx.CreateBitmap(size, None, 0, &bitmap_props(DXGI_FORMAT_B8G8R8A8_UNORM, true))? };
    let clear = D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 };
    unsafe {
        ctx.SetTarget(&shape);
        ctx.Clear(Some(&clear));
        brush.SetColor(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 1.0 });
        let rr = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: m, top: m, right: m + w0, bottom: m + h0 }, radiusX: r, radiusY: r };
        ctx.FillRoundedRectangle(&rr, brush);
        ctx.SetTarget(&bmp);
        ctx.Clear(Some(&clear));
        fx.SetInput(0, &shape, true);
        for l in layers {
            if l.alpha <= 0.0 {
                continue;
            }
            set_f32(fx, D2D1_SHADOW_PROP_BLUR_STANDARD_DEVIATION.0 as u32, l.sigma.max(0.1))?;
            set_color4(fx, D2D1_SHADOW_PROP_COLOR.0 as u32, [0.0, 0.0, 0.0, l.alpha])?;
            let out = fx.GetOutput()?;
            ctx.DrawImage(&out, Some(&super::gfx::v2(0.0, l.dy)), None, D2D1_INTERPOLATION_MODE_LINEAR, D2D1_COMPOSITE_MODE_SOURCE_OVER);
        }
        ctx.DrawImage(&shape, None, None, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, D2D1_COMPOSITE_MODE_DESTINATION_OUT);
        fx.SetInput(0, None::<&ID2D1Image>, false);
    }
    Ok(Patch { bmp, key, aw: aw as f32, ah: ah as f32, w0, h0, ox: m, oy: m })
}

/// One glass surface: its effect chain (built once) and its cached map, atlas and shadow.
pub struct Chain {
    map_fx: Option<ID2D1Effect>,
    disp: Vec<ID2D1Effect>,
    _iso: Vec<ID2D1Effect>,
    _comp: Option<ID2D1Effect>,
    blur: ID2D1Effect,
    sat: Option<ID2D1Effect>,
    brush: ID2D1ImageBrush,
    adapt_blur: Option<ID2D1Effect>,
    adapt_fx: Option<ID2D1Effect>,
    _adapt_over: Option<ID2D1Effect>,
    adapt_key: [u32; 6],
    sigma: f32,
    adapt_sigma: f32,
    sat_value: f32,
    map: Option<ID2D1Bitmap1>,
    map_key: u64,
    map_k: f32,
    map_m: f32,
    map_scale: f32,
    split: f32,
    map_xform: [f32; 6],
    disp_scale: f32,
}

impl Chain {
    /// `src`: the captured back buffer, edge-clamped. `split`: colour split (clear glass).
    pub fn new(ctx: &ID2D1DeviceContext, src: &ID2D1Image, kind: Kind, saturation: f32, split: f32, f16_maps: bool) -> Result<Chain> {
        let map_fx = {
            let t = effect(ctx, &CLSID_D2D12DAffineTransform)?;
            set_enum(&t, D2D1_2DAFFINETRANSFORM_PROP_INTERPOLATION_MODE.0 as u32, D2D1_2DAFFINETRANSFORM_INTERPOLATION_MODE_LINEAR.0 as u32)?;
            if f16_maps {
                // Keep the map's precision through the transform (8-bit intermediates would quantise it).
                let _ = set_enum(&t, D2D1_PROPERTY_PRECISION.0 as u32, D2D1_BUFFER_PRECISION_16BPC_FLOAT.0 as u32);
            }
            Some(t)
        };
        let mut disp = Vec::new();
        let mut iso = Vec::new();
        let mut comp = None;
        let (blur, sat, out): (ID2D1Effect, Option<ID2D1Effect>, ID2D1Image);
        unsafe {
            match kind {
                Kind::Clear if split <= 0.0 => {
                    // No colour split (small glass, where it would not show): one bend pass.
                    let b = gaussian(ctx, src)?;
                    let d = displacement(ctx, &b.GetOutput()?, &map_fx.as_ref().unwrap().GetOutput()?)?;
                    let s = effect(ctx, &CLSID_D2D1ColorMatrix)?;
                    set_matrix(&s, &saturation_matrix(saturation))?;
                    s.SetValue(D2D1_COLORMATRIX_PROP_CLAMP_OUTPUT.0 as u32, D2D1_PROPERTY_TYPE_BOOL, &1u32.to_le_bytes())?;
                    s.SetInput(0, &d.GetOutput()?, true);
                    disp.push(d);
                    out = s.GetOutput()?;
                    blur = b;
                    sat = Some(s);
                }
                Kind::Clear => {
                    let b = gaussian(ctx, src)?;
                    let bo = b.GetOutput()?;
                    let mo = map_fx.as_ref().unwrap().GetOutput()?;
                    let c = effect(ctx, &CLSID_D2D1Composite)?;
                    set_enum(&c, D2D1_COMPOSITE_PROP_MODE.0 as u32, D2D1_COMPOSITE_MODE_PLUS.0 as u32)?;
                    c.SetInputCount(3)?;
                    for ch in 0..3 {
                        let d = displacement(ctx, &bo, &mo)?;
                        let m = effect(ctx, &CLSID_D2D1ColorMatrix)?;
                        set_matrix(&m, &channel_matrix(saturation, ch))?;
                        set_enum(&m, D2D1_COLORMATRIX_PROP_ALPHA_MODE.0 as u32, D2D1_COLORMATRIX_ALPHA_MODE_STRAIGHT.0 as u32)?;
                        m.SetValue(D2D1_COLORMATRIX_PROP_CLAMP_OUTPUT.0 as u32, D2D1_PROPERTY_TYPE_BOOL, &1u32.to_le_bytes())?;
                        m.SetInput(0, &d.GetOutput()?, true);
                        c.SetInput(ch as u32, &m.GetOutput()?, true);
                        disp.push(d);
                        iso.push(m);
                    }
                    out = c.GetOutput()?;
                    comp = Some(c);
                    blur = b;
                    sat = None;
                }
                Kind::Card => {
                    let pre: ID2D1Image = if let Some(t) = &map_fx {
                        let d = displacement(ctx, src, &t.GetOutput()?)?;
                        let o = d.GetOutput()?;
                        disp.push(d);
                        o
                    } else {
                        src.clone()
                    };
                    let b = gaussian(ctx, &pre)?;
                    let s = effect(ctx, &CLSID_D2D1ColorMatrix)?;
                    set_matrix(&s, &saturation_matrix(saturation))?;
                    s.SetValue(D2D1_COLORMATRIX_PROP_CLAMP_OUTPUT.0 as u32, D2D1_PROPERTY_TYPE_BOOL, &1u32.to_le_bytes())?;
                    s.SetInput(0, &b.GetOutput()?, true);
                    out = s.GetOutput()?;
                    blur = b;
                    sat = Some(s);
                }
            }
        }
        // Clear glass: the adaptive tint is composited over the glass inside the same graph,
        // so the surface is one brush and one fill.
        let (adapt_blur, adapt_fx, adapt_over, out) = if kind == Kind::Clear {
            let b = gaussian(ctx, src)?;
            let m = effect(ctx, &CLSID_D2D1ColorMatrix)?;
            let over = effect(ctx, &CLSID_D2D1Composite)?;
            unsafe {
                m.SetValue(D2D1_COLORMATRIX_PROP_CLAMP_OUTPUT.0 as u32, D2D1_PROPERTY_TYPE_BOOL, &1u32.to_le_bytes())?;
                m.SetInput(0, &b.GetOutput()?, true);
                set_enum(&over, D2D1_COMPOSITE_PROP_MODE.0 as u32, D2D1_COMPOSITE_MODE_SOURCE_OVER.0 as u32)?;
                over.SetInput(0, &out, true);
                over.SetInput(1, &m.GetOutput()?, true);
                let o = over.GetOutput()?;
                (Some(b), Some(m), Some(over), o)
            }
        } else {
            (None, None, None, out)
        };
        let brush = image_brush(ctx, &out)?;
        Ok(Chain {
            map_fx,
            disp,
            _iso: iso,
            _comp: comp,
            blur,
            sat,
            brush,
            adapt_blur,
            adapt_fx,
            _adapt_over: adapt_over,
            adapt_key: [0; 6],
            sigma: -1.0,
            adapt_sigma: -1.0,
            sat_value: saturation,
            map: None,
            map_key: 0,
            map_k: 1.0,
            map_m: 0.0,
            map_scale: 0.0,
            split,
            map_xform: [0.0; 6],
            disp_scale: -1.0,
        })
    }

    pub fn set_saturation(&mut self, s: f32) {
        if s == self.sat_value {
            return;
        }
        self.sat_value = s;
        if let Some(e) = &self.sat {
            let _ = set_matrix(e, &saturation_matrix(s));
        }
        for (ch, e) in self._iso.iter().enumerate() {
            let _ = set_matrix(e, &channel_matrix(s, ch));
        }
    }

    /// (Re)build the displacement map when the shape or bend changed. False when there is none
    /// (the caller then draws a denser tint instead of the backdrop).
    #[allow(clippy::too_many_arguments)]
    pub fn ensure_map(&mut self, ctx: &ID2D1DeviceContext, f16_maps: bool, w: f32, h: f32, r: f32, bend: Bend, margin: u32, key: u64) -> bool {
        if self.map_fx.is_none() || matches!(bend, Bend::None) {
            return false;
        }
        if self.map.is_some() && self.map_key == key {
            return true;
        }
        self.map = None;
        // The radial bend is smooth: a texel every few px is plenty (bilinear upsampled).
        let k = match bend {
            Bend::Radial { band, .. } => ((band / 40.0).floor() as u32).clamp(1, 4),
            _ => 1,
        };
        let md = build_map(w, h, r, bend, margin, k);
        let size = D2D_SIZE_U { width: md.tw, height: md.th };
        let bmp = if f16_maps {
            let mut data = Vec::with_capacity(md.texels.len() * 4);
            let (half, one) = (f16(0.5), f16(1.0));
            for t in &md.texels {
                data.extend_from_slice(&[f16(t[0]), f16(t[1]), half, one]);
            }
            unsafe { ctx.CreateBitmap(size, Some(data.as_ptr() as _), md.tw * 8, &bitmap_props(DXGI_FORMAT_R16G16B16A16_FLOAT, false)) }
        } else {
            let mut data = Vec::with_capacity(md.texels.len() * 4);
            for t in &md.texels {
                data.extend_from_slice(&[128, (t[1] * 255.0 + 0.5) as u8, (t[0] * 255.0 + 0.5) as u8, 255]);
            }
            unsafe { ctx.CreateBitmap(size, Some(data.as_ptr() as _), md.tw * 4, &bitmap_props(DXGI_FORMAT_B8G8R8A8_UNORM, false)) }
        };
        let Ok(bmp) = bmp else { return false };
        if let Some(t) = &self.map_fx {
            unsafe { t.SetInput(0, &bmp, true) };
        }
        self.map = Some(bmp);
        self.map_key = key;
        self.map_k = md.k as f32;
        self.map_m = md.margin as f32;
        self.map_scale = md.scale;
        true
    }

    /// Tint of clear glass: `tint` colour, alpha `a0` over a black backdrop .. `a1` over white,
    /// judged on a `sigma` px blur of the backdrop.
    pub fn set_adapt(&mut self, tint: Color, a0: f32, a1: f32, sigma: f32) {
        let key = [tint.r.to_bits(), tint.g.to_bits(), tint.b.to_bits(), a0.to_bits(), a1.to_bits(), 1];
        if let Some(m) = &self.adapt_fx
            && key != self.adapt_key
        {
            let _ = set_matrix(m, &adapt_matrix(tint, a0, a1));
            self.adapt_key = key;
        }
        if let Some(b) = &self.adapt_blur
            && sigma != self.adapt_sigma
        {
            let _ = set_f32(b, D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32, sigma.max(0.0));
            self.adapt_sigma = sigma;
        }
    }

    /// Fill the shape `r` (px, radius `rad`) with the bent, frosted, vivid backdrop, then the
    /// adaptive tint (clear glass). `world` is the context's current transform (spring scale):
    /// the backdrop stays registered with the video underneath, the map follows the shape.
    pub fn fill(&mut self, ctx: &ID2D1DeviceContext, r: Rect, rad: f32, alpha: f32, sigma: f32, world: [f32; 6]) {
        if sigma != self.sigma {
            let _ = set_f32(&self.blur, D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32, sigma.max(0.0));
            self.sigma = sigma;
        }
        let s = world[0];
        let (cx, cy) = if (s - 1.0).abs() > 1e-6 { (world[4] / (1.0 - s), world[5] / (1.0 - s)) } else { (0.0, 0.0) };
        // Effect properties are only set when they change: every SetValue invalidates the
        // effect graph D2D has prepared, a static surface then costs a few draw calls.
        if let Some(t) = &self.map_fx {
            let k = self.map_k;
            let (ox, oy) = (r.x - self.map_m, r.y - self.map_m);
            let m = [k * s, 0.0, 0.0, k * s, ox * s + cx * (1.0 - s), oy * s + cy * (1.0 - s)];
            if m != self.map_xform {
                let _ = set_m3x2(t, D2D1_2DAFFINETRANSFORM_PROP_TRANSFORM_MATRIX.0 as u32, m);
                self.map_xform = m;
            }
            let disp_scale = self.map_scale * s;
            if disp_scale != self.disp_scale {
                let scales: &[f32] = if self.disp.len() == 3 { &[1.0 + self.split, 1.0, 1.0 - self.split] } else { &[1.0] };
                for (d, f) in self.disp.iter().zip(scales) {
                    let _ = set_f32(d, D2D1_DISPLACEMENTMAP_PROP_SCALE.0 as u32, disp_scale * f);
                }
                self.disp_scale = disp_scale;
            }
        }
        let sr = r.inflate(2.0, 2.0);
        let src = D2D_RECT_F { left: sr.x, top: sr.y, right: sr.right(), bottom: sr.bottom() };
        // Brush space -> world -> device must be a pure translation: undo the world's scale.
        let inv = 1.0 / s;
        let bt = [inv, 0.0, 0.0, inv, sr.x * inv + cx * (1.0 - inv), sr.y * inv + cy * (1.0 - inv)];
        let rr = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: r.x, top: r.y, right: r.right(), bottom: r.bottom() }, radiusX: rad, radiusY: rad };
        unsafe {
            let b = &self.brush;
            b.SetSourceRectangle(&src);
            b.SetTransform(&super::gfx::m3x2(bt));
            b.SetOpacity(alpha);
            ctx.FillRoundedRectangle(&rr, b);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_rect_distance() {
        let (d, nx, ny) = sd_rrect(50.0, 0.0, 100.0, 40.0, 20.0);
        assert!(d.abs() < 1e-4 && nx == 0.0 && ny == -1.0);
        let (d, ..) = sd_rrect(50.0, 20.0, 100.0, 40.0, 20.0);
        assert!((d + 20.0).abs() < 1e-4);
        // Corner: the normal points diagonally out.
        let (d, nx, ny) = sd_rrect(0.0, 0.0, 100.0, 40.0, 20.0);
        assert!((d - (20.0 * std::f32::consts::SQRT_2 - 20.0)).abs() < 1e-3);
        assert!(nx < -0.7 && ny < -0.7);
        let (d, nx, _) = sd_rrect(110.0, 20.0, 100.0, 40.0, 20.0);
        assert!((d - 10.0).abs() < 1e-4 && nx == 1.0);
    }

    #[test]
    fn bezel_bend_profile() {
        let b = Bend::Bezel { bevel: 10.0, pull: 10.0 };
        // On the top edge: full pull, straight down (inwards).
        let (dx, dy) = b.at(100.0, 0.0, 200.0, 44.0, 22.0);
        assert!(dx.abs() < 1e-4 && (dy - 10.0).abs() < 1e-3, "{dx} {dy}");
        // Half way through the bevel: pull * (1 - sqrt(0.75)).
        let (_, dy) = b.at(100.0, 5.0, 200.0, 44.0, 22.0);
        assert!((dy - 10.0 * (1.0 - 0.75f32.sqrt())).abs() < 1e-3);
        // Deeper than the bevel: untouched.
        assert_eq!(b.at(100.0, 15.0, 200.0, 44.0, 22.0), (0.0, 0.0));
        // Left end cap, half a px in: pulled to the right, by the profile's steep start.
        let (dx, dy) = b.at(0.5, 22.0, 200.0, 44.0, 22.0);
        assert!((dx - 10.0 * (1.0 - (1.95f32 * 0.05).sqrt())).abs() < 1e-3 && dy.abs() < 1e-3, "{dx} {dy}");
    }

    #[test]
    fn radial_bend_points_to_centre() {
        let b = Bend::Radial { x: 100.0, y: 60.0, band: 50.0, curve: 12.0 };
        let (dx, dy) = b.at(0.0, 100.0, 400.0, 200.0, 16.0);
        assert!((dx - 100.0).abs() < 1e-2 && dy.abs() < 1e-3);
        let (dx, dy) = b.at(200.0, 0.0, 400.0, 200.0, 16.0);
        assert!(dx.abs() < 1e-3 && (dy - 60.0).abs() < 1e-2);
        // Falls off as (1 - d / band)^12.
        let (_, dy) = b.at(200.0, 10.0, 400.0, 200.0, 16.0);
        assert!((dy - 60.0 * 0.8f32.powi(12)).abs() < 1e-2);
        assert_eq!(b.at(200.0, 100.0, 400.0, 200.0, 16.0), (0.0, 0.0));
        // Outside the shape the rim's pull carries on.
        let (_, dy) = b.at(200.0, -3.0, 400.0, 200.0, 16.0);
        assert!((dy - 60.0).abs() < 1e-2);
    }

    #[test]
    fn map_encodes_and_fills_rows() {
        let b = Bend::Bezel { bevel: 13.0, pull: 13.0 };
        let m = build_map(300.0, 44.0, 22.0, b, 2, 1);
        assert_eq!((m.tw, m.th), (304, 48));
        assert!((m.scale - 28.0).abs() < 1e-4);
        for (j, row) in m.texels.chunks(m.tw as usize).enumerate() {
            for (i, t) in row.iter().enumerate() {
                let (x, y) = (i as f32 + 0.5 - 2.0, j as f32 + 0.5 - 2.0);
                let (dx, dy) = b.at(x, y, 300.0, 44.0, 22.0);
                assert!((t[0] - (0.5 + dx / m.scale)).abs() < 1e-5 && (t[1] - (0.5 + dy / m.scale)).abs() < 1e-5, "texel {i},{j}");
            }
        }
        // Centre texels are exactly neutral.
        assert_eq!(m.texels[(24 * m.tw + 150) as usize], [0.5, 0.5]);
    }

    #[test]
    fn atlas_lights_top_left_more_than_top_right() {
        let l = Light { rim: 0.55, shine: 0.6, inner: 0.1, ..Default::default() };
        let a = build_atlas(61.0, 44.0, 22.0, 1.0, 18.0, &l, 2);
        let px = |x: u32, y: u32| {
            let i = ((y * a.aw + x) * 4) as usize;
            [a.bgra[i], a.bgra[i + 1], a.bgra[i + 2], a.bgra[i + 3]]
        };
        // Top-left vs top-right of the end caps, one pixel inside the rim.
        let tl = px(2 + 7, 2 + 7);
        let tr = px(2 + 61 - 8, 2 + 7);
        assert!(tl[2] as u32 > tr[2] as u32 + 20, "{tl:?} {tr:?}");
        // Deep inside: nothing.
        assert_eq!(px(2 + 30, 2 + 22), [0, 0, 0, 0]);
        // Well outside: nothing.
        assert_eq!(px(0, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn half_floats() {
        assert_eq!(f16(0.0), 0);
        assert_eq!(f16(0.5), 0x3800);
        assert_eq!(f16(1.0), 0x3c00);
        assert_eq!(f16(0.25), 0x3400);
        assert_eq!(f16(0.75), 0x3a00);
    }

    #[test]
    fn matrices() {
        let m = saturation_matrix(1.0);
        for r in 0..3 {
            for c in 0..3 {
                assert!((m[r * 4 + c] - if r == c { 1.0 } else { 0.0 }).abs() < 1e-6);
            }
        }
        // The three channel passes add up to the full matrix and an alpha of 1.
        let full = saturation_matrix(1.5);
        let mut sum = [0.0f32; 20];
        for c in 0..3 {
            for (s, v) in sum.iter_mut().zip(channel_matrix(1.5, c)) {
                *s += v;
            }
        }
        for k in 0..12 {
            assert!((sum[k] - full[k]).abs() < 1e-6);
        }
        assert_eq!(sum[19], 1.0);
        let a = adapt_matrix(Color { r: 0.0, g: 0.0, b: 0.0, a: 1.0 }, 0.2, 0.5);
        let alpha_white = a[3] + a[7] + a[11] + a[19];
        assert!((alpha_white - 0.5).abs() < 1e-5 && (a[19] - 0.2).abs() < 1e-6);
    }
}
