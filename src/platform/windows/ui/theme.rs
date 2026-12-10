//! Colours for dark and light appearance (Apple system palette where it applies) and the
//! liquid glass looks of every surface.
use super::glass::{Light, ShadowLayer};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

pub const fn rgba(hex: u32, a: f32) -> Color {
    Color { r: ((hex >> 16) & 0xff) as f32 / 255.0, g: ((hex >> 8) & 0xff) as f32 / 255.0, b: (hex & 0xff) as f32 / 255.0, a }
}

pub const fn rgb(hex: u32) -> Color {
    rgba(hex, 1.0)
}

impl Color {
    #[inline]
    pub fn mul_a(self, k: f32) -> Color {
        Color { a: self.a * k, ..self }
    }
    #[inline]
    pub fn lerp(self, o: Color, t: f32) -> Color {
        Color { r: self.r + (o.r - self.r) * t, g: self.g + (o.g - self.g) * t, b: self.b + (o.b - self.b) * t, a: self.a + (o.a - self.a) * t }
    }
    /// Mix toward white (k > 0) or black (k < 0), keeping alpha.
    pub fn shade(self, k: f32) -> Color {
        let t = if k >= 0.0 { rgba(0xffffff, self.a) } else { rgba(0x000000, self.a) };
        self.lerp(t, k.abs())
    }
}

pub const WHITE: Color = rgb(0xffffff);
pub const BLACK: Color = rgb(0x000000);

/// How a surface bends what lies behind it (resolved to px per shape by `Gfx::glass`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LookBend {
    None,
    /// Bezel bend: bevel = min(0.3 * shorter side, 36 DIP), pull at the edge = refraction / 2 * bevel.
    Bezel { refraction: f32 },
    /// Radial card bend: `frac` of the window per axis at the rim, band = `depth` * shorter half.
    Radial { frac: f32, depth: f32, curve: f32 },
}

/// One glass surface's material, in DIPs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub bend: LookBend,
    /// Backdrop blur (Gaussian sigma, DIPs). Clear glass: before the bend; cards: after it.
    pub blur: f32,
    /// Vibrancy (mix(luma, rgb, s)).
    pub saturation: f32,
    /// Tint: a fixed colour, or (clear glass) a colour whose alpha follows the backdrop.
    pub tint: Color,
    /// Clear glass: tint alpha over a black .. white backdrop, judged on a `adapt_blur` blur.
    pub adapt: Option<(f32, f32)>,
    pub adapt_blur: f32,
    pub light: Light,
    /// Shading bevel as a share of the shorter side (reference: 0.42).
    pub bevel: f32,
    pub shadow: [ShadowLayer; 2],
    /// Draw the backdrop (false: tint and light only, e.g. hover pills, stopwatch).
    pub backdrop: bool,
}

impl Look {
    /// How far around the shape the captured backdrop must reach (DIPs).
    pub fn margin(&self) -> f32 {
        3.0 * self.blur.max(if self.adapt.is_some() { self.adapt_blur } else { 0.0 }) + 3.0
    }
}

pub struct Theme {
    pub dark: bool,
    pub text: Color,
    pub text2: Color,
    pub text3: Color,
    pub separator: Color,
    pub card: Color,
    pub control: Color,
    pub control_hover: Color,
    pub seg_selected: Color,
    pub toggle_off: Color,
    pub track: Color,
    pub hover: Color,
    pub pressed: Color,
    pub dim: Color,
    pub dot_ok: Color,
    pub green: Color,
    pub amber: Color,
    pub accent: Color,
    pub red: Color,
    /// Soft shadow under the bar's label and icons (legibility over bright video).
    pub halo: Color,
    /// Pressed glass bubble behind a bar icon (hovered: `bubble`).
    pub pill_pressed: Color,
    /// Highlighted item of the Choice popup.
    pub popup_hl: Color,
    pub bar: Look,
    pub toast: Look,
    pub sheet: Look,
    pub popup: Look,
    pub stats: Look,
    pub clock: Look,
    pub bubble: Look,
}

