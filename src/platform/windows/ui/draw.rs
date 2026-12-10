//! Per-frame drawing of every UI element. Layouts computed here are stored in `UiState` so
//! the next hit test matches exactly what was rendered.
//!
//! Cost control: the settings sheet content, the stats panel and the static part of the
//! stopwatch are rendered into cached offscreen layers that are only redrawn when their
//! content key changes; a frame with nothing changing just composites them. Every glass
//! surface is drawn first (backdrop, tint, light), its text after it, never through the bend.
use super::UiFrameState;
use super::anim::{MS, ease_in_out, ease_out, lerp, progress};
use super::gfx::{Gfx, Hasher, LAYER_BAR, LAYER_BAR_HALO, LAYER_CLOCK, LAYER_SHEET, LAYER_STATS, SURF_BAR, SURF_BUBBLE, SURF_CLOCK, SURF_POPUP, SURF_SHEET, SURF_STATS, SURF_TIP, SURF_TOAST};
use super::layout::*;
use super::state::*;
use super::theme::{BLACK, Theme, WHITE, rgb, theme};
use crate::core::stats::StatsSnapshot;
use crate::core::ui_model::{BarButton, Control, Row, SettingId};
use std::fmt::Write;

const G_VOLUME: &str = "\u{E767}";
const G_MUTE: &str = "\u{E74F}";
const G_STATS: &str = "\u{E9D9}";
const G_STOPWATCH: &str = "\u{E916}";
const G_FULLSCREEN: &str = "\u{E740}";
const G_WINDOW: &str = "\u{E73F}";
const G_SETTINGS: &str = "\u{E713}";
const G_CLOSE: &str = "\u{E711}";
const G_CHEVRON: &str = "\u{E70D}";
const G_CHECK: &str = "\u{E73E}";

const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
const STATS_LABELS: &str = "in / out\npipeline\nupload\nOS capture\njitter\ndropped / late";

/// Draw everything visible. `g.begin()` has been called; the caller ends the frame.
pub fn frame(g: &mut Gfx, s: &mut UiState, st: &UiFrameState, sbuf: &mut String, sbuf2: &mut String, bar_a: f32, sheet_t: f32) {
    let now = st.now_ns;
    let th = theme(st.dark);
    let win = s.win;
    let px = g.px;
    let screen = Rect::new(0.0, 0.0, win.0, win.1);
    let vr = {
        let [x, y, w, h] = st.video_rect;
        let r = Rect::new(x / px, y / px, w / px, h / px).intersect(&screen);
        if r.w < 160.0 || r.h < 120.0 { screen } else { r }
    };

    // ---- layouts (before drawing: the blur sources depend on them)
    s.bar = bar_layout(win.0, win.1, ((1.0 - bar_a) * SLIDE).round());
    s.bar_drawn = bar_a > 0.0;
    let sheet_a = ease_out(sheet_t);
    if sheet_t > 0.0 {
        build_sheet(&mut s.sheet, g, st.sections, &s.overrides, win.0, win.1, ((1.0 - sheet_a) * 10.0).round());
        s.clamp_scroll();
        layout_popup(g, s, st);
    } else {
        s.sheet.valid = false;
        s.popup = None;
    }

    // ---- geometry of the other glass surfaces, then copy the video under every one of them
    // before anything is drawn on top of it
    let tip = if bar_a > 0.0 { s.tooltip(now).map(|(i, ta)| (i, tooltip_rect(g, s, st, i, win), ta * bar_a)) } else { None };
    let toast = toast_geom(g, s, win, now);
    let stats = st.stats.map(|sn| stats_geom(g, sn, st.stats_lines, vr, sbuf, sbuf2));
    if bar_a > 0.0 {
        g.capture(s.bar.rect, th.bar.margin());
    }
    if sheet_t > 0.0 {
        g.capture(s.sheet.rect, th.sheet.margin());
    }
    if let Some((_, r, _)) = tip {
        g.capture(r, th.toast.margin());
    }
    if let Some((r, _)) = toast {
        g.capture(r, th.toast.margin());
    }

    if let Some(sg) = &stats {
        draw_stats(g, th, sg, sbuf, sbuf2);
    }
    if st.stopwatch {
        draw_stopwatch(g, s, th, vr, win, now);
    }
    if bar_a > 0.0 {
        draw_bar(g, s, st, th, bar_a, now);
        if let Some((i, r, ta)) = tip {
            draw_tooltip(g, st, th, i, r, ta);
        }
    }
    if sheet_t > 0.0 && s.sheet.valid {
        draw_sheet(g, s, st, th, sheet_a, now, win, sbuf);
        draw_popup(g, s, st, th, sheet_a, now);
    }
    if let Some((r, a)) = toast {
        draw_toast(g, s, th, r, a);
    }
}

