//! Pure layout (no GPU): rectangles in DIPs for the bar, the settings sheet and the
//! Choice popup, plus control geometry shared by drawing and hit testing.
use crate::core::ui_model::{Control, Section, SettingId, Value};
use std::fmt::Write;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }
    #[inline]
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    #[inline]
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    #[inline]
    pub fn cx(&self) -> f32 {
        self.x + self.w * 0.5
    }
    #[inline]
    pub fn cy(&self) -> f32 {
        self.y + self.h * 0.5
    }
    #[inline]
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
    #[inline]
    pub fn inflate(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.x - dx, self.y - dy, self.w + 2.0 * dx, self.h + 2.0 * dy)
    }
    #[inline]
    pub fn offset(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
    pub fn intersect(&self, o: &Rect) -> Rect {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        let r = self.right().min(o.right());
        let b = self.bottom().min(o.bottom());
        Rect::new(x, y, (r - x).max(0.0), (b - y).max(0.0))
    }
    pub fn is_empty(&self) -> bool {
        self.w <= 0.0 || self.h <= 0.0
    }
}

/// Text styles. Each maps to one DirectWrite text format created once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Font {
    /// 13 px regular, single line, ellipsis.
    Body,
    /// 13 px semibold, centred in its box (buttons, toast).
    BodyBold,
    /// 12 px regular, centred in its box (segments, tooltip).
    Small,
    /// 11 px regular, wrapping (detail lines).
    Caption,
    /// 11 px semibold, single line (section headers).
    Section,
    /// 20 px semibold display (sheet title).
    Title,
    /// 16 px Segoe Fluent Icons, centred.
    Icon,
    /// 11 px Segoe Fluent Icons, centred.
    IconSmall,
    /// 12 px monospace (stats).
    Mono,
    /// 100 px monospace bold (stopwatch digits, drawn scaled).
    Clock,
    /// 10 px semibold, centred (stopwatch cell digits).
    Tiny,
}

pub const FONT_COUNT: usize = 11;

pub trait Measure {
    /// (width, height) of `text` laid out in `font` with the given maximum width.
    fn measure(&mut self, font: Font, text: &str, max_w: f32) -> (f32, f32);
}

// ---------------------------------------------------------------- bar

pub const BAR_H: f32 = 44.0;
/// A capsule (liquid glass bars are pills).
pub const BAR_R: f32 = BAR_H * 0.5;
pub const BAR_GAP: f32 = 20.0;
pub const BAR_MAX_W: f32 = 620.0;
pub const BTN: f32 = 32.0;
pub const BTN_GAP: f32 = 2.0;
pub const SLIDE: f32 = 6.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BarLayout {
    pub rect: Rect,
    pub dot: (f32, f32),
    pub label: Rect,
    pub buttons: [Rect; 5],
}

pub fn bar_layout(win_w: f32, win_h: f32, slide_y: f32) -> BarLayout {
    let mut w = (win_w * 0.7).min(BAR_MAX_W);
    if w < 320.0 {
        w = (win_w - 24.0).clamp(0.0, 320.0);
    }
    let x = ((win_w - w) * 0.5).round();
    let y = (win_h - BAR_GAP - BAR_H).round() + slide_y;
    let rect = Rect::new(x, y, w.round(), BAR_H);
    let mut buttons = [Rect::default(); 5];
    let by = y + (BAR_H - BTN) * 0.5;
    let mut bx = rect.right() - 6.0 - BTN;
    for b in buttons.iter_mut().rev() {
        *b = Rect::new(bx, by, BTN, BTN);
        bx -= BTN + BTN_GAP;
    }
    let dot = (x + 22.0, y + BAR_H * 0.5);
    let lx = x + 36.0;
    let label = Rect::new(lx, y, (buttons[0].x - 12.0 - lx).max(0.0), BAR_H);
    BarLayout { rect, dot, label, buttons }
}

