//! Viewer window: NSWindow + a layer-backed root view + a CAMetalLayer-backed video view.
//!
//! * Fullscreen is a borderless window covering the whole screen with the menu bar and Dock
//!   auto-hidden (no native fullscreen Space animation, no extra compositing: with the UI
//!   hidden the only visible layer is the opaque CAMetalLayer, which lets the WindowServer
//!   scan it out directly).
//! * Toggle: F11 / double click / Ctrl+Cmd+F / bar button. The windowed frame is remembered
//!   (config, in points).
//! * Always on top = floating window level.
//! * Keyboard: keyDown / performKeyEquivalent are mapped to `core::hotkeys` keys; matching
//!   hotkeys are posted to the app as `UiAction::Hotkey`.
use super::app::{Cmd, post};
use crate::core::config::WindowCfg;
use crate::core::hotkeys::{HotkeyMap, Key, Mods};
use crate::core::ui_model::UiAction;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationPresentationOptions, NSAutoresizingMaskOptions, NSBackingStoreType, NSColor, NSEvent, NSEventModifierFlags,
    NSFloatingWindowLevel, NSNormalWindowLevel, NSResponder, NSScreen, NSTrackingArea, NSTrackingAreaOptions, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use objc2_quartz_core::{CALayer, CAMetalLayer};
use std::cell::RefCell;

// ---------------------------------------------------------------------------------------------
// Key mapping (macOS virtual key codes, kVK_*)

pub fn map_key(code: u16) -> Option<Key> {
    let c = |ch: char| Some(Key::Char(ch));
    match code {
        0x00 => c('A'),
        0x01 => c('S'),
        0x02 => c('D'),
        0x03 => c('F'),
        0x04 => c('H'),
        0x05 => c('G'),
        0x06 => c('Z'),
        0x07 => c('X'),
        0x08 => c('C'),
        0x09 => c('V'),
        0x0B => c('B'),
        0x0C => c('Q'),
        0x0D => c('W'),
        0x0E => c('E'),
        0x0F => c('R'),
        0x10 => c('Y'),
        0x11 => c('T'),
        0x12 => c('1'),
        0x13 => c('2'),
        0x14 => c('3'),
        0x15 => c('4'),
        0x16 => c('6'),
        0x17 => c('5'),
        0x18 => Some(Key::Equals),
        0x19 => c('9'),
        0x1A => c('7'),
        0x1B => Some(Key::Minus),
        0x1C => c('8'),
        0x1D => c('0'),
        0x1F => c('O'),
        0x20 => c('U'),
        0x22 => c('I'),
        0x23 => c('P'),
        0x24 | 0x4C => Some(Key::Enter),
        0x25 => c('L'),
        0x26 => c('J'),
        0x28 => c('K'),
        0x2B => Some(Key::Comma),
        0x2D => c('N'),
        0x2E => c('M'),
        0x2F => Some(Key::Period),
        0x30 => Some(Key::Tab),
        0x31 => Some(Key::Space),
        0x33 => Some(Key::Backspace),
        0x35 => Some(Key::Escape),
        0x7A => Some(Key::F(1)),
        0x78 => Some(Key::F(2)),
        0x63 => Some(Key::F(3)),
        0x76 => Some(Key::F(4)),
        0x60 => Some(Key::F(5)),
        0x61 => Some(Key::F(6)),
        0x62 => Some(Key::F(7)),
        0x64 => Some(Key::F(8)),
        0x65 => Some(Key::F(9)),
        0x6D => Some(Key::F(10)),
        0x67 => Some(Key::F(11)),
        0x6F => Some(Key::F(12)),
        0x69 => Some(Key::F(13)),
        0x6B => Some(Key::F(14)),
        0x71 => Some(Key::F(15)),
        0x6A => Some(Key::F(16)),
        0x40 => Some(Key::F(17)),
        0x4F => Some(Key::F(18)),
        0x50 => Some(Key::F(19)),
        0x5A => Some(Key::F(20)),
        0x72 => Some(Key::Insert),
        0x73 => Some(Key::Home),
        0x74 => Some(Key::PageUp),
        0x75 => Some(Key::Delete),
        0x77 => Some(Key::End),
        0x79 => Some(Key::PageDown),
        0x7B => Some(Key::Left),
        0x7C => Some(Key::Right),
        0x7D => Some(Key::Down),
        0x7E => Some(Key::Up),
        _ => None,
    }
}