fn layout_popup(g: &mut Gfx, s: &mut UiState, st: &UiFrameState) {
    let Some(p) = s.popup else { return };
    let opts = match st.sections.get(p.sec).and_then(|x| x.rows.get(p.row)) {
        Some(Row { id, control: Control::Choice { options, .. }, .. }) if *id == p.id && !options.is_empty() => options,
        _ => {
            s.popup = None;
            return;
        }
    };
    let Some(rl) = s.sheet.rows.iter().find(|r| r.sec == p.sec && r.row == p.row) else {
        s.popup = None;
        return;
    };
    let anchor = s.sheet.to_screen(rl.ctl, s.scroll);
    let l = popup_layout(g, opts, anchor, s.win.0, s.win.1);
    if let Some(p) = &mut s.popup {
        p.layout = Some(l);
        if p.needs_scroll {
            p.scroll = l.scroll_for(p.selected.unwrap_or(0));
            p.needs_scroll = false;
        } else {
            p.scroll = p.scroll.clamp(0.0, l.max_scroll);
        }
    }
}

// ------------------------------------------------------------------ bar

fn draw_bar(g: &mut Gfx, s: &UiState, st: &UiFrameState, th: &Theme, a: f32, now: u64) {
    let b = s.bar;
    let r = g.snap(b.rect);
    let scale = s.bar_scale(now);
    let c = (r.cx(), r.cy());
    g.glass(SURF_BAR, r, BAR_R, a, scale, &th.bar);
    // Hover bubbles: small glass drops behind the icons, springing in, fading out.
    for (i, ba, bs, pressed) in s.bubbles(now).into_iter().flatten() {
        let br = b.buttons[i];
        // Follow the bar's own scale about its centre; keep the size (one cached atlas).
        let (bx, by) = (c.0 + (br.cx() - c.0) * scale, c.1 + (br.cy() - c.1) * scale);
        let br = g.snap(Rect::new(bx - br.w * 0.5, by - br.h * 0.5, br.w, br.h));
        let mut look = th.bubble;
        if pressed {
            look.tint = th.pill_pressed;
        }
        g.glass(SURF_BUBBLE, br, br.w * 0.5, a * ba, scale * bs, &look);
    }
    let ok = st.status.is_empty();
    let label = if ok { st.mode_label } else { st.status };
    let mut key = Hasher::default();
    key.str(label);
    key.u64((st.dark as u64) | (ok as u64) << 1 | (st.muted as u64) << 2 | (st.stats.is_some() as u64) << 3 | (st.stopwatch as u64) << 4 | (st.fullscreen as u64) << 5 | (s.sheet_open as u64) << 6);
    key.f32(r.w);
    // Label, dot and icons only change with the state: cache them (and their soft halo), blit per frame.
    if g.layer_begin(LAYER_BAR, r, key.finish()) {
        g.fill_circle(b.dot.0, b.dot.1, 4.0, if ok { th.dot_ok } else { th.amber });
        g.text_vc(Font::Body, label, b.label.x, b.label.cy(), b.label.w, th.text);
        for (i, btn) in BarButton::ALL.iter().enumerate() {
            let (glyph, active) = match btn {
                BarButton::Mute => (if st.muted { G_MUTE } else { G_VOLUME }, false),
                BarButton::Stats => (G_STATS, st.stats.is_some()),
                BarButton::TestPattern => (G_STOPWATCH, st.stopwatch),
                BarButton::Fullscreen => (if st.fullscreen { G_WINDOW } else { G_FULLSCREEN }, false),
                BarButton::Settings => (G_SETTINGS, s.sheet_open),
            };
            g.text_in(Font::Icon, glyph, b.buttons[i], if active { th.accent } else { th.text });
        }
        g.layer_end();
        g.layer_halo(LAYER_BAR, LAYER_BAR_HALO, 2.5, th.halo);
    }
    g.layer_draw_scaled(LAYER_BAR_HALO, a, scale, c);
    g.layer_draw_scaled(LAYER_BAR, a, scale, c);
}