const NO_SHADOW: [ShadowLayer; 2] = [ShadowLayer { dy: 0.0, sigma: 0.0, alpha: 0.0 }, ShadowLayer { dy: 0.0, sigma: 0.0, alpha: 0.0 }];

/// Clear glass (bar, toast, tooltip): bezel bend as the reference's buttons (refraction 2: the
/// pull at the very edge equals the bevel), colour split 0.12, a 1 DIP blur (the reference reads
/// the bend at a low mip in the middle, a softer one at the rim), vibrancy 1.5.
const fn clear(tint: Color, adapt: (f32, f32), light: Light) -> Look {
    Look {
        bend: LookBend::Bezel { refraction: 2.0 },
        blur: 1.0,
        saturation: 1.5,
        tint,
        adapt: Some(adapt),
        adapt_blur: 10.0,
        light,
        bevel: 0.42,
        shadow: [ShadowLayer { dy: 2.0, sigma: 3.0, alpha: 0.10 }, ShadowLayer { dy: 8.0, sigma: 14.0, alpha: 0.12 }],
        backdrop: true,
    }
}

/// Card glass (GlassCard): radial bend 6.5 % of the window, band 0.7 of the shorter half,
/// curve 12, `blur` frost (reference 3 px), saturation 1.5; the CSS drop shadow's two layers.
const fn card(tint: Color, light: Light, blur: f32) -> Look {
    Look {
        bend: LookBend::Radial { frac: 0.065, depth: 0.7, curve: 12.0 },
        blur,
        saturation: 1.5,
        tint,
        adapt: None,
        adapt_blur: 0.0,
        light,
        bevel: 0.42,
        shadow: [ShadowLayer { dy: 16.5, sigma: 18.0, alpha: 0.08 }, ShadowLayer { dy: 26.4, sigma: 27.95, alpha: 0.08 }],
        backdrop: true,
    }
}

const CLEAR_LIGHT: Light = Light { inner: 0.10, rim: 0.55, shine: 0.60, top: 0.05, caustic: 0.08, line: 0.0, line_w: 0.0, outline: 0.10 };
const CLEAR_LIGHT_L: Light = Light { inner: 0.12, rim: 0.55, shine: 0.75, top: 0.04, caustic: 0.06, line: 0.0, line_w: 0.0, outline: 0.07 };
const CARD_LIGHT: Light = Light { inner: 0.0, rim: 0.0, shine: 0.30, top: 0.0, caustic: 0.0, line: 0.45, line_w: 0.95, outline: 0.17 };
const STATS_LIGHT: Light = Light { line: 0.30, ..CARD_LIGHT };
const CARD_LIGHT_L: Light = Light { inner: 0.0, rim: 0.0, shine: 0.0, top: 0.0, caustic: 0.0, line: 0.0, line_w: 0.95, outline: 0.07 };
const BUBBLE_LIGHT: Light = Light { inner: 0.06, rim: 0.45, shine: 0.55, top: 0.05, caustic: 0.05, line: 0.0, line_w: 0.0, outline: 0.0 };

const fn tinted(tint: Color, light: Light) -> Look {
    Look { bend: LookBend::None, blur: 0.0, saturation: 1.0, tint, adapt: None, adapt_blur: 0.0, light, bevel: 0.42, shadow: NO_SHADOW, backdrop: false }
}

