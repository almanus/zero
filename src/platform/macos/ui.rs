//! Native AppKit UI: bottom control bar, stats overlay and the settings panel.
//!
//! None of this is in the video path. The bar and the stats overlay are subviews above the
//! Metal view and are *hidden* (not just transparent) when not shown, so while playing the
//! window contains only the opaque CAMetalLayer. The settings panel is a separate floating
//! NSPanel built from `core::ui_model::build_settings`; every control reports a `UiAction`
//! that the app applies with `core::controller::apply`. Appearance follows the system
//! (light/dark) automatically; the overlays use the HUD material for legibility over video.
use crate::core::ui_model::{BarButton, Control, Section, SettingId, UiAction, Value};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSBackingStoreType, NSBezelStyle, NSButton, NSColor, NSControl, NSControlStateValueOff, NSControlStateValueOn, NSFont,
    NSFontWeightRegular, NSFontWeightSemibold, NSImage, NSImageSymbolConfiguration, NSPanel, NSPopUpButton, NSResponder, NSScrollView,
    NSSegmentSwitchTracking, NSSegmentedControl, NSSlider, NSSwitch, NSTextAlignment, NSTextField, NSView, NSVisualEffectBlendingMode,
    NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{NSArray, NSObject, NSPoint, NSRect, NSSize, NSString};

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

fn symbol(name: &str, desc: &str, size: f64) -> Option<Retained<NSImage>> {
    let img = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(name), Some(&ns(desc)))?;
    // SAFETY: framework constant.
    let cfg = NSImageSymbolConfiguration::configurationWithPointSize_weight(size, unsafe { NSFontWeightRegular });
    Some(img.imageWithSymbolConfiguration(&cfg).unwrap_or(img))
}

fn label(mtm: MainThreadMarker, text: &str, size: f64, secondary: bool) -> Retained<NSTextField> {
    let l = NSTextField::labelWithString(&ns(text), mtm);
    l.setFont(Some(&NSFont::systemFontOfSize(size)));
    if secondary {
        l.setTextColor(Some(&NSColor::secondaryLabelColor()));
    }
    l
}

fn hud(mtm: MainThreadMarker, frame: NSRect, material: NSVisualEffectMaterial, radius: f64) -> Retained<NSVisualEffectView> {
    let v = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), frame);
    v.setMaterial(material);
    v.setBlendingMode(NSVisualEffectBlendingMode::WithinWindow);
    v.setState(NSVisualEffectState::Active);
    v.setWantsLayer(true);
    if let Some(l) = v.layer() {
        l.setCornerRadius(radius);
        l.setMasksToBounds(true);
    }
    v
}

// ---------------------------------------------------------------------------------------------
// Bottom bar

const BAR_H: f64 = 44.0;
const BTN: f64 = 36.0;

pub struct BarState<'a> {
    pub label: &'a str,
    pub muted: bool,
    pub stats: bool,
    pub stopwatch: bool,
    pub fullscreen: bool,
}

pub struct Bar {
    pub view: Retained<NSVisualEffectView>,
    label: Retained<NSTextField>,
    buttons: Vec<(BarButton, Retained<NSButton>)>,
    shown: bool,
    last: (String, bool, bool, bool, bool),
}

fn bar_symbol(b: BarButton, st: &BarState) -> &'static str {
    match b {
        BarButton::Mute => {
            if st.muted {
                "speaker.slash.fill"
            } else {
                "speaker.wave.2.fill"
            }
        }
        BarButton::Stats => "chart.bar.xaxis",
        BarButton::TestPattern => "stopwatch",
        BarButton::Fullscreen => {
            if st.fullscreen {
                "arrow.down.right.and.arrow.up.left"
            } else {
                "arrow.up.left.and.arrow.down.right"
            }
        }
        BarButton::Settings => "gearshape",
    }
}