fn tooltip_text(b: BarButton, st: &UiFrameState) -> &'static str {
    match (b, st.muted, st.stats.is_some(), st.stopwatch, st.fullscreen) {
        (BarButton::Mute, true, ..) => "Unmute",
        (BarButton::Mute, false, ..) => "Mute",
        (BarButton::Stats, _, true, ..) => "Hide stats",
        (BarButton::Stats, _, false, ..) => "Show stats",
        (BarButton::TestPattern, _, _, true, _) => "Hide latency stopwatch",
        (BarButton::Fullscreen, .., true) => "Exit full screen",
        (BarButton::Fullscreen, .., false) => "Full screen",
        _ => b.tooltip(),
    }
}

fn tooltip_rect(g: &mut Gfx, s: &UiState, st: &UiFrameState, i: usize, win: (f32, f32)) -> Rect {
    let text = tooltip_text(BarButton::ALL[i], st);
    let (tw, _) = g.measure(Font::Small, text, 300.0);
    let w = (tw + 24.0).ceil();
    let h = 28.0;
    let b = s.bar.buttons[i];
    let x = (b.cx() - w * 0.5).clamp(8.0, (win.0 - 8.0 - w).max(8.0));
    g.snap(Rect::new(x, s.bar.rect.y - 10.0 - h, w, h))
}

fn draw_tooltip(g: &mut Gfx, st: &UiFrameState, th: &Theme, i: usize, r: Rect, a: f32) {
    let text = tooltip_text(BarButton::ALL[i], st);
    g.glass(SURF_TIP, r, r.h * 0.5, a, 1.0, &th.toast);
    g.text_in(Font::Small, text, r, th.text.mul_a(a));
}

// ------------------------------------------------------------------ sheet

fn hit_code(h: Hit) -> u64 {
    let part = |p: Part| -> u64 {
        match p {
            Part::Toggle => 1,
            Part::Segment(k) => 2 | (k as u64) << 4,
            Part::Slider => 3,
            Part::Choice => 4,
            Part::Button => 5,
        }
    };
    match h {
        Hit::None => 0,
        Hit::BarButton(i) => 1 | (i as u64) << 8,
        Hit::Bar => 2,
        Hit::Close => 3,
        Hit::Sheet => 4,
        Hit::Row(i, p) => 5 | (i as u64) << 8 | part(p) << 32,
        Hit::Popup(o) => 6 | o.map_or(0xffff, |x| x as u64) << 8,
        Hit::Outside => 7,
    }
}

/// Everything the cached sheet content depends on.
fn sheet_key(s: &UiState, st: &UiFrameState, now: u64) -> u64 {
    let mut h = Hasher::default();
    h.u64(st.dark as u64);
    h.f32(s.sheet.rect.w);
    h.f32(s.sheet.rect.h);
    h.f32(s.scroll);
    h.u64(hit_code(s.hover));
    h.u64(hit_code(s.pressed));
    match s.drag {
        Some(d) => {
            h.u64(d.row as u64);
            h.f32(d.value);
        }
        None => h.u64(u64::MAX),
    }
    h.u64(s.popup.map_or(u64::MAX, |p| (p.sec as u64) << 32 | p.row as u64));
    let animating = s.toggle_anims.iter().any(|(_, t)| now.saturating_sub(*t) < TOGGLE_MS * MS) || s.seg_anims.iter().any(|(_, _, t)| now.saturating_sub(*t) < SEG_MS * MS);
    if animating {
        h.u64(now);
    }
    for r in &s.sheet.rows {
        h.f32(r.y);
        h.f32(r.h);
        h.f32(r.ctl.x);
        h.f32(r.ctl.w);
        match r.kind {
            RowCtl::Toggle(b) => h.u64(b as u64),
            RowCtl::Seg { n, sel } => h.u64((n as u64) << 32 | sel as u64),
            RowCtl::Slider { v, .. } => h.f32(v),
            RowCtl::Choice { n, sel } => h.u64((n as u64) << 32 | sel.map_or(0xffff_ffff, |x| x as u64)),
            RowCtl::Button | RowCtl::Info => h.u64(9),
        }
    }
    for sec in st.sections {
        h.str(sec.title);
        for row in &sec.rows {
            h.str(&row.label);
            h.str(row.detail.as_deref().unwrap_or(""));
            match &row.control {
                Control::Choice { options, selected } => h.str(choice_text(options, *selected)),
                Control::Segmented { options, .. } => options.iter().for_each(|o| h.str(o)),
                Control::Slider { unit, .. } => h.str(unit),
                Control::Button(t) => h.str(t),
                Control::Info(t) => h.str(t),
                Control::Toggle(_) => {}
            }
        }
    }
    h.finish()
}