// ---------------------------------------------------------------- sheet

pub const SHEET_W: f32 = 540.0;
pub const SHEET_R: f32 = 16.0;
pub const SHEET_HEADER: f32 = 60.0;
pub const SHEET_BOTTOM: f32 = 16.0;
pub const CARD_INSET: f32 = 16.0;
pub const CARD_R: f32 = 10.0;
pub const ROW_PX: f32 = 14.0;
pub const ROW_PY: f32 = 10.0;
pub const ROW_MIN: f32 = 44.0;
pub const SEC_GAP: f32 = 20.0;
pub const SEC_TITLE_GAP: f32 = 7.0;
pub const CTL_GAP: f32 = 16.0;
pub const CLOSE_D: f32 = 28.0;

pub const TOGGLE_W: f32 = 40.0;
pub const TOGGLE_H: f32 = 24.0;
pub const CTL_H: f32 = 28.0;
pub const SLIDER_TRACK: f32 = 168.0;
pub const SLIDER_GAP: f32 = 8.0;
pub const SLIDER_VALUE_W: f32 = 52.0;
pub const THUMB_R: f32 = 10.0;
pub const CHOICE_MIN: f32 = 120.0;
pub const CHOICE_MAX: f32 = 250.0;
pub const INFO_MAX: f32 = 220.0;

/// Effective state of a row's control (after optimistic overrides), kept for hit testing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RowCtl {
    Toggle(bool),
    Seg { n: usize, sel: usize },
    Slider { v: f32, min: f32, max: f32, step: f32 },
    Choice { n: usize, sel: Option<usize> },
    Button,
    Info,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowLayout {
    pub sec: usize,
    pub row: usize,
    pub id: SettingId,
    /// Content coordinates (y from the top of the scrolled content, x from the sheet's left).
    pub y: f32,
    pub h: f32,
    pub ctl: Rect,
    pub label_w: f32,
    pub label_h: f32,
    pub detail_h: f32,
    pub first: bool,
    pub kind: RowCtl,
}

#[derive(Clone, Debug, Default)]
pub struct SheetLayout {
    pub valid: bool,
    pub rect: Rect,
    pub close: Rect,
    pub viewport: Rect,
    pub content_h: f32,
    pub max_scroll: f32,
    /// Section cards (content coordinates).
    pub cards: Vec<Rect>,
    /// (section index, y) of section titles (content coordinates).
    pub titles: Vec<(usize, f32)>,
    pub rows: Vec<RowLayout>,
}

impl SheetLayout {
    /// Screen rect of something given in content coordinates at scroll offset `scroll`.
    #[inline]
    pub fn to_screen(&self, r: Rect, scroll: f32) -> Rect {
        r.offset(self.rect.x, self.viewport.y - scroll)
    }
}

fn base_ctl(c: &Control) -> RowCtl {
    match c {
        Control::Toggle(b) => RowCtl::Toggle(*b),
        Control::Segmented { options, selected } => RowCtl::Seg { n: options.len(), sel: *selected },
        Control::Slider { value, min, max, step, .. } => RowCtl::Slider { v: *value, min: *min, max: *max, step: *step },
        Control::Choice { options, selected } => RowCtl::Choice { n: options.len(), sel: *selected },
        Control::Button(_) => RowCtl::Button,
        Control::Info(_) => RowCtl::Info,
    }
}

/// Apply an optimistic override (value the user just set, not yet reflected by the app).
pub fn apply_override(k: RowCtl, v: &Value) -> RowCtl {
    match (k, v) {
        (RowCtl::Toggle(_), Value::Bool(b)) => RowCtl::Toggle(*b),
        (RowCtl::Seg { n, .. }, Value::Index(i)) if *i < n => RowCtl::Seg { n, sel: *i },
        (RowCtl::Slider { min, max, step, .. }, Value::Float(f)) => RowCtl::Slider { v: *f, min, max, step },
        (RowCtl::Choice { n, .. }, Value::Index(i)) if *i < n => RowCtl::Choice { n, sel: Some(*i) },
        (k, _) => k,
    }
}