pub const DARK: Theme = Theme {
    dark: true,
    text: rgba(0xffffff, 0.92),
    text2: rgba(0xebebf5, 0.60),
    text3: rgba(0xebebf5, 0.30),
    separator: rgba(0xffffff, 0.08),
    card: rgba(0xffffff, 0.055),
    control: rgba(0xffffff, 0.09),
    control_hover: rgba(0xffffff, 0.15),
    seg_selected: rgba(0xffffff, 0.24),
    toggle_off: rgba(0x787880, 0.40),
    track: rgba(0xffffff, 0.16),
    hover: rgba(0xffffff, 0.10),
    pressed: rgba(0xffffff, 0.18),
    dim: rgba(0x000000, 0.30),
    dot_ok: rgb(0x30d158),
    green: rgb(0x34c759),
    amber: rgb(0xff9f0a),
    accent: rgb(0x0a84ff),
    red: rgb(0xff453a),
    halo: rgba(0x000000, 0.75),
    pill_pressed: rgba(0xffffff, 0.24),
    popup_hl: rgb(0x0a84ff),
    // Dark clear glass: a near-black tint, 10 % over a black backdrop up to 48 % over white:
    // white text keeps >= 3:1 over bright frames, dark scenes stay see-through.
    bar: clear(rgb(0x0a0a0d), (0.10, 0.48), CLEAR_LIGHT),
    toast: clear(rgb(0x0a0a0d), (0.30, 0.62), CLEAR_LIGHT),
    // Reference dark card: #282828 at 62 %, white line 45 % 0.95 px, outline 17 %. The settings
    // sheet is text-dense over full-motion video: a 6 DIP frost and 66 % (reference: 3, 62 %).
    sheet: card(rgba(0x282828, 0.66), CARD_LIGHT, 6.0),
    popup: card(rgba(0x2c2c2e, 0.70), CARD_LIGHT, 3.0),
    // Stats (on while playing): static dark glass, no live backdrop.
    stats: tinted(rgba(0x0e0e10, 0.64), STATS_LIGHT),
    // Stopwatch: dark solid-ish glass so the digits stay high-contrast on a phone video.
    clock: tinted(rgba(0x000000, 0.88), Light { inner: 0.0, rim: 0.45, shine: 0.5, top: 0.05, caustic: 0.0, line: 0.0, line_w: 0.0, outline: 0.25 }),
    bubble: tinted(rgba(0xffffff, 0.13), BUBBLE_LIGHT),
};

pub const LIGHT: Theme = Theme {
    dark: false,
    text: rgba(0x000000, 0.88),
    text2: rgba(0x3c3c43, 0.64),
    text3: rgba(0x3c3c43, 0.30),
    separator: rgba(0x3c3c43, 0.14),
    card: rgba(0xffffff, 0.66),
    control: rgba(0x000000, 0.055),
    control_hover: rgba(0x000000, 0.09),
    seg_selected: rgb(0xffffff),
    toggle_off: rgba(0x787880, 0.24),
    track: rgba(0x000000, 0.12),
    hover: rgba(0x000000, 0.06),
    pressed: rgba(0x000000, 0.12),
    dim: rgba(0x000000, 0.22),
    dot_ok: rgb(0x34c759),
    green: rgb(0x34c759),
    amber: rgb(0xff9500),
    accent: rgb(0x0a84ff),
    red: rgb(0xff3b30),
    halo: rgba(0xffffff, 0.60),
    pill_pressed: rgba(0x000000, 0.08),
    popup_hl: rgb(0x0a84ff),
    // Light clear glass: white, 46 % over a black backdrop down to 28 % over white, so dark
    // text reads on dark scenes while bright ones stay clear.
    bar: clear(rgb(0xffffff), (0.46, 0.28), CLEAR_LIGHT_L),
    toast: clear(rgb(0xffffff), (0.78, 0.55), CLEAR_LIGHT_L),
    // Reference light card: white at 85 %, no line.
    sheet: card(rgba(0xffffff, 0.85), CARD_LIGHT_L, 6.0),
    popup: card(rgba(0xfbfbfd, 0.88), CARD_LIGHT_L, 3.0),
    stats: tinted(rgba(0xfbfbfd, 0.80), Light { shine: 0.5, outline: 0.10, ..CARD_LIGHT_L }),
    clock: tinted(rgba(0x000000, 0.88), Light { inner: 0.0, rim: 0.45, shine: 0.5, top: 0.05, caustic: 0.0, line: 0.0, line_w: 0.0, outline: 0.25 }),
    bubble: tinted(rgba(0xffffff, 0.50), BUBBLE_LIGHT),
};

pub fn theme(dark: bool) -> &'static Theme {
    if dark { &DARK } else { &LIGHT }
}