#[allow(clippy::too_many_arguments)]
fn draw_sheet(g: &mut Gfx, s: &UiState, st: &UiFrameState, th: &Theme, a: f32, now: u64, win: (f32, f32), sbuf: &mut String) {
    let lay = &s.sheet;
    let rect = lay.rect;
    g.fill_rect(Rect::new(0.0, 0.0, win.0, win.1), th.dim.mul_a(a));
    g.glass(SURF_SHEET, rect, SHEET_R, a, 1.0, &th.sheet);
    if g.layer_begin(LAYER_SHEET, rect, sheet_key(s, st, now)) {
        sheet_content(g, s, st, th, now, sbuf);
        g.layer_end();
    }
    g.layer_draw(LAYER_SHEET, a);

    // Scroll indicator: while scrolling and briefly after (also right after opening).
    if lay.max_scroll > 0.5 {
        let moving = (s.scroll - s.scroll_target).abs() > 0.25;
        let ia = if moving { 1.0 } else { 1.0 - progress(now, s.last_scroll_ns + 500 * MS, (SCROLLBAR_MS - 500) * MS) };
        if ia > 0.0 {
            let v = lay.viewport;
            let th_h = (v.h * v.h / lay.content_h).max(28.0);
            let y = v.y + 2.0 + (s.scroll / lay.max_scroll) * (v.h - th_h - 4.0);
            g.fill_rrect(Rect::new(v.right() - 7.0, y, 3.5, th_h), 1.75, th.text3.mul_a(a * ia));
        }
    }
}

/// Header and scrolled rows, drawn at full opacity into the cached sheet layer.
fn sheet_content(g: &mut Gfx, s: &UiState, st: &UiFrameState, th: &Theme, now: u64, sbuf: &mut String) {
    let lay = &s.sheet;
    let rect = lay.rect;
    g.text_vc(Font::Title, "Settings", rect.x + CARD_INSET + 4.0, rect.y + SHEET_HEADER * 0.5, rect.w - 80.0, th.text);
    let c = lay.close;
    let cbg = if s.pressed == Hit::Close {
        th.pressed
    } else if s.hover == Hit::Close {
        th.control_hover
    } else {
        th.control
    };
    g.fill_circle(c.cx(), c.cy(), c.w * 0.5, cbg);
    g.text_in(Font::IconSmall, G_CLOSE, c, th.text2);
    let sep = (s.scroll / 12.0).clamp(0.0, 1.0);
    if sep > 0.0 {
        g.hline(rect.x, rect.right(), lay.viewport.y, th.separator.mul_a(sep));
    }

    let vp = g.snap(lay.viewport);
    g.clip(vp);
    let ox = rect.x;
    let oy = lay.viewport.y - s.scroll;
    for &(si, y) in &lay.titles {
        let yy = oy + y;
        if yy > vp.bottom() || yy + 24.0 < vp.y {
            continue;
        }
        sbuf.clear();
        for ch in st.sections[si].title.chars() {
            sbuf.extend(ch.to_uppercase());
        }
        g.text_at(Font::Section, sbuf, ox + CARD_INSET + ROW_PX, yy, rect.w - 2.0 * (CARD_INSET + ROW_PX), th.text2);
    }
    for card in &lay.cards {
        let r = card.offset(ox, oy);
        if r.bottom() < vp.y || r.y > vp.bottom() {
            continue;
        }
        g.fill_rrect(g.snap(r), CARD_R, th.card);
    }
    let card_x = ox + CARD_INSET;
    let card_r = rect.right() - CARD_INSET;
    for (i, r) in lay.rows.iter().enumerate() {
        let ry = oy + r.y;
        if ry > vp.bottom() || ry + r.h < vp.y {
            continue;
        }
        let Some(row) = st.sections.get(r.sec).and_then(|x| x.rows.get(r.row)) else { continue };
        if !r.first {
            g.hline(card_x + ROW_PX, card_r, ry, th.separator);
        }
        let text_h = r.label_h + if r.detail_h > 0.0 { 2.0 + r.detail_h } else { 0.0 };
        let ty = ry + ((r.h - text_h) * 0.5).floor();
        g.text_at(Font::Body, &row.label, card_x + ROW_PX, ty, r.label_w, th.text);
        if let Some(d) = row.detail.as_deref().filter(|d| !d.is_empty()) {
            g.text_at(Font::Caption, d, card_x + ROW_PX, ty + r.label_h + 2.0, r.label_w, th.text2);
        }
        draw_control(g, s, th, now, i, r, row, r.ctl.offset(ox, oy), sbuf);
    }
    g.unclip();
}