pub fn choice_text(options: &[String], sel: Option<usize>) -> &str {
    match sel.and_then(|i| options.get(i)) {
        Some(s) => s.as_str(),
        None if options.is_empty() => "None",
        None => "Choose…",
    }
}

pub fn segment_w(m: &mut impl Measure, options: &[&str]) -> f32 {
    let mut w: f32 = 0.0;
    for o in options {
        w = w.max(m.measure(Font::Small, o, 400.0).0);
    }
    (w + 22.0).max(50.0).ceil()
}

fn control_size(m: &mut impl Measure, c: &Control, k: &RowCtl) -> (f32, f32) {
    match c {
        Control::Toggle(_) => (TOGGLE_W, TOGGLE_H),
        Control::Segmented { options, .. } => (segment_w(m, options) * options.len() as f32 + 4.0, CTL_H),
        Control::Slider { .. } => (SLIDER_TRACK + SLIDER_GAP + SLIDER_VALUE_W, CTL_H),
        Control::Choice { options, .. } => {
            let sel = if let RowCtl::Choice { sel, .. } = k { *sel } else { None };
            let tw = m.measure(Font::Body, choice_text(options, sel), CHOICE_MAX).0;
            ((tw + 10.0 + 28.0).clamp(CHOICE_MIN, CHOICE_MAX).ceil(), CTL_H)
        }
        Control::Button(t) => ((m.measure(Font::BodyBold, t, 300.0).0 + 28.0).ceil(), CTL_H),
        Control::Info(t) => (m.measure(Font::Body, t, INFO_MAX).0.ceil().min(INFO_MAX), 20.0),
    }
}

/// Lay out the sheet. `y_off` is the open/close slide offset (part of what is hit-tested).
pub fn build_sheet(out: &mut SheetLayout, m: &mut impl Measure, sections: &[Section], overrides: &[(SettingId, Value, u64)], win_w: f32, win_h: f32, y_off: f32) {
    out.cards.clear();
    out.titles.clear();
    out.rows.clear();
    let w = SHEET_W.min(win_w - 32.0).max(280.0).round();
    let card_w = w - 2.0 * CARD_INSET;
    let inner_w = card_w - 2.0 * ROW_PX;
    let sec_title_h = m.measure(Font::Section, "SECTION", 400.0).1;
    let mut y = 2.0;
    for (si, sec) in sections.iter().enumerate() {
        if si > 0 {
            y += SEC_GAP;
        }
        out.titles.push((si, y));
        y += sec_title_h + SEC_TITLE_GAP;
        let card_top = y;
        for (ri, row) in sec.rows.iter().enumerate() {
            let mut kind = base_ctl(&row.control);
            if let Some((_, v, _)) = overrides.iter().find(|(id, _, _)| *id == row.id) {
                kind = apply_override(kind, v);
            }
            let (cw, ch) = control_size(m, &row.control, &kind);
            let label_w = (inner_w - cw - CTL_GAP).max(60.0);
            let (_, lh) = m.measure(Font::Body, &row.label, label_w);
            let dh = match &row.detail {
                Some(d) if !d.is_empty() => m.measure(Font::Caption, d, label_w).1,
                _ => 0.0,
            };
            let text_h = lh + if dh > 0.0 { 2.0 + dh } else { 0.0 };
            let h = (text_h + 2.0 * ROW_PY).max(ROW_MIN).ceil();
            let ctl = Rect::new(CARD_INSET + card_w - ROW_PX - cw, (y + (h - ch) * 0.5).round(), cw, ch);
            out.rows.push(RowLayout { sec: si, row: ri, id: row.id, y, h, ctl, label_w, label_h: lh, detail_h: dh, first: ri == 0, kind });
            y += h;
        }
        out.cards.push(Rect::new(CARD_INSET, card_top, card_w, y - card_top));
    }
    let content_h = y + 2.0;
    let max_h = (win_h * 0.8).max(200.0).min(win_h - 16.0);
    let h = (SHEET_HEADER + content_h + SHEET_BOTTOM).min(max_h).round();
    let x = ((win_w - w) * 0.5).round();
    let sy = ((win_h - h) * 0.5).round() + y_off;
    out.rect = Rect::new(x, sy, w, h);
    out.close = Rect::new(x + w - 16.0 - CLOSE_D, sy + (SHEET_HEADER - CLOSE_D) * 0.5, CLOSE_D, CLOSE_D);
    out.viewport = Rect::new(x, sy + SHEET_HEADER, w, (h - SHEET_HEADER - SHEET_BOTTOM).max(0.0));
    out.content_h = content_h;
    out.max_scroll = (content_h - out.viewport.h).max(0.0);
    out.valid = true;
}