impl Bar {
    /// `target` receives `barAction:` with the button tag = index into `BarButton::ALL`.
    pub fn new(mtm: MainThreadMarker, parent: &NSView, target: &AnyObject) -> Bar {
        let view = hud(mtm, rect(0.0, 24.0, 300.0, BAR_H), NSVisualEffectMaterial::HUDWindow, 12.0);
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewMinXMargin | NSAutoresizingMaskOptions::ViewMaxXMargin | NSAutoresizingMaskOptions::ViewMaxYMargin,
        );
        let lbl = NSTextField::labelWithString(&ns(""), mtm);
        lbl.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(12.0, unsafe { NSFontWeightRegular })));
        lbl.setTextColor(Some(&NSColor::secondaryLabelColor()));
        view.addSubview(&lbl);
        let st = BarState { label: "", muted: false, stats: false, stopwatch: false, fullscreen: false };
        let mut buttons = Vec::new();
        for (i, b) in BarButton::ALL.iter().enumerate() {
            let btn = match symbol(bar_symbol(*b, &st), b.tooltip(), 16.0) {
                // SAFETY: target implements barAction:.
                Some(img) => unsafe { NSButton::buttonWithImage_target_action(&img, Some(target), Some(sel!(barAction:)), mtm) },
                None => unsafe { NSButton::buttonWithTitle_target_action(&ns(b.tooltip()), Some(target), Some(sel!(barAction:)), mtm) },
            };
            btn.setBordered(false);
            btn.setTag(i as isize);
            btn.setToolTip(Some(&ns(b.tooltip())));
            view.addSubview(&btn);
            buttons.push((*b, btn));
        }
        view.setHidden(true);
        parent.addSubview(&view);
        let bar = Bar { view, label: lbl, buttons, shown: false, last: (String::from("\u{0}"), false, false, false, false) };
        bar.layout();
        bar
    }

    fn layout(&self) {
        self.label.sizeToFit();
        let lf = self.label.frame();
        let lw = lf.size.width.min(460.0);
        let n = self.buttons.len() as f64;
        let w = 16.0 + lw + 12.0 + n * BTN + 8.0;
        // SAFETY: plain getter.
        let pw = unsafe { self.view.superview() }.map(|p| p.bounds().size.width).unwrap_or(w);
        self.view.setFrame(rect(((pw - w) / 2.0).round(), 24.0, w, BAR_H));
        self.label.setFrame(rect(16.0, ((BAR_H - lf.size.height) / 2.0).round(), lw, lf.size.height));
        for (i, (_, b)) in self.buttons.iter().enumerate() {
            b.setFrame(rect(16.0 + lw + 12.0 + i as f64 * BTN, (BAR_H - 32.0) / 2.0, 32.0, 32.0));
        }
    }

    pub fn update(&mut self, st: &BarState) {
        let key = (st.label.to_string(), st.muted, st.stats, st.stopwatch, st.fullscreen);
        if key == self.last {
            return;
        }
        self.label.setStringValue(&ns(st.label));
        for (b, btn) in &self.buttons {
            if let Some(img) = symbol(bar_symbol(*b, st), b.tooltip(), 16.0) {
                btn.setImage(Some(&img));
            }
            let active = match b {
                BarButton::Stats => st.stats,
                BarButton::TestPattern => st.stopwatch,
                BarButton::Mute => st.muted,
                _ => false,
            };
            let tint = if active { NSColor::controlAccentColor() } else { NSColor::labelColor() };
            btn.setContentTintColor(Some(&tint));
        }
        self.last = key;
        self.layout();
    }

    pub fn set_shown(&mut self, on: bool) {
        if on != self.shown {
            self.shown = on;
            self.view.setHidden(!on);
        }
    }

    pub fn is_shown(&self) -> bool {
        self.shown
    }

    /// Mouse (window coordinates) is over the bar: keep it visible.
    pub fn contains(&self, p_window: NSPoint) -> bool {
        if !self.shown {
            return false;
        }
        let p = self.view.convertPoint_fromView(p_window, None);
        let b = self.view.bounds();
        p.x >= 0.0 && p.y >= 0.0 && p.x <= b.size.width && p.y <= b.size.height
    }

    pub fn button(&self, tag: isize) -> Option<BarButton> {
        self.buttons.get(usize::try_from(tag).ok()?).map(|(b, _)| *b)
    }
}

// ---------------------------------------------------------------------------------------------
// Stats overlay

pub struct StatsOverlay {
    view: Retained<NSVisualEffectView>,
    text: Retained<NSTextField>,
    shown: bool,
}