#[allow(clippy::too_many_arguments)]
fn draw_control(g: &mut Gfx, s: &UiState, th: &Theme, now: u64, i: usize, r: &RowLayout, row: &Row, ctl: Rect, sbuf: &mut String) {
    let hov = matches!(s.hover, Hit::Row(j, _) if j == i);
    let pressed = matches!(s.pressed, Hit::Row(j, _) if j == i);
    match (&row.control, r.kind) {
        (_, RowCtl::Toggle(v)) => {
            let mut p = if v { 1.0 } else { 0.0 };
            if let Some((_, t)) = s.toggle_anims.iter().find(|(id, _)| *id == r.id) {
                let e = ease_out(progress(now, *t, TOGGLE_MS * MS));
                p = if v { e } else { 1.0 - e };
            }
            let tr = g.snap(ctl);
            g.fill_rrect(tr, TOGGLE_H * 0.5, th.toggle_off.lerp(th.green, p));
            let kx = tr.x + 2.0 + 10.0 + p * (TOGGLE_W - 24.0);
            let ky = tr.cy();
            g.fill_circle(kx, ky + 0.75, 10.5, BLACK.mul_a(0.16));
            g.fill_circle(kx, ky, 10.0, WHITE);
        }
        (Control::Segmented { options, .. }, RowCtl::Seg { n, sel }) => {
            let cr = g.snap(ctl);
            g.fill_rrect(cr, 8.0, th.control);
            if let Hit::Row(j, Part::Segment(k)) = s.hover && j == i && k != sel {
                g.fill_rrect(segment_rect(cr, n, k), 6.0, th.hover);
            }
            let mut sr = segment_rect(cr, n, sel);
            if let Some((_, from, t)) = s.seg_anims.iter().find(|(id, _, _)| *id == r.id) {
                let fr = segment_rect(cr, n, *from);
                sr.x = lerp(fr.x, sr.x, ease_in_out(progress(now, *t, SEG_MS * MS)));
            }
            if !th.dark {
                g.fill_rrect(sr.offset(0.0, 0.5), 6.0, BLACK.mul_a(0.10));
            }
            g.fill_rrect(sr, 6.0, th.seg_selected);
            let hl = g.hairline();
            for k in 1..n {
                if k != sel && k != sel + 1 {
                    let x = segment_rect(cr, n, k).x;
                    g.fill_rect(Rect::new(x - hl * 0.5, cr.y + 7.0, hl, cr.h - 14.0), th.separator);
                }
            }
            for (k, o) in options.iter().enumerate() {
                g.text_in(Font::Small, o, segment_rect(cr, n, k), th.text);
            }
        }
        (Control::Slider { unit, .. }, RowCtl::Slider { v, min, max, .. }) => {
            let drag = s.drag.filter(|d| d.row == i);
            let v = drag.map(|d| d.value).unwrap_or(v);
            let tr = slider_track(ctl);
            let tx = tr.x + slider_frac(v, min, max) * tr.w;
            g.fill_rrect(tr, 2.0, th.track);
            g.fill_rrect(Rect::new(tr.x - 2.0, tr.y, tx - tr.x + 2.0, tr.h), 2.0, th.accent);
            let kr = if drag.is_some() || (hov && pressed) { THUMB_R + 1.0 } else { THUMB_R };
            g.fill_circle(tx, tr.cy() + 0.75, kr + 0.5, BLACK.mul_a(0.20));
            g.fill_circle(tx, tr.cy(), kr, WHITE);
            slider_text(sbuf, v, unit);
            let vr = slider_value_rect(ctl);
            g.text_right(Font::Body, sbuf, vr.right(), vr.cy(), vr.w, th.text2);
        }
        (Control::Choice { options, .. }, RowCtl::Choice { n, sel }) => {
            let cr = g.snap(ctl);
            let open = s.popup.as_ref().is_some_and(|p| p.sec == r.sec && p.row == r.row);
            let bg = if open || pressed {
                th.pressed
            } else if hov && n > 0 {
                th.control_hover
            } else {
                th.control
            };
            g.fill_rrect(cr, 7.0, bg);
            let tc = if sel.is_some() && n > 0 { th.text } else { th.text3 };
            g.text_vc(Font::Body, choice_text(options, sel), cr.x + 10.0, cr.cy(), cr.w - 10.0 - 26.0, tc);
            if n > 0 {
                g.text_in(Font::IconSmall, G_CHEVRON, Rect::new(cr.right() - 26.0, cr.y + 1.0, 22.0, cr.h), th.text2);
            }
        }
        (Control::Button(label), RowCtl::Button) => {
            let cr = g.snap(ctl);
            let base = if r.id == SettingId::Quit { th.red } else { th.accent };
            let c = if pressed && hov {
                base.shade(-0.18)
            } else if hov {
                base.shade(0.10)
            } else {
                base
            };
            g.fill_rrect(cr, 7.0, c);
            g.text_in(Font::BodyBold, label, cr, WHITE);
        }
        (Control::Info(t), RowCtl::Info) => {
            g.text_right(Font::Body, t, ctl.right(), ctl.cy(), INFO_MAX, th.text2);
        }
        _ => {}
    }
}