pub fn map_mods(f: NSEventModifierFlags) -> Mods {
    Mods {
        ctrl: f.contains(NSEventModifierFlags::Control),
        alt: f.contains(NSEventModifierFlags::Option),
        shift: f.contains(NSEventModifierFlags::Shift),
        meta: f.contains(NSEventModifierFlags::Command),
    }
}

/// Resolve a key event to a UI action: configured hotkeys first (Cmd also matches a "Ctrl+"
/// binding, so the Windows-style defaults feel native), then the Mac conventions
/// (Ctrl+Cmd+F fullscreen, Cmd+, settings, Cmd+Q quit, Esc closes settings).
pub fn resolve_key(hk: &HotkeyMap, key: Key, mods: Mods) -> Option<UiAction> {
    if let Some(a) = hk.lookup(mods, key) {
        return Some(UiAction::Hotkey(a));
    }
    if mods.meta && !mods.ctrl {
        let alt = Mods { ctrl: true, meta: false, ..mods };
        if let Some(a) = hk.lookup(alt, key) {
            return Some(UiAction::Hotkey(a));
        }
    }
    let plain = Mods::default();
    let cmd = Mods { meta: true, ..Mods::default() };
    let ctrl_cmd = Mods { meta: true, ctrl: true, ..Mods::default() };
    match key {
        Key::Char('F') if mods == ctrl_cmd => Some(UiAction::ToggleFullscreen),
        Key::F(11) if mods == plain => Some(UiAction::ToggleFullscreen),
        Key::Comma if mods == cmd => Some(UiAction::OpenSettings),
        Key::Char('Q') if mods == cmd => Some(UiAction::Quit),
        Key::Escape if mods == plain => Some(UiAction::CloseSettings),
        _ => None,
    }
}

fn event_action(hk: &HotkeyMap, event: &NSEvent) -> Option<UiAction> {
    let key = map_key(event.keyCode())?;
    resolve_key(hk, key, map_mods(event.modifierFlags()))
}

// ---------------------------------------------------------------------------------------------
// Classes

define_class!(
    // SAFETY: NSWindow subclass that only overrides two BOOL getters.
    #[unsafe(super(NSWindow, NSResponder, objc2_foundation::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ZeroWindow"]
    pub struct ZeroWindow;

    impl ZeroWindow {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool {
            true
        }
        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main(&self) -> bool {
            true
        }
    }
);

pub struct RootIvars {
    hotkeys: RefCell<HotkeyMap>,
    tracking: RefCell<Option<Retained<NSTrackingArea>>>,
}

define_class!(
    // SAFETY: plain NSView subclass; overridden methods match AppKit's signatures.
    #[unsafe(super(NSView, NSResponder, objc2_foundation::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ZeroRootView"]
    #[ivars = RootIvars]
    pub struct RootView;

    impl RootView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _e: Option<&NSEvent>) -> bool {
            true
        }
        #[unsafe(method(isOpaque))]
        fn is_opaque(&self) -> bool {
            true
        }
        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if let Some(a) = event_action(&self.ivars().hotkeys.borrow(), event)
                && !event.isARepeat() {
                    post(Cmd::Ui(a));
                }
        }
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            match event_action(&self.ivars().hotkeys.borrow(), event) {
                Some(a) => {
                    if !event.isARepeat() {
                        post(Cmd::Ui(a));
                    }
                    true
                }
                None => false,
            }
        }
        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, _e: &NSEvent) {
            post(Cmd::MouseMoved);
        }
        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _e: &NSEvent) {
            post(Cmd::MouseMoved);
        }
        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _e: &NSEvent) {
            post(Cmd::MouseLeft);
        }
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) {
            if e.clickCount() == 2 {
                post(Cmd::Ui(UiAction::ToggleFullscreen));
            }
            post(Cmd::MouseMoved);
        }
        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            if let Some(old) = self.ivars().tracking.borrow_mut().take() {
                self.removeTrackingArea(&old);
            }
            let opts = NSTrackingAreaOptions::MouseMoved
                | NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::ActiveAlways
                | NSTrackingAreaOptions::InVisibleRect;
            let owner: &AnyObject = self.as_ref();
            // SAFETY: owner is this view, which outlives its tracking area.
            let area = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(NSTrackingArea::alloc(), self.bounds(), opts, Some(owner), None)
            };
            self.addTrackingArea(&area);
            *self.ivars().tracking.borrow_mut() = Some(area);
            // SAFETY: calling the superclass implementation.
            let _: () = unsafe { msg_send![super(self), updateTrackingAreas] };
        }
    }
);