impl StatsOverlay {
    pub fn new(mtm: MainThreadMarker, parent: &NSView) -> StatsOverlay {
        let pb = parent.bounds();
        let view = hud(mtm, rect(16.0, pb.size.height - 136.0, 420.0, 120.0), NSVisualEffectMaterial::HUDWindow, 10.0);
        view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMaxXMargin | NSAutoresizingMaskOptions::ViewMinYMargin);
        let text = NSTextField::wrappingLabelWithString(&ns(""), mtm);
        text.setFont(Some(&NSFont::monospacedSystemFontOfSize_weight(11.0, unsafe { NSFontWeightRegular })));
        text.setTextColor(Some(&NSColor::labelColor()));
        text.setSelectable(false);
        view.addSubview(&text);
        view.setHidden(true);
        parent.addSubview(&view);
        StatsOverlay { view, text, shown: false }
    }

    pub fn set_shown(&mut self, on: bool) {
        if on != self.shown {
            self.shown = on;
            self.view.setHidden(!on);
        }
    }

    pub fn is_shown(&self) -> bool {
        self.shown
    }

    pub fn set_text(&self, s: &str) {
        self.text.setStringValue(&ns(s));
        let fit = self.text.sizeThatFits(NSSize::new(600.0, 10_000.0));
        let (w, h) = (fit.width.ceil() + 24.0, fit.height.ceil() + 16.0);
        // SAFETY: plain getter.
        let ph = unsafe { self.view.superview() }.map(|p| p.bounds().size.height).unwrap_or(h + 32.0);
        self.view.setFrame(rect(16.0, ph - h - 16.0, w, h));
        self.text.setFrame(rect(12.0, 8.0, fit.width.ceil(), fit.height.ceil()));
    }
}

// ---------------------------------------------------------------------------------------------
// Settings panel