fn draw_popup(g: &mut Gfx, s: &UiState, st: &UiFrameState, th: &Theme, sheet_a: f32, now: u64) {
    let Some(p) = &s.popup else { return };
    let Some(l) = p.layout else { return };
    let Some(Row { control: Control::Choice { options, .. }, .. }) = st.sections.get(p.sec).and_then(|x| x.rows.get(p.row)) else { return };
    let a = sheet_a * ease_out(progress(now, p.open_ns, POPUP_MS * MS));
    let r = l.rect;
    // The popup's glass bends the sheet under it: copy that region again once the sheet is drawn.
    g.flush();
    g.capture(r, th.popup.margin());
    g.glass(SURF_POPUP, r, POP_R, a, 1.0, &th.popup);
    g.clip(g.snap(r.inflate(-1.0, -2.0)));
    let first = (p.scroll / ITEM_H).floor().max(0.0) as usize;
    let last = (((p.scroll + r.h) / ITEM_H).ceil() as usize + 1).min(l.n).min(options.len());
    for (k, opt) in options.iter().enumerate().take(last).skip(first) {
        let ir = l.item_rect(k, p.scroll);
        let hl = p.highlight == Some(k);
        if hl {
            g.fill_rrect(ir, 6.0, th.popup_hl.mul_a(a));
        }
        let tc = if hl { WHITE } else { th.text };
        if p.selected == Some(k) {
            g.text_in(Font::IconSmall, G_CHECK, Rect::new(ir.x + 5.0, ir.y, 18.0, ir.h), tc.mul_a(a));
        }
        g.text_vc(Font::Body, opt, ir.x + POP_CHECK_W, ir.cy(), ir.w - POP_CHECK_W - 10.0, tc.mul_a(a));
    }
    g.unclip();
    if l.max_scroll > 0.5 {
        let vh = r.h - 2.0 * POP_PAD;
        let content = vh + l.max_scroll;
        let th_h = (vh * vh / content).max(20.0);
        let y = r.y + POP_PAD + (p.scroll / l.max_scroll) * (vh - th_h);
        g.fill_rrect(Rect::new(r.right() - 6.0, y, 3.0, th_h), 1.5, th.text3.mul_a(a));
    }
}

