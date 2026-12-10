//! Input handling, visibility and animation state of the UI. No GPU objects in here, so the
//! whole state machine is unit-testable; `draw` stores the layouts it rendered so hit tests
//! always match what is on screen.
use super::anim::{Fade, MS, ease_out, lerp, progress, spring};
use super::layout::*;
use crate::core::hotkeys::{Key, Mods};
use crate::core::ui_model::{BarButton, SettingId, UiAction, Value};

pub const FADE_MS: u64 = 180;
pub const SHEET_FADE_MS: u64 = 200;
pub const POPUP_MS: u64 = 120;
pub const TOGGLE_MS: u64 = 160;
pub const SEG_MS: u64 = 200;
pub const TOAST_IN_MS: u64 = 150;
pub const TOAST_HOLD_MS: u64 = 2000;
pub const TOAST_OUT_MS: u64 = 300;
pub const TOOLTIP_DELAY_MS: u64 = 600;
pub const TOOLTIP_FADE_MS: u64 = 150;
pub const OVERRIDE_MS: u64 = 800;
pub const SCROLL_STEP: f32 = 56.0;
pub const SCROLL_TAU_MS: f32 = 70.0;
pub const SCROLLBAR_MS: u64 = 900;
/// Bar appear: scale BAR_SCALE_FROM -> 1 on a short spring.
pub const SPRING_MS: u64 = 250;
pub const BAR_SCALE_FROM: f32 = 0.96;
/// Hover bubble behind a bar icon: grows in on a spring, fades out.
pub const BUBBLE_IN_MS: u64 = 220;
pub const BUBBLE_FADE_MS: u64 = 120;
pub const BUBBLE_OUT_MS: u64 = 140;
pub const BUBBLE_SCALE_FROM: f32 = 0.82;

