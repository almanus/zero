//! Colours for dark and light appearance (Apple system palette where it applies).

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

pub struct Theme {
    pub dark: bool,
    /// Tint laid over the blurred video (bar, sheet).
    pub bar_tint: Color,
    pub sheet_tint: Color,
    pub popup_bg: Color,
    pub hairline: Color,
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
    pub shadow: f32,
    pub panel: Color,
    pub toast_bg: Color,
    pub dot_ok: Color,
    pub green: Color,
    pub amber: Color,
    pub accent: Color,
    pub red: Color,
}

pub const DARK: Theme = Theme {
    dark: true,
    bar_tint: rgba(0x1c1c1e, 0.55),
    sheet_tint: rgba(0x1c1c1e, 0.72),
    popup_bg: rgb(0x2c2c2e),
    hairline: rgba(0xffffff, 0.12),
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
    shadow: 0.45,
    panel: rgba(0x000000, 0.58),
    toast_bg: rgba(0x242426, 0.90),
    dot_ok: rgb(0x30d158),
    green: rgb(0x34c759),
    amber: rgb(0xff9f0a),
    accent: rgb(0x0a84ff),
    red: rgb(0xff453a),
};

pub const LIGHT: Theme = Theme {
    dark: false,
    bar_tint: rgba(0xf6f6f8, 0.62),
    sheet_tint: rgba(0xf6f6f8, 0.80),
    popup_bg: rgb(0xfbfbfd),
    hairline: rgba(0x000000, 0.10),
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
    shadow: 0.22,
    panel: rgba(0xffffff, 0.78),
    toast_bg: rgba(0xfafafc, 0.94),
    dot_ok: rgb(0x34c759),
    green: rgb(0x34c759),
    amber: rgb(0xff9500),
    accent: rgb(0x0a84ff),
    red: rgb(0xff3b30),
};

pub fn theme(dark: bool) -> &'static Theme {
    if dark { &DARK } else { &LIGHT }
}