// ------------------------------------------------------------------ overlays

fn stats_values(buf: &mut String, s: &StatsSnapshot) {
    buf.clear();
    let _ = writeln!(buf, "{:.1} / {:.1} fps", s.fps_in, s.fps_out);
    let _ = writeln!(buf, "{:.2} avg  {:.2} p99  {:.2} max ms", s.pipe_avg_ms, s.pipe_p99_ms, s.pipe_max_ms);
    let _ = writeln!(buf, "{:.2} ms", s.upload_avg_ms);
    let _ = match s.device_age_avg_ms {
        Some(v) => writeln!(buf, "{v:.2} ms"),
        None => writeln!(buf, "n/a"),
    };
    let _ = writeln!(buf, "{:.2} ms", s.jitter_ms);
    let _ = write!(buf, "{} / {}", s.dropped_total, s.late_total);
}

pub struct StatsGeom {
    r: Rect,
    lw: f32,
    lh: f32,
    vh: f32,
    eh: f32,
}

/// Format the values into `vals` / `extra` and size the panel.
fn stats_geom(g: &mut Gfx, sn: &StatsSnapshot, lines: &[String], vr: Rect, vals: &mut String, extra: &mut String) -> StatsGeom {
    stats_values(vals, sn);
    extra.clear();
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            extra.push('\n');
        }
        extra.push_str(l);
    }
    let (lw, lh) = g.measure(Font::Mono, STATS_LABELS, 2000.0);
    let (vw, vh) = g.measure(Font::Mono, vals, 2000.0);
    let (ew, eh) = if extra.is_empty() { (0.0, 0.0) } else { g.measure(Font::Mono, extra, 2000.0) };
    let gap = 16.0;
    let w = (14.0 + lw + gap + vw + 14.0).max(ew + 28.0).ceil();
    let h = (12.0 + lh.max(vh) + if eh > 0.0 { 13.0 + eh } else { 0.0 } + 12.0).ceil();
    StatsGeom { r: g.snap(Rect::new(vr.x + 16.0, vr.y + 16.0, w, h)), lw, lh, vh, eh }
}

fn draw_stats(g: &mut Gfx, th: &Theme, sg: &StatsGeom, vals: &str, extra: &str) {
    let r = sg.r;
    let (lw, lh, vh, eh) = (sg.lw, sg.lh, sg.vh, sg.eh);
    let gap = 16.0;
    g.glass(SURF_STATS, r, 12.0, 1.0, 1.0, &th.stats);
    let mut key = Hasher::default();
    key.str(vals);
    key.str(extra);
    key.u64(th.dark as u64);
    key.f32(r.w);
    key.f32(r.h);
    // The numbers change about once per second; other frames just composite the cached text.
    if g.layer_begin(LAYER_STATS, r, key.finish()) {
        g.text_at(Font::Mono, STATS_LABELS, r.x + 14.0, r.y + 12.0, 2000.0, th.text2);
        g.text_at(Font::Mono, vals, r.x + 14.0 + lw + gap, r.y + 12.0, 2000.0, th.text);
        if eh > 0.0 {
            let y = r.y + 12.0 + lh.max(vh) + 6.0;
            g.hline(r.x + 14.0, r.right() - 14.0, y, th.separator);
            g.text_at(Font::Mono, extra, r.x + 14.0, y + 7.0, 2000.0, th.text2);
        }
        g.layer_end();
    }
    g.layer_draw(LAYER_STATS, 1.0);
}