pub struct MetalIvars {
    layer: Retained<CAMetalLayer>,
}

define_class!(
    // SAFETY: NSView subclass whose backing layer is a CAMetalLayer.
    #[unsafe(super(NSView, NSResponder, objc2_foundation::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ZeroMetalView"]
    #[ivars = MetalIvars]
    pub struct MetalView;

    impl MetalView {
        #[unsafe(method_id(makeBackingLayer))]
        fn make_backing_layer(&self) -> Retained<CALayer> {
            Retained::into_super(self.ivars().layer.clone())
        }
        #[unsafe(method(wantsUpdateLayer))]
        fn wants_update_layer(&self) -> bool {
            true
        }
        #[unsafe(method(updateLayer))]
        fn update_layer(&self) {}
        #[unsafe(method(isOpaque))]
        fn is_opaque(&self) -> bool {
            true
        }
        /// Clicks fall through to the root view.
        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, _p: NSPoint) -> Option<Retained<NSView>> {
            None
        }
        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            // SAFETY: superclass implementation.
            let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
            post(Cmd::Resized);
        }
        #[unsafe(method(viewDidChangeBackingProperties))]
        fn did_change_backing(&self) {
            post(Cmd::Resized);
        }
    }
);

impl MetalView {
    fn new(mtm: MainThreadMarker, frame: NSRect, layer: Retained<CAMetalLayer>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(MetalIvars { layer });
        // SAFETY: NSView designated initializer.
        let v: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        v.setWantsLayer(true);
        v
    }
}

impl RootView {
    fn new(mtm: MainThreadMarker, frame: NSRect, hk: &HotkeyMap) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(RootIvars { hotkeys: RefCell::new(hk.clone()), tracking: RefCell::new(None) });
        // SAFETY: NSView designated initializer.
        let v: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        v.setWantsLayer(true);
        v
    }
}

// ---------------------------------------------------------------------------------------------

fn windowed_mask() -> NSWindowStyleMask {
    NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable | NSWindowStyleMask::Resizable
}

fn screen_for(mtm: MainThreadMarker, w: Option<&NSWindow>) -> Option<Retained<NSScreen>> {
    w.and_then(|w| w.screen()).or_else(|| NSScreen::mainScreen(mtm))
}

fn intersects(a: NSRect, b: NSRect) -> bool {
    a.origin.x < b.origin.x + b.size.width
        && b.origin.x < a.origin.x + a.size.width
        && a.origin.y < b.origin.y + b.size.height
        && b.origin.y < a.origin.y + a.size.height
}

pub struct ViewerWindow {
    pub window: Retained<ZeroWindow>,
    pub root: Retained<RootView>,
    pub metal: Retained<MetalView>,
    pub layer: Retained<CAMetalLayer>,
    fullscreen: bool,
    windowed_frame: NSRect,
    on_top: bool,
}