/// Segment `i` of a segmented control occupying `ctl`.
pub fn segment_rect(ctl: Rect, n: usize, i: usize) -> Rect {
    let sw = (ctl.w - 4.0) / n.max(1) as f32;
    Rect::new(ctl.x + 2.0 + sw * i as f32, ctl.y + 2.0, sw, ctl.h - 4.0)
}

pub fn segment_at(ctl: Rect, n: usize, x: f32) -> usize {
    let sw = (ctl.w - 4.0) / n.max(1) as f32;
    (((x - ctl.x - 2.0) / sw).floor().max(0.0) as usize).min(n.saturating_sub(1))
}

/// The slider's track (thumb centre travels from `x` to `right()`).
pub fn slider_track(ctl: Rect) -> Rect {
    Rect::new(ctl.x + THUMB_R, ctl.cy() - 2.0, SLIDER_TRACK - 2.0 * THUMB_R, 4.0)
}

pub fn slider_value_rect(ctl: Rect) -> Rect {
    Rect::new(ctl.x + SLIDER_TRACK + SLIDER_GAP, ctl.y, SLIDER_VALUE_W, ctl.h)
}

pub fn snap_value(v: f32, min: f32, max: f32, step: f32) -> f32 {
    let v = v.clamp(min, max);
    if step > 0.0 {
        let s = min + ((v - min) / step).round() * step;
        // Kill float noise like 0.30000001 so values compare and print cleanly.
        ((s * 1e4).round() / 1e4).clamp(min, max)
    } else {
        v
    }
}

pub fn slider_value_at(x: f32, track: Rect, min: f32, max: f32, step: f32) -> f32 {
    let t = if track.w > 0.0 { ((x - track.x) / track.w).clamp(0.0, 1.0) } else { 0.0 };
    snap_value(min + t * (max - min), min, max, step)
}

pub fn slider_frac(v: f32, min: f32, max: f32) -> f32 {
    if max > min { ((v - min) / (max - min)).clamp(0.0, 1.0) } else { 0.0 }
}

pub fn slider_text(buf: &mut String, v: f32, unit: &str) {
    buf.clear();
    let _ = match unit {
        "%" => write!(buf, "{}%", (v * 100.0).round() as i32),
        "ms" => write!(buf, "{} ms", v.round() as i32),
        "s" => write!(buf, "{:.1} s", v),
        _ if v <= 0.0001 => write!(buf, "Off"),
        _ => write!(buf, "{:.2}", v),
    };
}

// ---------------------------------------------------------------- popup

pub const ITEM_H: f32 = 28.0;
pub const POP_PAD: f32 = 5.0;
pub const POP_R: f32 = 10.0;
pub const POP_CHECK_W: f32 = 26.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PopupLayout {
    pub rect: Rect,
    pub n: usize,
    pub max_scroll: f32,
}

