//! Menu-bar (status item) agent menu: Open, Settings, Pause auto-launch, Quit; plus the small
//! application main menu used while the viewer is open (the app is a regular app then).
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::sel;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSControlStateValueOff, NSControlStateValueOn, NSEventModifierFlags, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::NSString;

pub const TAG_OPEN: isize = 1;
pub const TAG_SETTINGS: isize = 2;
pub const TAG_PAUSE: isize = 3;
pub const TAG_QUIT: isize = 4;
pub const TAG_FULLSCREEN: isize = 5;
pub const TAG_CLOSE: isize = 6;
pub const TAG_STATS: isize = 7;
pub const TAG_STOPWATCH: isize = 8;
pub const TAG_LOGIN_ITEMS: isize = 9;

fn item(mtm: MainThreadMarker, title: &str, key: &str, tag: isize, target: &AnyObject, action: Sel) -> Retained<NSMenuItem> {
    // SAFETY: designated initializer; target implements `action`.
    let it = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(title), Some(action), &NSString::from_str(key))
    };
    it.setTag(tag);
    // SAFETY: target outlives the menu (it is the app delegate).
    unsafe { it.setTarget(Some(target)) };
    it
}

pub struct MenuBar {
    item: Retained<NSStatusItem>,
    status: Retained<NSMenuItem>,
    open: Retained<NSMenuItem>,
    pause: Retained<NSMenuItem>,
}

impl MenuBar {
    /// `target` receives `menuAction:` (tag = TAG_*).
    pub fn new(mtm: MainThreadMarker, target: &AnyObject) -> MenuBar {
        let action = sel!(menuAction:);
        let si = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(btn) = si.button(mtm) {
            let img = objc2_app_kit::NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str("display"),
                Some(&NSString::from_str("Zero")),
            );
            match img {
                Some(img) => {
                    img.setTemplate(true);
                    btn.setImage(Some(&img));
                }
                None => btn.setTitle(&NSString::from_str("Zero")),
            }
            btn.setToolTip(Some(&NSString::from_str("Zero")));
        }
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Zero"));
        menu.setAutoenablesItems(false);
        let status = item(mtm, "Zero", "", 0, target, action);
        status.setEnabled(false);
        menu.addItem(&status);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let open = item(mtm, "Open Zero", "", TAG_OPEN, target, action);
        menu.addItem(&open);
        menu.addItem(&item(mtm, "Settings…", ",", TAG_SETTINGS, target, action));
        let pause = item(mtm, "Pause auto-launch", "", TAG_PAUSE, target, action);
        menu.addItem(&pause);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&item(mtm, "Quit Zero", "q", TAG_QUIT, target, action));
        si.setMenu(Some(&menu));
        MenuBar { item: si, status, open, pause }
    }

    pub fn set_paused(&self, paused: bool) {
        self.pause.setState(if paused { NSControlStateValueOn } else { NSControlStateValueOff });
    }

    pub fn set_status(&self, text: &str) {
        self.status.setTitle(&NSString::from_str(text));
    }

    pub fn set_viewer_open(&self, open: bool) {
        self.open.setTitle(&NSString::from_str(if open { "Show Zero" } else { "Open Zero" }));
    }

    pub fn remove(&self) {
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}

/// Main menu shown while the viewer is open (activation policy = regular).
pub fn main_menu(mtm: MainThreadMarker, target: &AnyObject) -> Retained<NSMenu> {
    let action = sel!(menuAction:);
    let bar = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(""));

    let app_item = NSMenuItem::new(mtm);
    let app_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Zero"));
    app_menu.addItem(&item(mtm, "Settings…", ",", TAG_SETTINGS, target, action));
    app_menu.addItem(&item(mtm, "Login Items…", "", TAG_LOGIN_ITEMS, target, action));
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    app_menu.addItem(&item(mtm, "Quit Zero", "q", TAG_QUIT, target, action));
    app_item.setSubmenu(Some(&app_menu));
    bar.addItem(&app_item);

    let view_item = NSMenuItem::new(mtm);
    let view_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("View"));
    let fs = item(mtm, "Toggle Full Screen", "f", TAG_FULLSCREEN, target, action);
    fs.setKeyEquivalentModifierMask(NSEventModifierFlags::Control | NSEventModifierFlags::Command);
    view_menu.addItem(&fs);
    view_menu.addItem(&item(mtm, "Stats Overlay", "", TAG_STATS, target, action));
    view_menu.addItem(&item(mtm, "Latency Stopwatch", "", TAG_STOPWATCH, target, action));
    view_menu.addItem(&NSMenuItem::separatorItem(mtm));
    view_menu.addItem(&item(mtm, "Close Viewer", "w", TAG_CLOSE, target, action));
    view_item.setSubmenu(Some(&view_menu));
    bar.addItem(&view_item);
    bar
}