/// Large mm:ss.mmm readout plus two rows of ten cells (10 ms and 100 ms digits) so every
/// frame of a 240 fps phone video can be read. Always white on (near) black glass for maximum
/// contrast. The labels and unlit cells are a cached layer, the glass is a fill and a cached
/// lighting atlas; per frame only the 9 digits and the 2 lit cells are drawn on top.
fn draw_stopwatch(g: &mut Gfx, s: &UiState, th: &Theme, vr: Rect, win: (f32, f32), now: u64) {
    let ms_total = now.saturating_sub(s.stopwatch_t0) / 1_000_000;
    let mm = ((ms_total / 60_000) % 100) as usize;
    let ss = ((ms_total / 1000) % 60) as usize;
    let ms = (ms_total % 1000) as usize;
    let chars = [DIGITS[mm / 10], DIGITS[mm % 10], ":", DIGITS[ss / 10], DIGITS[ss % 10], ".", DIGITS[ms / 100], DIGITS[(ms / 10) % 10], DIGITS[ms % 10]];
    let (adv, lh) = g.measure(Font::Clock, "0", 1000.0);
    if adv <= 0.0 || lh <= 0.0 {
        return;
    }
    let k = (win.1 * 0.09).max(28.0) / lh;
    let text_w = adv * 9.0 * k;
    let text_h = lh * k;
    let pad = (text_h * 0.16).round().max(8.0);
    let label_w = 44.0;
    let gap = (text_w * 0.012).max(2.0).round();
    let cells_w = text_w - label_w;
    let cell_w = (cells_w - 9.0 * gap) / 10.0;
    let cell_h = (cell_w * 0.8).clamp(16.0, 48.0).round();
    let w = (pad * 2.0 + text_w).ceil();
    let h = (pad + text_h + pad * 0.5 + cell_h * 2.0 + gap + pad).ceil();
    let r = g.snap(Rect::new(vr.right() - 16.0 - w, vr.y + 16.0, w, h));
    let ty = r.y + pad;
    let row_y = |ri: usize| (ty + text_h + pad * 0.5 + ri as f32 * (cell_h + gap)).round();
    let cell = |g: &Gfx, ri: usize, c: usize| g.snap(Rect::new(r.x + pad + label_w + c as f32 * (cell_w + gap), row_y(ri), cell_w, cell_h));
    let dim_text = rgb(0x8e8e93);
    let labels = ["10 ms", "100 ms"];

    let mut key = Hasher::default();
    key.f32(r.w);
    key.f32(r.h);
    key.f32(cell_w);
    key.f32(cell_h);
    g.glass(SURF_CLOCK, r, 14.0, 1.0, 1.0, &th.clock);
    if g.layer_begin(LAYER_CLOCK, r, key.finish()) {
        for (ri, label) in labels.iter().enumerate() {
            g.text_in(Font::Tiny, label, Rect::new(r.x + pad, row_y(ri), label_w - 6.0, cell_h), dim_text);
            for (c, d) in DIGITS.iter().enumerate() {
                let cr = cell(g, ri, c);
                g.fill_rrect(cr, 4.0, rgb(0x262626));
                g.text_in(Font::Tiny, d, cr, dim_text);
            }
        }
        g.layer_end();
    }
    g.layer_draw(LAYER_CLOCK, 1.0);

    for (i, c) in chars.iter().enumerate() {
        let x = r.x + pad + i as f32 * adv * k;
        g.transform([k, 0.0, 0.0, k, x, ty]);
        g.text_at(Font::Clock, c, 0.0, 0.0, 1000.0, WHITE);
    }
    g.reset_transform();
    for (ri, lit) in [(ms / 10) % 10, ms / 100].into_iter().enumerate() {
        let cr = cell(g, ri, lit);
        g.fill_rrect(cr, 4.0, WHITE);
        g.text_in(Font::Tiny, DIGITS[lit], cr, BLACK);
    }
}

fn toast_geom(g: &mut Gfx, s: &UiState, win: (f32, f32), now: u64) -> Option<(Rect, f32)> {
    let (msg, t0) = s.toast.as_ref()?;
    let a = s.toast_alpha(now);
    if a <= 0.0 {
        return None;
    }
    let slide = -8.0 * (1.0 - ease_out(progress(now, *t0, TOAST_IN_MS * MS)));
    let (tw, _) = g.measure(Font::BodyBold, msg, (win.0 - 80.0).max(100.0));
    let w = (tw + 44.0).ceil();
    let h = 38.0;
    Some((g.snap(Rect::new((win.0 - w) * 0.5, 24.0 + slide, w, h)), a))
}

fn draw_toast(g: &mut Gfx, s: &UiState, th: &Theme, r: Rect, a: f32) {
    let Some((msg, _)) = &s.toast else { return };
    g.glass(SURF_TOAST, r, r.h * 0.5, a, 1.0, &th.toast);
    g.text_in(Font::BodyBold, msg, r, th.text.mul_a(a));
}