impl PopupLayout {
    pub fn item_rect(&self, i: usize, scroll: f32) -> Rect {
        Rect::new(self.rect.x + POP_PAD, self.rect.y + POP_PAD + i as f32 * ITEM_H - scroll, self.rect.w - 2.0 * POP_PAD, ITEM_H)
    }
    pub fn item_at(&self, x: f32, y: f32, scroll: f32) -> Option<usize> {
        if !self.rect.inflate(0.0, -POP_PAD).contains(x, y) {
            return None;
        }
        let i = ((y - self.rect.y - POP_PAD + scroll) / ITEM_H).floor();
        if i >= 0.0 && (i as usize) < self.n { Some(i as usize) } else { None }
    }
    /// Scroll offset that brings item `i` into view (centred when possible).
    pub fn scroll_for(&self, i: usize) -> f32 {
        let view = self.rect.h - 2.0 * POP_PAD;
        (i as f32 * ITEM_H - (view - ITEM_H) * 0.5).clamp(0.0, self.max_scroll)
    }
}

pub fn popup_layout(m: &mut impl Measure, options: &[String], anchor: Rect, win_w: f32, win_h: f32) -> PopupLayout {
    let mut tw: f32 = 0.0;
    for o in options {
        tw = tw.max(m.measure(Font::Body, o, 600.0).0);
    }
    let max_w = (win_w - 24.0).min(440.0);
    let w = (tw + POP_CHECK_W + 2.0 * POP_PAD + 18.0).max(anchor.w + 8.0).max(180.0).min(max_w).ceil();
    let x = (anchor.right() + 4.0 - w).clamp(12.0, (win_w - 12.0 - w).max(12.0)).round();
    let content_h = options.len() as f32 * ITEM_H + 2.0 * POP_PAD;
    let below = win_h - 12.0 - (anchor.bottom() + 4.0);
    let above = anchor.y - 4.0 - 12.0;
    let (y, h) = if content_h <= below || below >= above {
        let h = content_h.min(below.max(ITEM_H + 2.0 * POP_PAD));
        (anchor.bottom() + 4.0, h)
    } else {
        let h = content_h.min(above);
        (anchor.y - 4.0 - h, h)
    };
    PopupLayout { rect: Rect::new(x, y.round(), w, h.round()), n: options.len(), max_scroll: (content_h - h).max(0.0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::Config;
    use crate::core::hotkeys::HotkeyMap;
    use crate::core::ui_model::{RuntimeInfo, build_settings};

    /// Approximate Segoe UI metrics: 6.5 px per char at 13 px, 17 px line height, wraps.
    struct Fake;
    impl Measure for Fake {
        fn measure(&mut self, font: Font, text: &str, max_w: f32) -> (f32, f32) {
            let (cw, lh) = match font {
                Font::Caption | Font::Section => (5.6, 14.0),
                Font::Title => (10.0, 26.0),
                _ => (6.5, 17.0),
            };
            let w = text.chars().count() as f32 * cw;
            if font == Font::Caption && w > max_w {
                (max_w, lh * (w / max_w).ceil())
            } else {
                (w.min(max_w), lh)
            }
        }
    }

    #[test]
    fn bar_fits_and_buttons_inside() {
        for (w, h) in [(1920.0, 1080.0), (2560.0, 1440.0), (800.0, 450.0), (360.0, 240.0)] {
            let b = bar_layout(w, h, 0.0);
            assert!(b.rect.w <= BAR_MAX_W && b.rect.x >= 0.0 && b.rect.right() <= w, "{w}x{h}: {:?}", b.rect);
            assert_eq!(b.rect.bottom(), h - BAR_GAP);
            for r in &b.buttons {
                assert!(r.x >= b.rect.x && r.right() <= b.rect.right());
                assert!(r.y >= b.rect.y && r.bottom() <= b.rect.bottom());
            }
            assert!(b.label.right() <= b.buttons[0].x);
        }
        assert_eq!(bar_layout(1920.0, 1080.0, 0.0).rect.w, 620.0);
        assert_eq!(bar_layout(800.0, 600.0, 0.0).rect.w, 560.0);
    }

    #[test]
    fn sheet_rows_fit_and_scroll() {
        let cfg = Config::default();
        let rt = RuntimeInfo::default();
        let secs = build_settings(&cfg, &rt, &HotkeyMap::from_config(&cfg.hotkeys));
        let mut s = SheetLayout::default();
        build_sheet(&mut s, &mut Fake, &secs, &[], 1920.0, 1080.0, 0.0);
        assert!(s.valid);
        assert_eq!(s.rect.w, SHEET_W);
        assert!(s.rect.h <= 1080.0 * 0.8 + 0.5);
        assert_eq!(s.rows.len(), secs.iter().map(|x| x.rows.len()).sum::<usize>());
        for r in &s.rows {
            assert!(r.ctl.x >= CARD_INSET + ROW_PX + 60.0 - 1.0, "control overlaps label column: {r:?}");
            assert!(r.ctl.right() <= SHEET_W - CARD_INSET - ROW_PX + 0.01);
            assert!(r.h >= ROW_MIN);
        }
        // Small window: content must scroll.
        build_sheet(&mut s, &mut Fake, &secs, &[], 800.0, 500.0, 0.0);
        assert!(s.max_scroll > 0.0);
        assert!(s.rect.bottom() <= 500.0);
    }

    #[test]
    fn overrides_apply() {
        let k = apply_override(RowCtl::Toggle(false), &Value::Bool(true));
        assert_eq!(k, RowCtl::Toggle(true));
        let k = apply_override(RowCtl::Seg { n: 3, sel: 0 }, &Value::Index(5));
        assert_eq!(k, RowCtl::Seg { n: 3, sel: 0 });
    }

    #[test]
    fn slider_math() {
        let ctl = Rect::new(100.0, 0.0, SLIDER_TRACK + SLIDER_GAP + SLIDER_VALUE_W, CTL_H);
        let t = slider_track(ctl);
        assert_eq!(slider_value_at(t.x - 50.0, t, 0.0, 1.0, 0.05), 0.0);
        assert_eq!(slider_value_at(t.right() + 50.0, t, 0.0, 1.0, 0.05), 1.0);
        assert!((slider_value_at(t.cx(), t, 0.0, 200.0, 5.0) - 100.0).abs() < 1e-3);
        assert_eq!(snap_value(0.3333, 0.0, 1.0, 0.05), 0.35);
        let mut b = String::new();
        slider_text(&mut b, 0.7, "%");
        assert_eq!(b, "70%");
        slider_text(&mut b, 0.0, "");
        assert_eq!(b, "Off");
        slider_text(&mut b, 3.0, "s");
        assert_eq!(b, "3.0 s");
    }

    #[test]
    fn segments_and_popup() {
        let ctl = Rect::new(0.0, 0.0, 204.0, CTL_H);
        assert_eq!(segment_at(ctl, 4, 1.0), 0);
        assert_eq!(segment_at(ctl, 4, 203.0), 3);
        assert_eq!(segment_rect(ctl, 4, 1).x, 52.0);
        let opts: Vec<String> = (0..40).map(|i| format!("Mode {i}")).collect();
        let anchor = Rect::new(900.0, 700.0, 160.0, CTL_H);
        let p = popup_layout(&mut Fake, &opts, anchor, 1920.0, 1080.0);
        assert!(p.rect.y >= 12.0 && p.rect.bottom() <= 1080.0 - 12.0 + 0.5);
        assert!(p.max_scroll > 0.0);
        let r = p.item_rect(3, 0.0);
        assert_eq!(p.item_at(r.cx(), r.cy(), 0.0), Some(3));
        assert_eq!(p.item_at(r.cx(), r.cy() - ITEM_H, ITEM_H), Some(3));
    }
}