impl ViewerWindow {
    pub fn new(
        mtm: MainThreadMarker,
        delegate: &ProtocolObject<dyn NSWindowDelegate>,
        cfg: &WindowCfg,
        hk: &HotkeyMap,
        layer: Retained<CAMetalLayer>,
    ) -> ViewerWindow {
        let screen = screen_for(mtm, None);
        let vis = screen.as_ref().map(|s| s.visibleFrame()).unwrap_or(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1440.0, 900.0)));
        let mut frame = NSRect::new(NSPoint::new(cfg.x as f64, cfg.y as f64), NSSize::new(cfg.width as f64, cfg.height as f64));
        let on_screen = NSScreen::screens(mtm).iter().any(|s| intersects(s.visibleFrame(), frame));
        if cfg.width < 320 || cfg.height < 180 || !on_screen {
            let w = (vis.size.width * 0.7).clamp(640.0, 1600.0);
            let h = (w * 9.0 / 16.0).min(vis.size.height * 0.9);
            frame =
                NSRect::new(NSPoint::new(vis.origin.x + (vis.size.width - w) / 2.0, vis.origin.y + (vis.size.height - h) / 2.0), NSSize::new(w, h));
        }
        // SAFETY: designated initializer; the window is retained by us (releasedWhenClosed = NO).
        let window: Retained<ZeroWindow> = unsafe {
            msg_send![super(ZeroWindow::alloc(mtm).set_ivars(())),
                initWithContentRect: frame,
                styleMask: windowed_mask(),
                backing: NSBackingStoreType::Buffered,
                defer: false]
        };
        // SAFETY: we keep our own strong reference.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str("Zero"));
        window.setBackgroundColor(Some(&NSColor::blackColor()));
        window.setOpaque(true);
        window.setAcceptsMouseMovedEvents(true);
        window.setCollectionBehavior(NSWindowCollectionBehavior::FullScreenNone | NSWindowCollectionBehavior::MoveToActiveSpace);
        window.setMinSize(NSSize::new(320.0, 180.0));
        window.setDelegate(Some(delegate));

        let content = window.contentView().map(|v| v.bounds()).unwrap_or(NSRect::new(NSPoint::new(0.0, 0.0), frame.size));
        let root = RootView::new(mtm, content, hk);
        root.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        let metal = MetalView::new(mtm, root.bounds(), layer.clone());
        metal.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        root.addSubview(&metal);
        window.setContentView(Some(&root));
        window.makeFirstResponder(Some(&root));
        // SAFETY: install the mouse tracking area right away (AppKit calls it again on resize).
        let _: () = unsafe { msg_send![&*root, updateTrackingAreas] };

        let mut vw = ViewerWindow { window, root, metal, layer, fullscreen: false, windowed_frame: frame, on_top: false };
        vw.set_always_on_top(cfg.always_on_top);
        vw
    }

    pub fn show(&self, mtm: MainThreadMarker) {
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)] // `activate` needs macOS 14
        app.activateIgnoringOtherApps(true);
        self.window.makeKeyAndOrderFront(None);
        self.window.makeFirstResponder(Some(&self.root));
    }

    pub fn set_hotkeys(&self, hk: &HotkeyMap) {
        *self.root.ivars().hotkeys.borrow_mut() = hk.clone();
    }

    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen
    }

    pub fn set_fullscreen(&mut self, mtm: MainThreadMarker, on: bool) {
        if on == self.fullscreen {
            return;
        }
        let app = NSApplication::sharedApplication(mtm);
        if on {
            self.windowed_frame = self.window.frame();
            let Some(screen) = screen_for(mtm, Some(&self.window)) else { return };
            self.window.setStyleMask(NSWindowStyleMask::Borderless);
            self.window.setFrame_display(screen.frame(), true);
            app.setPresentationOptions(NSApplicationPresentationOptions::AutoHideDock | NSApplicationPresentationOptions::AutoHideMenuBar);
        } else {
            app.setPresentationOptions(NSApplicationPresentationOptions::Default);
            self.window.setStyleMask(windowed_mask());
            self.window.setTitle(&NSString::from_str("Zero"));
            self.window.setFrame_display(self.windowed_frame, true);
        }
        self.fullscreen = on;
        self.window.setHasShadow(!on);
        self.window.makeFirstResponder(Some(&self.root));
        self.apply_level();
    }

    pub fn set_always_on_top(&mut self, on: bool) {
        self.on_top = on;
        self.apply_level();
    }

    fn apply_level(&self) {
        self.window.setLevel(if self.on_top { NSFloatingWindowLevel } else { NSNormalWindowLevel });
    }

    /// Windowed frame (points) to persist.
    pub fn windowed_frame(&self) -> NSRect {
        if self.fullscreen { self.windowed_frame } else { self.window.frame() }
    }

    /// Drawable size in pixels and backing scale of the video view.
    pub fn drawable_metrics(&self) -> (f64, f64, f64) {
        let b = self.metal.bounds();
        let px = self.metal.convertSizeToBacking(b.size);
        (px.width, px.height, self.window.backingScaleFactor())
    }

    /// Mouse position is inside the content view.
    pub fn mouse_inside(&self) -> bool {
        let p = self.window.mouseLocationOutsideOfEventStream();
        let local = self.root.convertPoint_fromView(p, None);
        let b = self.root.bounds();
        local.x >= 0.0 && local.y >= 0.0 && local.x <= b.size.width && local.y <= b.size.height
    }

    pub fn is_key(&self) -> bool {
        self.window.isKeyWindow()
    }

    /// Stop delegate callbacks and restore the menu bar / Dock (window is closing anyway).
    pub fn detach(&mut self, mtm: MainThreadMarker) {
        if self.fullscreen {
            NSApplication::sharedApplication(mtm).setPresentationOptions(NSApplicationPresentationOptions::Default);
            self.fullscreen = false;
        }
        self.window.setDelegate(None);
    }

    /// Close without notifying the delegate (programmatic close).
    pub fn close(&mut self, mtm: MainThreadMarker) {
        self.detach(mtm);
        self.window.orderOut(None);
        self.window.close();
    }
}