define_class!(
    // SAFETY: NSView subclass that only flips its coordinate system (top-down layout).
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ZeroFlippedView"]
    pub struct FlippedView;

    impl FlippedView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl FlippedView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        // SAFETY: NSView designated initializer.
        unsafe { msg_send![super(Self::alloc(mtm).set_ivars(())), initWithFrame: frame] }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowKind {
    Toggle,
    Choice,
    Segmented,
    Slider,
    Button,
}

struct RowRef {
    id: SettingId,
    kind: RowKind,
    step: f32,
    unit: &'static str,
    value_label: Option<Retained<NSTextField>>,
}

pub struct SettingsPanel {
    pub panel: Retained<NSPanel>,
    scroll: Retained<NSScrollView>,
    rows: Vec<RowRef>,
}

const PANEL_W: f64 = 520.0;
const MARGIN: f64 = 20.0;

fn fmt_value(v: f32, unit: &str) -> String {
    match unit {
        "%" => format!("{:.0}%", v * 100.0),
        "ms" => format!("{v:.0} ms"),
        "s" => format!("{v:.1} s"),
        _ => {
            if v <= 0.0 {
                "Off".into()
            } else {
                format!("{v:.2}")
            }
        }
    }
}

impl SettingsPanel {
    pub fn new(mtm: MainThreadMarker, delegate: &ProtocolObject<dyn NSWindowDelegate>) -> SettingsPanel {
        let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Resizable | NSWindowStyleMask::UtilityWindow;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            rect(0.0, 0.0, PANEL_W, 640.0),
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        // SAFETY: we keep a strong reference.
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setTitle(&ns("Zero Settings"));
        panel.setFloatingPanel(true);
        panel.setHidesOnDeactivate(false);
        panel.setMinSize(NSSize::new(PANEL_W, 300.0));
        panel.setDelegate(Some(delegate));
        let bg = hud(mtm, rect(0.0, 0.0, PANEL_W, 640.0), NSVisualEffectMaterial::UnderWindowBackground, 0.0);
        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), rect(0.0, 0.0, PANEL_W, 640.0));
        scroll.setHasVerticalScroller(true);
        scroll.setAutohidesScrollers(true);
        scroll.setDrawsBackground(false);
        scroll.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        bg.addSubview(&scroll);
        panel.setContentView(Some(&bg));
        panel.center();
        SettingsPanel { panel, scroll, rows: Vec::new() }
    }

    /// (Re)build all rows. `target` receives `settingAction:` with tag = row index.
    pub fn rebuild(&mut self, mtm: MainThreadMarker, sections: &[Section], target: &AnyObject) {
        let action: Sel = sel!(settingAction:);
        self.rows.clear();
        let doc = FlippedView::new(mtm, rect(0.0, 0.0, PANEL_W, 100.0));
        let inner = PANEL_W - 2.0 * MARGIN;
        let mut y = 16.0;
        for sec in sections {
            let t = NSTextField::labelWithString(&ns(sec.title), mtm);
            t.setFont(Some(&NSFont::systemFontOfSize_weight(15.0, unsafe { NSFontWeightSemibold })));
            t.sizeToFit();
            let th = t.frame().size.height;
            t.setFrame(rect(MARGIN, y, inner, th));
            doc.addSubview(&t);
            y += th + 10.0;
            for row in &sec.rows {
                let tag = self.rows.len() as isize;
                let mut rr = RowRef { id: row.id, kind: RowKind::Button, step: 0.0, unit: "", value_label: None };
                // Control (right aligned on the label's line).
                let ctl: Option<Retained<NSView>> = match &row.control {
                    Control::Toggle(on) => {
                        rr.kind = RowKind::Toggle;
                        let s = NSSwitch::new(mtm);
                        s.setState(if *on { NSControlStateValueOn } else { NSControlStateValueOff });
                        // SAFETY: target implements settingAction:.
                        unsafe {
                            s.setTarget(Some(target));
                            s.setAction(Some(action));
                        }
                        s.setTag(tag);
                        s.sizeToFit();
                        Some(Retained::into_super(Retained::into_super(s)))
                    }
                    Control::Choice { options, selected } => {
                        rr.kind = RowKind::Choice;
                        let p = NSPopUpButton::initWithFrame_pullsDown(NSPopUpButton::alloc(mtm), rect(0.0, 0.0, 250.0, 26.0), false);
                        let titles: Vec<Retained<NSString>> = options.iter().map(|o| ns(o)).collect();
                        let refs: Vec<&NSString> = titles.iter().map(|t| &**t).collect();
                        p.addItemsWithTitles(&NSArray::from_slice(&refs));
                        p.selectItemAtIndex(selected.map(|i| i as isize).unwrap_or(-1));
                        p.setEnabled(!options.is_empty());
                        // SAFETY: as above.
                        unsafe {
                            p.setTarget(Some(target));
                            p.setAction(Some(action));
                        }
                        p.setTag(tag);
                        Some(Retained::into_super(Retained::into_super(Retained::into_super(p))))
                    }
                    Control::Segmented { options, selected } => {
                        rr.kind = RowKind::Segmented;
                        let titles: Vec<Retained<NSString>> = options.iter().map(|o| ns(o)).collect();
                        let refs: Vec<&NSString> = titles.iter().map(|t| &**t).collect();
                        // SAFETY: as above.
                        let s = unsafe {
                            NSSegmentedControl::segmentedControlWithLabels_trackingMode_target_action(
                                &NSArray::from_slice(&refs),
                                NSSegmentSwitchTracking::SelectOne,
                                Some(target),
                                Some(action),
                                mtm,
                            )
                        };
                        s.setSelectedSegment(*selected as isize);
                        s.setTag(tag);
                        s.sizeToFit();
                        Some(Retained::into_super(Retained::into_super(s)))
                    }
                    Control::Slider { value, min, max, step, unit } => {
                        rr.kind = RowKind::Slider;
                        rr.step = *step;
                        rr.unit = unit;
                        // SAFETY: as above.
                        let s = unsafe {
                            NSSlider::sliderWithValue_minValue_maxValue_target_action(
                                *value as f64,
                                *min as f64,
                                *max as f64,
                                Some(target),
                                Some(action),
                                mtm,
                            )
                        };
                        s.setContinuous(true);
                        s.setTag(tag);
                        s.setFrame(rect(0.0, 0.0, 170.0, 24.0));
                        let vl = label(mtm, &fmt_value(*value, unit), 12.0, true);
                        vl.setAlignment(NSTextAlignment::Right);
                        rr.value_label = Some(vl);
                        Some(Retained::into_super(Retained::into_super(s)))
                    }
                    Control::Button(title) => {
                        rr.kind = RowKind::Button;
                        // SAFETY: as above.
                        let b = unsafe { NSButton::buttonWithTitle_target_action(&ns(title), Some(target), Some(action), mtm) };
                        b.setBezelStyle(NSBezelStyle::Push);
                        b.setTag(tag);
                        b.sizeToFit();
                        Some(Retained::into_super(Retained::into_super(b)))
                    }
                    Control::Info(text) => {
                        let l = label(mtm, text, 13.0, true);
                        l.setAlignment(NSTextAlignment::Right);
                        l.sizeToFit();
                        Some(Retained::into_super(Retained::into_super(l)))
                    }
                };
                let l = label(mtm, &row.label, 13.0, false);
                l.sizeToFit();
                let lh = l.frame().size.height;
                let ch = ctl.as_ref().map(|c| c.frame().size.height).unwrap_or(lh);
                let line_h = lh.max(ch);
                l.setFrame(rect(MARGIN, y + ((line_h - lh) / 2.0).round(), 240.0, lh));
                doc.addSubview(&l);
                if let Some(c) = &ctl {
                    let f = c.frame();
                    let cw = f.size.width.min(300.0);
                    c.setFrame(rect(PANEL_W - MARGIN - cw, y + ((line_h - f.size.height) / 2.0).round(), cw, f.size.height));
                    doc.addSubview(c);
                    if let Some(vl) = &rr.value_label {
                        vl.setFrame(rect(PANEL_W - MARGIN - cw - 76.0, y + ((line_h - 16.0) / 2.0).round(), 70.0, 16.0));
                        doc.addSubview(vl);
                    }
                }
                y += line_h + 4.0;
                if let Some(detail) = &row.detail {
                    let d = NSTextField::wrappingLabelWithString(&ns(detail), mtm);
                    d.setFont(Some(&NSFont::systemFontOfSize(11.0)));
                    d.setTextColor(Some(&NSColor::secondaryLabelColor()));
                    d.setSelectable(false);
                    let fit = d.sizeThatFits(NSSize::new(inner, 10_000.0));
                    d.setFrame(rect(MARGIN, y, inner, fit.height.ceil()));
                    doc.addSubview(&d);
                    y += fit.height.ceil() + 2.0;
                }
                y += 10.0;
                self.rows.push(rr);
            }
            y += 12.0;
        }
        doc.setFrame(rect(0.0, 0.0, PANEL_W, y + 8.0));
        self.scroll.setDocumentView(Some(&doc));
    }

    pub fn show(&self) {
        self.panel.makeKeyAndOrderFront(None);
    }

    pub fn close(&self) {
        self.panel.setDelegate(None);
        self.panel.orderOut(None);
    }

    pub fn is_panel(&self, obj: &AnyObject) -> bool {
        std::ptr::eq(obj as *const AnyObject as *const u8, &*self.panel as *const NSPanel as *const u8)
    }

    /// Translate a control callback into a UI action. Returns (action, is_slider).
    pub fn action_for(&self, sender: &AnyObject) -> Option<(UiAction, bool)> {
        let ctl = sender.downcast_ref::<NSControl>()?;
        let row = self.rows.get(usize::try_from(ctl.tag()).ok()?)?;
        let act = match row.kind {
            RowKind::Toggle => {
                let s = sender.downcast_ref::<NSSwitch>()?;
                UiAction::Set(row.id, Value::Bool(s.state() == NSControlStateValueOn))
            }
            RowKind::Choice => {
                let p = sender.downcast_ref::<NSPopUpButton>()?;
                UiAction::Set(row.id, Value::Index(usize::try_from(p.indexOfSelectedItem()).ok()?))
            }
            RowKind::Segmented => {
                let s = sender.downcast_ref::<NSSegmentedControl>()?;
                UiAction::Set(row.id, Value::Index(usize::try_from(s.selectedSegment()).ok()?))
            }
            RowKind::Slider => {
                let mut v = ctl.doubleValue() as f32;
                if row.step > 0.0 {
                    v = (v / row.step).round() * row.step;
                }
                if let Some(vl) = &row.value_label {
                    vl.setStringValue(&ns(&fmt_value(v, row.unit)));
                }
                return Some((UiAction::Set(row.id, Value::Float(v)), true));
            }
            RowKind::Button => UiAction::Press(row.id),
        };
        Some((act, false))
    }
}