/// `on_key` must return `Some` to swallow a key, but closing a popup or scrolling has no
/// `UiAction`. Only returned while the sheet is open, where re-opening it is a no-op.
pub const CONSUMED: UiAction = UiAction::OpenSettings;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part {
    Toggle,
    Segment(usize),
    Slider,
    Choice,
    Button,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hit {
    None,
    BarButton(usize),
    Bar,
    Close,
    Sheet,
    /// (index into `SheetLayout::rows`, part)
    Row(usize, Part),
    Popup(Option<usize>),
    /// Outside a modal element (sheet or popup).
    Outside,
}

#[derive(Clone, Copy, Debug)]
pub struct Drag {
    pub row: usize,
    pub id: SettingId,
    pub track: Rect,
    pub min: f32,
    pub max: f32,
    pub step: f32,
    pub value: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct Popup {
    pub sec: usize,
    pub row: usize,
    pub id: SettingId,
    pub selected: Option<usize>,
    pub highlight: Option<usize>,
    pub scroll: f32,
    pub open_ns: u64,
    pub needs_scroll: bool,
    pub layout: Option<PopupLayout>,
}

pub struct UiState {
    pub autohide_ns: u64,
    /// DPI scale and window size (DIPs) of the last drawn frame.
    pub scale: f32,
    pub win: (f32, f32),
    pub mouse: (f32, f32),
    last_move_px: (f32, f32),
    pub mouse_in: bool,

    bar_ever: bool,
    bar_t0: f32,
    bar_show_ns: u64,
    pub last_activity_ns: u64,
    pub bar: BarLayout,
    pub bar_drawn: bool,

    pub sheet_open: bool,
    pub sheet_fade: Fade,
    pub sheet: SheetLayout,
    pub scroll: f32,
    pub scroll_target: f32,
    pub last_scroll_ns: u64,

    pub hover: Hit,
    pub hover_since: u64,
    /// Bar button the pointer just left (its bubble fades out) and when.
    pub bubble_out: Option<(usize, u64)>,
    pub pressed: Hit,
    pub drag: Option<Drag>,
    pub popup: Option<Popup>,
    pub pending: Option<UiAction>,
    pub overrides: Vec<(SettingId, Value, u64)>,
    pub toggle_anims: Vec<(SettingId, u64)>,
    pub seg_anims: Vec<(SettingId, usize, u64)>,
    wheel_accum: f32,

    pub toast: Option<(String, u64)>,
    pub stats_on: bool,
    pub stopwatch_on: bool,
    pub stopwatch_t0: u64,
    pub probe_until: u64,
    pub dirty: bool,
    pub volume: Option<f32>,
    pub last_draw_ns: u64,
}

impl Default for UiState {
    fn default() -> Self {
        Self::new()
    }
}

impl UiState {
    pub fn new() -> UiState {
        UiState {
            autohide_ns: 1500 * MS,
            scale: 1.0,
            win: (0.0, 0.0),
            mouse: (-1.0, -1.0),
            last_move_px: (f32::NAN, f32::NAN),
            mouse_in: false,
            bar_ever: false,
            bar_t0: 0.0,
            bar_show_ns: 0,
            last_activity_ns: 0,
            bar: BarLayout::default(),
            bar_drawn: false,
            sheet_open: false,
            sheet_fade: Fade::new(SHEET_FADE_MS),
            sheet: SheetLayout::default(),
            scroll: 0.0,
            scroll_target: 0.0,
            last_scroll_ns: 0,
            hover: Hit::None,
            hover_since: 0,
            bubble_out: None,
            pressed: Hit::None,
            drag: None,
            popup: None,
            pending: None,
            overrides: Vec::with_capacity(8),
            toggle_anims: Vec::with_capacity(4),
            seg_anims: Vec::with_capacity(4),
            wheel_accum: 0.0,
            toast: None,
            stats_on: false,
            stopwatch_on: false,
            stopwatch_t0: 0,
            probe_until: 0,
            dirty: false,
            volume: None,
            last_draw_ns: 0,
        }
    }

    #[inline]
    fn dip(&self, x: f32, y: f32) -> (f32, f32) {
        (x / self.scale, y / self.scale)
    }

    /// Something keeps the bar on screen regardless of the auto-hide timer.
    pub fn pinned(&self) -> bool {
        self.sheet_open || self.popup.is_some() || self.drag.is_some() || matches!(self.hover, Hit::BarButton(_) | Hit::Bar) || self.pressed != Hit::None
    }

    /// Linear visibility of the bar (0 hidden .. 1 shown); callers ease it.
    pub fn bar_t(&self, now: u64) -> f32 {
        if !self.bar_ever {
            return 0.0;
        }
        let dur = FADE_MS * MS;
        let tin = |at: u64| (self.bar_t0 + progress(at, self.bar_show_ns, dur)).min(1.0);
        if self.pinned() {
            return tin(now);
        }
        let deadline = self.last_activity_ns.saturating_add(self.autohide_ns);
        if now < deadline { tin(now) } else { (tin(deadline) - progress(now, deadline, dur)).max(0.0) }
    }

    /// Mouse activity: (re)start the fade-in if hidden or hiding, and restart the auto-hide timer.
    fn touch(&mut self, now: u64) {
        let deadline = self.last_activity_ns.saturating_add(self.autohide_ns);
        if !self.bar_ever || (!self.pinned() && now >= deadline) {
            self.bar_t0 = self.bar_t(now);
            self.bar_show_ns = now;
            self.bar_ever = true;
        }
        self.last_activity_ns = now;
    }

    fn set_hover(&mut self, h: Hit, now: u64) {
        if h != self.hover {
            if let Hit::BarButton(i) = self.hover {
                self.bubble_out = Some((i, now));
            }
            self.hover = h;
            self.hover_since = now;
            self.dirty = true;
        }
    }

    /// Bar scale: a spring from BAR_SCALE_FROM to 1 when it appears, shrinking back a little
    /// while it fades out. Continuous when shown again mid-fade.
    pub fn bar_scale(&self, now: u64) -> f32 {
        if !self.bar_ever {
            return BAR_SCALE_FROM;
        }
        let deadline = self.last_activity_ns.saturating_add(self.autohide_ns);
        if !self.pinned() && now >= deadline {
            return lerp(BAR_SCALE_FROM, 1.0, ease_out(self.bar_t(now)));
        }
        let from = lerp(BAR_SCALE_FROM, 1.0, ease_out(self.bar_t0));
        from + (1.0 - from) * spring(progress(now, self.bar_show_ns, SPRING_MS * MS))
    }

    /// Hover bubbles to draw on the bar: (button, alpha, scale, pressed), the hovered one and
    /// the one fading out.
    pub fn bubbles(&self, now: u64) -> [Option<(usize, f32, f32, bool)>; 2] {
        let mut out = [None, None];
        if let Hit::BarButton(i) = self.hover {
            let p = progress(now, self.hover_since, BUBBLE_IN_MS * MS);
            let a = ease_out(progress(now, self.hover_since, BUBBLE_FADE_MS * MS));
            out[0] = Some((i, a, lerp(BUBBLE_SCALE_FROM, 1.0, spring(p)), self.pressed == Hit::BarButton(i)));
        } else if let Hit::BarButton(i) = self.pressed {
            out[0] = Some((i, 1.0, 1.0, true));
        }
        if let Some((i, t)) = self.bubble_out
            && Some(i) != out[0].map(|b| b.0)
        {
            let a = 1.0 - progress(now, t, BUBBLE_OUT_MS * MS);
            if a > 0.0 {
                out[1] = Some((i, a, 1.0, false));
            }
        }
        out
    }

    pub fn toast_alpha(&self, now: u64) -> f32 {
        let Some((_, t0)) = &self.toast else { return 0.0 };
        let age = now.saturating_sub(*t0);
        if age < TOAST_IN_MS * MS {
            ease_out(progress(now, *t0, TOAST_IN_MS * MS))
        } else if age < (TOAST_IN_MS + TOAST_HOLD_MS) * MS {
            1.0
        } else {
            1.0 - progress(now, *t0 + (TOAST_IN_MS + TOAST_HOLD_MS) * MS, TOAST_OUT_MS * MS)
        }
    }

    /// (bar button index, alpha) of the tooltip to show, if any.
    pub fn tooltip(&self, now: u64) -> Option<(usize, f32)> {
        if let Hit::BarButton(i) = self.hover && self.pressed == Hit::None && self.drag.is_none() && !self.sheet_open {
            let start = self.hover_since + TOOLTIP_DELAY_MS * MS;
            if now >= start {
                return Some((i, ease_out(progress(now, start, TOOLTIP_FADE_MS * MS))));
            }
        }
        None
    }

    pub fn wants_draw(&self, now: u64) -> bool {
        self.dirty
            || self.stats_on
            || self.stopwatch_on
            || now < self.probe_until
            || self.bar_t(now) > 0.0
            || self.sheet_fade.t(now) > 0.0
            || self.toast_alpha(now) > 0.0
    }

    pub fn is_animating(&self, now: u64) -> bool {
        if self.dirty || self.stopwatch_on || now < self.probe_until {
            return true;
        }
        let bt = self.bar_t(now);
        // Fading, or visible with the auto-hide timer running (so the hide happens on time
        // even when no video frames arrive).
        if bt > 0.0 && (bt < 1.0 || !self.pinned() || now < self.bar_show_ns + SPRING_MS * MS) {
            return true;
        }
        if bt > 0.0 && self.bubble_out.is_some_and(|(_, t)| now < t + BUBBLE_OUT_MS * MS) {
            return true;
        }
        if self.sheet_fade.animating(now) || self.toast_alpha(now) > 0.0 {
            return true;
        }
        if self.sheet_open && ((self.scroll - self.scroll_target).abs() > 0.25 || now.saturating_sub(self.last_scroll_ns) < SCROLLBAR_MS * MS) {
            return true;
        }
        if self.toggle_anims.iter().any(|(_, t)| now.saturating_sub(*t) < TOGGLE_MS * MS) || self.seg_anims.iter().any(|(_, _, t)| now.saturating_sub(*t) < SEG_MS * MS) {
            return true;
        }
        if let Some(p) = &self.popup && (p.layout.is_none() || now.saturating_sub(p.open_ns) < POPUP_MS * MS) {
            return true;
        }
        if let Hit::BarButton(_) = self.hover && now < self.hover_since + (TOOLTIP_DELAY_MS + TOOLTIP_FADE_MS) * MS {
            return true;
        }
        false
    }

    pub fn cursor_visible(&self, now: u64) -> bool {
        self.sheet_open || self.drag.is_some() || self.bar_t(now) > 0.0
    }

    // ------------------------------------------------------------ frame bookkeeping

    /// Called at the start of every `draw` (even when nothing is visible).
    pub fn begin_frame(&mut self, stats: bool, stopwatch: bool, now: u64, scale: f32) {
        if stopwatch && !self.stopwatch_on {
            self.stopwatch_t0 = now;
        }
        self.stats_on = stats;
        self.stopwatch_on = stopwatch;
        self.scale = scale;
        let dt = now.saturating_sub(self.last_draw_ns).min(100 * MS) as f32 / MS as f32;
        let k = 1.0 - (-dt / SCROLL_TAU_MS).exp();
        self.scroll += (self.scroll_target - self.scroll) * k;
        if (self.scroll_target - self.scroll).abs() < 0.25 {
            self.scroll = self.scroll_target;
        }
        self.last_draw_ns = now;
        self.dirty = false;
        self.toggle_anims.retain(|(_, t)| now.saturating_sub(*t) < TOGGLE_MS * MS);
        self.seg_anims.retain(|(_, _, t)| now.saturating_sub(*t) < SEG_MS * MS);
        let drag_id = self.drag.map(|d| d.id);
        self.overrides.retain(|(id, _, t)| Some(*id) == drag_id || now.saturating_sub(*t) < OVERRIDE_MS * MS);
        if self.toast.is_some() && self.toast_alpha(now) <= 0.0 && now > self.toast.as_ref().map(|t| t.1).unwrap_or(0) + TOAST_IN_MS * MS {
            self.toast = None;
        }
    }

    /// After the sheet layout was rebuilt: keep the scroll position in range.
    pub fn clamp_scroll(&mut self) {
        let m = self.sheet.max_scroll;
        self.scroll_target = self.scroll_target.clamp(0.0, m);
        self.scroll = self.scroll.clamp(0.0, m);
    }

    fn set_override(&mut self, id: SettingId, v: Value, now: u64) {
        self.overrides.retain(|(x, _, _)| *x != id);
        self.overrides.push((id, v, now));
    }

    fn override_float(&self, id: SettingId) -> Option<f32> {
        self.overrides.iter().find_map(|(x, v, _)| match v {
            Value::Float(f) if *x == id => Some(*f),
            _ => None,
        })
    }

    // ------------------------------------------------------------ hit testing

    pub fn hit_test(&self, x: f32, y: f32, now: u64) -> Hit {
        if let Some(p) = &self.popup {
            if let Some(l) = &p.layout && l.rect.contains(x, y) {
                return Hit::Popup(l.item_at(x, y, p.scroll));
            }
            return Hit::Outside;
        }
        if self.sheet_open {
            if !self.sheet.valid {
                return Hit::Sheet;
            }
            let s = &self.sheet;
            if s.close.inflate(4.0, 4.0).contains(x, y) {
                return Hit::Close;
            }
            if !s.rect.contains(x, y) {
                return Hit::Outside;
            }
            if s.viewport.contains(x, y) {
                for (i, r) in s.rows.iter().enumerate() {
                    let ctl = s.to_screen(r.ctl, self.scroll);
                    let hit = match r.kind {
                        RowCtl::Toggle(_) if ctl.inflate(6.0, 8.0).contains(x, y) => Some(Part::Toggle),
                        RowCtl::Seg { n, .. } if ctl.inflate(0.0, 4.0).contains(x, y) => Some(Part::Segment(segment_at(ctl, n, x))),
                        RowCtl::Slider { .. } if Rect::new(ctl.x, ctl.y - 6.0, SLIDER_TRACK, ctl.h + 12.0).contains(x, y) => Some(Part::Slider),
                        RowCtl::Choice { n, .. } if n > 0 && ctl.inflate(2.0, 4.0).contains(x, y) => Some(Part::Choice),
                        RowCtl::Button if ctl.inflate(2.0, 4.0).contains(x, y) => Some(Part::Button),
                        _ => None,
                    };
                    if let Some(p) = hit {
                        return Hit::Row(i, p);
                    }
                }
            }
            return Hit::Sheet;
        }
        if self.bar_drawn && self.bar_t(now) > 0.3 && self.bar.rect.contains(x, y) {
            for (i, r) in self.bar.buttons.iter().enumerate() {
                if r.contains(x, y) {
                    return Hit::BarButton(i);
                }
            }
            return Hit::Bar;
        }
        Hit::None
    }

    // ------------------------------------------------------------ input

    pub fn on_mouse_move(&mut self, xp: f32, yp: f32, now: u64) {
        // Windows re-sends WM_MOUSEMOVE with an unchanged position (focus changes, cursor
        // updates); that must not pop the bar up in the middle of a game.
        let same = self.mouse_in && (xp, yp) == self.last_move_px;
        self.last_move_px = (xp, yp);
        self.mouse_in = true;
        if same {
            return;
        }
        let (x, y) = self.dip(xp, yp);
        self.mouse = (x, y);
        self.touch(now);
        if let Some(d) = &mut self.drag {
            let v = slider_value_at(x, d.track, d.min, d.max, d.step);
            if v != d.value {
                d.value = v;
                let id = d.id;
                self.pending = Some(UiAction::Set(id, Value::Float(v)));
                self.set_override(id, Value::Float(v), now);
                self.dirty = true;
            }
            return;
        }
        let h = self.hit_test(x, y, now);
        self.set_hover(h, now);
        if let (Some(p), Hit::Popup(Some(i))) = (&mut self.popup, h) && p.highlight != Some(i) {
            p.highlight = Some(i);
            self.dirty = true;
        }
    }

    pub fn on_mouse_leave(&mut self, now: u64) {
        self.mouse_in = false;
        self.last_move_px = (f32::NAN, f32::NAN);
        if self.drag.is_some() {
            return;
        }
        self.set_hover(Hit::None, now);
        if let Some(p) = &mut self.popup {
            p.highlight = None;
        }
        // Start hiding right away (unless something pins the bar).
        let deadline = self.last_activity_ns.saturating_add(self.autohide_ns);
        if !self.pinned() && now < deadline {
            self.last_activity_ns = now.saturating_sub(self.autohide_ns);
        }
        self.dirty = true;
    }

    pub fn on_mouse_button(&mut self, xp: f32, yp: f32, down: bool, now: u64) -> Option<UiAction> {
        let (x, y) = self.dip(xp, yp);
        self.mouse = (x, y);
        self.mouse_in = true;
        self.touch(now);
        self.dirty = true;
        if down {
            self.drag = None;
            let h = self.hit_test(x, y, now);
            self.hover = h;
            self.pressed = h;
            match h {
                Hit::Outside if self.popup.is_some() => {
                    self.popup = None;
                    self.pressed = Hit::None;
                    self.hover = self.hit_test(x, y, now);
                    None
                }
                Hit::Outside if self.sheet_open => {
                    self.pressed = Hit::None;
                    Some(UiAction::CloseSettings)
                }
                Hit::Row(i, Part::Slider) => {
                    let r = self.sheet.rows[i];
                    let RowCtl::Slider { v, min, max, step } = r.kind else { return None };
                    let track = slider_track(self.sheet.to_screen(r.ctl, self.scroll));
                    let nv = slider_value_at(x, track, min, max, step);
                    self.drag = Some(Drag { row: i, id: r.id, track, min, max, step, value: nv });
                    self.set_override(r.id, Value::Float(nv), now);
                    if (nv - v).abs() > 1e-6 { Some(UiAction::Set(r.id, Value::Float(nv))) } else { None }
                }
                Hit::Row(i, Part::Choice) => {
                    let r = self.sheet.rows[i];
                    if let RowCtl::Choice { n, sel } = r.kind && n > 0 {
                        self.popup = Some(Popup { sec: r.sec, row: r.row, id: r.id, selected: sel, highlight: sel, scroll: 0.0, open_ns: now, needs_scroll: true, layout: None });
                    }
                    None
                }
                _ => None,
            }
        } else {
            let pressed = std::mem::replace(&mut self.pressed, Hit::None);
            if let Some(d) = self.drag.take() {
                self.pending = None;
                self.set_override(d.id, Value::Float(d.value), now);
                self.hover = self.hit_test(x, y, now);
                return Some(UiAction::Set(d.id, Value::Float(d.value)));
            }
            let h = self.hit_test(x, y, now);
            self.hover = h;
            self.hover_since = now; // no tooltip right after a click
            // Press on a popup button, drag onto an item, release: select it (macOS behaviour).
            let same = h == pressed || (matches!(pressed, Hit::Row(_, Part::Choice)) && matches!(h, Hit::Popup(Some(_))));
            if !same {
                return None;
            }
            match h {
                Hit::BarButton(i) => Some(BarButton::ALL[i].action()),
                Hit::Close => Some(UiAction::CloseSettings),
                Hit::Row(i, Part::Toggle) => {
                    let r = self.sheet.rows[i];
                    let RowCtl::Toggle(v) = r.kind else { return None };
                    self.set_override(r.id, Value::Bool(!v), now);
                    self.toggle_anims.retain(|(id, _)| *id != r.id);
                    self.toggle_anims.push((r.id, now));
                    Some(UiAction::Set(r.id, Value::Bool(!v)))
                }
                Hit::Row(i, Part::Segment(k)) => {
                    let r = self.sheet.rows[i];
                    let RowCtl::Seg { n, sel } = r.kind else { return None };
                    if k == sel || k >= n {
                        return None;
                    }
                    self.set_override(r.id, Value::Index(k), now);
                    self.seg_anims.retain(|(id, _, _)| *id != r.id);
                    self.seg_anims.push((r.id, sel, now));
                    Some(UiAction::Set(r.id, Value::Index(k)))
                }
                Hit::Row(i, Part::Button) => Some(UiAction::Press(self.sheet.rows[i].id)),
                Hit::Popup(Some(k)) => self.select_popup(k, now),
                _ => None,
            }
        }
    }

    fn select_popup(&mut self, k: usize, now: u64) -> Option<UiAction> {
        let p = self.popup.take()?;
        self.dirty = true;
        if p.layout.is_none_or(|l| k >= l.n) {
            return None;
        }
        self.set_override(p.id, Value::Index(k), now);
        if p.selected == Some(k) { None } else { Some(UiAction::Set(p.id, Value::Index(k))) }
    }

    pub fn on_mouse_wheel(&mut self, xp: f32, yp: f32, delta: f32, now: u64) -> Option<UiAction> {
        // Contract: notches (1.0 = one WHEEL_DELTA click). Tolerate raw WHEEL_DELTA units too.
        let notches = if delta.abs() >= 30.0 { delta / 120.0 } else { delta };
        if notches == 0.0 || !notches.is_finite() {
            return None;
        }
        let (x, y) = self.dip(xp, yp);
        self.mouse = (x, y);
        self.touch(now);
        self.dirty = true;
        if let Some(p) = &mut self.popup {
            if let Some(l) = &p.layout {
                p.scroll = (p.scroll - notches * ITEM_H * 1.5).clamp(0.0, l.max_scroll);
            }
            return None;
        }
        if self.sheet_open {
            let h = self.hit_test(x, y, now);
            let scrolling = now.saturating_sub(self.last_scroll_ns) < 400 * MS;
            if let (Hit::Row(i, Part::Slider), false) = (h, scrolling) {
                let r = self.sheet.rows[i];
                let RowCtl::Slider { v, min, max, step } = r.kind else { return None };
                let v = self.override_float(r.id).unwrap_or(v);
                let steps = self.wheel_steps(notches);
                if steps == 0.0 {
                    return None;
                }
                let nv = snap_value(v + steps * step, min, max, step);
                if (nv - v).abs() < 1e-6 {
                    return None;
                }
                self.set_override(r.id, Value::Float(nv), now);
                return Some(UiAction::Set(r.id, Value::Float(nv)));
            }
            self.wheel_accum = 0.0;
            self.scroll_target = (self.scroll_target - notches * SCROLL_STEP).clamp(0.0, self.sheet.max_scroll);
            self.last_scroll_ns = now;
            return None;
        }
        // Wheel over the volume button changes the volume.
        if let Hit::BarButton(0) = self.hit_test(x, y, now) && let Some(v) = self.volume {
            let steps = self.wheel_steps(notches);
            let nv = snap_value(v + steps * 0.05, 0.0, 1.0, 0.05);
            if (nv - v).abs() > 1e-6 {
                self.volume = Some(nv);
                self.toast(&format!("Volume {}%", (nv * 100.0).round() as i32), now);
                return Some(UiAction::Set(SettingId::Volume, Value::Float(nv)));
            }
        }
        None
    }

    fn wheel_steps(&mut self, notches: f32) -> f32 {
        self.wheel_accum += notches;
        let steps = self.wheel_accum.trunc();
        self.wheel_accum -= steps;
        steps
    }

    fn ensure_popup_visible(p: &mut Popup) {
        let (Some(l), Some(i)) = (p.layout, p.highlight) else { return };
        let view = l.rect.h - 2.0 * POP_PAD;
        let top = i as f32 * ITEM_H;
        if top < p.scroll {
            p.scroll = top;
        } else if top + ITEM_H > p.scroll + view {
            p.scroll = (top + ITEM_H - view).min(l.max_scroll);
        }
    }

    pub fn on_key(&mut self, key: Key, _mods: Mods, now: u64) -> Option<UiAction> {
        // A hotkey may have toggled the stats/stopwatch overlay: draw once so we learn about it.
        self.probe_until = now + 300 * MS;
        if let Some(p) = &mut self.popup {
            self.dirty = true;
            let n = p.layout.map(|l| l.n).unwrap_or(0);
            match key {
                Key::Escape => self.popup = None,
                Key::Up => {
                    p.highlight = Some(match p.highlight {
                        Some(i) => i.saturating_sub(1),
                        None => n.saturating_sub(1),
                    });
                    Self::ensure_popup_visible(p);
                }
                Key::Down => {
                    p.highlight = Some(match p.highlight {
                        Some(i) if i + 1 < n => i + 1,
                        Some(i) => i,
                        None => 0,
                    });
                    Self::ensure_popup_visible(p);
                }
                Key::Enter | Key::Space => {
                    if let Some(i) = p.highlight {
                        return self.select_popup(i, now).or(Some(CONSUMED));
                    }
                }
                _ => {}
            }
            return Some(CONSUMED);
        }
        if self.sheet_open {
            let page = (self.sheet.viewport.h - 40.0).max(40.0);
            let d = match key {
                Key::Escape => return Some(UiAction::CloseSettings),
                Key::Up => -40.0,
                Key::Down => 40.0,
                Key::PageUp => -page,
                Key::PageDown => page,
                Key::Home => -1e9,
                Key::End => 1e9,
                _ => return None,
            };
            self.scroll_target = (self.scroll_target + d).clamp(0.0, self.sheet.max_scroll);
            self.last_scroll_ns = now;
            self.dirty = true;
            return Some(CONSUMED);
        }
        None
    }

    pub fn set_settings_open(&mut self, open: bool, now: u64) {
        // No-op when unchanged: `CONSUMED` (OpenSettings) comes back here while the sheet is
        // open and must not close a popup the user is navigating with the keyboard.
        if open == self.sheet_open {
            return;
        }
        if open {
            self.scroll = 0.0;
            self.scroll_target = 0.0;
            // Flash the scroll indicator so overflowing content is discoverable.
            self.last_scroll_ns = now;
        }
        self.sheet_open = open;
        self.sheet_fade.set(open, now);
        self.popup = None;
        self.drag = None;
        self.pressed = Hit::None;
        self.touch(now);
        let (x, y) = self.mouse;
        self.hover = if self.mouse_in { self.hit_test(x, y, now) } else { Hit::None };
        self.dirty = true;
    }

    pub fn toast(&mut self, msg: &str, now: u64) {
        match &mut self.toast {
            // Same message again (e.g. repeated volume steps): keep it up without re-fading.
            Some((m, t0)) if now.saturating_sub(*t0) < (TOAST_IN_MS + TOAST_HOLD_MS) * MS => {
                m.clear();
                m.push_str(msg);
                *t0 = now.saturating_sub(TOAST_IN_MS * MS).max(*t0);
            }
            _ => self.toast = Some((msg.to_owned(), now)),
        }
        self.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 10_000 * MS;

    fn with_bar() -> UiState {
        let mut s = UiState::new();
        s.bar = bar_layout(1920.0, 1080.0, 0.0);
        s.bar_drawn = true;
        s.win = (1920.0, 1080.0);
        s
    }

    #[test]
    fn hidden_until_mouse_moves_then_autohides() {
        let mut s = with_bar();
        assert!(!s.wants_draw(T0));
        assert!(!s.cursor_visible(T0));
        s.on_mouse_move(100.0, 100.0, T0);
        assert!(s.wants_draw(T0 + MS));
        assert!(s.is_animating(T0 + MS));
        assert!((s.bar_t(T0 + 90 * MS) - 0.5).abs() < 0.01);
        assert_eq!(s.bar_t(T0 + 1000 * MS), 1.0);
        // autohide 1500 ms + 180 ms fade
        assert!(s.bar_t(T0 + 1600 * MS) > 0.0 && s.bar_t(T0 + 1600 * MS) < 1.0);
        assert_eq!(s.bar_t(T0 + 1700 * MS), 0.0);
        assert!(!s.cursor_visible(T0 + 1700 * MS));
        assert!(!s.wants_draw(T0 + 1700 * MS));
    }

    #[test]
    fn bar_springs_in_and_bubbles_fade() {
        let mut s = with_bar();
        s.on_mouse_move(100.0, 100.0, T0);
        assert!((s.bar_scale(T0) - BAR_SCALE_FROM).abs() < 1e-4);
        let peak = (0..=50).map(|i| s.bar_scale(T0 + i * 5 * MS)).fold(0.0f32, f32::max);
        assert!(peak > 1.0 && peak < 1.01, "slight overshoot, got {peak}");
        assert_eq!(s.bar_scale(T0 + SPRING_MS * MS), 1.0);
        // Visible but idle: still animating until the spring has settled.
        let b = s.bar.buttons[2];
        s.on_mouse_move(b.cx(), b.cy(), T0 + 200 * MS);
        assert!(s.is_animating(T0 + 240 * MS));
        let [hov, _] = s.bubbles(T0 + 200 * MS + BUBBLE_IN_MS * MS);
        assert_eq!(hov.map(|h| (h.0, h.1, h.2)), Some((2, 1.0, 1.0)));
        s.on_mouse_move(b.cx(), b.cy() - 300.0, T0 + 600 * MS);
        let [hov, out] = s.bubbles(T0 + 600 * MS);
        assert!(hov.is_none() && out.is_some_and(|o| o.0 == 2 && o.1 > 0.99));
        assert!(s.bubbles(T0 + 600 * MS + BUBBLE_OUT_MS * MS)[1].is_none());
        // Hiding shrinks it back a little.
        let late = T0 + 600 * MS + s.autohide_ns + 90 * MS;
        assert!(s.bar_scale(late) < 1.0 && s.bar_scale(late) > BAR_SCALE_FROM);
    }

    #[test]
    fn spurious_identical_moves_are_ignored() {
        let mut s = with_bar();
        s.on_mouse_move(50.0, 50.0, T0);
        let late = T0 + 5000 * MS;
        assert_eq!(s.bar_t(late), 0.0);
        s.on_mouse_move(50.0, 50.0, late);
        assert_eq!(s.bar_t(late + 100 * MS), 0.0);
        s.on_mouse_move(51.0, 50.0, late);
        assert!(s.bar_t(late + 100 * MS) > 0.0);
    }

    #[test]
    fn hovering_bar_pins_it_and_buttons_fire() {
        let mut s = with_bar();
        let b = s.bar.buttons[4];
        s.on_mouse_move(b.cx(), b.cy(), T0);
        // Bar not yet visible enough for hits on the very first move; move again after fade-in.
        s.on_mouse_move(b.cx() + 1.0, b.cy(), T0 + 200 * MS);
        assert_eq!(s.hover, Hit::BarButton(4));
        assert_eq!(s.bar_t(T0 + 60_000 * MS), 1.0, "pinned while hovered");
        assert!(s.tooltip(T0 + 1000 * MS).is_some());
        assert_eq!(s.on_mouse_button(b.cx(), b.cy(), true, T0 + 300 * MS), None);
        assert_eq!(s.on_mouse_button(b.cx(), b.cy(), false, T0 + 310 * MS), Some(UiAction::OpenSettings));
        let m = s.bar.buttons[0];
        s.on_mouse_button(m.cx(), m.cy(), true, T0 + 400 * MS);
        assert_eq!(s.on_mouse_button(m.cx(), m.cy(), false, T0 + 410 * MS), Some(UiAction::ToggleMute));
    }

    #[test]
    fn sheet_closes_on_escape_and_outside_click() {
        let mut s = with_bar();
        s.set_settings_open(true, T0);
        assert!(s.cursor_visible(T0 + 10_000 * MS));
        assert_eq!(s.on_key(Key::Escape, Mods::default(), T0), Some(UiAction::CloseSettings));
        s.sheet.valid = true;
        s.sheet.rect = Rect::new(690.0, 200.0, 540.0, 600.0);
        s.sheet.close = Rect::new(1186.0, 216.0, 28.0, 28.0);
        assert_eq!(s.on_mouse_button(10.0, 10.0, true, T0 + MS), Some(UiAction::CloseSettings));
        assert_eq!(s.on_mouse_button(1200.0, 230.0, true, T0 + 2 * MS), None);
        assert_eq!(s.on_mouse_button(1200.0, 230.0, false, T0 + 3 * MS), Some(UiAction::CloseSettings));
        // Keys other than navigation pass through to the hotkeys.
        assert_eq!(s.on_key(Key::F(3), Mods::default(), T0), None);
    }

    #[test]
    fn probe_after_key_and_overlays_keep_drawing() {
        let mut s = UiState::new();
        assert!(!s.wants_draw(T0));
        s.on_key(Key::F(3), Mods::default(), T0);
        assert!(s.wants_draw(T0 + MS) && s.is_animating(T0 + MS));
        s.begin_frame(true, false, T0 + 2 * MS, 1.0);
        assert!(s.wants_draw(T0 + 10_000 * MS));
        assert!(!s.is_animating(T0 + 10_000 * MS), "static stats overlay needs no redraws of its own");
        s.begin_frame(false, true, T0 + 3 * MS, 1.0);
        assert_eq!(s.stopwatch_t0, T0 + 3 * MS);
        assert!(s.is_animating(T0 + 10_000 * MS));
    }

    #[test]
    fn popup_keyboard_survives_consumed_roundtrip() {
        let mut s = with_bar();
        s.set_settings_open(true, T0);
        s.sheet.valid = true;
        s.sheet.rect = Rect::new(690.0, 100.0, 540.0, 800.0);
        s.sheet.viewport = Rect::new(690.0, 160.0, 540.0, 720.0);
        s.sheet.close = Rect::new(1186.0, 116.0, 28.0, 28.0);
        s.sheet.rows.push(RowLayout {
            sec: 0,
            row: 1,
            id: SettingId::Mode,
            y: 40.0,
            h: 44.0,
            ctl: Rect::new(300.0, 48.0, 200.0, 28.0),
            label_w: 200.0,
            label_h: 17.0,
            detail_h: 0.0,
            first: false,
            kind: RowCtl::Choice { n: 5, sel: Some(2) },
        });
        // Control on screen: x 990..1190, y 208..236.
        assert_eq!(s.on_mouse_button(1000.0, 220.0, true, T0 + MS), None);
        assert!(s.popup.is_some());
        assert_eq!(s.on_mouse_button(1000.0, 220.0, false, T0 + 2 * MS), None);
        s.popup.as_mut().unwrap().layout = Some(PopupLayout { rect: Rect::new(960.0, 240.0, 240.0, 150.0), n: 5, max_scroll: 0.0 });
        assert_eq!(s.on_key(Key::Down, Mods::default(), T0 + 3 * MS), Some(CONSUMED));
        s.set_settings_open(true, T0 + 3 * MS); // what the app does with CONSUMED
        assert!(s.popup.is_some(), "popup must survive the consumed-key round trip");
        assert_eq!(s.on_key(Key::Enter, Mods::default(), T0 + 4 * MS), Some(UiAction::Set(SettingId::Mode, Value::Index(3))));
        assert!(s.popup.is_none());
        // Wheel over the sheet scrolls (clamped), it does not leak to the app.
        s.sheet.max_scroll = 300.0;
        assert_eq!(s.on_mouse_wheel(800.0, 500.0, -1.0, T0 + 5 * MS), None);
        assert_eq!(s.scroll_target, SCROLL_STEP);
        assert_eq!(s.on_mouse_wheel(800.0, 500.0, 120.0 * 10.0, T0 + 6 * MS), None);
        assert_eq!(s.scroll_target, 0.0);
    }

    #[test]
    fn toast_fades_out() {
        let mut s = UiState::new();
        s.toast("Screenshot saved", T0);
        assert!(s.wants_draw(T0));
        assert_eq!(s.toast_alpha(T0 + 1000 * MS), 1.0);
        assert_eq!(s.toast_alpha(T0 + 3000 * MS), 0.0);
        s.begin_frame(false, false, T0 + 3000 * MS, 1.0);
        assert!(s.toast.is_none());
        assert!(!s.wants_draw(T0 + 3000 * MS));
    }
}
